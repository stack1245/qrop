# qrop

[![Release](https://img.shields.io/github/actions/workflow/status/stack1245/qrop/release.yml?style=flat-square&label=release)](https://github.com/stack1245/qrop/actions/workflows/release.yml) [![Latest Release](https://img.shields.io/github/v/release/stack1245/qrop?style=flat-square)](https://github.com/stack1245/qrop/releases/latest) [![License](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

별도 서버나 계정 없이 터미널 한 줄로 로컬 파일이나 폴더를 임시 링크와 QR 코드로 공유하고, 다운로드 횟수 소진 또는 만료 시간(TTL) 도달 시 자동 종료되는 무서버 Rust CLI 도구입니다.

## 주요 기능

- **기본 외부 공유(`public`) / LAN 공유(`--private`)**: `cloudflared` Quick Tunnel로 즉시 외부 HTTPS 링크를 생성하고, 같은 와이파이 내부 전용 공유는 `--private`로 전환합니다.
- **폴더 실시간 ZIP 스트리밍**: 디스크에 임시 파일을 만들지 않고 `<폴더명>.zip`으로 스트리밍 전송합니다(심볼릭 링크 스킵, 상대 경로 정규화).
- **접속 PIN 인증(`--pin [CODE]`)**: 생략 시 6자리 난수 자동 생성, 직접 지정 시 4~8자. 상수 시간 비교 및 연속 5회 오답 시 일시 차단(`429`).
- **선택적 웹 랜딩 페이지(`--ui`)**: 외부 리소스 없는 모바일 친화적 단일 HTML로 파일/폴더 정보·남은 횟수·남은 시간·다운로드 버튼을 표시하며, `--pin`과 자연스럽게 통합됩니다.
- **실시간 전송 진행률**: `indicatif`으로 `stderr`에 진행 바/속도/ETA(폴더는 스피너/속도)를 표시합니다(`--no-qr` 및 비-TTY 자동 숨김).
- **안전한 횟수 집계 & 파일명 처리**: `HEAD`, `Range: bytes=0-1` 소량 프로브, 링크 미리보기 봇 UA, 단순 랜딩 조회, 오답 PIN, 중단된 전송은 차감하지 않습니다. 한글·공백·특수문자 파일명은 RFC 5987(`filename*=UTF-8''...`)로 인코딩합니다.
- **깔끔한 종료**: 완료 후 `1.5s` drain 유예 뒤 HTTP 서버와 `cloudflared` 자식 프로세스를 순서대로 정리합니다.

## 설치

### Homebrew (macOS / Linux)

```shell
brew install stack1245/tap/qrop
```

### Winget (Windows)

```shell
winget install stack1245.qrop
```

### GitHub Releases (사전 빌드 바이너리)

OS/아키텍처에 맞는 아카이브를 [GitHub Releases](https://github.com/stack1245/qrop/releases/latest)에서 내려받아 `PATH`에 배치하세요.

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

### `cloudflared` 요구 사항 (`public` 모드)

- macOS: `brew install cloudflared` (`brew install stack1245/tap/qrop` 시 자동 설치)
- Windows: `winget install Cloudflare.cloudflared` (`PATH` 미등록 시 `%ProgramFiles(x86)%\cloudflared\cloudflared.exe`, `%ProgramFiles%\cloudflared\cloudflared.exe` 자동 탐색)
- Linux: <https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/>

`cloudflared`가 없어도 `--private` 모드는 즉시 사용할 수 있습니다.

## 사용법

```shell
# 기본: 외부 망(public) 공유, 1회 다운로드, 5분 만료
qrop ./report.pdf

# 같은 와이파이(LAN) 전용 공유
qrop ./report.pdf --private

# 폴더 실시간 ZIP 스트리밍 공유 (<폴더명>.zip)
qrop ./project-assets

# 다운로드 횟수 및 만료 시간 지정
qrop ./report.pdf --downloads 3 --ttl 15m

# 접속 PIN 인증 (값 생략 시 6자리 자동 생성, 직접 지정 시 4~8자)
qrop ./report.pdf --pin
qrop ./report.pdf --pin 1234

# 웹 다운로드 랜딩 페이지 활성화 (PIN과 조합 가능)
qrop ./report.pdf --ui
qrop ./report.pdf --ui --pin 1234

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
| `--ui` | `false` | 브라우저용 다운로드 랜딩 페이지 표시 (기본값은 즉시 다운로드) |
| `--host <IP>` | 자동 | `--private` 시 바인딩/표시 IP 수동 지정 (`--interface`와 상호 배타) |
| `--interface <NAME>` | 자동 | `--private` 시 사용할 네트워크 인터페이스 지정 (`--host`와 상호 배타) |
| `--port <PORT>` | `0` | 로컬 바인딩 포트 지정 (`0`은 자동 할당) |
| `--no-qr` | `false` | QR·진행률 생략, `stdout`에 URL 한 줄만 출력 (`PIN`/안내는 `stderr`) |

## 보안 모델

- **단일 대상 격리**: 지정된 파일 또는 폴더 외의 경로는 열지 않으며, 토큰 불일치나 다른 경로는 모두 `404 Not Found`를 반환합니다.
- **추측 불가 토큰**: 128-bit 난수 URL-safe 토큰을 생성하고 상수 시간 비교로 검증합니다.
- **폴더 zip 보안**: 심볼릭 링크를 기본 스킵해 무한 루프·외부 경로 유출을 차단하고, zip 내부 엔트리는 정규화된 상대 경로만 기록합니다.
- **PIN 브루트포스 완화**: `POST` 입력값을 상수 시간 비교로 검증하며 연속 5회 오답 시 `429 Too Many Requests`(`Retry-After: 10`)로 일시 차단합니다. `--pin` 사용 시 `GET ?download=1`로는 절대 파일을 내려주지 않습니다.
- **최소 노출**: `public` 모드에서 로컬 HTTP 서버는 `127.0.0.1:<port>`에만 바인딩하고, 모든 HTML 응답에는 `default-src 'none'; style-src 'unsafe-inline'; form-action 'self'` CSP와 `Cache-Control: no-store`를 적용합니다.

## 한계 및 FAQ

- **터미널/PC를 켜 두어야 하나요?** 예. 별도 서버에 파일을 업로드하지 않고 내 PC에서 직접 스트리밍하므로 수신 완료까지 프로세스가 실행 중이어야 합니다.
- **`public` 모드에 `cloudflared`가 필수인가요?** 예. Cloudflare Quick Tunnel 생성을 위해 필요합니다. 같은 와이파이 내 전송은 `--private`로 `cloudflared` 없이 즉시 사용할 수 있습니다.
- **Quick Tunnel 제약 사항**: 동시 in-flight 요청 수 제한이 있으며 업타임이 보장되지 않습니다. 대량·상시 배포 목적에는 적합하지 않습니다.
- **별도 릴레이 서버 / E2EE 릴레이**: `v1.0.0`은 무서버 로컬 CLI 완성판이며, 외부 릴레이 서버가 필요한 기능은 범위에서 제외되어 있습니다.
- **진행률이 보이지 않아요**: `--no-qr`을 지정했거나 `stderr`가 TTY가 아닌 환경에서는 파이핑 출력을 보호하기 위해 진행률이 자동 숨김 처리됩니다.

## 개발 및 검증

```shell
cargo check --locked
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build
```

변경 이력은 [CHANGELOG.md](CHANGELOG.md)에서 확인할 수 있습니다.

## 라이선스

[MIT](LICENSE)
