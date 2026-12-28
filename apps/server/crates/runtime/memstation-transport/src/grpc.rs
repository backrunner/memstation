use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_config::rate_limit_key;
use memstation_domain::{
    AICall, AIUsageQuery, AccessContext, Audience, CAPABILITY_CANDIDATES_WRITE,
    CAPABILITY_EVENTS_WRITE, CAPABILITY_GATEWAY, CAPABILITY_MEMORY_EDIT, CAPABILITY_MEMORY_EXPORT,
    CAPABILITY_MEMORY_FORGET, CAPABILITY_MEMORY_READ, CAPABILITY_SOURCES_READ,
    CAPABILITY_SOURCES_RETRACT, CAPABILITY_USAGE_READ, CandidateInput, ContentBlock,
    ContentBlockType, ConversationListItem, ConversationRecord, ConversationSegment,
    ConversationWindow, DomainError, EntityRecallDiagnostics, EventAcceptance, FactLineage,
    ForgetSelector, IngestBatch, IngestionReceipt, Integration, KeyMemory, MemoryCandidate,
    MemoryCapabilities, MemoryControlOverview, MemoryDocument, MemoryEvidence, MemoryGeneration,
    MemoryJob, MemoryOperation, MemoryPublication, MemoryRuntime, MemoryType, MessageRole, Mode,
    Partition, Protocol, Provider, PublicationInput, RecallProviderCall, RecallTrace,
    RelatedMemory, SearchInput, SearchResult, SourceEvent, SourcePart, SourceRecord, SourceRef,
    SourceSpan, SourceSpeaker, SourceSummary, StreamWatermark, TimeTier, ToolCall, ToolDefinition,
    ToolResult, UnifiedMessage, UnifiedRequest, UnifiedResponse, UsageRecord, WindowInput,
    Workspace, WorkspaceActor, WorkspaceGrant, WorkspaceQuery, all_capabilities,
    personal_workspace_id, validate_relation_mode,
};
use memstation_service::CreateRebuildInput;
use memstation_store::KeyMemoryQuery;
use serde_json::{Map, Number, Value};
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::http::admin::{discard_generation, record_admin_audit};
use crate::http::admin_workspace::workspace_agent_detail;
use crate::http::auth::parse_audience_header;
use crate::http::memory_api::{filter_key_memories, inspect_memory_record, parse_optional_rfc3339};
use crate::pb;
use crate::pb::admin_service_server::{AdminService, AdminServiceServer};
use crate::pb::gateway_service_server::{GatewayService, GatewayServiceServer};
use crate::pb::health_service_server::{HealthService, HealthServiceServer};
use crate::pb::memory_data_service_server::{MemoryDataService, MemoryDataServiceServer};
use crate::pb::memory_service_server::{MemoryService, MemoryServiceServer};
use crate::pb::workspace_admin_service_server::{
    WorkspaceAdminService, WorkspaceAdminServiceServer,
};
use crate::state::AppState;

/// Builds a `tonic::service::Routes` containing all 6 MemStation gRPC services.
pub fn build_grpc_router(state: Arc<AppState>) -> tonic::service::Routes {
    let mut builder = tonic::service::RoutesBuilder::default();
    builder.add_service(HealthServiceServer::new(HealthGrpc::new(state.clone())));
    builder.add_service(GatewayServiceServer::new(GatewayGrpc::new(state.clone())));
    builder.add_service(MemoryServiceServer::new(MemoryGrpc::new(state.clone())));
    builder.add_service(AdminServiceServer::new(AdminGrpc::new(state.clone())));
    builder.add_service(MemoryDataServiceServer::new(MemoryDataGrpc::new(
        state.clone(),
    )));
    builder.add_service(WorkspaceAdminServiceServer::new(WorkspaceAdminGrpc::new(
        state,
    )));
    builder.routes()
}

// =============================================================================
// Auth, barrier, and error helpers
// =============================================================================

fn first_metadata(md: &MetadataMap, keys: &[&str]) -> String {
    for key in keys {
        for value in md.get_all(*key) {
            if let Ok(text) = value.to_str() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    String::new()
}

fn metadata_count(md: &MetadataMap, key: &str) -> usize {
    md.get_all(key).iter().count()
}

fn strip_bearer(raw: &str) -> String {
    if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("bearer ") {
        raw[7..].trim().to_string()
    } else {
        raw.trim().to_string()
    }
}

fn check_data_ready(state: &AppState) -> Result<(), Status> {
    if let Some(check) = &state.data_ready
        && let Err(msg) = check()
    {
        return Err(Status::unavailable(if msg.is_empty() {
            "memory_recovery_pending".to_string()
        } else {
            msg
        }));
    }
    Ok(())
}

async fn authenticate_proxy(
    state: &AppState,
    md: &MetadataMap,
    method: &str,
    required_capability: &str,
    enforce_barrier: bool,
) -> Result<AccessContext, Status> {
    if enforce_barrier {
        check_data_ready(state)?;
    }

    if metadata_count(md, "x-memstation-audience") > 1 {
        return Err(Status::permission_denied("audience access denied"));
    }
    let audience_raw = first_metadata(md, &["x-memstation-audience"]);
    let audience: Option<Audience> = if audience_raw.is_empty() {
        None
    } else {
        Some(
            parse_audience_header(&audience_raw)
                .map_err(|_| Status::permission_denied("audience access denied"))?,
        )
    };

    if metadata_count(md, "x-memstation-workspace") > 1 {
        return Err(Status::permission_denied("workspace access denied"));
    }
    let workspace_id = first_metadata(md, &["x-memstation-workspace"]);

    let token = strip_bearer(&first_metadata(md, &["authorization", "x-api-key"]));
    if token.is_empty() {
        return Err(Status::unauthenticated("invalid api key"));
    }

    let mut access = state
        .services
        .api_keys
        .authenticate_raw(&token)
        .await
        .map_err(|err| match err {
            DomainError::AccessDenied => Status::permission_denied("workspace access denied"),
            _ => Status::unauthenticated("invalid api key"),
        })?;

    if !workspace_id.is_empty() || audience.is_some() {
        access = state
            .services
            .api_keys
            .resolve_access(&access, &workspace_id, audience.as_ref())
            .await
            .map_err(|_| Status::permission_denied("workspace access denied"))?;
    }

    if !required_capability.is_empty() && !access.allows(required_capability) {
        return Err(Status::permission_denied("capability required"));
    }

    let rl_key = rate_limit_key(&access.user_id, &token, method);
    if !state.rate_limiter.allow(&rl_key) {
        return Err(Status::resource_exhausted("proxy rate limit exceeded"));
    }

    Ok(access)
}

fn authenticate_admin(
    state: &AppState,
    md: &MetadataMap,
    enforce_barrier: bool,
) -> Result<(), Status> {
    let token = strip_bearer(&first_metadata(
        md,
        &["x-admin-token", "x-memstation-admin-token", "authorization"],
    ));
    if !state.authenticate_admin_token(&token) {
        return Err(Status::unauthenticated("admin authentication required"));
    }
    if enforce_barrier {
        check_data_ready(state)?;
    }
    Ok(())
}

async fn resolve_admin_scope(
    state: &AppState,
    scope: Option<&pb::AdminWorkspaceScope>,
) -> Result<AccessContext, Status> {
    let raw_user = scope
        .map(|s| s.user_id.as_str())
        .filter(|s| !s.trim().is_empty());
    let user_id = state.default_admin_user_id(raw_user);
    let raw_ws = scope.map(|s| s.workspace_id.trim()).unwrap_or_default();
    let workspace = if raw_ws.is_empty() {
        state
            .services
            .identity
            .ensure_personal_workspace(&user_id, &user_id)
            .await
            .map_err(map_domain_status)?
    } else {
        state
            .services
            .identity
            .get_workspace(&user_id, raw_ws)
            .await
            .map_err(map_domain_status)?
    };
    let partition_id = scope
        .map(|s| s.partition_id.trim().to_string())
        .unwrap_or_default();
    Ok(AccessContext {
        user_id,
        workspace_id: workspace.id,
        partition_id,
        capabilities: all_capabilities(),
        is_admin: true,
        ..Default::default()
    })
}

#[test]
fn relation_timeout_maps_to_grpc_unavailable() {
    let status = map_domain_status(DomainError::RelationTimeout);
    assert_eq!(status.code(), tonic::Code::Unavailable);
}

fn map_domain_status(err: DomainError) -> Status {
    match err {
        DomainError::Validation(msg) => Status::invalid_argument(msg),
        DomainError::Unauthorized(msg) => Status::unauthenticated(msg),
        DomainError::AccessDenied => Status::permission_denied("access denied"),
        DomainError::NotFound(msg) => Status::not_found(msg),
        DomainError::AccessNotFound => Status::not_found("resource not found"),
        DomainError::ConversationNotFound => Status::not_found("conversation not found"),
        DomainError::Conflict(msg) => Status::aborted(msg),
        DomainError::AccessConflict => Status::aborted("revision conflict"),
        DomainError::RateLimited(msg) => Status::resource_exhausted(msg),
        DomainError::RelationTimeout => Status::unavailable(err.to_string()),
        DomainError::Unavailable(msg) => Status::unavailable(msg),
        DomainError::MemoryTaskObsolete => Status::failed_precondition("memory task obsolete"),
        DomainError::Internal(msg) => Status::internal(msg),
    }
}

// =============================================================================
// Timestamp / Struct / Value conversions
// =============================================================================

fn dt_to_ts(dt: DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: dt.timestamp(),
        nanos: dt.timestamp_subsec_nanos() as i32,
    }
}

fn opt_dt_to_ts(dt: Option<DateTime<Utc>>) -> Option<prost_types::Timestamp> {
    dt.map(dt_to_ts)
}

fn ts_to_dt(ts: Option<prost_types::Timestamp>) -> Option<DateTime<Utc>> {
    ts.and_then(|t| DateTime::from_timestamp(t.seconds, t.nanos.max(0) as u32))
}

fn json_to_prost_value(value: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match value {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items.iter().map(json_to_prost_value).collect(),
        }),
        Value::Object(map) => Kind::StructValue(json_map_to_struct(map)),
    };
    prost_types::Value { kind: Some(kind) }
}

