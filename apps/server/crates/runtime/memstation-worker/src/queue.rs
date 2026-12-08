//! Durable native Rust job queue replacing Go's `hibiken/asynq`:
//!
//! - [`QueueBackend`]: core async queue operations (`enqueue`, `dequeue_next`, `ack`,
//!   `nack_with_retry`, `move_due_retries`, `health`), extending [`TaskPublisher`] and [`QueueInspector`].
//! - [`RedisQueue`]: Redis Streams + ZSET + Hash + `SET NX EX` dedup backend with exponential
//!   backoff retries and `archived` dead-letter sets.
//! - [`InMemoryQueue`]: thread-safe `parking_lot::Mutex` implementation with identical semantics
//!   for zero-dependency tests and embedded single-process execution.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use memstation_domain::{DomainError, DomainResult, TaskMessage};
use memstation_service::TaskPublisher;
use parking_lot::Mutex;
use redis::streams::StreamReadReply;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::inspector::{
    QUEUE_BULK, QUEUE_CRITICAL, QUEUE_DEFAULT, QUEUE_LOW, QueueInspector, QueueStats,
    QueueTaskInfo, default_queue_names,
};
use crate::tasks::bind_processing_policy;

pub const DEFAULT_MAX_RETRY: i32 = 5;
pub const DEFAULT_UNIQUE_TTL_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_COMPLETED_TTL_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_RETRY_BASE_DELAY_SECS: u64 = 5;
pub const DEFAULT_RETRY_MAX_DELAY_SECS: u64 = 300;
pub const DEFAULT_REDIS_PREFIX: &str = "memstation:queue";
pub const DEFAULT_CONSUMER_GROUP: &str = "memstation-workers";

pub const STATE_PENDING: &str = "pending";
pub const STATE_ACTIVE: &str = "active";
pub const STATE_SCHEDULED: &str = "scheduled";
pub const STATE_RETRY: &str = "retry";
pub const STATE_ARCHIVED: &str = "archived";
pub const STATE_COMPLETED: &str = "completed";

/// Runtime tuning for [`InMemoryQueue`] and [`RedisQueue`].
#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub max_retry: i32,
    pub unique_ttl: Duration,
    pub completed_ttl: Duration,
    pub base_retry_delay: Duration,
    pub max_retry_delay: Duration,
    pub key_prefix: String,
    pub consumer_group: String,
    pub consumer_id: String,
    pub processing_policy_id: String,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_retry: DEFAULT_MAX_RETRY,
            unique_ttl: Duration::from_secs(DEFAULT_UNIQUE_TTL_SECS),
            completed_ttl: Duration::from_secs(DEFAULT_COMPLETED_TTL_SECS),
            base_retry_delay: Duration::from_secs(DEFAULT_RETRY_BASE_DELAY_SECS),
            max_retry_delay: Duration::from_secs(DEFAULT_RETRY_MAX_DELAY_SECS),
            key_prefix: DEFAULT_REDIS_PREFIX.into(),
            consumer_group: DEFAULT_CONSUMER_GROUP.into(),
            consumer_id: format!("worker-{}", Uuid::new_v4()),
            processing_policy_id: String::new(),
        }
    }
}

/// Durable job record tracked across queue lifecycle states.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedJob {
    pub id: String,
    pub queue: String,
    pub task_type: String,
    #[serde(default)]
    pub unique_key: String,
    #[serde(default)]
    pub payload: HashMap<String, Value>,
    pub state: String,
    pub max_retry: i32,
    pub retried: i32,
    #[serde(default)]
    pub last_error: String,
    pub enqueued_at: DateTime<Utc>,
    #[serde(default)]
    pub next_process_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub completed_at: Option<DateTime<Utc>>,
}

impl QueuedJob {
    /// Converts this queued job into the admin inspector DTO in [`crate::inspector`].
    pub fn to_task_info(&self) -> QueueTaskInfo {
        let payload_obj: serde_json::Map<String, Value> = self
            .payload
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        QueueTaskInfo {
            id: self.id.clone(),
            queue: self.queue.clone(),
            task_type: self.task_type.clone(),
            state: self.state.clone(),
            max_retry: self.max_retry,
            retried: self.retried,
            last_error: self.last_error.clone(),
            next_process_at: self.next_process_at,
            completed_at: self.completed_at,
            payload: Value::Object(payload_obj),
        }
    }

    /// Reconstructs the original [`TaskMessage`].
    pub fn to_task_message(&self) -> TaskMessage {
        TaskMessage {
            task_type: self.task_type.clone(),
            queue: self.queue.clone(),
            unique_key: self.unique_key.clone(),
            payload: self.payload.clone(),
        }
    }
}

/// Computes bounded exponential backoff (`base * 2^(attempt - 1)`, capped at `max_delay`).
pub fn retry_backoff_delay(attempt: i32, base_delay: Duration, max_delay: Duration) -> Duration {
    let base_ms = base_delay.as_millis().max(1) as u64;
    let max_ms = max_delay.as_millis().max(base_ms as u128) as u64;
    let shift = attempt.saturating_sub(1).clamp(0, 20) as u32;
    let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
    Duration::from_millis(base_ms.saturating_mul(mult).min(max_ms))
}

