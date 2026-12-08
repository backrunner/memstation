use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use crate::error::ExtractorError;
use crate::extractor::SpanExtractor;
use crate::gate::InferenceGate;
use crate::normalize::{
    extract_request, validate_query_timeout_header, validate_request, validate_token,
    verify_bearer_token,
};
use crate::types::{
    DEFAULT_MAX_WAITERS, DEFAULT_SOURCE_WAIT_SECS, ErrorResponse, ExtractRequest,
    ExtractionPurpose, HealthResponse, MAX_BODY,
};

/// Query timeout header required on `POST /entities`.
pub const HEADER_TIMEOUT_MS: &str = "x-memstation-timeout-ms";

/// Computes a deterministic SHA-256 hex digest of the compiled extractor source modules.
pub fn compute_code_sha256() -> String {
    let mut hasher = Sha256::new();
    for source in [
        include_str!("lib.rs"),
        include_str!("error.rs"),
        include_str!("types.rs"),
        include_str!("normalize.rs"),
        include_str!("gate.rs"),
        include_str!("extractor.rs"),
        include_str!("gliner.rs"),
        include_str!("http.rs"),
    ] {
        hasher.update(source.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Returns the cached SHA-256 hex digest identifying the running extractor code.
pub fn code_sha256() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(compute_code_sha256).as_str()
}

/// Configuration for the standalone Axum HTTP extractor server.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub token: String,
    pub source_wait: Duration,
    pub max_waiters: usize,
}

impl HttpConfig {
    /// Creates an [`HttpConfig`] with MemStation default queue wait (10s) and max waiters (8).
    pub fn new(token: impl Into<String>) -> Result<Self, ExtractorError> {
        let token = token.into();
        validate_token(&token)?;
        Ok(Self {
            token,
            source_wait: Duration::from_secs(DEFAULT_SOURCE_WAIT_SECS),
            max_waiters: DEFAULT_MAX_WAITERS,
        })
    }

    /// Overrides the queue wait duration for background `POST /extract` source requests.
    pub fn with_source_wait(mut self, source_wait: Duration) -> Self {
        self.source_wait = source_wait;
        self
    }

    /// Overrides the maximum number of queued waiters in [`InferenceGate`].
    pub fn with_max_waiters(mut self, max_waiters: usize) -> Self {
        self.max_waiters = max_waiters;
        self
    }
}

/// Shared state held by the standalone extractor Axum router.
#[derive(Clone)]
pub struct ExtractorState {
    extractor: Arc<dyn SpanExtractor>,
    gate: Arc<InferenceGate>,
    token: Arc<String>,
    source_wait: Duration,
    code_sha256: Arc<String>,
}

impl ExtractorState {
    /// Constructs validated HTTP server state around `extractor` and `config`.
    pub fn new(
        extractor: Arc<dyn SpanExtractor>,
        config: HttpConfig,
    ) -> Result<Self, ExtractorError> {
        validate_token(&config.token)?;
        Ok(Self {
            extractor,
            gate: Arc::new(InferenceGate::new(config.max_waiters)),
            token: Arc::new(config.token),
            source_wait: config.source_wait,
            code_sha256: Arc::new(code_sha256().to_string()),
        })
    }

    /// Returns the shared single-slot [`InferenceGate`].
    pub fn gate(&self) -> &Arc<InferenceGate> {
        &self.gate
    }

    /// Returns the underlying [`SpanExtractor`].
    pub fn extractor(&self) -> &Arc<dyn SpanExtractor> {
        &self.extractor
    }

    /// Returns the code SHA-256 digest reported on readiness endpoints.
    pub fn code_sha256(&self) -> &str {
        self.code_sha256.as_str()
    }
}

/// Builds the standalone Axum HTTP router implementing MemStation's local extractor contract:
/// - `GET /health/ready` and `GET /health`
/// - `POST /extract` (source extraction + semantic routing classification)
/// - `POST /entities` (interactive query span extraction only, requires `X-Memstation-Timeout-Ms`)
pub fn build_router(state: ExtractorState) -> Router {
    Router::new()
        .route("/health/ready", get(health_handler))
        .route("/health", get(health_handler))
        .route("/extract", post(extract_source_handler))
        .route("/entities", post(extract_query_handler))
        .method_not_allowed_fallback(not_found_handler)
        .fallback(not_found_handler)
        .with_state(state)
}

/// Binds `addr` and serves the standalone extractor HTTP server until shutdown.
pub async fn serve(addr: SocketAddr, state: ExtractorState) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_with_listener(listener, state).await
}

