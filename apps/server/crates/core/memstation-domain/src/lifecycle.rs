use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::WorkspaceActor;
use crate::gateway::MemoryType;
use crate::ingestion::{IngestionReceipt, SourceRef};
use crate::memory::{MemoryDocument, MemoryJob, ProcessingPolicy, SourceSummary};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CandidateInput {
    pub kind: String,
    pub content: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    #[serde(default)]
    pub target_node_id: String,
    #[serde(default)]
    pub target_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryCandidate {
    pub id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    pub agent_id: String,
    pub kind: String,
    pub content: String,
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    pub origin: String,
    pub status: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_node_id: String,
    #[serde(default)]
    pub target_revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result_node_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl MemoryCandidate {
    pub fn approved_document(
        &self,
        user_id: &str,
        doc_id: String,
        now: DateTime<Utc>,
    ) -> MemoryDocument {
        let mem_type = match self.kind.as_str() {
            "summary" => MemoryType::Summary,
            "event" => MemoryType::Event,
            "inference" => MemoryType::Impression,
            _ => MemoryType::Fact,
        };
        let node_id = format!("node:{}:{doc_id}", mem_type.as_str());
        MemoryDocument {
            id: doc_id,
            node_id,
            user_id: user_id.to_string(),
            workspace_id: self.workspace_id.clone(),
            partition_id: self.partition_id.clone(),
            memory_type: mem_type,
            kind: self.kind.clone(),
            content: self.content.clone(),
            subject_actor_ids: self.subject_actor_ids.clone(),
            source_refs: self.source_refs.clone(),
            revision: 1,
            status: "active".into(),
            activity_at: Some(now),
            created_at: now,
            updated_at: now,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ForgetSelector {
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub actor_id: String,
    #[serde(default)]
    pub workspace: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryOperation {
    pub id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    pub kind: String,
    pub status: String,
    pub revision: i64,
    pub read_blocked: bool,
    pub online_cleaned: bool,
    pub journal_persisted: bool,
    pub backup_status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmbeddingIdentity {
    pub model_version: String,
    pub dimensions: i32,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryRuntime {
    pub ai_backend: String,
    #[serde(default)]
    pub role_aliases: HashMap<String, String>,
    pub embedding: EmbeddingIdentity,
    pub usage_authority: String,
    pub processing: ProcessingPolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryCapabilities {
    pub contract_version: String,
    pub server_version: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Value>,
    #[serde(default)]
    pub capabilities: HashMap<String, bool>,
    #[serde(default)]
    pub limitations: Vec<String>,
    pub runtime: MemoryRuntime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PublicationInput {
    pub source_node_id: String,
    pub source_revision: i64,
    pub target_workspace_id: String,
    #[serde(default)]
    pub target_partition_id: String,
    #[serde(default)]
    pub actor_mapping: HashMap<String, String>,
    #[serde(default)]
    pub replaces_publication_id: String,
    #[serde(default)]
    pub expected_publication_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryPublication {
    pub id: String,
    pub source_workspace_id: String,
    pub source_node_id: String,
    pub source_revision: i64,
    pub target_workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_partition_id: String,
    pub target_node_id: String,
    pub status: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AICall {
    pub stage: String,
    pub strategy: String,
    pub duration_ms: i64,
    pub usage_known: bool,
    #[serde(default)]
    pub partition_ids: Vec<String>,
    pub id: String,
    #[serde(skip_serializing, default)]
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    pub role: String,
    pub model_alias: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_version: String,
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    pub attempt: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub broker_usage_id: String,
    pub status: String,
    pub input_tokens: i32,
    pub output_tokens: i32,
    #[serde(default)]
    pub cached_input_tokens: i32,
    #[serde(default)]
    pub cache_creation_tokens: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reported_cost: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub currency: String,
    pub usage_authority: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_code: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AICall {
    pub fn in_partition(&self, partition: &str) -> bool {
        self.partition_id == partition && self.partition_ids.iter().all(|id| id == partition)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AIUsageQuery {
    pub workspace_id: String,
    /// Taken from the authenticated access scope by the usage service.
    #[serde(skip)]
    pub partition_id: String,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub stage: String,
    pub strategy: String,
    pub status: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MemoryControlOverview {
    pub actors: Vec<WorkspaceActor>,
    pub sources: Vec<SourceSummary>,
    pub receipts: Vec<IngestionReceipt>,
    pub jobs: Vec<MemoryJob>,
    pub operations: Vec<MemoryOperation>,
    pub limit: i32,
    pub next_cursor: String,
}