/// Normalizes queue name to one of the known queues (defaulting blank names to `default`).
pub fn normalize_queue_name(queue: &str) -> String {
    let trimmed = queue.trim();
    if trimmed.is_empty() {
        QUEUE_DEFAULT.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Core async background job queue interface implemented by [`RedisQueue`] and [`InMemoryQueue`].
#[async_trait]
pub trait QueueBackend: TaskPublisher + QueueInspector + Send + Sync {
    /// Enqueues a task. Returns `Ok(Some(job))` when newly queued, or `Ok(None)` when
    /// deduplicated by an active `unique_key`.
    async fn enqueue(&self, task: TaskMessage) -> DomainResult<Option<QueuedJob>>;

    /// Dequeues the next ready job across `queues` in priority order (first non-empty queue wins),
    /// moving it into the `active` state.
    async fn dequeue_next(&self, queues: &[&str]) -> DomainResult<Option<QueuedJob>>;

    /// Marks an `active` job as `completed` and releases its `unique_key` dedup lock.
    async fn ack(&self, queue: &str, job_id: &str) -> DomainResult<()>;

    /// Handles a failed `active` job: schedules it for exponential-backoff retry if
    /// `!skip_retry && retried < max_retry`, or moves it to the `archived` dead-letter set.
    async fn nack_with_retry(
        &self,
        queue: &str,
        job_id: &str,
        error_message: &str,
        skip_retry: bool,
    ) -> DomainResult<QueuedJob>;

    /// Promotes any `retry` or `scheduled` jobs whose `next_process_at <= now` back to `pending`.
    /// Returns the number of jobs moved.
    async fn move_due_retries(&self, now: DateTime<Utc>) -> DomainResult<usize>;

    /// Verifies queue backend health.
    async fn health(&self) -> DomainResult<()>;
}

// ============================================================================
// InMemoryQueue
// ============================================================================

#[derive(Default)]
struct InMemoryQueueState {
    jobs: HashMap<String, QueuedJob>,
    pending: HashMap<String, VecDeque<String>>,
    /// Maps `unique_key -> (job_id, expires_at)`.
    unique_locks: HashMap<String, (String, DateTime<Utc>)>,
    /// Tracks known queue names beyond the default four.
    known_queues: HashSet<String>,
}

/// Zero-dependency thread-safe in-memory queue with priority ordering, unique-key deduplication,
/// exponential backoff retries, dead-letter archiving, and full [`QueueInspector`] support.
pub struct InMemoryQueue {
    config: QueueConfig,
    state: Mutex<InMemoryQueueState>,
}

impl Default for InMemoryQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryQueue {
    pub fn new() -> Self {
        Self::with_config(QueueConfig::default())
    }

    pub fn with_config(config: QueueConfig) -> Self {
        let mut known_queues = HashSet::new();
        for q in default_queue_names() {
            known_queues.insert(q.to_string());
        }
        Self {
            config,
            state: Mutex::new(InMemoryQueueState {
                known_queues,
                ..Default::default()
            }),
        }
    }

    /// Enqueues a job scheduled for future execution at `run_at`.
    pub fn enqueue_scheduled(
        &self,
        task: TaskMessage,
        run_at: DateTime<Utc>,
    ) -> DomainResult<Option<QueuedJob>> {
        self.enqueue_internal(task, Some(run_at))
    }

    fn enqueue_internal(
        &self,
        task: TaskMessage,
        scheduled_at: Option<DateTime<Utc>>,
    ) -> DomainResult<Option<QueuedJob>> {
        let task = bind_processing_policy(task, &self.config.processing_policy_id)?;
        if task.task_type.trim().is_empty() {
            return Err(DomainError::Validation("task_type is required".into()));
        }
        let queue = normalize_queue_name(&task.queue);
        let now = Utc::now();
        let mut guard = self.state.lock();

        if !task.unique_key.trim().is_empty() {
            if let Some((_, expires_at)) = guard.unique_locks.get(&task.unique_key)
                && *expires_at > now
            {
                return Ok(None);
            }
            guard.unique_locks.remove(&task.unique_key);
        }

        let id = Uuid::new_v4().to_string();
        let is_future = scheduled_at.is_some_and(|at| at > now);
        let state = if is_future {
            STATE_SCHEDULED
        } else {
            STATE_PENDING
        };
        let job = QueuedJob {
            id: id.clone(),
            queue: queue.clone(),
            task_type: task.task_type,
            unique_key: task.unique_key.clone(),
            payload: task.payload,
            state: state.to_string(),
            max_retry: self.config.max_retry.max(0),
            retried: 0,
            last_error: String::new(),
            enqueued_at: now,
            next_process_at: if is_future { scheduled_at } else { None },
            completed_at: None,
        };

        if !task.unique_key.trim().is_empty() {
            let ttl = chrono::Duration::from_std(self.config.unique_ttl)
                .unwrap_or_else(|_| chrono::Duration::hours(24));
            guard
                .unique_locks
                .insert(task.unique_key, (id.clone(), now + ttl));
        }

        guard.known_queues.insert(queue.clone());
        guard.jobs.insert(id.clone(), job.clone());
        if !is_future {
            guard.pending.entry(queue).or_default().push_back(id);
        }
        Ok(Some(job))
    }

    /// Returns a snapshot of all jobs currently stored (useful for diagnostics and tests).
    pub fn snapshot_jobs(&self) -> Vec<QueuedJob> {
        self.state.lock().jobs.values().cloned().collect()
    }
}

#[async_trait]
impl QueueBackend for InMemoryQueue {
    async fn enqueue(&self, task: TaskMessage) -> DomainResult<Option<QueuedJob>> {
        self.enqueue_internal(task, None)
    }

    async fn dequeue_next(&self, queues: &[&str]) -> DomainResult<Option<QueuedJob>> {
        let default_order = default_queue_names();
        let order: &[&str] = if queues.is_empty() {
            &default_order
        } else {
            queues
        };
        let mut guard = self.state.lock();
        for &queue_name in order {
            let q = normalize_queue_name(queue_name);
            loop {
                let next_id = guard.pending.get_mut(&q).and_then(VecDeque::pop_front);
                let Some(job_id) = next_id else {
                    break;
                };
                if let Some(job) = guard.jobs.get_mut(&job_id)
                    && job.state == STATE_PENDING
                {
                    job.state = STATE_ACTIVE.to_string();
                    job.next_process_at = None;
                    return Ok(Some(job.clone()));
                }
            }
        }
        Ok(None)
    }

    async fn ack(&self, _queue: &str, job_id: &str) -> DomainResult<()> {
        let now = Utc::now();
        let mut guard = self.state.lock();
        let unique_key = {
            let job = guard
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| DomainError::NotFound(format!("job not found: {job_id}")))?;
            job.state = STATE_COMPLETED.to_string();
            job.completed_at = Some(now);
            job.next_process_at = None;
            job.unique_key.clone()
        };
        if !unique_key.is_empty()
            && guard
                .unique_locks
                .get(&unique_key)
                .is_some_and(|(owner, _)| owner == job_id)
        {
            guard.unique_locks.remove(&unique_key);
        }
        Ok(())
    }

    async fn nack_with_retry(
        &self,
        _queue: &str,
        job_id: &str,
        error_message: &str,
        skip_retry: bool,
    ) -> DomainResult<QueuedJob> {
        let now = Utc::now();
        let mut guard = self.state.lock();
        let (updated, release_unique) = {
            let job = guard
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| DomainError::NotFound(format!("job not found: {job_id}")))?;
            job.last_error = error_message.to_string();
            let will_retry = !skip_retry && job.retried < job.max_retry;
            if will_retry {
                job.retried += 1;
                let delay = retry_backoff_delay(
                    job.retried,
                    self.config.base_retry_delay,
                    self.config.max_retry_delay,
                );
                let delta = chrono::Duration::from_std(delay)
                    .unwrap_or_else(|_| chrono::Duration::seconds(5));
                job.state = STATE_RETRY.to_string();
                job.next_process_at = Some(now + delta);
                (job.clone(), None)
            } else {
                job.state = STATE_ARCHIVED.to_string();
                job.next_process_at = None;
                (job.clone(), Some(job.unique_key.clone()))
            }
        };
        if let Some(uk) = release_unique
            && !uk.is_empty()
            && guard
                .unique_locks
                .get(&uk)
                .is_some_and(|(owner, _)| owner == job_id)
        {
            guard.unique_locks.remove(&uk);
        }
        Ok(updated)
    }

    async fn move_due_retries(&self, now: DateTime<Utc>) -> DomainResult<usize> {
        let mut guard = self.state.lock();
        let mut due: Vec<(DateTime<Utc>, String, String)> = guard
            .jobs
            .values()
            .filter(|j| {
                (j.state == STATE_RETRY || j.state == STATE_SCHEDULED)
                    && j.next_process_at.is_some_and(|at| at <= now)
            })
            .map(|j| {
                (
                    j.next_process_at.unwrap_or(now),
                    j.queue.clone(),
                    j.id.clone(),
                )
            })
            .collect();
        due.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        let mut moved = 0usize;
        for (_, queue, id) in due {
            if let Some(job) = guard.jobs.get_mut(&id) {
                job.state = STATE_PENDING.to_string();
                job.next_process_at = None;
                guard.pending.entry(queue).or_default().push_back(id);
                moved += 1;
            }
        }
        Ok(moved)
    }

    async fn health(&self) -> DomainResult<()> {
        Ok(())
    }
}

