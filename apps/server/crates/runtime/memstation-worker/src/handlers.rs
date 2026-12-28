//! Background worker runtime and task handlers for MemStation's full memory pipeline:
//!
//! - `conversation.finalize` / `media.extract` / `source.index` / `summary.generate`
//! - `embedding.generate` / `embedding.delete`
//! - `analysis.extract` (facts with supersession edges, impressions, generic items, episodes, relations)
//! - `keymemory.reconcile` / `keymemory.graph.sync`
//! - `memory.generation.rebuild` / `memory.rebuild.conversation` / `memory.rebuild.activate`
//! - `memory.lifecycle.execute`

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use memstation_cache::JsonStore;
use memstation_domain::{
    AuditEvent, ContentBlockType, ConversationRecord, ConversationSegment, DomainError,
    DomainResult, EmbeddingInput, KeyMemory, MEMORY_RELATION_DERIVED_FROM,
    MEMORY_RELATION_MENTIONS_ENTITY, MEMORY_RELATION_SUPERSEDES, MemoryDocument, MemoryEvidence,
    MemoryGeneration, MemoryRelation, MemoryType, MessagePart, MessageRole, TaskMessage,
    clamp_decay_factor, clamp_importance, classify_time_tier, derive_activity_at, metadata_bool,
    metadata_string,
};
use memstation_extractor::{ExtractionPurpose, MAX_WINDOW_CHARS, Observation, Span};
use memstation_service::{
    AnalysisInput, AnalysisService, BrokerScope, Embedder, MemoryGenerationService,
    MemoryWritePolicy, ProcessingService, TaskPublisher, build_conversation_segments,
};
use memstation_store::{
    AuditRepository, BlobStore, ConversationRepository, ConversationStateUpdate, DeletionJournal,
    IngestionRepository, LifecycleRepository, MediaRepository, MemoryGenerationSource,
    MemoryKeywordRecord, MemoryRepository, MemorySourceSnapshot, VectorStore, VectorUpsert,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::inspector::{QUEUE_BULK, QUEUE_DEFAULT, QUEUE_LOW, default_queue_names};
use crate::queue::{QueueBackend, QueuedJob};
use crate::recovery::{
    DeletionRecoveryDeps, DeletionRecoveryReport, enforce_workspace_tombstones,
    verify_and_replay_deletion_journal,
};
use crate::tasks::{
    AnalysisPayload, ConversationFinalizePayload, EmbeddingDeletePayload, EmbeddingPayload,
    KeyMemoryGraphSyncPayload, KeyMemoryReconcilePayload, LifecycleExecutePayload,
    MediaExtractPayload, MemoryRebuildActivatePayload, MemoryRebuildConversationPayload,
    SummaryPayload, TYPE_ANALYSIS_EXTRACT, TYPE_CONVERSATION_FINALIZE, TYPE_EMBEDDING_DELETE,
    TYPE_EMBEDDING_GENERATE, TYPE_GENERATION_REBUILD, TYPE_KEY_MEMORY_GRAPH_SYNC,
    TYPE_KEY_MEMORY_RECONCILE, TYPE_KEY_MEMORY_SYNC, TYPE_LIFECYCLE_EXECUTE, TYPE_MEDIA_EXTRACT,
    TYPE_MEMORY_REBUILD_ACTIVATE, TYPE_MEMORY_REBUILD_CONVERSATION, TYPE_SOURCE_INDEX,
    TYPE_SUMMARY_GENERATE, effective_workspace, payload_from_map, payload_to_map,
};

const DEFAULT_SEGMENT_MAX_CHARS: usize = 2000;
const DEFAULT_SEGMENT_OVERLAP_MESSAGES: usize = 1;
const KEY_MEMORY_CACHE_PREFIX: &str = "keymem:";
const AUTO_KEY_MIN_CONFIDENCE: f64 = 0.85;
const AUTO_KEY_MIN_IMPORTANCE: f64 = 1.4;

/// Runtime configuration for [`WorkerRuntime`].
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub concurrency: usize,
    pub queues: Vec<String>,
    pub poll_interval: Duration,
    pub shutdown_grace_period: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            concurrency: 4,
            queues: default_queue_names()
                .into_iter()
                .map(str::to_string)
                .collect(),
            poll_interval: Duration::from_millis(100),
            shutdown_grace_period: Duration::from_secs(30),
        }
    }
}

/// Service and repository dependencies injected into [`WorkerRuntime`].
#[derive(Clone)]
pub struct WorkerServices {
    pub conversations: Arc<dyn ConversationRepository>,
    pub memories: Arc<dyn MemoryRepository>,
    pub vectors: Option<Arc<dyn VectorStore>>,
    pub embedder: Option<Arc<dyn Embedder>>,
    pub analysis: Option<Arc<AnalysisService>>,
    pub processing: Option<Arc<ProcessingService>>,
    pub generations: Option<Arc<MemoryGenerationService>>,
    pub lifecycle: Option<Arc<dyn LifecycleRepository>>,
    pub ingestion: Option<Arc<dyn IngestionRepository>>,
    pub media: Option<Arc<dyn MediaRepository>>,
    pub blobs: Option<Arc<dyn BlobStore>>,
    pub audit: Option<Arc<dyn AuditRepository>>,
    pub deletion_journal: Option<Arc<dyn DeletionJournal>>,
    pub expected_deployment_id: Option<String>,
    pub cache: Option<JsonStore>,
    pub publisher: Arc<dyn TaskPublisher>,
    pub embedding_model: String,
    pub embedding_dimensions: usize,
    pub allowed_key_memory_keys: HashSet<String>,
    pub semantic_episodes_enabled: bool,
    pub segment_max_chars: usize,
    pub segment_overlap_messages: usize,
}

impl WorkerServices {
    /// Creates a minimal [`WorkerServices`] bundle with sensible defaults.
    pub fn new(
        conversations: Arc<dyn ConversationRepository>,
        memories: Arc<dyn MemoryRepository>,
        publisher: Arc<dyn TaskPublisher>,
    ) -> Self {
        Self {
            conversations,
            memories,
            vectors: None,
            embedder: None,
            analysis: None,
            processing: None,
            generations: None,
            lifecycle: None,
            ingestion: None,
            media: None,
            blobs: None,
            audit: None,
            deletion_journal: None,
            expected_deployment_id: None,
            cache: None,
            publisher,
            embedding_model: String::new(),
            embedding_dimensions: 0,
            allowed_key_memory_keys: HashSet::new(),
            semantic_episodes_enabled: false,
            segment_max_chars: DEFAULT_SEGMENT_MAX_CHARS,
            segment_overlap_messages: DEFAULT_SEGMENT_OVERLAP_MESSAGES,
        }
    }
}

/// Bounded-concurrency background worker runtime polling [`QueueBackend`] across priority queues
/// until a shutdown signal is observed on a [`watch::Receiver<bool>`].
pub struct WorkerRuntime {
    queue: Arc<dyn QueueBackend>,
    services: WorkerServices,
    config: WorkerConfig,
}

impl WorkerRuntime {
    pub fn new(
        queue: Arc<dyn QueueBackend>,
        services: WorkerServices,
        config: WorkerConfig,
    ) -> Self {
        Self {
            queue,
            services,
            config,
        }
    }

    pub fn services(&self) -> &WorkerServices {
        &self.services
    }

    pub fn queue(&self) -> &Arc<dyn QueueBackend> {
        &self.queue
    }

    /// Runs the worker loop until `*shutdown.borrow()` becomes `true`, then waits up to
    /// `shutdown_grace_period` for all in-flight jobs to finish cleanly.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> DomainResult<()> {
        let concurrency = self.config.concurrency.max(1);
        let mut workers = JoinSet::new();
        let queues: Vec<String> = if self.config.queues.is_empty() {
            default_queue_names()
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            self.config.queues.clone()
        };
        let poll_interval = self.config.poll_interval.max(Duration::from_millis(5));

        let queue_refs: Vec<&str> = queues.iter().map(String::as_str).collect();
        while !*shutdown.borrow() {
            // Reap finished tasks between polls. Do not race join_next against a Redis
            // claim: cancelling a successful network request can strand its delivery.
            while let Some(result) = workers.try_join_next() {
                if let Err(err) = result {
                    tracing::error!(error = %err, "worker task panicked");
                }
            }
            let next = tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() { break; }
                    continue;
                }
                result = workers.join_next(), if workers.len() >= concurrency => {
                    if let Some(Err(err)) = result {
                        tracing::error!(error = %err, "worker task panicked");
                    }
                    continue;
                }
                next = self.queue.dequeue_next(&queue_refs), if workers.len() < concurrency => next,
            };
            match next {
                Ok(Some(job)) => {
                    let queue = Arc::clone(&self.queue);
                    let services = self.services.clone();
                    workers.spawn(async move {
                        if let Err(err) = execute_and_settle(queue, &services, job).await {
                            tracing::error!(error = %err, "worker delivery failed");
                        }
                    });
                    continue;
                }
                Ok(None) => {}
                Err(err) => tracing::error!(error = %err, "worker dequeue failed"),
            }
            tokio::select! {
                changed = shutdown.changed() => if changed.is_err() { break; },
                _ = tokio::time::sleep(poll_interval) => {}
            }
        }

        let drain = async {
            while let Some(result) = workers.join_next().await {
                if let Err(err) = result {
                    tracing::error!(error = %err, "worker task panicked during shutdown");
                }
            }
        };
        if tokio::time::timeout(self.config.shutdown_grace_period, drain)
            .await
            .is_err()
        {
            tracing::warn!(
                remaining = workers.len(),
                "worker shutdown grace period expired"
            );
            workers.shutdown().await;
        }
        Ok(())
    }

    /// Dequeues and processes at most one job in priority order, settling it via `ack` or
    /// `nack_with_retry`. Returns `Ok(true)` when a job was processed, `Ok(false)` when idle.
    pub async fn process_one(&self) -> DomainResult<bool> {
        let queues: Vec<String> = if self.config.queues.is_empty() {
            default_queue_names()
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            self.config.queues.clone()
        };
        let queue_refs: Vec<&str> = queues.iter().map(String::as_str).collect();
        let Some(job) = self.queue.dequeue_next(&queue_refs).await? else {
            return Ok(false);
        };
        execute_and_settle(Arc::clone(&self.queue), &self.services, job).await?;
        Ok(true)
    }

    /// Processes queued jobs sequentially until all configured queues are empty or `max_jobs`
    /// have been executed. Returns the number of jobs processed.
    pub async fn drain(&self, max_jobs: usize) -> DomainResult<usize> {
        let cap = if max_jobs == 0 { usize::MAX } else { max_jobs };
        let mut processed = 0usize;
        while processed < cap {
            if !self.process_one().await? {
                break;
            }
            processed += 1;
        }
        Ok(processed)
    }

    /// Dispatches a single [`QueuedJob`] directly to its handler without touching queue state.
    pub async fn dispatch(&self, job: &QueuedJob) -> DomainResult<()> {
        dispatch_task(&self.services, job).await
    }
}

async fn execute_and_settle(
    queue: Arc<dyn QueueBackend>,
    services: &WorkerServices,
    job: QueuedJob,
) -> DomainResult<()> {
    let dispatch = dispatch_task(services, &job);
    tokio::pin!(dispatch);
    let result = loop {
        tokio::select! {
            result = &mut dispatch => break result,
            _ = tokio::time::sleep(crate::queue::LEASE_HEARTBEAT) => {
                queue.renew(&job).await?;
            }
        }
    };
    match result {
        Ok(()) | Err(DomainError::MemoryTaskObsolete) => queue.ack(&job).await,
        Err(err) => {
            let skip_retry = is_non_retryable(&err);
            tracing::warn!(
                job_id = %job.id,
                task_type = %job.task_type,
                skip_retry,
                error = %err,
                "worker task execution failed"
            );
            let delivery = queue
                .nack_with_retry(&job, &err.to_string(), skip_retry)
                .await?;
            record_delivery(
                services,
                &delivery,
                memstation_store::IngestionOutcome::Failed {
                    retries: delivery.retried,
                    retry_at: delivery.next_process_at,
                    dead_letter: delivery.state == crate::queue::STATE_ARCHIVED,
                },
            )
            .await
        }
    }
}

