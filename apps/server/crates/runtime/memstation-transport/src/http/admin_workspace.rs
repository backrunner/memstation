use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::HeaderMap;
use axum::response::IntoResponse;
use memstation_domain::{
    AccessContext, AgentDetail, CandidateInput, ForgetSelector, Integration, KeyMemory,
    MemoryGeneration, MemoryType, Partition, PublicationInput, SearchInput, Workspace,
    WorkspaceGrant, WorkspaceQuery, all_capabilities,
};
use memstation_service::{CreateRebuildInput, effective_capabilities};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::http::admin::{
    AdminCreateRebuildBody, AdminKeyMemoriesQuery, AdminKeyMemoryCreateBody,
    AdminKeyMemoryUpdateBody, AdminMemoryDocsQuery, AdminMemorySearchBody, SetGrantBody,
    UpdateDocumentBody, UserScopeQuery, discard_generation, find_key_memory_by_id,
    record_admin_audit,
};
use crate::http::auth::{
    AdminAuth, ApiError, map_domain_error, map_identity_error, map_lifecycle_error,
    no_store_headers,
};
use crate::http::memory_api::{
    CandidateListQuery, UsageQueryParams, build_usage_query, filter_key_memories,
    inspect_memory_record, parse_csv_memory_types, parse_csv_time_tiers, parse_memory_types,
    parse_optional_rfc3339, parse_time_tiers,
};
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Workspace Scope Resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct WorkspaceScopeQuery {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub limit: usize,
}

async fn resolve_admin_workspace(
    state: &AppState,
    user_id_raw: &str,
    workspace_id: &str,
    partition_id: &str,
) -> Result<(Workspace, AccessContext), ApiError> {
    let user_id = state.default_admin_user_id(Some(user_id_raw));
    let workspace = state
        .services
        .identity
        .get_workspace(&user_id, workspace_id)
        .await
        .map_err(map_identity_error)?;

    let partition = partition_id.trim().to_string();
    if !partition.is_empty() {
        let mut payload = HashMap::new();
        payload.insert("partition_id".into(), Value::String(partition.clone()));
        record_admin_audit(
            state,
            "inspect_private_workspace",
            "workspace",
            &workspace.id,
            payload,
        )
        .await;
    }

    let access = AccessContext {
        user_id: workspace.user_id.clone(),
        workspace_id: workspace.id.clone(),
        partition_id: partition,
        agent_id: "admin".into(),
        actor_id: "admin".into(),
        credential_id: "admin".into(),
        capabilities: all_capabilities(),
        is_admin: true,
    };
    Ok((workspace, access))
}

// ---------------------------------------------------------------------------
// Workspaces CRUD (`/api/admin/workspaces`, `/api/admin/workspaces/{id}`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct WorkspaceListQuery {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub limit: i64,
}

/// `GET /api/admin/workspaces`
pub async fn admin_workspaces_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Query(q): Query<WorkspaceListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let page = state
        .services
        .identity
        .list_workspaces(WorkspaceQuery {
            user_id,
            after: q.after,
            query: q.q,
            limit: q.limit,
        })
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(page)))
}

#[derive(Debug, Deserialize)]
pub struct CreateWorkspaceBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `POST /api/admin/workspaces`
pub async fn admin_workspaces_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    payload: Result<Json<CreateWorkspaceBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let user_id = state.default_admin_user_id(Some(&body.user_id));
    let created = state
        .services
        .identity
        .create_workspace(Workspace {
            user_id,
            name: body.name,
            kind: body.kind,
            capabilities: body.capabilities,
            ..Default::default()
        })
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(created)))
}

/// `GET /api/admin/workspaces/{id}`
pub async fn admin_workspace_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let item = state
        .services
        .identity
        .get_workspace(&user_id, &id)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(item)))
}

#[derive(Debug, Deserialize)]
pub struct UpdateWorkspaceBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, alias = "policy_version")]
    pub expected_policy_version: i64,
}

/// `PUT /api/admin/workspaces/{id}`
pub async fn admin_workspace_update_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<UpdateWorkspaceBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let user_id = state.default_admin_user_id(Some(&body.user_id));
    let updated = state
        .services
        .identity
        .update_workspace(
            Workspace {
                id,
                user_id,
                name: body.name,
                capabilities: body.capabilities,
                ..Default::default()
            },
            body.expected_policy_version,
        )
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(updated)))
}