#[async_trait]
impl TaskPublisher for InMemoryQueue {
    async fn publish(&self, task: TaskMessage) -> DomainResult<()> {
        self.enqueue(task).await?;
        Ok(())
    }
}

#[async_trait]
impl QueueInspector for InMemoryQueue {
    async fn queue_info(&self, queue: &str) -> DomainResult<QueueStats> {
        let q = normalize_queue_name(queue);
        let now = Utc::now();
        let guard = self.state.lock();
        let mut stats = QueueStats {
            name: q.clone(),
            ..Default::default()
        };
        let mut oldest_pending: Option<DateTime<Utc>> = None;
        for job in guard.jobs.values().filter(|j| j.queue == q) {
            match job.state.as_str() {
                STATE_PENDING => {
                    stats.pending += 1;
                    oldest_pending = Some(match oldest_pending {
                        Some(cur) => cur.min(job.enqueued_at),
                        None => job.enqueued_at,
                    });
                }
                STATE_ACTIVE => stats.active += 1,
                STATE_SCHEDULED => stats.scheduled += 1,
                STATE_RETRY => stats.retry += 1,
                STATE_ARCHIVED => stats.archived += 1,
                _ => {}
            }
        }
        stats.size = stats.pending + stats.active + stats.scheduled + stats.retry + stats.archived;
        if let Some(oldest) = oldest_pending {
            stats.latency_ms = now.signed_duration_since(oldest).num_milliseconds().max(0);
        }
        Ok(stats)
    }

    async fn list_tasks(
        &self,
        queue: Option<&str>,
        states: &[String],
        limit: usize,
    ) -> DomainResult<Vec<QueueTaskInfo>> {
        let state_filter: HashSet<String> = if states.is_empty() {
            [
                STATE_PENDING,
                STATE_ACTIVE,
                STATE_SCHEDULED,
                STATE_RETRY,
                STATE_ARCHIVED,
            ]
            .into_iter()
            .map(str::to_string)
            .collect()
        } else {
            states
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        };
        let queue_filter = queue.map(normalize_queue_name);
        let guard = self.state.lock();
        let mut jobs: Vec<&QueuedJob> = guard
            .jobs
            .values()
            .filter(|j| {
                queue_filter.as_ref().is_none_or(|q| &j.queue == q)
                    && state_filter.contains(&j.state)
            })
            .collect();
        jobs.sort_by(|a, b| {
            a.enqueued_at
                .cmp(&b.enqueued_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let cap = if limit == 0 { 100 } else { limit };
        Ok(jobs
            .into_iter()
            .take(cap)
            .map(QueuedJob::to_task_info)
            .collect())
    }

    async fn get_task(&self, queue: &str, task_id: &str) -> DomainResult<Option<QueueTaskInfo>> {
        let q = queue.trim();
        let guard = self.state.lock();
        Ok(guard
            .jobs
            .get(task_id)
            .filter(|j| q.is_empty() || j.queue == q)
            .map(QueuedJob::to_task_info))
    }

    async fn run_task(&self, queue: &str, task_id: &str) -> DomainResult<bool> {
        let q = queue.trim();
        let now = Utc::now();
        let mut guard = self.state.lock();
        let (target_queue, unique_key) = {
            let Some(job) = guard.jobs.get_mut(task_id) else {
                return Ok(false);
            };
            if !q.is_empty() && job.queue != q {
                return Ok(false);
            }
            if !matches!(
                job.state.as_str(),
                STATE_RETRY | STATE_SCHEDULED | STATE_ARCHIVED
            ) {
                return Ok(false);
            }
            if job.state == STATE_ARCHIVED && job.retried >= job.max_retry {
                job.retried = 0;
            }
            job.state = STATE_PENDING.to_string();
            job.next_process_at = None;
            (job.queue.clone(), job.unique_key.clone())
        };
        if !unique_key.is_empty() {
            let ttl = chrono::Duration::from_std(self.config.unique_ttl)
                .unwrap_or_else(|_| chrono::Duration::hours(24));
            guard
                .unique_locks
                .insert(unique_key, (task_id.to_string(), now + ttl));
        }
        guard
            .pending
            .entry(target_queue)
            .or_default()
            .push_back(task_id.to_string());
        Ok(true)
    }
}

// ============================================================================
// RedisQueue (Redis Streams + ZSETs + Hash metadata + SETNX dedup)
// ============================================================================

/// Production durable job queue backed by Redis Streams (`XADD` / `XREADGROUP` / `XACK`),
/// sorted sets (`pending`, `active`, `scheduled`, `retry`, `archived`, `completed`),
/// per-job Hash metadata, and `SET NX EX` unique-key deduplication.
pub struct RedisQueue {
    client: redis::Client,
    conn_manager: parking_lot::RwLock<Option<redis::aio::ConnectionManager>>,
    connect_lock: tokio::sync::Mutex<()>,
    config: QueueConfig,
}

impl RedisQueue {
    /// Creates a [`RedisQueue`] from a Redis connection URL (connecting lazily on first command).
    pub fn from_url(redis_url: &str, config: QueueConfig) -> DomainResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| DomainError::Validation(format!("invalid redis_url: {e}")))?;
        Ok(Self::from_client(client, config))
    }

    /// Creates a [`RedisQueue`] from an existing [`redis::Client`].
    pub fn from_client(client: redis::Client, config: QueueConfig) -> Self {
        Self {
            client,
            conn_manager: parking_lot::RwLock::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            config,
        }
    }

    /// Connects eagerly to Redis and returns an initialized [`RedisQueue`].
    pub async fn connect(redis_url: &str, config: QueueConfig) -> DomainResult<Self> {
        let q = Self::from_url(redis_url, config)?;
        q.connection().await?;
        Ok(q)
    }

    async fn connection(&self) -> DomainResult<redis::aio::ConnectionManager> {
        if let Some(conn) = self.conn_manager.read().clone() {
            return Ok(conn);
        }
        let _guard = self.connect_lock.lock().await;
        if let Some(conn) = self.conn_manager.read().clone() {
            return Ok(conn);
        }
        let mgr =
            self.client.get_connection_manager().await.map_err(|e| {
                DomainError::Unavailable(format!("redis queue connect failed: {e}"))
            })?;
        *self.conn_manager.write() = Some(mgr.clone());
        Ok(mgr)
    }

    fn job_key(&self, job_id: &str) -> String {
        format!("{}:job:{job_id}", self.config.key_prefix)
    }

    fn unique_key(&self, unique_key: &str) -> String {
        let digest = hex::encode(Sha256::digest(unique_key.as_bytes()));
        format!("{}:unique:{digest}", self.config.key_prefix)
    }

    fn stream_key(&self, queue: &str) -> String {
        format!("{}:q:{queue}:stream", self.config.key_prefix)
    }

    fn state_zset_key(&self, queue: &str, state: &str) -> String {
        format!("{}:q:{queue}:{state}", self.config.key_prefix)
    }

    fn queues_set_key(&self) -> String {
        format!("{}:queues", self.config.key_prefix)
    }

    async fn ensure_consumer_group(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        queue: &str,
    ) -> DomainResult<()> {
        let stream = self.stream_key(queue);
        let res: redis::RedisResult<String> = redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(&stream)
            .arg(&self.config.consumer_group)
            .arg("0")
            .arg("MKSTREAM")
            .query_async(conn)
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(err) if err.to_string().contains("BUSYGROUP") => Ok(()),
            Err(err) => Err(redis_err("ensure consumer group", err)),
        }
    }