async fn record_delivery(
    services: &WorkerServices,
    job: &QueuedJob,
    outcome: memstation_store::IngestionOutcome<'_>,
) -> DomainResult<()> {
    let Some(ingestion) = &services.ingestion else {
        return Ok(());
    };
    if !matches!(
        job.task_type.as_str(),
        TYPE_CONVERSATION_FINALIZE
            | TYPE_SOURCE_INDEX
            | TYPE_SUMMARY_GENERATE
            | TYPE_ANALYSIS_EXTRACT
            | TYPE_EMBEDDING_GENERATE
    ) {
        return Ok(());
    }
    let field = |key: &str| {
        job.payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let user_id = field("user_id");
    let workspace_id = field("workspace_id");
    if user_id.is_empty() || workspace_id.is_empty() {
        return Ok(());
    }
    ingestion
        .record_step(memstation_store::IngestionStep {
            user_id,
            workspace_id,
            generation_id: field("generation_id"),
            conversation_id: field("conversation_id"),
            node_id: field("node_id"),
            task_type: &job.task_type,
            outcome,
        })
        .await
}

async fn task_conversation(
    services: &WorkerServices,
    user: &str,
    ws: &str,
    id: &str,
) -> DomainResult<ConversationRecord> {
    let conv = services.conversations.get_conversation(user, id).await?;
    if conv.user_id != user || (!ws.is_empty() && conv.workspace_id != ws) {
        return Err(DomainError::AccessDenied);
    }
    if conv.finalize_status == "invalidated" {
        return Err(DomainError::MemoryTaskObsolete);
    }
    Ok(conv)
}

fn is_non_retryable(err: &DomainError) -> bool {
    match err {
        DomainError::Validation(msg) => !is_retryable_llm_output_error(msg),
        DomainError::AccessDenied
        | DomainError::AccessNotFound
        | DomainError::ConversationNotFound
        | DomainError::MemoryTaskObsolete => true,
        _ => false,
    }
}

fn is_retryable_llm_output_error(msg: &str) -> bool {
    msg.starts_with("memory LLM returned invalid JSON object")
        || msg.starts_with("memory LLM validation correction failed:")
        || msg.starts_with("memory LLM schema correction exhausted")
}

/// Core task dispatcher routing each task type to its handler.
pub async fn dispatch_task(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let result = match job.task_type.as_str() {
        TYPE_CONVERSATION_FINALIZE => handle_conversation_finalize(services, job).await,
        TYPE_MEDIA_EXTRACT => handle_media_extract(services, job).await,
        TYPE_SOURCE_INDEX => handle_source_index(services, job).await,
        TYPE_SUMMARY_GENERATE => handle_summary_generate(services, job).await,
        TYPE_EMBEDDING_GENERATE => handle_embedding_generate(services, job).await,
        TYPE_EMBEDDING_DELETE => handle_embedding_delete(services, job).await,
        TYPE_ANALYSIS_EXTRACT => handle_analysis_extract(services, job).await,
        TYPE_KEY_MEMORY_RECONCILE => handle_key_memory_reconcile(services, job).await,
        TYPE_KEY_MEMORY_GRAPH_SYNC | TYPE_KEY_MEMORY_SYNC => {
            handle_key_memory_graph_sync(services, job).await
        }
        TYPE_GENERATION_REBUILD => handle_generation_rebuild_orchestrate(services, job).await,
        TYPE_MEMORY_REBUILD_CONVERSATION => handle_memory_rebuild_conversation(services, job).await,
        TYPE_MEMORY_REBUILD_ACTIVATE => handle_memory_rebuild_activate(services, job).await,
        TYPE_LIFECYCLE_EXECUTE => handle_lifecycle_execute(services, job).await,
        other => Err(DomainError::Validation(format!(
            "unsupported worker task type: {other}"
        ))),
    };
    result?;
    if job.task_type != TYPE_EMBEDDING_GENERATE {
        record_delivery(services, job, memstation_store::IngestionOutcome::Processed).await?;
    }
    Ok(())
}

// ============================================================================
// Conversation finalize, media extract, source index, summary generate
// ============================================================================

async fn handle_conversation_finalize(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: ConversationFinalizePayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    let conv = task_conversation(
        services,
        &payload.user_id,
        &payload.workspace_id,
        &payload.conversation_id,
    )
    .await?;
    let ws = effective_workspace(
        &conv.user_id,
        first_non_empty(&payload.workspace_id, &conv.workspace_id),
    );
    let finalize_status = if payload.finalize_status.trim().is_empty() {
        "ended".to_string()
    } else {
        payload.finalize_status.clone()
    };

    if let Some(gens) = &services.generations
        && conversation_source_retain_enabled(&conv)
    {
        let _ = gens.capture_source_snapshot(&conv).await?;
    }

    if !conversation_memory_persist_enabled(&conv) {
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id.clone(),
                workspace_id: ws,
                conversation_id: payload.conversation_id.clone(),
                finalize_status: Some(finalize_status),
                summary_status: Some("skipped".into()),
                analysis_status: Some("skipped".into()),
            })
            .await?;
        return Ok(());
    }

    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        payload.embedding_version,
        &payload.embedding_model,
    )
    .await?;

    let next_summary_status = if conv.summary_status.is_empty()
        || conv.summary_status == "pending"
        || conv.summary_status == "failed"
    {
        Some("queued".to_string())
    } else {
        None
    };

    services
        .conversations
        .update_conversation_state(ConversationStateUpdate {
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            conversation_id: payload.conversation_id.clone(),
            finalize_status: Some(finalize_status),
            summary_status: next_summary_status,
            analysis_status: None,
        })
        .await?;

    if conv.summary_status == "completed" || conv.summary_status == "running" {
        return Ok(());
    }

    let strategy = processing_strategy(services);
    let next_type = if matches!(strategy, "lightweight" | "hybrid") {
        TYPE_SOURCE_INDEX
    } else {
        TYPE_SUMMARY_GENERATE
    };

    let next_payload = SummaryPayload {
        processing_policy_id: processing_policy_id(services),
        conversation_id: payload.conversation_id.clone(),
        user_id: payload.user_id.clone(),
        workspace_id: ws,
        summary_version: 1,
        finalize_reason: payload.finalize_reason,
        generation_id: gen_info.generation_id,
        embedding_version: gen_info.embedding_version,
        embedding_model: gen_info.embedding_model,
    };

    services
        .publisher
        .publish(TaskMessage {
            task_type: next_type.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: format!("{next_type}:{}", payload.conversation_id),
            payload: payload_to_map(&next_payload)?,
        })
        .await
}

async fn handle_media_extract(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: MediaExtractPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    let conv = task_conversation(
        services,
        &payload.user_id,
        &payload.workspace_id,
        &payload.conversation_id,
    )
    .await?;
    let ws = effective_workspace(
        &conv.user_id,
        first_non_empty(&payload.workspace_id, &conv.workspace_id),
    );

    if let Some(media) = &services.media {
        let mut parts = Vec::new();
        let now = Utc::now();
        for (msg_idx, msg) in conv.messages.iter().enumerate() {
            let seq = (msg_idx + 1) as i32;
            for (part_idx, block) in msg.blocks.iter().enumerate() {
                if block.block_type == ContentBlockType::Text && block.text.trim().is_empty() {
                    continue;
                }
                parts.push(MessagePart {
                    part_id: format!("part:{}:{seq}:{part_idx}", conv.conversation_id),
                    user_id: conv.user_id.clone(),
                    conversation_id: conv.conversation_id.clone(),
                    message_id: format!("msg-{seq}"),
                    sequence_num: seq,
                    part_index: part_idx as i32,
                    role: msg.role.clone(),
                    block_type: block.block_type.as_str().to_string(),
                    text_content: block.text.clone(),
                    mime_type: block.mime_type.clone(),
                    blob_id: block.blob_id.clone(),
                    metadata: block.metadata.clone(),
                    created_at: now,
                });
            }
        }
        if !parts.is_empty() {
            media
                .replace_message_parts(&conv.user_id, &ws, &conv.conversation_id, parts)
                .await?;
        }
    }

    if !conversation_memory_persist_enabled(&conv) {
        return Ok(());
    }

    let summary_payload = SummaryPayload {
        processing_policy_id: processing_policy_id(services),
        conversation_id: payload.conversation_id.clone(),
        user_id: payload.user_id.clone(),
        workspace_id: ws,
        summary_version: 1,
        finalize_reason: payload.finalize_reason,
        generation_id: payload.generation_id,
        embedding_version: payload.embedding_version,
        embedding_model: payload.embedding_model,
    };

    services
        .publisher
        .publish(TaskMessage {
            task_type: TYPE_SUMMARY_GENERATE.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: format!("{TYPE_SUMMARY_GENERATE}:{}", payload.conversation_id),
            payload: payload_to_map(&summary_payload)?,
        })
        .await
}

async fn handle_source_index(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: SummaryPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    let conv = task_conversation(
        services,
        &payload.user_id,
        &payload.workspace_id,
        &payload.conversation_id,
    )
    .await?;
    if !conversation_memory_persist_enabled(&conv) {
        return Ok(());
    }
    let ws = effective_workspace(
        &conv.user_id,
        first_non_empty(&payload.workspace_id, &conv.workspace_id),
    );
    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        payload.embedding_version,
        &payload.embedding_model,
    )
    .await?;

    let (segments, segment_docs) =
        match index_conversation_segments(services, &conv, &ws, &gen_info).await {
            Ok(res) => res,
            Err(err) => {
                mark_conversation_failed(
                    services,
                    &payload.user_id,
                    &ws,
                    &payload.conversation_id,
                    true,
                )
                .await;
                return Err(err);
            }
        };
    for doc in &segment_docs {
        enqueue_document_embedding(services, doc, &gen_info).await?;
    }

    let (promote, reason) =
        match run_lightweight_extraction(services, &conv, &ws, &gen_info, &segments, true).await {
            Ok(res) => res,
            Err(err) => {
                mark_conversation_failed(
                    services,
                    &payload.user_id,
                    &ws,
                    &payload.conversation_id,
                    true,
                )
                .await;
                return Err(err);
            }
        };

    if promote {
        let next_payload = SummaryPayload {
            processing_policy_id: processing_policy_id(services),
            conversation_id: payload.conversation_id.clone(),
            user_id: payload.user_id.clone(),
            workspace_id: ws,
            summary_version: payload.summary_version.max(1),
            finalize_reason: payload.finalize_reason,
            generation_id: gen_info.generation_id,
            embedding_version: gen_info.embedding_version,
            embedding_model: gen_info.embedding_model,
        };
        services
            .publisher
            .publish(TaskMessage {
                task_type: TYPE_SUMMARY_GENERATE.into(),
                queue: QUEUE_DEFAULT.into(),
                unique_key: format!("{TYPE_SUMMARY_GENERATE}:{}", payload.conversation_id),
                payload: payload_to_map(&next_payload)?,
            })
            .await?;
    } else {
        let status = if reason.starts_with("deferred") {
            "deferred"
        } else {
            "skipped"
        };
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id,
                workspace_id: ws,
                conversation_id: payload.conversation_id,
                finalize_status: None,
                summary_status: Some(status.into()),
                analysis_status: Some(status.into()),
            })
            .await?;
    }

    Ok(())
}

