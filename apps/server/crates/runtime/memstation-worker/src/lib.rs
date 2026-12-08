//! Native Rust Redis Streams/ZSET job queue, outbox relay, scheduler, deletion recovery,
//! and background worker runtime replacing Go's `hibiken/asynq`.

pub mod handlers;
pub mod inspector;
pub mod queue;
pub mod recovery;
pub mod relay;
pub mod scheduler;
pub mod tasks;

pub use handlers::{WorkerConfig, WorkerRuntime, WorkerServices, dispatch_task};
pub use inspector::*;
pub use queue::{
    DEFAULT_COMPLETED_TTL_SECS, DEFAULT_CONSUMER_GROUP, DEFAULT_MAX_RETRY, DEFAULT_REDIS_PREFIX,
    DEFAULT_RETRY_BASE_DELAY_SECS, DEFAULT_RETRY_MAX_DELAY_SECS, DEFAULT_UNIQUE_TTL_SECS,
    InMemoryQueue, QueueBackend, QueueConfig, QueuedJob, RedisQueue, STATE_ACTIVE, STATE_ARCHIVED,
    STATE_COMPLETED, STATE_PENDING, STATE_RETRY, STATE_SCHEDULED, normalize_queue_name,
    priority_queues, retry_backoff_delay,
};
pub use recovery::{
    DeletionRecoveryDeps, DeletionRecoveryReport, enforce_workspace_tombstones,
    verify_and_replay_deletion_journal,
};
pub use relay::{
    DEFAULT_RELAY_BATCH_SIZE, MemoryTaskAuthority, MemoryTaskScope, OutboxRelay, RelayFlushReport,
    StoreTaskAuthority,
};
pub use scheduler::{Scheduler, SchedulerConfig};
pub use tasks::{
    AnalysisPayload, ConversationFinalizePayload, EVENT_CONVERSATION_FINALIZED,
    EVENT_KEY_MEMORY_GRAPH_SYNC_REQUESTED, EVENT_MEMORY_EMBEDDING_DELETED,
    EVENT_MEMORY_EMBEDDING_REQUESTED, EVENT_MEMORY_LIFECYCLE_REQUESTED,
    EVENT_MEMORY_REBUILD_REQUESTED, EmbeddingDeletePayload, EmbeddingPayload,
    KeyMemoryGraphSyncPayload, KeyMemoryReconcilePayload, LifecycleExecutePayload,
    MediaExtractPayload, MemoryRebuildActivatePayload, MemoryRebuildConversationPayload,
    SummaryPayload, TYPE_ANALYSIS_EXTRACT, TYPE_CONVERSATION_FINALIZE, TYPE_EMBEDDING_DELETE,
    TYPE_EMBEDDING_GENERATE, TYPE_GENERATION_REBUILD, TYPE_KEY_MEMORY_GRAPH_SYNC,
    TYPE_KEY_MEMORY_RECONCILE, TYPE_KEY_MEMORY_SYNC, TYPE_LIFECYCLE_EXECUTE, TYPE_MEDIA_EXTRACT,
    TYPE_MEMORY_REBUILD_ACTIVATE, TYPE_MEMORY_REBUILD_CONVERSATION, TYPE_SOURCE_INDEX,
    TYPE_SUMMARY_GENERATE, bind_processing_policy, is_processing_task_type, map_outbox_to_task,
    payload_from_map, payload_to_map,
};