    async fn load_job(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        job_id: &str,
    ) -> DomainResult<Option<(QueuedJob, String)>> {
        let map: HashMap<String, String> = redis::cmd("HGETALL")
            .arg(self.job_key(job_id))
            .query_async(conn)
            .await
            .map_err(|e| redis_err("load job hash", e))?;
        if map.is_empty() {
            return Ok(None);
        }
        let payload: HashMap<String, Value> = map
            .get("payload_json")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let enqueued_ms = map
            .get("enqueued_at_ms")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let next_ms = map
            .get("next_process_at_ms")
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<i64>().ok());
        let completed_ms = map
            .get("completed_at_ms")
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<i64>().ok());

        let job = QueuedJob {
            id: map.get("id").cloned().unwrap_or_else(|| job_id.to_string()),
            queue: map
                .get("queue")
                .cloned()
                .unwrap_or_else(|| QUEUE_DEFAULT.to_string()),
            task_type: map.get("task_type").cloned().unwrap_or_default(),
            unique_key: map.get("unique_key").cloned().unwrap_or_default(),
            payload,
            state: map
                .get("state")
                .cloned()
                .unwrap_or_else(|| STATE_PENDING.to_string()),
            max_retry: map
                .get("max_retry")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(self.config.max_retry),
            retried: map
                .get("retried")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0),
            last_error: map.get("last_error").cloned().unwrap_or_default(),
            enqueued_at: Utc
                .timestamp_millis_opt(enqueued_ms)
                .single()
                .unwrap_or_else(Utc::now),
            next_process_at: next_ms.and_then(|ms| Utc.timestamp_millis_opt(ms).single()),
            completed_at: completed_ms.and_then(|ms| Utc.timestamp_millis_opt(ms).single()),
        };
        let stream_id = map.get("stream_id").cloned().unwrap_or_default();
        Ok(Some((job, stream_id)))
    }

    async fn tracked_queues(
        &self,
        conn: &mut redis::aio::ConnectionManager,
    ) -> DomainResult<Vec<String>> {
        let mut queues: Vec<String> = default_queue_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        let extra: Vec<String> = redis::cmd("SMEMBERS")
            .arg(self.queues_set_key())
            .query_async(conn)
            .await
            .unwrap_or_default();
        for q in extra {
            if !queues.contains(&q) {
                queues.push(q);
            }
        }
        Ok(queues)
    }

    async fn push_pending_stream(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        queue: &str,
        job_id: &str,
        task_type: &str,
        now_ms: i64,
    ) -> DomainResult<()> {
        let _: i64 = redis::cmd("ZADD")
            .arg(self.state_zset_key(queue, STATE_PENDING))
            .arg(now_ms)
            .arg(job_id)
            .query_async(conn)
            .await
            .map_err(|e| redis_err("zadd pending", e))?;
        let _: String = redis::cmd("XADD")
            .arg(self.stream_key(queue))
            .arg("MAXLEN")
            .arg("~")
            .arg(100_000)
            .arg("*")
            .arg("job_id")
            .arg(job_id)
            .arg("task_type")
            .arg(task_type)
            .query_async(conn)
            .await
            .map_err(|e| redis_err("xadd pending stream", e))?;
        Ok(())
    }
}

