use std::fmt;
use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use memstation_config::AtomicDuration;
use memstation_domain::{DomainError, Provider, StreamEvent};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Default timeout applied to upstream provider requests when not otherwise configured.
pub const DEFAULT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of attempts for retryable upstream provider requests.
pub const MAX_PROVIDER_ATTEMPTS: usize = 3;

// Count decoded bytes, including compressed or chunked bodies without Content-Length.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// Upper bound on backoff delay between retry attempts.
pub const MAX_PROVIDER_BACKOFF: Duration = Duration::from_millis(500);

/// Build a pooled `reqwest::Client` tuned for upstream LLM providers.
pub fn new_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(90))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Resolve an effective non-zero timeout from an [`AtomicDuration`].
pub fn effective_timeout(timeout: &AtomicDuration) -> Duration {
    let loaded = timeout.load();
    if loaded.is_zero() {
        DEFAULT_PROVIDER_TIMEOUT
    } else {
        loaded
    }
}

/// Upstream HTTP error with credential-redacted formatting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("provider request failed: status={status_code} body={}", sanitize_provider_error_body(.body))]
pub struct ProviderHttpError {
    pub status_code: u16,
    pub body: String,
}

impl ProviderHttpError {
    pub fn new(status_code: u16, body: impl Into<String>) -> Self {
        Self {
            status_code,
            body: body.into(),
        }
    }

    pub fn into_domain_error(self) -> DomainError {
        let message = self.to_string();
        match self.status_code {
            401 | 403 => DomainError::Unauthorized(message),
            429 => DomainError::RateLimited(message),
            400 | 422 => DomainError::Validation(message),
            _ => DomainError::Unavailable(message),
        }
    }
}

impl From<ProviderHttpError> for DomainError {
    fn from(err: ProviderHttpError) -> Self {
        err.into_domain_error()
    }
}

/// Shared HTTP client with lock-free configurable timeout ([`AtomicDuration`]) and bounded retries.
pub struct HttpClient {
    client: reqwest::Client,
    timeout: AtomicDuration,
    max_attempts: usize,
    max_backoff: Duration,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("timeout", &self.timeout())
            .field("max_attempts", &self.max_attempts)
            .field("max_backoff", &self.max_backoff)
            .finish()
    }
}

impl HttpClient {
    pub fn new(timeout: Duration) -> Self {
        Self::with_client(new_http_client(), timeout)
    }

    pub fn with_client(client: reqwest::Client, timeout: Duration) -> Self {
        let timeout = if timeout.is_zero() {
            DEFAULT_PROVIDER_TIMEOUT
        } else {
            timeout
        };
        Self {
            client,
            timeout: AtomicDuration::new(timeout),
            max_attempts: MAX_PROVIDER_ATTEMPTS,
            max_backoff: MAX_PROVIDER_BACKOFF,
        }
    }

