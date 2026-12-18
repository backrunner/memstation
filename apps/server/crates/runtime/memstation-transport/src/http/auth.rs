use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use memstation_config::{ADMIN_SESSION_COOKIE_NAME, rate_limit_key};
use memstation_domain::{
    AccessContext, Audience, CAPABILITY_CANDIDATES_WRITE, CAPABILITY_EVENTS_WRITE,
    CAPABILITY_FILES_READ, CAPABILITY_FILES_WRITE, CAPABILITY_GATEWAY, CAPABILITY_MEMORY_EDIT,
    CAPABILITY_MEMORY_EXPORT, CAPABILITY_MEMORY_FORGET, CAPABILITY_MEMORY_READ,
    CAPABILITY_SOURCES_READ, CAPABILITY_SOURCES_RETRACT, CAPABILITY_USAGE_READ, DomainError,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::state::AppState;

const DEFAULT_CORS_ALLOWED_HEADERS: &str = "Accept, Authorization, Content-Type, Idempotency-Key, \
    X-Admin-Token, X-Api-Key, X-MemStation-Admin-Token, X-MemStation-Audience, \
    X-MemStation-End-Conversation, X-MemStation-Inject-Context, X-MemStation-Inject-Tools, \
    X-MemStation-Memory-Persist, X-MemStation-Mode, X-MemStation-Provider, \
    X-MemStation-Session, X-MemStation-Source-Retain, X-MemStation-Tool-Write, \
    X-MemStation-Workspace";

const CORS_EXPOSED_HEADERS: &str = "X-MemStation-Conversation-ID, X-MemStation-Request-ID, \
    X-MemStation-Memory-Persist, X-MemStation-Source-Retain";

/// Standard MemStation JSON error envelope: `{"error": {"code": ..., "message": ...}}`.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn unavailable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
    }

    pub fn internal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body: Value = json!({
            "error": {
                "code": self.code,
                "message": self.message,
            }
        });
        (self.status, Json(body)).into_response()
    }
}

impl From<DomainError> for ApiError {
    fn from(err: DomainError) -> Self {
        map_domain_error(err)
    }
}

#[test]
fn relation_timeout_preserves_http_unavailable_codes() {
    let response = map_domain_error(DomainError::RelationTimeout);
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.code, "unavailable");
    let lifecycle = map_lifecycle_error(DomainError::RelationTimeout);
    assert_eq!(lifecycle.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(lifecycle.code, "memory_unavailable");
}

pub fn map_domain_error(err: DomainError) -> ApiError {
    match err {
        DomainError::Validation(msg) => ApiError::bad_request("invalid_request", msg),
        DomainError::Unauthorized(msg) => ApiError::unauthorized(msg),
        DomainError::AccessDenied => ApiError::forbidden("access_denied", "access denied"),
        DomainError::AccessNotFound | DomainError::ConversationNotFound => {
            ApiError::not_found("not_found", err.to_string())
        }
        DomainError::NotFound(msg) => ApiError::not_found("not_found", msg),
        DomainError::AccessConflict => ApiError::conflict(
            "revision_conflict",
            "resource changed; reload before saving",
        ),
        DomainError::Conflict(msg) => ApiError::conflict("conflict", msg),
        DomainError::RateLimited(msg) => {
            ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", msg)
        }
        DomainError::RelationTimeout => ApiError::unavailable("unavailable", err.to_string()),
        DomainError::Unavailable(msg) => ApiError::unavailable("unavailable", msg),
        DomainError::MemoryTaskObsolete => ApiError::conflict("obsolete", err.to_string()),
        DomainError::Internal(msg) => ApiError::internal("internal_error", msg),
    }
}

pub fn map_identity_error(err: DomainError) -> ApiError {
    match err {
        DomainError::Validation(msg) => ApiError::bad_request("invalid_request", msg),
        DomainError::AccessNotFound | DomainError::NotFound(_) => {
            ApiError::not_found("not_found", "identity not found")
        }
        DomainError::AccessConflict | DomainError::Conflict(_) => ApiError::conflict(
            "revision_conflict",
            "identity changed; reload before saving",
        ),
        DomainError::AccessDenied => ApiError::forbidden("access_denied", "identity access denied"),
        other => map_domain_error(other),
    }
}

pub fn map_gateway_error(err: DomainError) -> ApiError {
    match err {
        DomainError::AccessDenied | DomainError::AccessConflict => map_identity_error(err),
        DomainError::Validation(msg) => ApiError::bad_request("invalid_request", msg),
        DomainError::Unauthorized(msg) => ApiError::unauthorized(msg),
        other => ApiError::new(StatusCode::BAD_GATEWAY, "provider_error", other.to_string()),
    }
}