// ---------------------------------------------------------------------------
// Workspace Agents, Grants, Integrations, Partitions
// ---------------------------------------------------------------------------

/// `GET /api/admin/workspaces/{id}/agents`
pub async fn admin_workspace_agents_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let details = state
        .services
        .identity
        .list_agents(&user_id, Some(&id))
        .await
        .map_err(map_identity_error)?;
    let items: Vec<_> = details.into_iter().map(|d| d.agent).collect();
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CreateWorkspaceAgentBody {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

/// `POST /api/admin/workspaces/{id}/agents`
pub async fn admin_workspace_agents_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<CreateWorkspaceAgentBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let user_id = state.default_admin_user_id(Some(&body.user_id));
    let detail = state
        .services
        .identity
        .create_agent(&user_id, &body.name, Some(&id), body.capabilities)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(detail.agent)))
}

/// `GET /api/admin/workspaces/{id}/agents/{agent_id}/detail`
pub async fn admin_workspace_agent_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let detail = workspace_agent_detail(&state, &user_id, &id, &agent_id)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(detail)))
}

pub async fn workspace_agent_detail(
    state: &AppState,
    user_id: &str,
    workspace_id: &str,
    agent_id: &str,
) -> Result<AgentDetail, memstation_domain::DomainError> {
    let base = state.services.identity.get_agent(user_id, agent_id).await?;
    let ws = state
        .services
        .identity
        .get_workspace(user_id, workspace_id)
        .await?;
    let grant = state
        .services
        .identity
        .get_grant(user_id, &ws.id, agent_id)
        .await
        .unwrap_or_else(|_| WorkspaceGrant {
            user_id: user_id.to_string(),
            workspace_id: ws.id.clone(),
            agent_id: agent_id.to_string(),
            capabilities: Vec::new(),
            revision: 0,
        });
    let eff = effective_capabilities(&grant.capabilities, &grant.capabilities, &ws.capabilities);
    Ok(AgentDetail {
        agent: base.agent,
        grant,
        workspace: ws,
        effective_capabilities: eff,
    })
}

/// `GET /api/admin/workspaces/{id}/agents/{agent_id}/grant`
pub async fn admin_workspace_agent_grant_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let grant = state
        .services
        .identity
        .get_grant(&user_id, &id, &agent_id)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(grant)))
}

/// `PUT /api/admin/workspaces/{id}/agents/{agent_id}/grant`
pub async fn admin_workspace_agent_grant_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((id, agent_id)): Path<(String, String)>,
    payload: Result<Json<SetGrantBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    let user_id = state.default_admin_user_id(Some(&body.user_id));
    let grant = state
        .services
        .identity
        .set_grant(WorkspaceGrant {
            user_id,
            workspace_id: id,
            agent_id,
            capabilities: body.capabilities,
            revision: body.expected_revision,
        })
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(grant)))
}

/// `GET /api/admin/workspaces/{id}/integrations`
pub async fn admin_workspace_integrations_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let items = state
        .services
        .identity
        .list_integrations(&user_id, &id)
        .await
        .map_err(map_identity_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `PUT /api/admin/workspaces/{id}/integrations`
pub async fn admin_workspace_integrations_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<Integration>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(mut input) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    input.workspace_id = id;
    if input.user_id.trim().is_empty() {
        input.user_id = state.default_admin_user_id(None);
    }
    let item = state
        .services
        .identity
        .create_integration(input)
        .await
        .map_err(map_identity_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(item)))
}

/// `GET /api/admin/workspaces/{id}/partitions`
pub async fn admin_workspace_partitions_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let user_id = state.default_admin_user_id(Some(&q.user_id));
    let items = state
        .services
        .identity
        .list_partitions(&user_id, &id)
        .await
        .map_err(map_identity_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `PUT /api/admin/workspaces/{id}/partitions`
pub async fn admin_workspace_partitions_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(id): Path<String>,
    payload: Result<Json<Partition>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(mut input) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid identity payload"))?;
    input.workspace_id = id;
    if input.user_id.trim().is_empty() {
        input.user_id = state.default_admin_user_id(None);
    }
    let item = if !input.id.trim().is_empty() && input.revision >= 1 {
        state
            .services
            .identity
            .update_partition_audience(
                &input.user_id,
                &input.workspace_id,
                &input.id,
                input.revision,
                input.audience_actor_ids,
            )
            .await
            .map_err(map_identity_error)?
    } else {
        state
            .services
            .identity
            .create_partition(input)
            .await
            .map_err(map_identity_error)?
    };
    Ok((StatusCode::OK, no_store_headers(), Json(item)))
}