    pub fn with_retry_policy(mut self, max_attempts: usize, max_backoff: Duration) -> Self {
        self.max_attempts = max_attempts.max(1);
        self.max_backoff = max_backoff;
        self
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn timeout_atomic(&self) -> &AtomicDuration {
        &self.timeout
    }

    pub fn timeout(&self) -> Duration {
        effective_timeout(&self.timeout)
    }

    pub fn set_timeout(&self, timeout: Duration) {
        let normalized = if timeout.is_zero() {
            DEFAULT_PROVIDER_TIMEOUT
        } else {
            timeout
        };
        self.timeout.store(normalized);
    }

    pub async fn do_json_request<T: Serialize + ?Sized>(
        &self,
        provider: &Provider,
        method: reqwest::Method,
        endpoint: &str,
        headers: &[(&str, &str)],
        payload: &T,
    ) -> Result<(Bytes, u16), DomainError> {
        do_json_request_inner(
            &self.client,
            provider,
            method,
            endpoint,
            headers,
            payload,
            self.timeout(),
            self.max_attempts,
            self.max_backoff,
        )
        .await
    }

    pub async fn do_stream_request<T: Serialize + ?Sized>(
        &self,
        provider: &Provider,
        method: reqwest::Method,
        endpoint: &str,
        headers: &[(&str, &str)],
        payload: &T,
    ) -> Result<reqwest::Response, DomainError> {
        let (response, _) = self
            .do_stream_request_with_deadline(provider, method, endpoint, headers, payload)
            .await?;
        Ok(response)
    }

    pub(crate) async fn do_stream_request_with_deadline<T: Serialize + ?Sized>(
        &self,
        provider: &Provider,
        method: reqwest::Method,
        endpoint: &str,
        headers: &[(&str, &str)],
        payload: &T,
    ) -> Result<(reqwest::Response, Instant), DomainError> {
        let timeout = self.timeout();
        let deadline = Instant::now() + timeout;
        let response = do_stream_request_inner(
            &self.client,
            provider,
            method,
            endpoint,
            headers,
            payload,
            deadline,
            self.max_attempts,
            self.max_backoff,
        )
        .await?;
        Ok((response, deadline))
    }
}

/// Execute a JSON HTTP request against an upstream provider with bounded retry and timeout.
pub async fn do_json_request<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    provider: &Provider,
    method: reqwest::Method,
    endpoint: &str,
    headers: &[(&str, &str)],
    payload: &T,
    timeout: &AtomicDuration,
) -> Result<(Bytes, u16), DomainError> {
    do_json_request_inner(
        client,
        provider,
        method,
        endpoint,
        headers,
        payload,
        effective_timeout(timeout),
        MAX_PROVIDER_ATTEMPTS,
        MAX_PROVIDER_BACKOFF,
    )
    .await
}

