use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use memstation_domain::{
    AuditEvent, ConversationRecord, DomainError, EntityAlias, KeyMemory, MemoryDocument,
    MemoryGeneration, MemoryType, Provider, SearchInput, TaskMessage, UnifiedMessage,
    WorkspaceGrant, parse_rerank_model, personal_workspace_id, validate_relation_mode,
};
use memstation_service::{
    AuditListOptions, ConnectionUpdateInput, CreateApiKeyOptions, CreateRebuildInput,
    ProviderConfigSummary, ProviderConfigUpdate, ProviderScope, SystemConfigPatch,
    UserSettingsSnapshot, UserSettingsUpdate,
};
use memstation_store::KeyMemoryQuery;
use memstation_worker::default_queue_names;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::http::auth::{
    AdminAuth, ApiError, build_admin_session_cookie, check_admin_origin, is_admin_authenticated,
    map_domain_error, map_identity_error, no_store_headers,
};
use crate::http::memory_api::{
    filter_key_memories, parse_csv_memory_types, parse_csv_time_tiers, parse_memory_types,
    parse_optional_rfc3339, parse_time_tiers, read_blob_response,
};
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Health Endpoints (`/health/live`, `/health/ready`)
// ---------------------------------------------------------------------------

/// `GET /health/live`
pub async fn health_live_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "live",
        "version": state.config.version,
        "mode": "gateway",
    }))
}

/// `GET /health/ready`
pub async fn health_ready_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (all_ok, components) = state.health.evaluate().await;
    let mut services = Map::new();
    for c in &components {
        services.insert(c.name.clone(), Value::String(c.status.clone()));
    }
    let (code, status) = if all_ok {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "degraded")
    };
    (
        code,
        Json(json!({
            "status": status,
            "version": state.config.version,
            "mode": "gateway",
            "services": Value::Object(services),
        })),
    )
}

// ---------------------------------------------------------------------------
// Admin Auth (`/api/admin/login`, `/api/admin/logout`, `/api/admin/session`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct LoginJsonBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    admin_token: String,
    #[serde(default, rename = "adminToken")]
    admin_token_camel: String,
}

/// `POST /api/admin/login`
pub async fn admin_login_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    check_admin_origin(&state, &headers)?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();

    let token = if content_type.starts_with("application/x-www-form-urlencoded") {
        parse_form_token(&body)
    } else if !body.is_empty() {
        let parsed: LoginJsonBody = serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
        if !parsed.token.trim().is_empty() {
            parsed.token
        } else if !parsed.admin_token.trim().is_empty() {
            parsed.admin_token
        } else {
            parsed.admin_token_camel
        }
    } else {
        String::new()
    };

    if !state.authenticate_admin_token(&token) {
        return Err(ApiError::unauthorized("invalid admin token"));
    }

    let cookie_value = state.session.issue("admin");
    let cookie_header =
        build_admin_session_cookie(&state, &cookie_value, state.session.max_age_secs());

    record_admin_audit(&state, "admin_login", "session", "admin", HashMap::new()).await;

    let mut resp = (StatusCode::OK, Json(json!({ "authenticated": true }))).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie_header) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    Ok(resp)
}

/// `POST /api/admin/logout`
pub async fn admin_logout_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    check_admin_origin(&state, &headers)?;
    if is_admin_authenticated(&state, &headers) {
        record_admin_audit(&state, "admin_logout", "session", "admin", HashMap::new()).await;
    }

    let cookie_header = build_admin_session_cookie(&state, "", -1);
    let mut resp = (StatusCode::OK, Json(json!({ "authenticated": false }))).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie_header) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    Ok(resp)
}

/// `GET /api/admin/session`
pub async fn admin_session_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    check_admin_origin(&state, &headers)?;
    let authenticated = is_admin_authenticated(&state, &headers);
    Ok(Json(json!({ "authenticated": authenticated })))
}

fn parse_form_token(body: &[u8]) -> String {
    let raw = String::from_utf8_lossy(body);
    for pair in raw.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && matches!(k.trim(), "adminToken" | "admin_token" | "token")
        {
            return percent_decode(v.trim());
        }
    }
    String::new()
}

