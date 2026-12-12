use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use memstation_domain::{
    AIUsageQuery, AccessContext, AuditEvent, CAPABILITY_EVENTS_WRITE, CAPABILITY_MEMORY_READ,
    CandidateInput, ConversationWindow, DomainError, ForgetSelector, IngestBatch, KeyMemory,
    MemoryDocument, MemoryJob, MemoryType, SearchInput, TimeTier, WindowInput, WorkspacePage,
    validate_relation_mode,
};
use memstation_service::{RecallWatermarkReader, effective_capabilities};
use memstation_store::{ConversationFinalizeInput, KeyMemoryQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::http::auth::{
    ApiError, ProxyAuth, map_identity_error, map_lifecycle_error, no_store_headers,
};
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Identity, Capabilities, Workspace Discovery
// ---------------------------------------------------------------------------

/// `GET /api/v1/identity`
pub async fn identity_handler(ProxyAuth(access): ProxyAuth) -> impl IntoResponse {
    (
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "access": access,
            "workspace_mode": "workspace",
            "contract_version": "1.0",
            "capabilities_url": "/api/v1/capabilities",
        })),
    )
}

/// `GET /api/v1/capabilities`
pub async fn capabilities_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
) -> impl IntoResponse {
    let caps = state
        .services
        .lifecycle
        .probe(&access, &state.config.version);
    (StatusCode::OK, no_store_headers(), Json(caps))
}

/// `GET /api/v1/workspaces`
pub async fn workspace_discovery_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
) -> Result<impl IntoResponse, ApiError> {
    let mut item = state
        .services
        .identity
        .get_workspace(&access.user_id, &access.effective_workspace())
        .await
        .map_err(map_identity_error)?;
    item.capabilities = effective_capabilities(
        &access.capabilities,
        &access.capabilities,
        &item.capabilities,
    );
    let page = WorkspacePage {
        items: vec![item],
        next_cursor: String::new(),
        workspace_mode: "workspace".into(),
    };
    Ok((StatusCode::OK, no_store_headers(), Json(page)))
}

// ---------------------------------------------------------------------------
// Memory Search & Key Memories
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct MemorySearchRequest {
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub query_id: String,
    #[serde(default)]
    pub as_of: String,
    #[serde(default)]
    pub known_at: String,
    #[serde(default)]
    pub relation_mode: String,
    #[serde(default)]
    pub entity_scope: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub top_n: usize,
    #[serde(default)]
    pub include_conversation: bool,
    #[serde(default)]
    pub include_segments: bool,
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

/// `POST /api/v1/memory/search`
pub async fn memory_search_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    payload: Result<Json<MemorySearchRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    if !body.workspace_id.trim().is_empty()
        && body.workspace_id.trim() != access.effective_workspace()
    {
        return Err(ApiError::forbidden(
            "access_denied",
            "workspace access denied",
        ));
    }

    let date_from = parse_optional_rfc3339(&body.date_from)?;
    let date_to = parse_optional_rfc3339(&body.date_to)?;
    let as_of = parse_optional_rfc3339(&body.as_of)?;
    let known_at = parse_optional_rfc3339(&body.known_at)?;
    let memory_types = parse_memory_types(&body.memory_types)?;
    let time_tiers = parse_time_tiers(&body.time_tiers)?;
    validate_relation_mode(&body.relation_mode)?;

    let result = state
        .services
        .memory
        .search(SearchInput {
            workspace_id: access.effective_workspace(),
            user_id: access.user_id,
            generation_id: body.generation_id.trim().to_string(),
            query: body.query,
            query_id: body.query_id,
            top_n: if body.top_n == 0 { 10 } else { body.top_n },
            include_conversation: body.include_conversation,
            include_segments: body.include_segments,
            memory_types,
            time_tiers,
            date_from,
            date_to,
            min_score: body.min_score,
            as_of,
            known_at,
            relation_mode: body.relation_mode,
            entity_scope: body.entity_scope,
            subject_actor_ids: body.subject_actor_ids,
            categories: body.categories,
            topics: body.topics,
        })
        .await
        .map_err(map_lifecycle_error)?;

    Ok(Json(serde_json::to_value(result).unwrap_or(Value::Null)))
}