async fn handle_summary_generate(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: SummaryPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    let conv = task_conversation(
        services,
        &payload.user_id,
        &payload.workspace_id,
        &payload.conversation_id,
    )
    .await?;
    let ws = effective_workspace(
        &conv.user_id,
        first_non_empty(&payload.workspace_id, &conv.workspace_id),
    );

    if !conversation_memory_persist_enabled(&conv) {
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id,
                workspace_id: ws,
                conversation_id: payload.conversation_id,
                finalize_status: None,
                summary_status: Some("skipped".into()),
                analysis_status: Some("skipped".into()),
            })
            .await?;
        return Ok(());
    }

    if let Some(gens) = &services.generations
        && conversation_source_retain_enabled(&conv)
    {
        let _ = gens.capture_source_snapshot(&conv).await?;
    }

    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        payload.embedding_version,
        &payload.embedding_model,
    )
    .await?;

    if conv.summary_status != "completed" {
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id.clone(),
                workspace_id: ws.clone(),
                conversation_id: payload.conversation_id.clone(),
                finalize_status: None,
                summary_status: Some("running".into()),
                analysis_status: None,
            })
            .await?;
    }

    // 1. Always build & persist deterministic source segments first.
    let (segments, segment_docs) =
        match index_conversation_segments(services, &conv, &ws, &gen_info).await {
            Ok(res) => res,
            Err(err) => {
                mark_conversation_failed(
                    services,
                    &payload.user_id,
                    &ws,
                    &payload.conversation_id,
                    true,
                )
                .await;
                return Err(err);
            }
        };

    // 2. Honor lightweight / hybrid ProcessingPolicy routing before invoking the summary LLM.
    let strategy = processing_strategy(services);
    if strategy == "lightweight" {
        if let Err(err) =
            run_lightweight_extraction(services, &conv, &ws, &gen_info, &segments, true).await
        {
            mark_conversation_failed(
                services,
                &payload.user_id,
                &ws,
                &payload.conversation_id,
                true,
            )
            .await;
            return Err(err);
        }
        for doc in &segment_docs {
            enqueue_document_embedding(services, doc, &gen_info).await?;
        }
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id,
                workspace_id: ws,
                conversation_id: payload.conversation_id,
                finalize_status: None,
                summary_status: Some("skipped".into()),
                analysis_status: Some("skipped".into()),
            })
            .await?;
        return Ok(());
    }
    if strategy == "hybrid"
        && services
            .processing
            .as_ref()
            .is_some_and(|p| p.has_extractor())
    {
        let (promote, _reason) = match run_lightweight_extraction(
            services, &conv, &ws, &gen_info, &segments, true,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                mark_conversation_failed(
                    services,
                    &payload.user_id,
                    &ws,
                    &payload.conversation_id,
                    true,
                )
                .await;
                return Err(err);
            }
        };
        if !promote {
            for doc in &segment_docs {
                enqueue_document_embedding(services, doc, &gen_info).await?;
            }
            services
                .conversations
                .update_conversation_state(ConversationStateUpdate {
                    user_id: payload.user_id,
                    workspace_id: ws,
                    conversation_id: payload.conversation_id,
                    finalize_status: None,
                    summary_status: Some("deferred".into()),
                    analysis_status: Some("deferred".into()),
                })
                .await?;
            return Ok(());
        }
    }

    // 3. Summarize via AnalysisService (no silent rule-based fallback).
    let Some(analysis) = &services.analysis else {
        mark_conversation_failed(
            services,
            &payload.user_id,
            &ws,
            &payload.conversation_id,
            true,
        )
        .await;
        return Err(DomainError::Unavailable(
            "analysis service is not configured".into(),
        ));
    };

    let generated = match gen_info
        .broker_scope(job, &payload.user_id, &ws, "")
        .run(analysis.summarize_conversation(&payload.user_id, &conv))
        .await
    {
        Ok(out) => out,
        Err(err) => {
            mark_conversation_failed(
                services,
                &payload.user_id,
                &ws,
                &payload.conversation_id,
                true,
            )
            .await;
            return Err(err);
        }
    };

    let summary_version = payload.summary_version.max(1);
    let summary_doc = build_summary_document(
        &conv,
        &ws,
        &gen_info.generation_id,
        summary_version,
        &payload.finalize_reason,
        segments.len(),
        &generated,
    );

    if let Err(err) = services.memories.store_document(summary_doc.clone()).await {
        mark_conversation_failed(
            services,
            &payload.user_id,
            &ws,
            &payload.conversation_id,
            true,
        )
        .await;
        return Err(err);
    }

    // Persist summary keywords for lexical recall.
    let now = Utc::now();
    let keyword_records: Vec<MemoryKeywordRecord> = generated
        .keywords
        .iter()
        .filter(|k| !k.trim().is_empty())
        .enumerate()
        .map(|(i, kw)| MemoryKeywordRecord {
            id: format!("kw:{}:{i}", summary_doc.id),
            user_id: payload.user_id.clone(),
            summary_id: summary_doc.id.clone(),
            keyword: kw.trim().to_string(),
            weight: 1.0,
            created_at: now,
            updated_at: now,
        })
        .collect();
    if !keyword_records.is_empty() {
        services
            .memories
            .replace_keywords(&payload.user_id, &summary_doc.id, keyword_records)
            .await?;
    }

    // Link every segment node to the summary node (`summarized_into`).
    for seg_doc in &segment_docs {
        let rel = MemoryRelation {
            id: format!(
                "rel:{}",
                short_hash(&format!(
                    "{}|summarized_into|{}",
                    seg_doc.node_id, summary_doc.node_id
                ))
            ),
            generation_id: gen_info.generation_id.clone(),
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            src_node_id: seg_doc.node_id.clone(),
            dst_node_id: summary_doc.node_id.clone(),
            relation_type: "summarized_into".into(),
            weight: 1.0,
            source: "worker".into(),
            metadata: HashMap::from([(
                "conversation_id".into(),
                Value::String(payload.conversation_id.clone()),
            )]),
            created_at: now,
        };
        services.memories.link_documents(rel).await?;
    }

    // Persist grounded summary evidences pointing to primary turns.
    let summary_evidences =
        build_conversation_evidences(&conv, &gen_info.generation_id, &summary_doc.node_id);
    if !summary_evidences.is_empty() {
        services
            .memories
            .replace_evidences(&payload.user_id, &summary_doc.node_id, summary_evidences)
            .await?;
    }

    // Update conversation state.
    services
        .conversations
        .update_conversation_state(ConversationStateUpdate {
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            conversation_id: payload.conversation_id.clone(),
            finalize_status: None,
            summary_status: Some("completed".into()),
            analysis_status: Some("queued".into()),
        })
        .await?;

    // Enqueue embeddings for summary + segments.
    enqueue_document_embedding(services, &summary_doc, &gen_info).await?;
    for seg_doc in &segment_docs {
        enqueue_document_embedding(services, seg_doc, &gen_info).await?;
    }

    // Enqueue downstream analysis.extract job.
    let analysis_payload = AnalysisPayload {
        user_id: payload.user_id,
        workspace_id: ws,
        conversation_id: payload.conversation_id.clone(),
        summary_ids: vec![summary_doc.id],
        generation_id: gen_info.generation_id,
        embedding_version: gen_info.embedding_version,
        embedding_model: gen_info.embedding_model,
    };
    services
        .publisher
        .publish(TaskMessage {
            task_type: TYPE_ANALYSIS_EXTRACT.into(),
            queue: QUEUE_LOW.into(),
            unique_key: format!("{TYPE_ANALYSIS_EXTRACT}:{}", payload.conversation_id),
            payload: payload_to_map(&analysis_payload)?,
        })
        .await
}

// ============================================================================
// Embedding generate & delete
// ============================================================================

async fn handle_embedding_generate(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: EmbeddingPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.node_id, "node_id")?;

    let vectors = services
        .vectors
        .as_ref()
        .ok_or_else(|| DomainError::Unavailable("vector store is not configured".into()))?;
    let embedder = services
        .embedder
        .as_ref()
        .ok_or_else(|| DomainError::Unavailable("embedding service is not configured".into()))?;

    let mut ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        payload.embedding_version,
        &payload.embedding_model,
    )
    .await?;

    // Re-read the live document so forgotten/deleted nodes never receive zombie embeddings.
    let docs = services
        .memories
        .list_documents_by_node_ids(
            &payload.user_id,
            &gen_info.generation_id,
            std::slice::from_ref(&payload.node_id),
        )
        .await?;

    let mut indexed_revision = None;
    let (node_type, partition_id, category, topics, content, node_revision) = if let Some(doc) =
        docs.into_iter().find(|d| {
            d.node_id == payload.node_id
                && (payload.node_type.is_empty() || d.memory_type.as_str() == payload.node_type)
        }) {
        if !doc.workspace_id.is_empty() {
            if !payload.workspace_id.is_empty() && payload.workspace_id != doc.workspace_id {
                return Err(DomainError::AccessDenied);
            }
            ws = doc.workspace_id.clone();
        }
        if !doc.source_refs.is_empty() {
            indexed_revision = Some(doc.revision);
        }
        let text = embedding_content_for_document(&doc);
        let category = memstation_domain::extract_doc_category(&doc.metadata);
        let topics = memstation_domain::extract_doc_topics(&doc.metadata);
        (
            doc.memory_type,
            doc.partition_id,
            category,
            topics,
            text,
            doc.revision,
        )
    } else if payload.node_type == MemoryType::KeyMemory.as_str() {
        let kms = services
            .memories
            .list_key_memories(&payload.user_id, &ws, 500)
            .await?;
        let Some(km) = kms.into_iter().find(|k| k.node_id == payload.node_id) else {
            tracing::info!(
                node_id = %payload.node_id,
                "skipping embedding.generate: key memory no longer exists"
            );
            return Ok(());
        };
        let cat = memstation_domain::normalize_category_filter(&km.category);
        let text = if cat.is_empty() {
            format!("{}: {}", km.key, km.value)
        } else {
            format!("[key_memory | category: {cat}]\n{}: {}", km.key, km.value)
        };
        (
            MemoryType::KeyMemory,
            String::new(),
            cat,
            Vec::new(),
            text,
            payload.embedding_revision,
        )
    } else {
        tracing::info!(
            node_id = %payload.node_id,
            generation_id = %gen_info.generation_id,
            "skipping embedding.generate: document no longer exists"
        );
        return Ok(());
    };

    let text = if content.trim().is_empty() {
        payload.node_id.clone()
    } else {
        content
    };
    let content_hash = hex::encode(Sha256::digest(text.as_bytes()));

    let embed_res = gen_info
        .broker_scope(job, &payload.user_id, &ws, &partition_id)
        .run(embedder.embed(EmbeddingInput {
            user_id: payload.user_id.clone(),
            model: gen_info.embedding_model.clone(),
            text,
            input_type: "document".into(),
            dimensions: services.embedding_dimensions,
        }))
        .await?;

    if let Some(revision) = indexed_revision {
        let live = services
            .memories
            .list_documents_by_node_ids(
                &payload.user_id,
                &gen_info.generation_id,
                std::slice::from_ref(&payload.node_id),
            )
            .await?;
        if !live.iter().any(|doc| {
            doc.workspace_id == ws
                && doc.node_id == payload.node_id
                && doc.revision == revision
                && doc.partition_id == partition_id
        }) {
            return Err(DomainError::MemoryTaskObsolete);
        }
    }
    let embedding_id = format!(
        "emb:{}:{}:v{}",
        gen_info.generation_id, payload.node_id, gen_info.embedding_version
    );
    vectors
        .upsert_embedding(VectorUpsert {
            embedding_id,
            node_revision,
            user_id: payload.user_id,
            workspace_id: ws,
            partition_id,
            generation_id: gen_info.generation_id,
            node_id: payload.node_id,
            node_type,
            category,
            topics,
            embedding_version: gen_info.embedding_version,
            embedding_model: if embed_res.model.trim().is_empty() {
                gen_info.embedding_model
            } else {
                embed_res.model
            },
            content_hash,
            vector: embed_res.vector,
        })
        .await?;
    if let Some(revision) = indexed_revision {
        record_delivery(
            services,
            job,
            memstation_store::IngestionOutcome::Embedded { revision },
        )
        .await?;
    }
    Ok(())
}

async fn handle_embedding_delete(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: EmbeddingDeletePayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.node_id, "node_id")?;

    let vectors = services
        .vectors
        .as_ref()
        .ok_or_else(|| DomainError::Unavailable("vector store is not configured".into()))?;
    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    vectors
        .delete_embedding(&payload.user_id, &ws, &payload.node_id)
        .await
}

// ============================================================================
// Analysis extract
// ============================================================================

