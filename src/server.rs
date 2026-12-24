use std::io::SeekFrom;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use futures_core::Stream;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;
use tokio_util::io::ReaderStream;

use crate::archive::FileMeta;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    DownloadsComplete,
    TtlExpired,
    Interrupted,
    TunnelExited,
}

pub struct AppState {
    pub file: FileMeta,
    pub content_disposition: String,
    pub token: String,
    pub max_downloads: usize,
    completed_downloads: AtomicUsize,
    shutdown_tx: watch::Sender<Option<ShutdownReason>>,
}

impl AppState {
    pub fn new(
        file: FileMeta,
        token: String,
        max_downloads: usize,
        shutdown_tx: watch::Sender<Option<ShutdownReason>>,
    ) -> Self {
        let content_disposition = build_content_disposition(&file.file_name);
        Self {
            file,
            content_disposition,
            token,
            max_downloads,
            completed_downloads: AtomicUsize::new(0),
            shutdown_tx,
        }
    }

    pub fn is_exhausted(&self) -> bool {
        self.completed_downloads.load(Ordering::Acquire) >= self.max_downloads
    }

    pub fn completed_count(&self) -> usize {
        self.completed_downloads.load(Ordering::Acquire)
    }

    pub fn record_completed_download(&self) -> usize {
        let previous = self.completed_downloads.fetch_add(1, Ordering::AcqRel);
        let new_count = previous + 1;
        if new_count <= self.max_downloads {
            eprintln!("다운로드 완료 ({new_count}/{})", self.max_downloads);
        }
        if new_count >= self.max_downloads {
            self.shutdown_tx.send_if_modified(|current| {
                if current.is_none() {
                    *current = Some(ShutdownReason::DownloadsComplete);
                    true
                } else {
                    false
                }
            });
        }
        new_count
    }
}