fn json_map_to_struct(map: &Map<String, Value>) -> prost_types::Struct {
    let mut fields = BTreeMap::new();
    for (k, v) in map {
        fields.insert(k.clone(), json_to_prost_value(v));
    }
    prost_types::Struct { fields }
}

fn hashmap_to_struct(map: &HashMap<String, Value>) -> Option<prost_types::Struct> {
    if map.is_empty() {
        return None;
    }
    let mut fields = BTreeMap::new();
    for (k, v) in map {
        fields.insert(k.clone(), json_to_prost_value(v));
    }
    Some(prost_types::Struct { fields })
}

fn json_value_to_struct(value: &Value) -> Option<prost_types::Struct> {
    match value {
        Value::Object(map) if !map.is_empty() => Some(json_map_to_struct(map)),
        _ => None,
    }
}

fn prost_value_to_json(value: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match &value.kind {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(b)) => Value::Bool(*b),
        Some(Kind::NumberValue(n)) => {
            if n.fract() == 0.0 && *n >= i64::MIN as f64 && *n <= i64::MAX as f64 {
                Value::Number(Number::from(*n as i64))
            } else {
                Number::from_f64(*n)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        }
        Some(Kind::StringValue(s)) => Value::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            Value::Array(list.values.iter().map(prost_value_to_json).collect())
        }
        Some(Kind::StructValue(st)) => Value::Object(struct_to_json_map(st)),
    }
}

fn struct_to_json_map(st: &prost_types::Struct) -> Map<String, Value> {
    let mut map = Map::new();
    for (k, v) in &st.fields {
        map.insert(k.clone(), prost_value_to_json(v));
    }
    map
}

fn struct_to_hashmap(st: Option<&prost_types::Struct>) -> HashMap<String, Value> {
    let Some(st) = st else {
        return HashMap::new();
    };
    st.fields
        .iter()
        .map(|(k, v)| (k.clone(), prost_value_to_json(v)))
        .collect()
}

// =============================================================================
// Domain <-> Protobuf converters
// =============================================================================

fn parse_content_block_type(raw: &str) -> ContentBlockType {
    match raw.trim().to_ascii_lowercase().as_str() {
        "text" | "" => ContentBlockType::Text,
        "image" => ContentBlockType::Image,
        "audio" => ContentBlockType::Audio,
        "video" => ContentBlockType::Video,
        "file" => ContentBlockType::File,
        "tool_use" => ContentBlockType::ToolUse,
        "tool_result" => ContentBlockType::ToolResult,
        "json" => ContentBlockType::Json,
        _ => ContentBlockType::Unknown,
    }
}

fn content_block_from_pb(b: pb::ContentBlock) -> ContentBlock {
    ContentBlock {
        block_type: parse_content_block_type(&b.r#type),
        text: b.text,
        raw: b.raw,
        metadata: struct_to_hashmap(b.metadata.as_ref()),
        mime_type: b.mime_type,
        blob_id: b.blob_id,
        source_url: b.source_url,
        provider_file_id: b.provider_file_id,
        filename: b.filename,
        size_bytes: b.size_bytes,
        sha256: b.sha256,
        page_index: b.page_index,
        start_ms: b.start_ms,
        end_ms: b.end_ms,
        duration_ms: b.duration_ms,
    }
}

fn content_block_to_pb(b: &ContentBlock) -> pb::ContentBlock {
    pb::ContentBlock {
        r#type: b.block_type.as_str().to_string(),
        text: b.text.clone(),
        raw: b.raw.clone(),
        metadata: hashmap_to_struct(&b.metadata),
        mime_type: b.mime_type.clone(),
        blob_id: b.blob_id.clone(),
        source_url: b.source_url.clone(),
        provider_file_id: b.provider_file_id.clone(),
        filename: b.filename.clone(),
        size_bytes: b.size_bytes,
        sha256: b.sha256.clone(),
        page_index: b.page_index,
        start_ms: b.start_ms,
        end_ms: b.end_ms,
        duration_ms: b.duration_ms,
    }
}

fn message_from_pb(m: pb::UnifiedMessage) -> UnifiedMessage {
    UnifiedMessage {
        role: MessageRole::parse(&m.role),
        text: m.text,
        blocks: m.blocks.into_iter().map(content_block_from_pb).collect(),
        tool_calls: m
            .tool_calls
            .into_iter()
            .map(|c| ToolCall {
                id: c.id,
                name: c.name,
                arguments: c
                    .arguments
                    .as_ref()
                    .map(prost_value_to_json)
                    .unwrap_or(Value::Null),
            })
            .collect(),
        tool_results: m
            .tool_results
            .into_iter()
            .map(|r| ToolResult {
                tool_call_id: r.tool_call_id,
                name: r.name,
                output: r
                    .output
                    .as_ref()
                    .map(prost_value_to_json)
                    .unwrap_or(Value::Null),
            })
            .collect(),
        metadata: struct_to_hashmap(m.metadata.as_ref()),
        ..Default::default()
    }
}

fn message_to_pb(m: &UnifiedMessage) -> pb::UnifiedMessage {
    pb::UnifiedMessage {
        role: m.role.as_str().to_string(),
        text: m.text.clone(),
        blocks: m.blocks.iter().map(content_block_to_pb).collect(),
        tool_calls: m
            .tool_calls
            .iter()
            .map(|c| pb::ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments: if c.arguments.is_null() {
                    None
                } else {
                    Some(json_to_prost_value(&c.arguments))
                },
            })
            .collect(),
        tool_results: m
            .tool_results
            .iter()
            .map(|r| pb::ToolResult {
                tool_call_id: r.tool_call_id.clone(),
                name: r.name.clone(),
                output: if r.output.is_null() {
                    None
                } else {
                    Some(json_to_prost_value(&r.output))
                },
            })
            .collect(),
        metadata: hashmap_to_struct(&m.metadata),
    }
}

fn usage_to_pb(u: &UsageRecord) -> pb::UsageRecord {
    pb::UsageRecord {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        total_tokens: u.total_tokens,
        cached_input_tokens: u.cached_input_tokens,
        cache_creation_tokens: u.cache_creation_tokens,
    }
}

fn response_to_pb(r: &UnifiedResponse) -> pb::UnifiedResponse {
    pb::UnifiedResponse {
        response_id: r.response_id.clone(),
        protocol: r.protocol.as_str().to_string(),
        provider: r.provider.as_str().to_string(),
        model: r.model.clone(),
        message: Some(message_to_pb(&r.message)),
        usage: Some(usage_to_pb(&r.usage)),
        created_at: Some(dt_to_ts(r.created_at)),
        raw: hashmap_to_struct(&r.raw),
    }
}

fn source_ref_from_pb(r: pb::SourceRef) -> SourceRef {
    SourceRef {
        workspace_id: r.workspace_id,
        message_id: r.message_id,
        revision: r.revision,
        part_index: r.part_index,
        span: r.span.map(|s| SourceSpan {
            start: s.start,
            end: s.end,
        }),
    }
}

fn source_ref_to_pb(r: &SourceRef) -> pb::SourceRef {
    pb::SourceRef {
        workspace_id: r.workspace_id.clone(),
        message_id: r.message_id.clone(),
        revision: r.revision,
        part_index: r.part_index,
        span: r.span.as_ref().map(|s| pb::TextSpan {
            start: s.start,
            end: s.end,
        }),
    }
}

fn speaker_from_pb(s: pb::SourceSpeaker) -> SourceSpeaker {
    SourceSpeaker {
        external_id: s.external_id,
        actor_id: s.actor_id,
        display_name: s.display_name,
        kind: s.kind,
    }
}

fn speaker_to_pb(s: &SourceSpeaker) -> pb::SourceSpeaker {
    pb::SourceSpeaker {
        external_id: s.external_id.clone(),
        actor_id: s.actor_id.clone(),
        display_name: s.display_name.clone(),
        kind: s.kind.clone(),
    }
}

fn source_part_from_pb(p: pb::SourcePart) -> SourcePart {
    SourcePart {
        part_type: p.r#type,
        text: p.text,
        actor_id: p.actor_id,
        source: p.source.map(source_ref_from_pb),
        author: p.author.map(speaker_from_pb),
        media: p.media.map(content_block_from_pb),
    }
}

fn source_part_to_pb(p: &SourcePart) -> pb::SourcePart {
    pb::SourcePart {
        r#type: p.part_type.clone(),
        text: p.text.clone(),
        actor_id: p.actor_id.clone(),
        source: p.source.as_ref().map(source_ref_to_pb),
        author: p.author.as_ref().map(speaker_to_pb),
        media: p.media.as_ref().map(content_block_to_pb),
    }
}

fn source_record_to_pb(r: &SourceRecord) -> pb::SourceRecord {
    pb::SourceRecord {
        id: r.id.clone(),
        workspace_id: r.workspace_id.clone(),
        partition_id: r.partition_id.clone(),
        integration_id: r.integration_id.clone(),
        revision: r.revision,
        speaker_actor_id: r.speaker_actor_id.clone(),
        parts: r.parts.iter().map(source_part_to_pb).collect(),
        reply_to: r.reply_to.as_ref().map(source_ref_to_pb),
        occurred_at: r.occurred_at.to_rfc3339(),
    }
}