pub fn map_lifecycle_error(err: DomainError) -> ApiError {
    match err {
        DomainError::Validation(msg) => ApiError::bad_request("invalid_request", msg),
        DomainError::AccessDenied => {
            ApiError::forbidden("access_denied", "workspace access denied")
        }
        DomainError::AccessNotFound | DomainError::NotFound(_) => {
            ApiError::not_found("not_found", "record not found")
        }
        DomainError::AccessConflict => {
            ApiError::conflict("revision_conflict", "record changed; reload before saving")
        }
        DomainError::Conflict(msg) => ApiError::conflict("idempotency_conflict", msg),
        DomainError::RelationTimeout => {
            ApiError::unavailable("memory_unavailable", err.to_string())
        }
        DomainError::Unavailable(msg) => ApiError::unavailable("memory_unavailable", msg),
        other => map_domain_error(other),
    }
}

/// Authenticated proxy / data-plane principal extracted from Bearer API Key + workspace/audience headers.
#[derive(Debug, Clone)]
pub struct ProxyAuth(pub AccessContext);

impl FromRequestParts<Arc<AppState>> for ProxyAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let token = extract_bearer_or_api_key(&parts.headers)
            .ok_or_else(|| ApiError::unauthorized("invalid api key"))?;

        let workspace_values: Vec<&str> = parts
            .headers
            .get_all("x-memstation-workspace")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if workspace_values.len() > 1 {
            return Err(ApiError::forbidden(
                "access_denied",
                "workspace access denied",
            ));
        }
        let target_workspace = workspace_values
            .first()
            .map(|s| s.trim())
            .unwrap_or_default();

        let audience_values: Vec<&str> = parts
            .headers
            .get_all("x-memstation-audience")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if audience_values.len() > 1 {
            return Err(ApiError::forbidden(
                "access_denied",
                "audience access denied",
            ));
        }
        let audience = match audience_values.first().map(|s| s.trim()) {
            Some(raw) if !raw.is_empty() => Some(parse_audience_header(raw)?),
            _ => None,
        };

        let mut access = state
            .services
            .api_keys
            .authenticate_raw(&token)
            .await
            .map_err(|err| match err {
                DomainError::AccessDenied => {
                    ApiError::forbidden("access_denied", "workspace access denied")
                }
                _ => ApiError::unauthorized("invalid api key"),
            })?;

        if !target_workspace.is_empty() || audience.is_some() {
            access = state
                .services
                .api_keys
                .resolve_access(&access, target_workspace, audience.as_ref())
                .await
                .map_err(|_| ApiError::forbidden("access_denied", "workspace access denied"))?;
        }

        let path = parts.uri.path();
        let required_cap = proxy_capability(&parts.method, path);
        if !required_cap.is_empty() && !access.allows(required_cap) {
            return Err(ApiError::forbidden("access_denied", "capability required"));
        }

        let rl_key = rate_limit_key(&access.user_id, &token, path);
        if !state.rate_limiter.allow(&rl_key) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "proxy rate limit exceeded",
            ));
        }

        Ok(ProxyAuth(access))
    }
}

/// Authenticated admin session extractor accepting `x-admin-token` / `x-memstation-admin-token`
/// header OR signed `memstation_admin_session` HttpOnly cookie, with CSRF Origin validation.
#[derive(Debug, Clone)]
pub struct AdminAuth;

impl FromRequestParts<Arc<AppState>> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        check_admin_origin(state, &parts.headers)?;
        if is_admin_authenticated(state, &parts.headers) {
            Ok(AdminAuth)
        } else {
            Err(ApiError::unauthorized("admin authentication required"))
        }
    }
}

/// Validates the `Origin` header on admin routes against the live CORS allowlist.
pub fn check_admin_origin(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !state.cors_origin_allowed(origin)
    {
        return Err(ApiError::forbidden(
            "forbidden_origin",
            "admin request origin is not allowed",
        ));
    }
    Ok(())
}

/// Checks whether the incoming request carries a valid admin token header or signed session cookie.
pub fn is_admin_authenticated(state: &AppState, headers: &HeaderMap) -> bool {
    if let Some(token) = headers
        .get("x-admin-token")
        .or_else(|| headers.get("x-memstation-admin-token"))
        .and_then(|v| v.to_str().ok())
        && state.authenticate_admin_token(token)
    {
        return true;
    }

    if let Some(cookie_val) = extract_cookie(headers, ADMIN_SESSION_COOKIE_NAME)
        && state.verify_admin_cookie(&cookie_val)
    {
        return true;
    }

    false
}