#[async_trait]
impl QueueBackend for RedisQueue {
    async fn enqueue(&self, task: TaskMessage) -> DomainResult<Option<QueuedJob>> {
        let task = bind_processing_policy(task, &self.config.processing_policy_id)?;
        if task.task_type.trim().is_empty() {
            return Err(DomainError::Validation("task_type is required".into()));
        }
        let queue = normalize_queue_name(&task.queue);
        let mut conn = self.connection().await?;
        let id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let now_ms = now.timestamp_millis();

        if !task.unique_key.trim().is_empty() {
            let ttl_secs = self.config.unique_ttl.as_secs().max(1);
            let acquired: Option<String> = redis::cmd("SET")
                .arg(self.unique_key(&task.unique_key))
                .arg(&id)
                .arg("NX")
                .arg("EX")
                .arg(ttl_secs)
                .query_async(&mut conn)
                .await
                .map_err(|e| redis_err("set unique key", e))?;
            if acquired.is_none() {
                return Ok(None);
            }
        }

        let payload_json = serde_json::to_string(&task.payload)
            .map_err(|e| DomainError::Internal(format!("serialize job payload: {e}")))?;
        let max_retry = self.config.max_retry.max(0);

        let _: i64 = redis::cmd("SADD")
            .arg(self.queues_set_key())
            .arg(&queue)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("track queue", e))?;