pub fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| format!("난수 토큰을 생성하지 못했습니다: {err}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn build_content_disposition(filename: &str) -> String {
    let mut fallback = String::with_capacity(filename.len());
    for ch in filename.chars() {
        let code = ch as u32;
        if (0x20..=0x7E).contains(&code) && ch != '"' && ch != '\\' && ch != '/' {
            fallback.push(ch);
        } else {
            fallback.push('_');
        }
    }
    let fallback_trimmed = fallback.trim();
    let safe_fallback = if fallback_trimmed.is_empty()
        || fallback_trimmed
            .chars()
            .all(|c| c == '.' || c == '_' || c == ' ')
    {
        "download"
    } else {
        fallback_trimmed
    };

    let mut encoded = String::with_capacity(filename.len() * 3);
    for &byte in filename.as_bytes() {
        if is_rfc5987_attr_char(byte) {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }

    format!("attachment; filename=\"{safe_fallback}\"; filename*=UTF-8''{encoded}")
}

fn is_rfc5987_attr_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'&'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub fn is_preview_bot(user_agent: Option<&str>) -> bool {
    let Some(ua) = user_agent else {
        return false;
    };
    let lower = ua.to_ascii_lowercase();
    if lower.starts_with("whatsapp/") {
        return true;
    }
    const BOT_MARKERS: &[&str] = &[
        "slackbot",
        "discordbot",
        "facebookexternalhit",
        "facebot",
        "twitterbot",
        "telegrambot",
        "kakaotalk-scrap",
        "linkedinbot",
        "skypeuripreview",
        "mattermost-bot",
        "pinterestbot",
        "embedly",
        "quora link preview",
        "vkshare",
        "line-poker",
    ];
    BOT_MARKERS.iter().any(|marker| lower.contains(marker))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeParseResult {
    Valid { start: u64, end: u64 },
    Unsatisfiable,
    Ignore,
}

fn parse_single_range(raw: &str, total_size: u64) -> RangeParseResult {
    let trimmed = raw.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return RangeParseResult::Ignore;
    };

    // 다중 범위 요청은 단순화를 위해 RFC 9110에 따라 무시하고 전체 200 OK로 응답합니다.
    if spec.contains(',') {
        return RangeParseResult::Ignore;
    }

    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeParseResult::Ignore;
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if total_size == 0 {
        return RangeParseResult::Unsatisfiable;
    }

    match (start_str.is_empty(), end_str.is_empty()) {
        (true, true) => RangeParseResult::Ignore,
        (true, false) => {
            let Ok(suffix_len) = end_str.parse::<u64>() else {
                return RangeParseResult::Ignore;
            };
            if suffix_len == 0 {
                return RangeParseResult::Unsatisfiable;
            }
            let start = total_size.saturating_sub(suffix_len);
            RangeParseResult::Valid {
                start,
                end: total_size - 1,
            }
        }
        (false, true) => {
            let Ok(start) = start_str.parse::<u64>() else {
                return RangeParseResult::Ignore;
            };
            if start >= total_size {
                return RangeParseResult::Unsatisfiable;
            }
            RangeParseResult::Valid {
                start,
                end: total_size - 1,
            }
        }
        (false, false) => {
            let (Ok(start), Ok(end)) = (start_str.parse::<u64>(), end_str.parse::<u64>()) else {
                return RangeParseResult::Ignore;
            };
            if start >= total_size || start > end {
                return RangeParseResult::Unsatisfiable;
            }
            let clamped_end = end.min(total_size - 1);
            RangeParseResult::Valid {
                start,
                end: clamped_end,
            }
        }
    }
}

struct CountingStream<S> {
    inner: S,
    expected_bytes: u64,
    sent_bytes: u64,
    counts_toward_limit: bool,
    finished: bool,
    state: Arc<AppState>,
}

impl<S> CountingStream<S> {
    fn new(inner: S, expected_bytes: u64, counts_toward_limit: bool, state: Arc<AppState>) -> Self {
        Self {
            inner,
            expected_bytes,
            sent_bytes: 0,
            counts_toward_limit,
            finished: false,
            state,
        }
    }
}

impl<S> Stream for CountingStream<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.sent_bytes = self.sent_bytes.saturating_add(chunk.len() as u64);
                // hyper가 Content-Length 도달 후 EOF poll을 생략할 수 있으므로
                // 전체 바이트가 전달되는 시점에도 완료를 판정합니다.
                if !self.finished && self.counts_toward_limit && self.sent_bytes == self.expected_bytes
                {
                    self.finished = true;
                    self.state.record_completed_download();
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.finished = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                if !self.finished && self.counts_toward_limit && self.sent_bytes == self.expected_bytes
                {
                    self.finished = true;
                    self.state.record_completed_download();
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/{token}", get(handle_get).head(handle_head))
        .fallback(handle_not_found)
        .with_state(state)
}

async fn handle_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

fn attach_common_headers(headers: &mut HeaderMap, state: &AppState, content_length: u64) {
    if let Ok(val) = HeaderValue::from_str(&state.file.mime_type) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    if let Ok(val) = HeaderValue::from_str(&state.content_disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

async fn handle_head(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    if !constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.is_exhausted() {
        return StatusCode::GONE.into_response();
    }

    let mut headers = HeaderMap::new();
    attach_common_headers(&mut headers, &state, state.file.size);
    (StatusCode::OK, headers, Body::empty()).into_response()
}

async fn handle_get(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req_headers: HeaderMap,
) -> Response {
    if !constant_time_eq(token.as_bytes(), state.token.as_bytes()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.is_exhausted() {
        return StatusCode::GONE.into_response();
    }

    let user_agent = req_headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    if is_preview_bot(user_agent) {
        return (
            StatusCode::FORBIDDEN,
            "링크 미리보기 요청은 다운로드 횟수 보호를 위해 차단됩니다.",
        )
            .into_response();
    }

    let file_size = state.file.size;
    let range_result = req_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_single_range(raw, file_size));

    let mut file = match File::open(&state.file.path).await {
        Ok(f) => f,
        Err(err) => {
            eprintln!("파일 열기 실패 '{}': {err}", state.file.path.display());
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "공유 대상 파일을 열 수 없습니다.",
            )
                .into_response();
        }
    };

    match range_result {
        Some(RangeParseResult::Unsatisfiable) => {
            let mut headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(&format!("bytes */{file_size}")) {
                headers.insert(header::CONTENT_RANGE, val);
            }
            (StatusCode::RANGE_NOT_SATISFIABLE, headers, Body::empty()).into_response()
        }
        Some(RangeParseResult::Valid { start, end }) => {
            if let Err(err) = file.seek(SeekFrom::Start(start)).await {
                eprintln!("파일 탐색 실패 '{}': {err}", state.file.path.display());
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "파일 범위를 읽을 수 없습니다.",
                )
                    .into_response();
            }

            let len = end - start + 1;
            let is_tiny_probe = start == 0 && end <= 1 && file_size > 2;
            let counts_toward_limit = (end + 1 == file_size) && !is_tiny_probe;

            let reader_stream = ReaderStream::new(file.take(len));
            let counting_stream =
                CountingStream::new(reader_stream, len, counts_toward_limit, Arc::clone(&state));

            let mut headers = HeaderMap::new();
            attach_common_headers(&mut headers, &state, len);
            if let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{file_size}")) {
                headers.insert(header::CONTENT_RANGE, val);
            }
            (
                StatusCode::PARTIAL_CONTENT,
                headers,
                Body::from_stream(counting_stream),
            )
                .into_response()
        }
        None | Some(RangeParseResult::Ignore) => {
            let reader_stream = ReaderStream::new(file);
            let counting_stream =
                CountingStream::new(reader_stream, file_size, true, Arc::clone(&state));

            let mut headers = HeaderMap::new();
            attach_common_headers(&mut headers, &state, file_size);
            (StatusCode::OK, headers, Body::from_stream(counting_stream)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use std::io::Write;
    use tower::ServiceExt;

    fn setup_app(
        file_name: &str,
        content: &[u8],
        max_downloads: usize,
    ) -> (
        tempfile::TempDir,
        Router,
        Arc<AppState>,
        watch::Receiver<Option<ShutdownReason>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file_name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content).unwrap();

        let meta = crate::archive::inspect_single_file(&path).unwrap();
        let (tx, rx) = watch::channel(None);
        let token = generate_token().unwrap();
        let state = Arc::new(AppState::new(meta, token, max_downloads, tx));
        let router = build_router(Arc::clone(&state));
        (dir, router, state, rx)
    }

    #[test]
    fn generates_url_safe_128bit_plus_token() {
        let t1 = generate_token().unwrap();
        let t2 = generate_token().unwrap();
        assert!(t1.len() >= 22);
        assert_ne!(t1, t2);
        assert!(t1
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn encodes_content_disposition_rfc5987() {
        let ascii = build_content_disposition("report.pdf");
        assert_eq!(
            ascii,
            "attachment; filename=\"report.pdf\"; filename*=UTF-8''report.pdf"
        );

        let korean = build_content_disposition("한글 보고서.pdf");
        assert!(korean.starts_with("attachment; filename=\""));
        assert!(korean.contains("filename*=UTF-8''%ED%95%9C%EA%B8%80%20%EB%B3%B4%EA%B3%A0%EC%84%9C.pdf"));

        let tricky = build_content_disposition("a\"b\\c/d.txt");
        assert!(tricky.contains("filename=\"a_b_c_d.txt\""));
        assert!(tricky.contains("filename*=UTF-8''a%22b%5Cc%2Fd.txt"));
    }

    #[tokio::test]
    async fn invalid_token_and_other_paths_return_404() {
        let (_dir, app, state, rx) = setup_app("sample.txt", b"hello world", 1);

        for uri in [
            "/".to_string(),
            "/wrong-token".to_string(),
            format!("/{}/extra", state.token),
        ] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);
    }

    #[tokio::test]
    async fn head_request_does_not_consume_download() {
        let (_dir, app, state, rx) = setup_app("한글 파일.txt", b"abcdef1234", 1);

        let req = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "10");
        assert!(resp.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("filename*=UTF-8''"));
        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);
    }

    #[test]
    fn preview_bot_filter_allows_normal_clients_and_blocks_bots() {
        let normal_clients = [
            None,
            Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"),
            Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"),
            Some("Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36"),
            Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0.0.0 Mobile/15E148 Safari/604.1"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0"),
            Some("curl/8.9.1"),
            Some("Wget/1.21.4"),
            Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 KAKAOTALK 11.0.0"),
            Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 Safari/604.1 Line/14.10.0"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/130.0.0.0 Mattermost/5.9.0"),
        ];
        for ua in normal_clients {
            assert!(!is_preview_bot(ua), "normal client wrongly blocked: {ua:?}");
        }

        let preview_bots = [
            "kakaotalk-scrap/1.0",
            "facebookexternalhit/1.1;kakaotalk-scrap/1.0",
            "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)",
            "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)",
            "Twitterbot/1.0",
            "TelegramBot (like TwitterBot)",
            "WhatsApp/2.23.20.0 A",
            "LinkedInBot/1.0 (compatible; Mozilla/5.0)",
            "facebookexternalhit/1.1;line-poker/1.0",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_11_1) AppleWebKit/601.2.4 (KHTML, like Gecko) Version/9.0.1 Safari/601.2.4 facebookexternalhit/1.1 Facebot Twitterbot/1.0",
            "Mattermost-Bot/1.0",
        ];
        for ua in preview_bots {
            assert!(is_preview_bot(Some(ua)), "preview bot not blocked: {ua}");
        }
    }

    #[tokio::test]
    async fn preview_bot_user_agent_does_not_consume_download() {
        let (_dir, app, state, rx) = setup_app("sample.txt", b"secret data", 1);

        for ua in ["kakaotalk-scrap/1.0", "Slackbot-LinkExpanding 1.0"] {
            let req = Request::builder()
                .uri(format!("/{}", state.token))
                .header(header::USER_AGENT, ua)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }

        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);
    }

    #[tokio::test]
    async fn tiny_range_probe_does_not_consume_download() {
        let (_dir, app, state, rx) = setup_app("sample.bin", b"0123456789", 1);

        let req = Request::builder()
            .uri(format!("/{}", state.token))
            .header(header::RANGE, "bytes=0-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 0-1/10");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"01");
        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);
    }

    #[tokio::test]
    async fn aborted_stream_does_not_consume_download() {
        let payload = vec![b'x'; 256 * 1024];
        let (_dir, app, state, rx) = setup_app("large.bin", &payload, 1);

        let req = Request::builder()
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();
        // 첫 프레임만 읽고 연결 중단을 시뮬레이션합니다.
        let _ = body.frame().await;
        drop(body);

        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);
    }

    #[tokio::test]
    async fn full_get_completes_download_and_triggers_shutdown() {
        let payload = b"qrop-phase1-payload";
        let (_dir, app, state, rx) = setup_app("sample.txt", payload, 1);

        let req = Request::builder()
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], payload);

        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));

        // 허용 횟수 소진 후 요청은 410 Gone
        let req2 = Request::builder()
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let resp2 = app.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::GONE);
    }

    #[tokio::test]
    async fn multi_download_finishes_on_nth_full_get() {
        let (_dir, app, state, rx) = setup_app("multi.txt", b"hello", 2);

        for expected in [1, 2] {
            let req = Request::builder()
                .uri(format!("/{}", state.token))
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let _ = resp.into_body().collect().await.unwrap();
            assert_eq!(state.completed_count(), expected);
        }

        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));
    }
}