// ---------------------------------------------------------------------------
// Workspace-Scoped Conversations & Memory Read/Browse/Search/Edit
// ---------------------------------------------------------------------------

/// `GET /api/admin/workspaces/{id}/conversations`
pub async fn admin_ws_conversations_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let limit = if q.limit == 0 { 100 } else { q.limit.min(100) };
    let items = state
        .services
        .admin
        .list_conversations(&ws.user_id, &ws.id, limit)
        .await
        .map_err(|e| ApiError::internal("conversations_failed", e.to_string()))?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `GET /api/admin/workspaces/{id}/conversations/page`
pub async fn admin_ws_conversations_page_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let limit = if q.limit == 0 { 50 } else { q.limit.min(100) };
    let mut items = state
        .services
        .admin
        .list_conversations(&ws.user_id, &ws.id, 500)
        .await
        .map_err(|e| ApiError::internal("conversations_failed", e.to_string()))?;
    let needle = q.q.trim().to_ascii_lowercase();
    if !needle.is_empty() {
        items.retain(|c| c.conversation_id.to_ascii_lowercase().contains(&needle));
    }
    if !q.after.trim().is_empty()
        && let Some(pos) = items
            .iter()
            .position(|c| c.conversation_id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next_cursor = if has_more {
        items
            .last()
            .map(|c| c.conversation_id.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items, "next_cursor": next_cursor })),
    ))
}

/// `GET /api/admin/workspaces/{id}/conversations/{conv_id}`
pub async fn admin_ws_conversation_detail_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, conv_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let conv = state
        .services
        .admin
        .get_conversation(&ws.user_id, &conv_id)
        .await
        .map_err(|e| ApiError::not_found("conversation_not_found", e.to_string()))?;
    if !conv.workspace_id.is_empty() && conv.workspace_id != ws.id {
        return Err(ApiError::not_found(
            "conversation_not_found",
            "conversation not found in this workspace",
        ));
    }
    Ok((StatusCode::OK, no_store_headers(), Json(conv)))
}

/// `GET /api/admin/workspaces/{id}/conversations/{conv_id}/memory`
pub async fn admin_ws_conversation_memory_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, conv_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let conv = state
        .services
        .admin
        .get_conversation(&ws.user_id, &conv_id)
        .await
        .map_err(|_| {
            ApiError::not_found(
                "conversation_not_found",
                "conversation not found in this workspace",
            )
        })?;
    if !conv.workspace_id.is_empty() && conv.workspace_id != ws.id {
        return Err(ApiError::not_found(
            "conversation_not_found",
            "conversation not found in this workspace",
        ));
    }
    let view = state
        .services
        .admin
        .get_conversation_memory(&ws.user_id, &ws.id, &conv_id, true)
        .await
        .map_err(|e| ApiError::internal("conversation_memory_failed", e.to_string()))?;
    let gen_id = if !q.generation_id.trim().is_empty() {
        q.generation_id
    } else {
        state
            .services
            .generations
            .ensure_active(&ws.user_id, &ws.id)
            .await
            .map(|g| g.generation_id)
            .unwrap_or_default()
    };
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "conversation_id": conv_id,
            "generation_id": gen_id,
            "documents": view.documents,
            "key_memories": view.key_memories,
        })),
    ))
}

/// `GET /api/admin/workspaces/{id}/conversations/{conv_id}/sources`
pub async fn admin_ws_conversation_sources_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, conv_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let latest = state
        .services
        .generations
        .get_latest_source_snapshot(&ws.user_id, &ws.id, &conv_id)
        .await
        .map_err(|e| ApiError::internal("conversation_sources_failed", e.to_string()))?;
    let snapshots: Vec<_> = latest.iter().cloned().collect();
    let has_snapshot = latest.is_some();
    let mut payload = json!({
        "user_id": ws.user_id,
        "conversation_id": conv_id,
        "snapshots": snapshots,
        "has_snapshot": has_snapshot,
    });
    if let Some(snap) = latest {
        payload["latest_snapshot"] = serde_json::to_value(snap).unwrap_or(Value::Null);
    }
    Ok((StatusCode::OK, no_store_headers(), Json(payload)))
}

