//! Background task type constants, typed payloads, processing-policy binding,
//! and outbox-event-to-task routing.

use std::collections::HashMap;

use memstation_domain::{
    DomainError, DomainResult, OutboxEvent, TASK_TYPE_ANALYSIS_EXTRACT, TASK_TYPE_EMBEDDING_DELETE,
    TASK_TYPE_EMBEDDING_GENERATE, TASK_TYPE_GENERATION_REBUILD, TASK_TYPE_KEY_MEMORY_GRAPH_SYNC,
    TASK_TYPE_KEY_MEMORY_SYNC, TASK_TYPE_LIFECYCLE_EXECUTE, TASK_TYPE_SUMMARY_GENERATE,
    TaskMessage, personal_workspace_id,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::inspector::{QUEUE_BULK, QUEUE_CRITICAL, QUEUE_DEFAULT, QUEUE_LOW};

// Task type constants matching Go worker & domain contracts.
pub const TYPE_CONVERSATION_FINALIZE: &str = "conversation.finalize";
pub const TYPE_MEDIA_EXTRACT: &str = "media.extract";
pub const TYPE_SOURCE_INDEX: &str = "source.index";
pub const TYPE_SUMMARY_GENERATE: &str = TASK_TYPE_SUMMARY_GENERATE;
pub const TYPE_EMBEDDING_GENERATE: &str = TASK_TYPE_EMBEDDING_GENERATE;
pub const TYPE_EMBEDDING_DELETE: &str = TASK_TYPE_EMBEDDING_DELETE;
pub const TYPE_KEY_MEMORY_GRAPH_SYNC: &str = TASK_TYPE_KEY_MEMORY_GRAPH_SYNC;
pub const TYPE_KEY_MEMORY_SYNC: &str = TASK_TYPE_KEY_MEMORY_SYNC;
pub const TYPE_ANALYSIS_EXTRACT: &str = TASK_TYPE_ANALYSIS_EXTRACT;
pub const TYPE_KEY_MEMORY_RECONCILE: &str = "keymemory.reconcile";
pub const TYPE_MEMORY_REBUILD_CONVERSATION: &str = "memory.rebuild.conversation";
pub const TYPE_MEMORY_REBUILD_ACTIVATE: &str = "memory.rebuild.activate";
pub const TYPE_GENERATION_REBUILD: &str = TASK_TYPE_GENERATION_REBUILD;
pub const TYPE_LIFECYCLE_EXECUTE: &str = TASK_TYPE_LIFECYCLE_EXECUTE;

// Canonical outbox event types routed by `map_outbox_to_task`.
pub const EVENT_CONVERSATION_FINALIZED: &str = "conversation.finalized";
pub const EVENT_MEMORY_EMBEDDING_REQUESTED: &str = "memory.embedding.requested";
pub const EVENT_MEMORY_EMBEDDING_DELETED: &str = "memory.embedding.deleted";
pub const EVENT_MEMORY_REBUILD_REQUESTED: &str = "memory.rebuild.requested";
pub const EVENT_MEMORY_LIFECYCLE_REQUESTED: &str = "memory.lifecycle.requested";
pub const EVENT_KEY_MEMORY_GRAPH_SYNC_REQUESTED: &str = "keymemory.graph.sync.requested";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConversationFinalizePayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub finalize_status: String,
    #[serde(default, alias = "reason")]
    pub finalize_reason: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MediaExtractPayload {
    pub conversation_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default, alias = "reason")]
    pub finalize_reason: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SummaryPayload {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub processing_policy_id: String,
    pub conversation_id: String,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default = "default_summary_version")]
    pub summary_version: i32,
    #[serde(default, alias = "reason")]
    pub finalize_reason: String,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
}

fn default_summary_version() -> i32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmbeddingPayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub generation_id: String,
    pub node_id: String,
    #[serde(default)]
    pub node_type: String,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub embedding_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EmbeddingDeletePayload {
    #[serde(default)]
    pub embedding_revision: i64,
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub node_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AnalysisPayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub summary_ids: Vec<String>,
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default)]
    pub embedding_model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyMemoryReconcilePayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub generation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KeyMemoryGraphSyncPayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub key: String,
    #[serde(default)]
    pub generation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryRebuildConversationPayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub generation_id: String,
    #[serde(default)]
    pub snapshot_id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryRebuildActivatePayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub generation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LifecycleExecutePayload {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub operation_id: String,
    #[serde(default)]
    pub kind: String,
}

/// Serializes any typed task payload struct into a `HashMap<String, Value>` for [`TaskMessage`].
pub fn payload_to_map<T: Serialize>(value: &T) -> DomainResult<HashMap<String, Value>> {
    let val = serde_json::to_value(value)
        .map_err(|e| DomainError::Internal(format!("serialize task payload: {e}")))?;
    match val {
        Value::Object(map) => Ok(map.into_iter().collect()),
        _ => Err(DomainError::Validation(
            "task payload must serialize to a JSON object".into(),
        )),
    }
}