fn evidence_to_pb(e: &MemoryEvidence) -> pb::MemoryEvidence {
    pb::MemoryEvidence {
        id: e.id.clone(),
        generation_id: e.generation_id.clone(),
        user_id: e.user_id.clone(),
        node_id: e.node_id.clone(),
        conversation_id: e.conversation_id.clone(),
        sequence_num: e.sequence_num,
        part_id: e.part_id.clone(),
        artifact_id: e.artifact_id.clone(),
        page_index: e.page_index,
        start_ms: e.start_ms,
        end_ms: e.end_ms,
        evidence_kind: e.evidence_kind.clone(),
        excerpt_text: e.excerpt_text.clone(),
        weight: e.weight,
        metadata: hashmap_to_struct(&e.metadata),
        created_at: Some(dt_to_ts(e.created_at)),
    }
}

fn lineage_to_pb(l: &FactLineage) -> pb::FactLineage {
    pb::FactLineage {
        fact_key: l.fact_key.clone(),
        lineage_group_id: l.lineage_group_id.clone(),
        revision_seq: l.revision_seq,
        generation_id: l.generation_id.clone(),
        lineage_path: l.lineage_path.clone(),
        superseded_alias_node_ids: l.superseded_alias_node_ids.clone(),
        revision_depth: l.revision_depth,
        current_head_id: l.current_head_id.clone(),
    }
}

fn related_to_pb(r: &RelatedMemory) -> pb::RelatedMemory {
    pb::RelatedMemory {
        node_id: r.node_id.clone(),
        document_id: r.document_id.clone(),
        document_type: r.document_type.clone(),
        relation_type: r.relation_type.clone(),
        weight: r.weight,
    }
}

fn memory_doc_to_pb(d: &MemoryDocument) -> pb::MemoryDocument {
    pb::MemoryDocument {
        id: d.id.clone(),
        node_id: d.node_id.clone(),
        generation_id: d.generation_id.clone(),
        user_id: d.user_id.clone(),
        conversation_id: d.conversation_id.clone(),
        r#type: d.memory_type.as_str().to_string(),
        content: d.content.clone(),
        score: d.score,
        effective_score: d.effective_score,
        importance: d.importance,
        decay_factor: d.decay_factor,
        activity_at: opt_dt_to_ts(d.activity_at),
        time_tier: d.time_tier.as_str().to_string(),
        metadata: hashmap_to_struct(&d.metadata),
        related: d.related.iter().map(related_to_pb).collect(),
        created_at: Some(dt_to_ts(d.created_at)),
        updated_at: Some(dt_to_ts(d.updated_at)),
        lineage: d.lineage.as_ref().map(lineage_to_pb),
        workspace_id: d.workspace_id.clone(),
        partition_id: d.partition_id.clone(),
        subject_actor_ids: d.subject_actor_ids.clone(),
        source_refs: d.source_refs.iter().map(source_ref_to_pb).collect(),
        revision: d.revision,
        status: d.status.clone(),
        kind: d.kind.clone(),
        visibility: d.visibility.clone(),
        valid_from: opt_dt_to_ts(d.valid_from),
        valid_to: opt_dt_to_ts(d.valid_to),
        evidences: d.evidences.iter().map(evidence_to_pb).collect(),
    }
}

fn recall_trace_to_pb(t: &RecallTrace) -> pb::RecallTrace {
    pb::RecallTrace {
        watermarks: t
            .watermarks
            .iter()
            .map(|w: &StreamWatermark| pb::StreamWatermark {
                stream_id: w.stream_id.clone(),
                partition_id: w.partition_id.clone(),
                generation_id: w.generation_id.clone(),
                accepted: w.accepted,
                indexed: w.indexed,
            })
            .collect(),
        watermarks_partial: t.watermarks_partial,
        provider_calls: t
            .provider_calls
            .iter()
            .map(|c: &RecallProviderCall| pb::RecallProviderCall {
                call_id: c.call_id.clone(),
                role: c.role.clone(),
                provider_request_id: c.provider_request_id.clone(),
                status: c.status.clone(),
            })
            .collect(),
        query_id: t.query_id.clone(),
        provider_request_id: t.provider_request_id.clone(),
        latency_ms: t.latency_ms,
        returned_count: t.returned_count,
        eligible_count: t.eligible_count,
        score_definition: t.score_definition.clone(),
        failure_code: t.failure_code.clone(),
        degraded: t.degraded,
    }
}

fn entity_recall_to_pb(e: &EntityRecallDiagnostics) -> pb::EntityRecallDiagnostics {
    pb::EntityRecallDiagnostics {
        status: e.status.clone(),
        cache_hit: e.cache_hit,
        query_entities: e.query_entities,
        matched_nodes: e.matched_nodes,
        latency_ms: e.latency_ms,
    }
}

fn search_result_to_pb(res: &SearchResult) -> pb::SearchResponse {
    pb::SearchResponse {
        memories: res.memories.iter().map(memory_doc_to_pb).collect(),
        total: res.total as i32,
        query_embedding_tokens: res.query_embedding_tokens,
        trace: res
            .trace
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok())
            .as_ref()
            .and_then(json_value_to_struct),
        rerank: res
            .rerank
            .as_ref()
            .and_then(|r| serde_json::to_value(r).ok())
            .as_ref()
            .and_then(json_value_to_struct),
        recall_trace: res.recall_trace.as_ref().map(recall_trace_to_pb),
        entity_recall: res.entity_recall.as_ref().map(entity_recall_to_pb),
    }
}

fn key_memory_to_pb(k: &KeyMemory) -> pb::KeyMemory {
    pb::KeyMemory {
        id: k.id.clone(),
        user_id: k.user_id.clone(),
        key: k.key.clone(),
        value: k.value.clone(),
        category: k.category.clone(),
        source: k.source.clone(),
        review_status: k.review_status.clone(),
        last_confirmed_at: opt_dt_to_ts(k.last_confirmed_at),
        importance: k.importance,
        decay_factor: k.decay_factor,
        activity_at: opt_dt_to_ts(k.activity_at),
        time_tier: k.time_tier.as_str().to_string(),
        effective_score: k.effective_score,
        metadata: hashmap_to_struct(&k.metadata),
        created_at: Some(dt_to_ts(k.created_at)),
        updated_at: Some(dt_to_ts(k.updated_at)),
    }
}

fn conversation_list_item_to_pb(item: &ConversationListItem) -> pb::ConversationListItem {
    pb::ConversationListItem {
        conversation_id: item.conversation_id.clone(),
        user_id: item.user_id.clone(),
        provider: item.provider.as_str().to_string(),
        protocol: item.protocol.as_str().to_string(),
        mode: item.mode.as_str().to_string(),
        finalize_status: item.finalize_status.clone(),
        summary_status: item.summary_status.clone(),
        analysis_status: item.analysis_status.clone(),
        message_count: item.message_count,
        total_tokens: item.total_tokens,
        updated_at: Some(dt_to_ts(item.updated_at)),
        metadata: hashmap_to_struct(&item.metadata),
    }
}

fn segment_to_pb(s: &ConversationSegment) -> pb::ConversationSegment {
    pb::ConversationSegment {
        id: s.id.clone(),
        generation_id: s.generation_id.clone(),
        user_id: s.user_id.clone(),
        conversation_id: s.conversation_id.clone(),
        segment_index: s.segment_index,
        start_sequence: s.start_sequence,
        end_sequence: s.end_sequence,
        message_count: s.message_count,
        overlap_from_sequence: s.overlap_from_sequence,
        overlap_message_count: s.overlap_message_count,
        content: s.content.clone(),
        content_hash: s.content_hash.clone(),
        metadata: hashmap_to_struct(&s.metadata),
        created_at: Some(dt_to_ts(s.created_at)),
        updated_at: Some(dt_to_ts(s.updated_at)),
    }
}

fn conversation_record_to_pb(r: &ConversationRecord) -> pb::ConversationRecord {
    pb::ConversationRecord {
        conversation_id: r.conversation_id.clone(),
        user_id: r.user_id.clone(),
        request_format: r.request_format.as_str().to_string(),
        provider: r.provider.as_str().to_string(),
        mode: r.mode.as_str().to_string(),
        finalize_status: r.finalize_status.clone(),
        summary_status: r.summary_status.clone(),
        analysis_status: r.analysis_status.clone(),
        messages: r.messages.iter().map(message_to_pb).collect(),
        segments: r.segments.iter().map(segment_to_pb).collect(),
        response: r.response.as_ref().map(response_to_pb),
        usage: Some(usage_to_pb(&r.usage)),
        metadata: hashmap_to_struct(&r.metadata),
        created_at: Some(dt_to_ts(r.created_at)),
        updated_at: Some(dt_to_ts(r.updated_at)),
    }
}

fn receipt_to_pb(r: &IngestionReceipt) -> pb::IngestionReceipt {
    pb::IngestionReceipt {
        id: r.id.clone(),
        workspace_id: r.workspace_id.clone(),
        stream_id: r.stream_id.clone(),
        partition_id: r.partition_id.clone(),
        generation_id: r.generation_id.clone(),
        accepted_sequence: r.accepted_sequence,
        indexed_sequence: r.indexed_sequence,
        status: r.status.clone(),
        stage: r.stage.clone(),
        failure_code: r.failure_code.clone(),
        retry_count: r.retry_count,
        next_retry_at: r.next_retry_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
        dead_letter: r.dead_letter,
        events: r
            .events
            .iter()
            .map(|e: &EventAcceptance| pb::EventAcceptance {
                conversation_id: e.conversation_id.clone(),
                event_id: e.event_id.clone(),
                message_id: e.message_id.clone(),
                status: e.status.clone(),
                sequence: e.sequence,
            })
            .collect(),
    }
}