/// Serves the standalone extractor HTTP server on a pre-bound [`TcpListener`].
pub async fn serve_with_listener(
    listener: TcpListener,
    state: ExtractorState,
) -> anyhow::Result<()> {
    let bound_addr = listener.local_addr()?;
    let identity = state.extractor.identity();
    tracing::info!(
        addr = %bound_addr,
        backend = %identity.backend,
        model = %identity.model,
        revision = %identity.revision,
        splitter = %identity.splitter,
        "starting memstation-extractor HTTP server"
    );
    axum::serve(listener, build_router(state)).await?;
    Ok(())
}

fn json_response<T: Serialize>(
    status: StatusCode,
    payload: &T,
    retry_after: Option<&str>,
) -> Response {
    let body = match serde_json::to_vec(payload) {
        Ok(raw) => raw,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (CONTENT_TYPE, HeaderValue::from_static("application/json")),
                    (CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                r#"{"error":"inference_failed"}"#,
            )
                .into_response();
        }
    };

    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(seconds) = retry_after
        && let Ok(val) = HeaderValue::from_str(seconds)
    {
        headers.insert(RETRY_AFTER, val);
    }
    response
}

fn error_response(status: StatusCode, code: &str, retry_after: Option<&str>) -> Response {
    json_response(
        status,
        &ErrorResponse {
            error: code.to_string(),
        },
        retry_after,
    )
}

async fn health_handler(State(state): State<ExtractorState>) -> Response {
    let identity = state.extractor.identity();
    let payload = HealthResponse {
        ready: true,
        status: "ok".to_string(),
        backend: identity.backend,
        model: identity.model,
        revision: identity.revision,
        splitter: identity.splitter,
        code_sha256: state.code_sha256.as_ref().clone(),
    };
    json_response(StatusCode::OK, &payload, None)
}

#[derive(Serialize)]
struct NotReadyResponse {
    ready: bool,
    code_sha256: String,
}

async fn not_found_handler(State(state): State<ExtractorState>, method: Method) -> Response {
    if method == Method::GET {
        json_response(
            StatusCode::NOT_FOUND,
            &NotReadyResponse {
                ready: false,
                code_sha256: state.code_sha256.as_ref().clone(),
            },
            None,
        )
    } else {
        error_response(StatusCode::NOT_FOUND, "not_found", None)
    }
}

async fn extract_source_handler(
    State(state): State<ExtractorState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_extraction(state, headers, body, ExtractionPurpose::Source).await
}

async fn extract_query_handler(
    State(state): State<ExtractorState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_extraction(state, headers, body, ExtractionPurpose::Query).await
}

async fn handle_extraction(
    state: ExtractorState,
    headers: HeaderMap,
    body: Body,
    purpose: ExtractionPurpose,
) -> Response {
    // 1. Constant-time Bearer token check before reading body or touching the inference queue.
    let auth_header = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    if !verify_bearer_token(auth_header, state.token.as_str()) {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", None);
    }

    // 2. Enforce MAX_BODY before deserializing.
    if let Some(len_header) = headers.get(CONTENT_LENGTH) {
        let parsed = len_header
            .to_str()
            .ok()
            .and_then(|s| s.parse::<usize>().ok());
        match parsed {
            Some(len) if len > 0 && len <= MAX_BODY => {}
            _ => return error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None),
        }
    }

    let raw_body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => return error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None),
    };

    // 3. Strict JSON parsing and request/header validation BEFORE queue admission.
    let payload: ExtractRequest = match serde_json::from_slice(&raw_body) {
        Ok(req) => req,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None),
    };

    let identity = state.extractor.identity();
    if validate_request(&payload, &identity, purpose).is_err() {
        return error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None);
    }

    let wait = match purpose {
        ExtractionPurpose::Source => state.source_wait,
        ExtractionPurpose::Query => {
            let timeout_str = headers
                .get(HEADER_TIMEOUT_MS)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let Ok(timeout_ms) = validate_query_timeout_header(timeout_str) else {
                return error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None);
            };
            // Reserve half the caller budget for inference and posting lookup.
            Duration::from_micros(timeout_ms * 500)
        }
    };

    // 4. Acquire the single inference slot. Client disconnect drops this future cleanly
    //    and removes the queued waiter without ever running inference.
    let priority = purpose == ExtractionPurpose::Query;
    let Some(permit) = state.gate.acquire_async(wait, priority).await else {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "busy", Some("1"));
    };

    // 5. Run synchronous inference on the blocking pool while holding the gate permit.
    let extractor = Arc::clone(&state.extractor);
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        extract_request(&payload, extractor.as_ref(), purpose)
    })
    .await;

    match outcome {
        Ok(Ok(result)) => json_response(StatusCode::OK, &result, None),
        Ok(Err(err)) if err.is_client_error() => {
            error_response(StatusCode::BAD_REQUEST, "invalid_extraction", None)
        }
        Ok(Err(_)) | Err(_) => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "inference_failed", None)
        }
    }
}
