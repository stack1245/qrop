# qrop

별도 서버나 계정 없이 터미널 한 줄로 로컬 파일이나 폴더를 임시 링크와 QR 코드로 공유하고, 다운로드 횟수 소진 또는 만료 시간(TTL) 도달 시 자동 종료되는 Rust CLI 도구입니다. 현재 Phase 2(`v0.2.0`) 기준 기능을 제공합니다.

## 주요 기능

- 기본값으로 `cloudflared` Quick Tunnel 기반 외부 HTTPS 공유(`public`)를 사용하며, `--private`로 같은 와이파이(LAN) 전용 공유로 전환할 수 있습니다.
- 단일 파일은 물론 폴더를 디스크 임시 파일 없이 실시간 ZIP으로 스트리밍(`GET`) 전송합니다.
- 128-bit 난수 URL-safe 토큰과 선택적 `--pin [CODE]` 인증(상수 시간 비교, 연속 5회 오답 시 일시 차단)을 지원합니다.
- 순수 CLI 출력으로 스크롤백에 QR 코드·URL·PIN을 남기며, `--no-qr` 지정 시 `stdout`에 URL 한 줄만 출력해 파이핑할 수 있습니다.
- `indicatif` 기반 실시간 전송 진행률(단일 파일: 진행 바/속도/ETA, 폴더 zip: 스피너/속도)을 `stderr`에 표시합니다(`--no-qr` 및 비-TTY 환경 자동 숨김).
- `HEAD` 요청, `Range: bytes=0-1` 소량 프로브, 알려진 링크 미리보기 봇 User-Agent, 오답 PIN, 전송 중단 요청으로 다운로드 횟수가 먼저 소진되지 않습니다.
- 한글·공백·특수문자 파일명과 폴더명(`<폴더명>.zip`)에 RFC 5987(`filename*=UTF-8''...`) `Content-Disposition` 헤더를 적용합니다.
- 종료·만료·`Ctrl+C` 시 `1.5s` drain 유예 후 HTTP 서버와 `cloudflared` 자식 프로세스를 순서대로 정리합니다.

## 요구 사항

- Rust 툴체인 (`cargo`, `rustc`) — 소스 빌드 시 필요
- `public` 모드(기본값) 사용 시 `cloudflared`:
  - macOS: `brew install cloudflared`
  - Windows: `winget install Cloudflare.cloudflared` (`PATH`에 없어도 `%ProgramFiles(x86)%\cloudflared\cloudflared.exe`, `%ProgramFiles%\cloudflared\cloudflared.exe` 기본 설치 경로를 자동 탐색)
  - Linux: <https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/>

`cloudflared`가 없어도 `--private` 모드는 즉시 사용할 수 있습니다.

## 빌드 및 설치

### GitHub Releases (사전 빌드 바이너리)