fn window_to_pb(w: &ConversationWindow) -> pb::ConversationWindow {
    pb::ConversationWindow {
        id: w.id.clone(),
        workspace_id: w.workspace_id.clone(),
        partition_id: w.partition_id.clone(),
        stream_id: w.stream_id.clone(),
        revision: w.revision,
        status: w.status.clone(),
    }
}

fn candidate_to_pb(c: &MemoryCandidate) -> pb::MemoryCandidate {
    pb::MemoryCandidate {
        id: c.id.clone(),
        workspace_id: c.workspace_id.clone(),
        partition_id: c.partition_id.clone(),
        agent_id: c.agent_id.clone(),
        kind: c.kind.clone(),
        content: c.content.clone(),
        subject_actor_ids: c.subject_actor_ids.clone(),
        source_refs: c.source_refs.iter().map(source_ref_to_pb).collect(),
        origin: c.origin.clone(),
        status: c.status.clone(),
        revision: c.revision,
        target_node_id: c.target_node_id.clone(),
        target_revision: c.target_revision,
        result_node_id: c.result_node_id.clone(),
        created_at: c.created_at.to_rfc3339(),
        updated_at: c.updated_at.to_rfc3339(),
    }
}

fn candidate_input_from_pb(input: pb::CandidateInput) -> CandidateInput {
    CandidateInput {
        kind: input.kind,
        content: input.content,
        partition_id: input.partition_id,
        subject_actor_ids: input.subject_actor_ids,
        source_refs: input
            .source_refs
            .into_iter()
            .map(source_ref_from_pb)
            .collect(),
        target_node_id: input.target_node_id,
        target_revision: input.target_revision,
    }
}

fn forget_selector_from_pb(s: pb::ForgetSelector) -> ForgetSelector {
    ForgetSelector {
        partition_id: s.partition_id,
        source_refs: s.source_refs.into_iter().map(source_ref_from_pb).collect(),
        node_ids: s.node_ids,
        actor_id: s.actor_id,
        workspace: s.workspace,
    }
}

fn operation_to_pb(o: &MemoryOperation) -> pb::MemoryOperation {
    pb::MemoryOperation {
        id: o.id.clone(),
        workspace_id: o.workspace_id.clone(),
        partition_id: o.partition_id.clone(),
        kind: o.kind.clone(),
        status: o.status.clone(),
        revision: o.revision,
        read_blocked: o.read_blocked,
        online_cleaned: o.online_cleaned,
        journal_persisted: o.journal_persisted,
        backup_status: o.backup_status.clone(),
        failure_code: o.failure_code.clone(),
        result: o.result.as_ref().and_then(json_value_to_struct),
        expires_at: o.expires_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
        created_at: o.created_at.to_rfc3339(),
        updated_at: o.updated_at.to_rfc3339(),
    }
}

fn runtime_to_pb(r: &MemoryRuntime) -> pb::MemoryRuntime {
    pb::MemoryRuntime {
        ai_backend: r.ai_backend.clone(),
        role_aliases: r.role_aliases.clone(),
        embedding: Some(pb::EmbeddingIdentity {
            model_version: r.embedding.model_version.clone(),
            dimensions: r.embedding.dimensions,
            fingerprint: r.embedding.fingerprint.clone(),
        }),
        usage_authority: r.usage_authority.clone(),
        processing: Some(pb::ProcessingPolicy {
            strategy: r.processing.strategy.clone(),
            model: r.processing.model.clone(),
            revision: r.processing.revision.clone(),
            splitter: r.processing.splitter.clone(),
            threshold: r.processing.threshold,
            audit_rate: r.processing.audit_rate,
            max_semantic_bytes: r.processing.max_semantic_bytes,
            identity: r.processing.identity.clone(),
            entity_recall_timeout_ms: r.processing.entity_recall_timeout_ms,
        }),
    }
}

fn capabilities_to_pb(c: &MemoryCapabilities) -> pb::MemoryCapabilities {
    pb::MemoryCapabilities {
        contract_version: c.contract_version.clone(),
        server_version: c.server_version.clone(),
        status: c.status.clone(),
        access: c.access.as_ref().and_then(json_value_to_struct),
        capabilities: c.capabilities.clone(),
        limitations: c.limitations.clone(),
        runtime: Some(runtime_to_pb(&c.runtime)),
    }
}

fn ai_call_to_pb(c: &AICall) -> pb::AiCall {
    pb::AiCall {
        id: c.id.clone(),
        workspace_id: c.workspace_id.clone(),
        partition_id: c.partition_id.clone(),
        partition_ids: c.partition_ids.clone(),
        role: c.role.clone(),
        model_alias: c.model_alias.clone(),
        model_version: c.model_version.clone(),
        trace_id: c.trace_id.clone(),
        job_id: c.job_id.clone(),
        attempt: c.attempt,
        provider_request_id: c.provider_request_id.clone(),
        broker_usage_id: c.broker_usage_id.clone(),
        status: c.status.clone(),
        input_tokens: c.input_tokens,
        output_tokens: c.output_tokens,
        reported_cost: c.reported_cost.clone(),
        currency: c.currency.clone(),
        usage_authority: c.usage_authority.clone(),
        failure_code: c.failure_code.clone(),
        created_at: c.created_at.to_rfc3339(),
        updated_at: c.updated_at.to_rfc3339(),
        stage: c.stage.clone(),
        strategy: c.strategy.clone(),
        duration_ms: c.duration_ms,
        usage_known: c.usage_known,
        cached_input_tokens: c.cached_input_tokens,
        cache_creation_tokens: c.cache_creation_tokens,
    }
}

fn workspace_to_pb(w: &Workspace) -> pb::WorkspaceConfig {
    pb::WorkspaceConfig {
        id: w.id.clone(),
        user_id: w.user_id.clone(),
        name: w.name.clone(),
        kind: w.kind.clone(),
        status: w.status.clone(),
        policy_version: w.policy_version,
        capabilities: w.capabilities.clone(),
        created_at: w.created_at.to_rfc3339(),
        updated_at: w.updated_at.to_rfc3339(),
    }
}

fn integration_to_pb(i: &Integration) -> pb::IntegrationConfig {
    pb::IntegrationConfig {
        id: i.id.clone(),
        user_id: i.user_id.clone(),
        workspace_id: i.workspace_id.clone(),
        name: i.name.clone(),
        kind: i.kind.clone(),
        external_space_id: i.external_space_id.clone(),
        agent_id: i.agent_id.clone(),
        allowed_event_types: i.allowed_event_types.clone(),
        revision: i.revision,
    }
}

fn partition_to_pb(p: &Partition) -> pb::PartitionConfig {
    pb::PartitionConfig {
        id: p.id.clone(),
        user_id: p.user_id.clone(),
        workspace_id: p.workspace_id.clone(),
        agent_id: p.agent_id.clone(),
        audience_actor_ids: p.audience_actor_ids.clone(),
        revision: p.revision,
    }
}

fn grant_to_pb(g: &WorkspaceGrant) -> pb::WorkspaceGrant {
    pb::WorkspaceGrant {
        user_id: g.user_id.clone(),
        workspace_id: g.workspace_id.clone(),
        agent_id: g.agent_id.clone(),
        capabilities: g.capabilities.clone(),
        revision: g.revision,
    }
}

fn generation_to_pb(g: &MemoryGeneration) -> pb::MemoryGeneration {
    pb::MemoryGeneration {
        generation_id: g.generation_id.clone(),
        user_id: g.user_id.clone(),
        workspace_id: g.workspace_id.clone(),
        status: g.status.clone(),
        scope: g.scope.clone(),
        conversation_id: g.conversation_id.clone(),
        is_active: g.is_active,
        structure_version: g.structure_version,
        embedding_version: g.embedding_version,
        embedding_model: g.embedding_model.clone(),
        activate_on_success: g.activate_on_success,
        source_count: g.source_count,
        processed_count: g.processed_count,
        embedding_count: g.embedding_count,
        failure_count: g.failure_count,
        last_error: g.last_error.clone(),
        metadata: hashmap_to_struct(&g.metadata),
        created_at: g.created_at.to_rfc3339(),
        updated_at: g.updated_at.to_rfc3339(),
        activated_at: g.activated_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
    }
}

fn publication_to_pb(p: &MemoryPublication) -> pb::MemoryPublication {
    pb::MemoryPublication {
        id: p.id.clone(),
        source_workspace_id: p.source_workspace_id.clone(),
        source_node_id: p.source_node_id.clone(),
        source_revision: p.source_revision,
        target_workspace_id: p.target_workspace_id.clone(),
        target_partition_id: p.target_partition_id.clone(),
        target_node_id: p.target_node_id.clone(),
        status: p.status.clone(),
        revision: p.revision,
        operation_id: p.operation_id.clone(),
    }
}

fn control_overview_to_pb(o: &MemoryControlOverview) -> pb::MemoryControlOverview {
    pb::MemoryControlOverview {
        actors: o
            .actors
            .iter()
            .map(|a: &WorkspaceActor| pb::WorkspaceActor {
                actor_id: a.actor_id.clone(),
                display_name: a.display_name.clone(),
                kind: a.kind.clone(),
                revision: a.revision,
            })
            .collect(),
        sources: o
            .sources
            .iter()
            .map(|s: &SourceSummary| pb::SourceSummary {
                id: s.id.clone(),
                revision: s.revision,
                speaker_actor_id: s.speaker_actor_id.clone(),
                status: s.status.clone(),
            })
            .collect(),
        receipts: o.receipts.iter().map(receipt_to_pb).collect(),
        jobs: o
            .jobs
            .iter()
            .map(|j: &MemoryJob| pb::MemoryJob {
                id: j.id.clone(),
                queue: j.queue.clone(),
                operation_id: j.operation_id.clone(),
                user_id: j.user_id.clone(),
                workspace_id: j.workspace_id.clone(),
                partition_id: j.partition_id.clone(),
                conversation_id: j.conversation_id.clone(),
                task_type: j.task_type.clone(),
                status: j.status.clone(),
                attempt: j.attempt,
                failure_code: j.failure_code.clone(),
                next_retry_at: j.next_retry_at.map(|t| t.to_rfc3339()).unwrap_or_default(),
                generation_id: j.generation_id.clone(),
            })
            .collect(),
        operations: o.operations.iter().map(operation_to_pb).collect(),
        limit: o.limit,
        next_cursor: o.next_cursor.clone(),
    }
}