        let _: () = redis::cmd("HSET")
            .arg(self.job_key(&id))
            .arg("id")
            .arg(&id)
            .arg("queue")
            .arg(&queue)
            .arg("task_type")
            .arg(&task.task_type)
            .arg("unique_key")
            .arg(&task.unique_key)
            .arg("payload_json")
            .arg(&payload_json)
            .arg("state")
            .arg(STATE_PENDING)
            .arg("max_retry")
            .arg(max_retry)
            .arg("retried")
            .arg(0)
            .arg("last_error")
            .arg("")
            .arg("enqueued_at_ms")
            .arg(now_ms)
            .arg("next_process_at_ms")
            .arg("")
            .arg("completed_at_ms")
            .arg("")
            .arg("stream_id")
            .arg("")
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("hset job metadata", e))?;

        self.push_pending_stream(&mut conn, &queue, &id, &task.task_type, now_ms)
            .await?;

        Ok(Some(QueuedJob {
            id,
            queue,
            task_type: task.task_type,
            unique_key: task.unique_key,
            payload: task.payload,
            state: STATE_PENDING.to_string(),
            max_retry,
            retried: 0,
            last_error: String::new(),
            enqueued_at: now,
            next_process_at: None,
            completed_at: None,
        }))
    }

    async fn dequeue_next(&self, queues: &[&str]) -> DomainResult<Option<QueuedJob>> {
        let default_order = default_queue_names();
        let order: &[&str] = if queues.is_empty() {
            &default_order
        } else {
            queues
        };
        let mut conn = self.connection().await?;
        let now_ms = Utc::now().timestamp_millis();

        for &raw_queue in order {
            let queue = normalize_queue_name(raw_queue);
            self.ensure_consumer_group(&mut conn, &queue).await?;
            let stream = self.stream_key(&queue);

            loop {
                let reply: Option<StreamReadReply> = redis::cmd("XREADGROUP")
                    .arg("GROUP")
                    .arg(&self.config.consumer_group)
                    .arg(&self.config.consumer_id)
                    .arg("COUNT")
                    .arg(1)
                    .arg("STREAMS")
                    .arg(&stream)
                    .arg(">")
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("xreadgroup", e))?;

                let Some(entry) = reply
                    .and_then(|r| r.keys.into_iter().next())
                    .and_then(|k| k.ids.into_iter().next())
                else {
                    break;
                };

                let stream_id = entry.id.clone();
                let job_id: String = entry.get("job_id").unwrap_or_default();
                if job_id.is_empty() {
                    let _: i64 = redis::cmd("XACK")
                        .arg(&stream)
                        .arg(&self.config.consumer_group)
                        .arg(&stream_id)
                        .query_async(&mut conn)
                        .await
                        .unwrap_or(0);
                    continue;
                }

                let Some((mut job, _)) = self.load_job(&mut conn, &job_id).await? else {
                    let _: i64 = redis::cmd("XACK")
                        .arg(&stream)
                        .arg(&self.config.consumer_group)
                        .arg(&stream_id)
                        .query_async(&mut conn)
                        .await
                        .unwrap_or(0);
                    continue;
                };

                if job.state != STATE_PENDING {
                    let _: i64 = redis::cmd("XACK")
                        .arg(&stream)
                        .arg(&self.config.consumer_group)
                        .arg(&stream_id)
                        .query_async(&mut conn)
                        .await
                        .unwrap_or(0);
                    continue;
                }

                let _: i64 = redis::cmd("ZREM")
                    .arg(self.state_zset_key(&queue, STATE_PENDING))
                    .arg(&job_id)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("zrem pending", e))?;
                let _: i64 = redis::cmd("ZADD")
                    .arg(self.state_zset_key(&queue, STATE_ACTIVE))
                    .arg(now_ms)
                    .arg(&job_id)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("zadd active", e))?;
                let _: () = redis::cmd("HSET")
                    .arg(self.job_key(&job_id))
                    .arg("state")
                    .arg(STATE_ACTIVE)
                    .arg("stream_id")
                    .arg(&stream_id)
                    .arg("next_process_at_ms")
                    .arg("")
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("hset active", e))?;

                job.state = STATE_ACTIVE.to_string();
                job.next_process_at = None;
                return Ok(Some(job));
            }
        }
        Ok(None)
    }

    async fn ack(&self, queue: &str, job_id: &str) -> DomainResult<()> {
        let mut conn = self.connection().await?;
        let now_ms = Utc::now().timestamp_millis();
        let Some((job, stream_id)) = self.load_job(&mut conn, job_id).await? else {
            return Err(DomainError::NotFound(format!("job not found: {job_id}")));
        };
        let q = if queue.trim().is_empty() {
            job.queue.clone()
        } else {
            normalize_queue_name(queue)
        };

        if !stream_id.is_empty() {
            let _: i64 = redis::cmd("XACK")
                .arg(self.stream_key(&q))
                .arg(&self.config.consumer_group)
                .arg(&stream_id)
                .query_async(&mut conn)
                .await
                .unwrap_or(0);
        }
        let _: i64 = redis::cmd("ZREM")
            .arg(self.state_zset_key(&q, STATE_ACTIVE))
            .arg(job_id)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zrem active", e))?;
        let _: i64 = redis::cmd("ZREM")
            .arg(self.state_zset_key(&q, STATE_PENDING))
            .arg(job_id)
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        let _: i64 = redis::cmd("ZADD")
            .arg(self.state_zset_key(&q, STATE_COMPLETED))
            .arg(now_ms)
            .arg(job_id)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zadd completed", e))?;
        let _: () = redis::cmd("HSET")
            .arg(self.job_key(job_id))
            .arg("state")
            .arg(STATE_COMPLETED)
            .arg("completed_at_ms")
            .arg(now_ms)
            .arg("next_process_at_ms")
            .arg("")
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("hset completed", e))?;
        let _: i64 = redis::cmd("EXPIRE")
            .arg(self.job_key(job_id))
            .arg(self.config.completed_ttl.as_secs().max(60))
            .query_async(&mut conn)
            .await
            .unwrap_or(0);

        if !job.unique_key.is_empty() {
            let _: i64 = redis::cmd("DEL")
                .arg(self.unique_key(&job.unique_key))
                .query_async(&mut conn)
                .await
                .unwrap_or(0);
        }
        Ok(())
    }

    async fn nack_with_retry(
        &self,
        queue: &str,
        job_id: &str,
        error_message: &str,
        skip_retry: bool,
    ) -> DomainResult<QueuedJob> {
        let mut conn = self.connection().await?;
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let Some((mut job, stream_id)) = self.load_job(&mut conn, job_id).await? else {
            return Err(DomainError::NotFound(format!("job not found: {job_id}")));
        };
        let q = if queue.trim().is_empty() {
            job.queue.clone()
        } else {
            normalize_queue_name(queue)
        };

        if !stream_id.is_empty() {
            let _: i64 = redis::cmd("XACK")
                .arg(self.stream_key(&q))
                .arg(&self.config.consumer_group)
                .arg(&stream_id)
                .query_async(&mut conn)
                .await
                .unwrap_or(0);
        }
        let _: i64 = redis::cmd("ZREM")
            .arg(self.state_zset_key(&q, STATE_ACTIVE))
            .arg(job_id)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zrem active on nack", e))?;

        job.last_error = error_message.to_string();
        let will_retry = !skip_retry && job.retried < job.max_retry;
        if will_retry {
            job.retried += 1;
            let delay = retry_backoff_delay(
                job.retried,
                self.config.base_retry_delay,
                self.config.max_retry_delay,
            );
            let next_at = now
                + chrono::Duration::from_std(delay)
                    .unwrap_or_else(|_| chrono::Duration::seconds(5));
            let next_ms = next_at.timestamp_millis();
            job.state = STATE_RETRY.to_string();
            job.next_process_at = Some(next_at);

            let _: () = redis::cmd("HSET")
                .arg(self.job_key(job_id))
                .arg("state")
                .arg(STATE_RETRY)
                .arg("retried")
                .arg(job.retried)
                .arg("last_error")
                .arg(&job.last_error)
                .arg("next_process_at_ms")
                .arg(next_ms)
                .query_async(&mut conn)
                .await
                .map_err(|e| redis_err("hset retry", e))?;
            let _: i64 = redis::cmd("ZADD")
                .arg(self.state_zset_key(&q, STATE_RETRY))
                .arg(next_ms)
                .arg(job_id)
                .query_async(&mut conn)
                .await
                .map_err(|e| redis_err("zadd retry", e))?;
            if !job.unique_key.is_empty() {
                let _: i64 = redis::cmd("EXPIRE")
                    .arg(self.unique_key(&job.unique_key))
                    .arg(self.config.unique_ttl.as_secs().max(60))
                    .query_async(&mut conn)
                    .await
                    .unwrap_or(0);
            }
        } else {
            job.state = STATE_ARCHIVED.to_string();
            job.next_process_at = None;
            let _: () = redis::cmd("HSET")
                .arg(self.job_key(job_id))
                .arg("state")
                .arg(STATE_ARCHIVED)
                .arg("retried")
                .arg(job.retried)
                .arg("last_error")
                .arg(&job.last_error)
                .arg("next_process_at_ms")
                .arg("")
                .query_async(&mut conn)
                .await
                .map_err(|e| redis_err("hset archived", e))?;
            let _: i64 = redis::cmd("ZADD")
                .arg(self.state_zset_key(&q, STATE_ARCHIVED))
                .arg(now_ms)
                .arg(job_id)
                .query_async(&mut conn)
                .await
                .map_err(|e| redis_err("zadd archived", e))?;
            if !job.unique_key.is_empty() {
                let _: i64 = redis::cmd("DEL")
                    .arg(self.unique_key(&job.unique_key))
                    .query_async(&mut conn)
                    .await
                    .unwrap_or(0);
            }
        }
        Ok(job)
    }

    async fn move_due_retries(&self, now: DateTime<Utc>) -> DomainResult<usize> {
        let mut conn = self.connection().await?;
        let now_ms = now.timestamp_millis();
        let queues = self.tracked_queues(&mut conn).await?;
        let mut moved = 0usize;

        for queue in queues {
            for state in [STATE_RETRY, STATE_SCHEDULED] {
                let zset = self.state_zset_key(&queue, state);
                let due_ids: Vec<String> = redis::cmd("ZRANGEBYSCORE")
                    .arg(&zset)
                    .arg("-inf")
                    .arg(now_ms)
                    .arg("LIMIT")
                    .arg(0)
                    .arg(100)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("zrangebyscore due retries", e))?;

                for job_id in due_ids {
                    let removed: i64 = redis::cmd("ZREM")
                        .arg(&zset)
                        .arg(&job_id)
                        .query_async(&mut conn)
                        .await
                        .map_err(|e| redis_err("zrem due retry", e))?;
                    if removed == 0 {
                        continue;
                    }
                    let Some((job, _)) = self.load_job(&mut conn, &job_id).await? else {
                        continue;
                    };
                    let _: () = redis::cmd("HSET")
                        .arg(self.job_key(&job_id))
                        .arg("state")
                        .arg(STATE_PENDING)
                        .arg("next_process_at_ms")
                        .arg("")
                        .query_async(&mut conn)
                        .await
                        .map_err(|e| redis_err("hset promoted pending", e))?;
                    self.push_pending_stream(&mut conn, &queue, &job_id, &job.task_type, now_ms)
                        .await?;
                    moved += 1;
                }
            }
        }
        Ok(moved)
    }

    async fn health(&self) -> DomainResult<()> {
        let mut conn = self.connection().await?;
        let pong: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("ping", e))?;
        if pong.eq_ignore_ascii_case("PONG") {
            Ok(())
        } else {
            Err(DomainError::Unavailable(format!(
                "unexpected redis PING response: {pong}"
            )))
        }
    }
}