/// Deserializes a typed task payload struct from a [`TaskMessage`] payload map.
pub fn payload_from_map<T: DeserializeOwned>(payload: &HashMap<String, Value>) -> DomainResult<T> {
    let obj: serde_json::Map<String, Value> = payload
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    serde_json::from_value(Value::Object(obj))
        .map_err(|e| DomainError::Validation(format!("invalid task payload: {e}")))
}

/// Returns `true` for task types governed by the deployment's `ProcessingPolicy`.
pub fn is_processing_task_type(task_type: &str) -> bool {
    matches!(
        task_type,
        TYPE_SOURCE_INDEX
            | TYPE_MEDIA_EXTRACT
            | TYPE_SUMMARY_GENERATE
            | TYPE_ANALYSIS_EXTRACT
            | TYPE_KEY_MEMORY_RECONCILE
            | TYPE_MEMORY_REBUILD_CONVERSATION
            | TYPE_GENERATION_REBUILD
    )
}

/// Stamps `processing_policy_id` onto processing tasks and appends it to `unique_key`,
/// rejecting conflicting policy IDs rather than silently overwriting them.
pub fn bind_processing_policy(mut task: TaskMessage, policy_id: &str) -> DomainResult<TaskMessage> {
    let policy_id = policy_id.trim();
    if policy_id.is_empty() || !is_processing_task_type(&task.task_type) {
        return Ok(task);
    }
    if let Some(existing) = task
        .payload
        .get("processing_policy_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && existing != policy_id
    {
        return Err(DomainError::Validation(format!(
            "task processing policy mismatch: expected {policy_id}, got {existing}"
        )));
    }
    task.payload.insert(
        "processing_policy_id".into(),
        Value::String(policy_id.to_string()),
    );
    if !task.unique_key.is_empty() && !task.unique_key.ends_with(policy_id) {
        task.unique_key = format!("{}:{policy_id}", task.unique_key);
    }
    Ok(task)
}

/// Maps an [`OutboxEvent`] into a concrete [`TaskMessage`] with queue routing and a
/// deterministic `unique_key` for idempotent deduplication.
pub fn map_outbox_to_task(event: &OutboxEvent) -> TaskMessage {
    let mut payload = event.payload.clone();
    if !event.user_id.trim().is_empty()
        && payload
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
    {
        payload.insert("user_id".into(), Value::String(event.user_id.clone()));
    }
    if payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
        && !event.user_id.trim().is_empty()
    {
        payload.insert(
            "workspace_id".into(),
            Value::String(personal_workspace_id(&event.user_id)),
        );
    }

    let agg_or_id = if !event.aggregate_id.trim().is_empty() {
        event.aggregate_id.trim()
    } else {
        event.id.trim()
    };
    let event_id_or_agg = if !event.id.trim().is_empty() {
        event.id.trim()
    } else {
        agg_or_id
    };

    let (task_type, queue, unique_suffix) = match event.event_type.trim() {
        EVENT_CONVERSATION_FINALIZED => {
            if !agg_or_id.is_empty() && !payload.contains_key("conversation_id") {
                payload.insert("conversation_id".into(), Value::String(agg_or_id.into()));
            }
            (TYPE_SUMMARY_GENERATE, QUEUE_DEFAULT, agg_or_id)
        }
        TYPE_CONVERSATION_FINALIZE => {
            if !agg_or_id.is_empty() && !payload.contains_key("conversation_id") {
                payload.insert("conversation_id".into(), Value::String(agg_or_id.into()));
            }
            (TYPE_CONVERSATION_FINALIZE, QUEUE_CRITICAL, agg_or_id)
        }
        TYPE_MEDIA_EXTRACT => (TYPE_MEDIA_EXTRACT, QUEUE_DEFAULT, agg_or_id),
        TYPE_SOURCE_INDEX => (TYPE_SOURCE_INDEX, QUEUE_DEFAULT, agg_or_id),
        TYPE_SUMMARY_GENERATE => (TYPE_SUMMARY_GENERATE, QUEUE_DEFAULT, agg_or_id),
        EVENT_MEMORY_EMBEDDING_REQUESTED | TYPE_EMBEDDING_GENERATE => {
            (TYPE_EMBEDDING_GENERATE, QUEUE_DEFAULT, event_id_or_agg)
        }
        EVENT_MEMORY_EMBEDDING_DELETED | TYPE_EMBEDDING_DELETE => {
            (TYPE_EMBEDDING_DELETE, QUEUE_DEFAULT, event_id_or_agg)
        }
        EVENT_KEY_MEMORY_GRAPH_SYNC_REQUESTED
        | TYPE_KEY_MEMORY_GRAPH_SYNC
        | TYPE_KEY_MEMORY_SYNC => (TYPE_KEY_MEMORY_GRAPH_SYNC, QUEUE_DEFAULT, event_id_or_agg),
        TYPE_ANALYSIS_EXTRACT => (TYPE_ANALYSIS_EXTRACT, QUEUE_LOW, agg_or_id),
        TYPE_KEY_MEMORY_RECONCILE => (TYPE_KEY_MEMORY_RECONCILE, QUEUE_LOW, agg_or_id),
        EVENT_MEMORY_REBUILD_REQUESTED | TYPE_MEMORY_REBUILD_CONVERSATION => {
            (TYPE_MEMORY_REBUILD_CONVERSATION, QUEUE_BULK, agg_or_id)
        }
        TYPE_GENERATION_REBUILD => (TYPE_GENERATION_REBUILD, QUEUE_BULK, agg_or_id),
        TYPE_MEMORY_REBUILD_ACTIVATE => (TYPE_MEMORY_REBUILD_ACTIVATE, QUEUE_DEFAULT, agg_or_id),
        EVENT_MEMORY_LIFECYCLE_REQUESTED | TYPE_LIFECYCLE_EXECUTE | "memory.lifecycle" => {
            if !agg_or_id.is_empty() && !payload.contains_key("operation_id") {
                payload.insert("operation_id".into(), Value::String(agg_or_id.into()));
            }
            (TYPE_LIFECYCLE_EXECUTE, QUEUE_CRITICAL, agg_or_id)
        }
        other => (other, QUEUE_DEFAULT, agg_or_id),
    };

    let unique_key = if unique_suffix.is_empty() {
        task_type.to_string()
    } else {
        format!("{task_type}:{unique_suffix}")
    };

    TaskMessage {
        task_type: task_type.to_string(),
        queue: queue.to_string(),
        unique_key,
        payload,
    }
}

/// Resolves an explicit workspace ID or falls back to the user's personal workspace ID.
pub(crate) fn effective_workspace(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id.trim())
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    #[test]
    fn map_outbox_routes_all_canonical_events() {
        let now = Utc::now();
        let make = |event_type: &str, id: &str, agg: &str| OutboxEvent {
            id: id.into(),
            user_id: "u1".into(),
            event_type: event_type.into(),
            aggregate_type: "conversation".into(),
            aggregate_id: agg.into(),
            payload: HashMap::from([("user_id".into(), json!("u1"))]),
            status: "pending".into(),
            available_at: now,
            processed_at: None,
            retry_count: 0,
            created_at: now,
        };

        let t1 = map_outbox_to_task(&make(EVENT_CONVERSATION_FINALIZED, "ev-1", "conv-1"));
        assert_eq!(t1.task_type, TYPE_SUMMARY_GENERATE);
        assert_eq!(t1.queue, QUEUE_DEFAULT);
        assert_eq!(t1.unique_key, "summary.generate:conv-1");
        assert_eq!(
            t1.payload.get("conversation_id").and_then(Value::as_str),
            Some("conv-1")
        );

        let t2 = map_outbox_to_task(&make(EVENT_MEMORY_EMBEDDING_REQUESTED, "ev-2", "node-9"));
        assert_eq!(t2.task_type, TYPE_EMBEDDING_GENERATE);
        assert_eq!(t2.queue, QUEUE_DEFAULT);
        assert_eq!(t2.unique_key, "embedding.generate:ev-2");

        let t3 = map_outbox_to_task(&make(EVENT_MEMORY_REBUILD_REQUESTED, "ev-3", "snap-1"));
        assert_eq!(t3.task_type, TYPE_MEMORY_REBUILD_CONVERSATION);
        assert_eq!(t3.queue, QUEUE_BULK);
        assert_eq!(t3.unique_key, "memory.rebuild.conversation:snap-1");

        let t4 = map_outbox_to_task(&make(EVENT_MEMORY_LIFECYCLE_REQUESTED, "ev-4", "op-1"));
        assert_eq!(t4.task_type, TYPE_LIFECYCLE_EXECUTE);
        assert_eq!(t4.queue, QUEUE_CRITICAL);
        assert_eq!(t4.unique_key, "memory.lifecycle.execute:op-1");
        assert_eq!(
            t4.payload.get("operation_id").and_then(Value::as_str),
            Some("op-1")
        );

        let t5 = map_outbox_to_task(&make(TYPE_CONVERSATION_FINALIZE, "ev-5", "conv-5"));
        assert_eq!(t5.task_type, TYPE_CONVERSATION_FINALIZE);
        assert_eq!(t5.queue, QUEUE_CRITICAL);
        assert_eq!(t5.unique_key, "conversation.finalize:conv-5");
    }

    #[test]
    fn bind_processing_policy_enforces_consistency() {
        let task = TaskMessage {
            task_type: TYPE_SUMMARY_GENERATE.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "summary.generate:conv-1".into(),
            payload: HashMap::new(),
        };
        let bound = bind_processing_policy(task, "processing-v3:abc").unwrap();
        assert_eq!(
            bound
                .payload
                .get("processing_policy_id")
                .and_then(Value::as_str),
            Some("processing-v3:abc")
        );
        assert_eq!(
            bound.unique_key,
            "summary.generate:conv-1:processing-v3:abc"
        );

        // Conflicting policy must error.
        let conflict = bind_processing_policy(bound, "processing-v3:other");
        assert!(matches!(conflict, Err(DomainError::Validation(_))));
    }
}