/// Execute a streaming SSE HTTP request against an upstream provider with bounded retry and timeout.
pub async fn do_stream_request<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    provider: &Provider,
    method: reqwest::Method,
    endpoint: &str,
    headers: &[(&str, &str)],
    payload: &T,
    timeout: &AtomicDuration,
) -> Result<reqwest::Response, DomainError> {
    let deadline = Instant::now() + effective_timeout(timeout);
    do_stream_request_inner(
        client,
        provider,
        method,
        endpoint,
        headers,
        payload,
        deadline,
        MAX_PROVIDER_ATTEMPTS,
        MAX_PROVIDER_BACKOFF,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn do_json_request_inner<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    provider: &Provider,
    method: reqwest::Method,
    endpoint: &str,
    headers: &[(&str, &str)],
    payload: &T,
    timeout: Duration,
    max_attempts: usize,
    max_backoff: Duration,
) -> Result<(Bytes, u16), DomainError> {
    let body = Bytes::from(
        serde_json::to_vec(payload)
            .map_err(|err| DomainError::Internal(format!("serialize provider payload: {err}")))?,
    );
    let deadline = Instant::now() + timeout;
    let spec = RequestSpec {
        provider,
        method,
        endpoint,
        headers,
        body,
        accept: "application/json",
        stream: false,
    };
    match execute_with_retry(client, &spec, deadline, max_attempts, max_backoff).await? {
        AttemptOutput::Json { body, status } => Ok((body, status)),
        AttemptOutput::Stream(_) => Err(DomainError::Internal(
            "unexpected stream output for json request".into(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn do_stream_request_inner<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    provider: &Provider,
    method: reqwest::Method,
    endpoint: &str,
    headers: &[(&str, &str)],
    payload: &T,
    deadline: Instant,
    max_attempts: usize,
    max_backoff: Duration,
) -> Result<reqwest::Response, DomainError> {
    let body = Bytes::from(
        serde_json::to_vec(payload)
            .map_err(|err| DomainError::Internal(format!("serialize provider payload: {err}")))?,
    );
    let spec = RequestSpec {
        provider,
        method,
        endpoint,
        headers,
        body,
        accept: "text/event-stream",
        stream: true,
    };
    match execute_with_retry(client, &spec, deadline, max_attempts, max_backoff).await? {
        AttemptOutput::Stream(response) => Ok(response),
        AttemptOutput::Json { .. } => Err(DomainError::Internal(
            "unexpected json output for stream request".into(),
        )),
    }
}

struct RequestSpec<'a> {
    provider: &'a Provider,
    method: reqwest::Method,
    endpoint: &'a str,
    headers: &'a [(&'a str, &'a str)],
    body: Bytes,
    accept: &'static str,
    stream: bool,
}

enum AttemptOutput {
    Json { body: Bytes, status: u16 },
    Stream(reqwest::Response),
}

enum AttemptFailure {
    Http {
        error: ProviderHttpError,
        retry_after: Option<Duration>,
    },
    Transport {
        message: String,
        retryable: bool,
    },
    Validation(String),
}

impl AttemptFailure {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Http { error, .. } => should_retry_status(error.status_code),
            Self::Transport { retryable, .. } => *retryable,
            Self::Validation(_) => false,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    fn status_code(&self) -> u16 {
        match self {
            Self::Http { error, .. } => error.status_code,
            _ => 0,
        }
    }

    fn into_domain_error(self) -> DomainError {
        match self {
            Self::Http { error, .. } => error.into_domain_error(),
            Self::Transport { message, .. } => DomainError::Unavailable(message),
            Self::Validation(message) => DomainError::Validation(message),
        }
    }
}

async fn execute_with_retry(
    client: &reqwest::Client,
    spec: &RequestSpec<'_>,
    deadline: Instant,
    max_attempts: usize,
    max_backoff: Duration,
) -> Result<AttemptOutput, DomainError> {
    let max_attempts = max_attempts.max(1);
    let sanitized_target = sanitize_url_for_log(spec.endpoint);
    let kind = if spec.stream { "stream" } else { "json" };

    for attempt in 1..=max_attempts {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DomainError::Unavailable(format!(
                "provider {} request timed out",
                spec.provider
            )));
        }

        let start = Instant::now();
        match do_single_attempt(client, spec, deadline, remaining).await {
            Ok(output) => {
                tracing::debug!(
                    provider = spec.provider.as_str(),
                    method = spec.method.as_str(),
                    target = %sanitized_target,
                    kind,
                    attempt,
                    duration_ms = start.elapsed().as_millis() as u64,
                    "provider request succeeded"
                );
                return Ok(output);
            }
            Err(failure) => {
                let status_code = failure.status_code();
                let retryable = failure.is_retryable();
                tracing::warn!(
                    provider = spec.provider.as_str(),
                    method = spec.method.as_str(),
                    target = %sanitized_target,
                    kind,
                    attempt,
                    status_code,
                    retryable,
                    duration_ms = start.elapsed().as_millis() as u64,
                    "provider request attempt failed"
                );

                if attempt >= max_attempts || !retryable {
                    return Err(failure.into_domain_error());
                }

                let delay = compute_backoff(attempt, max_backoff, failure.retry_after());
                let remaining_after = deadline.saturating_duration_since(Instant::now());
                if remaining_after <= delay {
                    return Err(failure.into_domain_error());
                }
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    Err(DomainError::Unavailable(format!(
        "provider {} request failed after retries",
        spec.provider
    )))
}

async fn do_single_attempt(
    client: &reqwest::Client,
    spec: &RequestSpec<'_>,
    deadline: Instant,
    remaining: Duration,
) -> Result<AttemptOutput, AttemptFailure> {
    let mut builder = client
        .request(spec.method.clone(), spec.endpoint)
        .timeout(remaining)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(ACCEPT, HeaderValue::from_static(spec.accept))
        .body(spec.body.clone());

    for (key, value) in spec.headers {
        let header_name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| {
            AttemptFailure::Validation(format!("invalid provider request header name: {key}"))
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|_| {
            AttemptFailure::Validation(format!("invalid provider request header value for {key}"))
        })?;
        builder = builder.header(header_name, header_value);
    }

    let response = match tokio::time::timeout_at(deadline, builder.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            let retryable = should_retry_reqwest_error(&err);
            let message = format!(
                "provider {} transport error: {}",
                spec.provider,
                sanitize_transport_error(&err)
            );
            return Err(AttemptFailure::Transport { message, retryable });
        }
        Err(_) => {
            return Err(AttemptFailure::Transport {
                message: format!("provider {} request timed out", spec.provider),
                retryable: true,
            });
        }
    };

    let status = response.status().as_u16();
    if status >= 400 {
        let retry_after = parse_retry_after(response.headers().get(RETRY_AFTER));
        let body = match read_body(response, deadline, spec.provider, MAX_ERROR_BYTES).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_string(),
            Err(_) => "error response body unavailable".to_string(),
        };
        return Err(AttemptFailure::Http {
            error: ProviderHttpError::new(status, body),
            retry_after,
        });
    }

    if spec.stream {
        return Ok(AttemptOutput::Stream(response));
    }

    let bytes = read_body(response, deadline, spec.provider, MAX_RESPONSE_BYTES).await?;
    Ok(AttemptOutput::Json {
        body: bytes,
        status,
    })
}

async fn read_body(
    mut response: reqwest::Response,
    deadline: Instant,
    provider: &Provider,
    limit: usize,
) -> Result<Bytes, AttemptFailure> {
    let mut body = bytes::BytesMut::new();
    loop {
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| AttemptFailure::Transport {
                message: format!("provider {provider} timed out reading response body"),
                retryable: true,
            })?
            .map_err(|err| AttemptFailure::Transport {
                retryable: should_retry_reqwest_error(&err),
                message: format!(
                    "provider {provider} failed reading response body: {}",
                    sanitize_transport_error(&err)
                ),
            })?;
        let Some(chunk) = chunk else {
            return Ok(body.freeze());
        };
        if chunk.len() > limit - body.len() {
            return Err(AttemptFailure::Transport {
                message: format!("provider {provider} response exceeds {limit} bytes"),
                retryable: false,
            });
        }
        body.extend_from_slice(&chunk);
    }
}

pub fn should_retry_status(status_code: u16) -> bool {
    matches!(status_code, 408 | 429) || status_code >= 500
}

fn should_retry_reqwest_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() {
        return false;
    }
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() || !err.is_status()
}

fn compute_backoff(
    attempt: usize,
    max_backoff: Duration,
    retry_after: Option<Duration>,
) -> Duration {
    if max_backoff.is_zero() {
        return Duration::ZERO;
    }
    let shift = attempt.saturating_sub(1).min(16) as u32;
    let exp_ms = 100u64.saturating_mul(1u64 << shift);
    let base = Duration::from_millis(exp_ms).min(max_backoff);
    match retry_after {
        Some(ra) if !ra.is_zero() => ra.min(max_backoff).max(base),
        _ => base,
    }
}

fn parse_retry_after(value: Option<&HeaderValue>) -> Option<Duration> {
    let raw = value?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// Remove URL query strings (which may include provider API keys such as Gemini `?key=...`)
/// before logging.
pub(crate) fn sanitize_url_for_log(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw);
    without_query
        .split('#')
        .next()
        .unwrap_or(without_query)
        .to_string()
}

/// Convert a `reqwest::Error` into a credential-safe string with URLs stripped and secrets redacted.
pub(crate) fn sanitize_transport_error(err: &reqwest::Error) -> String {
    let mut parts = Vec::new();
    if err.is_timeout() {
        parts.push("timeout".to_string());
    } else if err.is_connect() {
        parts.push("connection failed".to_string());
    }
    let mut raw = err.to_string();
    // Strip any `(http://...)` or `(https://...)` URL suffix reqwest may include,
    // keeping only scheme + host + path if present, or redacting query secrets.
    if let Some(url) = err.url() {
        let full = url.as_str();
        let safe = sanitize_url_for_log(full);
        raw = raw.replace(full, &safe);
    }
    let cleaned = sanitize_provider_error_body(&raw);
    if cleaned.is_empty() {
        if parts.is_empty() {
            "request failed".to_string()
        } else {
            parts.join(": ")
        }
    } else {
        cleaned
    }
}

/// Collapse whitespace, redact credential-like substrings, and bound the length of an error body.
pub fn sanitize_provider_error_body(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let redacted = redact_secrets(&collapsed);
    const MAX_ERROR_BODY_CHARS: usize = 240;
    if redacted.chars().count() > MAX_ERROR_BODY_CHARS {
        let mut out: String = redacted.chars().take(MAX_ERROR_BODY_CHARS).collect();
        out.push_str("...");
        out
    } else {
        redacted
    }
}

fn redact_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let len = bytes.len();

    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // 1. Query string keys: ?key=..., &key=..., ?api_key=..., &api_key=...
        if let Some((prefix_len, end)) = match_query_secret(lower_bytes, bytes, i) {
            out.push_str(&input[i..i + prefix_len]);
            out.push_str("[redacted]");
            i = end;
            continue;
        }

        // Only match token-like prefixes at a non-alphanumeric boundary
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            // 2. sk-<8+>, ms-<8+>, ms_<8+>
            if let Some(end) = match_prefixed_token(lower_bytes, bytes, i, b"sk-", 8, is_key_char)
                .or_else(|| match_prefixed_token(lower_bytes, bytes, i, b"ms-", 8, is_key_char))
                .or_else(|| match_prefixed_token(lower_bytes, bytes, i, b"ms_", 8, is_key_char))
                .or_else(|| match_prefixed_token(lower_bytes, bytes, i, b"aiza", 16, is_key_char))
            {
                out.push_str("[redacted]");
                i = end;
                continue;
            }

            // 3. bearer <8+>
            if let Some(end) = match_bearer_token(lower_bytes, bytes, i) {
                out.push_str("[redacted]");
                i = end;
                continue;
            }

            // 4. api_key / api-key / api key / apikey / x-api-key / x-goog-api-key followed by separator + <8+>
            if let Some(end) = match_labeled_api_key(lower_bytes, bytes, i) {
                out.push_str("[redacted]");
                i = end;
                continue;
            }
        }

        // Advance one UTF-8 character safely
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_bearer_or_api_value_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-'
}

