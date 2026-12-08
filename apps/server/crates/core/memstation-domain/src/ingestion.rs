use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::gateway::ContentBlock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceSpan {
    pub start: i32,
    pub end: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceRef {
    pub workspace_id: String,
    pub message_id: String,
    pub revision: i64,
    pub part_index: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceSpeaker {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SourcePart {
    #[serde(rename = "type")]
    pub part_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<SourceSpeaker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SourceEvent {
    pub event_id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub source_message_id: String,
    #[serde(default)]
    pub source_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<SourceSpeaker>,
    #[serde(default)]
    pub parts: Vec<SourcePart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<SourceRef>,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_receipt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct IngestBatch {
    pub workspace_id: String,
    pub integration_id: String,
    pub external_space_id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub partition_id: String,
    #[serde(default)]
    pub events: Vec<SourceEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventAcceptance {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    pub event_id: String,
    pub message_id: String,
    pub status: String,
    pub sequence: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IngestionReceipt {
    pub id: String,
    pub workspace_id: String,
    pub stream_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generation_id: String,
    pub accepted_sequence: i64,
    pub indexed_sequence: i64,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failure_code: String,
    pub retry_count: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<DateTime<Utc>>,
    pub dead_letter: bool,
    #[serde(default)]
    pub events: Vec<EventAcceptance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowInput {
    pub workspace_id: String,
    pub integration_id: String,
    pub external_space_id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub partition_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConversationWindow {
    pub id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    pub stream_id: String,
    pub revision: i64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SourceRecord {
    pub id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    pub integration_id: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub speaker_actor_id: String,
    #[serde(default)]
    pub parts: Vec<SourcePart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<SourceRef>,
    pub occurred_at: DateTime<Utc>,
}
