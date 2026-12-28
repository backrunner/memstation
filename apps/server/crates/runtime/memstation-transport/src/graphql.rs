use std::collections::HashMap;
use std::sync::Arc;

use async_graphql::{
    Context, EmptySubscription, Error, ErrorExtensions, ID, InputObject, Json as GqlJson, Object,
    Result as GqlResult, Schema, SimpleObject,
};
use chrono::{DateTime, Utc};
use memstation_domain::{
    AICall, AIUsageQuery, AccessContext, CandidateInput, DomainError, EventAcceptance, FactLineage,
    ForgetSelector, IngestionReceipt, Integration, KeyMemory, MemoryCandidate, MemoryCapabilities,
    MemoryControlOverview, MemoryDocument, MemoryGeneration, MemoryJob, MemoryOperation,
    MemoryPublication, MemoryRuntime, MemoryType, Partition, PublicationInput, RelatedMemory,
    SearchInput, SourcePart, SourceRecord, SourceRef, SourceSpan, SourceSpeaker, SourceSummary,
    TaskMessage, Workspace, WorkspaceActor, WorkspaceGrant, WorkspaceQuery, all_capabilities,
    personal_workspace_id, validate_relation_mode,
};
use memstation_service::{CreateRebuildInput, UserSettingsSnapshot, UserSettingsUpdate};
use serde_json::Value;
use uuid::Uuid;

use crate::http::admin::{discard_generation, find_key_memory_by_id, record_admin_audit};
use crate::http::admin_workspace::workspace_agent_detail;
use crate::http::memory_api::inspect_memory_record;
use crate::state::AppState;

pub type MemStationSchema = Schema<QueryRoot, MutationRoot, EmptySubscription>;

/// Optional per-request GraphQL context injected by the HTTP handler.
#[derive(Debug, Clone, Default)]
pub struct GraphqlRequestContext {
    pub user_id: String,
    pub is_admin: bool,
}

pub fn build_schema(state: Arc<AppState>) -> MemStationSchema {
    Schema::build(QueryRoot, MutationRoot, EmptySubscription)
        .data(state)
        .finish()
}

fn app_state<'a>(ctx: &'a Context<'_>) -> GqlResult<&'a Arc<AppState>> {
    ctx.data::<Arc<AppState>>()
        .map_err(|_| Error::new("application state unavailable"))
}

fn current_user_id(ctx: &Context<'_>) -> String {
    if let Ok(req_ctx) = ctx.data::<GraphqlRequestContext>()
        && !req_ctx.user_id.trim().is_empty()
    {
        return req_ctx.user_id.trim().to_string();
    }
    "admin".into()
}

#[test]
fn relation_timeout_preserves_graphql_unavailable_code() {
    let error = map_gql_error(DomainError::RelationTimeout);
    assert_eq!(
        error.extensions.unwrap().get("code"),
        Some(&async_graphql::Value::from("memory_unavailable"))
    );
}

fn map_gql_error(err: DomainError) -> Error {
    let code = match &err {
        DomainError::AccessDenied => "access_denied",
        DomainError::AccessNotFound
        | DomainError::NotFound(_)
        | DomainError::ConversationNotFound => "not_found",
        DomainError::AccessConflict | DomainError::Conflict(_) => "revision_conflict",
        DomainError::Validation(_) => "invalid_request",
        DomainError::Unauthorized(_) => "unauthorized",
        DomainError::RateLimited(_) => "rate_limited",
        DomainError::Unavailable(_) | DomainError::RelationTimeout => "memory_unavailable",
        DomainError::MemoryTaskObsolete => "obsolete",
        DomainError::Internal(_) => "internal_error",
    };
    Error::new(err.to_string()).extend_with(|_, e| e.set("code", code))
}

async fn resolve_admin_scope(
    state: &AppState,
    scope: &WorkspaceScopeInput,
) -> GqlResult<AccessContext> {
    let user_id = state.default_admin_user_id(Some(scope.user_id.as_str()));
    let ws = state
        .services
        .identity
        .get_workspace(&user_id, scope.workspace_id.as_str())
        .await
        .map_err(map_gql_error)?;
    let partition_id = scope
        .partition_id
        .as_ref()
        .map(|p| p.trim().to_string())
        .unwrap_or_default();
    if !partition_id.is_empty() {
        let mut payload = HashMap::new();
        payload.insert("partition_id".into(), Value::String(partition_id.clone()));
        record_admin_audit(
            state,
            "inspect_private_workspace",
            "workspace",
            &ws.id,
            payload,
        )
        .await;
    }
    Ok(AccessContext {
        user_id: ws.user_id,
        workspace_id: ws.id,
        partition_id,
        agent_id: "admin".into(),
        actor_id: "admin".into(),
        credential_id: "admin".into(),
        capabilities: all_capabilities(),
        is_admin: true,
    })
}

fn parse_opt_rfc3339(raw: Option<String>) -> GqlResult<Option<DateTime<Utc>>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| Error::new(format!("invalid RFC3339 timestamp: {trimmed}")))
}

// ---------------------------------------------------------------------------
// Core Schema Types (`schema.graphqls`)
// ---------------------------------------------------------------------------

#[derive(SimpleObject)]
#[graphql(name = "User")]
pub struct GqlUser {
    pub id: ID,
    pub name: String,
}

#[derive(SimpleObject)]
#[graphql(name = "UserSetting")]
pub struct GqlUserSetting {
    pub chat_model: Option<String>,
    pub summary_model: Option<String>,
    pub analysis_model: Option<String>,
    pub embedding_model: Option<String>,
    pub tool_write_enabled: bool,
    pub max_injection_tokens: i32,
}