fn is_query_value_char(b: u8) -> bool {
    !matches!(
        b,
        b'&' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b'>'
    )
}

fn match_prefixed_token(
    lower: &[u8],
    raw: &[u8],
    start: usize,
    prefix: &[u8],
    min_tail: usize,
    pred: fn(u8) -> bool,
) -> Option<usize> {
    if !lower[start..].starts_with(prefix) {
        return None;
    }
    let mut end = start + prefix.len();
    while end < raw.len() && pred(raw[end]) {
        end += 1;
    }
    if end - (start + prefix.len()) >= min_tail {
        Some(end)
    } else {
        None
    }
}

fn match_bearer_token(lower: &[u8], raw: &[u8], start: usize) -> Option<usize> {
    if !lower[start..].starts_with(b"bearer") {
        return None;
    }
    let mut pos = start + 6;
    let ws_start = pos;
    while pos < raw.len() && raw[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos == ws_start {
        return None;
    }
    let val_start = pos;
    while pos < raw.len() && is_bearer_or_api_value_char(raw[pos]) {
        pos += 1;
    }
    if pos - val_start >= 8 {
        Some(pos)
    } else {
        None
    }
}

fn match_labeled_api_key(lower: &[u8], raw: &[u8], start: usize) -> Option<usize> {
    const LABELS: &[&[u8]] = &[
        b"x-goog-api-key",
        b"x-api-key",
        b"api_key",
        b"api-key",
        b"api key",
        b"apikey",
    ];
    let label = LABELS
        .iter()
        .find(|&&lbl| lower[start..].starts_with(lbl))?;
    let mut pos = start + label.len();
    let sep_start = pos;
    while pos < raw.len() && matches!(raw[pos], b'"' | b'\'' | b' ' | b':' | b'=') {
        pos += 1;
    }
    if pos == sep_start {
        return None;
    }
    let val_start = pos;
    while pos < raw.len() && is_bearer_or_api_value_char(raw[pos]) {
        pos += 1;
    }
    if pos - val_start >= 8 {
        Some(pos)
    } else {
        None
    }
}

fn match_query_secret(lower: &[u8], raw: &[u8], start: usize) -> Option<(usize, usize)> {
    const PREFIXES: &[&[u8]] = &[
        b"?api_key=",
        b"&api_key=",
        b"?apikey=",
        b"&apikey=",
        b"?key=",
        b"&key=",
    ];
    let prefix = PREFIXES.iter().find(|&&p| lower[start..].starts_with(p))?;
    let mut end = start + prefix.len();
    while end < raw.len() && is_query_value_char(raw[end]) {
        end += 1;
    }
    if end > start + prefix.len() {
        Some((prefix.len(), end))
    } else {
        None
    }
}

/// Parsed Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Incremental UTF-8-safe Server-Sent Events parser handling arbitrary chunk splits.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    state: SseFrameState,
}