async fn handle_analysis_extract(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: AnalysisPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    let conv = task_conversation(
        services,
        &payload.user_id,
        &payload.workspace_id,
        &payload.conversation_id,
    )
    .await?;
    let ws = effective_workspace(
        &conv.user_id,
        first_non_empty(&payload.workspace_id, &conv.workspace_id),
    );
    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        payload.embedding_version,
        &payload.embedding_model,
    )
    .await?;

    if conv.analysis_status != "completed" {
        services
            .conversations
            .update_conversation_state(ConversationStateUpdate {
                user_id: payload.user_id.clone(),
                workspace_id: ws.clone(),
                conversation_id: payload.conversation_id.clone(),
                finalize_status: None,
                summary_status: None,
                analysis_status: Some("running".into()),
            })
            .await?;
    }

    let Some(analysis) = &services.analysis else {
        mark_conversation_failed(
            services,
            &payload.user_id,
            &ws,
            &payload.conversation_id,
            false,
        )
        .await;
        return Err(DomainError::Unavailable(
            "analysis service is not configured".into(),
        ));
    };

    let conv_docs = services
        .memories
        .list_documents_by_conversation(
            &payload.user_id,
            &gen_info.generation_id,
            &payload.conversation_id,
            false,
        )
        .await?;
    let summary_doc = select_summary_document(&conv_docs, &payload.summary_ids);

    let existing_facts = services
        .memories
        .list_documents(
            &payload.user_id,
            &gen_info.generation_id,
            &[MemoryType::Fact],
            500,
        )
        .await?;

    let write_policy = MemoryWritePolicy {
        enable_semantic_episodes: services.semantic_episodes_enabled
            || analysis.semantic_episodes_enabled(),
        ..Default::default()
    };

    let result = match gen_info
        .broker_scope(job, &payload.user_id, &ws, "")
        .run(analysis.analyze_conversation(&AnalysisInput {
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            generation_id: gen_info.generation_id.clone(),
            conversation_id: payload.conversation_id.clone(),
            conversation: conv.clone(),
            summary: summary_doc.clone(),
            existing_facts: existing_facts.clone(),
            write_policy,
        }))
        .await
    {
        Ok(res) => res,
        Err(err) => {
            mark_conversation_failed(
                services,
                &payload.user_id,
                &ws,
                &payload.conversation_id,
                false,
            )
            .await;
            return Err(err);
        }
    };

    let persisted_docs = match persist_analysis_result(
        services,
        &conv,
        &ws,
        &gen_info.generation_id,
        summary_doc.as_ref(),
        &existing_facts,
        result,
    )
    .await
    {
        Ok(docs) => docs,
        Err(err) => {
            mark_conversation_failed(
                services,
                &payload.user_id,
                &ws,
                &payload.conversation_id,
                false,
            )
            .await;
            return Err(err);
        }
    };

    services
        .conversations
        .update_conversation_state(ConversationStateUpdate {
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            conversation_id: payload.conversation_id.clone(),
            finalize_status: None,
            summary_status: None,
            analysis_status: Some("completed".into()),
        })
        .await?;

    // Enqueue embeddings for every persisted fact, impression, generic item, and episode.
    for doc in &persisted_docs {
        enqueue_document_embedding(services, doc, &gen_info).await?;
    }

    // Reconcile Key Memories when operating on the active generation.
    if gen_info.is_active {
        let km_payload = KeyMemoryReconcilePayload {
            user_id: payload.user_id,
            workspace_id: ws,
            conversation_id: payload.conversation_id.clone(),
            generation_id: gen_info.generation_id,
        };
        services
            .publisher
            .publish(TaskMessage {
                task_type: TYPE_KEY_MEMORY_RECONCILE.into(),
                queue: QUEUE_LOW.into(),
                unique_key: format!("{TYPE_KEY_MEMORY_RECONCILE}:{}", payload.conversation_id),
                payload: payload_to_map(&km_payload)?,
            })
            .await?;
    }

    Ok(())
}

// ============================================================================
// KeyMemory reconcile & graph sync
// ============================================================================

async fn handle_key_memory_reconcile(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: KeyMemoryReconcilePayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.conversation_id, "conversation_id")?;

    if services.allowed_key_memory_keys.is_empty() {
        return Ok(());
    }

    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        0,
        "",
    )
    .await?;

    let docs = services
        .memories
        .list_documents_by_conversation(
            &payload.user_id,
            &gen_info.generation_id,
            &payload.conversation_id,
            false,
        )
        .await?;

    let now = Utc::now();
    let mut promoted_any = false;

    for doc in &docs {
        if doc.memory_type != MemoryType::Fact {
            continue;
        }
        if metadata_bool(&doc.metadata, "is_superseded")
            || !metadata_string(&doc.metadata, "superseded_by_id").is_empty()
        {
            continue;
        }
        let fact_key = metadata_string(&doc.metadata, "fact_key");
        if fact_key.is_empty() || !services.allowed_key_memory_keys.contains(&fact_key) {
            continue;
        }
        let confidence = doc
            .metadata
            .get("confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if confidence < AUTO_KEY_MIN_CONFIDENCE && doc.importance < AUTO_KEY_MIN_IMPORTANCE {
            continue;
        }

        // Never overwrite a human-confirmed manual key memory.
        if let Some(existing) = services
            .memories
            .get_key_memory(&payload.user_id, &ws, &fact_key)
            .await?
            && (existing.source == "manual" || existing.review_status == "confirmed")
        {
            continue;
        }

        let km_id = format!("keymemory:{}:{ws}:{fact_key}", payload.user_id);
        let km_node_id = format!("node:keymemory:{}:{ws}:{fact_key}", payload.user_id);
        let category = metadata_string(&doc.metadata, "category");
        let mut meta = HashMap::new();
        meta.insert("node_id".into(), Value::String(km_node_id.clone()));
        meta.insert(
            "generation_id".into(),
            Value::String(gen_info.generation_id.clone()),
        );
        meta.insert(
            "conversation_id".into(),
            Value::String(payload.conversation_id.clone()),
        );
        meta.insert("source_document_ids".into(), json!([doc.id]));
        meta.insert("confidence".into(), json!(confidence));

        let km = KeyMemory {
            id: km_id.clone(),
            node_id: km_node_id.clone(),
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            key: fact_key.clone(),
            value: doc.content.clone(),
            category,
            source: "auto".into(),
            review_status: "pending".into(),
            last_confirmed_at: None,
            importance: clamp_importance(doc.importance),
            decay_factor: clamp_decay_factor(doc.decay_factor),
            activity_at: Some(now),
            time_tier: classify_time_tier(Some(now), now),
            effective_score: 0.0,
            metadata: meta,
            created_at: now,
            updated_at: now,
        };

        services.memories.upsert_key_memory(km.clone()).await?;
        sync_key_memory_node_and_edges(services, &km, &gen_info, Some(doc)).await?;
        promoted_any = true;

        if let Some(audit) = &services.audit {
            let _ = audit
                .append_audit_event(AuditEvent {
                    id: Uuid::new_v4().to_string(),
                    actor_type: "system".into(),
                    actor_id: "worker".into(),
                    action: "keymemory_reconcile".into(),
                    target_type: "key_memory".into(),
                    target_id: km.id,
                    payload: HashMap::from([
                        ("key".into(), Value::String(km.key)),
                        (
                            "conversation_id".into(),
                            Value::String(payload.conversation_id.clone()),
                        ),
                    ]),
                    created_at: now,
                })
                .await;
        }
    }

    if promoted_any {
        invalidate_key_memory_cache(services, &payload.user_id, &ws).await;
    }

    Ok(())
}

async fn handle_key_memory_graph_sync(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: KeyMemoryGraphSyncPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.key, "key")?;

    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let gen_info = resolve_generation_info(
        services,
        &payload.user_id,
        &ws,
        &payload.generation_id,
        0,
        "",
    )
    .await?;

    let Some(km) = services
        .memories
        .get_key_memory(&payload.user_id, &ws, &payload.key)
        .await?
    else {
        // Key was deleted: clean up any matching graph node & vector.
        let km_id = format!("keymemory:{}:{ws}:{}", payload.user_id, payload.key);
        let km_node_id = format!("node:keymemory:{}:{ws}:{}", payload.user_id, payload.key);
        let _ = services
            .memories
            .delete_relations_by_target(&payload.user_id, &km_node_id, "promoted_to_key_memory")
            .await;
        let _ = services
            .memories
            .delete_document(&payload.user_id, &km_id, MemoryType::KeyMemory)
            .await;
        if let Some(vectors) = &services.vectors {
            let _ = vectors
                .delete_embedding(&payload.user_id, &ws, &km_node_id)
                .await;
        }
        invalidate_key_memory_cache(services, &payload.user_id, &ws).await;
        return Ok(());
    };

    sync_key_memory_node_and_edges(services, &km, &gen_info, None).await?;
    invalidate_key_memory_cache(services, &payload.user_id, &ws).await;
    Ok(())
}

async fn sync_key_memory_node_and_edges(
    services: &WorkerServices,
    km: &KeyMemory,
    gen_info: &GenerationInfo,
    source_doc: Option<&MemoryDocument>,
) -> DomainResult<()> {
    let now = Utc::now();
    let node_id = if km.node_id.trim().is_empty() {
        format!(
            "node:keymemory:{}:{}:{}",
            km.user_id, km.workspace_id, km.key
        )
    } else {
        km.node_id.clone()
    };
    let mut metadata = km.metadata.clone();
    metadata.insert("key".into(), Value::String(km.key.clone()));
    if !km.category.is_empty() {
        metadata.insert("category".into(), Value::String(km.category.clone()));
    }
    metadata.insert("source".into(), Value::String(km.source.clone()));
    metadata.insert(
        "review_status".into(),
        Value::String(km.review_status.clone()),
    );

    let doc = MemoryDocument {
        id: km.id.clone(),
        node_id: node_id.clone(),
        generation_id: gen_info.generation_id.clone(),
        user_id: km.user_id.clone(),
        workspace_id: km.workspace_id.clone(),
        conversation_id: metadata_string(&km.metadata, "conversation_id"),
        memory_type: MemoryType::KeyMemory,
        content: format!("{}: {}", km.key, km.value),
        importance: clamp_importance(km.importance),
        decay_factor: clamp_decay_factor(km.decay_factor),
        activity_at: Some(derive_activity_at(
            km.activity_at,
            Some(km.updated_at),
            Some(km.created_at),
        )),
        time_tier: classify_time_tier(km.activity_at.or(Some(km.updated_at)), now),
        metadata,
        revision: 1,
        status: "active".into(),
        created_at: km.created_at,
        updated_at: now,
        ..Default::default()
    };

    services.memories.store_document(doc.clone()).await?;

    services
        .memories
        .delete_relations_by_target(&km.user_id, &node_id, "promoted_to_key_memory")
        .await?;

    if let Some(src) = source_doc {
        if src.node_id != node_id {
            services
                .memories
                .link_documents(MemoryRelation {
                    id: format!(
                        "rel:{}",
                        short_hash(&format!("{}|promoted_to_key_memory|{node_id}", src.node_id))
                    ),
                    generation_id: gen_info.generation_id.clone(),
                    user_id: km.user_id.clone(),
                    workspace_id: km.workspace_id.clone(),
                    src_node_id: src.node_id.clone(),
                    dst_node_id: node_id.clone(),
                    relation_type: "promoted_to_key_memory".into(),
                    weight: 1.0,
                    source: "worker".into(),
                    metadata: HashMap::from([("key".into(), Value::String(km.key.clone()))]),
                    created_at: now,
                })
                .await?;
        }
    } else {
        let conv_id = metadata_string(&km.metadata, "conversation_id");
        let source_ids: HashSet<String> = km
            .metadata
            .get("source_document_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !conv_id.is_empty() && !source_ids.is_empty() {
            let docs = services
                .memories
                .list_documents_by_conversation(
                    &km.user_id,
                    &gen_info.generation_id,
                    &conv_id,
                    false,
                )
                .await?;
            for src in docs {
                if source_ids.contains(&src.id) && src.node_id != node_id {
                    services
                        .memories
                        .link_documents(MemoryRelation {
                            id: format!(
                                "rel:{}",
                                short_hash(&format!(
                                    "{}|promoted_to_key_memory|{node_id}",
                                    src.node_id
                                ))
                            ),
                            generation_id: gen_info.generation_id.clone(),
                            user_id: km.user_id.clone(),
                            workspace_id: km.workspace_id.clone(),
                            src_node_id: src.node_id,
                            dst_node_id: node_id.clone(),
                            relation_type: "promoted_to_key_memory".into(),
                            weight: 1.0,
                            source: "worker".into(),
                            metadata: HashMap::from([(
                                "key".into(),
                                Value::String(km.key.clone()),
                            )]),
                            created_at: now,
                        })
                        .await?;
                }
            }
        }
    }

    enqueue_document_embedding(services, &doc, gen_info).await
}