async fn execute_usage_query(
    state: &AppState,
    access: &AccessContext,
    req: pb::AiUsageRequest,
) -> Result<pb::AiUsageResponse, Status> {
    let since = parse_optional_rfc3339(&req.since)
        .map_err(|_| Status::invalid_argument("invalid since timestamp"))?;
    let until = parse_optional_rfc3339(&req.until)
        .map_err(|_| Status::invalid_argument("invalid until timestamp"))?;
    let query = AIUsageQuery {
        workspace_id: access.effective_workspace(),
        partition_id: access.partition_id.clone(),
        since,
        until,
        stage: req.stage.trim().to_string(),
        strategy: req.strategy.trim().to_string(),
        status: req.status.trim().to_string(),
        model: req.model.trim().to_string(),
    };
    let limit = if req.limit > 0 {
        req.limit as usize
    } else {
        100
    };
    let items = state
        .services
        .ai_usage
        .list(access, query.clone(), req.after.trim(), limit)
        .await
        .map_err(map_domain_status)?;
    let report = if req.include_report {
        let rep = state
            .services
            .ai_usage
            .report(access, query)
            .await
            .map_err(map_domain_status)?;
        serde_json::to_value(rep)
            .ok()
            .as_ref()
            .and_then(json_value_to_struct)
    } else {
        None
    };
    Ok(pb::AiUsageResponse {
        items: items.iter().map(ai_call_to_pb).collect(),
        usage_authority: "per_call".into(),
        additional_charge: false,
        report,
    })
}

async fn filter_candidates(
    state: &AppState,
    access: &AccessContext,
    id: &str,
    after: &str,
) -> Result<Vec<MemoryCandidate>, Status> {
    let mut items = state
        .services
        .lifecycle
        .list_candidates(access, None, 200)
        .await
        .map_err(map_domain_status)?;
    if !id.trim().is_empty() {
        items.retain(|c| c.id == id.trim());
        if items.is_empty() {
            return Err(Status::not_found("candidate not found"));
        }
        return Ok(items);
    }
    if !after.trim().is_empty()
        && let Some(pos) = items.iter().position(|c| c.id == after.trim())
    {
        items = items.into_iter().skip(pos + 1).collect();
    }
    Ok(items)
}

// =============================================================================
// 1. HealthService
// =============================================================================

#[derive(Clone)]
pub struct HealthGrpc {
    state: Arc<AppState>,
}

impl HealthGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl HealthService for HealthGrpc {
    async fn get_status(
        &self,
        _request: Request<()>,
    ) -> Result<Response<pb::HealthStatusResponse>, Status> {
        let (all_ok, components) = self.state.health.evaluate().await;
        Ok(Response::new(pb::HealthStatusResponse {
            status: if all_ok { "ready" } else { "degraded" }.to_string(),
            version: self.state.config.version.clone(),
            mode: "gateway".to_string(),
            components: components
                .into_iter()
                .map(|c| pb::HealthComponent {
                    name: c.name,
                    status: c.status,
                    error: c.error,
                })
                .collect(),
        }))
    }
}

// =============================================================================
// 2. GatewayService
// =============================================================================

#[derive(Clone)]
pub struct GatewayGrpc {
    state: Arc<AppState>,
}

impl GatewayGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl GatewayService for GatewayGrpc {
    async fn list_models(
        &self,
        request: Request<()>,
    ) -> Result<Response<pb::ListModelsResponse>, Status> {
        let _access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.GatewayService/ListModels",
            CAPABILITY_GATEWAY,
            false,
        )
        .await?;

        let items = self
            .state
            .models
            .list()
            .into_iter()
            .map(|m| pb::ModelCapability {
                id: m.id,
                provider: m.provider.as_str().to_string(),
                role: m.role,
                supports_tools: m.supports_tools,
                supports_stream: m.supports_stream,
                input_modalities: m.input_modalities,
            })
            .collect();
        Ok(Response::new(pb::ListModelsResponse { items }))
    }

    async fn complete(
        &self,
        request: Request<pb::CompleteRequest>,
    ) -> Result<Response<pb::CompleteResponse>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.GatewayService/Complete",
            CAPABILITY_GATEWAY,
            true,
        )
        .await?;

        let pb_req = request
            .into_inner()
            .request
            .ok_or_else(|| Status::invalid_argument("request is required"))?;

        let protocol = Protocol::parse(&pb_req.protocol).unwrap_or(Protocol::OpenAIChat);
        let provider = Provider::parse(&pb_req.provider).unwrap_or(Provider::OpenAICompatible);
        let mode = if pb_req.mode.trim().is_empty() {
            Mode::Transparent
        } else {
            Mode::parse(&pb_req.mode)
        };

        let mut unified = UnifiedRequest {
            request_id: if pb_req.request_id.trim().is_empty() {
                Uuid::new_v4().to_string()
            } else {
                pb_req.request_id
            },
            user_id: access.user_id.clone(),
            workspace_id: access.effective_workspace(),
            agent_id: access.agent_id.clone(),
            conversation_id: pb_req.conversation_id,
            session_id: pb_req.session_id,
            protocol,
            provider,
            mode,
            model: pb_req.model,
            stream: false,
            end_conversation: pb_req.end_conversation,
            inject_context: pb_req.inject_context,
            inject_tools: pb_req.inject_tools,
            tool_write_enabled: pb_req.tool_write_enabled,
            max_injection_tokens: pb_req.max_injection_tokens,
            memory_persist: pb_req.memory_persist,
            source_retain: pb_req.source_retain,
            messages: pb_req.messages.into_iter().map(message_from_pb).collect(),
            tools: pb_req
                .tools
                .into_iter()
                .map(|t| ToolDefinition {
                    name: t.name,
                    description: t.description,
                    input_schema: struct_to_hashmap(t.input_schema.as_ref()),
                    read_only: t.read_only,
                })
                .collect(),
            provider_metadata: struct_to_hashmap(pb_req.provider_metadata.as_ref()),
            request_metadata: struct_to_hashmap(pb_req.request_metadata.as_ref()),
            received_at: ts_to_dt(pb_req.received_at).unwrap_or_else(Utc::now),
            ..Default::default()
        };

        if let Ok(resolved) = self
            .state
            .services
            .gateway
            .resolve_request_defaults(Some(&access), unified.clone())
            .await
        {
            unified = resolved;
        }

        let (resp, injection) = self
            .state
            .services
            .gateway
            .proxy(Some(&access), unified)
            .await
            .map_err(map_domain_status)?;

        Ok(Response::new(pb::CompleteResponse {
            response: Some(response_to_pb(&resp)),
            injection: Some(pb::InjectionResult {
                query: injection.query,
                search: Some(search_result_to_pb(&injection.search)),
            }),
        }))
    }
}

// =============================================================================
// 3. MemoryService
// =============================================================================

#[derive(Clone)]
pub struct MemoryGrpc {
    state: Arc<AppState>,
}

