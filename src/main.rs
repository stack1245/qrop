mod archive;
mod cli;
mod net;
mod qr;
mod server;
mod tunnel;
mod ui;

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::cli::{Cli, ShareMode};
use crate::server::{AppState, ShutdownReason};
use crate::tunnel::{CloudflaredTunnel, TunnelError};

const TUNNEL_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETION_DRAIN_GRACE: Duration = Duration::from_millis(1_500);
const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("오류: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let mode = cli.mode();

    if mode == ShareMode::Public && tunnel::find_cloudflared().is_none() {
        return Err(TunnelError::NotInstalled.to_string());
    }

    let target = archive::inspect_share_target(&cli.path)?;
    let pin = cli.resolve_pin()?;
    let token = server::generate_token()?;

    let (bind_addr, display_ip) = match mode {
        ShareMode::Public => (SocketAddr::from(([127, 0, 0, 1], cli.port)), None),
        ShareMode::Private => {
            let resolved =
                net::resolve_private_network(cli.host, cli.interface.as_deref(), cli.port)?;
            (resolved.bind_addr, Some(resolved.display_ip))
        }
    };

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| format!("로컬 포트 {bind_addr} 바인딩에 실패했습니다: {err}"))?;
    let actual_port = listener
        .local_addr()
        .map_err(|err| format!("바인딩된 주소를 확인하지 못했습니다: {err}"))?
        .port();

    let (shutdown_tx, mut shutdown_rx) = watch::channel::<Option<ShutdownReason>>(None);
    let (http_shutdown_tx, mut http_shutdown_rx) = watch::channel::<bool>(false);
    let state = Arc::new(AppState::new(
        target.clone(),
        token.clone(),
        pin.clone(),
        cli.ui,
        cli.ttl,
        cli.no_qr,
        cli.downloads,
        shutdown_tx.clone(),
    ));
    let router = server::build_router(Arc::clone(&state));

    let server_handle = tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            loop {
                if *http_shutdown_rx.borrow() {
                    break;
                }
                if http_shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        if let Err(err) = server.await {
            eprintln!("HTTP 서버 오류: {err}");
        }
    });

    let mut active_tunnel: Option<CloudflaredTunnel> = None;
    let share_url = match mode {
        ShareMode::Public => {
            eprintln!("Cloudflare Quick Tunnel 연결 중...");
            match CloudflaredTunnel::start(actual_port, TUNNEL_STARTUP_TIMEOUT).await {
                Ok(t) => {
                    let url = format!("{}/{}", t.public_url(), token);
                    active_tunnel = Some(t);
                    url
                }
                Err(err) => {
                    let _ = shutdown_tx.send(Some(ShutdownReason::TunnelExited));
                    let _ = http_shutdown_tx.send(true);
                    let _ = tokio::time::timeout(SERVER_SHUTDOWN_TIMEOUT, server_handle).await;
                    return Err(err.to_string());
                }
            }
        }
        ShareMode::Private => {
            let ip = display_ip.expect("private mode always resolves display_ip");
            format!(
                "http://{}:{}/{}",
                net::format_host_for_url(ip),
                actual_port,
                token
            )
        }
    };

    if let Err(err) = ui::print_share_ready(
        &share_url,
        &target,
        mode,
        cli.downloads,
        cli.ttl,
        pin.as_deref(),
        cli.no_qr,
    ) {
        let _ = shutdown_tx.send(Some(ShutdownReason::Interrupted));
        let _ = http_shutdown_tx.send(true);
        let _ = tokio::time::timeout(SERVER_SHUTDOWN_TIMEOUT, server_handle).await;
        if let Some(mut t) = active_tunnel {
            t.shutdown().await;
        }
        return Err(err);
    }

    let sleep = tokio::time::sleep(cli.ttl);
    tokio::pin!(sleep);

    let reason = loop {
        if let Some(r) = *shutdown_rx.borrow() {
            break r;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() {
                    break ShutdownReason::Interrupted;
                }
                if let Some(r) = *shutdown_rx.borrow() {
                    break r;
                }
            }
            _ = &mut sleep => {
                break ShutdownReason::TtlExpired;
            }
            _ = wait_for_signal() => {
                break ShutdownReason::Interrupted;
            }
            _ = wait_tunnel_exit(&mut active_tunnel), if active_tunnel.is_some() => {
                break ShutdownReason::TunnelExited;
            }
        }
    };

    shutdown_tx.send_if_modified(|current| {
        if current.is_none() {
            *current = Some(reason);
            true
        } else {
            false
        }
    });

    // 느린 외부 망에서 마지막 청크가 잘리지 않도록 다운로드 완료 후 짧은 drain 유예를 둡니다.
    if reason == ShutdownReason::DownloadsComplete {
        tokio::select! {
            _ = tokio::time::sleep(COMPLETION_DRAIN_GRACE) => {}
            _ = wait_for_signal() => {}
        }
    }

    let _ = http_shutdown_tx.send(true);
    let _ = tokio::time::timeout(SERVER_SHUTDOWN_TIMEOUT, server_handle).await;

    if let Some(mut t) = active_tunnel {
        t.shutdown().await;
    }

    ui::print_shutdown_notice(reason, state.completed_count(), cli.downloads);

    if reason == ShutdownReason::TunnelExited {
        Err("터널 연결이 예기치 않게 종료되었습니다.".to_string())
    } else {
        Ok(())
    }
}

async fn wait_tunnel_exit(tunnel: &mut Option<CloudflaredTunnel>) {
    if let Some(t) = tunnel.as_mut() {
        t.wait_unexpected_exit().await;
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("SIGTERM 핸들러를 등록할 수 없습니다.");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