OS/아키텍처에 맞는 아카이브를 [GitHub Releases](https://github.com/stack1245/qrop/releases)에서 내려받아 `PATH`에 배치하세요.

- Linux (x86_64): `qrop-x86_64-unknown-linux-gnu.tar.gz`
- macOS (Apple Silicon): `qrop-aarch64-apple-darwin.tar.gz`
- macOS (Intel): `qrop-x86_64-apple-darwin.tar.gz`
- Windows (x86_64): `qrop-x86_64-pc-windows-msvc.zip`

### Cargo 설치 / 로컬 빌드

```shell
cargo install --git https://github.com/stack1245/qrop

# 또는 로컬 소스에서 빌드
cargo build --release
cargo install --path .
```

## 사용법

```shell
# 기본: 외부 망(public) 공유, 1회 다운로드, 5분 만료
qrop ./report.pdf

# 폴더 실시간 ZIP 스트리밍 공유 (<폴더명>.zip)
qrop ./project-assets

# public 명시 (기본 동작과 동일)
qrop ./report.pdf --public

# 같은 와이파이(LAN) 전용 공유
qrop ./report.pdf --private

# 다운로드 횟수 및 만료 시간 지정
qrop ./report.pdf --downloads 3 --ttl 15m

# 접속 PIN 인증 (값 생략 시 6자리 숫자 난수 자동 생성, 직접 지정 시 4~8자)
qrop ./report.pdf --pin
qrop ./report.pdf --pin 1234

# --private 모드에서 IP 또는 인터페이스 수동 지정
qrop ./report.pdf --private --host 192.168.0.10
qrop ./report.pdf --private --interface "Wi-Fi"

# 스크립트 파이핑용 URL만 stdout 출력 (PIN·부가 안내는 stderr로 분리)
qrop ./report.pdf --pin --no-qr
```

### CLI 옵션

| 옵션 | 기본값 | 설명 |
| --- | --- | --- |
| `<PATH>` | 필수 | 공유할 파일 또는 폴더 경로 (폴더는 실시간 `<폴더명>.zip` 스트리밍) |
| `--public` | 기본값 | `cloudflared` Quick Tunnel로 외부 HTTPS URL 생성 (`--private`와 상호 배타) |
| `--private` | `false` | 외부 터널 없이 LAN 전용으로 공유 (`--public`과 상호 배타) |
| `--downloads <N>` | `1` | 최대 다운로드 허용 횟수 (1 이상) |
| `--ttl <DURATION>` | `5m` | 만료 시간 (`90s`, `5m`, `1h`, `1d`, `1m30s` 등) |
| `--pin [CODE]` | 없음 | 접속 PIN 인증 활성화 (생략 시 6자리 자동 생성, 직접 지정 시 4~8자) |
| `--host <IP>` | 자동 | `--private` 시 바인딩/표시 IP 수동 지정 (`--interface`와 상호 배타) |
| `--interface <NAME>` | 자동 | `--private` 시 사용할 네트워크 인터페이스 지정 (`--host`와 상호 배타) |
| `--port <PORT>` | `0` | 로컬 바인딩 포트 지정 (`0`은 자동 할당) |
| `--no-qr` | `false` | QR·진행률 생략, `stdout`에 URL 한 줄만 출력 (`PIN`/안내는 `stderr`) |

## 보안 및 동작 특성

- 지정된 단일 파일 또는 폴더 외의 경로는 절대 열지 않으며, 토큰이 다르거나 잘못된 모든 경로는 `404 Not Found`를 반환합니다.
- 폴더 zip 스트리밍 시 심볼릭 링크는 기본 스킵하고, 엔트리 경로는 정규화된 상대 경로만 기록합니다. 빈 폴더는 안내 후 종료합니다.
- `--pin` 사용 시 외부 리소스 없는 단일 HTML 폼을 제공하며, `POST` 입력값을 상수 시간 비교로 검증하고 연속 5회 오답 시 `429 Too Many Requests`로 일시 차단합니다.
- 스트리밍 zip은 `Content-Length`가 없는 청크 응답이므로 EOF 도달 시점에 완료로 집계하며, 단일 파일은 전체 바이트 전달 시점에 집계합니다.
- 다운로드 허용 횟수를 모두 소진한 뒤 들어오는 요청은 `410 Gone`을 반환하고, `1.5s` drain 유예 후 Graceful Shutdown으로 종료됩니다.
- `--private` 자동 탐지 시 루프백, 링크로컬, VMware/Hyper-V/WSL/Docker/VPN 계열 가상 어댑터를 후순위로 두어 실제 LAN IPv4를 우선 선택합니다.
- `public` 모드에서는 로컬 HTTP 서버를 `127.0.0.1:<port>`에만 바인딩하고 `cloudflared`를 통해 외부에 노출합니다.

## 개발 및 검증

```shell
cargo check --locked
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build
```

## 향후 계획 (Phase 3)

- 일반 웹 랜딩(`--ui`), E2EE 릴레이 서버, 릴리즈 자동화 도구