/// `GET /api/admin/workspaces/{id}/memory/documents`
pub async fn admin_ws_memory_documents_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<AdminMemoryDocsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let kinds = parse_csv_memory_types(&q.kind)?;
    let limit = if q.limit == 0 { 100 } else { q.limit.min(100) };
    let items = state
        .services
        .memory
        .list_documents(&ws.user_id, &ws.id, &q.generation_id, &kinds, limit)
        .await
        .map_err(|e| ApiError::internal("memory_documents_failed", e.to_string()))?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({
            "items": items,
            "query": {
                "user_id": ws.user_id,
                "generation_id": q.generation_id,
                "kind": q.kind,
                "limit": limit,
            },
        })),
    ))
}

/// `GET /api/admin/workspaces/{id}/memory/documents/page`
pub async fn admin_ws_memory_documents_page_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let kinds = parse_csv_memory_types(&q.kind)?;
    let limit = if q.limit == 0 { 50 } else { q.limit.min(100) };
    let mut items = state
        .services
        .memory
        .list_documents(&ws.user_id, &ws.id, &q.generation_id, &kinds, 500)
        .await
        .map_err(|e| ApiError::internal("memory_search_failed", e.to_string()))?;
    let needle = q.q.trim().to_ascii_lowercase();
    if !needle.is_empty() {
        items.retain(|d| d.content.to_ascii_lowercase().contains(&needle));
    }
    if !q.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|d| d.id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next_cursor = if has_more {
        items.last().map(|d| d.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items, "next_cursor": next_cursor })),
    ))
}

/// `GET /api/admin/workspaces/{id}/memory/documents/{kind}/{doc_id}`
pub async fn admin_ws_memory_document_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, kind_raw, doc_id)): Path<(String, String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let kind = MemoryType::parse(&kind_raw).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_request",
            format!("unknown memory kind: {kind_raw}"),
        )
    })?;
    let doc = state
        .services
        .memory
        .get_document(&ws.user_id, &doc_id, kind)
        .await
        .map_err(|e| ApiError::not_found("memory_document_not_found", e.to_string()))?;
    Ok((StatusCode::OK, no_store_headers(), Json(doc)))
}

/// `PUT /api/admin/workspaces/{id}/memory/documents/{kind}/{doc_id}`
pub async fn admin_ws_memory_document_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, kind_raw, doc_id)): Path<(String, String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
    payload: Result<Json<UpdateDocumentBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid memory edit"))?;
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let kind = MemoryType::parse(&kind_raw)
        .ok_or_else(|| ApiError::bad_request("invalid_request", "invalid memory edit"))?;
    let updated = state
        .services
        .memory
        .update_document(&ws.user_id, &doc_id, kind, &body.content)
        .await
        .map_err(map_domain_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(updated)))
}

/// `POST /api/admin/workspaces/{id}/memory/search`
pub async fn admin_ws_memory_search_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
    payload: Result<Json<AdminMemorySearchBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_filters", e.to_string()))?;
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let kinds = parse_memory_types(&body.memory_types)?;
    let time_tiers = parse_time_tiers(&body.time_tiers)?;
    let as_of = parse_optional_rfc3339(&body.as_of)?;
    let known_at = parse_optional_rfc3339(&body.known_at)?;
    let date_from = parse_optional_rfc3339(&body.date_from)?;
    let date_to = parse_optional_rfc3339(&body.date_to)?;
    let top_n = if body.top_n == 0 {
        10
    } else {
        body.top_n.min(100)
    };
    let result = state
        .services
        .memory
        .search(SearchInput {
            workspace_id: ws.id,
            user_id: ws.user_id,
            generation_id: if !body.generation_id.trim().is_empty() {
                body.generation_id
            } else {
                q.generation_id
            },
            query: body.query,
            top_n,
            include_segments: kinds.is_empty(),
            memory_types: kinds,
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
    Ok((StatusCode::OK, no_store_headers(), Json(result)))
}

/// `GET /api/admin/workspaces/{id}/memory/keys`
pub async fn admin_ws_memory_keys_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<AdminKeyMemoriesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let limit = if q.limit == 0 { 100 } else { q.limit.min(100) };
    let date_from = parse_optional_rfc3339(&q.date_from)?;
    let date_to = parse_optional_rfc3339(&q.date_to)?;
    let tiers = parse_csv_time_tiers(&q.time_tier)?;
    let mut items = state
        .services
        .memory
        .list_key_memories(&ws.user_id, &ws.id, limit)
        .await
        .map_err(|e| ApiError::internal("memory_keys_failed", e.to_string()))?;
    filter_key_memories(&mut items, date_from, date_to, &tiers);
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items, "query": { "user_id": ws.user_id, "limit": limit } })),
    ))
}

