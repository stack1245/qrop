use std::io::SeekFrom;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::rejection::FormRejection;
use axum::extract::{DefaultBodyLimit, Form, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use futures_core::Stream;
use serde::Deserialize;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;
use tokio_util::io::ReaderStream;

use crate::archive::{self, ShareKind, ShareTarget};
use crate::ui::{self, TransferProgress};

const PIN_MAX_FAILURES: u32 = 5;
const PIN_LOCKOUT_DURATION: Duration = Duration::from_secs(10);
const PIN_BODY_LIMIT_BYTES: usize = 1024;
const PIN_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    DownloadsComplete,
    TtlExpired,
    Interrupted,
    TunnelExited,
}

#[derive(Debug, Deserialize)]
struct PinForm {
    pin: String,
}

#[derive(Debug, Default, Deserialize)]
struct DownloadQuery {
    download: Option<String>,
}

struct PinGuard {
    consecutive_failures: u32,
    locked_until: Option<Instant>,
    max_failures: u32,
    lockout_duration: Duration,
}

impl PinGuard {
    fn new(max_failures: u32, lockout_duration: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            locked_until: None,
            max_failures,
            lockout_duration,
        }
    }

    fn check_locked(&mut self, now: Instant) -> Option<u64> {
        if let Some(until) = self.locked_until {
            if now < until {
                let remaining = until.saturating_duration_since(now);
                let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
                return Some(secs.max(1));
            }
            self.locked_until = None;
            self.consecutive_failures = 0;
        }
        None
    }

    fn record_failure(&mut self, now: Instant) -> Option<u64> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.max_failures {
            let until = now + self.lockout_duration;
            self.locked_until = Some(until);
            let secs = self.lockout_duration.as_secs()
                + u64::from(self.lockout_duration.subsec_nanos() > 0);
            Some(secs.max(1))
        } else {
            None
        }
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.locked_until = None;
    }
}