impl MemoryGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl MemoryService for MemoryGrpc {
    async fn search(
        &self,
        request: Request<pb::SearchRequest>,
    ) -> Result<Response<pb::SearchResponse>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryService/Search",
            CAPABILITY_MEMORY_READ,
            true,
        )
        .await?;

        let req = request.into_inner();
        let mut memory_types = Vec::with_capacity(req.memory_types.len());
        for raw in &req.memory_types {
            let mt = MemoryType::parse(raw)
                .ok_or_else(|| Status::invalid_argument(format!("invalid memory_type: {raw}")))?;
            memory_types.push(mt);
        }
        let mut time_tiers = Vec::with_capacity(req.time_tiers.len());
        for raw in &req.time_tiers {
            let tt = TimeTier::parse(raw)
                .ok_or_else(|| Status::invalid_argument(format!("invalid time_tier: {raw}")))?;
            time_tiers.push(tt);
        }
        if !req.relation_mode.trim().is_empty() {
            validate_relation_mode(&req.relation_mode).map_err(map_domain_status)?;
        }

        let result = self
            .state
            .services
            .memory
            .search_authorized(
                &access,
                SearchInput {
                    user_id: access.user_id.clone(),
                    workspace_id: access.effective_workspace(),
                    generation_id: req.generation_id,
                    query: req.query,
                    query_id: String::new(),
                    top_n: if req.top_n > 0 {
                        req.top_n as usize
                    } else {
                        10
                    },
                    include_conversation: req.include_conversation,
                    include_segments: req.include_segments,
                    memory_types,
                    time_tiers,
                    date_from: ts_to_dt(req.date_from),
                    date_to: ts_to_dt(req.date_to),
                    min_score: req.min_score,
                    as_of: ts_to_dt(req.as_of),
                    known_at: ts_to_dt(req.known_at),
                    relation_mode: req.relation_mode,
                    entity_scope: req.entity_scope,
                    subject_actor_ids: req.subject_actor_ids,
                    categories: req.categories,
                    topics: req.topics,
                },
            )
            .await
            .map_err(map_domain_status)?;

        Ok(Response::new(search_result_to_pb(&result)))
    }

    async fn list_key_memories(
        &self,
        request: Request<pb::ListKeyMemoriesRequest>,
    ) -> Result<Response<pb::ListKeyMemoriesResponse>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryService/ListKeyMemories",
            CAPABILITY_MEMORY_READ,
            true,
        )
        .await?;

        let req = request.into_inner();
        let mut time_tiers = Vec::with_capacity(req.time_tiers.len());
        for raw in &req.time_tiers {
            let tt = TimeTier::parse(raw)
                .ok_or_else(|| Status::invalid_argument(format!("invalid time_tier: {raw}")))?;
            time_tiers.push(tt);
        }
        let limit = if req.top_k > 0 {
            req.top_k as usize
        } else {
            100
        };
        let mut items = if !req.query.trim().is_empty() {
            self.state
                .services
                .memory
                .search_key_memories(KeyMemoryQuery {
                    user_id: access.user_id.clone(),
                    workspace_id: access.effective_workspace(),
                    partition_id: access.partition_id.clone(),
                    query: req.query,
                    category: String::new(),
                    limit,
                })
                .await
                .map_err(map_domain_status)?
        } else {
            self.state
                .services
                .memory
                .list_key_memories(&access.user_id, &access.effective_workspace(), limit)
                .await
                .map_err(map_domain_status)?
        };
        filter_key_memories(
            &mut items,
            ts_to_dt(req.date_from),
            ts_to_dt(req.date_to),
            &time_tiers,
        );
        Ok(Response::new(pb::ListKeyMemoriesResponse {
            items: items.iter().map(key_memory_to_pb).collect(),
        }))
    }

    async fn upsert_key_memory(
        &self,
        request: Request<pb::UpsertKeyMemoryRequest>,
    ) -> Result<Response<pb::KeyMemory>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryService/UpsertKeyMemory",
            CAPABILITY_MEMORY_EDIT,
            true,
        )
        .await?;

        let req = request.into_inner();
        let key = req.key.trim().to_string();
        if key.is_empty() {
            return Err(Status::invalid_argument("key is required"));
        }
        let ws = access.effective_workspace();
        let now = Utc::now();
        let existing = self
            .state
            .services
            .memory
            .get_key_memory(&access.user_id, &ws, &key)
            .await
            .map_err(map_domain_status)?;
        let km = KeyMemory {
            id: existing
                .as_ref()
                .map(|e| e.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            node_id: existing
                .as_ref()
                .map(|e| e.node_id.clone())
                .unwrap_or_default(),
            user_id: access.user_id.clone(),
            workspace_id: ws,
            key: key.clone(),
            value: req.value,
            category: if req.category.trim().is_empty() {
                existing
                    .as_ref()
                    .map(|e| e.category.clone())
                    .unwrap_or_else(|| "general".into())
            } else {
                req.category
            },
            source: if req.source.trim().is_empty() {
                "grpc".into()
            } else {
                req.source
            },
            review_status: if req.review_status.trim().is_empty() {
                "confirmed".into()
            } else {
                req.review_status
            },
            last_confirmed_at: ts_to_dt(req.last_confirmed_at).or(Some(now)),
            importance: existing.as_ref().map(|e| e.importance).unwrap_or(1.0),
            decay_factor: existing.as_ref().map(|e| e.decay_factor).unwrap_or(1.0),
            activity_at: Some(now),
            time_tier: TimeTier::Active,
            effective_score: 1.0,
            metadata: struct_to_hashmap(req.metadata.as_ref()),
            created_at: existing.as_ref().map(|e| e.created_at).unwrap_or(now),
            updated_at: now,
        };
        let saved = self
            .state
            .services
            .memory
            .upsert_key_memory(km)
            .await
            .map_err(map_domain_status)?;
        let mut audit_payload = HashMap::new();
        audit_payload.insert("transport".into(), Value::String("grpc".into()));
        audit_payload.insert("user_id".into(), Value::String(access.user_id));
        record_admin_audit(
            &self.state,
            "memory.key.upsert",
            "key_memory",
            &saved.key,
            audit_payload,
        )
        .await;
        Ok(Response::new(key_memory_to_pb(&saved)))
    }

    async fn delete_key_memory(
        &self,
        request: Request<pb::DeleteKeyMemoryRequest>,
    ) -> Result<Response<pb::DeleteKeyMemoryResponse>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryService/DeleteKeyMemory",
            CAPABILITY_MEMORY_EDIT,
            true,
        )
        .await?;

        let key = request.into_inner().key.trim().to_string();
        if key.is_empty() {
            return Err(Status::invalid_argument("key is required"));
        }
        self.state
            .services
            .memory
            .delete_key_memory(&access.user_id, &access.effective_workspace(), &key)
            .await
            .map_err(map_domain_status)?;
        let mut audit_payload = HashMap::new();
        audit_payload.insert("transport".into(), Value::String("grpc".into()));
        audit_payload.insert("user_id".into(), Value::String(access.user_id));
        record_admin_audit(
            &self.state,
            "memory.key.delete",
            "key_memory",
            &key,
            audit_payload,
        )
        .await;
        Ok(Response::new(pb::DeleteKeyMemoryResponse { deleted: true }))
    }
}

// =============================================================================
// 4. AdminService
// =============================================================================

#[derive(Clone)]
pub struct AdminGrpc {
    state: Arc<AppState>,
}

impl AdminGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl AdminService for AdminGrpc {
    async fn overview(
        &self,
        request: Request<pb::OverviewRequest>,
    ) -> Result<Response<pb::OverviewResponse>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let workspace_id = personal_workspace_id(&user_id);
        let overview = self
            .state
            .services
            .admin
            .overview(&user_id, &workspace_id)
            .await
            .map_err(map_domain_status)?;
        let value = serde_json::to_value(&overview).unwrap_or_default();
        Ok(Response::new(pb::OverviewResponse {
            overview: json_value_to_struct(&value),
        }))
    }

    async fn list_conversations(
        &self,
        request: Request<pb::ListConversationsRequest>,
    ) -> Result<Response<pb::ListConversationsResponse>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let limit = if req.limit > 0 {
            req.limit as usize
        } else {
            50
        };
        let items = self
            .state
            .services
            .admin
            .list_conversations(&user_id, &personal_workspace_id(&user_id), limit)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::ListConversationsResponse {
            items: items.iter().map(conversation_list_item_to_pb).collect(),
        }))
    }

    async fn get_conversation(
        &self,
        request: Request<pb::GetConversationRequest>,
    ) -> Result<Response<pb::ConversationRecord>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let conv = self
            .state
            .services
            .admin
            .get_conversation(&user_id, &req.conversation_id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(conversation_record_to_pb(&conv)))
    }

    async fn get_conversation_memory(
        &self,
        request: Request<pb::GetConversationMemoryRequest>,
    ) -> Result<Response<pb::ConversationMemoryResponse>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let workspace_id = personal_workspace_id(&user_id);
        let view = self
            .state
            .services
            .admin
            .get_conversation_memory(&user_id, &workspace_id, &req.conversation_id, true)
            .await
            .map_err(map_domain_status)?;
        let generation_id = if !req.generation_id.trim().is_empty() {
            req.generation_id
        } else {
            self.state
                .services
                .generations
                .ensure_active(&user_id, &workspace_id)
                .await
                .map(|g| g.generation_id)
                .unwrap_or_default()
        };
        Ok(Response::new(pb::ConversationMemoryResponse {
            conversation_id: view.conversation_id,
            generation_id,
            documents: view.documents.iter().map(memory_doc_to_pb).collect(),
            key_memories: view.key_memories.iter().map(key_memory_to_pb).collect(),
        }))
    }
}

// =============================================================================
// 5. MemoryDataService
// =============================================================================

#[derive(Clone)]
pub struct MemoryDataGrpc {
    state: Arc<AppState>,
}

