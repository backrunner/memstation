use std::collections::HashMap;

use chrono::{DateTime, Utc};
use memstation_domain::{
    ForgetSelector, MemoryType, MessagePart, MessagePartArtifact, Mode, Protocol, Provider,
    UnifiedMessage, UsageRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stored API key record matching `api_keys` (including agent & workspace scope columns).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct APIKeyRecord {
    pub id: String,
    pub user_id: String,
    pub agent_id: String,
    pub default_workspace_id: String,
    pub name: String,
    pub prefix: String,
    pub hash: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub capability_ceiling: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored upstream provider credentials matching `provider_credentials` (`(scope, provider)` PK).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProviderCredentialRecord {
    pub scope: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub encrypted_api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Runtime system configuration row matching `system_settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemSettingRecord {
    pub id: String,
    pub default_provider: Option<String>,
    pub internal_default_provider: Option<String>,
    pub vector_store_backend: Option<String>,
    pub conversation_timeout_seconds: Option<i32>,
    pub provider_timeout_seconds: Option<i32>,
    pub message_threshold: Option<i32>,
    pub token_threshold: Option<i32>,
    pub max_context_tokens: Option<i32>,
    pub max_injection_tokens: Option<i32>,
    pub memory_relation_max_hops: Option<i32>,
    pub memory_relation_hop_decay_lambda: Option<f64>,
    pub memory_relation_hop_decay_exponent: Option<f64>,
    pub rerank_model: Option<String>,
    pub rerank_candidate_multiplier: Option<i32>,
    pub rerank_min_candidates: Option<i32>,
    pub rerank_max_candidates: Option<i32>,
    pub rate_limit_rps: Option<i32>,
    pub rate_limit_burst: Option<i32>,
    pub cache_ttl_seconds: Option<i32>,
    pub cors_allowed_origins: Option<Vec<String>>,
    pub session_cookie_cross_site: Option<bool>,
    pub multimodal_enabled: Option<bool>,
    pub multimodal_storage_backend: Option<String>,
    pub multimodal_storage_local_root: Option<String>,
    pub multimodal_storage_bucket: Option<String>,
    pub multimodal_extract_image_model: Option<String>,
    pub multimodal_extract_audio_model: Option<String>,
    pub multimodal_extract_video_model: Option<String>,
    pub multimodal_extract_file_model: Option<String>,
    pub multimodal_audio_transcription_enabled: Option<bool>,
    pub multimodal_video_frame_sampling_enabled: Option<bool>,
    pub multimodal_max_asset_bytes: Option<i64>,
    pub multimodal_allowed_mime_types: Option<Vec<String>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Default for SystemSettingRecord {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            id: "default".into(),
            default_provider: None,
            internal_default_provider: None,
            vector_store_backend: None,
            conversation_timeout_seconds: None,
            provider_timeout_seconds: None,
            message_threshold: None,
            token_threshold: None,
            max_context_tokens: None,
            max_injection_tokens: None,
            memory_relation_max_hops: None,
            memory_relation_hop_decay_lambda: None,
            memory_relation_hop_decay_exponent: None,
            rerank_model: None,
            rerank_candidate_multiplier: None,
            rerank_min_candidates: None,
            rerank_max_candidates: None,
            rate_limit_rps: None,
            rate_limit_burst: None,
            cache_ttl_seconds: None,
            cors_allowed_origins: None,
            session_cookie_cross_site: None,
            multimodal_enabled: None,
            multimodal_storage_backend: None,
            multimodal_storage_local_root: None,
            multimodal_storage_bucket: None,
            multimodal_extract_image_model: None,
            multimodal_extract_audio_model: None,
            multimodal_extract_video_model: None,
            multimodal_extract_file_model: None,
            multimodal_audio_transcription_enabled: None,
            multimodal_video_frame_sampling_enabled: None,
            multimodal_max_asset_bytes: None,
            multimodal_allowed_mime_types: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// Stored token usage row matching `token_usages`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TokenUsageRecord {
    pub id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    pub input_tokens: i32,
    pub output_tokens: i32,
    pub total_tokens: i32,
    #[serde(default)]
    pub cached_input_tokens: i32,
    #[serde(default)]
    pub cache_creation_tokens: i32,
    #[serde(default)]
    pub cost: f64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TokenUsageRecord {
    pub(crate) fn for_exchange(conv: &memstation_domain::ConversationRecord) -> Option<Self> {
        let response = conv.response.as_ref()?;
        let usage = &response.usage;
        if *usage == UsageRecord::default() {
            return None;
        }
        let now = Utc::now();
        Some(Self {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: conv.user_id.clone(),
            workspace_id: conv.workspace_id.clone(),
            conversation_id: conv.conversation_id.clone(),
            provider: response.provider.as_str().to_string(),
            model: response.model.clone(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            cost: 0.0,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Stored blob metadata row matching `blob_objects`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BlobObject {
    pub blob_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub storage_backend: String,
    #[serde(default)]
    pub storage_key: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub original_filename: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Embedding vector upsert payload for `VectorStore`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct VectorUpsert {
    #[serde(default)]
    pub embedding_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub generation_id: String,
    pub node_id: String,
    pub node_type: MemoryType,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default = "default_embedding_version")]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub content_hash: String,
    pub vector: Vec<f32>,
}

fn default_embedding_version() -> i32 {
    1
}

/// Similarity search request for `VectorStore`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct VectorSearchInput {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default = "default_embedding_version")]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub allowed_types: Vec<MemoryType>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub topics: Vec<String>,
    pub query_vector: Vec<f32>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
}

/// Scoped inverted-BM25 lexical search request for `MemoryRepository`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LexicalSearchInput {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub generation_id: String,
    pub query: String,
    #[serde(default = "default_lexical_limit")]
    pub limit: usize,
    #[serde(default)]
    pub allowed_types: Vec<MemoryType>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub topics: Vec<String>,
}

fn default_lexical_limit() -> usize {
    20
}

fn default_top_k() -> usize {
    10
}

/// Similarity search hit returned by `VectorStore`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct VectorSearchResult {
    pub node_id: String,
    pub node_type: MemoryType,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub score: f64,
}

/// Matched entity node from canonical name / alias lookup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EntityNameMatch {
    pub node_id: String,
    pub entity_id: String,
    pub canonical_name: String,
    pub matched_name: String,
    pub score: f64,
}

/// Query parameters for searching key memories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyMemoryQuery {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub limit: usize,
}

/// Stored keyword record matching `memory_keywords`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryKeywordRecord {
    pub id: String,
    pub user_id: String,
    pub summary_id: String,
    pub keyword: String,
    pub weight: f64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input to mark a conversation finalized (and optionally enqueue outbox work).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConversationFinalizeInput {
    /// Recheck the observed revision while locking the row for explicit finalization.
    #[serde(default)]
    pub expected_revision: Option<i64>,
    /// A timeout scan must not close a conversation that has since received traffic.
    #[serde(default)]
    pub idle_before: Option<DateTime<Utc>>,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub finalize_status: String,
    #[serde(default)]
    pub reason: String,
}

/// Input to update conversation pipeline statuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConversationStateUpdate {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis_status: Option<String>,
}

/// Retained conversation source snapshot matching `memory_source_snapshots` + `memory_source_messages`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemorySourceSnapshot {
    pub snapshot_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    pub conversation_id: String,
    pub snapshot_version: i32,
    pub source_hash: String,
    pub request_format: Protocol,
    pub upstream_provider: Provider,
    pub mode: Mode,
    pub finalize_status: String,
    #[serde(default = "default_active")]
    pub content_status: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default)]
    pub usage: UsageRecord,
    pub message_count: i32,
    #[serde(default)]
    pub message_parts: Vec<MessagePart>,
    #[serde(default)]
    pub part_artifacts: Vec<MessagePartArtifact>,
    #[serde(default)]
    pub messages: Vec<UnifiedMessage>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_active() -> String {
    "active".into()
}

/// Link between a `MemoryGeneration` and a `MemorySourceSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryGenerationSource {
    pub id: String,
    pub generation_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    pub snapshot_id: String,
    pub conversation_id: String,
    pub source_hash: String,
    pub status: String,
    #[serde(default)]
    pub last_error: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<DateTime<Utc>>,
}

/// Carry-forward record matching `memory_generation_carries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryGenerationCarry {
    pub id: String,
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    pub generation_id: String,
    pub node_id: String,
    pub source_generation_id: String,
    pub source_revision: i64,
    pub embedding_revision: i64,
    pub status: String,
    #[serde(default)]
    pub last_error: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Actor entity matching `actors`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ActorRecord {
    pub id: String,
    pub user_id: String,
    pub kind: String,
    pub display_name: String,
    pub status: String,
    pub revision: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Lifecycle tombstone matching `memory_tombstones`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryTombstone {
    pub id: String,
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    pub operation_id: String,
    pub target_type: String,
    pub target_id: String,
    pub cutoff: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Embedding index profile matching `embedding_index_profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmbeddingIndexProfile {
    pub id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub generation_id: String,
    pub embedding_version: i32,
    pub model_version: String,
    pub dimensions: i32,
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Durable deletion intent recorded in the HMAC-chained deletion journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeletionIntent {
    #[serde(default)]
    pub request_hash: String,
    pub operation_id: String,
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub selector: ForgetSelector,
    #[serde(default)]
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub blob_ids: Vec<String>,
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub conversation_ids: Vec<String>,
    pub cutoff: DateTime<Utc>,
}

/// Authenticated entry in the append-only deletion journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeletionEntry {
    pub sequence: i64,
    pub previous: String,
    pub digest: String,
    pub intent: DeletionIntent,
}

/// Summary of a SQL migration run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MigrationReport {
    pub applied: Vec<String>,
    pub skipped: Vec<String>,
}

/// User-level setting record extended with DB-only columns (embedding_base_url,
/// embedding_api_key_encrypted, retain_source_materials) mapped smoothly via `UserSetting.extra`.
pub fn retain_source_materials_from_setting(setting: &memstation_domain::UserSetting) -> bool {
    setting
        .extra
        .get("retain_source_materials")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}