/// Formats the `Set-Cookie` header value for the admin session cookie.
pub fn build_admin_session_cookie(state: &AppState, value: &str, max_age: i64) -> String {
    let cross_site = state.session_cookie_cross_site();
    let same_site = if cross_site { "None" } else { "Strict" };
    let secure = state.config.session_cookie_secure || cross_site;
    let effective_max_age = max_age.max(0);
    let mut cookie = format!(
        "{ADMIN_SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite={same_site}; Max-Age={effective_max_age}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Parses a `Cookie` header and extracts the value of `name`.
pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// Extracts a bearer token from `Authorization: Bearer <key>` or `X-Api-Key: <key>`.
pub fn extract_bearer_or_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let token = key.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAudience {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    actor_ids: Vec<String>,
}

/// Strictly parses `X-MemStation-Audience` JSON (`{"kind":"workspace"}` or `{"kind":"direct"|"private","actor_ids":[...]}`).
pub fn parse_audience_header(raw: &str) -> Result<Audience, ApiError> {
    if raw.len() > 4096 {
        return Err(ApiError::forbidden(
            "access_denied",
            "audience access denied",
        ));
    }
    let parsed: RawAudience = serde_json::from_str(raw)
        .map_err(|_| ApiError::forbidden("access_denied", "audience access denied"))?;
    Ok(Audience {
        kind: parsed.kind,
        actor_ids: parsed.actor_ids,
    })
}

/// Maps a proxy/data-plane HTTP route + method to its required capability.
pub fn proxy_capability(method: &Method, path: &str) -> &'static str {
    if matches!(
        path,
        "/api/v1/identity" | "/api/v1/workspaces" | "/api/v1/capabilities"
    ) {
        return "";
    }
    if path.starts_with("/api/v1/events")
        || path.starts_with("/api/v1/ingestions")
        || path.starts_with("/api/v1/conversations")
    {
        return CAPABILITY_EVENTS_WRITE;
    }
    if path.starts_with("/api/v1/sources") {
        if *method == Method::POST {
            return CAPABILITY_SOURCES_RETRACT;
        }
        return CAPABILITY_SOURCES_READ;
    }
    if path.starts_with("/api/v1/exports") {
        return CAPABILITY_MEMORY_EXPORT;
    }
    if path.starts_with("/api/v1/operations") {
        return "";
    }
    if path.starts_with("/api/v1/usage") {
        return CAPABILITY_USAGE_READ;
    }
    if path == "/api/v1/memory/forget" {
        return CAPABILITY_MEMORY_FORGET;
    }
    if path.starts_with("/api/v1/memory/candidates") {
        return CAPABILITY_CANDIDATES_WRITE;
    }
    if path.starts_with("/v1/files") {
        if *method == Method::GET {
            return CAPABILITY_FILES_READ;
        }
        return CAPABILITY_FILES_WRITE;
    }
    if path.starts_with("/api/v1/memory") {
        if *method == Method::PUT || *method == Method::DELETE {
            return CAPABILITY_MEMORY_EDIT;
        }
        return CAPABILITY_MEMORY_READ;
    }
    CAPABILITY_GATEWAY
}

/// Dynamic CORS middleware reading the live allowlist from `SystemConfigService`.
pub async fn cors_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let requested_headers = req
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_options = req.method() == Method::OPTIONS;
    let allowed = !origin.is_empty() && state.cors_origin_allowed(&origin);

    let mut resp = if is_options {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };

    if allowed {
        let headers = resp.headers_mut();
        if let Ok(val) = HeaderValue::from_str(&origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        let allow_headers = requested_headers
            .as_deref()
            .unwrap_or(DEFAULT_CORS_ALLOWED_HEADERS);
        if let Ok(val) = HeaderValue::from_str(allow_headers) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, val);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(CORS_EXPOSED_HEADERS),
        );
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.append(
            header::VARY,
            HeaderValue::from_static("Access-Control-Request-Headers"),
        );
    }

    resp
}

/// Prevents broker loopback into the gateway and enforces the optional deletion-recovery barrier.
pub async fn memory_barrier_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let is_internal_call = req
        .headers()
        .get("x-memstation-internal-call")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !v.trim().is_empty());

    if is_internal_call
        && matches!(
            path,
            "/v1/chat/completions" | "/v1/responses" | "/v1/messages"
        )
    {
        return ApiError::conflict(
            "broker_loop",
            "AI broker must not route through MemStation gateway",
        )
        .into_response();
    }

    let exempt = path.starts_with("/health/")
        || matches!(
            path,
            "/api/admin/config"
                | "/api/admin/login"
                | "/api/admin/logout"
                | "/api/admin/session"
                | "/v1/models"
                | "/api/v1/capabilities"
        )
        || (path.starts_with("/api/admin/workspaces/")
            && path.ends_with("/lifecycle/capabilities"));

    if !exempt && state.check_data_ready().is_err() {
        return ApiError::unavailable(
            "memory_recovery_pending",
            "memory data is unavailable until deletion history and recovery are verified",
        )
        .into_response();
    }

    next.run(req).await
}

/// Convenience header helper to set `Cache-Control: no-store`.
pub fn no_store_headers() -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    map
}

/// Convenience helper for inserting a header by name/value safely.
pub fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let (Ok(hname), Ok(hval)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(hname, hval);
    }
}