#[derive(Debug, Default)]
struct SseFrameState {
    current_event: String,
    current_data: String,
    has_data: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of raw bytes and collect all complete SSE events emitted so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        // Earlier pushes already scanned the retained, unterminated line.
        let mut scan = self.buffer.len();
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut cursor = 0;

        while let Some(rel_nl) = self.buffer[scan..].iter().position(|&b| b == b'\n') {
            let line_end = scan + rel_nl;
            let mut slice = &self.buffer[cursor..line_end];
            if slice.ends_with(b"\r") {
                slice = &slice[..slice.len() - 1];
            }
            let line = String::from_utf8_lossy(slice);
            self.state.process_line(&line, &mut events);
            cursor = line_end + 1;
            scan = cursor;
        }

        if cursor > 0 {
            self.buffer.drain(..cursor);
        }
        events
    }

    /// Flush any remaining partial line and pending SSE event at stream EOF.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut slice = self.buffer.as_slice();
            if slice.ends_with(b"\r") {
                slice = &slice[..slice.len() - 1];
            }
            let line = String::from_utf8_lossy(slice);
            self.state.process_line(&line, &mut events);
            self.buffer.clear();
        }
        self.state.emit_current(&mut events);
        events
    }
}

impl SseFrameState {
    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.emit_current(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.find(':') {
            Some(idx) => {
                let rest = &line[idx + 1..];
                (&line[..idx], rest.strip_prefix(' ').unwrap_or(rest))
            }
            None => (line, ""),
        };
        match field {
            "event" => {
                self.current_event = value.to_string();
            }
            "data" => {
                if self.has_data {
                    self.current_data.push('\n');
                }
                self.current_data.push_str(value);
                self.has_data = true;
            }
            _ => {}
        }
    }

