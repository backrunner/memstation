use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::{
    MessageRole, Mode, Protocol, Provider, ToolResult, UnifiedMessage, UnifiedResponse, UsageRecord,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ConversationSegment {
    pub id: String,
    #[serde(default)]
    pub generation_id: String,
    pub user_id: String,
    pub conversation_id: String,
    pub segment_index: i32,
    pub start_sequence: i32,
    pub end_sequence: i32,
    pub message_count: i32,
    pub overlap_from_sequence: i32,
    pub overlap_message_count: i32,
    pub content: String,
    pub content_hash: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MessagePart {
    pub part_id: String,
    pub user_id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub sequence_num: i32,
    pub part_index: i32,
    pub role: MessageRole,
    pub block_type: String,
    #[serde(default)]
    pub text_content: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub blob_id: String,
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MessagePartArtifact {
    pub id: String,
    pub part_id: String,
    pub user_id: String,
    pub conversation_id: String,
    pub artifact_kind: String,
    pub content: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub page_index: i32,
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: i64,
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ConversationRecord {
    pub conversation_id: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
    #[serde(default)]
    pub revision: i64,
    pub request_format: Protocol,
    pub provider: Provider,
    pub mode: Mode,
    pub finalize_status: String,
    pub summary_status: String,
    pub analysis_status: String,
    #[serde(default)]
    pub messages: Vec<UnifiedMessage>,
    #[serde(default)]
    pub segments: Vec<ConversationSegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<UnifiedResponse>,
    #[serde(default)]
    pub usage: UsageRecord,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ConversationListItem {
    pub conversation_id: String,
    pub user_id: String,
    pub provider: Provider,
    pub protocol: Protocol,
    pub mode: Mode,
    pub finalize_status: String,
    pub summary_status: String,
    pub analysis_status: String,
    pub message_count: i32,
    pub total_tokens: i32,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
}

pub fn stored_tool_result_payload(items: &[ToolResult]) -> Value {
    let Some(first) = items.first() else {
        return Value::Object(Default::default());
    };
    let mut obj = serde_json::Map::new();
    obj.insert(
        "tool_call_id".into(),
        Value::String(first.tool_call_id.clone()),
    );
    obj.insert("name".into(), Value::String(first.name.clone()));
    if !first.output.is_null() {
        obj.insert("output".into(), first.output.clone());
    }
    Value::Object(obj)
}

pub fn decode_stored_tool_result(raw: &Value) -> Option<ToolResult> {
    let map = raw.as_object()?;
    if map.is_empty() {
        return None;
    }
    if !(map.contains_key("tool_call_id") || map.contains_key("name") || map.contains_key("output"))
    {
        return None;
    }
    let tool_call_id = map
        .get("tool_call_id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let output = map.get("output").cloned().unwrap_or(Value::Null);
    if tool_call_id.is_empty() && name.is_empty() && output.is_null() {
        return None;
    }
    Some(ToolResult {
        tool_call_id,
        name,
        output,
    })
}
