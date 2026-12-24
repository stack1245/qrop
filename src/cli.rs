use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareMode {
    Public,
    Private,
}

#[derive(Debug, Parser)]
#[command(
    name = "qrop",
    version,
    about = "별도 서버 없이 임시 링크와 QR 코드로 파일을 공유하는 CLI"
)]
pub struct Cli {
    /// 공유할 단일 파일 경로 (Phase 1은 단일 파일만 지원)
    pub path: PathBuf,

    /// Cloudflare Quick Tunnel로 외부 HTTPS URL 생성 (기본값, --private와 상호 배타)
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// 외부 터널 없이 같은 와이파이(LAN) 내부에서만 공유 (--public과 상호 배타)
    #[arg(long, conflicts_with = "public")]
    pub private: bool,

    /// 최대 다운로드 허용 횟수 (1 이상)
    #[arg(long, default_value_t = 1, value_parser = parse_downloads)]
    pub downloads: usize,

    /// 공유 만료 시간 (예: 90s, 5m, 1h, 1m30s)
    #[arg(long, default_value = "5m", value_parser = parse_duration)]
    pub ttl: Duration,

    /// --private 시 바인딩/표시할 IP 수동 지정
    #[arg(long, requires = "private", conflicts_with = "interface")]
    pub host: Option<IpAddr>,

    /// --private 시 사용할 네트워크 인터페이스 이름 수동 지정
    #[arg(long, requires = "private", conflicts_with = "host")]
    pub interface: Option<String>,

    /// 로컬 바인딩 포트 지정 (0이면 자동 할당)
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// QR 코드 출력을 생략하고 stdout에 URL 한 줄만 출력
    #[arg(long)]
    pub no_qr: bool,
}

impl Cli {
    pub fn mode(&self) -> ShareMode {
        if self.private {
            ShareMode::Private
        } else {
            ShareMode::Public
        }
    }
}

pub fn parse_downloads(input: &str) -> Result<usize, String> {
    let trimmed = input.trim();
    let count: usize = trimmed
        .parse()
        .map_err(|_| format!("유효하지 않은 다운로드 횟수입니다: '{input}' (1 이상의 정수 필요)"))?;
    if count == 0 {
        return Err("다운로드 횟수는 1 이상이어야 합니다.".to_string());
    }
    Ok(count)
}

pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("만료 시간이 비어 있습니다. 예: 90s, 5m, 1h".to_string());
    }

    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    let mut total_secs: u64 = 0;
    let mut parsed_any = false;

    while idx < bytes.len() {
        let num_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == num_start {
            return Err(format!(
                "잘못된 만료 시간 형식입니다: '{input}' (예: 90s, 5m, 1h, 1m30s)"
            ));
        }
        let value_str = &trimmed[num_start..idx];
        let value: u64 = value_str
            .parse()
            .map_err(|_| format!("만료 시간 숫자가 너무 큽니다: '{value_str}'"))?;

        if idx >= bytes.len() {
            return Err(format!(
                "만료 시간 단위가 누락되었습니다: '{input}' (지원 단위: s, m, h, d)"
            ));
        }

        let unit = bytes[idx].to_ascii_lowercase();
        idx += 1;
        let multiplier: u64 = match unit {
            b's' => 1,
            b'm' => 60,
            b'h' => 3_600,
            b'd' => 86_400,
            _ => {
                return Err(format!(
                    "지원하지 않는 만료 시간 단위입니다: '{}' (지원 단위: s, m, h, d)",
                    unit as char
                ));
            }
        };

        let segment_secs = value
            .checked_mul(multiplier)
            .ok_or_else(|| format!("만료 시간이 허용 범위를 초과했습니다: '{input}'"))?;
        total_secs = total_secs
            .checked_add(segment_secs)
            .ok_or_else(|| format!("만료 시간이 허용 범위를 초과했습니다: '{input}'"))?;
        parsed_any = true;
    }

    if !parsed_any || total_secs == 0 {
        return Err("만료 시간은 0초보다 커야 합니다.".to_string());
    }

    Ok(Duration::from_secs(total_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_is_public() {
        let cli = Cli::try_parse_from(["qrop", "report.pdf"]).unwrap();
        assert_eq!(cli.mode(), ShareMode::Public);
        assert_eq!(cli.downloads, 1);
        assert_eq!(cli.ttl, Duration::from_secs(300));
        assert_eq!(cli.port, 0);
        assert!(!cli.no_qr);
    }

    #[test]
    fn explicit_public_and_private_modes() {
        let pub_cli = Cli::try_parse_from(["qrop", "report.pdf", "--public"]).unwrap();
        assert_eq!(pub_cli.mode(), ShareMode::Public);

        let priv_cli = Cli::try_parse_from(["qrop", "report.pdf", "--private"]).unwrap();
        assert_eq!(priv_cli.mode(), ShareMode::Private);
    }

    #[test]
    fn public_and_private_conflict() {
        let err = Cli::try_parse_from(["qrop", "report.pdf", "--public", "--private"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn downloads_validation() {
        assert!(Cli::try_parse_from(["qrop", "report.pdf", "--downloads", "0"]).is_err());
        let cli = Cli::try_parse_from(["qrop", "report.pdf", "--downloads", "3"]).unwrap();
        assert_eq!(cli.downloads, 3);
    }

    #[test]
    fn host_and_interface_require_private_and_conflict() {
        assert!(Cli::try_parse_from(["qrop", "a.txt", "--host", "192.168.0.10"]).is_err());
        assert!(Cli::try_parse_from(["qrop", "a.txt", "--interface", "eth0"]).is_err());
        assert!(Cli::try_parse_from([
            "qrop",
            "a.txt",
            "--private",
            "--host",
            "192.168.0.10",
            "--interface",
            "eth0"
        ])
        .is_err());

        let with_host =
            Cli::try_parse_from(["qrop", "a.txt", "--private", "--host", "192.168.0.10"]).unwrap();
        assert_eq!(with_host.host, Some("192.168.0.10".parse().unwrap()));

        let with_iface =
            Cli::try_parse_from(["qrop", "a.txt", "--private", "--interface", "eth0"]).unwrap();
        assert_eq!(with_iface.interface.as_deref(), Some("eth0"));
    }

    #[test]
    fn parse_duration_valid_cases() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_duration("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(
            parse_duration("2h15m5s").unwrap(),
            Duration::from_secs(2 * 3600 + 15 * 60 + 5)
        );
        assert_eq!(parse_duration(" 5M ").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn parse_duration_invalid_cases() {
        for bad in ["", "   ", "0s", "0m0s", "30", "-10s", "5w", "abc", "1m2"] {
            assert!(parse_duration(bad).is_err(), "expected error for '{bad}'");
        }
    }
}