fn percent_decode(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(byte) = u8::from_str_radix(hex_str, 16)
                {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Overview & Users (`/api/admin/overview`, `/api/admin/users/*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct UserScopeQuery {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub limit: usize,
}

/// `GET /api/admin/overview`
pub async fn admin_overview_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let overview = state
        .services
        .admin
        .overview(&user_id, &q.workspace_id)
        .await
        .map_err(|e| ApiError::internal("overview_failed", e.to_string()))?;

    let memory_count = overview.summary_count + overview.fact_count + overview.impression_count;
    let models = state.models.list();

    Ok(Json(json!({
        "active_conversations": overview.active_conversations,
        "conversation_count": overview.conversation_count,
        "memory_count": memory_count,
        "key_memory_count": overview.key_memory_count,
        "summary_count": overview.summary_count,
        "fact_count": overview.fact_count,
        "impression_count": overview.impression_count,
        "recent_audit_events": overview.recent_audit_events,
        "token_usage": overview.token_usage,
        "models_count": overview.models_count,
        "models": models,
        "settings": overview.settings,
        "config": overview.settings,
    })))
}

/// `GET /api/admin/users`
pub async fn admin_users_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
) -> Result<Json<Value>, ApiError> {
    let items = state
        .services
        .admin
        .list_users(200)
        .await
        .map_err(|e| ApiError::internal("users_failed", e.to_string()))?;
    let serialized: Vec<Value> = items
        .into_iter()
        .map(|u| {
            let is_admin = u.user_id == "admin";
            json!({
                "user_id": u.user_id,
                "name": u.name,
                "email": u.email,
                "is_admin": is_admin,
                "api_key_count": u.api_key_count,
                "conversation_count": u.conversation_count,
                "key_memory_count": u.key_memory_count,
                "total_tokens": u.total_tokens,
                "recent_active_at": u.recent_active_at,
                "created_at": u.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "items": serialized })))
}

/// `GET /api/admin/users/{id}`
pub async fn admin_user_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let detail = state
        .services
        .admin
        .get_user(&id)
        .await
        .map_err(|e| ApiError::not_found("user_not_found", e.to_string()))?;
    let is_admin = detail.user.id == "admin";
    Ok(Json(json!({
        "user": {
            "id": detail.user.id,
            "name": detail.user.name,
            "email": detail.user.email,
            "is_admin": is_admin,
            "created_at": detail.user.created_at,
            "updated_at": detail.user.updated_at,
        },
        "settings": detail.settings,
        "agents": detail.agents,
        "api_keys": detail.api_keys,
        "conversations": detail.conversations,
        "key_memories": detail.key_memories,
        "token_usage": detail.token_usage,
        "stats": detail.stats,
    })))
}

/// `GET /api/admin/users/{id}/sources`
pub async fn admin_user_sources_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ws = personal_workspace_id(&id);
    let active = state
        .services
        .generations
        .ensure_active(&id, &ws)
        .await
        .map_err(|e| ApiError::internal("user_sources_failed", e.to_string()))?;
    let generations = state
        .services
        .generations
        .list_generations(&id, &ws, 20)
        .await
        .map_err(|e| ApiError::internal("user_sources_failed", e.to_string()))?;
    let sources = state
        .services
        .generations
        .list_generation_sources(&id, &ws, &active.generation_id)
        .await
        .unwrap_or_default();
    let latest_at = sources.iter().map(|s| s.updated_at).max();

    Ok(Json(json!({
        "user_id": id,
        "source_stats": {
            "snapshot_count": sources.len(),
            "latest_snapshot_at": latest_at,
            "latest_snapshot_user_id": id,
        },
        "active_generation": active,
        "generations": generations,
    })))
}

/// `PUT /api/admin/users/{id}/settings`
pub async fn admin_user_settings_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<UserSettingsUpdate>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(update) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let before = state
        .services
        .settings
        .get_for_user(&id)
        .await
        .map_err(|e| ApiError::internal("settings_failed", e.to_string()))?;
    let snapshot = state
        .services
        .settings
        .update_for_user(&id, update)
        .await
        .map_err(map_domain_error)?;
    let rebuild_required = settings_rebuild_required(&before, &snapshot);

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(id.clone()));
    audit_payload.insert(
        "embedding_model".into(),
        Value::String(snapshot.embedding_model.clone()),
    );
    record_admin_audit(
        &state,
        "update_user_setting",
        "user_setting",
        &id,
        audit_payload,
    )
    .await;

    Ok(Json(json!({
        "settings": snapshot,
        "memory_rebuild_required": rebuild_required,
    })))
}

fn settings_rebuild_required(before: &UserSettingsSnapshot, after: &UserSettingsSnapshot) -> bool {
    before.embedding_model != after.embedding_model
        || before.embedding_base_url != after.embedding_base_url
        || before.summary_model != after.summary_model
        || before.analysis_model != after.analysis_model
}

/// `POST /api/admin/users/{id}/api-keys`
pub async fn admin_user_api_key_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<CreateApiKeyOptions>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(mut opts) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    if opts.name.trim().is_empty() {
        opts.name = "manager-created".into();
    }
    let (record, raw_key) = state
        .services
        .api_keys
        .create(&id, opts)
        .await
        .map_err(map_identity_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(id));
    audit_payload.insert("name".into(), Value::String(record.name.clone()));
    audit_payload.insert("prefix".into(), Value::String(record.prefix.clone()));
    record_admin_audit(
        &state,
        "create_api_key",
        "api_key",
        &record.id,
        audit_payload,
    )
    .await;

    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "record": record,
            "api_key": raw_key,
        })),
    ))
}

/// `DELETE /api/admin/users/{id}/api-keys/{key_id}`
pub async fn admin_user_api_key_revoke_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, key_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    state
        .services
        .api_keys
        .revoke(&id, &key_id)
        .await
        .map_err(map_identity_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(id));
    record_admin_audit(&state, "revoke_api_key", "api_key", &key_id, audit_payload).await;

    Ok(Json(json!({ "revoked": true, "id": key_id })))
}

#[derive(Debug, Default, Deserialize)]
pub struct AgentListQuery {
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub limit: usize,
}

/// `GET /api/admin/users/{id}/agents`
pub async fn admin_user_agents_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<AgentListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = if q.limit == 0 || q.limit > 100 {
        50
    } else {
        q.limit
    };
    let details = state
        .services
        .identity
        .list_agents(&id, None)
        .await
        .map_err(map_identity_error)?;

    let q_lower = q.q.trim().to_ascii_lowercase();
    let status_filter = q.status.trim();
    let mut items: Vec<_> = details
        .into_iter()
        .map(|d| d.agent)
        .filter(|a| {
            (q_lower.is_empty() || a.name.to_ascii_lowercase().contains(&q_lower))
                && (status_filter.is_empty() || a.status == status_filter)
        })
        .collect();
    if !q.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|a| a.id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    items.truncate(limit);
    let next_cursor = if items.len() == limit {
        items.last().map(|a| a.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };

    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "items": items,
            "next_cursor": next_cursor,
            "workspace_mode": "workspace",
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CreateAgentBody {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

/// `POST /api/admin/users/{id}/agents`
pub async fn admin_user_agents_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<CreateAgentBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let detail = state
        .services
        .identity
        .create_agent(
            &id,
            &body.name,
            body.workspace_id.as_deref(),
            body.capabilities,
        )
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(detail.agent)))
}

/// `GET /api/admin/users/{id}/agents/{agent_id}`
pub async fn admin_user_agent_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let detail = state
        .services
        .identity
        .get_agent(&id, &agent_id)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(detail)))
}

/// `GET /api/admin/users/{id}/agents/{agent_id}/api-keys`
pub async fn admin_user_agent_api_keys_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
    Query(q): Query<AgentListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = if q.limit == 0 || q.limit > 100 {
        50
    } else {
        q.limit
    };
    let mut items = state
        .services
        .api_keys
        .list_for_agent(&id, &agent_id)
        .await
        .map_err(map_identity_error)?;
    if !q.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|c| c.credential.id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    items.truncate(limit);
    let next_cursor = if items.len() == limit {
        items
            .last()
            .map(|c| c.credential.id.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let flattened: Vec<Value> = items
        .into_iter()
        .map(|entry| {
            let mut val = serde_json::to_value(&entry.credential).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "effective_capabilities".into(),
                    serde_json::to_value(&entry.effective_capabilities)
                        .unwrap_or(Value::Array(vec![])),
                );
            }
            val
        })
        .collect();

    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": flattened, "next_cursor": next_cursor })),
    ))
}

/// `GET /api/admin/users/{id}/agents/{agent_id}/grant`
pub async fn admin_user_agent_grant_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let grant = state
        .services
        .identity
        .get_grant(&id, &personal_workspace_id(&id), &agent_id)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(grant)))
}

#[derive(Debug, Deserialize)]
pub struct SetGrantBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, alias = "revision")]
    pub expected_revision: i64,
}

/// `PUT /api/admin/users/{id}/agents/{agent_id}/grant`
pub async fn admin_user_agent_grant_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
    payload: Result<Json<SetGrantBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let grant = state
        .services
        .identity
        .set_grant(WorkspaceGrant {
            user_id: id.clone(),
            workspace_id: personal_workspace_id(&id),
            agent_id,
            capabilities: body.capabilities,
            revision: body.expected_revision,
        })
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(grant)))
}

// ---------------------------------------------------------------------------
// Conversations & Admin Files
// ---------------------------------------------------------------------------

/// `GET /api/admin/conversations`
pub async fn admin_conversations_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let items = state
        .services
        .admin
        .list_conversations(&user_id, &q.workspace_id, q.limit)
        .await
        .map_err(|e| ApiError::internal("conversations_failed", e.to_string()))?;
    Ok(Json(json!({ "items": items })))
}

/// `GET /api/admin/conversations/{id}`
pub async fn admin_conversation_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<ConversationRecord>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = state
        .services
        .admin
        .get_conversation(&user_id, &id)
        .await
        .map_err(|e| ApiError::not_found("conversation_not_found", e.to_string()))?;
    Ok(Json(item))
}

/// `GET /api/admin/conversations/{id}/memory`
pub async fn admin_conversation_memory_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let view = state
        .services
        .admin
        .get_conversation_memory(&user_id, &q.workspace_id, &id, true)
        .await
        .map_err(|e| ApiError::internal("conversation_memory_failed", e.to_string()))?;
    let gen_id = if !q.generation_id.trim().is_empty() {
        q.generation_id
    } else {
        state
            .services
            .generations
            .ensure_active(&user_id, &q.workspace_id)
            .await
            .map(|g| g.generation_id)
            .unwrap_or_default()
    };
    let filtered_keys: Vec<KeyMemory> = view
        .key_memories
        .into_iter()
        .filter(|km| {
            km.value == id
                || km
                    .metadata
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == id)
        })
        .collect();

    Ok(Json(json!({
        "conversation_id": id,
        "generation_id": gen_id,
        "documents": view.documents,
        "key_memories": filtered_keys,
    })))
}

/// `GET /api/admin/conversations/{id}/sources`
pub async fn admin_conversation_sources_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let latest = state
        .services
        .generations
        .get_latest_source_snapshot(&user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::internal("conversation_sources_failed", e.to_string()))?;
    let snapshots: Vec<_> = latest.iter().cloned().collect();
    let has_snapshot = latest.is_some();
    let mut payload = json!({
        "user_id": user_id,
        "conversation_id": id,
        "snapshots": snapshots,
        "has_snapshot": has_snapshot,
    });
    if let Some(snap) = latest {
        payload["latest_snapshot"] = serde_json::to_value(snap).unwrap_or(Value::Null);
    }
    Ok(Json(payload))
}

/// `GET /api/admin/files/{id}`
pub async fn admin_get_file_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Response, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    read_blob_response(&state, &user_id, &q.workspace_id, &id).await
}

// ---------------------------------------------------------------------------
// Memory Admin Documents, Search, Entity Aliases, Rebuilds, Keys, Preview
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct AdminMemoryDocsQuery {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub limit: usize,
}

/// `GET /api/admin/memory/documents`
pub async fn admin_memory_documents_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<AdminMemoryDocsQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let kinds = parse_csv_memory_types(&q.kind)?;
    let limit = if q.limit == 0 { 100 } else { q.limit };
    let items = state
        .services
        .memory
        .list_documents(&user_id, &q.workspace_id, &q.generation_id, &kinds, limit)
        .await
        .map_err(|e| ApiError::internal("memory_documents_failed", e.to_string()))?;
    Ok(Json(json!({
        "items": items,
        "query": {
            "user_id": user_id,
            "generation_id": q.generation_id,
            "kind": q.kind,
            "limit": limit,
        },
    })))
}

/// `GET /api/admin/memory/documents/{kind}/{id}`
pub async fn admin_memory_document_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((kind_raw, id)): Path<(String, String)>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<MemoryDocument>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let kind = MemoryType::parse(&kind_raw).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_request",
            format!("unknown memory kind: {kind_raw}"),
        )
    })?;
    let doc = state
        .services
        .memory
        .get_document(&user_id, &id, kind)
        .await
        .map_err(|e| ApiError::not_found("memory_document_not_found", e.to_string()))?;
    Ok(Json(doc))
}

#[derive(Debug, Deserialize)]
pub struct UpdateDocumentBody {
    #[serde(default)]
    pub content: String,
}

/// `PUT /api/admin/memory/documents/{kind}/{id}`
pub async fn admin_memory_document_update_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((kind_raw, id)): Path<(String, String)>,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<UpdateDocumentBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<MemoryDocument>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let kind = MemoryType::parse(&kind_raw).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_request",
            format!("unknown memory kind: {kind_raw}"),
        )
    })?;
    let doc = state
        .services
        .memory
        .update_document(&user_id, &id, kind.clone(), &body.content)
        .await
        .map_err(map_domain_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    record_admin_audit(
        &state,
        "update_memory_document",
        kind.as_str(),
        &doc.id,
        audit_payload,
    )
    .await;

    Ok(Json(doc))
}

#[derive(Debug, Deserialize)]
pub struct AdminMemorySearchBody {
    #[serde(default)]
    pub as_of: String,
    #[serde(default)]
    pub known_at: String,
    #[serde(default)]
    pub relation_mode: String,
    #[serde(default)]
    pub entity_scope: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub top_n: usize,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub memory_types: Vec<String>,
    #[serde(default)]
    pub time_tiers: Vec<String>,
    #[serde(default)]
    pub date_from: String,
    #[serde(default)]
    pub date_to: String,
    #[serde(default)]
    pub min_score: f64,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub topics: Vec<String>,
}

/// `POST /api/admin/memory/search`
pub async fn admin_memory_search_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<AdminMemorySearchBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let memory_types = parse_memory_types(&body.memory_types)?;
    let time_tiers = parse_time_tiers(&body.time_tiers)?;
    let date_from = parse_optional_rfc3339(&body.date_from)?;
    let date_to = parse_optional_rfc3339(&body.date_to)?;
    let as_of = parse_optional_rfc3339(&body.as_of)?;
    let known_at = parse_optional_rfc3339(&body.known_at)?;
    validate_relation_mode(&body.relation_mode)?;

    let result = state
        .services
        .memory
        .search(SearchInput {
            workspace_id: q.workspace_id,
            user_id,
            generation_id: body.generation_id.trim().to_string(),
            query: body.query,
            top_n: if body.top_n == 0 { 10 } else { body.top_n },
            include_segments: true,
            memory_types,
            time_tiers,
            date_from,
            date_to,
            min_score: body.min_score,
            as_of,
            known_at,
            relation_mode: body.relation_mode,
            entity_scope: body.entity_scope,
            categories: body.categories,
            topics: body.topics,
            ..Default::default()
        })
        .await
        .map_err(|e| ApiError::internal("memory_search_failed", e.to_string()))?;

    Ok(Json(serde_json::to_value(result).unwrap_or(Value::Null)))
}

/// `GET /api/admin/memory/entity-aliases`
pub async fn admin_entity_aliases_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Vec<EntityAlias>>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let items = state
        .services
        .memory
        .list_entity_aliases(&user_id, &q.workspace_id, &q.generation_id)
        .await
        .map_err(|e| ApiError::internal("entity_alias_read_failed", e.to_string()))?;
    Ok(Json(items))
}

/// `PUT /api/admin/memory/entity-aliases`
pub async fn admin_entity_aliases_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<EntityAlias>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<EntityAlias>, ApiError> {
    let Json(mut alias) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    alias.user_id = state.default_admin_user_id(Some(&q.user_id));
    if alias.workspace_id.is_empty() {
        alias.workspace_id = q.workspace_id;
    }
    let saved = state
        .services
        .memory
        .upsert_entity_alias(alias)
        .await
        .map_err(|e| ApiError::bad_request("invalid_entity_alias", e.to_string()))?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(saved.user_id.clone()));
    audit_payload.insert("status".into(), Value::String(saved.status.clone()));
    record_admin_audit(
        &state,
        "memory.entity_alias.review",
        "entity_alias",
        &saved.id,
        audit_payload,
    )
    .await;

    Ok(Json(saved))
}

/// `GET /api/admin/memory/rebuilds`
pub async fn admin_memory_rebuilds_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let items = state
        .services
        .generations
        .list_generations(&user_id, &q.workspace_id, q.limit)
        .await
        .map_err(|e| ApiError::internal("memory_rebuilds_failed", e.to_string()))?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
pub struct AdminCreateRebuildBody {
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub activate_on_success: Option<bool>,
    #[serde(default)]
    pub embedding_model_override: String,
}

/// `POST /api/admin/memory/rebuilds`
pub async fn admin_memory_rebuilds_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    payload: Result<Json<AdminCreateRebuildBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = body.user_id.trim().to_string();
    if user_id.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "user_id is required",
        ));
    }
    let scope = match body.scope.trim() {
        "" | "user" | "workspace" => "workspace".to_string(),
        other => other.to_string(),
    };
    let (generation, sources) = state
        .services
        .generations
        .create_rebuild(CreateRebuildInput {
            user_id: user_id.clone(),
            workspace_id: body.workspace_id.trim().to_string(),
            scope,
            conversation_id: body.conversation_id.trim().to_string(),
            embedding_model: body.embedding_model_override.trim().to_string(),
            structure_version: 0,
            embedding_version: 0,
            activate_on_success: body.activate_on_success.unwrap_or(true),
        })
        .await
        .map_err(|e| ApiError::bad_request("memory_rebuild_create_failed", e.to_string()))?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    audit_payload.insert("scope".into(), Value::String(generation.scope.clone()));
    audit_payload.insert("source_count".into(), json!(generation.source_count));
    record_admin_audit(
        &state,
        "create_memory_rebuild",
        "memory_generation",
        &generation.generation_id,
        audit_payload,
    )
    .await;

    Ok(Json(json!({
        "item": generation,
        "sources": sources,
    })))
}

/// `GET /api/admin/memory/rebuilds/{id}`
pub async fn admin_memory_rebuild_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = state
        .services
        .generations
        .get_generation(&user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::not_found("memory_rebuild_not_found", e.to_string()))?;
    let sources = state
        .services
        .generations
        .list_generation_sources(&user_id, &q.workspace_id, &id)
        .await
        .unwrap_or_default();
    Ok(Json(json!({
        "item": item,
        "sources": sources,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct RebuildActivateBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
}

/// `POST /api/admin/memory/rebuilds/{id}/activate`
pub async fn admin_memory_rebuild_activate_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
    body: Bytes,
) -> Result<Json<MemoryGeneration>, ApiError> {
    let parsed: RebuildActivateBody = if body.is_empty() {
        RebuildActivateBody::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let user_id = if !parsed.user_id.trim().is_empty() {
        parsed.user_id.trim().to_string()
    } else {
        state.default_admin_user_id(Some(&q.user_id))
    };
    let ws = if !parsed.workspace_id.trim().is_empty() {
        parsed.workspace_id.trim().to_string()
    } else {
        q.workspace_id
    };

    let item = state
        .services
        .generations
        .activate_generation(&user_id, &ws, &id)
        .await
        .map_err(|e| ApiError::bad_request("memory_rebuild_activate_failed", e.to_string()))?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    record_admin_audit(
        &state,
        "activate_memory_generation",
        "memory_generation",
        &item.generation_id,
        audit_payload,
    )
    .await;

    Ok(Json(item))
}

/// `DELETE /api/admin/memory/rebuilds/{id}`
pub async fn admin_memory_rebuild_discard_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<MemoryGeneration>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = discard_generation(&state, &user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::bad_request("memory_rebuild_discard_failed", e.to_string()))?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    record_admin_audit(
        &state,
        "discard_memory_generation",
        "memory_generation",
        &item.generation_id,
        audit_payload,
    )
    .await;

    Ok(Json(item))
}

pub async fn discard_generation(
    state: &AppState,
    user_id: &str,
    workspace_id: &str,
    generation_id: &str,
) -> Result<MemoryGeneration, DomainError> {
    let mut generation = state
        .services
        .generations
        .get_generation(user_id, workspace_id, generation_id)
        .await?;
    if generation.is_active {
        return Err(DomainError::Conflict(
            "cannot discard an active memory generation".into(),
        ));
    }
    generation.status = "discarded".into();
    generation.updated_at = Utc::now();
    state
        .services
        .generations
        .update_generation(generation)
        .await
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminKeyMemoriesQuery {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub date_from: String,
    #[serde(default)]
    pub date_to: String,
    #[serde(default)]
    pub time_tier: String,
}

/// `GET /api/admin/memory/keys`
pub async fn admin_memory_keys_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<AdminKeyMemoriesQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let limit = if q.limit == 0 { 100 } else { q.limit };
    let date_from = parse_optional_rfc3339(&q.date_from)?;
    let date_to = parse_optional_rfc3339(&q.date_to)?;
    let tiers = parse_csv_time_tiers(&q.time_tier)?;

    let mut items = if !q.query.trim().is_empty() {
        state
            .services
            .memory
            .search_key_memories(KeyMemoryQuery {
                user_id: user_id.clone(),
                workspace_id: q.workspace_id.clone(),
                query: q.query,
                limit,
                ..Default::default()
            })
            .await
            .map_err(|e| ApiError::internal("memory_keys_failed", e.to_string()))?
    } else {
        state
            .services
            .memory
            .list_key_memories(&user_id, &q.workspace_id, limit)
            .await
            .map_err(|e| ApiError::internal("memory_keys_failed", e.to_string()))?
    };

    filter_key_memories(&mut items, date_from, date_to, &tiers);
    Ok(Json(json!({
        "items": items,
        "query": {
            "user_id": user_id,
            "limit": limit,
        },
    })))
}

/// `GET /api/admin/memory/keys/{id}`
pub async fn admin_memory_key_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<KeyMemory>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = find_key_memory_by_id(&state, &user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::not_found("key_memory_not_found", e.to_string()))?;
    Ok(Json(item))
}

#[derive(Debug, Deserialize)]
pub struct AdminKeyMemoryCreateBody {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub review_status: Option<String>,
}

/// `POST /api/admin/memory/keys`
pub async fn admin_memory_key_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<AdminKeyMemoryCreateBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<KeyMemory>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    if body.key.trim().is_empty() || body.value.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "key and value are required",
        ));
    }
    let item = state
        .services
        .memory
        .upsert_key_memory(KeyMemory {
            user_id: user_id.clone(),
            workspace_id: q.workspace_id,
            key: body.key.trim().to_string(),
            value: body.value,
            category: body.category.unwrap_or_default(),
            review_status: body
                .review_status
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "pending".into()),
            source: "admin_rest".into(),
            ..Default::default()
        })
        .await
        .map_err(map_domain_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    audit_payload.insert("key".into(), Value::String(item.key.clone()));
    record_admin_audit(
        &state,
        "create_key_memory",
        "key_memory",
        &item.id,
        audit_payload,
    )
    .await;

    Ok(Json(item))
}

#[derive(Debug, Deserialize)]
pub struct AdminKeyMemoryUpdateBody {
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub review_status: Option<String>,
}

/// `PUT /api/admin/memory/keys/{id}`
pub async fn admin_memory_key_update_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<AdminKeyMemoryUpdateBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<KeyMemory>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let mut item = find_key_memory_by_id(&state, &user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::not_found("key_memory_not_found", e.to_string()))?;

    if let Some(v) = body.value {
        item.value = v;
    }
    if let Some(c) = body.category {
        item.category = c;
    }
    if let Some(rs) = body.review_status {
        item.review_status = rs;
    }
    item.source = "admin_rest".into();

    let updated = state
        .services
        .memory
        .upsert_key_memory(item)
        .await
        .map_err(map_domain_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    audit_payload.insert("key".into(), Value::String(updated.key.clone()));
    record_admin_audit(
        &state,
        "update_key_memory",
        "key_memory",
        &updated.id,
        audit_payload,
    )
    .await;

    Ok(Json(updated))
}

/// `DELETE /api/admin/memory/keys/{id}`
pub async fn admin_memory_key_delete_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = find_key_memory_by_id(&state, &user_id, &q.workspace_id, &id)
        .await
        .map_err(|e| ApiError::not_found("key_memory_not_found", e.to_string()))?;
    state
        .services
        .memory
        .delete_key_memory(&user_id, &item.workspace_id, &item.key)
        .await
        .map_err(map_domain_error)?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("user_id".into(), Value::String(user_id));
    audit_payload.insert("key".into(), Value::String(item.key.clone()));
    record_admin_audit(
        &state,
        "delete_key_memory",
        "key_memory",
        &item.id,
        audit_payload,
    )
    .await;

    Ok(Json(json!({ "deleted": true, "id": item.id })))
}

pub async fn find_key_memory_by_id(
    state: &AppState,
    user_id: &str,
    workspace_id: &str,
    id: &str,
) -> Result<KeyMemory, DomainError> {
    let items = state
        .services
        .memory
        .list_key_memories(user_id, workspace_id, 500)
        .await?;
    items
        .into_iter()
        .find(|km| km.id == id || km.key == id)
        .ok_or_else(|| DomainError::NotFound(format!("key memory not found: {id}")))
}

#[derive(Debug, Deserialize)]
pub struct MemoryPreviewBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub messages: Vec<UnifiedMessage>,
}

/// `POST /api/admin/playground/memory-preview`
pub async fn admin_memory_preview_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<MemoryPreviewBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_id = if !body.user_id.trim().is_empty() {
        body.user_id.trim().to_string()
    } else {
        state.default_admin_user_id(Some(&q.user_id))
    };
    let ws = if !body.workspace_id.trim().is_empty() {
        body.workspace_id.trim().to_string()
    } else {
        q.workspace_id
    };

    let conv = if !body.messages.is_empty() {
        ConversationRecord {
            conversation_id: if body.conversation_id.trim().is_empty() {
                format!("preview-{}", Uuid::new_v4())
            } else {
                body.conversation_id
            },
            user_id: user_id.clone(),
            workspace_id: ws.clone(),
            messages: body.messages,
            ..Default::default()
        }
    } else if !body.conversation_id.trim().is_empty() {
        state
            .services
            .admin
            .get_conversation(&user_id, &body.conversation_id)
            .await
            .map_err(|e| ApiError::not_found("conversation_not_found", e.to_string()))?
    } else {
        return Err(ApiError::bad_request(
            "invalid_request",
            "messages or conversation_id is required",
        ));
    };

    let preview = state
        .services
        .admin
        .memory_preview(&user_id, &ws, conv)
        .await
        .map_err(|e| ApiError::internal("memory_preview_failed", e.to_string()))?;

    Ok(Json(serde_json::to_value(preview).unwrap_or(Value::Null)))
}

// ---------------------------------------------------------------------------
// Token Stats, Config, Provider Diagnostics, Queues, Tasks, Cache, Audit
// ---------------------------------------------------------------------------

/// `GET /api/admin/stats/tokens`
pub async fn admin_token_stats_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let ws = if q.workspace_id.trim().is_empty() {
        personal_workspace_id(&user_id)
    } else {
        q.workspace_id.clone()
    };
    let totals = state
        .services
        .usage
        .totals(&user_id, &ws)
        .await
        .map_err(|e| ApiError::internal("token_stats_failed", e.to_string()))?;

    let prompt_denom = (totals.total_tokens - totals.output_tokens)
        .max(totals.input_tokens)
        .max(totals.cached_input_tokens);
    let cache_hit_rate = if prompt_denom > 0 {
        (totals.cached_input_tokens as f64 / prompt_denom as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };

    Ok(Json(json!({
        "items": [{
            "user_id": user_id,
            "input_tokens": totals.input_tokens,
            "output_tokens": totals.output_tokens,
            "total_tokens": totals.total_tokens,
            "cached_input_tokens": totals.cached_input_tokens,
            "cache_creation_tokens": totals.cache_creation_tokens,
            "cache_hit_rate": cache_hit_rate,
        }],
        "query": { "user_id": user_id },
    })))
}

fn build_config_snapshot(state: &AppState, settings_snap: &UserSettingsSnapshot) -> Value {
    let mut map = match serde_json::to_value(settings_snap) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };

    let mut provider_sets: HashMap<&str, Vec<ProviderConfigSummary>> = HashMap::new();
    for &scope in ProviderScope::all() {
        provider_sets.insert(
            scope.as_str(),
            state.services.provider_config.list_summaries(Some(scope)),
        );
    }
    let gateway_providers = provider_sets.get("gateway").cloned().unwrap_or_default();
    map.insert(
        "provider_sets".into(),
        serde_json::to_value(&provider_sets).unwrap_or(Value::Null),
    );
    map.insert(
        "providers".into(),
        serde_json::to_value(&gateway_providers).unwrap_or(Value::Null),
    );

    let conn = state.services.connection_config.snapshot();
    map.insert(
        "database".into(),
        serde_json::to_value(conn.database).unwrap_or(Value::Null),
    );

    let local_rerank = match &state.services.local_runtime {
        Some(rt) => {
            let health = rt.health();
            let mut val = serde_json::to_value(&health).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut() {
                obj.insert("mlx_supported".into(), Value::Bool(health.metal_supported));
            }
            val
        }
        None => json!({
            "mlx_supported": false,
            "metal_supported": false,
            "state": "idle",
        }),
    };
    map.insert("local_rerank".into(), local_rerank);

    let runtime_defaults = state.services.system_config.defaults();
    let runtime_snap = state.services.system_config.snapshot();
    let mut runtime_meta = Map::new();
    for (k, meta) in state.services.system_config.field_metadata() {
        runtime_meta.insert(
            k.to_string(),
            json!({
                "apply_mode": meta.apply_mode,
                "source": meta.source,
                "category": meta.category,
                "description": k.replace('_', " "),
            }),
        );
    }

    map.insert(
        "runtime_defaults".into(),
        serde_json::to_value(runtime_defaults).unwrap_or(Value::Null),
    );
    map.insert(
        "runtime".into(),
        serde_json::to_value(&runtime_snap).unwrap_or(Value::Null),
    );
    map.insert(
        "runtime_live".into(),
        serde_json::to_value(&runtime_snap).unwrap_or(Value::Null),
    );
    map.insert("runtime_meta".into(), Value::Object(runtime_meta));
    map.insert(
        "semantic_episodes_enabled".into(),
        json!(state.services.analysis.semantic_episodes_enabled()),
    );

    Value::Object(map)
}

/// `GET /api/admin/config`
pub async fn admin_config_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let settings_snap = state
        .services
        .settings
        .get_for_user(&user_id)
        .await
        .map_err(|e| ApiError::internal("config_failed", e.to_string()))?;
    Ok(Json(build_config_snapshot(&state, &settings_snap)))
}

/// `PUT /api/admin/config`
pub async fn admin_config_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(raw) = payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let Some(obj) = raw.as_object() else {
        return Err(ApiError::bad_request(
            "invalid_request",
            "config payload must be a JSON object",
        ));
    };
    let user_id = state.default_admin_user_id(Some(&q.user_id));

    let before = state
        .services
        .settings
        .get_for_user(&user_id)
        .await
        .map_err(|e| ApiError::internal("config_failed", e.to_string()))?;

    let settings_keys = [
        "chat_model",
        "summary_model",
        "analysis_model",
        "embedding_model",
        "embedding_base_url",
        "embedding_api_key",
        "clear_embedding_api_key",
        "retain_source_materials",
        "tool_write_enabled",
        "max_injection_tokens",
    ];
    let has_settings = settings_keys.iter().any(|k| obj.contains_key(*k));
    let settings_snap = if has_settings {
        let mut subset = Map::new();
        for k in settings_keys {
            if let Some(v) = obj.get(k) {
                subset.insert(k.to_string(), v.clone());
            }
        }
        let update: UserSettingsUpdate = serde_json::from_value(Value::Object(subset))
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
        state
            .services
            .settings
            .update_for_user(&user_id, update)
            .await
            .map_err(map_domain_error)?
    } else {
        before.clone()
    };

    if let Some(raw_sets) = obj.get("provider_sets") {
        let sets_obj = raw_sets.as_object().ok_or_else(|| {
            ApiError::bad_request("invalid_request", "provider_sets must be an object")
        })?;
        for (scope_name, providers_val) in sets_obj {
            let scope = ProviderScope::parse(scope_name).map_err(map_domain_error)?;
            apply_provider_updates(&state, scope, providers_val).await?;
        }
    }

    if let Some(raw_providers) = obj.get("providers") {
        apply_provider_updates(&state, ProviderScope::Gateway, raw_providers).await?;
    }

    if let Some(raw_db) = obj.get("database") {
        let db_update: ConnectionUpdateInput = serde_json::from_value(raw_db.clone())
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
        state
            .services
            .connection_config
            .update(db_update)
            .map_err(map_domain_error)?;
    }

    if let Some(raw_runtime) = obj.get("runtime") {
        let patch: SystemConfigPatch = serde_json::from_value(raw_runtime.clone())
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
        state
            .services
            .system_config
            .update(patch)
            .await
            .map_err(map_domain_error)?;
    }

    record_admin_audit(
        &state,
        "update_admin_config",
        "system_config",
        &user_id,
        redact_config_payload(obj),
    )
    .await;

    let mut out = build_config_snapshot(&state, &settings_snap);
    if has_settings && let Some(m) = out.as_object_mut() {
        m.insert(
            "memory_rebuild_required".into(),
            Value::Bool(settings_rebuild_required(&before, &settings_snap)),
        );
    }

    Ok(Json(out))
}

async fn apply_provider_updates(
    state: &AppState,
    scope: ProviderScope,
    val: &Value,
) -> Result<(), ApiError> {
    let map = val
        .as_object()
        .ok_or_else(|| ApiError::bad_request("invalid_request", "providers must be an object"))?;
    for (prov_name, update_val) in map {
        let provider = Provider::parse(prov_name).ok_or_else(|| {
            ApiError::bad_request("invalid_request", format!("unknown provider: {prov_name}"))
        })?;
        let update: ProviderConfigUpdate = serde_json::from_value(update_val.clone())
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
        state
            .services
            .provider_config
            .update(scope, provider, update)
            .await
            .map_err(map_domain_error)?;
    }
    Ok(())
}

fn redact_config_payload(obj: &Map<String, Value>) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for (k, v) in obj {
        if k.eq_ignore_ascii_case("embedding_api_key")
            || k.eq_ignore_ascii_case("database")
            || k.eq_ignore_ascii_case("providers")
            || k.eq_ignore_ascii_case("provider_sets")
        {
            out.insert(k.clone(), Value::String("[redacted]".into()));
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// `GET /api/admin/providers/diagnostics`
pub async fn admin_provider_diagnostics_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
) -> Json<Value> {
    let sys = state.services.system_config.snapshot();
    let desired_timeout = sys.provider_timeout_seconds.max(1) as u64;
    let items = state.services.provider_config.diagnostics(
        &sys.default_provider,
        &sys.default_provider,
        desired_timeout,
        desired_timeout,
    );
    let _rerank_provider = parse_rerank_model(&sys.rerank_model).ok().map(|(p, _)| p);

    Json(json!({
        "items": items,
        "runtime": {
            "desired_gateway_default_provider": sys.default_provider,
            "live_gateway_default_provider": sys.default_provider,
            "desired_internal_default_provider": sys.internal_default_provider,
            "live_internal_default_provider": sys.internal_default_provider,
            "desired_timeout_seconds": desired_timeout,
            "live_timeout_seconds": desired_timeout,
        },
    }))
}

/// `GET /api/admin/queues`
pub async fn admin_queues_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
) -> Json<Value> {
    let mut queues = Vec::new();
    for name in default_queue_names() {
        let stats = state.inspector.queue_info(name).await.unwrap_or_else(|_| {
            memstation_worker::QueueStats {
                name: name.to_string(),
                ..Default::default()
            }
        });
        queues.push(stats);
    }
    Json(json!({ "queues": queues }))
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminTasksQuery {
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub states: String,
    #[serde(default)]
    pub queue: String,
}

/// `GET /api/admin/tasks`
pub async fn admin_tasks_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<AdminTasksQuery>,
) -> Json<Value> {
    let limit = if q.limit == 0 { 10 } else { q.limit.min(500) };
    let states = parse_task_states(&q.states);
    let queue_opt = if q.queue.trim().is_empty() {
        None
    } else {
        Some(q.queue.trim())
    };
    let tasks = state
        .inspector
        .list_tasks(queue_opt, &states, limit)
        .await
        .unwrap_or_default();

    let items: Vec<Value> = tasks.into_iter().map(format_queue_task).collect();
    Json(json!({
        "items": items,
        "query": {
            "limit": limit,
            "states": states,
            "queue": q.queue.trim(),
        },
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminTaskDetailQuery {
    #[serde(default)]
    pub queue: String,
    #[serde(default)]
    pub id: String,
}

/// `GET /api/admin/tasks/detail`
pub async fn admin_task_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<AdminTaskDetailQuery>,
) -> Result<Json<Value>, ApiError> {
    let queue = q.queue.trim();
    let id = q.id.trim();
    if queue.is_empty() || id.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "queue and id are required",
        ));
    }
    let task = state
        .inspector
        .get_task(queue, id)
        .await
        .map_err(|e| ApiError::internal("task_detail_failed", e.to_string()))?
        .ok_or_else(|| {
            ApiError::not_found("task_not_found", "task was not found in the selected queue")
        })?;
    let queue_info = state.inspector.queue_info(queue).await.ok();
    Ok(Json(json!({
        "item": format_queue_task(task),
        "queue_info": queue_info,
    })))
}

fn format_queue_task(task: memstation_worker::QueueTaskInfo) -> Value {
    let user_id = task
        .payload
        .get("user_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let conversation_id = task
        .payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    json!({
        "id": task.id,
        "queue": task.queue,
        "type": task.task_type,
        "state": task.state,
        "payload": task.payload,
        "user_id": user_id,
        "conversation_id": conversation_id,
        "last_error": task.last_error,
        "retried": task.retried,
        "max_retry": task.max_retry,
        "next_process_at": task.next_process_at,
        "completed_at": task.completed_at,
        "is_orphaned": false,
    })
}

fn parse_task_states(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let s = part.trim().to_ascii_lowercase();
        if matches!(
            s.as_str(),
            "active" | "archived" | "pending" | "retry" | "scheduled"
        ) && !out.contains(&s)
        {
            out.push(s);
        }
    }
    if out.is_empty() {
        vec![
            "retry".into(),
            "archived".into(),
            "scheduled".into(),
            "active".into(),
        ]
    } else {
        out
    }
}

/// `GET /api/admin/cache`
pub async fn admin_cache_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
) -> Json<Value> {
    let (all_ok, health_components) = state.health.evaluate().await;
    let mut components = Map::new();
    for c in health_components {
        components.insert(
            c.name,
            json!({
                "status": c.status,
                "error": c.error,
            }),
        );
    }
    let ttl_seconds = state.services.system_config.snapshot().cache_ttl_seconds;
    let redis_enabled = !state.config.redis_url.trim().is_empty();
    let inference_kv = match &state.services.local_runtime {
        Some(rt) => {
            let stats = rt.kv_cache_stats();
            let mut val = serde_json::to_value(&stats).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert("enabled".into(), Value::Bool(true));
            }
            val
        }
        None => json!({
            "enabled": false,
            "backend": null,
            "state": "disabled",
            "device": "",
            "cache_dir": null,
            "llama_kv_cache_type": null,
            "llama_cache_ram_mb": null,
            "rerankers": [],
            "embedding": null,
        }),
    };
    let rerank_score_cache = state.services.rerank.cache_stats();
    let embedding_cache = state.services.embedding.cache_stats();

    Json(json!({
        "l1": {
            "enabled": true,
            "scope": "process",
            "ttl_seconds": ttl_seconds,
        },
        "l2": {
            "enabled": redis_enabled,
            "backend": if redis_enabled { "redis" } else { "disabled" },
            "ttl_seconds": ttl_seconds,
        },
        "pubsub": {
            "enabled": redis_enabled,
            "channel": memstation_cache::INVALIDATION_CHANNEL,
            "delivery": "best_effort",
        },
        "inference_kv": inference_kv,
        "rerank_score_cache": rerank_score_cache,
        "embedding_cache": embedding_cache,
        "notes": [
            "TTL is a performance optimization and not a consistency guarantee.",
            "Write paths invalidate L2 first and then fan out best-effort L1 invalidations.",
            "Local Metal KV caches (static_kv, delta query KV, INT8 Doc-KV) are bounded and content-addressed.",
        ],
        "health": {
            "status": if all_ok { "ok" } else { "degraded" },
            "components": Value::Object(components),
        },
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminCacheClearBody {
    #[serde(default)]
    pub scope: String,
}

/// `POST /api/admin/cache/clear`
pub async fn admin_cache_clear_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let parsed: AdminCacheClearBody = if body.iter().all(|b| b.is_ascii_whitespace()) {
        AdminCacheClearBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?
    };
    let raw_scope = parsed.scope.trim().to_ascii_lowercase();
    let scope = if raw_scope.is_empty() {
        "all".to_string()
    } else {
        raw_scope
    };

    let mut cleared_scopes = Vec::new();
    match scope.as_str() {
        "all" => {
            state.services.rerank.clear_l2_cache().await;
            state.services.embedding.clear_l2_cache().await;
            cleared_scopes.push("score_caches");
            if let Some(ref rt) = state.services.local_runtime {
                rt.clear_caches();
                cleared_scopes.push("inference_kv");
            }
        }
        "score_caches" => {
            state.services.rerank.clear_l2_cache().await;
            state.services.embedding.clear_l2_cache().await;
            cleared_scopes.push("score_caches");
        }
        "inference_kv" => {
            if let Some(ref rt) = state.services.local_runtime {
                rt.clear_caches();
                cleared_scopes.push("inference_kv");
            }
        }
        other => {
            return Err(ApiError::bad_request(
                "invalid_scope",
                format!(
                    "unsupported cache clear scope {other:?}; expected all, score_caches, or inference_kv"
                ),
            ));
        }
    }

    let mut audit_payload = HashMap::new();
    audit_payload.insert("scope".into(), Value::String(scope.clone()));
    audit_payload.insert("cleared".into(), json!(cleared_scopes));
    record_admin_audit(&state, "clear_cache", "cache", &scope, audit_payload).await;

    Ok(Json(json!({
        "cleared": true,
        "scope": scope,
        "cleared_scopes": cleared_scopes,
        "rerank_score_cache": state.services.rerank.cache_stats(),
        "embedding_cache": state.services.embedding.cache_stats(),
    })))
}

/// `POST /api/admin/cache/flush`
pub async fn admin_cache_flush_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
) -> Result<Json<Value>, ApiError> {
    let files_written = if let Some(ref rt) = state.services.local_runtime {
        rt.flush_token_caches()
            .map_err(|e| ApiError::internal("flush_token_caches_failed", e.to_string()))?
    } else {
        0
    };
    let flushed = files_written > 0;
    let mut audit_payload = HashMap::new();
    audit_payload.insert("flushed".into(), Value::Bool(flushed));
    audit_payload.insert("files_written".into(), json!(files_written));
    record_admin_audit(
        &state,
        "flush_token_caches",
        "cache",
        "inference_kv",
        audit_payload,
    )
    .await;

    Ok(Json(json!({
        "flushed": flushed,
        "files_written": files_written,
        "inference_kv": state.services.local_runtime.as_ref().map(|rt| rt.kv_cache_stats()),
    })))
}

#[derive(Debug, Deserialize)]
pub struct AdminRequeueBody {
    #[serde(default)]
    pub queue: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub task_type: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub user_id: String,
}

/// `POST /api/admin/tasks/requeue`
pub async fn admin_requeue_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<UserScopeQuery>,
    payload: Result<Json<AdminRequeueBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;

    if !body.queue.trim().is_empty() && !body.task_id.trim().is_empty() {
        let ran = state
            .inspector
            .run_task(body.queue.trim(), body.task_id.trim())
            .await
            .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "requeue_failed", e.to_string()))?;
        if !ran {
            return Err(ApiError::not_found(
                "task_not_found",
                "task was not found in the selected queue",
            ));
        }
        let mut audit_payload = HashMap::new();
        audit_payload.insert("queue".into(), Value::String(body.queue.clone()));
        record_admin_audit(
            &state,
            "requeue_task",
            "queue_task",
            &body.task_id,
            audit_payload,
        )
        .await;
        return Ok(Json(json!({
            "requeued": true,
            "queue": body.queue,
            "task_id": body.task_id,
        })));
    }

    let publisher = state.task_publisher.as_ref().ok_or_else(|| {
        ApiError::unavailable("queue_unavailable", "task publisher is not configured")
    })?;

    let task_type = if body.task_type.trim().is_empty() {
        "analysis.extract".to_string()
    } else {
        body.task_type.trim().to_string()
    };
    if !matches!(
        task_type.as_str(),
        "conversation.finalize" | "summary.generate" | "analysis.extract" | "keymemory.reconcile"
    ) {
        return Err(ApiError::bad_request(
            "invalid_request",
            "manual publish is only supported for conversation.finalize, summary.generate, analysis.extract, and keymemory.reconcile",
        ));
    }
    if body.conversation_id.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "conversation_id is required when task_id is not provided",
        ));
    }
    let user_id = if !body.user_id.trim().is_empty() {
        body.user_id.trim().to_string()
    } else {
        state.default_admin_user_id(Some(&q.user_id))
    };
    let queue = match task_type.as_str() {
        "conversation.finalize" => "critical",
        "analysis.extract" | "keymemory.reconcile" => "low",
        _ => "default",
    };

    let mut msg_payload = HashMap::new();
    msg_payload.insert("user_id".into(), Value::String(user_id.clone()));
    msg_payload.insert(
        "conversation_id".into(),
        Value::String(body.conversation_id.clone()),
    );
    msg_payload.insert("summary_ids".into(), json!([]));

    publisher
        .publish(TaskMessage {
            task_type: task_type.clone(),
            queue: queue.into(),
            unique_key: format!("{task_type}:{}:manual", body.conversation_id),
            payload: msg_payload,
        })
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "requeue_failed", e.to_string()))?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("task_type".into(), Value::String(task_type.clone()));
    audit_payload.insert("queue".into(), Value::String(queue.into()));
    audit_payload.insert(
        "conversation_id".into(),
        Value::String(body.conversation_id.clone()),
    );
    audit_payload.insert("user_id".into(), Value::String(user_id));
    record_admin_audit(&state, "requeue_task", "task", &task_type, audit_payload).await;

    Ok(Json(json!({
        "requeued": true,
        "task_type": task_type,
        "conversation_id": body.conversation_id,
        "queue": queue,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminAuditQuery {
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub actor_type: String,
    #[serde(default)]
    pub actor_id: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub target_type: String,
    #[serde(default)]
    pub target_id: String,
}

/// `GET /api/admin/audit`
pub async fn admin_audit_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<AdminAuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = if q.limit == 0 { 100 } else { q.limit.min(500) };
    let opts = AuditListOptions {
        limit,
        actor_type: q.actor_type.trim().to_string(),
        actor_id: if q.actor_id.trim().is_empty() {
            None
        } else {
            Some(q.actor_id.trim().to_string())
        },
        action: q.action.trim().to_string(),
        target_type: q.target_type.trim().to_string(),
        target_id: q.target_id.trim().to_string(),
    };
    let items = state
        .services
        .audit
        .list_filtered(opts)
        .await
        .map_err(|e| ApiError::internal("audit_failed", e.to_string()))?;

    Ok(Json(json!({
        "items": items,
        "query": {
            "limit": limit,
            "actor_type": q.actor_type.trim(),
            "action": q.action.trim(),
            "target_type": q.target_type.trim(),
            "target_id": q.target_id.trim(),
        },
    })))
}

pub async fn record_admin_audit(
    state: &AppState,
    action: &str,
    target_type: &str,
    target_id: &str,
    payload: HashMap<String, Value>,
) {
    let _ = state
        .services
        .audit
        .record(AuditEvent {
            id: Uuid::new_v4().to_string(),
            actor_type: "admin".into(),
            actor_id: "admin".into(),
            action: action.into(),
            target_type: target_type.into(),
            target_id: target_id.into(),
            payload,
            created_at: Utc::now(),
        })
        .await;
}