// ============================================================================
// Memory generation rebuild & activation
// ============================================================================

async fn handle_generation_rebuild_orchestrate(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: MemoryRebuildConversationPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.generation_id, "generation_id")?;

    let gens = services.generations.as_ref().ok_or_else(|| {
        DomainError::Unavailable("memory generation service is not configured".into())
    })?;
    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let mut generation = gens
        .get_generation(&payload.user_id, &ws, &payload.generation_id)
        .await?;
    if matches!(generation.status.as_str(), "activated" | "discarded") {
        return Ok(());
    }

    let mut sources = gens
        .list_generation_sources(&payload.user_id, &ws, &payload.generation_id)
        .await?;

    // The count is committed after discovery. On interruption restart the
    // scan and keep every already pinned snapshot, including failed attempts.
    if generation.source_count == 0 {
        const PAGE: usize = 500;
        let registered_ids: HashSet<_> =
            sources.iter().map(|s| s.conversation_id.clone()).collect();
        let mut after = String::new();
        let now = Utc::now();
        loop {
            let page = if generation.scope == "conversation" {
                vec![generation.conversation_id.clone()]
            } else {
                services
                    .conversations
                    .rebuild_conversation_page(&payload.user_id, &ws, &after, PAGE)
                    .await?
            };
            let more = page.len() == PAGE;
            if more {
                after.clone_from(&page[PAGE - 1]);
            }
            for cid in page {
                if registered_ids.contains(&cid) {
                    continue;
                }
                let snap = if let Some(existing) = gens
                    .get_latest_source_snapshot(&payload.user_id, &ws, &cid)
                    .await?
                {
                    existing
                } else {
                    let conv = task_conversation(services, &payload.user_id, &ws, &cid).await?;
                    gens.capture_source_snapshot(&conv).await?.0
                };
                let registered = gens
                    .put_generation_source(MemoryGenerationSource {
                        id: Uuid::new_v4().to_string(),
                        generation_id: generation.generation_id.clone(),
                        user_id: payload.user_id.clone(),
                        workspace_id: ws.clone(),
                        partition_id: snap.partition_id,
                        snapshot_id: snap.snapshot_id,
                        conversation_id: snap.conversation_id,
                        source_hash: snap.source_hash,
                        status: "pending".into(),
                        last_error: String::new(),
                        created_at: now,
                        updated_at: now,
                        processed_at: None,
                    })
                    .await?;
                sources.push(registered);
            }
            if !more {
                break;
            }
        }
        generation.source_count = i32::try_from(sources.len())
            .map_err(|_| DomainError::Validation("too many generation sources".into()))?;
        generation = gens.update_generation(generation).await?;
    }

    if sources.is_empty() {
        generation.status = "completed".into();
        let saved_gen = gens.update_generation(generation).await?;
        if saved_gen.activate_on_success {
            enqueue_rebuild_activate(services, &saved_gen).await?;
        }
        return Ok(());
    }

    for src in sources {
        if src.status == "completed" {
            continue;
        }
        let conv_payload = MemoryRebuildConversationPayload {
            user_id: payload.user_id.clone(),
            workspace_id: ws.clone(),
            generation_id: generation.generation_id.clone(),
            snapshot_id: src.snapshot_id.clone(),
            conversation_id: src.conversation_id.clone(),
            scope: generation.scope.clone(),
        };
        services
            .publisher
            .publish(TaskMessage {
                task_type: TYPE_MEMORY_REBUILD_CONVERSATION.into(),
                queue: QUEUE_BULK.into(),
                unique_key: format!(
                    "{TYPE_MEMORY_REBUILD_CONVERSATION}:{}:{}",
                    generation.generation_id, src.snapshot_id
                ),
                payload: payload_to_map(&conv_payload)?,
            })
            .await?;
    }

    Ok(())
}

async fn handle_memory_rebuild_conversation(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: MemoryRebuildConversationPayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.generation_id, "generation_id")?;

    let gens = services.generations.as_ref().ok_or_else(|| {
        DomainError::Unavailable("memory generation service is not configured".into())
    })?;
    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let mut generation = gens
        .get_generation(&payload.user_id, &ws, &payload.generation_id)
        .await?;

    if matches!(generation.status.as_str(), "activated" | "discarded") {
        return Ok(());
    }

    let sources = gens
        .list_generation_sources(&payload.user_id, &ws, &payload.generation_id)
        .await?;

    let mut source = sources
        .into_iter()
        .find(|s| {
            !payload.snapshot_id.is_empty()
                && s.snapshot_id == payload.snapshot_id
                && !payload.conversation_id.is_empty()
                && s.conversation_id == payload.conversation_id
        })
        .ok_or_else(|| {
            DomainError::NotFound(format!(
                "generation source not found for generation {}",
                payload.generation_id
            ))
        })?;

    if source.status == "completed" {
        return finalize_rebuild_progress(services, gens, generation, &ws).await;
    }

    source.status = "running".into();
    source.updated_at = Utc::now();
    source = gens.put_generation_source(source).await?;

    let result = async {
        let snapshot = gens
            .get_latest_source_snapshot(&payload.user_id, &ws, &source.conversation_id)
            .await?
            .filter(|s| {
                s.snapshot_id == source.snapshot_id
                    && s.source_hash == source.source_hash
                    && s.partition_id == source.partition_id
                    && s.content_status == "active"
            })
            .ok_or(DomainError::MemoryTaskObsolete)?;
        replay_snapshot_into_generation(services, &generation, &snapshot, &ws, job).await
    }
    .await;
    match result {
        Ok(embedded_count) => {
            let now = Utc::now();
            source.status = "completed".into();
            source.last_error.clear();
            source.processed_at = Some(now);
            source.updated_at = now;
            gens.put_generation_source(source).await?;

            generation.embedding_count += embedded_count as i32;
            finalize_rebuild_progress(services, gens, generation, &ws).await
        }
        Err(err) => {
            source.status = "failed".into();
            source.last_error = err.to_string();
            source.updated_at = Utc::now();
            let _ = gens.put_generation_source(source).await;

            generation.failure_count += 1;
            generation.last_error = err.to_string();
            let _ = gens.update_generation(generation).await;
            Err(err)
        }
    }
}

async fn replay_snapshot_into_generation(
    services: &WorkerServices,
    generation: &MemoryGeneration,
    snapshot: &MemorySourceSnapshot,
    ws: &str,
    job: &QueuedJob,
) -> DomainResult<usize> {
    // The snapshot timestamp describes capture. The session time and the
    // source revision must come from the matching, still authorized window.
    let mut conv =
        task_conversation(services, &snapshot.user_id, ws, &snapshot.conversation_id).await?;
    if conv.messages != snapshot.messages
        || conv.request_format != snapshot.request_format
        || conv.provider != snapshot.upstream_provider
        || conv.mode != snapshot.mode
        || snapshot.message_count as usize != snapshot.messages.len()
        || conv.finalize_status == "active"
    {
        return Err(DomainError::MemoryTaskObsolete);
    }
    let observed = conv.messages.iter().any(|m| m.source.is_some());
    conv.segments.clear();
    conv.response = None;

    let gen_info = GenerationInfo {
        generation_id: generation.generation_id.clone(),
        embedding_version: generation.embedding_version.max(1),
        embedding_model: if generation.embedding_model.trim().is_empty() {
            services.embedding_model.clone()
        } else {
            generation.embedding_model.clone()
        },
        is_active: generation.is_active,
    };

    let (segments, _) = index_conversation_segments(services, &conv, ws, &gen_info).await?;
    let strategy = processing_strategy(services);
    let generative = if matches!(strategy, "lightweight" | "hybrid") {
        let (promote, _) =
            run_lightweight_extraction(services, &conv, ws, &gen_info, &segments, false).await?;
        strategy == "hybrid" && promote
    } else {
        true
    };
    if generative {
        let analysis = services.analysis.as_ref().ok_or_else(|| {
            DomainError::Unavailable("rebuild analysis service is not configured".into())
        })?;
        let generated = analysis
            .summarize_conversation(&snapshot.user_id, &conv)
            .await?;
        let summary_doc = build_summary_document(
            &conv,
            ws,
            &generation.generation_id,
            1,
            "rebuild",
            segments.len(),
            &generated,
        );
        services
            .memories
            .store_document(summary_doc.clone())
            .await?;

        let existing_facts = services
            .memories
            .list_documents(
                &snapshot.user_id,
                &generation.generation_id,
                &[MemoryType::Fact],
                500,
            )
            .await?;
        let analysis_res = analysis
            .analyze_conversation(&AnalysisInput {
                user_id: snapshot.user_id.clone(),
                workspace_id: ws.to_string(),
                generation_id: generation.generation_id.clone(),
                conversation_id: snapshot.conversation_id.clone(),
                conversation: conv.clone(),
                summary: Some(summary_doc.clone()),
                existing_facts: existing_facts.clone(),
                write_policy: MemoryWritePolicy {
                    enable_semantic_episodes: services.semantic_episodes_enabled
                        || analysis.semantic_episodes_enabled(),
                    ..Default::default()
                },
            })
            .await?;
        persist_analysis_result(
            services,
            &conv,
            ws,
            &generation.generation_id,
            Some(&summary_doc),
            &existing_facts,
            analysis_res,
        )
        .await?;
    }

    // Read the committed revisions, including lightweight mentions and
    // derived records. A short provider batch must not authorize activation.
    let docs_to_embed = services
        .memories
        .list_documents_by_conversation(
            &snapshot.user_id,
            &gen_info.generation_id,
            &snapshot.conversation_id,
            true,
        )
        .await?;
    if docs_to_embed.iter().any(|d| {
        d.workspace_id != ws
            || d.partition_id != snapshot.partition_id
            || d.generation_id != gen_info.generation_id
            || !matches!(d.status.as_str(), "active" | "current")
    }) || docs_to_embed
        .iter()
        .filter(|d| d.memory_type == MemoryType::Segment)
        .count()
        != segments.len()
    {
        return Err(DomainError::MemoryTaskObsolete);
    }
    if docs_to_embed.is_empty() {
        return Ok(0);
    }
    let (Some(embedder), Some(vectors)) = (&services.embedder, &services.vectors) else {
        return Err(DomainError::Unavailable(
            "embedding service is required to rebuild a generation".into(),
        ));
    };
    let inputs: Vec<EmbeddingInput> = docs_to_embed
        .iter()
        .map(|doc| EmbeddingInput {
            user_id: doc.user_id.clone(),
            model: gen_info.embedding_model.clone(),
            text: embedding_content_for_document(doc),
            input_type: "document".into(),
            dimensions: services.embedding_dimensions,
        })
        .collect();
    let results = gen_info
        .broker_scope(job, &snapshot.user_id, ws, &snapshot.partition_id)
        .run(embedder.embed_batch(inputs))
        .await?;
    if results.len() != docs_to_embed.len() {
        return Err(DomainError::Unavailable(
            "incomplete rebuild embedding batch".into(),
        ));
    }
    let mut upserts = Vec::with_capacity(docs_to_embed.len());
    for (doc, emb) in docs_to_embed.iter().zip(results) {
        let content = embedding_content_for_document(doc);
        upserts.push(VectorUpsert {
            node_revision: doc.revision,
            embedding_id: format!(
                "emb:{}:{}:v{}",
                gen_info.generation_id, doc.node_id, gen_info.embedding_version
            ),
            user_id: doc.user_id.clone(),
            workspace_id: ws.to_string(),
            partition_id: doc.partition_id.clone(),
            generation_id: gen_info.generation_id.clone(),
            node_id: doc.node_id.clone(),
            node_type: doc.memory_type.clone(),
            category: memstation_domain::extract_doc_category(&doc.metadata),
            topics: memstation_domain::extract_doc_topics(&doc.metadata),
            embedding_version: gen_info.embedding_version,
            embedding_model: if emb.model.trim().is_empty() {
                gen_info.embedding_model.clone()
            } else {
                emb.model
            },
            content_hash: hex::encode(Sha256::digest(content.as_bytes())),
            vector: emb.vector,
        });
    }
    let indexed: Vec<_> = upserts
        .iter()
        .map(|p| (p.node_id.clone(), p.node_revision))
        .collect();
    vectors.upsert_embeddings_batch(upserts).await?;
    if observed {
        services
            .ingestion
            .as_ref()
            .ok_or_else(|| {
                DomainError::Unavailable("rebuild progress store is not configured".into())
            })?
            .record_step(memstation_store::IngestionStep {
                user_id: &snapshot.user_id,
                workspace_id: ws,
                generation_id: &gen_info.generation_id,
                conversation_id: &snapshot.conversation_id,
                node_id: "",
                task_type: TYPE_MEMORY_REBUILD_CONVERSATION,
                outcome: memstation_store::IngestionOutcome::Rebuilt(&indexed),
            })
            .await?;
    }
    Ok(indexed.len())
}