#[async_trait]
impl TaskPublisher for RedisQueue {
    async fn publish(&self, task: TaskMessage) -> DomainResult<()> {
        self.enqueue(task).await?;
        Ok(())
    }
}

#[async_trait]
impl QueueInspector for RedisQueue {
    async fn queue_info(&self, queue: &str) -> DomainResult<QueueStats> {
        let q = normalize_queue_name(queue);
        let mut conn = self.connection().await?;
        let now_ms = Utc::now().timestamp_millis();

        let pending: i64 = redis::cmd("ZCARD")
            .arg(self.state_zset_key(&q, STATE_PENDING))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zcard pending", e))?;
        let active: i64 = redis::cmd("ZCARD")
            .arg(self.state_zset_key(&q, STATE_ACTIVE))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zcard active", e))?;
        let scheduled: i64 = redis::cmd("ZCARD")
            .arg(self.state_zset_key(&q, STATE_SCHEDULED))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zcard scheduled", e))?;
        let retry: i64 = redis::cmd("ZCARD")
            .arg(self.state_zset_key(&q, STATE_RETRY))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zcard retry", e))?;
        let archived: i64 = redis::cmd("ZCARD")
            .arg(self.state_zset_key(&q, STATE_ARCHIVED))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zcard archived", e))?;

        let oldest: Vec<(String, f64)> = redis::cmd("ZRANGE")
            .arg(self.state_zset_key(&q, STATE_PENDING))
            .arg(0)
            .arg(0)
            .arg("WITHSCORES")
            .query_async(&mut conn)
            .await
            .unwrap_or_default();
        let latency_ms = oldest
            .first()
            .map(|(_, score)| (now_ms - (*score as i64)).max(0))
            .unwrap_or(0);

        Ok(QueueStats {
            name: q,
            size: pending + active + scheduled + retry + archived,
            pending,
            active,
            scheduled,
            retry,
            archived,
            paused: false,
            latency_ms,
        })
    }