/// `GET /api/admin/workspaces/{id}/memory/keys/page`
pub async fn admin_ws_memory_keys_page_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let limit = if q.limit == 0 { 50 } else { q.limit.min(100) };
    let mut items = state
        .services
        .memory
        .list_key_memories(&ws.user_id, &ws.id, 500)
        .await
        .map_err(|e| ApiError::internal("memory_keys_failed", e.to_string()))?;
    let needle = q.q.trim().to_ascii_lowercase();
    if !needle.is_empty() {
        items.retain(|k| {
            k.key.to_ascii_lowercase().contains(&needle)
                || k.value.to_ascii_lowercase().contains(&needle)
        });
    }
    if !q.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|k| k.id == q.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next_cursor = if has_more {
        items.last().map(|k| k.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items, "next_cursor": next_cursor })),
    ))
}

/// `POST /api/admin/workspaces/{id}/memory/keys`
pub async fn admin_ws_memory_key_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
    payload: Result<Json<AdminKeyMemoryCreateBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid memory edit"))?;
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let item = state
        .services
        .memory
        .upsert_key_memory(KeyMemory {
            user_id: ws.user_id,
            workspace_id: ws.id,
            key: body.key,
            value: body.value,
            category: body.category.unwrap_or_default(),
            review_status: body
                .review_status
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "confirmed".into()),
            source: "admin_rest".into(),
            ..Default::default()
        })
        .await
        .map_err(map_domain_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(item)))
}

/// `GET /api/admin/workspaces/{id}/memory/keys/{key_id}`
pub async fn admin_ws_memory_key_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, key_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let item = find_key_memory_by_id(&state, &ws.user_id, &ws.id, &key_id)
        .await
        .map_err(|e| ApiError::not_found("key_memory_not_found", e.to_string()))?;
    Ok((StatusCode::OK, no_store_headers(), Json(item)))
}

/// `PUT /api/admin/workspaces/{id}/memory/keys/{key_id}`
pub async fn admin_ws_memory_key_put_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, key_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
    payload: Result<Json<AdminKeyMemoryUpdateBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid memory edit"))?;
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let mut item = find_key_memory_by_id(&state, &ws.user_id, &ws.id, &key_id)
        .await
        .map_err(|e| ApiError::not_found("not_found", e.to_string()))?;
    if let Some(v) = body.value {
        item.value = v;
    }
    if let Some(c) = body.category {
        item.category = c;
    }
    if let Some(rs) = body.review_status {
        item.review_status = rs;
    }
    let updated = state
        .services
        .memory
        .upsert_key_memory(item)
        .await
        .map_err(map_domain_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(updated)))
}

/// `DELETE /api/admin/workspaces/{id}/memory/keys/{key_id}`
pub async fn admin_ws_memory_key_delete_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, key_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let item = find_key_memory_by_id(&state, &ws.user_id, &ws.id, &key_id)
        .await
        .map_err(|e| ApiError::not_found("not_found", e.to_string()))?;
    state
        .services
        .memory
        .delete_key_memory(&ws.user_id, &ws.id, &item.key)
        .await
        .map_err(map_domain_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "deleted": true })),
    ))
}

// ---------------------------------------------------------------------------
// Workspace-Scoped Admin Lifecycle (`/api/admin/workspaces/{id}/lifecycle/*`)
// ---------------------------------------------------------------------------