#[derive(Debug, Deserialize)]
pub struct KeyMemoryListQuery {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub top_k: usize,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub date_from: String,
    #[serde(default)]
    pub date_to: String,
    #[serde(default)]
    pub time_tier: String,
}

/// `GET /api/v1/memory/keys`
pub async fn key_memory_list_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Query(q): Query<KeyMemoryListQuery>,
) -> Result<Json<Value>, ApiError> {
    let date_from = parse_optional_rfc3339(&q.date_from)?;
    let date_to = parse_optional_rfc3339(&q.date_to)?;
    let tiers = parse_csv_time_tiers(&q.time_tier)?;
    let limit = if q.top_k > 0 {
        q.top_k
    } else if q.limit > 0 {
        q.limit
    } else {
        100
    };

    let mut items = if !q.query.trim().is_empty() || !q.category.trim().is_empty() {
        state
            .services
            .memory
            .search_key_memories(KeyMemoryQuery {
                user_id: access.user_id.clone(),
                workspace_id: access.effective_workspace(),
                partition_id: access.partition_id.clone(),
                query: q.query,
                category: q.category,
                limit,
            })
            .await?
    } else {
        state
            .services
            .memory
            .list_key_memories(&access.user_id, &access.effective_workspace(), limit)
            .await?
    };

    filter_key_memories(&mut items, date_from, date_to, &tiers);
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
pub struct KeyMemoryUpsertBody {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub review_status: String,
}

/// `PUT /api/v1/memory/keys/{key}`
pub async fn key_memory_upsert_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(key): Path<String>,
    payload: Result<Json<KeyMemoryUpsertBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<KeyMemory>, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let ws = access.effective_workspace();
    let existing = state
        .services
        .memory
        .get_key_memory(&access.user_id, &ws, &key)
        .await?;
    let action = if existing.is_some() {
        "update_key_memory"
    } else {
        "create_key_memory"
    };

    let item = state
        .services
        .memory
        .upsert_key_memory(KeyMemory {
            user_id: access.user_id.clone(),
            workspace_id: ws,
            key: key.clone(),
            value: body.value,
            category: body.category,
            source: if body.source.trim().is_empty() {
                "rest".into()
            } else {
                body.source
            },
            review_status: body.review_status,
            ..Default::default()
        })
        .await?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("key".into(), Value::String(item.key.clone()));
    audit_payload.insert("category".into(), Value::String(item.category.clone()));
    let _ = state
        .services
        .audit
        .record(AuditEvent {
            id: Uuid::new_v4().to_string(),
            actor_type: "user".into(),
            actor_id: access.user_id,
            action: action.into(),
            target_type: "key_memory".into(),
            target_id: item.id.clone(),
            payload: audit_payload,
            created_at: Utc::now(),
        })
        .await;

    Ok(Json(item))
}

/// `DELETE /api/v1/memory/keys/{key}`
pub async fn key_memory_delete_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(key): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ws = access.effective_workspace();
    state
        .services
        .memory
        .delete_key_memory(&access.user_id, &ws, &key)
        .await?;

    let mut audit_payload = HashMap::new();
    audit_payload.insert("key".into(), Value::String(key.clone()));
    let _ = state
        .services
        .audit
        .record(AuditEvent {
            id: Uuid::new_v4().to_string(),
            actor_type: "user".into(),
            actor_id: access.user_id,
            action: "delete_key_memory".into(),
            target_type: "key_memory".into(),
            target_id: key,
            payload: audit_payload,
            created_at: Utc::now(),
        })
        .await;

    Ok(Json(json!({ "deleted": true })))
}

// ---------------------------------------------------------------------------
// Multimodal Files (`/v1/files`, `/v1/files/{id}`)
// ---------------------------------------------------------------------------