    fn emit_current(&mut self, out: &mut Vec<SseEvent>) {
        if !self.current_event.is_empty() || self.has_data {
            out.push(SseEvent {
                event: std::mem::take(&mut self.current_event),
                data: std::mem::take(&mut self.current_data),
            });
            self.has_data = false;
        }
    }
}

/// Consume a streaming `reqwest::Response` as SSE events bounded by `deadline`.
pub(crate) async fn read_sse_response<F, Fut>(
    response: reqwest::Response,
    provider: &Provider,
    deadline: Instant,
    mut on_event: F,
) -> Result<(), DomainError>
where
    F: FnMut(SseEvent) -> Fut,
    Fut: Future<Output = Result<(), DomainError>>,
{
    let mut parser = SseParser::new();
    let mut byte_stream = response.bytes_stream();
    let mut remaining = MAX_RESPONSE_BYTES;

    loop {
        let next_chunk = match tokio::time::timeout_at(deadline, byte_stream.next()).await {
            Ok(item) => item,
            Err(_) => {
                return Err(DomainError::Unavailable(format!(
                    "provider {provider} stream timed out"
                )));
            }
        };
        match next_chunk {
            Some(Ok(chunk)) => {
                remaining = remaining.checked_sub(chunk.len()).ok_or_else(|| {
                    DomainError::Unavailable(format!(
                        "provider {provider} stream exceeds {MAX_RESPONSE_BYTES} bytes"
                    ))
                })?;
                for event in parser.push(&chunk) {
                    tokio::time::timeout_at(deadline, on_event(event))
                        .await
                        .map_err(|_| {
                            DomainError::Unavailable(format!(
                                "provider {provider} stream consumer timed out"
                            ))
                        })??;
                }
            }
            Some(Err(err)) => {
                return Err(DomainError::Unavailable(format!(
                    "provider {provider} stream read error: {}",
                    sanitize_transport_error(&err)
                )));
            }
            None => break,
        }
    }

    for event in parser.finish() {
        tokio::time::timeout_at(deadline, on_event(event))
            .await
            .map_err(|_| {
                DomainError::Unavailable(format!("provider {provider} stream consumer timed out"))
            })??;
    }
    Ok(())
}