/// `GET /api/admin/workspaces/{id}/lifecycle/capabilities`
pub async fn admin_ws_lifecycle_capabilities_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let caps = state
        .services
        .lifecycle
        .probe(&access, &state.config.version);
    Ok((StatusCode::OK, no_store_headers(), Json(caps)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/overview`
pub async fn admin_ws_lifecycle_overview_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let limit = if q.limit == 0 { 100 } else { q.limit.min(100) };
    let overview = state
        .services
        .memory_control
        .overview(&access, limit)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(overview)))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/jobs/{job_id}/replay`
pub async fn admin_ws_lifecycle_replay_job_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, job_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    state
        .services
        .memory_control
        .replay_job(&access, &job_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::ACCEPTED,
        no_store_headers(),
        Json(json!({ "status": "queued" })),
    ))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/sources/{src_id}`
pub async fn admin_ws_lifecycle_source_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, src_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let source = state
        .services
        .ingestion
        .get_source(&access, &src_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(source)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/ingestions/{ing_id}`
pub async fn admin_ws_lifecycle_ingestion_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, ing_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let receipt = state
        .services
        .ingestion
        .get_receipt(&access, &ing_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(receipt)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/usage`
pub async fn admin_ws_lifecycle_usage_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    Query(params): Query<UsageQueryParams>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let q = build_usage_query(&ws.id, &params)?;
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

/// `GET /api/admin/workspaces/{id}/lifecycle/usage/summary`
pub async fn admin_ws_lifecycle_usage_summary_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    Query(params): Query<UsageQueryParams>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let q = build_usage_query(&ws.id, &params)?;
    let report = state
        .services
        .ai_usage
        .report(&access, q)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(report)))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/usage/{call_id}/reconcile`
pub async fn admin_ws_lifecycle_usage_reconcile_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, call_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let call = state
        .services
        .ai_usage
        .reconcile(&access, &call_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(call)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/generations`
pub async fn admin_ws_lifecycle_generations_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let items = state
        .services
        .generations
        .list_generations(&ws.user_id, &ws.id, q.limit)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/generations`
pub async fn admin_ws_lifecycle_generations_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(q): Query<WorkspaceScopeQuery>,
    payload: Result<Json<AdminCreateRebuildBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) =
        payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let user_raw = if !body.user_id.trim().is_empty() {
        body.user_id.as_str()
    } else {
        q.user_id.as_str()
    };
    let (ws, _) = resolve_admin_workspace(&state, user_raw, &ws_id, &q.partition_id).await?;
    let scope = match body.scope.trim() {
        "" | "user" | "workspace" => "workspace".to_string(),
        other => other.to_string(),
    };
    let (generation, sources) = state
        .services
        .generations
        .create_rebuild(CreateRebuildInput {
            user_id: ws.user_id,
            workspace_id: ws.id,
            scope,
            conversation_id: body.conversation_id,
            embedding_model: body.embedding_model_override,
            structure_version: 0,
            embedding_version: 0,
            activate_on_success: body.activate_on_success.unwrap_or(true),
        })
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "item": generation, "sources": sources })),
    ))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/generations/{gen_id}`
pub async fn admin_ws_lifecycle_generation_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, gen_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let item = state
        .services
        .generations
        .get_generation(&ws.user_id, &ws.id, &gen_id)
        .await
        .map_err(map_lifecycle_error)?;
    let sources = state
        .services
        .generations
        .list_generation_sources(&ws.user_id, &ws.id, &gen_id)
        .await
        .unwrap_or_default();
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "item": item, "sources": sources })),
    ))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/generations/{gen_id}/activate`
pub async fn admin_ws_lifecycle_generation_activate_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, gen_id)): Path<(String, String)>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<MemoryGeneration>, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let item = state
        .services
        .generations
        .activate_generation(&ws.user_id, &ws.id, &gen_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok(Json(item))
}

/// `DELETE /api/admin/workspaces/{id}/lifecycle/generations/{gen_id}`
pub async fn admin_ws_lifecycle_generation_discard_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, gen_id)): Path<(String, String)>,
    Query(q): Query<UserScopeQuery>,
) -> Result<Json<MemoryGeneration>, ApiError> {
    let (ws, _) = resolve_admin_workspace(&state, &q.user_id, &ws_id, "").await?;
    let item = discard_generation(&state, &ws.user_id, &ws.id, &gen_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok(Json(item))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/memory/records/{rec_id}`
pub async fn admin_ws_lifecycle_record_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, rec_id)): Path<(String, String)>,
    Query(q): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) = resolve_admin_workspace(&state, &q.user_id, &ws_id, &q.partition_id).await?;
    let doc = inspect_memory_record(&state, &access, &rec_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(doc)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/memory/candidates`
pub async fn admin_ws_lifecycle_candidates_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    Query(q): Query<CandidateListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let status = if q.status.trim().is_empty() {
        None
    } else {
        Some(q.status.trim())
    };
    let items = state
        .services
        .lifecycle
        .list_candidates(&access, status, q.limit)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/memory/candidates/{cand_id}`
pub async fn admin_ws_lifecycle_candidate_get_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, cand_id)): Path<(String, String)>,
    Query(scope): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let items = state
        .services
        .lifecycle
        .list_candidates(&access, None, 200)
        .await
        .map_err(map_lifecycle_error)?;
    let found = items
        .into_iter()
        .find(|c| c.id == cand_id)
        .ok_or_else(|| ApiError::not_found("not_found", "candidate not found"))?;
    Ok((StatusCode::OK, no_store_headers(), Json(found)))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/memory/candidates`
pub async fn admin_ws_lifecycle_candidate_propose_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    payload: Result<Json<CandidateInput>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid memory candidate"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let cand = state
        .services
        .lifecycle
        .propose(&access, input)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::ACCEPTED, no_store_headers(), Json(cand)))
}

