use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const MAX_RECENT_LOGS: usize = 8;

#[derive(Debug)]
pub enum TunnelError {
    NotInstalled,
    SpawnFailed(String),
    Timeout(Duration),
    ExitedEarly(String),
}

impl fmt::Display for TunnelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TunnelError::NotInstalled => write!(
                f,
                "cloudflared가 설치되어 있지 않아 public 모드를 시작할 수 없습니다.\n\n\
                 설치 방법:\n\
                   - macOS:   brew install cloudflared\n\
                   - Windows: winget install Cloudflare.cloudflared\n\
                   - Linux:   https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/\n\n\
                 대안: 같은 와이파이(LAN) 전용 공유는 --private 옵션으로 실행하세요.\n\
                   예: qrop <FILE> --private"
            ),
            TunnelError::SpawnFailed(msg) => {
                write!(f, "cloudflared 프로세스를 실행하지 못했습니다: {msg}")
            }
            TunnelError::Timeout(timeout) => write!(
                f,
                "cloudflared 터널 URL을 {}초 내에 받지 못했습니다.",
                timeout.as_secs()
            ),
            TunnelError::ExitedEarly(detail) => {
                if detail.is_empty() {
                    write!(f, "cloudflared가 터널 URL 생성 전에 예기치 않게 종료되었습니다.")
                } else {
                    write!(
                        f,
                        "cloudflared가 터널 URL 생성 전에 예기치 않게 종료되었습니다:\n{detail}"
                    )
                }
            }
        }
    }
}

impl std::error::Error for TunnelError {}

pub fn find_cloudflared() -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    let fallbacks = if cfg!(windows) {
        windows_fallback_candidates(
            env::var_os("ProgramFiles(x86)").as_deref(),
            env::var_os("ProgramFiles").as_deref(),
        )
    } else {
        Vec::new()
    };
    find_cloudflared_in(path_var.as_deref(), &fallbacks)
}

pub(crate) fn windows_fallback_candidates(
    program_files_x86: Option<&OsStr>,
    program_files: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for base in [program_files_x86, program_files].into_iter().flatten() {
        if !base.is_empty() {
            candidates.push(PathBuf::from(base).join("cloudflared").join("cloudflared.exe"));
        }
    }
    candidates
}

fn find_cloudflared_in(path_var: Option<&OsStr>, fallback_candidates: &[PathBuf]) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["cloudflared.exe", "cloudflared.cmd", "cloudflared.bat", "cloudflared"]
    } else {
        &["cloudflared"]
    };

    if let Some(paths) = path_var {
        for dir in env::split_paths(paths) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    for candidate in fallback_candidates {
        if candidate.is_file() {
            return Some(candidate.clone());
        }
    }

    None
}

pub fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(rel_idx) = line[search_from..].find("https://") {
        let start = search_from + rel_idx;
        let rest = &line[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '|' | ')' | ']' | ',' | '"' | '\'' | '`' | '>')
            })
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim_end_matches('/');

        if let Some(without_scheme) = candidate.strip_prefix("https://") {
            let host = without_scheme.split('/').next().unwrap_or("");
            if let Some(subdomain) = host.strip_suffix(".trycloudflare.com") {
                if !subdomain.is_empty()
                    && subdomain
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    return Some(format!("https://{host}"));
                }
            }
        }

        search_from = start + "https://".len();
    }
    None
}

pub struct CloudflaredTunnel {
    public_url: String,
    child: Option<Child>,
    exit_rx: oneshot::Receiver<()>,
    drain_handle: Option<JoinHandle<()>>,
}

impl CloudflaredTunnel {
    pub async fn start(local_port: u16, startup_timeout: Duration) -> Result<Self, TunnelError> {
        let bin = find_cloudflared().ok_or(TunnelError::NotInstalled)?;
        let origin = format!("http://127.0.0.1:{local_port}");
        Self::start_with_command(bin, ["tunnel", "--url", origin.as_str()], startup_timeout).await
    }

    pub(crate) async fn start_with_command<P, I, S>(
        program: P,
        args: I,
        startup_timeout: Duration,
    ) -> Result<Self, TunnelError>
    where
        P: AsRef<OsStr>,
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| TunnelError::SpawnFailed(err.to_string()))?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| TunnelError::SpawnFailed("stderr 파이프를 열지 못했습니다.".to_string()))?;
        let mut lines = BufReader::new(stderr).lines();
        let mut recent_logs: VecDeque<String> = VecDeque::with_capacity(MAX_RECENT_LOGS);

        let found_url = tokio::time::timeout(startup_timeout, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(url) = extract_trycloudflare_url(&line) {
                    return Ok(url);
                }
                if recent_logs.len() == MAX_RECENT_LOGS {
                    recent_logs.pop_front();
                }
                recent_logs.push_back(line);
            }
            let detail = recent_logs.make_contiguous().join("\n");
            Err(TunnelError::ExitedEarly(detail))
        })
        .await;

        let public_url = match found_url {
            Ok(Ok(url)) => url,
            Ok(Err(err)) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                return Err(err);
            }
            Err(_) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                return Err(TunnelError::Timeout(startup_timeout));
            }
        };

        let (exit_tx, exit_rx) = oneshot::channel();
        // stderr 버퍼가 가득 차서 cloudflared가 멈추지 않도록 종료 시까지 계속 비웁니다.
        let drain_handle = tokio::spawn(async move {
            while let Ok(Some(_)) = lines.next_line().await {}
            let _ = exit_tx.send(());
        });

        Ok(Self {
            public_url,
            child: Some(child),
            exit_rx,
            drain_handle: Some(drain_handle),
        })
    }

    pub fn public_url(&self) -> &str {
        &self.public_url
    }

    pub async fn wait_unexpected_exit(&mut self) {
        let _ = (&mut self.exit_rx).await;
    }

    pub async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
        if let Some(handle) = self.drain_handle.take() {
            handle.abort();
        }
    }
}