/// `POST /v1/files`
pub async fn upload_file_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, ApiError> {
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut filename = String::new();
    let mut content_type = String::new();
    let mut form_mime = String::new();
    let mut metadata: HashMap<String, Value> = HashMap::new();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?
    {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                if let Some(fname) = field.file_name() {
                    filename = fname.to_string();
                }
                if let Some(ct) = field.content_type() {
                    content_type = ct.to_string();
                }
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
                file_bytes = Some(data.to_vec());
            }
            "mime_type" => {
                form_mime = field
                    .text()
                    .await
                    .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
            }
            "metadata" => {
                let raw = field
                    .text()
                    .await
                    .map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
                if !raw.trim().is_empty() {
                    metadata = serde_json::from_str(&raw).map_err(|_| {
                        ApiError::bad_request("invalid_request", "metadata must be valid JSON")
                    })?;
                }
            }
            _ => {}
        }
    }

    let data = file_bytes.ok_or_else(|| {
        ApiError::bad_request(
            "invalid_request",
            "multipart form field \"file\" is required",
        )
    })?;
    let mime = if !content_type.trim().is_empty() {
        content_type
    } else {
        form_mime
    };

    let blob = state
        .services
        .multimodal
        .save_upload(
            &access.user_id,
            &access.effective_workspace(),
            &filename,
            &mime,
            &data,
            metadata,
        )
        .await
        .map_err(|e| ApiError::bad_request("upload_failed", e.to_string()))?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "blob_id": blob.blob_id,
            "user_id": blob.user_id,
            "mime_type": blob.mime_type,
            "size_bytes": blob.size_bytes,
            "sha256": blob.sha256,
            "original_filename": blob.original_filename,
            "source_kind": blob.source_kind,
            "source_url": format!("/v1/files/{}", blob.blob_id),
            "metadata": blob.metadata,
            "created_at": blob.created_at,
        })),
    ))
}

/// `GET /v1/files/{id}`
pub async fn get_file_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    read_blob_response(&state, &access.user_id, &access.effective_workspace(), &id).await
}

pub async fn read_blob_response(
    state: &AppState,
    user_id: &str,
    workspace_id: &str,
    blob_id: &str,
) -> Result<Response, ApiError> {
    let (blob, data) = state
        .services
        .multimodal
        .read_blob(user_id, workspace_id, blob_id)
        .await
        .map_err(|e| ApiError::not_found("blob_not_found", e.to_string()))?;

    let mut resp = Response::new(Body::from(data));
    let ct = if blob.mime_type.is_empty() {
        "application/octet-stream"
    } else {
        &blob.mime_type
    };
    if let Ok(val) = HeaderValue::from_str(ct) {
        resp.headers_mut().insert(header::CONTENT_TYPE, val);
    }
    if !blob.original_filename.is_empty() {
        let disp = format!(
            "inline; filename=\"{}\"",
            blob.original_filename.replace('"', "")
        );
        if let Ok(val) = HeaderValue::from_str(&disp) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
        }
    }
    Ok(resp)
}

/// `DELETE /v1/files/{id}`
pub async fn delete_file_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state
        .services
        .multimodal
        .delete_blob(&access.user_id, &access.effective_workspace(), &id)
        .await
        .map_err(|e| ApiError::not_found("blob_not_found", e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// AI Usage (`/api/v1/usage`, `/api/v1/usage/summary`, `/api/v1/usage/{id}/reconcile`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct UsageQueryParams {
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub since: String,
    #[serde(default)]
    pub until: String,
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub model: String,
}

pub fn build_usage_query(
    workspace_id: &str,
    params: &UsageQueryParams,
) -> Result<AIUsageQuery, ApiError> {
    Ok(AIUsageQuery {
        workspace_id: workspace_id.to_string(),
        since: parse_optional_rfc3339(&params.since)?,
        until: parse_optional_rfc3339(&params.until)?,
        stage: params.stage.clone(),
        strategy: params.strategy.clone(),
        status: params.status.clone(),
        model: params.model.clone(),
    })
}

/// `GET /api/v1/usage`
pub async fn usage_list_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Query(params): Query<UsageQueryParams>,
) -> Result<impl IntoResponse, ApiError> {
    let q = build_usage_query(&access.effective_workspace(), &params)?;
    let items = state
        .services
        .ai_usage
        .list(&access, q, &params.after, params.limit)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "items": items,
            "usage_authority": "per_call",
            "additional_charge": false,
        })),
    ))
}

