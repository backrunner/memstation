use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const TASK_TYPE_SUMMARY_GENERATE: &str = "summary.generate";
pub const TASK_TYPE_ANALYSIS_EXTRACT: &str = "analysis.extract";
pub const TASK_TYPE_EMBEDDING_GENERATE: &str = "embedding.generate";
pub const TASK_TYPE_EMBEDDING_DELETE: &str = "embedding.delete";
pub const TASK_TYPE_KEY_MEMORY_SYNC: &str = "keymemory.sync";
pub const TASK_TYPE_KEY_MEMORY_GRAPH_SYNC: &str = "keymemory.graph.sync";
pub const TASK_TYPE_GENERATION_REBUILD: &str = "memory.generation.rebuild";
pub const TASK_TYPE_LIFECYCLE_EXECUTE: &str = "memory.lifecycle.execute";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OutboxEvent {
    pub id: String,
    pub user_id: String,
    pub event_type: String,
    pub aggregate_type: String,
    pub aggregate_id: String,
    pub payload: HashMap<String, Value>,
    pub status: String,
    pub available_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<DateTime<Utc>>,
    pub retry_count: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskMessage {
    #[serde(rename = "type")]
    pub task_type: String,
    pub queue: String,
    pub unique_key: String,
    pub payload: HashMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AuditEvent {
    pub id: String,
    pub actor_type: String,
    pub actor_id: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub payload: HashMap<String, Value>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserSetting {
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chat_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub analysis_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub embedding_model: String,
    pub tool_write_enabled: bool,
    pub max_injection_tokens: i32,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    pub updated_at: DateTime<Utc>,
}

impl Default for UserSetting {
    fn default() -> Self {
        Self {
            user_id: String::new(),
            chat_model: String::new(),
            summary_model: String::new(),
            analysis_model: String::new(),
            embedding_model: String::new(),
            tool_write_enabled: false,
            max_injection_tokens: 2048,
            extra: HashMap::new(),
            updated_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokenUsageStats {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub cache_creation_tokens: i64,
}
