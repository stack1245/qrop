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
    about = "별도 서버 없이 임시 링크와 QR 코드로 파일·폴더를 공유하는 CLI",
    after_help = "사용 예시:
  qrop ./report.pdf                          외부 망(public) 기본 공유 (1회, 5분)
  qrop ./report.pdf --private                같은 와이파이(LAN) 전용 공유
  qrop ./project-assets                      폴더 실시간 ZIP 스트리밍 공유
  qrop ./report.pdf --pin                    6자리 자동 PIN 인증 활성화
  qrop ./report.pdf --ui --pin 1234          웹 랜딩 페이지 + PIN 인증
  qrop ./report.pdf --downloads 3 --ttl 15m  다운로드 횟수·만료 시간 지정
  qrop ./report.pdf --no-qr                  URL 한 줄만 stdout 출력 (파이핑용)"
)]
pub struct Cli {
    /// 공유할 파일 또는 폴더 경로 (폴더는 실시간 zip 스트리밍)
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

    /// 접속 시 PIN 인증 활성화 (값 생략 시 6자리 숫자 자동 생성, 직접 지정 시 4~8자)
    #[arg(long, value_name = "CODE", value_parser = parse_pin_code)]
    pub pin: Option<Option<String>>,

    /// 브라우저용 다운로드 랜딩 페이지 표시 (기본값은 즉시 다운로드)
    #[arg(long)]
    pub ui: bool,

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

    pub fn resolve_pin(&self) -> Result<Option<String>, String> {
        match &self.pin {
            None => Ok(None),
            Some(Some(code)) => Ok(Some(code.clone())),
            Some(None) => Ok(Some(generate_pin()?)),
        }
    }
}

pub fn generate_pin() -> Result<String, String> {
    const RANGE: u32 = 1_000_000;
    const LIMIT: u32 = u32::MAX - (u32::MAX % RANGE);
    let mut buf = [0u8; 4];

    loop {
        getrandom::fill(&mut buf).map_err(|err| format!("PIN 난수를 생성하지 못했습니다: {err}"))?;
        let raw = u32::from_le_bytes(buf);
        if raw < LIMIT {
            return Ok(format!("{:06}", raw % RANGE));
        }
    }
}

pub fn parse_pin_code(input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Err("PIN 코드가 비어 있습니다. (4~8자 또는 값 생략 시 6자리 자동 생성)".to_string());
    }
    if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("PIN 코드에는 공백이나 제어 문자를 포함할 수 없습니다.".to_string());
    }
    let len = input.chars().count();
    if !(4..=8).contains(&len) {
        return Err(format!(
            "PIN 코드는 4~8자여야 합니다: 현재 {len}자"
        ));
    }
    Ok(input.to_string())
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
        assert!(cli.pin.is_none());
        assert!(!cli.ui);
        assert!(!cli.no_qr);
    }

    #[test]
    fn ui_flag_parsing() {
        let ui_only = Cli::try_parse_from(["qrop", "report.pdf", "--ui"]).unwrap();
        assert!(ui_only.ui);
        assert!(ui_only.pin.is_none());

        let ui_pin = Cli::try_parse_from(["qrop", "report.pdf", "--ui", "--pin", "1234"]).unwrap();
        assert!(ui_pin.ui);
        assert_eq!(ui_pin.pin, Some(Some("1234".to_string())));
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
    fn pin_parsing_and_auto_generation() {
        let auto_cli = Cli::try_parse_from(["qrop", "a.txt", "--pin", "--private"]).unwrap();
        assert_eq!(auto_cli.pin, Some(None));
        let generated = auto_cli.resolve_pin().unwrap().unwrap();
        assert_eq!(generated.len(), 6);
        assert!(generated.chars().all(|c| c.is_ascii_digit()));

        let explicit_4 = Cli::try_parse_from(["qrop", "a.txt", "--pin", "1234"]).unwrap();
        assert_eq!(explicit_4.pin, Some(Some("1234".to_string())));

        let explicit_8 = Cli::try_parse_from(["qrop", "a.txt", "--pin=abCD1234"]).unwrap();
        assert_eq!(explicit_8.pin, Some(Some("abCD1234".to_string())));

        for bad in ["", "123", "123456789", "12 34", "12\n34"] {
            assert!(parse_pin_code(bad).is_err(), "expected error for pin '{bad}'");
        }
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