/// `GET /api/v1/usage/summary`
pub async fn usage_summary_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Query(params): Query<UsageQueryParams>,
) -> Result<impl IntoResponse, ApiError> {
    let q = build_usage_query(&access.effective_workspace(), &params)?;
    let report = state
        .services
        .ai_usage
        .report(&access, q)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(report)))
}

/// `POST /api/v1/usage/{id}/reconcile`
pub async fn usage_reconcile_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let out = state
        .services
        .ai_usage
        .reconcile(&access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(out)))
}

// ---------------------------------------------------------------------------
// Ingestion (`/api/v1/events/batch`, `/api/v1/ingest/*`, `/api/v1/conversations/*`, `/api/v1/windows/*`)
// ---------------------------------------------------------------------------

/// `POST /api/v1/events/batch` & `POST /api/v1/ingest/batch`
pub async fn ingest_batch_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<IngestBatch>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(batch) =
        payload.map_err(|_| ApiError::bad_request("invalid_event", "invalid source event"))?;
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    let receipt = state
        .services
        .ingestion
        .observe(&access, idem_key, batch)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(receipt)))
}

/// `GET /api/v1/ingestions/{id}` & `GET /api/v1/ingest/{id}`
pub async fn ingestion_progress_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let receipt = state
        .services
        .ingestion
        .get_receipt(&access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(receipt)))
}

/// `POST /api/v1/conversations` & `POST /api/v1/windows`
pub async fn open_window_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    payload: Result<Json<WindowInput>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid window input"))?;
    let window = state
        .services
        .ingestion
        .open_window(&access, input)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(window)))
}

/// `GET /api/v1/conversations/{id}` & `GET /api/v1/windows/{id}`
pub async fn get_window_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let window = get_window_by_id(&state, &access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(window)))
}

#[derive(Debug, Deserialize)]
pub struct FinalizeWindowBody {
    #[serde(default)]
    pub expected_revision: i64,
}

/// `POST /api/v1/conversations/{id}/finalize` & `POST /api/v1/windows/{id}/finalize`
pub async fn finalize_window_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
    payload: Result<Json<FinalizeWindowBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid finalize payload"))?;
    finalize_window_by_id(&state, &access, &id, body.expected_revision)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::ACCEPTED,
        no_store_headers(),
        Json(json!({ "status": "accepted" })),
    ))
}

pub async fn get_window_by_id(
    state: &AppState,
    access: &AccessContext,
    window_id: &str,
) -> Result<ConversationWindow, DomainError> {
    if !access.allows(CAPABILITY_EVENTS_WRITE) {
        return Err(DomainError::AccessDenied);
    }
    let ws = access.effective_workspace();
    if let Ok(conv) = state
        .services
        .conversations
        .get_conversation(&access.user_id, window_id)
        .await
    {
        if !access.is_admin && !conv.workspace_id.is_empty() && conv.workspace_id != ws {
            return Err(DomainError::AccessNotFound);
        }
        let stream_id = conv
            .metadata
            .get("stream_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let partition_id = conv
            .metadata
            .get("partition_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        return Ok(ConversationWindow {
            id: conv.conversation_id,
            workspace_id: if conv.workspace_id.is_empty() {
                ws
            } else {
                conv.workspace_id
            },
            partition_id,
            stream_id,
            revision: conv.revision.max(1),
            status: if conv.finalize_status.is_empty() {
                "open".into()
            } else {
                conv.finalize_status
            },
        });
    }

    let (watermarks, _) = state
        .services
        .ingestion
        .watermarks(&access.user_id, &ws)
        .await?;
    if let Some(wm) = watermarks
        .into_iter()
        .find(|w| window_id == format!("conv:{}", w.stream_id) || window_id == w.stream_id)
    {
        return Ok(ConversationWindow {
            id: window_id.to_string(),
            workspace_id: ws,
            partition_id: wm.partition_id,
            stream_id: wm.stream_id,
            revision: 1,
            status: "active".into(),
        });
    }

    Err(DomainError::AccessNotFound)
}