async fn finalize_rebuild_progress(
    services: &WorkerServices,
    gens: &MemoryGenerationService,
    mut generation: MemoryGeneration,
    ws: &str,
) -> DomainResult<()> {
    let all_sources = gens
        .list_generation_sources(&generation.user_id, ws, &generation.generation_id)
        .await?;
    let total = all_sources.len();
    let completed = all_sources
        .iter()
        .filter(|s| s.status == "completed")
        .count();
    let failed = all_sources.iter().filter(|s| s.status == "failed").count();

    generation.source_count = total as i32;
    generation.processed_count = completed as i32;
    generation.failure_count = failed as i32;

    let ready = total > 0 && completed == total && failed == 0;
    if ready {
        generation.status = "completed".into();
    }
    let updated = gens.update_generation(generation).await?;
    if ready && updated.activate_on_success {
        enqueue_rebuild_activate(services, &updated).await?;
    }
    Ok(())
}

async fn enqueue_rebuild_activate(
    services: &WorkerServices,
    generation: &MemoryGeneration,
) -> DomainResult<()> {
    let payload = MemoryRebuildActivatePayload {
        user_id: generation.user_id.clone(),
        workspace_id: generation.workspace_id.clone(),
        generation_id: generation.generation_id.clone(),
    };
    services
        .publisher
        .publish(TaskMessage {
            task_type: TYPE_MEMORY_REBUILD_ACTIVATE.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: format!(
                "{TYPE_MEMORY_REBUILD_ACTIVATE}:{}",
                generation.generation_id
            ),
            payload: payload_to_map(&payload)?,
        })
        .await
}

async fn handle_memory_rebuild_activate(
    services: &WorkerServices,
    job: &QueuedJob,
) -> DomainResult<()> {
    let payload: MemoryRebuildActivatePayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;
    require_non_empty(&payload.generation_id, "generation_id")?;

    let gens = services.generations.as_ref().ok_or_else(|| {
        DomainError::Unavailable("memory generation service is not configured".into())
    })?;
    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let generation = gens
        .get_generation(&payload.user_id, &ws, &payload.generation_id)
        .await?;

    if generation.is_active || generation.status == "activated" {
        return Ok(());
    }
    if generation.status == "failed" || generation.failure_count > 0 {
        return Err(DomainError::Conflict(
            "cannot activate generation with failed sources".into(),
        ));
    }

    let sources = gens
        .list_generation_sources(&payload.user_id, &ws, &payload.generation_id)
        .await?;
    if sources.iter().any(|s| s.status != "completed") {
        return Err(DomainError::Conflict(
            "cannot activate generation before all sources complete".into(),
        ));
    }

    let activated = gens
        .activate_generation(&payload.user_id, &ws, &payload.generation_id)
        .await?;
    tracing::info!(
        generation_id = %activated.generation_id,
        user_id = %activated.user_id,
        workspace_id = %activated.workspace_id,
        "memory generation activated"
    );
    Ok(())
}

// ============================================================================
// Memory lifecycle execution & deletion journal replay
// ============================================================================

async fn handle_lifecycle_execute(services: &WorkerServices, job: &QueuedJob) -> DomainResult<()> {
    let payload: LifecycleExecutePayload = payload_from_map(&job.payload)?;
    require_non_empty(&payload.user_id, "user_id")?;

    let ws = effective_workspace(&payload.user_id, &payload.workspace_id);
    let mut op = if let Some(lc) = &services.lifecycle
        && !payload.operation_id.trim().is_empty()
    {
        lc.get_operation(&payload.user_id, &ws, &payload.operation_id)
            .await?
    } else {
        None
    };

    let kind = op
        .as_ref()
        .map(|o| o.kind.as_str())
        .filter(|k| !k.is_empty())
        .unwrap_or(payload.kind.as_str())
        .to_string();

    if kind == "export" {
        if let (Some(lc), Some(mut operation)) = (&services.lifecycle, op)
            && (operation.status != "completed" || operation.result.is_none())
        {
            operation.result = Some(
                memstation_service::lifecycle::export_workspace(
                    services.memories.as_ref(),
                    &payload.user_id,
                    &ws,
                    &operation.partition_id,
                    false,
                )
                .await?,
            );
            operation.status = "completed".into();
            operation.expires_at = Some(Utc::now() + chrono::Duration::hours(24));
            operation.failure_code.clear();
            operation.updated_at = Utc::now();
            lc.update_operation(&payload.user_id, operation).await?;
        }
        return Ok(());
    }

    // Forget / retract execution: verify & replay deletion journal fail-closed, or enforce tombstones.
    if let Some(journal) = &services.deletion_journal {
        let deps = DeletionRecoveryDeps {
            journal: Arc::clone(journal),
            expected_deployment_id: services.expected_deployment_id.clone(),
            memories: Arc::clone(&services.memories),
            vectors: services.vectors.clone(),
            lifecycle: services.lifecycle.clone(),
            media: services.media.clone(),
            blobs: services.blobs.clone(),
        };
        let report = verify_and_replay_deletion_journal(&deps).await?;
        tracing::info!(
            operation_id = %payload.operation_id,
            entries_verified = report.entries_verified,
            nodes_deleted = report.nodes_deleted,
            vectors_deleted = report.vectors_deleted,
            "lifecycle deletion journal recovery verified"
        );
    } else if let Some(lc) = &services.lifecycle {
        // No independent journal attached: still enforce all active tombstones in workspace.
        let stub_journal = Arc::new(NoopJournal);
        let deps = DeletionRecoveryDeps {
            journal: stub_journal,
            expected_deployment_id: None,
            memories: Arc::clone(&services.memories),
            vectors: services.vectors.clone(),
            lifecycle: Some(Arc::clone(lc)),
            media: services.media.clone(),
            blobs: services.blobs.clone(),
        };
        let mut report = DeletionRecoveryReport::default();
        enforce_workspace_tombstones(&deps, &payload.user_id, &ws, &mut report).await?;
    }

    if let (Some(lc), Some(operation)) = (&services.lifecycle, &mut op) {
        operation.read_blocked = true;
        operation.online_cleaned = true;
        operation.failure_code.clear();
        operation.status = "completed".into();
        operation.updated_at = Utc::now();
        lc.update_operation(&payload.user_id, operation.clone())
            .await?;
    }

    invalidate_key_memory_cache(services, &payload.user_id, &ws).await;

    if let Some(audit) = &services.audit {
        let _ = audit
            .append_audit_event(AuditEvent {
                id: Uuid::new_v4().to_string(),
                actor_type: "system".into(),
                actor_id: "worker".into(),
                action: "memory_lifecycle_execute".into(),
                target_type: "memory_operation".into(),
                target_id: payload.operation_id,
                payload: HashMap::from([
                    ("kind".into(), Value::String(kind.to_string())),
                    ("workspace_id".into(), Value::String(ws)),
                ]),
                created_at: Utc::now(),
            })
            .await;
    }

    Ok(())
}

// ============================================================================
// Shared pipeline helpers
// ============================================================================

#[derive(Debug, Clone)]
struct GenerationInfo {
    generation_id: String,
    embedding_version: i32,
    embedding_model: String,
    is_active: bool,
}

impl GenerationInfo {
    fn broker_scope(
        &self,
        job: &QueuedJob,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
    ) -> BrokerScope {
        BrokerScope {
            user_id: user_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            partition_id: partition_id.to_owned(),
            generation_id: self.generation_id.clone(),
            embedding_version: self.embedding_version,
            job_id: job.id.clone(),
            attempt: job.retried,
        }
    }
}

async fn resolve_generation_info(
    services: &WorkerServices,
    user_id: &str,
    ws: &str,
    requested_gen: &str,
    requested_embed_ver: i32,
    requested_embed_model: &str,
) -> DomainResult<GenerationInfo> {
    if let Some(gens) = &services.generations {
        let resolved = gens.resolve_generation(user_id, ws, requested_gen).await?;
        let embedding_version = if requested_embed_ver > 0 {
            requested_embed_ver
        } else {
            resolved.embedding_version.max(1)
        };
        let embedding_model = first_non_empty(
            requested_embed_model,
            first_non_empty(&resolved.embedding_model, &services.embedding_model),
        )
        .to_string();
        return Ok(GenerationInfo {
            generation_id: resolved.generation_id,
            embedding_version,
            embedding_model,
            is_active: resolved.is_active,
        });
    }

    let generation_id = if !requested_gen.trim().is_empty() {
        requested_gen.trim().to_string()
    } else {
        MemoryGenerationService::current_generation_id(ws)
    };
    let embedding_version = if requested_embed_ver > 0 {
        requested_embed_ver
    } else {
        1
    };
    let embedding_model =
        first_non_empty(requested_embed_model, &services.embedding_model).to_string();
    Ok(GenerationInfo {
        generation_id,
        embedding_version,
        embedding_model,
        is_active: true,
    })
}

async fn index_conversation_segments(
    services: &WorkerServices,
    conv: &ConversationRecord,
    ws: &str,
    gen_info: &GenerationInfo,
) -> DomainResult<(Vec<ConversationSegment>, Vec<MemoryDocument>)> {
    let max_chars = if services.segment_max_chars == 0 {
        DEFAULT_SEGMENT_MAX_CHARS
    } else {
        services.segment_max_chars
    };
    let segments = build_conversation_segments(
        conv,
        &gen_info.generation_id,
        max_chars,
        services.segment_overlap_messages,
    );
    services
        .conversations
        .replace_segments(
            &conv.user_id,
            &conv.conversation_id,
            &gen_info.generation_id,
            segments.clone(),
        )
        .await?;

    let keep_ids: Vec<String> = segments.iter().map(|s| s.id.clone()).collect();
    let deleted_ids = services
        .memories
        .delete_segments_by_conversation(
            &conv.user_id,
            &gen_info.generation_id,
            &conv.conversation_id,
            &keep_ids,
        )
        .await?;
    if let Some(vectors) = &services.vectors {
        for stale_id in deleted_ids {
            let stale_node = format!("node:segment:{stale_id}");
            let _ = vectors
                .delete_embedding(&conv.user_id, ws, &stale_node)
                .await;
        }
    }

    let now = Utc::now();
    let mut segment_docs = Vec::with_capacity(segments.len());
    for seg in &segments {
        let mut metadata = seg.metadata.clone();
        metadata.insert(
            "segment_index".into(),
            Value::Number(seg.segment_index.into()),
        );
        metadata.insert(
            "content_hash".into(),
            Value::String(seg.content_hash.clone()),
        );
        metadata.insert(
            "source_conversation_revision".into(),
            Value::Number(conv.revision.into()),
        );
        let doc = MemoryDocument {
            id: seg.id.clone(),
            node_id: format!("node:segment:{}", seg.id),
            generation_id: gen_info.generation_id.clone(),
            user_id: conv.user_id.clone(),
            workspace_id: ws.to_string(),
            conversation_id: conv.conversation_id.clone(),
            memory_type: MemoryType::Segment,
            content: seg.content.clone(),
            importance: 1.0,
            decay_factor: 1.0,
            activity_at: Some(conv.updated_at),
            time_tier: classify_time_tier(Some(conv.updated_at), now),
            metadata,
            revision: 1,
            status: "active".into(),
            created_at: conv.created_at,
            updated_at: now,
            ..Default::default()
        };
        services.memories.store_document(doc.clone()).await?;
        segment_docs.push(doc);
    }

    Ok((segments, segment_docs))
}