    async fn list_tasks(
        &self,
        queue: Option<&str>,
        states: &[String],
        limit: usize,
    ) -> DomainResult<Vec<QueueTaskInfo>> {
        let mut conn = self.connection().await?;
        let cap = if limit == 0 { 100 } else { limit };
        let target_queues: Vec<String> = match queue {
            Some(q) if !q.trim().is_empty() => vec![normalize_queue_name(q)],
            _ => self.tracked_queues(&mut conn).await?,
        };
        let target_states: Vec<String> = if states.is_empty() {
            vec![
                STATE_PENDING.into(),
                STATE_ACTIVE.into(),
                STATE_SCHEDULED.into(),
                STATE_RETRY.into(),
                STATE_ARCHIVED.into(),
            ]
        } else {
            states
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        };

        let mut out = Vec::new();
        for q in target_queues {
            for state in &target_states {
                if out.len() >= cap {
                    break;
                }
                let remaining = cap - out.len();
                let ids: Vec<String> = redis::cmd("ZRANGE")
                    .arg(self.state_zset_key(&q, state))
                    .arg(0)
                    .arg((remaining as isize) - 1)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| redis_err("zrange list_tasks", e))?;
                for id in ids {
                    if let Some((job, _)) = self.load_job(&mut conn, &id).await? {
                        out.push(job.to_task_info());
                    }
                    if out.len() >= cap {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    async fn get_task(&self, queue: &str, task_id: &str) -> DomainResult<Option<QueueTaskInfo>> {
        let mut conn = self.connection().await?;
        let q = queue.trim();
        let Some((job, _)) = self.load_job(&mut conn, task_id).await? else {
            return Ok(None);
        };
        if !q.is_empty() && job.queue != q {
            return Ok(None);
        }
        Ok(Some(job.to_task_info()))
    }

    async fn run_task(&self, queue: &str, task_id: &str) -> DomainResult<bool> {
        let mut conn = self.connection().await?;
        let Some((mut job, _)) = self.load_job(&mut conn, task_id).await? else {
            return Ok(false);
        };
        let q = queue.trim();
        if !q.is_empty() && job.queue != q {
            return Ok(false);
        }
        if !matches!(
            job.state.as_str(),
            STATE_RETRY | STATE_SCHEDULED | STATE_ARCHIVED
        ) {
            return Ok(false);
        }

        let removed: i64 = redis::cmd("ZREM")
            .arg(self.state_zset_key(&job.queue, &job.state))
            .arg(task_id)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("zrem run_task", e))?;
        if removed == 0 {
            return Ok(false);
        }

        if job.state == STATE_ARCHIVED && job.retried >= job.max_retry {
            job.retried = 0;
        }
        let now_ms = Utc::now().timestamp_millis();
        let _: () = redis::cmd("HSET")
            .arg(self.job_key(task_id))
            .arg("state")
            .arg(STATE_PENDING)
            .arg("retried")
            .arg(job.retried)
            .arg("next_process_at_ms")
            .arg("")
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_err("hset run_task", e))?;

        if !job.unique_key.is_empty() {
            let _: String = redis::cmd("SET")
                .arg(self.unique_key(&job.unique_key))
                .arg(task_id)
                .arg("EX")
                .arg(self.config.unique_ttl.as_secs().max(60))
                .query_async(&mut conn)
                .await
                .unwrap_or_default();
        }
        self.push_pending_stream(&mut conn, &job.queue, task_id, &job.task_type, now_ms)
            .await?;
        Ok(true)
    }
}

fn redis_err(op: &str, err: redis::RedisError) -> DomainError {
    DomainError::Unavailable(format!("redis queue {op} failed: {err}"))
}

/// Priority ordering helper returning the canonical queue order (`critical > default > low > bulk`).
pub fn priority_queues() -> [&'static str; 4] {
    [QUEUE_CRITICAL, QUEUE_DEFAULT, QUEUE_LOW, QUEUE_BULK]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn in_memory_queue_dedup_priority_retry_archive_and_requeue() {
        let queue = InMemoryQueue::with_config(QueueConfig {
            max_retry: 2,
            base_retry_delay: Duration::from_secs(10),
            max_retry_delay: Duration::from_secs(60),
            ..Default::default()
        });

        // Enqueue out-of-order across all 4 priority queues.
        let bulk = queue
            .enqueue(TaskMessage {
                task_type: "bulk.job".into(),
                queue: QUEUE_BULK.into(),
                unique_key: "u:bulk".into(),
                payload: HashMap::from([("n".into(), json!(4))]),
            })
            .await
            .unwrap()
            .unwrap();
        let low = queue
            .enqueue(TaskMessage {
                task_type: "low.job".into(),
                queue: QUEUE_LOW.into(),
                unique_key: "u:low".into(),
                payload: HashMap::from([("n".into(), json!(3))]),
            })
            .await
            .unwrap()
            .unwrap();
        let default_job = queue
            .enqueue(TaskMessage {
                task_type: "default.job".into(),
                queue: String::new(), // blank defaults to "default"
                unique_key: "u:default".into(),
                payload: HashMap::from([("n".into(), json!(2))]),
            })
            .await
            .unwrap()
            .unwrap();
        let critical = queue
            .enqueue(TaskMessage {
                task_type: "critical.job".into(),
                queue: QUEUE_CRITICAL.into(),
                unique_key: "u:critical".into(),
                payload: HashMap::from([("n".into(), json!(1))]),
            })
            .await
            .unwrap()
            .unwrap();

        // Duplicate unique_key must be deduplicated while job is in-flight.
        let dup = queue
            .enqueue(TaskMessage {
                task_type: "critical.job".into(),
                queue: QUEUE_CRITICAL.into(),
                unique_key: "u:critical".into(),
                payload: HashMap::new(),
            })
            .await
            .unwrap();
        assert!(dup.is_none());

        // Priority dequeue order: critical > default > low > bulk.
        let d1 = queue.dequeue_next(&[]).await.unwrap().unwrap();
        assert_eq!(d1.id, critical.id);
        assert_eq!(d1.state, STATE_ACTIVE);

        let d2 = queue.dequeue_next(&[]).await.unwrap().unwrap();
        assert_eq!(d2.id, default_job.id);
        assert_eq!(d2.queue, QUEUE_DEFAULT);

        let d3 = queue.dequeue_next(&[]).await.unwrap().unwrap();
        assert_eq!(d3.id, low.id);

        let d4 = queue.dequeue_next(&[]).await.unwrap().unwrap();
        assert_eq!(d4.id, bulk.id);

        assert!(queue.dequeue_next(&[]).await.unwrap().is_none());

        // Ack critical job -> releases unique_key lock so a fresh job with same key can enqueue later.
        queue.ack(QUEUE_CRITICAL, &d1.id).await.unwrap();
        let crit_stats = queue.queue_info(QUEUE_CRITICAL).await.unwrap();
        assert_eq!(crit_stats.size, 0);
        assert_eq!(crit_stats.active, 0);

        let re_enqueued = queue
            .enqueue(TaskMessage {
                task_type: "critical.job".into(),
                queue: QUEUE_CRITICAL.into(),
                unique_key: "u:critical".into(),
                payload: HashMap::new(),
            })
            .await
            .unwrap();
        assert!(re_enqueued.is_some());

        // Test retry exponential backoff + dead-letter archival on `default_job`.
        let r1 = queue
            .nack_with_retry(QUEUE_DEFAULT, &d2.id, "transient 1", false)
            .await
            .unwrap();
        assert_eq!(r1.state, STATE_RETRY);
        assert_eq!(r1.retried, 1);
        let next1 = r1.next_process_at.unwrap();

        // Not due yet at current time -> move_due_retries moves 0.
        assert_eq!(queue.move_due_retries(Utc::now()).await.unwrap(), 0);
        // Due after backoff -> moves back to pending.
        assert_eq!(
            queue
                .move_due_retries(next1 + chrono::Duration::seconds(1))
                .await
                .unwrap(),
            1
        );

        let d2_retry1 = queue.dequeue_next(&[QUEUE_DEFAULT]).await.unwrap().unwrap();
        assert_eq!(d2_retry1.id, d2.id);
        let r2 = queue
            .nack_with_retry(QUEUE_DEFAULT, &d2.id, "transient 2", false)
            .await
            .unwrap();
        assert_eq!(r2.state, STATE_RETRY);
        assert_eq!(r2.retried, 2);
        let next2 = r2.next_process_at.unwrap();
        // Second retry delay (~20s) must exceed first (~10s).
        assert!(next2.signed_duration_since(next1).num_seconds() >= 9);

        assert_eq!(
            queue
                .move_due_retries(next2 + chrono::Duration::seconds(1))
                .await
                .unwrap(),
            1
        );
        let d2_retry2 = queue.dequeue_next(&[QUEUE_DEFAULT]).await.unwrap().unwrap();
        assert_eq!(d2_retry2.id, d2.id);

        // Third failure exceeds max_retry=2 -> archived (dead-letter)!
        let archived = queue
            .nack_with_retry(QUEUE_DEFAULT, &d2.id, "permanent fail", false)
            .await
            .unwrap();
        assert_eq!(archived.state, STATE_ARCHIVED);
        assert_eq!(archived.last_error, "permanent fail");

        let stats = queue.queue_info(QUEUE_DEFAULT).await.unwrap();
        assert_eq!(stats.archived, 1);
        assert_eq!(stats.pending, 0);

        let listed = queue
            .list_tasks(Some(QUEUE_DEFAULT), &[STATE_ARCHIVED.into()], 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, d2.id);

        // QueueInspector::run_task promotes archived job back to pending!
        assert!(queue.run_task(QUEUE_DEFAULT, &d2.id).await.unwrap());
        let promoted = queue
            .get_task(QUEUE_DEFAULT, &d2.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(promoted.state, STATE_PENDING);
        assert_eq!(promoted.retried, 0);

        let stats_after = queue.queue_info(QUEUE_DEFAULT).await.unwrap();
        assert_eq!(stats_after.archived, 0);
        assert_eq!(stats_after.pending, 1);
    }

    #[test]
    fn retry_backoff_doubles_and_caps() {
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(30);
        assert_eq!(retry_backoff_delay(1, base, max), Duration::from_secs(5));
        assert_eq!(retry_backoff_delay(2, base, max), Duration::from_secs(10));
        assert_eq!(retry_backoff_delay(3, base, max), Duration::from_secs(20));
        assert_eq!(retry_backoff_delay(4, base, max), Duration::from_secs(30));
        assert_eq!(retry_backoff_delay(99, base, max), Duration::from_secs(30));
    }
}