pub async fn finalize_window_by_id(
    state: &AppState,
    access: &AccessContext,
    window_id: &str,
    expected_revision: i64,
) -> Result<(), DomainError> {
    if !access.allows(CAPABILITY_EVENTS_WRITE) {
        return Err(DomainError::AccessDenied);
    }
    if expected_revision < 0 {
        return Err(DomainError::Validation(
            "expected_revision must be >= 0".into(),
        ));
    }
    let win = get_window_by_id(state, access, window_id).await?;
    if expected_revision > 0 && win.revision != expected_revision {
        return Err(DomainError::AccessConflict);
    }
    match state
        .services
        .conversations
        .request_finalization(ConversationFinalizeInput {
            user_id: access.user_id.clone(),
            workspace_id: win.workspace_id.clone(),
            conversation_id: window_id.to_string(),
            finalize_status: "ended".into(),
            reason: "explicit".into(),
            expected_revision: (expected_revision > 0).then_some(expected_revision),
            ..Default::default()
        })
        .await
    {
        Ok(_) => Ok(()),
        Err(DomainError::ConversationNotFound) => {
            let now = Utc::now();
            let _ = state
                .services
                .ingestion
                .upsert_job(MemoryJob {
                    id: format!("job-finalize-{}", Uuid::new_v4()),
                    queue: "default".into(),
                    operation_id: String::new(),
                    user_id: access.user_id.clone(),
                    workspace_id: win.workspace_id,
                    partition_id: win.partition_id,
                    conversation_id: window_id.to_string(),
                    task_type: "conversation.finalized".into(),
                    status: "queued".into(),
                    attempt: 0,
                    failure_code: String::new(),
                    next_retry_at: Some(now),
                    generation_id: String::new(),
                })
                .await?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

// ---------------------------------------------------------------------------
// Lifecycle (`/api/v1/sources/*`, `/api/v1/memory/records/*`, `/api/v1/records/*`,
// `/api/v1/memory/candidates/*`, `/api/v1/candidates/*`, `/api/v1/memory/forget`,
// `/api/v1/forget`, `/api/v1/sources/retract`, `/api/v1/retract`,
// `/api/v1/exports`, `/api/v1/export`, `/api/v1/operations/*`)
// ---------------------------------------------------------------------------

/// `GET /api/v1/sources/{id}`
pub async fn get_source_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let source = state
        .services
        .ingestion
        .get_source(&access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(source)))
}

/// `GET /api/v1/memory/records/{id}` & `GET /api/v1/records/{id}`
pub async fn inspect_record_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let doc = inspect_memory_record(&state, &access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(doc)))
}

/// Shared record inspection resolving opaque record ID or `node_id` against `LifecycleService`.
pub async fn inspect_memory_record(
    state: &AppState,
    access: &AccessContext,
    id: &str,
) -> Result<MemoryDocument, DomainError> {
    if !access.allows(CAPABILITY_MEMORY_READ) {
        return Err(DomainError::AccessDenied);
    }
    let ws = access.effective_workspace();
    let docs = state
        .services
        .memory
        .list_documents(&access.user_id, &ws, "", &[], 500)
        .await?;
    if let Some(found) = docs.into_iter().find(|d| d.id == id || d.node_id == id) {
        return state
            .services
            .lifecycle
            .inspect(access, &found.id, found.memory_type)
            .await;
    }
    for kind in MemoryType::default_search_types(true) {
        if let Ok(doc) = state.services.lifecycle.inspect(access, id, kind).await {
            return Ok(doc);
        }
    }
    Err(DomainError::AccessNotFound)
}