async fn run_lightweight_extraction(
    services: &WorkerServices,
    conv: &ConversationRecord,
    ws: &str,
    gen_info: &GenerationInfo,
    segments: &[ConversationSegment],
    enqueue_embeddings: bool,
) -> DomainResult<(bool, &'static str)> {
    let Some(processing) = &services.processing else {
        return Ok((true, "generative"));
    };
    if !processing.has_extractor() {
        return Ok(processing.promote(&conv.conversation_id, &[]));
    }

    struct SourceWindow {
        sequence_num: i32,
        text: String,
    }

    let mut windows = Vec::new();
    let mut total_bytes = 0usize;
    for (idx, msg) in conv.messages.iter().enumerate() {
        if matches!(msg.role, MessageRole::Assistant | MessageRole::System) {
            continue;
        }
        let text = msg.effective_text();
        if text.is_empty() {
            continue;
        }
        total_bytes += text.len();
        let seq = (idx + 1) as i32;
        for chunk in split_char_windows(&text, MAX_WINDOW_CHARS) {
            windows.push(SourceWindow {
                sequence_num: seq,
                text: chunk,
            });
        }
    }

    if windows.is_empty() {
        return Ok(processing.promote(&conv.conversation_id, &[]));
    }

    let texts: Vec<String> = windows.iter().map(|w| w.text.clone()).collect();
    let observations: Vec<Observation> = processing
        .extract(
            &conv.user_id,
            &conv.workspace_id,
            &texts,
            ExtractionPurpose::Source,
        )
        .await?;

    let policy = processing.policy();
    let now = Utc::now();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for (win, obs) in windows.iter().zip(observations.iter()) {
        for span in &obs.spans {
            let doc = build_lightweight_mention_doc(
                conv,
                ws,
                &gen_info.generation_id,
                win.sequence_num,
                span,
                &policy.identity,
                now,
            );
            if !seen_ids.insert(doc.id.clone()) {
                continue;
            }
            services.memories.store_document(doc.clone()).await?;
            for seg in segments {
                if win.sequence_num >= seg.start_sequence && win.sequence_num <= seg.end_sequence {
                    let seg_node = format!("node:segment:{}", seg.id);
                    services
                        .memories
                        .link_documents(MemoryRelation {
                            id: format!(
                                "rel:{}",
                                short_hash(&format!(
                                    "{seg_node}|{MEMORY_RELATION_MENTIONS_ENTITY}|{}",
                                    doc.node_id
                                ))
                            ),
                            generation_id: gen_info.generation_id.clone(),
                            user_id: conv.user_id.clone(),
                            workspace_id: ws.to_string(),
                            src_node_id: seg_node,
                            dst_node_id: doc.node_id.clone(),
                            relation_type: MEMORY_RELATION_MENTIONS_ENTITY.into(),
                            weight: 1.0,
                            source: "lightweight".into(),
                            metadata: HashMap::from([
                                (
                                    "processing_policy_id".into(),
                                    Value::String(policy.identity.clone()),
                                ),
                                (
                                    "conversation_id".into(),
                                    Value::String(conv.conversation_id.clone()),
                                ),
                            ]),
                            created_at: now,
                        })
                        .await?;
                }
            }
            if enqueue_embeddings {
                enqueue_document_embedding(services, &doc, gen_info).await?;
            }
        }
    }

    let scope_key = format!(
        "{}:{}:{}",
        conv.user_id, conv.conversation_id, conv.revision
    );
    let (promote, reason) = processing.promote(&scope_key, &observations);
    if promote
        && processing.config().strategy == "hybrid"
        && total_bytes as i64 > processing.config().max_semantic_bytes
    {
        return Ok((false, "deferred_budget"));
    }
    Ok((promote, reason))
}

fn build_lightweight_mention_doc(
    conv: &ConversationRecord,
    ws: &str,
    generation_id: &str,
    sequence_num: i32,
    span: &Span,
    policy_id: &str,
    now: DateTime<Utc>,
) -> MemoryDocument {
    let canonical = span.text.trim().to_lowercase();
    let hash = short_hash(&format!(
        "{}|{}|{}|{}|{canonical}",
        conv.user_id, conv.conversation_id, sequence_num, span.label
    ));
    let mut metadata = HashMap::new();
    metadata.insert(
        "interpretation".into(),
        Value::String("source_mention".into()),
    );
    metadata.insert("source_conversation_revision".into(), json!(conv.revision));
    metadata.insert("canonical_name".into(), Value::String(span.text.clone()));
    metadata.insert("canonical_key".into(), Value::String(canonical));
    metadata.insert("entity_kind".into(), Value::String(span.label.clone()));
    metadata.insert("confidence".into(), json!(span.confidence));
    metadata.insert("char_start".into(), json!(span.start));
    metadata.insert("char_end".into(), json!(span.end));
    metadata.insert("sequence_num".into(), json!(sequence_num));
    metadata.insert(
        "processing_policy_id".into(),
        Value::String(policy_id.to_string()),
    );

    let id = MemoryGeneration::scoped_id(generation_id, format!("mention:{hash}"));
    MemoryDocument {
        node_id: format!("node:entity:{id}"),
        id,
        generation_id: generation_id.to_string(),
        user_id: conv.user_id.clone(),
        workspace_id: ws.to_string(),
        conversation_id: conv.conversation_id.clone(),
        memory_type: MemoryType::Entity,
        content: format!("{}: {}", span.label, span.text),
        importance: 1.0,
        decay_factor: 1.0,
        activity_at: Some(conv.updated_at),
        time_tier: classify_time_tier(Some(conv.updated_at), now),
        metadata,
        revision: 1,
        status: "active".into(),
        created_at: now,
        updated_at: now,
        ..Default::default()
    }
}

fn build_summary_document(
    conv: &ConversationRecord,
    ws: &str,
    generation_id: &str,
    summary_version: i32,
    finalize_reason: &str,
    segment_count: usize,
    generated: &memstation_service::SummaryOutput,
) -> MemoryDocument {
    let now = Utc::now();
    let id = MemoryGeneration::scoped_id(
        generation_id,
        format!("summary:{}:v{summary_version}", conv.conversation_id),
    );
    let node_id = format!("node:{id}");
    let mut metadata = HashMap::new();
    metadata.insert("summary_version".into(), json!(summary_version));
    metadata.insert("source_conversation_revision".into(), json!(conv.revision));
    metadata.insert(
        "finalize_reason".into(),
        Value::String(finalize_reason.into()),
    );
    metadata.insert(
        "topic_label".into(),
        Value::String(generated.topic_label.clone()),
    );
    metadata.insert("keywords".into(), json!(generated.keywords));
    metadata.insert("extraction_method".into(), Value::String("llm".into()));
    metadata.insert("segment_count".into(), json!(segment_count));
    metadata.insert("summary_chunk_count".into(), json!(generated.chunk_count));
    if !generated.generation_policy.is_empty() {
        metadata.insert(
            "generation_policy".into(),
            Value::String(generated.generation_policy.clone()),
        );
    }
    if let Some(dt) = memstation_service::conversation_session_time(conv) {
        metadata.insert(
            "source_session_time".into(),
            Value::String(dt.format("%Y-%m-%d").to_string()),
        );
    }

    MemoryDocument {
        id,
        node_id,
        generation_id: generation_id.to_string(),
        user_id: conv.user_id.clone(),
        workspace_id: ws.to_string(),
        conversation_id: conv.conversation_id.clone(),
        memory_type: MemoryType::Summary,
        content: generated.summary.clone(),
        importance: clamp_importance(generated.importance),
        decay_factor: clamp_decay_factor(generated.decay_factor),
        activity_at: Some(conv.updated_at),
        time_tier: classify_time_tier(Some(conv.updated_at), now),
        metadata,
        revision: 1,
        status: "active".into(),
        created_at: now,
        updated_at: now,
        ..Default::default()
    }
}

async fn persist_analysis_result(
    services: &WorkerServices,
    conv: &ConversationRecord,
    ws: &str,
    generation_id: &str,
    summary_doc: Option<&MemoryDocument>,
    existing_facts: &[MemoryDocument],
    result: memstation_service::AnalysisResult,
) -> DomainResult<Vec<MemoryDocument>> {
    let now = Utc::now();
    let mut persisted = Vec::new();
    let existing_fact_map: HashMap<&str, &MemoryDocument> =
        existing_facts.iter().map(|f| (f.id.as_str(), f)).collect();

    // 1. Facts + supersession edges.
    for mut fact in result.facts {
        normalize_extracted_doc(&mut fact, ws, generation_id, conv, now);
        services.memories.store_document(fact.clone()).await?;

        let superseded_ids: Vec<String> = fact
            .metadata
            .get("supersedes_fact_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        for old_id in superseded_ids {
            let old_opt = if let Some(old) = existing_fact_map.get(old_id.as_str()) {
                Some((*old).clone())
            } else {
                services
                    .memories
                    .get_document_in_generation(
                        &conv.user_id,
                        generation_id,
                        &old_id,
                        MemoryType::Fact,
                    )
                    .await
                    .ok()
            };
            if let Some(mut old_fact) = old_opt {
                old_fact
                    .metadata
                    .insert("is_superseded".into(), Value::Bool(true));
                old_fact
                    .metadata
                    .insert("superseded_by_id".into(), Value::String(fact.id.clone()));
                if old_fact.valid_to.is_none() {
                    old_fact.valid_to = fact.valid_from.or(Some(now));
                }
                services.memories.store_document(old_fact.clone()).await?;

                services
                    .memories
                    .link_documents(MemoryRelation {
                        id: format!(
                            "rel:{}",
                            short_hash(&format!(
                                "{}|{MEMORY_RELATION_SUPERSEDES}|{}",
                                fact.node_id, old_fact.node_id
                            ))
                        ),
                        generation_id: generation_id.to_string(),
                        user_id: conv.user_id.clone(),
                        workspace_id: ws.to_string(),
                        src_node_id: fact.node_id.clone(),
                        dst_node_id: old_fact.node_id,
                        relation_type: MEMORY_RELATION_SUPERSEDES.into(),
                        weight: 1.0,
                        source: "llm".into(),
                        metadata: HashMap::from([
                            (
                                "conversation_id".into(),
                                Value::String(conv.conversation_id.clone()),
                            ),
                            (
                                "fact_key".into(),
                                Value::String(metadata_string(&fact.metadata, "fact_key")),
                            ),
                        ]),
                        created_at: now,
                    })
                    .await?;
            }
        }

        if let Some(summary) = summary_doc {
            link_derived_from(
                services,
                generation_id,
                ws,
                &conv.user_id,
                &fact.node_id,
                &summary.node_id,
                &conv.conversation_id,
                now,
            )
            .await?;
        }
        let evidences = build_quote_evidences(&fact, generation_id, now);
        if !evidences.is_empty() {
            services
                .memories
                .replace_evidences(&conv.user_id, &fact.node_id, evidences)
                .await?;
        }
        persisted.push(fact);
    }

    // 2. Impression.
    if let Some(mut imp) = result.impression {
        normalize_extracted_doc(&mut imp, ws, generation_id, conv, now);
        services.memories.store_document(imp.clone()).await?;
        if let Some(summary) = summary_doc {
            link_derived_from(
                services,
                generation_id,
                ws,
                &conv.user_id,
                &imp.node_id,
                &summary.node_id,
                &conv.conversation_id,
                now,
            )
            .await?;
        }
        let evidences = build_quote_evidences(&imp, generation_id, now);
        if !evidences.is_empty() {
            services
                .memories
                .replace_evidences(&conv.user_id, &imp.node_id, evidences)
                .await?;
        }
        persisted.push(imp);
    }

    // 3. Generic items (task, procedure, event, artifact, entity, agent_action, episode).
    for mut item in result.generic_items {
        normalize_extracted_doc(&mut item, ws, generation_id, conv, now);
        if item.memory_type == MemoryType::Entity {
            item = merge_canonical_entity(services, item).await?;
        }
        services.memories.store_document(item.clone()).await?;
        if item.memory_type != MemoryType::Entity
            && let Some(summary) = summary_doc
        {
            link_derived_from(
                services,
                generation_id,
                ws,
                &conv.user_id,
                &item.node_id,
                &summary.node_id,
                &conv.conversation_id,
                now,
            )
            .await?;
        }
        let evidences = build_quote_evidences(&item, generation_id, now);
        if !evidences.is_empty() {
            if item.memory_type == MemoryType::Entity {
                services
                    .memories
                    .merge_evidences(&conv.user_id, &item.node_id, evidences)
                    .await?;
            } else {
                services
                    .memories
                    .replace_evidences(&conv.user_id, &item.node_id, evidences)
                    .await?;
            }
        }
        persisted.push(item);
    }

    // 4. Extracted graph relations.
    for mut rel in result.relations {
        rel.generation_id = generation_id.to_string();
        rel.workspace_id = ws.to_string();
        services.memories.link_documents(rel).await?;
    }

    Ok(persisted)
}

