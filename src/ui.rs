use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use crate::archive::{ShareKind, ShareTarget};
use crate::cli::ShareMode;
use crate::qr;
use crate::server::ShutdownReason;

pub struct TransferProgress {
    bar: ProgressBar,
    finished: bool,
}

impl TransferProgress {
    pub fn new(total_bytes: Option<u64>, no_qr: bool) -> Self {
        let show_bar = !no_qr && io::stderr().is_terminal();
        let bar = if !show_bar {
            ProgressBar::hidden()
        } else if let Some(total) = total_bytes {
            let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
            let style = ProgressStyle::with_template(
                "{spinner:.cyan} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=> ");
            pb.set_style(style);
            pb.enable_steady_tick(Duration::from_millis(100));
            pb
        } else {
            let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
            let style = ProgressStyle::with_template(
                "{spinner:.cyan} {bytes} 전송 중 ({bytes_per_sec})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_spinner());
            pb.set_style(style);
            pb.enable_steady_tick(Duration::from_millis(100));
            pb
        };

        Self {
            bar,
            finished: false,
        }
    }

    pub fn inc(&self, delta: u64) {
        self.bar.inc(delta);
    }

    pub fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            self.bar.finish_and_clear();
        }
    }
}

impl Drop for TransferProgress {
    fn drop(&mut self) {
        if !self.finished {
            self.bar.finish_and_clear();
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    if total == 0 {
        return "0s".to_string();
    }
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    let secs = total % 60;

    let mut out = String::new();
    if days > 0 {
        out.push_str(&format!("{days}d"));
    }
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if mins > 0 {
        out.push_str(&format!("{mins}m"));
    }
    if secs > 0 {
        out.push_str(&format!("{secs}s"));
    }
    out
}

fn format_target_summary(target: &ShareTarget) -> String {
    match target.kind {
        ShareKind::SingleFile { size } => format!("{} ({})", target.download_name, format_bytes(size)),
        ShareKind::Directory {
            file_count,
            total_uncompressed_bytes,
        } => format!(
            "{} (폴더 · {file_count}개 파일, 약 {}, 실시간 ZIP)",
            target.download_name,
            format_bytes(total_uncompressed_bytes)
        ),
    }
}

pub fn print_share_ready(
    url: &str,
    target: &ShareTarget,
    mode: ShareMode,
    max_downloads: usize,
    ttl: Duration,
    pin: Option<&str>,
    no_qr: bool,
) -> Result<(), String> {
    let mode_label = match mode {
        ShareMode::Public => "public (Cloudflare Quick Tunnel)",
        ShareMode::Private => "private (LAN)",
    };
    let target_label = format_target_summary(target);
    let ttl_label = format_duration(ttl);

    if no_qr {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{url}")
            .map_err(|err| format!("stdout 출력에 실패했습니다: {err}"))?;
        stdout
            .flush()
            .map_err(|err| format!("stdout 플러시에 실패했습니다: {err}"))?;

        let mut stderr = io::stderr().lock();
        let _ = writeln!(
            stderr,
            "대상: {target_label} | 모드: {mode_label} | 횟수: {max_downloads}회 | 만료: {ttl_label}"
        );
        if let Some(code) = pin {
            let _ = writeln!(stderr, "PIN: {code}");
        }
        let _ = writeln!(stderr, "수신 완료까지 터미널과 PC를 켜 두세요. (종료: Ctrl+C)");
        return Ok(());
    }

    let qr_text = qr::render_terminal_qr(url)?;
    let mut stdout = io::stdout().lock();
    let mut res = writeln!(stdout, "{qr_text}")
        .and_then(|_| writeln!(stdout))
        .and_then(|_| writeln!(stdout, "URL:  {url}"))
        .and_then(|_| writeln!(stdout, "대상: {target_label}"))
        .and_then(|_| writeln!(stdout, "모드: {mode_label}"))
        .and_then(|_| writeln!(stdout, "제한: 최대 {max_downloads}회 다운로드 / {ttl_label} 후 만료"));
    if let Some(code) = pin {
        res = res.and_then(|_| writeln!(stdout, "PIN:  {code}"));
    }
    res.and_then(|_| writeln!(stdout, "수신 완료까지 터미널과 PC를 켜 두세요. (종료: Ctrl+C)"))
        .and_then(|_| stdout.flush())
        .map_err(|err| format!("stdout 출력에 실패했습니다: {err}"))?;
    Ok(())
}

pub fn print_shutdown_notice(reason: ShutdownReason, completed: usize, max_downloads: usize) {
    match reason {
        ShutdownReason::DownloadsComplete => {
            eprintln!("모든 다운로드({completed}/{max_downloads})가 완료되어 공유를 종료합니다.");
        }
        ShutdownReason::TtlExpired => {
            eprintln!("만료 시간이 지나 공유를 종료합니다. (완료: {completed}/{max_downloads})");
        }
        ShutdownReason::Interrupted => {
            eprintln!("사용자 요청으로 공유를 종료합니다. (완료: {completed}/{max_downloads})");
        }
        ShutdownReason::TunnelExited => {
            eprintln!("cloudflared 터널이 예기치 않게 종료되어 공유를 중단합니다.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1_572_864), "1.5 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn formats_duration_compactly() {
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::from_secs(300)), "5m");
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h");
    }

    #[test]
    fn hidden_progress_does_not_panic() {
        let mut p = TransferProgress::new(Some(100), true);
        p.inc(50);
        p.finish();

        let mut s = TransferProgress::new(None, true);
        s.inc(25);
        s.finish();
    }
}