/// Forward a [`StreamEvent`] to the caller channel, propagating cancellation if closed.
pub(crate) async fn emit_stream_event(
    tx: &mpsc::Sender<StreamEvent>,
    event: StreamEvent,
) -> Result<(), DomainError> {
    tx.send(event)
        .await
        .map_err(|_| DomainError::Unavailable("stream receiver closed".into()))
}

/// Percent-encode a single URL path segment (RFC 3986 unreserved characters pass through).
pub(crate) fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn provider_http_error_redacts_secrets_and_truncates() {
        let sk_fixture = ["sk", "placeholder", "0000000000"].join("-");
        let gemini_fixture = ["AIza", "Placeholder", "0000000000000000"].concat();
        let body = format!(
            r#"{{"error":"bad key {sk_fixture} and bearer abcdefghijklmnop and ?key={gemini_fixture}", "prompt":"{}"}}"#,
            "x".repeat(400)
        );
        let err = ProviderHttpError::new(401, body).to_string();

        assert!(!err.contains(&sk_fixture), "leaked sk: {err}");
        assert!(!err.contains("abcdefghijklmnop"), "leaked bearer: {err}");
        assert!(!err.contains(&gemini_fixture), "leaked gemini key: {err}");
        assert!(err.contains("status=401"), "missing status: {err}");
        assert!(
            err.contains("[redacted]"),
            "missing redaction marker: {err}"
        );
        assert!(err.chars().count() <= 320, "error too long: {}", err.len());
    }

    #[test]
    fn sanitize_redacts_labeled_api_keys_and_preserves_normal_words() {
        let header_val = ["ant", "placeholder", "000000000"].join("_");
        let query_val = ["placeholder", "value", "00000"].join("_");
        let input = format!(
            r#"task-1234567890 failed with x-api-key: "{header_val}" and api_key={query_val}"#
        );
        let out = sanitize_provider_error_body(&input);
        assert!(
            out.contains("task-1234567890"),
            "false positive redaction: {out}"
        );
        assert!(!out.contains(&header_val), "leaked x-api-key: {out}");
        assert!(!out.contains(&query_val), "leaked api_key: {out}");
    }

    #[test]
    fn sse_parser_handles_chunk_boundaries_crlf_comments_and_multiline_data() {
        let payload = b": keep-alive\r\nevent: message_start\r\ndata: {\"a\":1}\r\n\r\ndata: line1\ndata: line2\n\ndata: [DONE]";
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        // Feed 3 bytes at a time to exercise arbitrary split boundaries.
        for chunk in payload.chunks(3) {
            events.extend(parser.push(chunk));
        }
        events.extend(parser.finish());

        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: "message_start".into(),
                    data: "{\"a\":1}".into(),
                },
                SseEvent {
                    event: String::new(),
                    data: "line1\nline2".into(),
                },
                SseEvent {
                    event: String::new(),
                    data: "[DONE]".into(),
                },
            ]
        );
    }

    #[test]
    fn sse_parser_handles_split_utf8_characters() {
        let payload = "data: 你好世界\n\n".as_bytes();
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for b in payload {
            events.extend(parser.push(std::slice::from_ref(b)));
        }
        events.extend(parser.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "你好世界");
    }

    #[tokio::test]
    async fn http_client_retries_429_and_503_then_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let responses = [
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 12\r\nConnection: close\r\n\r\nrate limited",
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            ];
            for resp in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });

        let http =
            HttpClient::new(Duration::from_secs(5)).with_retry_policy(3, Duration::from_millis(10));
        let (body, status) = http
            .do_json_request(
                &Provider::OpenAICompatible,
                reqwest::Method::POST,
                &format!("http://{addr}/test"),
                &[("Authorization", "Bearer sk-test-1234567890")],
                &serde_json::json!({"hello": "world"}),
            )
            .await
            .unwrap();

        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), br#"{"ok":true}"#);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_client_does_not_retry_401_and_redacts_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_server = attempts.clone();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            attempts_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":"invalid sk-secret-999999999"}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let http =
            HttpClient::new(Duration::from_secs(5)).with_retry_policy(3, Duration::from_millis(10));
        let err = http
            .do_json_request(
                &Provider::OpenAICompatible,
                reqwest::Method::POST,
                &format!("http://{addr}/test"),
                &[],
                &serde_json::json!({}),
            )
            .await
            .unwrap_err();

        server.await.unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        match err {
            DomainError::Unauthorized(msg) => {
                assert!(msg.contains("status=401"));
                assert!(!msg.contains("sk-secret-999999999"));
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_client_respects_atomic_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = sock.shutdown().await;
        });

        let http =
            HttpClient::new(Duration::from_secs(10)).with_retry_policy(1, Duration::from_millis(5));
        http.set_timeout(Duration::from_millis(60));
        assert_eq!(http.timeout(), Duration::from_millis(60));

        let err = http
            .do_json_request(
                &Provider::Gemini,
                reqwest::Method::POST,
                &format!(
                    "http://{addr}/models/gemini:generateContent?key=AIzaSySuperSecret1234567890"
                ),
                &[],
                &serde_json::json!({}),
            )
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(
            !msg.contains("AIzaSySuperSecret1234567890"),
            "leaked url key: {msg}"
        );
        assert!(matches!(err, DomainError::Unavailable(_)));
    }

    #[tokio::test]
    async fn http_client_retries_transient_connection_reset_and_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Attempt 1: immediately close socket without sending HTTP response
            {
                let (sock, _) = listener.accept().await.unwrap();
                drop(sock);
            }
            // Attempt 2: return 200 OK
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"retry\":\"ok\"}";
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });

        let client = new_http_client();
        let timeout = AtomicDuration::new(Duration::from_secs(5));
        let (body, status) = do_json_request(
            &client,
            &Provider::OpenAICompatible,
            reqwest::Method::POST,
            &format!("http://{addr}/retry"),
            &[],
            &serde_json::json!({"ping": 1}),
            &timeout,
        )
        .await
        .unwrap();

        server.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(body.as_ref(), br#"{"retry":"ok"}"#);
    }
}