#[derive(Debug, Deserialize)]
pub struct CandidateDecisionBody {
    #[serde(default)]
    pub expected_revision: i64,
    #[serde(default)]
    pub decision: String,
    #[serde(default)]
    pub confirmed_kind: String,
}

/// `POST /api/admin/workspaces/{id}/lifecycle/memory/candidates/{cand_id}/decision`
pub async fn admin_ws_lifecycle_candidate_decision_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, cand_id)): Path<(String, String)>,
    Query(scope): Query<WorkspaceScopeQuery>,
    payload: Result<Json<CandidateDecisionBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(body) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid candidate decision"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let cand = state
        .services
        .lifecycle
        .decide(&access, &cand_id, body.expected_revision, &body.decision)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(cand)))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/memory/forget`
pub async fn admin_ws_lifecycle_forget_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    headers: HeaderMap,
    payload: Result<Json<ForgetSelector>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(selector) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid forget selector"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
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

/// `POST /api/admin/workspaces/{id}/lifecycle/sources/retract`
pub async fn admin_ws_lifecycle_retract_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    headers: HeaderMap,
    payload: Result<Json<ForgetSelector>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(selector) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid retract selector"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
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

/// `POST /api/admin/workspaces/{id}/lifecycle/exports`
pub async fn admin_ws_lifecycle_export_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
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

/// `GET /api/admin/workspaces/{id}/lifecycle/operations/{op_id}`
pub async fn admin_ws_lifecycle_operation_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, op_id)): Path<(String, String)>,
    Query(scope): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let op = state
        .services
        .lifecycle
        .get_operation(&access, &op_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(op)))
}

/// `GET /api/admin/workspaces/{id}/lifecycle/publications`
pub async fn admin_ws_lifecycle_publications_list_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let mut items = state
        .services
        .lifecycle
        .list_publications(&access, 200)
        .await
        .map_err(map_lifecycle_error)?;
    if !scope.after.trim().is_empty()
        && let Some(pos) = items.iter().position(|p| p.id == scope.after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    Ok((
        StatusCode::OK,
        no_store_headers(),
        Json(json!({ "items": items })),
    ))
}

/// `POST /api/admin/workspaces/{id}/lifecycle/publications`
pub async fn admin_ws_lifecycle_publication_create_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path(ws_id): Path<String>,
    Query(scope): Query<WorkspaceScopeQuery>,
    payload: Result<Json<PublicationInput>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = payload
        .map_err(|_| ApiError::bad_request("invalid_request", "invalid publication input"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let pub_rec = state
        .services
        .lifecycle
        .publish(&access, input)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::CREATED, no_store_headers(), Json(pub_rec)))
}

#[derive(Debug, Deserialize)]
pub struct RetractPublicationBody {
    #[serde(default)]
    pub expected_revision: i64,
}

/// `POST /api/admin/workspaces/{id}/lifecycle/publications/{pub_id}/retract`
pub async fn admin_ws_lifecycle_publication_retract_handler(
    State(state): State<Arc<AppState>>,
    _auth: AdminAuth,
    Path((ws_id, pub_id)): Path<(String, String)>,
    Query(scope): Query<WorkspaceScopeQuery>,
    payload: Result<Json<RetractPublicationBody>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(_body) =
        payload.map_err(|_| ApiError::bad_request("invalid_request", "invalid retract input"))?;
    let (_, access) =
        resolve_admin_workspace(&state, &scope.user_id, &ws_id, &scope.partition_id).await?;
    let op_id = format!("op-retract-{}", Uuid::new_v4());
    let pub_rec = state
        .services
        .lifecycle
        .retract_publication(&access, &pub_id, &op_id)
        .await
        .map_err(map_lifecycle_error)?;
    Ok((StatusCode::OK, no_store_headers(), Json(pub_rec)))
}