impl From<UserSettingsSnapshot> for GqlUserSetting {
    fn from(s: UserSettingsSnapshot) -> Self {
        Self {
            chat_model: non_empty(s.chat_model),
            summary_model: non_empty(s.summary_model),
            analysis_model: non_empty(s.analysis_model),
            embedding_model: non_empty(s.embedding_model),
            tool_write_enabled: s.tool_write_enabled,
            max_injection_tokens: s.max_injection_tokens,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "Conversation")]
pub struct GqlConversation {
    pub id: ID,
    pub finalize_status: String,
    pub mode: String,
    pub provider: String,
}

#[derive(SimpleObject)]
#[graphql(name = "MemorySummary")]
pub struct GqlMemorySummary {
    pub id: ID,
    pub summary: String,
    pub topic_label: Option<String>,
}

impl From<MemoryDocument> for GqlMemorySummary {
    fn from(doc: MemoryDocument) -> Self {
        let topic = doc
            .metadata
            .get("topic_label")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        Self {
            id: ID(doc.id),
            summary: doc.content,
            topic_label: topic,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "Impression")]
pub struct GqlImpression {
    pub id: ID,
    pub description: String,
}

#[derive(SimpleObject)]
#[graphql(name = "FactLineage")]
pub struct GqlFactLineage {
    pub fact_key: Option<String>,
    #[graphql(name = "lineageGroupID")]
    pub lineage_group_id: Option<String>,
    pub revision_seq: i32,
    #[graphql(name = "generationID")]
    pub generation_id: Option<String>,
    pub lineage_path: Vec<ID>,
    #[graphql(name = "supersededAliasNodeIDs")]
    pub superseded_alias_node_ids: Vec<ID>,
    pub revision_depth: i32,
    #[graphql(name = "currentHeadID")]
    pub current_head_id: ID,
}

impl From<FactLineage> for GqlFactLineage {
    fn from(l: FactLineage) -> Self {
        Self {
            fact_key: non_empty(l.fact_key),
            lineage_group_id: non_empty(l.lineage_group_id),
            revision_seq: l.revision_seq,
            generation_id: non_empty(l.generation_id),
            lineage_path: l.lineage_path.into_iter().map(ID).collect(),
            superseded_alias_node_ids: l.superseded_alias_node_ids.into_iter().map(ID).collect(),
            revision_depth: l.revision_depth,
            current_head_id: ID(l.current_head_id),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "Fact")]
pub struct GqlFact {
    pub id: ID,
    pub content: String,
    pub lineage: Option<GqlFactLineage>,
}

impl From<MemoryDocument> for GqlFact {
    fn from(doc: MemoryDocument) -> Self {
        Self {
            id: ID(doc.id),
            content: doc.content,
            lineage: doc.lineage.map(Into::into),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "KeyMemory")]
pub struct GqlKeyMemory {
    pub id: ID,
    pub key: String,
    pub value: String,
    pub category: Option<String>,
}

impl From<KeyMemory> for GqlKeyMemory {
    fn from(km: KeyMemory) -> Self {
        Self {
            id: ID(km.id),
            key: km.key,
            value: km.value,
            category: non_empty(km.category),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "AuditEvent")]
pub struct GqlAuditEvent {
    pub id: ID,
    pub action: String,
    pub target_type: String,
    #[graphql(name = "targetID")]
    pub target_id: String,
}

#[derive(SimpleObject)]
#[graphql(name = "RelatedMemory")]
pub struct GqlRelatedMemory {
    #[graphql(name = "nodeID")]
    pub node_id: Option<ID>,
    #[graphql(name = "documentID")]
    pub document_id: Option<ID>,
    pub document_type: Option<String>,
    pub relation_type: Option<String>,
    pub weight: f64,
}

impl From<RelatedMemory> for GqlRelatedMemory {
    fn from(r: RelatedMemory) -> Self {
        Self {
            node_id: non_empty(r.node_id).map(ID),
            document_id: non_empty(r.document_id).map(ID),
            document_type: non_empty(r.document_type),
            relation_type: non_empty(r.relation_type),
            weight: r.weight,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "SearchMemoryItem")]
pub struct GqlSearchMemoryItem {
    pub id: ID,
    #[graphql(name = "type")]
    pub memory_type: String,
    #[graphql(name = "nodeID")]
    pub node_id: Option<ID>,
    pub content: String,
    pub score: f64,
    pub effective_score: f64,
    pub lineage: Option<GqlFactLineage>,
    pub related: Vec<GqlRelatedMemory>,
}

#[derive(SimpleObject)]
#[graphql(name = "SearchMemoriesResult")]
pub struct GqlSearchMemoriesResult {
    pub memories: Vec<GqlSearchMemoryItem>,
    pub total: i32,
    pub query_embedding_tokens: i32,
    pub entity_recall: Option<GqlJson<Value>>,
}

#[derive(SimpleObject)]
#[graphql(name = "TokenUsageStats")]
pub struct GqlTokenUsageStats {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub cached_input_tokens: i64,
    pub cache_creation_tokens: i64,
}

#[derive(SimpleObject)]
#[graphql(name = "SystemOverview")]
pub struct GqlSystemOverview {
    pub active_conversations: i32,
    pub key_memory_count: i32,
    pub recent_audit_events: i32,
}

// ---------------------------------------------------------------------------
// Workspace / Memory Admin GraphQL Inputs & Types (`memory_admin.graphqls`)
// ---------------------------------------------------------------------------

#[derive(InputObject)]
#[graphql(name = "WorkspaceScope", rename_fields = "snake_case")]
pub struct WorkspaceScopeInput {
    pub user_id: ID,
    pub workspace_id: ID,
    pub partition_id: Option<ID>,
}

#[derive(InputObject)]
#[graphql(name = "WorkspaceCreate", rename_fields = "snake_case")]
pub struct WorkspaceCreateInput {
    pub user_id: ID,
    pub name: String,
    pub kind: String,
    pub capabilities: Option<Vec<String>>,
}

#[derive(InputObject)]
#[graphql(name = "WorkspacePolicy", rename_fields = "snake_case")]
pub struct WorkspacePolicyInput {
    pub user_id: ID,
    pub id: ID,
    pub name: String,
    pub capabilities: Vec<String>,
    pub policy_version: i64,
}

#[derive(InputObject)]
#[graphql(name = "IntegrationInput", rename_fields = "snake_case")]
pub struct GqlIntegrationInput {
    pub id: Option<ID>,
    pub user_id: ID,
    pub workspace_id: ID,
    pub name: String,
    pub kind: String,
    pub external_space_id: String,
    pub agent_id: ID,
    pub allowed_event_types: Vec<String>,
    pub revision: i64,
}

#[derive(InputObject)]
#[graphql(name = "PartitionInput", rename_fields = "snake_case")]
pub struct GqlPartitionInput {
    pub id: Option<ID>,
    pub user_id: ID,
    pub workspace_id: ID,
    pub agent_id: ID,
    pub audience_actor_ids: Vec<ID>,
    pub revision: i64,
}

#[derive(InputObject)]
#[graphql(name = "GrantInput", rename_fields = "snake_case")]
pub struct GqlGrantInput {
    pub user_id: ID,
    pub workspace_id: ID,
    pub agent_id: ID,
    pub capabilities: Vec<String>,
    pub revision: i64,
}

#[derive(InputObject)]
#[graphql(name = "SourceSpanInput", rename_fields = "snake_case")]
pub struct GqlSourceSpanInput {
    pub start: i32,
    pub end: i32,
}

#[derive(InputObject)]
#[graphql(name = "SourceReferenceInput", rename_fields = "snake_case")]
pub struct GqlSourceReferenceInput {
    pub workspace_id: ID,
    pub message_id: ID,
    pub revision: i64,
    pub part_index: i32,
    pub span: Option<GqlSourceSpanInput>,
}

impl From<GqlSourceReferenceInput> for SourceRef {
    fn from(v: GqlSourceReferenceInput) -> Self {
        Self {
            workspace_id: v.workspace_id.0,
            message_id: v.message_id.0,
            revision: v.revision,
            part_index: v.part_index,
            span: v.span.map(|s| SourceSpan {
                start: s.start,
                end: s.end,
            }),
        }
    }
}

#[derive(InputObject)]
#[graphql(name = "CandidateProposal", rename_fields = "snake_case")]
pub struct GqlCandidateProposal {
    pub kind: String,
    pub content: String,
    pub partition_id: Option<ID>,
    pub subject_actor_ids: Vec<ID>,
    pub source_refs: Vec<GqlSourceReferenceInput>,
    pub target_node_id: Option<ID>,
    pub target_revision: Option<i64>,
}

#[derive(InputObject)]
#[graphql(name = "EraseSelector", rename_fields = "snake_case")]
pub struct GqlEraseSelector {
    pub partition_id: Option<ID>,
    pub source_refs: Option<Vec<GqlSourceReferenceInput>>,
    pub node_ids: Option<Vec<ID>>,
    pub actor_id: Option<ID>,
    pub workspace: Option<bool>,
}

impl From<GqlEraseSelector> for ForgetSelector {
    fn from(s: GqlEraseSelector) -> Self {
        Self {
            partition_id: s.partition_id.map(|v| v.0).unwrap_or_default(),
            source_refs: s
                .source_refs
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
            node_ids: s
                .node_ids
                .unwrap_or_default()
                .into_iter()
                .map(|v| v.0)
                .collect(),
            actor_id: s.actor_id.map(|v| v.0).unwrap_or_default(),
            workspace: s.workspace.unwrap_or(false),
        }
    }
}

#[derive(InputObject)]
#[graphql(name = "PublicationProposal", rename_fields = "snake_case")]
pub struct GqlPublicationProposal {
    pub source_node_id: ID,
    pub source_revision: i64,
    pub target_workspace_id: ID,
    pub target_partition_id: Option<ID>,
    pub actor_mapping: Option<GqlJson<Value>>,
    pub replaces_publication_id: Option<ID>,
    pub expected_publication_revision: Option<i64>,
}

#[derive(SimpleObject)]
#[graphql(name = "WorkspaceInfo", rename_fields = "snake_case")]
pub struct GqlWorkspaceInfo {
    pub id: ID,
    pub user_id: ID,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub policy_version: i64,
    pub capabilities: Vec<String>,
}

impl From<Workspace> for GqlWorkspaceInfo {
    fn from(w: Workspace) -> Self {
        Self {
            id: ID(w.id),
            user_id: ID(w.user_id),
            name: w.name,
            kind: w.kind,
            status: w.status,
            policy_version: w.policy_version,
            capabilities: w.capabilities,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "WorkspaceDirectory", rename_fields = "snake_case")]
pub struct GqlWorkspaceDirectory {
    pub items: Vec<GqlWorkspaceInfo>,
    pub next_cursor: String,
    pub workspace_mode: String,
}

#[derive(SimpleObject)]
#[graphql(name = "IntegrationInfo", rename_fields = "snake_case")]
pub struct GqlIntegrationInfo {
    pub id: ID,
    pub user_id: ID,
    pub workspace_id: ID,
    pub name: String,
    pub kind: String,
    pub external_space_id: String,
    pub agent_id: ID,
    pub allowed_event_types: Vec<String>,
    pub revision: i64,
}

impl From<Integration> for GqlIntegrationInfo {
    fn from(i: Integration) -> Self {
        Self {
            id: ID(i.id),
            user_id: ID(i.user_id),
            workspace_id: ID(i.workspace_id),
            name: i.name,
            kind: i.kind,
            external_space_id: i.external_space_id,
            agent_id: ID(i.agent_id),
            allowed_event_types: i.allowed_event_types,
            revision: i.revision,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "PartitionInfo", rename_fields = "snake_case")]
pub struct GqlPartitionInfo {
    pub id: ID,
    pub user_id: ID,
    pub workspace_id: ID,
    pub agent_id: ID,
    pub audience_actor_ids: Vec<ID>,
    pub revision: i64,
}

impl From<Partition> for GqlPartitionInfo {
    fn from(p: Partition) -> Self {
        Self {
            id: ID(p.id),
            user_id: ID(p.user_id),
            workspace_id: ID(p.workspace_id),
            agent_id: ID(p.agent_id),
            audience_actor_ids: p.audience_actor_ids.into_iter().map(ID).collect(),
            revision: p.revision,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "GrantInfo", rename_fields = "snake_case")]
pub struct GqlGrantInfo {
    pub user_id: ID,
    pub workspace_id: ID,
    pub agent_id: ID,
    pub capabilities: Vec<String>,
    pub revision: i64,
}

impl From<WorkspaceGrant> for GqlGrantInfo {
    fn from(g: WorkspaceGrant) -> Self {
        Self {
            user_id: ID(g.user_id),
            workspace_id: ID(g.workspace_id),
            agent_id: ID(g.agent_id),
            capabilities: g.capabilities,
            revision: g.revision,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "WorkspaceAgent", rename_fields = "snake_case")]
pub struct GqlWorkspaceAgent {
    pub id: ID,
    pub user_id: ID,
    pub actor_id: ID,
    pub name: String,
    pub status: String,
    pub default_workspace_id: ID,
    pub revision: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<memstation_domain::Agent> for GqlWorkspaceAgent {
    fn from(a: memstation_domain::Agent) -> Self {
        Self {
            id: ID(a.id),
            user_id: ID(a.user_id),
            actor_id: ID(a.actor_id),
            name: a.name,
            status: a.status,
            default_workspace_id: ID(a.default_workspace_id),
            revision: a.revision,
            created_at: a.created_at,
            updated_at: a.updated_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "WorkspaceAgentDetail", rename_fields = "snake_case")]
pub struct GqlWorkspaceAgentDetail {
    pub agent: GqlWorkspaceAgent,
    pub grant: GqlGrantInfo,
    pub workspace: GqlWorkspaceInfo,
    pub effective_capabilities: Vec<String>,
}

#[derive(SimpleObject)]
#[graphql(name = "SourceSpan", rename_fields = "snake_case")]
pub struct GqlSourceSpan {
    pub start: i32,
    pub end: i32,
}

#[derive(SimpleObject)]
#[graphql(name = "SourceReference", rename_fields = "snake_case")]
pub struct GqlSourceReference {
    pub workspace_id: ID,
    pub message_id: ID,
    pub revision: i64,
    pub part_index: i32,
    pub span: Option<GqlSourceSpan>,
}

impl From<SourceRef> for GqlSourceReference {
    fn from(r: SourceRef) -> Self {
        Self {
            workspace_id: ID(r.workspace_id),
            message_id: ID(r.message_id),
            revision: r.revision,
            part_index: r.part_index,
            span: r.span.map(|s| GqlSourceSpan {
                start: s.start,
                end: s.end,
            }),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "SourceIdentity", rename_fields = "snake_case")]
pub struct GqlSourceIdentity {
    pub external_id: Option<String>,
    pub actor_id: Option<ID>,
    pub display_name: Option<String>,
    pub kind: String,
}

impl From<SourceSpeaker> for GqlSourceIdentity {
    fn from(s: SourceSpeaker) -> Self {
        Self {
            external_id: non_empty(s.external_id),
            actor_id: non_empty(s.actor_id).map(ID),
            display_name: non_empty(s.display_name),
            kind: s.kind,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "SourceContent", rename_fields = "snake_case")]
pub struct GqlSourceContent {
    #[graphql(name = "type")]
    pub part_type: String,
    pub text: Option<String>,
    pub actor_id: Option<ID>,
    pub source: Option<GqlSourceReference>,
    pub author: Option<GqlSourceIdentity>,
}

impl From<SourcePart> for GqlSourceContent {
    fn from(p: SourcePart) -> Self {
        Self {
            part_type: p.part_type,
            text: non_empty(p.text),
            actor_id: non_empty(p.actor_id).map(ID),
            source: p.source.map(Into::into),
            author: p.author.map(Into::into),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "SourceDetail", rename_fields = "snake_case")]
pub struct GqlSourceDetail {
    pub id: ID,
    pub workspace_id: ID,
    pub partition_id: Option<ID>,
    pub integration_id: ID,
    pub revision: i64,
    pub speaker_actor_id: Option<ID>,
    pub parts: Vec<GqlSourceContent>,
    pub reply_to: Option<GqlSourceReference>,
    pub occurred_at: DateTime<Utc>,
}

impl From<SourceRecord> for GqlSourceDetail {
    fn from(s: SourceRecord) -> Self {
        Self {
            id: ID(s.id),
            workspace_id: ID(s.workspace_id),
            partition_id: non_empty(s.partition_id).map(ID),
            integration_id: ID(s.integration_id),
            revision: s.revision,
            speaker_actor_id: non_empty(s.speaker_actor_id).map(ID),
            parts: s.parts.into_iter().map(Into::into).collect(),
            reply_to: s.reply_to.map(Into::into),
            occurred_at: s.occurred_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "CandidateRecord", rename_fields = "snake_case")]
pub struct GqlCandidateRecord {
    pub id: ID,
    pub workspace_id: ID,
    pub partition_id: Option<ID>,
    pub agent_id: ID,
    pub kind: String,
    pub content: String,
    pub subject_actor_ids: Vec<ID>,
    pub source_refs: Vec<GqlSourceReference>,
    pub origin: String,
    pub status: String,
    pub revision: i64,
    pub target_node_id: Option<ID>,
    pub target_revision: Option<i64>,
    pub result_node_id: Option<ID>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<MemoryCandidate> for GqlCandidateRecord {
    fn from(c: MemoryCandidate) -> Self {
        Self {
            id: ID(c.id),
            workspace_id: ID(c.workspace_id),
            partition_id: non_empty(c.partition_id).map(ID),
            agent_id: ID(c.agent_id),
            kind: c.kind,
            content: c.content,
            subject_actor_ids: c.subject_actor_ids.into_iter().map(ID).collect(),
            source_refs: c.source_refs.into_iter().map(Into::into).collect(),
            origin: c.origin,
            status: c.status,
            revision: c.revision,
            target_node_id: non_empty(c.target_node_id).map(ID),
            target_revision: (c.target_revision > 0).then_some(c.target_revision),
            result_node_id: non_empty(c.result_node_id).map(ID),
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "LifecycleOperation", rename_fields = "snake_case")]
pub struct GqlLifecycleOperation {
    pub id: ID,
    pub workspace_id: ID,
    pub partition_id: Option<ID>,
    pub kind: String,
    pub status: String,
    pub revision: i64,
    pub read_blocked: bool,
    pub online_cleaned: bool,
    pub journal_persisted: bool,
    pub backup_status: String,
    pub failure_code: Option<String>,
    pub result: Option<GqlJson<Value>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<MemoryOperation> for GqlLifecycleOperation {
    fn from(op: MemoryOperation) -> Self {
        Self {
            id: ID(op.id),
            workspace_id: ID(op.workspace_id),
            partition_id: non_empty(op.partition_id).map(ID),
            kind: op.kind,
            status: op.status,
            revision: op.revision,
            read_blocked: op.read_blocked,
            online_cleaned: op.online_cleaned,
            journal_persisted: op.journal_persisted,
            backup_status: op.backup_status,
            failure_code: non_empty(op.failure_code),
            result: op.result.map(GqlJson),
            expires_at: op.expires_at,
            created_at: op.created_at,
            updated_at: op.updated_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "PublicationRecord", rename_fields = "snake_case")]
pub struct GqlPublicationRecord {
    pub id: ID,
    pub source_workspace_id: ID,
    pub source_node_id: ID,
    pub source_revision: i64,
    pub target_workspace_id: ID,
    pub target_partition_id: Option<ID>,
    pub target_node_id: ID,
    pub status: String,
    pub revision: i64,
    pub operation_id: Option<ID>,
}

impl From<MemoryPublication> for GqlPublicationRecord {
    fn from(p: MemoryPublication) -> Self {
        Self {
            id: ID(p.id),
            source_workspace_id: ID(p.source_workspace_id),
            source_node_id: ID(p.source_node_id),
            source_revision: p.source_revision,
            target_workspace_id: ID(p.target_workspace_id),
            target_partition_id: non_empty(p.target_partition_id).map(ID),
            target_node_id: ID(p.target_node_id),
            status: p.status,
            revision: p.revision,
            operation_id: non_empty(p.operation_id).map(ID),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "AcceptanceRecord", rename_fields = "snake_case")]
pub struct GqlAcceptanceRecord {
    pub event_id: ID,
    pub message_id: ID,
    pub conversation_id: Option<ID>,
    pub sequence: i64,
    pub status: String,
}

impl From<EventAcceptance> for GqlAcceptanceRecord {
    fn from(e: EventAcceptance) -> Self {
        Self {
            event_id: ID(e.event_id),
            message_id: ID(e.message_id),
            conversation_id: non_empty(e.conversation_id).map(ID),
            sequence: e.sequence,
            status: e.status,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "IngestionProgress", rename_fields = "snake_case")]
pub struct GqlIngestionProgress {
    pub id: ID,
    pub workspace_id: ID,
    pub stream_id: ID,
    pub partition_id: Option<ID>,
    pub generation_id: Option<ID>,
    pub accepted_sequence: i64,
    pub indexed_sequence: i64,
    pub status: String,
    pub stage: Option<String>,
    pub failure_code: Option<String>,
    pub retry_count: i32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub dead_letter: bool,
    pub events: Vec<GqlAcceptanceRecord>,
}

impl From<IngestionReceipt> for GqlIngestionProgress {
    fn from(r: IngestionReceipt) -> Self {
        Self {
            id: ID(r.id),
            workspace_id: ID(r.workspace_id),
            stream_id: ID(r.stream_id),
            partition_id: non_empty(r.partition_id).map(ID),
            generation_id: non_empty(r.generation_id).map(ID),
            accepted_sequence: r.accepted_sequence,
            indexed_sequence: r.indexed_sequence,
            status: r.status,
            stage: non_empty(r.stage),
            failure_code: non_empty(r.failure_code),
            retry_count: r.retry_count,
            next_retry_at: r.next_retry_at,
            dead_letter: r.dead_letter,
            events: r.events.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "ActorInfo", rename_fields = "snake_case")]
pub struct GqlActorInfo {
    pub actor_id: ID,
    pub display_name: String,
    pub kind: String,
    pub revision: i64,
}

impl From<WorkspaceActor> for GqlActorInfo {
    fn from(a: WorkspaceActor) -> Self {
        Self {
            actor_id: ID(a.actor_id),
            display_name: a.display_name,
            kind: a.kind,
            revision: a.revision,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "SourceInfo", rename_fields = "snake_case")]
pub struct GqlSourceInfo {
    pub id: ID,
    pub revision: i64,
    pub speaker_actor_id: ID,
    pub status: String,
}

impl From<SourceSummary> for GqlSourceInfo {
    fn from(s: SourceSummary) -> Self {
        Self {
            id: ID(s.id),
            revision: s.revision,
            speaker_actor_id: ID(s.speaker_actor_id),
            status: s.status,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryJobInfo", rename_fields = "snake_case")]
pub struct GqlMemoryJobInfo {
    pub generation_id: ID,
    pub id: ID,
    pub queue: String,
    pub operation_id: Option<ID>,
    pub user_id: ID,
    pub workspace_id: ID,
    pub partition_id: ID,
    pub conversation_id: ID,
    pub task_type: String,
    pub status: String,
    pub attempt: i32,
    pub failure_code: Option<String>,
    pub next_retry_at: Option<DateTime<Utc>>,
}

impl From<MemoryJob> for GqlMemoryJobInfo {
    fn from(j: MemoryJob) -> Self {
        Self {
            generation_id: ID(j.generation_id),
            id: ID(j.id),
            queue: j.queue,
            operation_id: non_empty(j.operation_id).map(ID),
            user_id: ID(j.user_id),
            workspace_id: ID(j.workspace_id),
            partition_id: ID(j.partition_id),
            conversation_id: ID(j.conversation_id),
            task_type: j.task_type,
            status: j.status,
            attempt: j.attempt,
            failure_code: non_empty(j.failure_code),
            next_retry_at: j.next_retry_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryControlInfo", rename_fields = "snake_case")]
pub struct GqlMemoryControlInfo {
    pub actors: Vec<GqlActorInfo>,
    pub sources: Vec<GqlSourceInfo>,
    pub receipts: Vec<GqlIngestionProgress>,
    pub jobs: Vec<GqlMemoryJobInfo>,
    pub operations: Vec<GqlLifecycleOperation>,
    pub limit: i32,
    #[graphql(name = "nextCursor")]
    pub next_cursor: String,
}

impl From<MemoryControlOverview> for GqlMemoryControlInfo {
    fn from(o: MemoryControlOverview) -> Self {
        Self {
            actors: o.actors.into_iter().map(Into::into).collect(),
            sources: o.sources.into_iter().map(Into::into).collect(),
            receipts: o.receipts.into_iter().map(Into::into).collect(),
            jobs: o.jobs.into_iter().map(Into::into).collect(),
            operations: o.operations.into_iter().map(Into::into).collect(),
            limit: o.limit,
            next_cursor: o.next_cursor,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryRecord", rename_fields = "snake_case")]
pub struct GqlMemoryRecord {
    pub kind: String,
    pub visibility: String,
    pub valid_from: Option<DateTime<Utc>>,
    pub valid_to: Option<DateTime<Utc>>,
    pub id: ID,
    pub node_id: ID,
    pub workspace_id: ID,
    pub partition_id: Option<ID>,
    pub generation_id: ID,
    pub content: String,
    pub subject_actor_ids: Vec<ID>,
    pub source_refs: Vec<GqlSourceReference>,
    pub revision: i64,
    pub status: String,
}

impl From<MemoryDocument> for GqlMemoryRecord {
    fn from(d: MemoryDocument) -> Self {
        let kind = if d.kind.is_empty() {
            d.memory_type.as_str().to_string()
        } else {
            d.kind
        };
        let visibility = if d.visibility.is_empty() {
            "workspace".into()
        } else {
            d.visibility
        };
        let status = if d.status.is_empty() {
            "active".into()
        } else {
            d.status
        };
        Self {
            kind,
            visibility,
            valid_from: d.valid_from,
            valid_to: d.valid_to,
            id: ID(d.id),
            node_id: ID(d.node_id),
            workspace_id: ID(d.workspace_id),
            partition_id: non_empty(d.partition_id).map(ID),
            generation_id: ID(d.generation_id),
            content: d.content,
            subject_actor_ids: d.subject_actor_ids.into_iter().map(ID).collect(),
            source_refs: d.source_refs.into_iter().map(Into::into).collect(),
            revision: d.revision,
            status,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "BackgroundCall", rename_fields = "snake_case")]
pub struct GqlBackgroundCall {
    pub stage: String,
    pub strategy: String,
    pub duration_ms: i64,
    pub usage_known: bool,
    pub id: ID,
    pub workspace_id: ID,
    pub partition_ids: Vec<ID>,
    pub role: String,
    pub model_alias: String,
    pub model_version: String,
    pub trace_id: String,
    pub job_id: String,
    pub attempt: i32,
    pub provider_request_id: String,
    pub broker_usage_id: String,
    pub status: String,
    pub input_tokens: i32,
    pub output_tokens: i32,
    pub cached_input_tokens: i32,
    pub cache_creation_tokens: i32,
    pub reported_cost: String,
    pub currency: String,
    pub usage_authority: String,
    pub failure_code: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<AICall> for GqlBackgroundCall {
    fn from(c: AICall) -> Self {
        Self {
            stage: c.stage,
            strategy: c.strategy,
            duration_ms: c.duration_ms,
            usage_known: c.usage_known,
            id: ID(c.id),
            workspace_id: ID(c.workspace_id),
            partition_ids: c.partition_ids.into_iter().map(ID).collect(),
            role: c.role,
            model_alias: c.model_alias,
            model_version: c.model_version,
            trace_id: c.trace_id,
            job_id: c.job_id,
            attempt: c.attempt,
            provider_request_id: c.provider_request_id,
            broker_usage_id: c.broker_usage_id,
            status: c.status,
            input_tokens: c.input_tokens,
            output_tokens: c.output_tokens,
            cached_input_tokens: c.cached_input_tokens,
            cache_creation_tokens: c.cache_creation_tokens,
            reported_cost: c.reported_cost,
            currency: c.currency,
            usage_authority: c.usage_authority,
            failure_code: c.failure_code,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryGenerationInfo", rename_fields = "snake_case")]
pub struct GqlMemoryGenerationInfo {
    pub generation_id: ID,
    pub user_id: ID,
    pub workspace_id: ID,
    pub status: String,
    pub scope: String,
    pub conversation_id: Option<ID>,
    pub is_active: bool,
    pub structure_version: i32,
    pub embedding_version: i32,
    pub embedding_model: String,
    pub activate_on_success: bool,
    pub source_count: i32,
    pub processed_count: i32,
    pub embedding_count: i32,
    pub failure_count: i32,
    pub last_error: Option<String>,
    pub metadata: Option<GqlJson<Value>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub activated_at: Option<DateTime<Utc>>,
}

impl From<MemoryGeneration> for GqlMemoryGenerationInfo {
    fn from(g: MemoryGeneration) -> Self {
        let meta = if g.metadata.is_empty() {
            None
        } else {
            serde_json::to_value(g.metadata).ok().map(GqlJson)
        };
        Self {
            generation_id: ID(g.generation_id),
            user_id: ID(g.user_id),
            workspace_id: ID(g.workspace_id),
            status: g.status,
            scope: g.scope,
            conversation_id: non_empty(g.conversation_id).map(ID),
            is_active: g.is_active,
            structure_version: g.structure_version,
            embedding_version: g.embedding_version,
            embedding_model: g.embedding_model,
            activate_on_success: g.activate_on_success,
            source_count: g.source_count,
            processed_count: g.processed_count,
            embedding_count: g.embedding_count,
            failure_count: g.failure_count,
            last_error: non_empty(g.last_error),
            metadata: meta,
            created_at: g.created_at,
            updated_at: g.updated_at,
            activated_at: g.activated_at,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "EmbeddingIdentityInfo", rename_fields = "snake_case")]
pub struct GqlEmbeddingIdentityInfo {
    pub model_version: String,
    pub dimensions: i32,
    pub fingerprint: String,
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryRuntimeInfo", rename_fields = "snake_case")]
pub struct GqlMemoryRuntimeInfo {
    pub processing: GqlJson<Value>,
    pub ai_backend: String,
    pub role_aliases: GqlJson<Value>,
    pub embedding: GqlEmbeddingIdentityInfo,
    pub usage_authority: String,
}

impl From<MemoryRuntime> for GqlMemoryRuntimeInfo {
    fn from(r: MemoryRuntime) -> Self {
        Self {
            processing: GqlJson(serde_json::to_value(r.processing).unwrap_or(Value::Null)),
            ai_backend: r.ai_backend,
            role_aliases: GqlJson(serde_json::to_value(r.role_aliases).unwrap_or(Value::Null)),
            embedding: GqlEmbeddingIdentityInfo {
                model_version: r.embedding.model_version,
                dimensions: r.embedding.dimensions,
                fingerprint: r.embedding.fingerprint,
            },
            usage_authority: r.usage_authority,
        }
    }
}

#[derive(SimpleObject)]
#[graphql(name = "MemoryCapabilitiesInfo", rename_fields = "snake_case")]
pub struct GqlMemoryCapabilitiesInfo {
    pub contract_version: String,
    pub server_version: String,
    pub status: String,
    pub capabilities: GqlJson<Value>,
    pub limitations: Vec<String>,
    pub runtime: GqlMemoryRuntimeInfo,
}

impl From<MemoryCapabilities> for GqlMemoryCapabilitiesInfo {
    fn from(c: MemoryCapabilities) -> Self {
        Self {
            contract_version: c.contract_version,
            server_version: c.server_version,
            status: c.status,
            capabilities: GqlJson(serde_json::to_value(c.capabilities).unwrap_or(Value::Null)),
            limitations: c.limitations,
            runtime: c.runtime.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Query Root
// ---------------------------------------------------------------------------

pub struct QueryRoot;

#[Object]
impl QueryRoot {
    async fn me(&self, ctx: &Context<'_>) -> GqlResult<GqlUser> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let user = match state.services.users.get(&uid).await {
            Ok(u) => u,
            Err(_) => state
                .services
                .users
                .ensure_default_admin("Admin")
                .await
                .map_err(map_gql_error)?,
        };
        Ok(GqlUser {
            id: ID(user.id),
            name: user.name,
        })
    }

    async fn users(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlUser>> {
        let state = app_state(ctx)?;
        let items = state
            .services
            .users
            .list(200)
            .await
            .map_err(map_gql_error)?;
        Ok(items
            .into_iter()
            .map(|u| GqlUser {
                id: ID(u.id),
                name: u.name,
            })
            .collect())
    }

    async fn conversations(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlConversation>> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let items = state
            .services
            .conversations
            .list_conversations(&uid, "", 100)
            .await
            .map_err(map_gql_error)?;
        Ok(items
            .into_iter()
            .map(|c| GqlConversation {
                id: ID(c.conversation_id),
                finalize_status: c.finalize_status,
                mode: c.mode.as_str().to_string(),
                provider: c.provider.as_str().to_string(),
            })
            .collect())
    }

    async fn memory_summaries(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlMemorySummary>> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let docs = state
            .services
            .memory
            .list_documents(&uid, "", "", &[MemoryType::Summary], 100)
            .await
            .map_err(map_gql_error)?;
        Ok(docs.into_iter().map(Into::into).collect())
    }

    async fn impressions(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlImpression>> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let docs = state
            .services
            .memory
            .list_documents(&uid, "", "", &[MemoryType::Impression], 100)
            .await
            .map_err(map_gql_error)?;
        Ok(docs
            .into_iter()
            .map(|d| GqlImpression {
                id: ID(d.id),
                description: d.content,
            })
            .collect())
    }

    async fn facts(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlFact>> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let docs = state
            .services
            .memory
            .list_documents(&uid, "", "", &[MemoryType::Fact], 100)
            .await
            .map_err(map_gql_error)?;
        Ok(docs.into_iter().map(Into::into).collect())
    }

    async fn key_memories(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlKeyMemory>> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let items = state
            .services
            .memory
            .list_key_memories(&uid, "", 100)
            .await
            .map_err(map_gql_error)?;
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn audit_events(&self, ctx: &Context<'_>) -> GqlResult<Vec<GqlAuditEvent>> {
        let state = app_state(ctx)?;
        let items = state
            .services
            .audit
            .list(100)
            .await
            .map_err(map_gql_error)?;
        Ok(items
            .into_iter()
            .map(|ev| GqlAuditEvent {
                id: ID(ev.id),
                action: ev.action,
                target_type: ev.target_type,
                target_id: ev.target_id,
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    async fn search_memories(
        &self,
        ctx: &Context<'_>,
        query: String,
        #[graphql(name = "topN", default = 10)] top_n: i32,
        #[graphql(name = "asOf")] as_of: Option<String>,
        #[graphql(name = "knownAt")] known_at: Option<String>,
        #[graphql(name = "relationMode")] relation_mode: Option<String>,
        #[graphql(name = "entityScope")] entity_scope: Option<String>,
        categories: Option<Vec<String>>,
        topics: Option<Vec<String>>,
    ) -> GqlResult<GqlSearchMemoriesResult> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let as_of_dt = parse_opt_rfc3339(as_of)?;
        let known_at_dt = parse_opt_rfc3339(known_at)?;
        let rel = relation_mode.unwrap_or_default();
        validate_relation_mode(&rel).map_err(map_gql_error)?;

        let result = state
            .services
            .memory
            .search(SearchInput {
                user_id: uid,
                query,
                top_n: top_n.max(1) as usize,
                as_of: as_of_dt,
                known_at: known_at_dt,
                relation_mode: rel,
                entity_scope: entity_scope.unwrap_or_default(),
                categories: categories.unwrap_or_default(),
                topics: topics.unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(map_gql_error)?;

        let memories = result
            .memories
            .into_iter()
            .map(|m| GqlSearchMemoryItem {
                id: ID(m.id),
                memory_type: m.memory_type.as_str().to_string(),
                node_id: non_empty(m.node_id).map(ID),
                content: m.content,
                score: m.score,
                effective_score: m.effective_score,
                lineage: m.lineage.map(Into::into),
                related: m.related.into_iter().map(Into::into).collect(),
            })
            .collect();

        Ok(GqlSearchMemoriesResult {
            memories,
            total: result.total as i32,
            query_embedding_tokens: result.query_embedding_tokens,
            entity_recall: result
                .entity_recall
                .and_then(|er| serde_json::to_value(er).ok())
                .map(GqlJson),
        })
    }

    async fn token_usage_stats(&self, ctx: &Context<'_>) -> GqlResult<GqlTokenUsageStats> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let ws = personal_workspace_id(&uid);
        let stats = state
            .services
            .usage
            .totals(&uid, &ws)
            .await
            .map_err(map_gql_error)?;
        Ok(GqlTokenUsageStats {
            input_tokens: stats.input_tokens,
            output_tokens: stats.output_tokens,
            total_tokens: stats.total_tokens,
            cached_input_tokens: stats.cached_input_tokens,
            cache_creation_tokens: stats.cache_creation_tokens,
        })
    }

    async fn system_overview(&self, ctx: &Context<'_>) -> GqlResult<GqlSystemOverview> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let overview = state
            .services
            .admin
            .overview(&uid, "")
            .await
            .map_err(map_gql_error)?;
        Ok(GqlSystemOverview {
            active_conversations: overview.active_conversations as i32,
            key_memory_count: overview.key_memory_count as i32,
            recent_audit_events: overview.recent_audit_events as i32,
        })
    }

    // --- Memory / Workspace Admin Queries (`memory_admin.graphqls`) ---

    async fn workspace_directory(
        &self,
        ctx: &Context<'_>,
        user: Option<ID>,
        after: Option<String>,
        query: Option<String>,
        #[graphql(default = 50)] limit: i32,
    ) -> GqlResult<GqlWorkspaceDirectory> {
        let state = app_state(ctx)?;
        let user_id = state.default_admin_user_id(user.as_ref().map(|id| id.0.trim()));
        let page = state
            .services
            .identity
            .list_workspaces(WorkspaceQuery {
                user_id,
                after: after.unwrap_or_default(),
                query: query.unwrap_or_default(),
                limit: limit.max(1) as i64,
            })
            .await
            .map_err(map_gql_error)?;
        Ok(GqlWorkspaceDirectory {
            items: page.items.into_iter().map(Into::into).collect(),
            next_cursor: page.next_cursor,
            workspace_mode: page.workspace_mode,
        })
    }

    async fn workspace_integrations(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
    ) -> GqlResult<Vec<GqlIntegrationInfo>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let items = state
            .services
            .identity
            .list_integrations(&access.user_id, &access.workspace_id)
            .await
            .map_err(map_gql_error)?;
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn workspace_partitions(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
    ) -> GqlResult<Vec<GqlPartitionInfo>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let items = state
            .services
            .identity
            .list_partitions(&access.user_id, &access.workspace_id)
            .await
            .map_err(map_gql_error)?;
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn workspace_agent_grant(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        agent: ID,
    ) -> GqlResult<GqlGrantInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let grant = state
            .services
            .identity
            .get_grant(&access.user_id, &access.workspace_id, &agent.0)
            .await
            .map_err(map_gql_error)?;
        Ok(grant.into())
    }

    async fn workspace_agent_detail(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        agent: ID,
    ) -> GqlResult<GqlWorkspaceAgentDetail> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let detail = workspace_agent_detail(state, &access.user_id, &access.workspace_id, &agent.0)
            .await
            .map_err(map_gql_error)?;
        Ok(GqlWorkspaceAgentDetail {
            agent: detail.agent.into(),
            grant: detail.grant.into(),
            workspace: detail.workspace.into(),
            effective_capabilities: detail.effective_capabilities,
        })
    }

    async fn memory_control(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        _after: Option<String>,
        #[graphql(default = 50)] limit: i32,
    ) -> GqlResult<GqlMemoryControlInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let overview = state
            .services
            .memory_control
            .overview(&access, limit.max(1) as usize)
            .await
            .map_err(map_gql_error)?;
        Ok(overview.into())
    }

    async fn ingestion_progress(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlIngestionProgress> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let receipt = state
            .services
            .ingestion
            .get_receipt(&access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(receipt.into())
    }

    async fn source_detail(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlSourceDetail> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let source = state
            .services
            .ingestion
            .get_source(&access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(source.into())
    }

    async fn memory_record(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlMemoryRecord> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let doc = inspect_memory_record(state, &access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(doc.into())
    }

    async fn memory_candidates(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: Option<ID>,
        after: Option<String>,
    ) -> GqlResult<Vec<GqlCandidateRecord>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let mut items = state
            .services
            .lifecycle
            .list_candidates(&access, None, 200)
            .await
            .map_err(map_gql_error)?;
        if let Some(target_id) = id.map(|v| v.0).filter(|s| !s.trim().is_empty()) {
            items.retain(|c| c.id == target_id);
        } else if let Some(cursor) = after.filter(|s| !s.trim().is_empty())
            && let Some(pos) = items.iter().position(|c| c.id == cursor)
        {
            items = items.into_iter().skip(pos + 1).collect();
        }
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn memory_operation(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlLifecycleOperation> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let op = state
            .services
            .lifecycle
            .get_operation(&access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(op.into())
    }

    async fn memory_publications(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        after: Option<String>,
    ) -> GqlResult<Vec<GqlPublicationRecord>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let mut items = state
            .services
            .lifecycle
            .list_publications(&access, 200)
            .await
            .map_err(map_gql_error)?;
        if let Some(cursor) = after.filter(|s| !s.trim().is_empty())
            && let Some(pos) = items.iter().position(|p| p.id == cursor)
        {
            items = items.into_iter().skip(pos + 1).collect();
        }
        Ok(items.into_iter().map(Into::into).collect())
    }

    #[allow(clippy::too_many_arguments)]
    async fn memory_usage_report(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
        stage: Option<String>,
        strategy: Option<String>,
        status: Option<String>,
        model: Option<String>,
    ) -> GqlResult<GqlJson<Value>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let report = state
            .services
            .ai_usage
            .report(
                &access,
                AIUsageQuery {
                    workspace_id: access.workspace_id.clone(),
                    partition_id: access.partition_id.clone(),
                    since,
                    until,
                    stage: stage.unwrap_or_default(),
                    strategy: strategy.unwrap_or_default(),
                    status: status.unwrap_or_default(),
                    model: model.unwrap_or_default(),
                },
            )
            .await
            .map_err(map_gql_error)?;
        Ok(GqlJson(serde_json::to_value(report).unwrap_or(Value::Null)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn memory_background_usage(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        after: Option<String>,
        #[graphql(default = 50)] limit: i32,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
        stage: Option<String>,
        strategy: Option<String>,
        status: Option<String>,
        model: Option<String>,
    ) -> GqlResult<Vec<GqlBackgroundCall>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let items = state
            .services
            .ai_usage
            .list(
                &access,
                AIUsageQuery {
                    workspace_id: access.workspace_id.clone(),
                    partition_id: access.partition_id.clone(),
                    since,
                    until,
                    stage: stage.unwrap_or_default(),
                    strategy: strategy.unwrap_or_default(),
                    status: status.unwrap_or_default(),
                    model: model.unwrap_or_default(),
                },
                after.as_deref().unwrap_or(""),
                limit.max(1) as usize,
            )
            .await
            .map_err(map_gql_error)?;
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn workspace_memory_generations(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
    ) -> GqlResult<Vec<GqlMemoryGenerationInfo>> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let items = state
            .services
            .generations
            .list_generations(&access.user_id, &access.workspace_id, 100)
            .await
            .map_err(map_gql_error)?;
        Ok(items.into_iter().map(Into::into).collect())
    }

    async fn workspace_memory_capabilities(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
    ) -> GqlResult<GqlMemoryCapabilitiesInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let caps = state
            .services
            .lifecycle
            .probe(&access, &state.config.version);
        Ok(caps.into())
    }
}

// ---------------------------------------------------------------------------
// Mutation Root
// ---------------------------------------------------------------------------

pub struct MutationRoot;

#[Object]
impl MutationRoot {
    #[allow(clippy::too_many_arguments)]
    async fn update_user_setting(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "chatModel")] chat_model: Option<String>,
        #[graphql(name = "summaryModel")] summary_model: Option<String>,
        #[graphql(name = "analysisModel")] analysis_model: Option<String>,
        #[graphql(name = "embeddingModel")] embedding_model: Option<String>,
        #[graphql(name = "toolWriteEnabled")] tool_write_enabled: Option<bool>,
        #[graphql(name = "maxInjectionTokens")] max_injection_tokens: Option<i32>,
    ) -> GqlResult<GqlUserSetting> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let snap = state
            .services
            .settings
            .update_for_user(
                &uid,
                UserSettingsUpdate {
                    chat_model,
                    summary_model,
                    analysis_model,
                    embedding_model,
                    tool_write_enabled,
                    max_injection_tokens,
                    ..Default::default()
                },
            )
            .await
            .map_err(map_gql_error)?;
        record_admin_audit(
            state,
            "update_user_setting",
            "user_setting",
            &uid,
            HashMap::new(),
        )
        .await;
        Ok(snap.into())
    }

    async fn create_key_memory(
        &self,
        ctx: &Context<'_>,
        key: String,
        value: String,
        category: Option<String>,
    ) -> GqlResult<GqlKeyMemory> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let existing = state
            .services
            .memory
            .get_key_memory(&uid, "", &key)
            .await
            .map_err(map_gql_error)?;
        let action = if existing.is_some() {
            "update_key_memory"
        } else {
            "create_key_memory"
        };
        let saved = state
            .services
            .memory
            .upsert_key_memory(KeyMemory {
                user_id: uid,
                key: key.clone(),
                value,
                category: category.unwrap_or_default(),
                source: "graphql".into(),
                ..Default::default()
            })
            .await
            .map_err(map_gql_error)?;
        let mut payload = HashMap::new();
        payload.insert("key".into(), Value::String(key));
        record_admin_audit(state, action, "key_memory", &saved.id, payload).await;
        Ok(saved.into())
    }

    async fn update_key_memory(
        &self,
        ctx: &Context<'_>,
        id: ID,
        value: String,
    ) -> GqlResult<GqlKeyMemory> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let mut item = find_key_memory_by_id(state, &uid, "", &id.0)
            .await
            .map_err(map_gql_error)?;
        item.value = value;
        item.source = "graphql".into();
        let updated = state
            .services
            .memory
            .upsert_key_memory(item)
            .await
            .map_err(map_gql_error)?;
        let mut payload = HashMap::new();
        payload.insert("key".into(), Value::String(updated.key.clone()));
        record_admin_audit(
            state,
            "update_key_memory",
            "key_memory",
            &updated.id,
            payload,
        )
        .await;
        Ok(updated.into())
    }

    async fn delete_key_memory(&self, ctx: &Context<'_>, id: ID) -> GqlResult<bool> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let item = find_key_memory_by_id(state, &uid, "", &id.0)
            .await
            .map_err(map_gql_error)?;
        state
            .services
            .memory
            .delete_key_memory(&uid, &item.workspace_id, &item.key)
            .await
            .map_err(map_gql_error)?;
        let mut payload = HashMap::new();
        payload.insert("key".into(), Value::String(item.key));
        record_admin_audit(state, "delete_key_memory", "key_memory", &item.id, payload).await;
        Ok(true)
    }

    async fn update_memory_summary(
        &self,
        ctx: &Context<'_>,
        id: ID,
        summary: String,
    ) -> GqlResult<GqlMemorySummary> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let doc = state
            .services
            .memory
            .update_document(&uid, &id.0, MemoryType::Summary, &summary)
            .await
            .map_err(map_gql_error)?;
        record_admin_audit(
            state,
            "update_memory_summary",
            "memory_summary",
            &doc.id,
            HashMap::new(),
        )
        .await;
        Ok(doc.into())
    }

    async fn update_impression(
        &self,
        ctx: &Context<'_>,
        id: ID,
        description: String,
    ) -> GqlResult<GqlImpression> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let doc = state
            .services
            .memory
            .update_document(&uid, &id.0, MemoryType::Impression, &description)
            .await
            .map_err(map_gql_error)?;
        record_admin_audit(
            state,
            "update_impression",
            "impression",
            &doc.id,
            HashMap::new(),
        )
        .await;
        Ok(GqlImpression {
            id: ID(doc.id),
            description: doc.content,
        })
    }

    async fn update_fact(&self, ctx: &Context<'_>, id: ID, content: String) -> GqlResult<GqlFact> {
        let state = app_state(ctx)?;
        let uid = current_user_id(ctx);
        let doc = state
            .services
            .memory
            .update_document(&uid, &id.0, MemoryType::Fact, &content)
            .await
            .map_err(map_gql_error)?;
        record_admin_audit(state, "update_fact", "fact", &doc.id, HashMap::new()).await;
        Ok(doc.into())
    }

    async fn requeue_conversation_analysis(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "conversationID")] conversation_id: ID,
    ) -> GqlResult<bool> {
        let state = app_state(ctx)?;
        let publisher = state
            .task_publisher
            .as_ref()
            .ok_or_else(|| Error::new("task publisher not configured"))?;
        let uid = current_user_id(ctx);
        let mut payload = HashMap::new();
        payload.insert("user_id".into(), Value::String(uid));
        payload.insert(
            "conversation_id".into(),
            Value::String(conversation_id.0.clone()),
        );
        payload.insert("summary_ids".into(), Value::Array(Vec::new()));
        publisher
            .publish(TaskMessage {
                task_type: "analysis.extract".into(),
                queue: "low".into(),
                unique_key: format!("analysis.extract:{}:manual", conversation_id.0),
                payload,
            })
            .await
            .map_err(map_gql_error)?;
        record_admin_audit(
            state,
            "requeue_conversation_analysis",
            "conversation",
            &conversation_id.0,
            HashMap::new(),
        )
        .await;
        Ok(true)
    }

    // --- Memory / Workspace Admin Mutations (`memory_admin.graphqls`) ---

    async fn reconcile_background_usage(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlBackgroundCall> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let call = state
            .services
            .ai_usage
            .reconcile(&access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(call.into())
    }

    async fn create_workspace(
        &self,
        ctx: &Context<'_>,
        input: WorkspaceCreateInput,
    ) -> GqlResult<GqlWorkspaceInfo> {
        let state = app_state(ctx)?;
        let ws = state
            .services
            .identity
            .create_workspace(Workspace {
                user_id: input.user_id.0,
                name: input.name,
                kind: input.kind,
                capabilities: input.capabilities.unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(map_gql_error)?;
        Ok(ws.into())
    }

    async fn update_workspace_policy(
        &self,
        ctx: &Context<'_>,
        input: WorkspacePolicyInput,
    ) -> GqlResult<GqlWorkspaceInfo> {
        let state = app_state(ctx)?;
        let ws = state
            .services
            .identity
            .update_workspace(
                Workspace {
                    id: input.id.0,
                    user_id: input.user_id.0,
                    name: input.name,
                    capabilities: input.capabilities,
                    ..Default::default()
                },
                input.policy_version,
            )
            .await
            .map_err(map_gql_error)?;
        Ok(ws.into())
    }

    async fn configure_integration(
        &self,
        ctx: &Context<'_>,
        input: GqlIntegrationInput,
    ) -> GqlResult<GqlIntegrationInfo> {
        let state = app_state(ctx)?;
        let item = state
            .services
            .identity
            .create_integration(Integration {
                id: input.id.map(|v| v.0).unwrap_or_default(),
                user_id: input.user_id.0,
                workspace_id: input.workspace_id.0,
                name: input.name,
                kind: input.kind,
                external_space_id: input.external_space_id,
                agent_id: input.agent_id.0,
                allowed_event_types: input.allowed_event_types,
                revision: input.revision,
            })
            .await
            .map_err(map_gql_error)?;
        Ok(item.into())
    }

    async fn configure_partition(
        &self,
        ctx: &Context<'_>,
        input: GqlPartitionInput,
    ) -> GqlResult<GqlPartitionInfo> {
        let state = app_state(ctx)?;
        let id_str = input.id.map(|v| v.0).unwrap_or_default();
        let audience: Vec<String> = input.audience_actor_ids.into_iter().map(|v| v.0).collect();
        let item = if !id_str.trim().is_empty() && input.revision >= 1 {
            state
                .services
                .identity
                .update_partition_audience(
                    &input.user_id.0,
                    &input.workspace_id.0,
                    &id_str,
                    input.revision,
                    audience,
                )
                .await
                .map_err(map_gql_error)?
        } else {
            state
                .services
                .identity
                .create_partition(Partition {
                    id: id_str,
                    user_id: input.user_id.0,
                    workspace_id: input.workspace_id.0,
                    agent_id: input.agent_id.0,
                    audience_actor_ids: audience,
                    revision: input.revision,
                })
                .await
                .map_err(map_gql_error)?
        };
        Ok(item.into())
    }

    async fn set_workspace_agent_grant(
        &self,
        ctx: &Context<'_>,
        input: GqlGrantInput,
    ) -> GqlResult<GqlGrantInfo> {
        let state = app_state(ctx)?;
        let grant = state
            .services
            .identity
            .set_grant(WorkspaceGrant {
                user_id: input.user_id.0,
                workspace_id: input.workspace_id.0,
                agent_id: input.agent_id.0,
                capabilities: input.capabilities,
                revision: input.revision,
            })
            .await
            .map_err(map_gql_error)?;
        Ok(grant.into())
    }

    async fn create_workspace_agent(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        name: String,
        capabilities: Vec<String>,
    ) -> GqlResult<GqlWorkspaceAgent> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let detail = state
            .services
            .identity
            .create_agent(
                &access.user_id,
                &name,
                Some(&access.workspace_id),
                Some(capabilities),
            )
            .await
            .map_err(map_gql_error)?;
        Ok(detail.agent.into())
    }

    async fn propose_memory(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        input: GqlCandidateProposal,
    ) -> GqlResult<GqlCandidateRecord> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let cand = state
            .services
            .lifecycle
            .propose(
                &access,
                CandidateInput {
                    kind: input.kind,
                    content: input.content,
                    partition_id: input.partition_id.map(|v| v.0).unwrap_or_default(),
                    subject_actor_ids: input.subject_actor_ids.into_iter().map(|v| v.0).collect(),
                    source_refs: input.source_refs.into_iter().map(Into::into).collect(),
                    target_node_id: input.target_node_id.map(|v| v.0).unwrap_or_default(),
                    target_revision: input.target_revision.unwrap_or(0),
                },
            )
            .await
            .map_err(map_gql_error)?;
        Ok(cand.into())
    }

    async fn review_memory_candidate(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
        #[graphql(name = "expected_revision")] expected_revision: i64,
        decision: String,
        #[graphql(name = "confirmed_kind")] _confirmed_kind: Option<String>,
    ) -> GqlResult<GqlCandidateRecord> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let cand = state
            .services
            .lifecycle
            .decide(&access, &id.0, expected_revision, &decision)
            .await
            .map_err(map_gql_error)?;
        Ok(cand.into())
    }

    async fn forget_memory(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        selector: GqlEraseSelector,
        #[graphql(name = "idempotency_key")] idempotency_key: String,
    ) -> GqlResult<GqlLifecycleOperation> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let op = state
            .services
            .lifecycle
            .forget(&access, selector.into(), &idempotency_key)
            .await
            .map_err(map_gql_error)?;
        Ok(op.into())
    }

    async fn retract_sources(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        selector: GqlEraseSelector,
        #[graphql(name = "idempotency_key")] idempotency_key: String,
    ) -> GqlResult<GqlLifecycleOperation> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let op = state
            .services
            .lifecycle
            .retract(&access, selector.into(), &idempotency_key)
            .await
            .map_err(map_gql_error)?;
        Ok(op.into())
    }

    async fn export_memory(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        #[graphql(name = "idempotency_key")] idempotency_key: String,
    ) -> GqlResult<GqlLifecycleOperation> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let op = state
            .services
            .lifecycle
            .export(&access, &idempotency_key)
            .await
            .map_err(map_gql_error)?;
        Ok(op.into())
    }

    async fn publish_memory(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        input: GqlPublicationProposal,
    ) -> GqlResult<GqlPublicationRecord> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let actor_mapping = match input.actor_mapping {
            Some(GqlJson(val)) if !val.is_null() => {
                serde_json::from_value::<HashMap<String, String>>(val).map_err(|_| {
                    map_gql_error(DomainError::Validation("invalid actor_mapping".into()))
                })?
            }
            _ => HashMap::new(),
        };
        let pub_rec = state
            .services
            .lifecycle
            .publish(
                &access,
                PublicationInput {
                    source_node_id: input.source_node_id.0,
                    source_revision: input.source_revision,
                    target_workspace_id: input.target_workspace_id.0,
                    target_partition_id: input.target_partition_id.map(|v| v.0).unwrap_or_default(),
                    actor_mapping,
                    replaces_publication_id: input
                        .replaces_publication_id
                        .map(|v| v.0)
                        .unwrap_or_default(),
                    expected_publication_revision: input.expected_publication_revision.unwrap_or(0),
                },
            )
            .await
            .map_err(map_gql_error)?;
        Ok(pub_rec.into())
    }

    async fn retract_memory_publication(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
        #[graphql(name = "expected_revision")] _expected_revision: i64,
    ) -> GqlResult<GqlPublicationRecord> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let op_id = format!("op-retract-{}", Uuid::new_v4());
        let pub_rec = state
            .services
            .lifecycle
            .retract_publication(&access, &id.0, &op_id)
            .await
            .map_err(map_gql_error)?;
        Ok(pub_rec.into())
    }

    async fn replay_memory_job(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<bool> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        state
            .services
            .memory_control
            .replay_job(&access, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(true)
    }

    async fn rebuild_workspace_memory(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        #[graphql(name = "embedding_model")] embedding_model: Option<String>,
        #[graphql(name = "activate_on_success", default = true)] activate_on_success: bool,
    ) -> GqlResult<GqlMemoryGenerationInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let (generation, _) = state
            .services
            .generations
            .create_rebuild(CreateRebuildInput {
                user_id: access.user_id,
                workspace_id: access.workspace_id,
                scope: "workspace".into(),
                conversation_id: String::new(),
                embedding_model: embedding_model.unwrap_or_default(),
                structure_version: 0,
                embedding_version: 0,
                activate_on_success,
            })
            .await
            .map_err(map_gql_error)?;
        Ok(generation.into())
    }

    async fn activate_workspace_generation(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlMemoryGenerationInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let generation = state
            .services
            .generations
            .activate_generation(&access.user_id, &access.workspace_id, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(generation.into())
    }

    async fn discard_workspace_generation(
        &self,
        ctx: &Context<'_>,
        scope: WorkspaceScopeInput,
        id: ID,
    ) -> GqlResult<GqlMemoryGenerationInfo> {
        let state = app_state(ctx)?;
        let access = resolve_admin_scope(state, &scope).await?;
        let generation = discard_generation(state, &access.user_id, &access.workspace_id, &id.0)
            .await
            .map_err(map_gql_error)?;
        Ok(generation.into())
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() { None } else { Some(s) }
}
