use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::DomainError;
use crate::gateway::{
    MEMORY_RELATION_CONTRADICTS, MEMORY_RELATION_DEPENDS_ON, MEMORY_RELATION_DERIVED_FROM,
    MEMORY_RELATION_MENTIONS_ENTITY, MEMORY_RELATION_PRODUCED_ARTIFACT,
    MEMORY_RELATION_RESULTED_IN, MEMORY_RELATION_SUPPORTS, MEMORY_RELATION_USED_TOOL, MemoryType,
};
use crate::ingestion::SourceRef;
use crate::temporal::TimeTier;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FactLineage {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fact_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lineage_group_id: String,
    #[serde(default)]
    pub revision_seq: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generation_id: String,
    #[serde(default)]
    pub lineage_path: Vec<String>,
    #[serde(default)]
    pub superseded_alias_node_ids: Vec<String>,
    #[serde(default)]
    pub revision_depth: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub current_head_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RelatedMemory {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub document_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub document_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relation_type: String,
    #[serde(default)]
    pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryEvidence {
    pub id: String,
    pub generation_id: String,
    pub user_id: String,
    pub node_id: String,
    pub conversation_id: String,
    pub sequence_num: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artifact_id: String,
    #[serde(default)]
    pub page_index: i32,
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excerpt_text: String,
    #[serde(default)]
    pub weight: f64,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryDocument {
    pub id: String,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generation_id: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    #[serde(rename = "type")]
    pub memory_type: MemoryType,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub visibility: String,
    pub content: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub effective_score: f64,
    #[serde(default = "default_one")]
    pub importance: f64,
    #[serde(default = "default_one")]
    pub decay_factor: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub time_tier: TimeTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<RelatedMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<FactLineage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subject_actor_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidences: Vec<MemoryEvidence>,
    #[serde(default)]
    pub revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

fn default_one() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryRelation {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub generation_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub src_node_id: String,
    pub dst_node_id: String,
    pub relation_type: String,
    #[serde(default = "default_one")]
    pub weight: f64,
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

impl MemoryRelation {
    pub fn confidence(&self) -> f64 {
        let Some(val) = self.metadata.get("confidence") else {
            return 1.0;
        };
        let Some(c) = val.as_f64() else {
            return 0.0;
        };
        if !c.is_finite() {
            return 0.0;
        }
        c.clamp(0.0, 1.0)
    }

    pub fn destination(&self, from: &str, mode: &str) -> Option<&str> {
        if mode == "dependencies" {
            return (from == self.src_node_id).then_some(self.dst_node_id.as_str());
        }
        if mode == "dependents" {
            return (from == self.dst_node_id).then_some(self.src_node_id.as_str());
        }
        if (mode.is_empty() || mode == "neighborhood")
            && (self.relation_type == MEMORY_RELATION_DEPENDS_ON
                || self.relation_type == MEMORY_RELATION_RESULTED_IN)
        {
            return (from == self.src_node_id).then_some(self.dst_node_id.as_str());
        }
        if from == self.src_node_id {
            Some(self.dst_node_id.as_str())
        } else if from == self.dst_node_id {
            Some(self.src_node_id.as_str())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct KeyMemory {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_confirmed_at: Option<DateTime<Utc>>,
    #[serde(default = "default_one")]
    pub importance: f64,
    #[serde(default = "default_one")]
    pub decay_factor: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub time_tier: TimeTier,
    #[serde(default)]
    pub effective_score: f64,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EntityRecallDiagnostics {
    pub status: String,
    pub cache_hit: bool,
    pub query_entities: i32,
    pub matched_nodes: i32,
    pub latency_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StreamWatermark {
    pub stream_id: String,
    pub partition_id: String,
    pub generation_id: String,
    pub accepted: i64,
    pub indexed: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RecallProviderCall {
    pub call_id: String,
    pub role: String,
    pub provider_request_id: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RecallTrace {
    #[serde(default)]
    pub watermarks: Vec<StreamWatermark>,
    #[serde(default)]
    pub watermarks_partial: bool,
    #[serde(default)]
    pub provider_calls: Vec<RecallProviderCall>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub query_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_request_id: String,
    #[serde(default)]
    pub latency_ms: i64,
    #[serde(default)]
    pub returned_count: i32,
    #[serde(default)]
    pub eligible_count: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub score_definition: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_code: String,
    #[serde(default)]
    pub degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SearchInput {
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub query_id: String,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    #[serde(default)]
    pub include_conversation: bool,
    #[serde(default = "default_true")]
    pub include_segments: bool,
    #[serde(default)]
    pub memory_types: Vec<MemoryType>,
    #[serde(default)]
    pub time_tiers: Vec<TimeTier>,
    #[serde(default)]
    pub date_from: Option<DateTime<Utc>>,
    #[serde(default)]
    pub date_to: Option<DateTime<Utc>>,
    #[serde(default)]
    pub min_score: f64,
    #[serde(default)]
    pub as_of: Option<DateTime<Utc>>,
    #[serde(default)]
    pub known_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub relation_mode: String,
    #[serde(default)]
    pub entity_scope: String,
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub topics: Vec<String>,
}

fn default_top_n() -> usize {
    10
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SearchResult {
    pub memories: Vec<MemoryDocument>,
    pub total: usize,
    #[serde(default)]
    pub query_embedding_tokens: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_trace: Option<RecallTrace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_recall: Option<EntityRecallDiagnostics>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct KeywordMatch {
    pub node_id: String,
    pub score: f64,
    pub matched_terms: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct VectorMatch {
    pub node_id: String,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RelationQuery {
    pub workspace_id: String,
    pub user_id: String,
    pub generation_id: String,
    pub node_ids: Vec<String>,
    pub max_hops: usize,
    pub max_edges_per_node: usize,
    pub max_edges: usize,
    pub max_nodes: usize,
    pub timeout_ms: u64,
    pub min_weight: f64,
    pub mode: String,
}

impl RelationQuery {
    pub fn normalized(mut self) -> Self {
        self.max_hops = bounded_graph_usize(self.max_hops, 2, 4);
        self.max_edges_per_node = bounded_graph_usize(self.max_edges_per_node, 24, 64);
        self.max_edges = bounded_graph_usize(self.max_edges, 256, 1024);
        self.max_nodes = bounded_graph_usize(self.max_nodes, 128, 512);
        if self.timeout_ms == 0 {
            self.timeout_ms = 150;
        }
        self.timeout_ms = self.timeout_ms.min(1000);
        if self.min_weight <= 0.0 {
            self.min_weight = 0.05;
        }
        if self.mode.is_empty() {
            self.mode = "neighborhood".into();
        }
        self
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
}

fn bounded_graph_usize(value: usize, fallback: usize, ceiling: usize) -> usize {
    if value == 0 {
        fallback
    } else {
        value.min(ceiling)
    }
}

pub fn validate_relation_mode(mode: &str) -> Result<(), DomainError> {
    match mode {
        "" | "neighborhood" | "evidence" | "dependencies" | "dependents" | "conflicts"
        | "entity_mentions" => Ok(()),
        _ => Err(DomainError::Validation(format!(
            "invalid relation_mode {mode:?}"
        ))),
    }
}

pub fn relation_types_for_mode(mode: &str) -> Vec<&'static str> {
    match mode {
        "entity_mentions" => vec![MEMORY_RELATION_MENTIONS_ENTITY],
        "evidence" => vec![
            MEMORY_RELATION_SUPPORTS,
            MEMORY_RELATION_DERIVED_FROM,
            "summarized_into",
        ],
        "dependencies" | "dependents" => vec![MEMORY_RELATION_DEPENDS_ON],
        "conflicts" => vec![MEMORY_RELATION_CONTRADICTS],
        _ => vec![
            MEMORY_RELATION_DERIVED_FROM,
            MEMORY_RELATION_MENTIONS_ENTITY,
            MEMORY_RELATION_USED_TOOL,
            MEMORY_RELATION_PRODUCED_ARTIFACT,
            MEMORY_RELATION_RESULTED_IN,
            MEMORY_RELATION_DEPENDS_ON,
            MEMORY_RELATION_SUPPORTS,
            "summarized_into",
            "promoted_to_key_memory",
            "related_to",
        ],
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RecallPath {
    pub seed_node_id: String,
    pub node_ids: Vec<String>,
    pub relation_ids: Vec<String>,
    pub relation_types: Vec<String>,
    pub contribution: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EntityAlias {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    pub id: String,
    pub user_id: String,
    pub generation_id: String,
    pub scope: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_node_id: String,
    pub target_node_id: String,
    pub status: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl EntityAlias {
    pub fn normalize(value: &str) -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if self.user_id.is_empty()
            || self.generation_id.is_empty()
            || self.target_node_id.is_empty()
            || Self::normalize(&self.alias).is_empty()
            || self.reason.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "entity alias requires user, generation, alias, target and reason".into(),
            ));
        }
        if self.source_node_id == self.target_node_id {
            return Err(DomainError::Validation(
                "entity cannot merge into itself".into(),
            ));
        }
        if self.alias.len() > 256 || self.scope.len() > 256 || self.reason.len() > 2000 {
            return Err(DomainError::Validation(
                "entity alias exceeds field limit".into(),
            ));
        }
        match self.status.as_str() {
            "candidate" | "confirmed" | "revoked" => Ok(()),
            _ => Err(DomainError::Validation(
                "invalid entity alias status".into(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryGeneration {
    pub generation_id: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    pub status: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    pub is_active: bool,
    pub structure_version: i32,
    pub embedding_version: i32,
    pub embedding_model: String,
    pub activate_on_success: bool,
    pub source_count: i32,
    pub processed_count: i32,
    pub embedding_count: i32,
    pub failure_count: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_at: Option<DateTime<Utc>>,
}

impl MemoryGeneration {
    pub fn can_activate(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "activated")
            && self.failure_count == 0
            && self.processed_count == self.source_count
    }

    /// Shared by on-disk stores and a stateless reader of the initial generation.
    pub fn initial_id(workspace: &str) -> String {
        format!("gen:current:{}", workspace.trim())
    }

    /// Initial materializations own their native identifiers. Further generations
    /// need disjoint primary keys, even when replaying identical conversations.
    pub fn scoped_id(generation: &str, local_id: String) -> String {
        if generation.starts_with("gen:current:") {
            local_id
        } else {
            format!("g:{}:{generation}:{local_id}", generation.len())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProcessingPolicy {
    pub entity_recall_timeout_ms: i64,
    pub strategy: String,
    pub model: String,
    pub revision: String,
    pub splitter: String,
    pub threshold: f64,
    pub audit_rate: f64,
    pub max_semantic_bytes: i64,
    pub identity: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryJob {
    pub id: String,
    pub queue: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub operation_id: String,
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    pub task_type: String,
    pub status: String,
    pub attempt: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<DateTime<Utc>>,
    pub generation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceSummary {
    pub id: String,
    pub revision: i64,
    pub speaker_actor_id: String,
    pub status: String,
}

/// Canonical controlled facet taxonomy for structured facts.
///
/// Facts remain in one unified relational & vector store (never sharded by topic);
/// `category` provides one stable primary facet while multi-label `topics` capture
/// cross-cutting themes without hard-routing recall loss.
pub const FACT_CATEGORIES: &[&str] = &[
    "identity",
    "preference",
    "relationship",
    "work",
    "health",
    "schedule",
    "location",
    "travel",
    "skill",
    "finance",
    "opinion",
    "event",
    "general",
];

/// Parses a fact category strictly against [`FACT_CATEGORIES`] (case/whitespace normalized).
pub fn parse_fact_category(raw: &str) -> Option<&'static str> {
    let normalized = raw.trim().to_ascii_lowercase();
    FACT_CATEGORIES.iter().copied().find(|&c| c == normalized)
}

/// Normalizes a free-form or controlled category label for filtering and indexing.
pub fn normalize_category_filter(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Normalizes a single topic tag to lowercase trimmed snake/token form (max 64 chars).
pub fn normalize_topic_tag(raw: &str) -> String {
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len().min(64));
    let mut last_sep = false;
    for ch in trimmed.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            last_sep = false;
        } else if (ch.is_whitespace() || matches!(ch, '/' | '.' | ':'))
            && !last_sep
            && !out.is_empty()
        {
            out.push('_');
            last_sep = true;
        }
        if out.chars().count() >= 64 {
            break;
        }
    }
    out.trim_matches('_').to_string()
}

/// Normalizes, deduplicates, and caps a slice of topic tags (max 8 unique tags).
pub fn normalize_topics<I, S>(items: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let tag = normalize_topic_tag(item.as_ref());
        if !tag.is_empty() && seen.insert(tag.clone()) {
            out.push(tag);
            if out.len() >= 8 {
                break;
            }
        }
    }
    out
}

/// Extracts a normalized lowercase category string from document metadata.
pub fn extract_doc_category(metadata: &HashMap<String, Value>) -> String {
    metadata
        .get("category")
        .and_then(Value::as_str)
        .map(normalize_category_filter)
        .unwrap_or_default()
}

/// Extracts normalized multi-label topic tags from document metadata (`metadata.topics`).
pub fn extract_doc_topics(metadata: &HashMap<String, Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = metadata.get("topics") else {
        return Vec::new();
    };
    normalize_topics(arr.iter().filter_map(Value::as_str))
}

fn meta_str(metadata: &HashMap<String, Value>, key: &str) -> String {
    metadata
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn meta_str_vec(metadata: &HashMap<String, Value>, key: &str) -> Vec<String> {
    let Some(Value::Array(arr)) = metadata.get(key) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn format_validity_window(
    valid_from: Option<DateTime<Utc>>,
    valid_to: Option<DateTime<Utc>>,
) -> String {
    match (valid_from, valid_to) {
        (Some(from), Some(to)) => {
            format!("{}..{}", from.format("%Y-%m-%d"), to.format("%Y-%m-%d"))
        }
        (Some(from), None) => format!("{}..", from.format("%Y-%m-%d")),
        (None, Some(to)) => format!("..{}", to.format("%Y-%m-%d")),
        (None, None) => String::new(),
    }
}

/// Canonical structured text view used for dense vector embedding and unified search indexing.
///
/// Preserves raw `doc.content` untouched on stored records while supplying structured
/// disambiguation context (`category`, `topics`, `subject`, `fact_key`, temporal window,
/// `title`, `canonical_name`) so single-vector embeddings and sparse indexes do not lose
/// subject/facet attribution on atomic facts and typed memories.
pub fn indexed_document_text(doc: &MemoryDocument) -> String {
    let content = doc.content.trim();
    match doc.memory_type {
        MemoryType::Summary => {
            let mut parts = Vec::with_capacity(3);
            if !content.is_empty() {
                parts.push(content.to_string());
            }
            let topic = meta_str(&doc.metadata, "topic_label");
            if !topic.is_empty() {
                parts.push(format!("Topic: {topic}"));
            }
            let keywords = meta_str_vec(&doc.metadata, "keywords");
            if !keywords.is_empty() {
                parts.push(format!("Keywords: {}", keywords.join(", ")));
            }
            if parts.is_empty() {
                doc.node_id.clone()
            } else {
                parts.join("\n")
            }
        }
        MemoryType::Fact => {
            let mut header = Vec::new();
            let cat = extract_doc_category(&doc.metadata);
            if !cat.is_empty() {
                header.push(format!("category: {cat}"));
            }
            let topics = extract_doc_topics(&doc.metadata);
            if !topics.is_empty() {
                header.push(format!("topics: {}", topics.join(", ")));
            }
            let subject = meta_str(&doc.metadata, "subject");
            if !subject.is_empty() {
                header.push(format!("subject: {subject}"));
            }
            let fact_key = meta_str(&doc.metadata, "fact_key");
            if !fact_key.is_empty() {
                header.push(format!("key: {fact_key}"));
            }
            let window = format_validity_window(doc.valid_from, doc.valid_to);
            if !window.is_empty() {
                header.push(format!("valid: {window}"));
            }
            if header.is_empty() {
                if content.is_empty() {
                    doc.node_id.clone()
                } else {
                    content.to_string()
                }
            } else if content.is_empty() {
                format!("[fact | {}]", header.join(" | "))
            } else {
                format!("[fact | {}]\n{}", header.join(" | "), content)
            }
        }
        MemoryType::Impression => {
            let mut header = Vec::new();
            let subject = meta_str(&doc.metadata, "subject");
            if !subject.is_empty() {
                header.push(format!("subject: {subject}"));
            }
            let sentiment = meta_str(&doc.metadata, "sentiment");
            if !sentiment.is_empty() {
                header.push(format!("sentiment: {sentiment}"));
            }
            let evaluation = meta_str(&doc.metadata, "evaluation");
            if !evaluation.is_empty() {
                header.push(format!("evaluation: {evaluation}"));
            }
            if header.is_empty() {
                if content.is_empty() {
                    doc.node_id.clone()
                } else {
                    content.to_string()
                }
            } else if content.is_empty() {
                format!("[impression | {}]", header.join(" | "))
            } else {
                format!("[impression | {}]\n{}", header.join(" | "), content)
            }
        }
        MemoryType::KeyMemory => {
            let cat = extract_doc_category(&doc.metadata);
            if cat.is_empty() {
                if content.is_empty() {
                    doc.node_id.clone()
                } else {
                    content.to_string()
                }
            } else if content.is_empty() {
                format!("[key_memory | category: {cat}]")
            } else {
                format!("[key_memory | category: {cat}]\n{content}")
            }
        }
        MemoryType::Segment => {
            if content.is_empty() {
                doc.node_id.clone()
            } else {
                content.to_string()
            }
        }
        ref other => {
            let mut header = Vec::new();
            let title = meta_str(&doc.metadata, "title");
            if !title.is_empty() {
                header.push(format!("title: {title}"));
            }
            let canonical = meta_str(&doc.metadata, "canonical_name");
            if !canonical.is_empty() && canonical != title {
                header.push(format!("name: {canonical}"));
            }
            let anchor = meta_str(&doc.metadata, "time_anchor");
            if !anchor.is_empty() {
                header.push(format!("time: {anchor}"));
            }
            if header.is_empty() {
                if content.is_empty() {
                    doc.node_id.clone()
                } else {
                    content.to_string()
                }
            } else if content.is_empty() {
                format!("[{} | {}]", other.as_str(), header.join(" | "))
            } else {
                format!("[{} | {}]\n{}", other.as_str(), header.join(" | "), content)
            }
        }
    }
}