impl MemoryDataGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl MemoryDataService for MemoryDataGrpc {
    async fn probe(
        &self,
        request: Request<()>,
    ) -> Result<Response<pb::MemoryCapabilities>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Probe",
            "",
            false,
        )
        .await?;
        let caps = self
            .state
            .services
            .lifecycle
            .probe(&access, &self.state.config.version);
        Ok(Response::new(capabilities_to_pb(&caps)))
    }

    async fn observe(
        &self,
        request: Request<pb::ObserveRequest>,
    ) -> Result<Response<pb::IngestionReceipt>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Observe",
            CAPABILITY_EVENTS_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        let pb_batch = req
            .batch
            .ok_or_else(|| Status::invalid_argument("batch is required"))?;
        let batch = IngestBatch {
            workspace_id: pb_batch.workspace_id,
            integration_id: pb_batch.integration_id,
            external_space_id: pb_batch.external_space_id,
            thread_id: pb_batch.thread_id,
            partition_id: pb_batch.partition_id,
            events: pb_batch
                .events
                .into_iter()
                .map(|e| SourceEvent {
                    event_id: e.event_id,
                    event_type: e.r#type,
                    source_message_id: e.source_message_id,
                    source_revision: e.source_revision,
                    speaker: e.speaker.map(speaker_from_pb),
                    parts: e.parts.into_iter().map(source_part_from_pb).collect(),
                    reply_to: e.reply_to.map(source_ref_from_pb),
                    occurred_at: e.occurred_at,
                    delivery_status: e.delivery_status,
                    delivery_receipt: e.delivery_receipt,
                })
                .collect(),
        };
        let receipt = self
            .state
            .services
            .ingestion
            .observe(&access, &req.idempotency_key, batch)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(receipt_to_pb(&receipt)))
    }

    async fn progress(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::IngestionReceipt>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Progress",
            CAPABILITY_EVENTS_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        let receipt = self
            .state
            .services
            .ingestion
            .get_receipt(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(receipt_to_pb(&receipt)))
    }

    async fn open_window(
        &self,
        request: Request<pb::OpenWindowRequest>,
    ) -> Result<Response<pb::ConversationWindow>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/OpenWindow",
            CAPABILITY_EVENTS_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        let pb_win = req
            .window
            .ok_or_else(|| Status::invalid_argument("window is required"))?;
        let win = self
            .state
            .services
            .ingestion
            .open_window(
                &access,
                WindowInput {
                    workspace_id: pb_win.workspace_id,
                    integration_id: pb_win.integration_id,
                    external_space_id: pb_win.external_space_id,
                    thread_id: pb_win.thread_id,
                    partition_id: pb_win.partition_id,
                },
            )
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(window_to_pb(&win)))
    }

    async fn get_window(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::ConversationWindow>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/GetWindow",
            CAPABILITY_EVENTS_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        let win = self
            .state
            .services
            .ingestion
            .get_window(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(window_to_pb(&win)))
    }

    async fn finalize(
        &self,
        request: Request<pb::FinalizeWindowRequest>,
    ) -> Result<Response<pb::ConversationWindow>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Finalize",
            CAPABILITY_EVENTS_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        self.state
            .services
            .finalize_window(&access, &req.id, req.expected_revision)
            .await
            .map_err(map_domain_status)?;
        let win = self
            .state
            .services
            .ingestion
            .get_window(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(window_to_pb(&win)))
    }

    async fn inspect(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::MemoryDocument>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Inspect",
            CAPABILITY_MEMORY_READ,
            true,
        )
        .await?;
        let req = request.into_inner();
        let doc = inspect_memory_record(&self.state, &access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(memory_doc_to_pb(&doc)))
    }

    async fn source(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::SourceRecord>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Source",
            CAPABILITY_SOURCES_READ,
            true,
        )
        .await?;
        let req = request.into_inner();
        let src = self
            .state
            .services
            .ingestion
            .get_source(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(source_record_to_pb(&src)))
    }

    async fn propose(
        &self,
        request: Request<pb::CandidateInput>,
    ) -> Result<Response<pb::MemoryCandidate>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Propose",
            CAPABILITY_CANDIDATES_WRITE,
            true,
        )
        .await?;
        let input = candidate_input_from_pb(request.into_inner());
        let cand = self
            .state
            .services
            .lifecycle
            .propose(&access, input)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(candidate_to_pb(&cand)))
    }

    async fn candidates(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::CandidateList>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Candidates",
            CAPABILITY_CANDIDATES_WRITE,
            true,
        )
        .await?;
        let req = request.into_inner();
        let items = filter_candidates(&self.state, &access, &req.id, &req.after).await?;
        Ok(Response::new(pb::CandidateList {
            items: items.iter().map(candidate_to_pb).collect(),
        }))
    }

    async fn retract(
        &self,
        request: Request<pb::ForgetRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Retract",
            CAPABILITY_SOURCES_RETRACT,
            true,
        )
        .await?;
        let req = request.into_inner();
        let selector = req
            .selector
            .map(forget_selector_from_pb)
            .unwrap_or_default();
        let op = self
            .state
            .services
            .lifecycle
            .retract(&access, selector, &req.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn forget(
        &self,
        request: Request<pb::ForgetRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Forget",
            CAPABILITY_MEMORY_FORGET,
            true,
        )
        .await?;
        let req = request.into_inner();
        let selector = req
            .selector
            .map(forget_selector_from_pb)
            .unwrap_or_default();
        let op = self
            .state
            .services
            .lifecycle
            .forget(&access, selector, &req.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn export(
        &self,
        request: Request<pb::ExportRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Export",
            CAPABILITY_MEMORY_EXPORT,
            true,
        )
        .await?;
        let req = request.into_inner();
        let op = self
            .state
            .services
            .lifecycle
            .export(&access, &req.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn operation(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Operation",
            "",
            true,
        )
        .await?;
        let req = request.into_inner();
        let op = self
            .state
            .services
            .lifecycle
            .get_operation(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn reconcile_usage(
        &self,
        request: Request<pb::RecordRequest>,
    ) -> Result<Response<pb::AiCall>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/ReconcileUsage",
            CAPABILITY_USAGE_READ,
            true,
        )
        .await?;
        let req = request.into_inner();
        let call = self
            .state
            .services
            .ai_usage
            .reconcile(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(ai_call_to_pb(&call)))
    }

    async fn usage(
        &self,
        request: Request<pb::AiUsageRequest>,
    ) -> Result<Response<pb::AiUsageResponse>, Status> {
        let access = authenticate_proxy(
            &self.state,
            request.metadata(),
            "/memstation.v1.MemoryDataService/Usage",
            CAPABILITY_USAGE_READ,
            true,
        )
        .await?;
        let resp = execute_usage_query(&self.state, &access, request.into_inner()).await?;
        Ok(Response::new(resp))
    }
}

// =============================================================================
// 6. WorkspaceAdminService
// =============================================================================

#[derive(Clone)]
pub struct WorkspaceAdminGrpc {
    state: Arc<AppState>,
}

impl WorkspaceAdminGrpc {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl WorkspaceAdminService for WorkspaceAdminGrpc {
    async fn generations(
        &self,
        request: Request<pb::AdminWorkspaceScope>,
    ) -> Result<Response<pb::GenerationList>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let scope = request.into_inner();
        let access = resolve_admin_scope(&self.state, Some(&scope)).await?;
        let items = self
            .state
            .services
            .generations
            .list_generations(&access.user_id, &access.workspace_id, 50)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::GenerationList {
            items: items.iter().map(generation_to_pb).collect(),
        }))
    }

    async fn rebuild(
        &self,
        request: Request<pb::GenerationRebuildRequest>,
    ) -> Result<Response<pb::MemoryGeneration>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let (generation, _) = self
            .state
            .services
            .generations
            .create_rebuild(CreateRebuildInput {
                user_id: access.user_id,
                workspace_id: access.workspace_id,
                scope: "workspace".into(),
                conversation_id: String::new(),
                embedding_model: req.embedding_model_override,
                structure_version: 0,
                embedding_version: 0,
                activate_on_success: req.activate_on_success,
            })
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(generation_to_pb(&generation)))
    }

    async fn activate_generation(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::MemoryGeneration>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let generation = self
            .state
            .services
            .generations
            .activate_generation(&access.user_id, &access.workspace_id, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(generation_to_pb(&generation)))
    }

    async fn discard_generation(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::MemoryGeneration>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let generation =
            discard_generation(&self.state, &access.user_id, &access.workspace_id, &req.id)
                .await
                .map_err(map_domain_status)?;
        Ok(Response::new(generation_to_pb(&generation)))
    }

    async fn capabilities(
        &self,
        request: Request<pb::AdminWorkspaceScope>,
    ) -> Result<Response<pb::MemoryCapabilities>, Status> {
        authenticate_admin(&self.state, request.metadata(), false)?;
        let scope = request.into_inner();
        let access = resolve_admin_scope(&self.state, Some(&scope)).await?;
        let caps = self
            .state
            .services
            .lifecycle
            .probe(&access, &self.state.config.version);
        Ok(Response::new(capabilities_to_pb(&caps)))
    }

    async fn create_agent(
        &self,
        request: Request<pb::WorkspaceAgentCreate>,
    ) -> Result<Response<pb::WorkspaceAgent>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let caps = if req.capabilities.is_empty() {
            None
        } else {
            Some(req.capabilities)
        };
        let detail = self
            .state
            .services
            .identity
            .create_agent(&access.user_id, &req.name, Some(&access.workspace_id), caps)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::WorkspaceAgent {
            id: detail.agent.id,
            user_id: detail.agent.user_id,
            actor_id: detail.agent.actor_id,
            name: detail.agent.name,
            status: detail.agent.status,
            default_workspace_id: detail.agent.default_workspace_id,
            revision: detail.agent.revision,
            created_at: detail.agent.created_at.to_rfc3339(),
            updated_at: detail.agent.updated_at.to_rfc3339(),
        }))
    }

    async fn agent(
        &self,
        request: Request<pb::WorkspaceGrantRequest>,
    ) -> Result<Response<pb::WorkspaceAgentDetail>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let detail = workspace_agent_detail(
            &self.state,
            &access.user_id,
            &access.workspace_id,
            &req.agent_id,
        )
        .await
        .map_err(map_domain_status)?;
        Ok(Response::new(pb::WorkspaceAgentDetail {
            agent: Some(pb::WorkspaceAgent {
                id: detail.agent.id,
                user_id: detail.agent.user_id,
                actor_id: detail.agent.actor_id,
                name: detail.agent.name,
                status: detail.agent.status,
                default_workspace_id: detail.agent.default_workspace_id,
                revision: detail.agent.revision,
                created_at: detail.agent.created_at.to_rfc3339(),
                updated_at: detail.agent.updated_at.to_rfc3339(),
            }),
            grant: Some(grant_to_pb(&detail.grant)),
            workspace: Some(workspace_to_pb(&detail.workspace)),
            effective_capabilities: detail.effective_capabilities,
        }))
    }

    async fn workspaces(
        &self,
        request: Request<pb::WorkspaceListRequest>,
    ) -> Result<Response<pb::WorkspaceListResponse>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let page = self
            .state
            .services
            .identity
            .list_workspaces(WorkspaceQuery {
                user_id,
                after: req.after,
                query: req.query,
                limit: if req.limit > 0 { req.limit as i64 } else { 50 },
            })
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::WorkspaceListResponse {
            items: page.items.iter().map(workspace_to_pb).collect(),
            next_cursor: page.next_cursor,
            workspace_mode: page.workspace_mode,
        }))
    }

    async fn create_workspace(
        &self,
        request: Request<pb::WorkspaceConfig>,
    ) -> Result<Response<pb::WorkspaceConfig>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let ws = self
            .state
            .services
            .identity
            .create_workspace(Workspace {
                id: req.id,
                user_id,
                name: req.name,
                kind: req.kind,
                status: req.status,
                policy_version: req.policy_version,
                capabilities: req.capabilities,
                ..Default::default()
            })
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(workspace_to_pb(&ws)))
    }

    async fn update_workspace(
        &self,
        request: Request<pb::WorkspaceConfig>,
    ) -> Result<Response<pb::WorkspaceConfig>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let expected_version = req.policy_version;
        let ws = self
            .state
            .services
            .identity
            .update_workspace(
                Workspace {
                    id: req.id,
                    user_id,
                    name: req.name,
                    kind: req.kind,
                    status: req.status,
                    capabilities: req.capabilities,
                    ..Default::default()
                },
                expected_version,
            )
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(workspace_to_pb(&ws)))
    }

    async fn integrations(
        &self,
        request: Request<pb::AdminWorkspaceScope>,
    ) -> Result<Response<pb::IntegrationList>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let scope = request.into_inner();
        let access = resolve_admin_scope(&self.state, Some(&scope)).await?;
        let items = self
            .state
            .services
            .identity
            .list_integrations(&access.user_id, &access.workspace_id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::IntegrationList {
            items: items.iter().map(integration_to_pb).collect(),
        }))
    }

    async fn put_integration(
        &self,
        request: Request<pb::IntegrationConfig>,
    ) -> Result<Response<pb::IntegrationConfig>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let workspace_id = if req.workspace_id.trim().is_empty() {
            personal_workspace_id(&user_id)
        } else {
            req.workspace_id
        };
        let saved = self
            .state
            .services
            .identity
            .create_integration(Integration {
                id: req.id,
                user_id,
                workspace_id,
                name: req.name,
                kind: req.kind,
                external_space_id: req.external_space_id,
                agent_id: req.agent_id,
                allowed_event_types: req.allowed_event_types,
                revision: req.revision,
            })
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(integration_to_pb(&saved)))
    }

    async fn partitions(
        &self,
        request: Request<pb::AdminWorkspaceScope>,
    ) -> Result<Response<pb::PartitionList>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let scope = request.into_inner();
        let access = resolve_admin_scope(&self.state, Some(&scope)).await?;
        let items = self
            .state
            .services
            .identity
            .list_partitions(&access.user_id, &access.workspace_id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(pb::PartitionList {
            items: items.iter().map(partition_to_pb).collect(),
        }))
    }

    async fn put_partition(
        &self,
        request: Request<pb::PartitionConfig>,
    ) -> Result<Response<pb::PartitionConfig>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let workspace_id = if req.workspace_id.trim().is_empty() {
            personal_workspace_id(&user_id)
        } else {
            req.workspace_id
        };
        let saved = if !req.id.trim().is_empty() && req.revision >= 1 {
            self.state
                .services
                .identity
                .update_partition_audience(
                    &user_id,
                    &workspace_id,
                    &req.id,
                    req.revision,
                    req.audience_actor_ids,
                )
                .await
                .map_err(map_domain_status)?
        } else {
            self.state
                .services
                .identity
                .create_partition(Partition {
                    id: req.id,
                    user_id,
                    workspace_id,
                    agent_id: req.agent_id,
                    audience_actor_ids: req.audience_actor_ids,
                    revision: req.revision,
                })
                .await
                .map_err(map_domain_status)?
        };
        Ok(Response::new(partition_to_pb(&saved)))
    }

    async fn grant(
        &self,
        request: Request<pb::WorkspaceGrantRequest>,
    ) -> Result<Response<pb::WorkspaceGrant>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let grant = self
            .state
            .services
            .identity
            .get_grant(&access.user_id, &access.workspace_id, &req.agent_id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(grant_to_pb(&grant)))
    }

    async fn set_grant(
        &self,
        request: Request<pb::WorkspaceGrant>,
    ) -> Result<Response<pb::WorkspaceGrant>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let user_id = self.state.default_admin_user_id(Some(req.user_id.as_str()));
        let workspace_id = if req.workspace_id.trim().is_empty() {
            personal_workspace_id(&user_id)
        } else {
            req.workspace_id
        };
        let saved = self
            .state
            .services
            .identity
            .set_grant(WorkspaceGrant {
                user_id,
                workspace_id,
                agent_id: req.agent_id,
                capabilities: req.capabilities,
                revision: req.revision,
            })
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(grant_to_pb(&saved)))
    }

    async fn control(
        &self,
        request: Request<pb::MemoryControlRequest>,
    ) -> Result<Response<pb::MemoryControlOverview>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let limit = if req.limit > 0 {
            (req.limit as usize).min(100)
        } else {
            100
        };
        let overview = self
            .state
            .services
            .memory_control
            .overview(&access, limit)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(control_overview_to_pb(&overview)))
    }

    async fn replay_job(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<()>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        self.state
            .services
            .memory_control
            .replay_job(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(()))
    }

    async fn inspect(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::MemoryDocument>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let doc = inspect_memory_record(&self.state, &access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(memory_doc_to_pb(&doc)))
    }

    async fn source(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::SourceRecord>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let src = self
            .state
            .services
            .ingestion
            .get_source(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(source_record_to_pb(&src)))
    }

    async fn progress(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::IngestionReceipt>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let receipt = self
            .state
            .services
            .ingestion
            .get_receipt(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(receipt_to_pb(&receipt)))
    }

    async fn candidates(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::CandidateList>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let items = filter_candidates(&self.state, &access, &req.id, &req.after).await?;
        Ok(Response::new(pb::CandidateList {
            items: items.iter().map(candidate_to_pb).collect(),
        }))
    }

    async fn propose(
        &self,
        request: Request<pb::AdminCandidateRequest>,
    ) -> Result<Response<pb::MemoryCandidate>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let input = req
            .candidate
            .map(candidate_input_from_pb)
            .ok_or_else(|| Status::invalid_argument("candidate is required"))?;
        let cand = self
            .state
            .services
            .lifecycle
            .propose(&access, input)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(candidate_to_pb(&cand)))
    }

    async fn forget(
        &self,
        request: Request<pb::AdminForgetRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let inner = req.request.unwrap_or_default();
        let selector = inner
            .selector
            .map(forget_selector_from_pb)
            .unwrap_or_default();
        let op = self
            .state
            .services
            .lifecycle
            .forget(&access, selector, &inner.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn retract(
        &self,
        request: Request<pb::AdminForgetRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let inner = req.request.unwrap_or_default();
        let selector = inner
            .selector
            .map(forget_selector_from_pb)
            .unwrap_or_default();
        let op = self
            .state
            .services
            .lifecycle
            .retract(&access, selector, &inner.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn export(
        &self,
        request: Request<pb::AdminExportRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let op = self
            .state
            .services
            .lifecycle
            .export(&access, &req.idempotency_key)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn operation(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::MemoryOperation>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let op = self
            .state
            .services
            .lifecycle
            .get_operation(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(operation_to_pb(&op)))
    }

    async fn reconcile_usage(
        &self,
        request: Request<pb::AdminRecordRequest>,
    ) -> Result<Response<pb::AiCall>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let call = self
            .state
            .services
            .ai_usage
            .reconcile(&access, &req.id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(ai_call_to_pb(&call)))
    }

    async fn usage(
        &self,
        request: Request<pb::AdminUsageRequest>,
    ) -> Result<Response<pb::AiUsageResponse>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let resp =
            execute_usage_query(&self.state, &access, req.request.unwrap_or_default()).await?;
        Ok(Response::new(resp))
    }

    async fn review_candidate(
        &self,
        request: Request<pb::ReviewCandidateRequest>,
    ) -> Result<Response<pb::MemoryCandidate>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let cand = self
            .state
            .services
            .lifecycle
            .decide(&access, &req.id, req.expected_revision, &req.decision)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(candidate_to_pb(&cand)))
    }

    async fn publish(
        &self,
        request: Request<pb::PublishRequest>,
    ) -> Result<Response<pb::MemoryPublication>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let pub_in = req
            .publication
            .ok_or_else(|| Status::invalid_argument("publication is required"))?;
        let saved = self
            .state
            .services
            .lifecycle
            .publish(
                &access,
                PublicationInput {
                    source_node_id: pub_in.source_node_id,
                    source_revision: pub_in.source_revision,
                    target_workspace_id: pub_in.target_workspace_id,
                    target_partition_id: pub_in.target_partition_id,
                    actor_mapping: pub_in.actor_mapping,
                    replaces_publication_id: pub_in.replaces_publication_id,
                    expected_publication_revision: pub_in.expected_publication_revision,
                },
            )
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(publication_to_pb(&saved)))
    }

    async fn publications(
        &self,
        request: Request<pb::AdminWorkspaceScope>,
    ) -> Result<Response<pb::PublicationList>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let scope = request.into_inner();
        let access = resolve_admin_scope(&self.state, Some(&scope)).await?;
        let mut items = self
            .state
            .services
            .lifecycle
            .list_publications(&access, 200)
            .await
            .map_err(map_domain_status)?;
        if !scope.after.trim().is_empty()
            && let Some(pos) = items.iter().position(|p| p.id == scope.after.trim())
        {
            items = items.into_iter().skip(pos + 1).collect();
        }
        Ok(Response::new(pb::PublicationList {
            items: items.iter().map(publication_to_pb).collect(),
        }))
    }

    async fn retract_publication(
        &self,
        request: Request<pb::RetractPublicationRequest>,
    ) -> Result<Response<pb::MemoryPublication>, Status> {
        authenticate_admin(&self.state, request.metadata(), true)?;
        let req = request.into_inner();
        let access = resolve_admin_scope(&self.state, req.scope.as_ref()).await?;
        let op_id = format!("op-retract-{}", Uuid::new_v4());
        let saved = self
            .state
            .services
            .lifecycle
            .retract_publication(&access, &req.id, &op_id)
            .await
            .map_err(map_domain_status)?;
        Ok(Response::new(publication_to_pb(&saved)))
    }
}