/// `POST /api/v1/memory/candidates` & `POST /api/v1/candidates`
pub async fn propose_candidate_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    payload: Result<Json<CandidateInput>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid memory candidate"))?;
    let cand = state
        .services
        .lifecycle
        .propose(&access, input)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(cand)))
}

#[derive(Debug, Default, Deserialize)]
pub struct CandidateListQuery {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub limit: usize,
}

/// `GET /api/v1/memory/candidates` & `GET /api/v1/candidates`
pub async fn list_candidates_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Query(q): Query<CandidateListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let status = if q.status.trim().is_empty() {
        None
    } else {
        Some(q.status.trim())
    };
    let mut items = state
        .services
        .lifecycle
        .list_candidates(&access, status, q.limit)
        .await
        .map_err(map_lifecycle_error)?;
    if !q.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|c| c.id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `GET /api/v1/memory/candidates/{id}` & `GET /api/v1/candidates/{id}`
pub async fn get_candidate_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let items = state
        .services
        .lifecycle
        .list_candidates(&access, None, 200)
        .await
        .map_err(map_lifecycle_error)?;
    let found = items
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| ApiError::not_found("not_found", "candidate not found"))?;
    Ok((StatusCode::OK, no_store_headers(), Json(found)))
}

/// `POST /api/v1/memory/forget` & `POST /api/v1/forget`
pub async fn forget_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<ForgetSelector>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(selector) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid forget selector"))?;
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    let op = state
        .services
        .lifecycle
        .forget(&access, selector, idem_key)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(op)))
}

/// `POST /api/v1/sources/retract` & `POST /api/v1/retract`
pub async fn retract_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<ForgetSelector>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(selector) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid retract selector"))?;
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    let op = state
        .services
        .lifecycle
        .retract(&access, selector, idem_key)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(op)))
}

/// `POST /api/v1/exports` & `POST /api/v1/export`
pub async fn export_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    let op = state
        .services
        .lifecycle
        .export(&access, idem_key)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(op)))
}

/// `GET /api/v1/operations/{id}`
pub async fn get_operation_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let op = state
        .services
        .lifecycle
        .get_operation(&access, &id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(op)))
}

// ---------------------------------------------------------------------------
// Parsing Utilities shared with Admin HTTP, GraphQL, and gRPC
// ---------------------------------------------------------------------------

pub fn parse_optional_rfc3339(raw: &str) -> Result<Option<DateTime<Utc>>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| {
            ApiError::bad_request(
                "invalid_request",
                format!("timestamp must be RFC3339: {trimmed}"),
            )
        })
}

pub fn parse_memory_types(raw: &[String]) -> Result<Vec<MemoryType>, ApiError> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let kind = MemoryType::parse(trimmed).ok_or_else(|| {
            ApiError::bad_request("invalid_request", format!("unknown memory type: {trimmed}"))
        })?;
        out.push(kind);
    }
    Ok(out)
}

pub fn parse_csv_memory_types(raw: &str) -> Result<Vec<MemoryType>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<String> = trimmed
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    parse_memory_types(&parts)
}

pub fn parse_time_tiers(raw: &[String]) -> Result<Vec<TimeTier>, ApiError> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tier = TimeTier::parse(trimmed).ok_or_else(|| {
            ApiError::bad_request("invalid_request", format!("unknown time tier: {trimmed}"))
        })?;
        out.push(tier);
    }
    Ok(out)
}

pub fn parse_csv_time_tiers(raw: &str) -> Result<Vec<TimeTier>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<String> = trimmed
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    parse_time_tiers(&parts)
}

pub fn filter_key_memories(
    items: &mut Vec<KeyMemory>,
    date_from: Option<DateTime<Utc>>,
    date_to: Option<DateTime<Utc>>,
    tiers: &[TimeTier],
) {
    items.retain(|km| {
        let ts = km.activity_at.unwrap_or(km.updated_at);
        if let Some(from) = date_from
            && ts < from
        {
            return false;
        }
        if let Some(to) = date_to
            && ts > to
        {
            return false;
        }
        tiers.is_empty() || tiers.contains(&km.time_tier)
    });
}