impl Drop for CloudflaredTunnel {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
        if let Some(handle) = self.drain_handle.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_trycloudflare_url_from_log_line() {
        let line = "2026-12-25T01:56:00Z INF |  https://quick-brown-fox.trycloudflare.com  |";
        assert_eq!(
            extract_trycloudflare_url(line),
            Some("https://quick-brown-fox.trycloudflare.com".to_string())
        );
    }

    #[test]
    fn rejects_invalid_or_unrelated_urls() {
        assert_eq!(extract_trycloudflare_url("no url here"), None);
        assert_eq!(extract_trycloudflare_url("https://trycloudflare.com"), None);
        assert_eq!(extract_trycloudflare_url("https://example.com/test"), None);
    }

    #[test]
    fn windows_fallback_candidates_respect_order() {
        let candidates = windows_fallback_candidates(
            Some(OsStr::new(r"C:\Program Files (x86)")),
            Some(OsStr::new(r"C:\Program Files")),
        );
        assert_eq!(
            candidates,
            vec![
                PathBuf::from(r"C:\Program Files (x86)").join("cloudflared").join("cloudflared.exe"),
                PathBuf::from(r"C:\Program Files").join("cloudflared").join("cloudflared.exe"),
            ]
        );
        assert!(windows_fallback_candidates(None, None).is_empty());
        assert_eq!(
            windows_fallback_candidates(Some(OsStr::new("")), Some(OsStr::new(r"C:\PF"))).len(),
            1
        );
    }

    #[test]
    fn find_cloudflared_prefers_path_then_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let path_dir = tmp.path().join("bin");
        let fb_dir = tmp.path().join("fallback");
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&fb_dir).unwrap();

        let bin_name = if cfg!(windows) {
            "cloudflared.exe"
        } else {
            "cloudflared"
        };
        let path_bin = path_dir.join(bin_name);
        let fb_bin = fb_dir.join(bin_name);
        std::fs::write(&fb_bin, b"fb").unwrap();

        // PATH에 없을 때 fallback 사용
        let empty_path = OsStr::new("");
        assert_eq!(
            find_cloudflared_in(Some(empty_path), std::slice::from_ref(&fb_bin)),
            Some(fb_bin.clone())
        );

        // PATH에 있으면 PATH 우선
        std::fs::write(&path_bin, b"path").unwrap();
        let joined = env::join_paths([&path_dir]).unwrap();
        assert_eq!(
            find_cloudflared_in(Some(joined.as_os_str()), std::slice::from_ref(&fb_bin)),
            Some(path_bin)
        );

        // 둘 다 없으면 None
        assert_eq!(find_cloudflared_in(Some(empty_path), &[]), None);
    }

    #[test]
    fn not_installed_error_includes_os_instructions_and_private_alternative() {
        let msg = TunnelError::NotInstalled.to_string();
        assert!(msg.contains("brew install cloudflared"));
        assert!(msg.contains("winget install Cloudflare.cloudflared"));
        assert!(msg.contains("developers.cloudflare.com"));
        assert!(msg.contains("--private"));
    }

    #[tokio::test]
    async fn parses_url_and_cleans_up_child_process() {
        let mut tunnel = if cfg!(windows) {
            CloudflaredTunnel::start_with_command(
                "powershell",
                [
                    "-NoProfile",
                    "-Command",
                    "[Console]::Error.WriteLine('INF |  https://mock-qrop-tunnel.trycloudflare.com  |'); Start-Sleep -Seconds 30",
                ],
                Duration::from_secs(10),
            )
            .await
            .unwrap()
        } else {
            CloudflaredTunnel::start_with_command(
                "sh",
                [
                    "-c",
                    "echo 'INF |  https://mock-qrop-tunnel.trycloudflare.com  |' >&2; exec sleep 30",
                ],
                Duration::from_secs(10),
            )
            .await
            .unwrap()
        };

        assert_eq!(
            tunnel.public_url(),
            "https://mock-qrop-tunnel.trycloudflare.com"
        );
        tunnel.shutdown().await;
        assert!(tunnel.child.is_none());
    }

    #[tokio::test]
    async fn drop_kills_spawned_child_process() {
        let tunnel = if cfg!(windows) {
            CloudflaredTunnel::start_with_command(
                "powershell",
                [
                    "-NoProfile",
                    "-Command",
                    "[Console]::Error.WriteLine('INF |  https://mock-qrop-drop.trycloudflare.com  |'); Start-Sleep -Seconds 30",
                ],
                Duration::from_secs(10),
            )
            .await
            .unwrap()
        } else {
            CloudflaredTunnel::start_with_command(
                "sh",
                [
                    "-c",
                    "echo 'INF |  https://mock-qrop-drop.trycloudflare.com  |' >&2; exec sleep 30",
                ],
                Duration::from_secs(10),
            )
            .await
            .unwrap()
        };

        let pid = tunnel.child.as_ref().and_then(|c| c.id()).unwrap();
        drop(tunnel);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let alive = if cfg!(windows) {
            let output = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            text.contains(&pid.to_string())
        } else if cfg!(target_os = "linux") {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => {
                    // 좀비(Z) 상태는 커널에서 이미 종료된 프로세스입니다.
                    stat.rsplit_once(") ")
                        .and_then(|(_, rest)| rest.chars().next())
                        .map(|state| state != 'Z' && state != 'X')
                        .unwrap_or(true)
                }
                Err(_) => false,
            }
        } else {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        assert!(!alive, "expected child process {pid} to be terminated on drop");
    }
}
