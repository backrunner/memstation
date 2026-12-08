use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::DomainResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const QUEUE_CRITICAL: &str = "critical";
pub const QUEUE_DEFAULT: &str = "default";
pub const QUEUE_LOW: &str = "low";
pub const QUEUE_BULK: &str = "bulk";

pub fn default_queue_names() -> [&'static str; 4] {
    [QUEUE_CRITICAL, QUEUE_DEFAULT, QUEUE_LOW, QUEUE_BULK]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QueueStats {
    pub name: String,
    pub size: i64,
    pub pending: i64,
    pub active: i64,
    pub scheduled: i64,
    pub retry: i64,
    pub archived: i64,
    pub paused: bool,
    pub latency_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QueueTaskInfo {
    pub id: String,
    pub queue: String,
    #[serde(rename = "type")]
    pub task_type: String,
    pub state: String,
    pub max_retry: i32,
    pub retried: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_process_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub payload: Value,
}

#[async_trait]
pub trait QueueInspector: Send + Sync {
    async fn queue_info(&self, queue: &str) -> DomainResult<QueueStats>;
    async fn list_tasks(
        &self,
        queue: Option<&str>,
        states: &[String],
        limit: usize,
    ) -> DomainResult<Vec<QueueTaskInfo>>;
    async fn get_task(&self, queue: &str, task_id: &str) -> DomainResult<Option<QueueTaskInfo>>;
    async fn run_task(&self, queue: &str, task_id: &str) -> DomainResult<bool>;
}

#[derive(Debug, Default)]
pub struct NoopQueueInspector;

#[async_trait]
impl QueueInspector for NoopQueueInspector {
    async fn queue_info(&self, queue: &str) -> DomainResult<QueueStats> {
        Ok(QueueStats {
            name: queue.to_string(),
            ..Default::default()
        })
    }

    async fn list_tasks(
        &self,
        _queue: Option<&str>,
        _states: &[String],
        _limit: usize,
    ) -> DomainResult<Vec<QueueTaskInfo>> {
        Ok(Vec::new())
    }

    async fn get_task(&self, _queue: &str, _task_id: &str) -> DomainResult<Option<QueueTaskInfo>> {
        Ok(None)
    }

    async fn run_task(&self, _queue: &str, _task_id: &str) -> DomainResult<bool> {
        Ok(false)
    }
}
