# Changelog

## [1.0.0] - 2026-12-25

무서버 로컬 CLI 완성판 릴리즈입니다. (별도 서버가 필요한 E2EE 릴레이는 범위에서 제외)

### Added
- `--ui` 선택적 웹 다운로드 랜딩 페이지 추가 (외부 리소스 없는 단일 HTML, 파일/폴더명·크기 또는 파일 수·남은 시간·남은 다운로드 횟수·다운로드 버튼 표시)
- `--ui` + `--pin` 통합 화면 지원 (PIN 검증 통과 전에는 `GET ?download=1`로도 파일 다운로드 불가)
- `CHANGELOG.md` 추가

### Changed
- `--help` 출력에 대표 사용 예시(`public`, `--private`, 폴더 zip, `--pin`, `--ui`, `--no-qr`) 보강
- `README.md`를 `v1.0.0` 기준 배지·설치 방법(Homebrew/Winget/Releases/Cargo)·보안 모델·한계/FAQ 중심으로 정비

## [0.2.0] - 2026-12-25

### Added
- 폴더 실시간 ZIP 스트리밍 전송 (`zip v9` `deflate-flate2-zlib-rs` + `tokio::io::duplex` + `SyncIoBridge`, 디스크 임시 파일 미사용)
  - 심볼릭 링크 기본 스킵, 상대 경로 정규화, 빈 폴더 안내 오류, EOF 기반 완료 판정
- `indicatif` 기반 실시간 전송 진행률 표시 (`stderr` 전용, `--no-qr` 및 비-TTY 환경 자동 숨김)
- `--pin [CODE]` 접속 PIN 인증 (값 생략 시 6자리 난수 자동 생성, 직접 지정 시 4~8자, 상수 시간 비교, 연속 5회 오답 시 `429 Too Many Requests` + `Retry-After: 10`)
- Windows `cloudflared` 기본 설치 경로 fallback 탐색 (`%ProgramFiles(x86)%` → `%ProgramFiles%`)

## [0.1.0] - 2026-12-25

### Added
- 단일 파일 임시 링크 + 터미널 QR 코드 공유 MVP 출시
- 기본 `public` 모드(`cloudflared` Quick Tunnel) 및 `--private`(LAN 자동 IPv4 탐지) 상호 배타 모드
- 128-bit URL-safe 난수 토큰, RFC 5987 UTF-8 `Content-Disposition`, `HEAD`/미리보기 봇/`Range: bytes=0-1`/중단 전송 중복 차감 방지
- 전송 완료 후 `1.5s` drain 유예, `Ctrl+C`/TTL/횟수 소진 Graceful Shutdown 및 자식 프로세스 자동 정리
- GitHub Actions 크로스 플랫폼(Linux x86_64, macOS x86_64/arm64, Windows x86_64) 릴리즈 및 `SHA256SUMS.txt` 생성 워크플로우