async fn merge_canonical_entity(
    services: &WorkerServices,
    mut doc: MemoryDocument,
) -> DomainResult<MemoryDocument> {
    let existing = services
        .memories
        .list_documents_by_node_ids(
            &doc.user_id,
            &doc.generation_id,
            std::slice::from_ref(&doc.node_id),
        )
        .await?;
    let Some(current) = existing.into_iter().next() else {
        return Ok(doc);
    };
    if current.user_id != doc.user_id
        || current.workspace_id != doc.workspace_id
        || current.partition_id != doc.partition_id
        || current.generation_id != doc.generation_id
        || current.memory_type != MemoryType::Entity
        || current.id != doc.id
    {
        return Err(DomainError::AccessConflict);
    }
    let merged_aliases = merge_unique_strings(
        json_string_vec(current.metadata.get("aliases")),
        json_string_vec(doc.metadata.get("aliases")),
    );
    if !merged_aliases.is_empty() {
        doc.metadata.insert("aliases".into(), json!(merged_aliases));
    }
    let mut conv_ids = json_string_vec(current.metadata.get("mention_conversation_ids"));
    if !doc.conversation_id.is_empty() {
        conv_ids.push(doc.conversation_id.clone());
    }
    let merged_convs = merge_unique_strings(
        conv_ids,
        json_string_vec(doc.metadata.get("mention_conversation_ids")),
    );
    if !merged_convs.is_empty() {
        doc.metadata
            .insert("mention_conversation_ids".into(), json!(merged_convs));
    }
    if current.created_at.timestamp() > 0 {
        doc.created_at = current.created_at;
    }
    Ok(doc)
}

#[allow(clippy::too_many_arguments)]
async fn link_derived_from(
    services: &WorkerServices,
    generation_id: &str,
    ws: &str,
    user_id: &str,
    src_node_id: &str,
    dst_node_id: &str,
    conversation_id: &str,
    now: DateTime<Utc>,
) -> DomainResult<()> {
    if src_node_id.is_empty() || dst_node_id.is_empty() || src_node_id == dst_node_id {
        return Ok(());
    }
    services
        .memories
        .link_documents(MemoryRelation {
            id: format!(
                "rel:{}",
                short_hash(&format!(
                    "{src_node_id}|{MEMORY_RELATION_DERIVED_FROM}|{dst_node_id}"
                ))
            ),
            generation_id: generation_id.to_string(),
            user_id: user_id.to_string(),
            workspace_id: ws.to_string(),
            src_node_id: src_node_id.to_string(),
            dst_node_id: dst_node_id.to_string(),
            relation_type: MEMORY_RELATION_DERIVED_FROM.into(),
            weight: 0.8,
            source: "worker".into(),
            metadata: HashMap::from([(
                "conversation_id".into(),
                Value::String(conversation_id.to_string()),
            )]),
            created_at: now,
        })
        .await
}

fn normalize_extracted_doc(
    doc: &mut MemoryDocument,
    ws: &str,
    generation_id: &str,
    conv: &ConversationRecord,
    now: DateTime<Utc>,
) {
    doc.metadata
        .insert("source_conversation_revision".into(), json!(conv.revision));
    doc.workspace_id = ws.to_string();
    doc.generation_id = generation_id.to_string();
    doc.importance = clamp_importance(doc.importance);
    doc.decay_factor = clamp_decay_factor(doc.decay_factor);
    let activity = derive_activity_at(doc.activity_at, Some(conv.updated_at), Some(now));
    doc.activity_at = Some(activity);
    doc.time_tier = classify_time_tier(Some(activity), now);
}

async fn enqueue_document_embedding(
    services: &WorkerServices,
    doc: &MemoryDocument,
    gen_info: &GenerationInfo,
) -> DomainResult<()> {
    let payload = EmbeddingPayload {
        user_id: doc.user_id.clone(),
        workspace_id: doc.workspace_id.clone(),
        generation_id: gen_info.generation_id.clone(),
        node_id: doc.node_id.clone(),
        node_type: doc.memory_type.as_str().to_string(),
        embedding_version: gen_info.embedding_version,
        content: embedding_content_for_document(doc),
        embedding_model: gen_info.embedding_model.clone(),
        embedding_revision: doc.revision.max(1),
    };
    services
        .publisher
        .publish(TaskMessage {
            task_type: TYPE_EMBEDDING_GENERATE.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: format!(
                "{TYPE_EMBEDDING_GENERATE}:{}:{}:{}",
                gen_info.generation_id, doc.node_id, gen_info.embedding_version
            ),
            payload: payload_to_map(&payload)?,
        })
        .await
}

async fn mark_conversation_failed(
    services: &WorkerServices,
    user_id: &str,
    ws: &str,
    conversation_id: &str,
    summary_failed: bool,
) {
    let update = ConversationStateUpdate {
        user_id: user_id.to_string(),
        workspace_id: ws.to_string(),
        conversation_id: conversation_id.to_string(),
        finalize_status: None,
        summary_status: summary_failed.then(|| "failed".into()),
        analysis_status: (!summary_failed).then(|| "failed".into()),
    };
    let _ = services
        .conversations
        .update_conversation_state(update)
        .await;
}

async fn invalidate_key_memory_cache(services: &WorkerServices, user_id: &str, ws: &str) {
    if let Some(cache) = &services.cache {
        let prefix = format!("{KEY_MEMORY_CACHE_PREFIX}{user_id}:{ws}:");
        let _ = cache.delete_prefix(&prefix).await;
    }
}

pub(crate) fn embedding_content_for_document(doc: &MemoryDocument) -> String {
    memstation_domain::indexed_document_text(doc)
}

fn build_conversation_evidences(
    conv: &ConversationRecord,
    generation_id: &str,
    node_id: &str,
) -> Vec<MemoryEvidence> {
    let now = Utc::now();
    let mut out = Vec::new();
    for (idx, msg) in conv.messages.iter().enumerate() {
        let text = msg.effective_text();
        if text.is_empty() {
            continue;
        }
        let seq = (idx + 1) as i32;
        out.push(MemoryEvidence {
            id: format!("ev:{}:{seq}", short_hash(node_id)),
            generation_id: generation_id.to_string(),
            user_id: conv.user_id.clone(),
            node_id: node_id.to_string(),
            conversation_id: conv.conversation_id.clone(),
            sequence_num: seq,
            evidence_kind: msg.role.as_str().to_string(),
            excerpt_text: truncate_chars(&text, 280),
            weight: 1.0,
            created_at: now,
            ..Default::default()
        });
    }
    out
}

fn build_quote_evidences(
    doc: &MemoryDocument,
    generation_id: &str,
    now: DateTime<Utc>,
) -> Vec<MemoryEvidence> {
    let Some(arr) = doc.metadata.get("source_quotes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let seq = item
            .get("sequence_num")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let quote = item
            .get("quote")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if quote.trim().is_empty() {
            continue;
        }
        out.push(MemoryEvidence {
            id: format!("ev:{}:{idx}", short_hash(&doc.node_id)),
            generation_id: generation_id.to_string(),
            user_id: doc.user_id.clone(),
            node_id: doc.node_id.clone(),
            conversation_id: doc.conversation_id.clone(),
            sequence_num: seq,
            evidence_kind: "quote".into(),
            excerpt_text: truncate_chars(&quote, 280),
            weight: 1.0,
            created_at: now,
            ..Default::default()
        });
    }
    out
}

fn select_summary_document(
    docs: &[MemoryDocument],
    summary_ids: &[String],
) -> Option<MemoryDocument> {
    if !summary_ids.is_empty() {
        let wanted: HashSet<&str> = summary_ids.iter().map(String::as_str).collect();
        if let Some(doc) = docs
            .iter()
            .find(|d| d.memory_type == MemoryType::Summary && wanted.contains(d.id.as_str()))
        {
            return Some(doc.clone());
        }
    }
    docs.iter()
        .find(|d| d.memory_type == MemoryType::Summary)
        .cloned()
}

fn conversation_memory_persist_enabled(conv: &ConversationRecord) -> bool {
    match conv.metadata.get("memory_persist_enabled") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().eq_ignore_ascii_case("false"),
        _ => true,
    }
}

fn conversation_source_retain_enabled(conv: &ConversationRecord) -> bool {
    match conv.metadata.get("source_retain_enabled") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().eq_ignore_ascii_case("false"),
        _ => true,
    }
}

fn processing_strategy(services: &WorkerServices) -> &str {
    services
        .processing
        .as_ref()
        .map(|p| p.config().strategy.as_str())
        .unwrap_or("generative")
}

fn processing_policy_id(services: &WorkerServices) -> String {
    services
        .processing
        .as_ref()
        .map(|p| p.policy().identity)
        .unwrap_or_default()
}

fn require_non_empty(value: &str, field: &str) -> DomainResult<()> {
    if value.trim().is_empty() {
        return Err(DomainError::Validation(format!("{field} is required")));
    }
    Ok(())
}

fn first_non_empty<'a>(a: &'a str, b: &'a str) -> &'a str {
    if !a.trim().is_empty() {
        a.trim()
    } else {
        b.trim()
    }
}

fn short_hash(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..8])
}

fn split_char_windows(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_string()];
    }
    chars
        .chunks(max_chars)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn json_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn merge_unique_strings(a: Vec<String>, b: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in a.into_iter().chain(b) {
        let trimmed = item.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed);
        }
    }
    out
}

/// Internal placeholder journal used only when enforcing workspace tombstones without an
/// external file-backed journal.
struct NoopJournal;

#[async_trait::async_trait]
impl DeletionJournal for NoopJournal {
    async fn initialize(&self, _expected_deployment_id: Option<&str>) -> DomainResult<String> {
        Ok(String::new())
    }
    async fn append(
        &self,
        _intent: memstation_store::DeletionIntent,
    ) -> DomainResult<memstation_store::DeletionEntry> {
        Err(DomainError::Unavailable(
            "deletion journal not configured".into(),
        ))
    }
    async fn verify_chain(&self) -> DomainResult<String> {
        Ok(String::new())
    }
    async fn list_entries(&self) -> DomainResult<Vec<memstation_store::DeletionEntry>> {
        Ok(Vec::new())
    }
}