pub struct AppState {
    pub target: ShareTarget,
    pub content_disposition: String,
    pub token: String,
    pub pin: Option<String>,
    pin_guard: Mutex<PinGuard>,
    pub ui_enabled: bool,
    pub expires_at: Instant,
    pub no_qr: bool,
    pub max_downloads: usize,
    completed_downloads: AtomicUsize,
    shutdown_tx: watch::Sender<Option<ShutdownReason>>,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        target: ShareTarget,
        token: String,
        pin: Option<String>,
        ui_enabled: bool,
        ttl: Duration,
        no_qr: bool,
        max_downloads: usize,
        shutdown_tx: watch::Sender<Option<ShutdownReason>>,
    ) -> Self {
        Self::with_pin_policy(
            target,
            token,
            pin,
            ui_enabled,
            ttl,
            no_qr,
            max_downloads,
            shutdown_tx,
            PIN_MAX_FAILURES,
            PIN_LOCKOUT_DURATION,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_pin_policy(
        target: ShareTarget,
        token: String,
        pin: Option<String>,
        ui_enabled: bool,
        ttl: Duration,
        no_qr: bool,
        max_downloads: usize,
        shutdown_tx: watch::Sender<Option<ShutdownReason>>,
        max_failures: u32,
        lockout_duration: Duration,
    ) -> Self {
        let content_disposition = build_content_disposition(&target.download_name);
        Self {
            target,
            content_disposition,
            token,
            pin,
            pin_guard: Mutex::new(PinGuard::new(max_failures, lockout_duration)),
            ui_enabled,
            expires_at: Instant::now() + ttl,
            no_qr,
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

    pub fn remaining_downloads(&self) -> usize {
        self.max_downloads.saturating_sub(self.completed_count())
    }

    pub fn remaining_ttl(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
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

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = (a.len() ^ b.len()) as u8;
    if a.len() != b.len() {
        diff |= 1;
    }
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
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

enum CompletionMode {
    ExactBytes(u64),
    UntilEof(Arc<AtomicBool>),
}

struct CountingStream<S> {
    inner: S,
    completion: CompletionMode,
    sent_bytes: u64,
    counts_toward_limit: bool,
    finished: bool,
    progress: Option<TransferProgress>,
    state: Arc<AppState>,
}

impl<S> CountingStream<S> {
    fn new(
        inner: S,
        completion: CompletionMode,
        counts_toward_limit: bool,
        progress: Option<TransferProgress>,
        state: Arc<AppState>,
    ) -> Self {
        Self {
            inner,
            completion,
            sent_bytes: 0,
            counts_toward_limit,
            finished: false,
            progress,
            state,
        }
    }

    fn complete_once(&mut self) {
        if !self.finished {
            self.finished = true;
            if let Some(p) = self.progress.as_mut() {
                p.finish();
            }
            if self.counts_toward_limit {
                self.state.record_completed_download();
            }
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
                let len = chunk.len() as u64;
                self.sent_bytes = self.sent_bytes.saturating_add(len);
                if let Some(p) = self.progress.as_ref() {
                    p.inc(len);
                }
                // 단일 파일은 hyper가 Content-Length 도달 후 EOF poll을 생략할 수 있으므로
                // 전체 바이트 전달 시점에도 완료를 판정합니다.
                if let CompletionMode::ExactBytes(expected) = self.completion {
                    if self.sent_bytes == expected {
                        self.complete_once();
                    }
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.finished = true;
                if let Some(p) = self.progress.as_mut() {
                    p.finish();
                }
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                let completed = match &self.completion {
                    CompletionMode::ExactBytes(expected) => self.sent_bytes == *expected,
                    CompletionMode::UntilEof(ok_flag) => ok_flag.load(Ordering::Acquire),
                };
                if completed {
                    self.complete_once();
                } else {
                    self.finished = true;
                    if let Some(p) = self.progress.as_mut() {
                        p.finish();
                    }
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/{token}", get(handle_get).head(handle_head).post(handle_post))
        .layer(DefaultBodyLimit::max(PIN_BODY_LIMIT_BYTES))
        .fallback(handle_not_found)
        .with_state(state)
}

async fn handle_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

fn attach_download_headers(
    headers: &mut HeaderMap,
    state: &AppState,
    content_length: Option<u64>,
) {
    if let Ok(val) = HeaderValue::from_str(&state.target.mime_type) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    if let Ok(val) = HeaderValue::from_str(&state.content_disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    if let Some(len) = content_length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

fn html_response(status: StatusCode, body: String, retry_after: Option<u64>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PIN_CSP),
    );
    if let Some(secs) = retry_after {
        if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
            headers.insert(header::RETRY_AFTER, val);
        }
    }
    (status, headers, body).into_response()
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_ui_target_detail(target: &ShareTarget) -> String {
    match target.kind {
        ShareKind::SingleFile { size } => format!("크기: {}", ui::format_bytes(size)),
        ShareKind::Directory {
            file_count,
            total_uncompressed_bytes,
        } => format!(
            "폴더 · {file_count}개 파일 (약 {}, 실시간 ZIP)",
            ui::format_bytes(total_uncompressed_bytes)
        ),
    }
}

fn render_shared_page(
    state: &AppState,
    show_pin_form: bool,
    error_message: Option<&str>,
    locked: bool,
) -> String {
    let safe_name = escape_html(&state.target.download_name);
    let error_html = match error_message {
        Some(msg) => format!(
            "<p class=\"error\" role=\"alert\">{}</p>",
            escape_html(msg)
        ),
        None => String::new(),
    };

    let meta_html = if state.ui_enabled {
        let detail = escape_html(&format_ui_target_detail(&state.target));
        let rem_secs = state.remaining_ttl().as_secs();
        let ttl_text = if rem_secs == 0 {
            "곧 만료".to_string()
        } else {
            format!("약 {}", ui::format_duration(Duration::from_secs(rem_secs)))
        };
        let remaining_dl = state.remaining_downloads();
        let max_dl = state.max_downloads;
        format!(
            "<dl class=\"meta\">\
               <div><dt>항목</dt><dd>{detail}</dd></div>\
               <div><dt>남은 횟수</dt><dd>{remaining_dl} / {max_dl}회 남음</dd></div>\
               <div><dt>만료까지</dt><dd>{ttl_text}</dd></div>\
             </dl>"
        )
    } else {
        String::new()
    };

    let action_html = if show_pin_form {
        if locked {
            "<p class=\"hint\">잠시 후 다시 시도해 주세요.</p>".to_string()
        } else {
            "<form method=\"post\">\
               <label for=\"pin\">PIN 코드</label>\
               <input id=\"pin\" name=\"pin\" type=\"password\" inputmode=\"text\" autocomplete=\"one-time-code\" minlength=\"4\" maxlength=\"8\" autofocus required>\
               <button type=\"submit\">확인 및 다운로드</button>\
             </form>"
                .to_string()
        }
    } else {
        "<a class=\"btn\" href=\"?download=1\">다운로드</a>".to_string()
    };

    let title = if show_pin_form && !state.ui_enabled {
        "qrop PIN 확인"
    } else {
        "qrop 파일 공유"
    };

    format!(
        "<!doctype html>\
         <html lang=\"ko\">\
         <head>\
           <meta charset=\"utf-8\">\
           <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
           <title>{title}</title>\
           <style>\
             *{{box-sizing:border-box}}\
             body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:16px;background:#f4f4f5;color:#18181b;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif}}\
             main{{width:100%;max-width:380px;background:#fff;border:1px solid #e4e4e7;border-radius:12px;padding:24px;box-shadow:0 4px 16px rgba(0,0,0,.06)}}\
             h1{{margin:0 0 8px;font-size:20px}}\
             .file{{margin:0 0 16px;font-size:15px;font-weight:600;color:#18181b;word-break:break-all}}\
             .meta{{margin:0 0 18px;padding:12px;background:#f4f4f5;border-radius:8px;display:grid;gap:8px}}\
             .meta div{{display:flex;justify-content:space-between;gap:12px;font-size:13px}}\
             .meta dt{{color:#52525b}}\
             .meta dd{{margin:0;font-weight:600;color:#18181b;text-align:right}}\
             label{{display:block;margin-bottom:6px;font-size:13px;font-weight:600}}\
             input{{width:100%;padding:12px;font-size:18px;letter-spacing:.15em;border:1px solid #d4d4d8;border-radius:8px;margin-bottom:14px}}\
             input:focus{{outline:2px solid #18181b;border-color:#18181b}}\
             button,.btn{{display:block;width:100%;padding:12px;text-align:center;text-decoration:none;font-size:15px;font-weight:600;border:0;border-radius:8px;background:#18181b;color:#fff;cursor:pointer}}\
             .error{{margin:0 0 14px;padding:10px 12px;border-radius:8px;background:#fef2f2;color:#b91c1c;font-size:13px}}\
             .hint{{margin:0;font-size:14px;color:#52525b}}\
           </style>\
         </head>\
         <body>\
           <main>\
             <h1>{title}</h1>\
             <p class=\"file\">{safe_name}</p>\
             {meta_html}\
             {error_html}\
             {action_html}\
           </main>\
         </body>\
         </html>"
    )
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

    if state.pin.is_some() || state.ui_enabled {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return (StatusCode::OK, headers, Body::empty()).into_response();
    }

    let mut headers = HeaderMap::new();
    attach_download_headers(&mut headers, &state, state.target.exact_size());
    (StatusCode::OK, headers, Body::empty()).into_response()
}

async fn handle_get(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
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

    // --pin이 활성화된 경우 ?download=1이어도 GET으로는 절대 파일을 내려주지 않습니다.
    if state.pin.is_some() {
        let locked = {
            let mut guard = state
                .pin_guard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.check_locked(Instant::now())
        };
        if let Some(retry_after) = locked {
            let msg = format!(
                "연속 오답으로 일시 차단되었습니다. {retry_after}초 후 다시 시도해 주세요."
            );
            return html_response(
                StatusCode::TOO_MANY_REQUESTS,
                render_shared_page(&state, true, Some(&msg), true),
                Some(retry_after),
            );
        }
        return html_response(
            StatusCode::OK,
            render_shared_page(&state, true, None, false),
            None,
        );
    }

    if state.ui_enabled && query.download.as_deref() != Some("1") {
        return html_response(
            StatusCode::OK,
            render_shared_page(&state, false, None, false),
            None,
        );
    }

    stream_target_response(state, &req_headers).await
}

async fn handle_post(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    req_headers: HeaderMap,
    form_result: Result<Form<PinForm>, FormRejection>,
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

    let Some(expected_pin) = state.pin.as_deref() else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };

    let Form(form) = match form_result {
        Ok(f) => f,
        Err(_) => {
            return html_response(
                StatusCode::BAD_REQUEST,
                render_shared_page(
                    &state,
                    true,
                    Some("잘못된 요청 형식입니다. PIN 코드를 다시 입력해 주세요."),
                    false,
                ),
                None,
            );
        }
    };

    let now = Instant::now();
    {
        let mut guard = state
            .pin_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(retry_after) = guard.check_locked(now) {
            let msg = format!(
                "연속 오답으로 일시 차단되었습니다. {retry_after}초 후 다시 시도해 주세요."
            );
            return html_response(
                StatusCode::TOO_MANY_REQUESTS,
                render_shared_page(&state, true, Some(&msg), true),
                Some(retry_after),
            );
        }

        if !constant_time_eq(form.pin.trim().as_bytes(), expected_pin.as_bytes()) {
            if let Some(retry_after) = guard.record_failure(now) {
                let msg = format!(
                    "PIN 오답 횟수를 초과했습니다. {retry_after}초 후 다시 시도해 주세요."
                );
                return html_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    render_shared_page(&state, true, Some(&msg), true),
                    Some(retry_after),
                );
            }
            return html_response(
                StatusCode::UNAUTHORIZED,
                render_shared_page(
                    &state,
                    true,
                    Some("PIN이 일치하지 않습니다. 다시 확인해 주세요."),
                    false,
                ),
                None,
            );
        }

        guard.record_success();
    }

    stream_target_response(state, &req_headers).await
}

async fn stream_target_response(state: Arc<AppState>, req_headers: &HeaderMap) -> Response {
    match state.target.kind {
        ShareKind::Directory { .. } => {
            let (zip_stream, finished_ok) = archive::spawn_zip_stream(state.target.path.clone());
            let progress = TransferProgress::new(None, state.no_qr);
            let counting_stream = CountingStream::new(
                zip_stream,
                CompletionMode::UntilEof(finished_ok),
                true,
                Some(progress),
                Arc::clone(&state),
            );
            let mut headers = HeaderMap::new();
            attach_download_headers(&mut headers, &state, None);
            (StatusCode::OK, headers, Body::from_stream(counting_stream)).into_response()
        }
        ShareKind::SingleFile { size: file_size } => {
            let range_result = req_headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .map(|raw| parse_single_range(raw, file_size));

            let mut file = match File::open(&state.target.path).await {
                Ok(f) => f,
                Err(err) => {
                    eprintln!("파일 열기 실패 '{}': {err}", state.target.path.display());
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
                        eprintln!("파일 탐색 실패 '{}': {err}", state.target.path.display());
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "파일 범위를 읽을 수 없습니다.",
                        )
                            .into_response();
                    }

                    let len = end - start + 1;
                    let is_tiny_probe = start == 0 && end <= 1 && file_size > 2;
                    let counts_toward_limit = (end + 1 == file_size) && !is_tiny_probe;
                    let progress = if counts_toward_limit {
                        Some(TransferProgress::new(Some(len), state.no_qr))
                    } else {
                        None
                    };

                    let reader_stream = ReaderStream::new(file.take(len));
                    let counting_stream = CountingStream::new(
                        reader_stream,
                        CompletionMode::ExactBytes(len),
                        counts_toward_limit,
                        progress,
                        Arc::clone(&state),
                    );

                    let mut headers = HeaderMap::new();
                    attach_download_headers(&mut headers, &state, Some(len));
                    if let Ok(val) =
                        HeaderValue::from_str(&format!("bytes {start}-{end}/{file_size}"))
                    {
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
                    let progress = TransferProgress::new(Some(file_size), state.no_qr);
                    let reader_stream = ReaderStream::new(file);
                    let counting_stream = CountingStream::new(
                        reader_stream,
                        CompletionMode::ExactBytes(file_size),
                        true,
                        Some(progress),
                        Arc::clone(&state),
                    );

                    let mut headers = HeaderMap::new();
                    attach_download_headers(&mut headers, &state, Some(file_size));
                    (StatusCode::OK, headers, Body::from_stream(counting_stream)).into_response()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use std::io::{Cursor, Read, Write};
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
        setup_app_with_pin(file_name, content, max_downloads, None, PIN_LOCKOUT_DURATION)
    }

    fn setup_app_with_pin(
        file_name: &str,
        content: &[u8],
        max_downloads: usize,
        pin: Option<String>,
        lockout: Duration,
    ) -> (
        tempfile::TempDir,
        Router,
        Arc<AppState>,
        watch::Receiver<Option<ShutdownReason>>,
    ) {
        setup_app_full(file_name, content, max_downloads, pin, false, lockout)
    }

    fn setup_app_full(
        file_name: &str,
        content: &[u8],
        max_downloads: usize,
        pin: Option<String>,
        ui_enabled: bool,
        lockout: Duration,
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

        let target = archive::inspect_share_target(&path).unwrap();
        let (tx, rx) = watch::channel(None);
        let token = generate_token().unwrap();
        let state = Arc::new(AppState::with_pin_policy(
            target,
            token,
            pin,
            ui_enabled,
            Duration::from_secs(300),
            true,
            max_downloads,
            tx,
            PIN_MAX_FAILURES,
            lockout,
        ));
        let router = build_router(Arc::clone(&state));
        (dir, router, state, rx)
    }

    #[test]
    fn constant_time_eq_checks_content_and_length() {
        assert!(constant_time_eq(b"1234", b"1234"));
        assert!(!constant_time_eq(b"1234", b"1235"));
        assert!(!constant_time_eq(b"1234", b"12345"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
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

    #[tokio::test]
    async fn pin_flow_enforces_auth_and_rate_limit_lockout() {
        let payload = b"secret-pin-content";
        let (_dir, app, state, rx) = setup_app_with_pin(
            "보안.txt",
            payload,
            1,
            Some("1234".to_string()),
            Duration::from_millis(200),
        );

        // GET은 PIN 폼만 반환하며 다운로드 횟수를 차감하지 않습니다.
        let get_req = Request::builder()
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let get_resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            get_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("<form method=\"post\">"));
        assert!(html.contains("보안.txt"));
        assert_eq!(state.completed_count(), 0);

        // HEAD도 차감되지 않습니다.
        let head_req = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let head_resp = app.clone().oneshot(head_req).await.unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(state.completed_count(), 0);

        // 미리보기 봇은 403 차단됩니다.
        let bot_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::USER_AGENT, "kakaotalk-scrap/1.0")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=1234"))
            .unwrap();
        let bot_resp = app.clone().oneshot(bot_req).await.unwrap();
        assert_eq!(bot_resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.completed_count(), 0);

        // 연속 오답 1~4회: 401
        for _ in 0..4 {
            let req = Request::builder()
                .method(Method::POST)
                .uri(format!("/{}", state.token))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("pin=0000"))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(state.completed_count(), 0);
        }

        // 5회째 연속 오답: 429 + Retry-After
        let req5 = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=9999"))
            .unwrap();
        let resp5 = app.clone().oneshot(req5).await.unwrap();
        assert_eq!(resp5.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp5.headers().contains_key(header::RETRY_AFTER));
        assert_eq!(state.completed_count(), 0);

        // 차단 중에는 정답 PIN도 429
        let locked_ok_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=1234"))
            .unwrap();
        let locked_ok_resp = app.clone().oneshot(locked_ok_req).await.unwrap();
        assert_eq!(locked_ok_resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(state.completed_count(), 0);

        // 쿨다운 경과 후 정답 PIN → 200 및 파일 다운로드 + 종료 신호
        tokio::time::sleep(Duration::from_millis(250)).await;
        let ok_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=1234"))
            .unwrap();
        let ok_resp = app.oneshot(ok_req).await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let bytes = ok_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], payload);
        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));
    }

    #[tokio::test]
    async fn directory_zip_stream_completes_on_eof_and_triggers_shutdown() {
        let root_tmp = tempfile::tempdir().unwrap();
        let share_dir = root_tmp.path().join("한글폴더");
        std::fs::create_dir_all(share_dir.join("sub")).unwrap();
        std::fs::write(share_dir.join("sub/노트.txt"), "hello zip".as_bytes()).unwrap();

        let target = archive::inspect_share_target(&share_dir).unwrap();
        let (tx, rx) = watch::channel(None);
        let token = generate_token().unwrap();
        let state = Arc::new(AppState::new(
            target,
            token.clone(),
            None,
            false,
            Duration::from_secs(300),
            true,
            1,
            tx,
        ));
        let app = build_router(Arc::clone(&state));

        let req = Request::builder()
            .uri(format!("/{token}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/zip");
        assert!(resp.headers().get(header::CONTENT_LENGTH).is_none());
        assert!(resp.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("filename*=UTF-8''%ED%95%9C%EA%B8%80%ED%8F%B4%EB%8D%94.zip"));

        let zip_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let mut zip = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut text = String::new();
        zip.by_name("sub/노트.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hello zip");

        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));
    }

    #[tokio::test]
    async fn ui_landing_page_does_not_consume_and_downloads_on_query() {
        let payload = b"ui-download-payload";
        let (_dir, app, state, rx) =
            setup_app_full("랜딩 파일.txt", payload, 1, None, true, PIN_LOCKOUT_DURATION);

        let head_req = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let head_resp = app.clone().oneshot(head_req).await.unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(state.completed_count(), 0);

        let get_req = Request::builder()
            .uri(format!("/{}", state.token))
            .body(Body::empty())
            .unwrap();
        let get_resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            get_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("랜딩 파일.txt"));
        assert!(html.contains("1 / 1회 남음"));
        assert!(html.contains("href=\"?download=1\""));
        assert_eq!(state.completed_count(), 0);
        assert_eq!(*rx.borrow(), None);

        let dl_req = Request::builder()
            .uri(format!("/{}?download=1", state.token))
            .body(Body::empty())
            .unwrap();
        let dl_resp = app.oneshot(dl_req).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        let bytes = dl_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], payload);
        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));
    }

    #[tokio::test]
    async fn ui_with_pin_blocks_download_query_until_pin_verified() {
        let payload = b"ui-pin-protected";
        let (_dir, app, state, rx) = setup_app_full(
            "보안문서.txt",
            payload,
            2,
            Some("1234".to_string()),
            true,
            PIN_LOCKOUT_DURATION,
        );

        for uri in [
            format!("/{}", state.token),
            format!("/{}?download=1", state.token),
        ] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let html = String::from_utf8(
                resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
            )
            .unwrap();
            assert!(html.contains("보안문서.txt"));
            assert!(html.contains("2 / 2회 남음"));
            assert!(html.contains("<form method=\"post\">"));
            assert!(!html.contains("href=\"?download=1\""));
            assert_eq!(state.completed_count(), 0);
        }

        let bad_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=9999"))
            .unwrap();
        let bad_resp = app.clone().oneshot(bad_req).await.unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);
        let bad_html = String::from_utf8(
            bad_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(bad_html.contains("2 / 2회 남음"));
        assert_eq!(state.completed_count(), 0);

        let ok_req = Request::builder()
            .method(Method::POST)
            .uri(format!("/{}", state.token))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("pin=1234"))
            .unwrap();
        let ok_resp = app.oneshot(ok_req).await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let bytes = ok_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], payload);
        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), None);
    }

    #[tokio::test]
    async fn ui_directory_landing_shows_file_count_and_streams_zip() {
        let root_tmp = tempfile::tempdir().unwrap();
        let share_dir = root_tmp.path().join("모음");
        std::fs::create_dir_all(&share_dir).unwrap();
        std::fs::write(share_dir.join("a.txt"), b"alpha").unwrap();
        std::fs::write(share_dir.join("b.txt"), b"beta").unwrap();

        let target = archive::inspect_share_target(&share_dir).unwrap();
        let (tx, rx) = watch::channel(None);
        let token = generate_token().unwrap();
        let state = Arc::new(AppState::new(
            target,
            token.clone(),
            None,
            true,
            Duration::from_secs(300),
            true,
            1,
            tx,
        ));
        let app = build_router(Arc::clone(&state));

        let get_req = Request::builder()
            .uri(format!("/{token}"))
            .body(Body::empty())
            .unwrap();
        let get_resp = app.clone().oneshot(get_req).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            get_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("모음.zip"));
        assert!(html.contains("2개 파일"));
        assert_eq!(state.completed_count(), 0);

        let dl_req = Request::builder()
            .uri(format!("/{token}?download=1"))
            .body(Body::empty())
            .unwrap();
        let dl_resp = app.oneshot(dl_req).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        let zip_bytes = dl_resp.into_body().collect().await.unwrap().to_bytes();
        let zip = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        assert_eq!(zip.len(), 2);
        assert_eq!(state.completed_count(), 1);
        assert_eq!(*rx.borrow(), Some(ShutdownReason::DownloadsComplete));
    }
}
