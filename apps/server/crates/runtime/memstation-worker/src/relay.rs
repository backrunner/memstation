//! Transactional outbox relay polling [`OutboxRepository::pending`], enforcing user/scope
//! authorization, handling obsolete tasks cleanly without outbox starvation, and publishing
//! mapped [`TaskMessage`] jobs to [`TaskPublisher`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_domain::{DomainError, DomainResult, OutboxEvent};
use memstation_service::TaskPublisher;
use memstation_store::{
    ConversationRepository, LifecycleRepository, MemoryGenerationRepository, MemoryRepository,
    OutboxRepository,
};
use serde_json::Value;

use crate::queue::retry_backoff_delay;
use crate::tasks::{
    TYPE_EMBEDDING_GENERATE, bind_processing_policy, effective_workspace, map_outbox_to_task,
};

pub const DEFAULT_RELAY_BATCH_SIZE: usize = 100;
const DEFAULT_RELAY_RETRY_BASE: Duration = Duration::from_secs(5);
const DEFAULT_RELAY_RETRY_MAX: Duration = Duration::from_secs(300);

/// Normalized authorization scope extracted from an [`OutboxEvent`] payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryTaskScope {
    pub event_type: String,
    pub user_id: String,
    pub workspace_id: String,
    pub partition_id: String,
    pub conversation_id: String,
    pub node_id: String,
    pub generation_id: String,
    pub operation_id: String,
    pub receipt_id: String,
}

/// Validates that an outbox task's target resource still exists and belongs to the claimed scope.
///
/// Returning `Err(DomainError::MemoryTaskObsolete)` tells [`OutboxRelay`] that the source
/// resource is permanently obsolete (e.g., deleted or superseded) so the outbox event is
/// safely marked processed without starving subsequent events.
#[async_trait]
pub trait MemoryTaskAuthority: Send + Sync {
    async fn validate_task(&self, scope: &MemoryTaskScope) -> DomainResult<()>;
}

/// Default repository-backed [`MemoryTaskAuthority`] checking conversation, document,
/// generation, and lifecycle operation ownership.
#[derive(Clone, Default)]
pub struct StoreTaskAuthority {
    pub conversations: Option<Arc<dyn ConversationRepository>>,
    pub memories: Option<Arc<dyn MemoryRepository>>,
    pub generations: Option<Arc<dyn MemoryGenerationRepository>>,
    pub lifecycle: Option<Arc<dyn LifecycleRepository>>,
}

#[async_trait]
impl MemoryTaskAuthority for StoreTaskAuthority {
    async fn validate_task(&self, scope: &MemoryTaskScope) -> DomainResult<()> {
        if scope.user_id.trim().is_empty() || scope.workspace_id.trim().is_empty() {
            return Err(DomainError::AccessDenied);
        }

        if !scope.conversation_id.is_empty()
            && let Some(conv_repo) = &self.conversations
        {
            match conv_repo
                .get_conversation(&scope.user_id, &scope.conversation_id)
                .await
            {
                Ok(conv) => {
                    let conv_ws = effective_workspace(&conv.user_id, &conv.workspace_id);
                    if conv.finalize_status == "invalidated" {
                        return Err(DomainError::MemoryTaskObsolete);
                    }
                    if conv.user_id != scope.user_id || conv_ws != scope.workspace_id {
                        return Err(DomainError::AccessDenied);
                    }
                    return Ok(());
                }
                Err(DomainError::ConversationNotFound) | Err(DomainError::NotFound(_)) => {
                    return Err(DomainError::MemoryTaskObsolete);
                }
                Err(err) => return Err(err),
            }
        }

        if !scope.operation_id.is_empty()
            && let Some(lc_repo) = &self.lifecycle
        {
            let found = lc_repo
                .get_operation(&scope.user_id, &scope.workspace_id, &scope.operation_id)
                .await?;
            return if found.is_some() {
                Ok(())
            } else {
                Err(DomainError::MemoryTaskObsolete)
            };
        }

        if !scope.node_id.is_empty()
            && scope.event_type == TYPE_EMBEDDING_GENERATE
            && let Some(mem_repo) = &self.memories
        {
            let docs = mem_repo
                .list_documents_by_node_ids(
                    &scope.user_id,
                    &scope.generation_id,
                    std::slice::from_ref(&scope.node_id),
                )
                .await?;
            return if docs.is_empty() {
                Err(DomainError::MemoryTaskObsolete)
            } else {
                Ok(())
            };
        }

        if !scope.generation_id.is_empty()
            && let Some(gen_repo) = &self.generations
        {
            let found = gen_repo
                .get_generation(&scope.user_id, &scope.workspace_id, &scope.generation_id)
                .await?;
            return if found.is_some() {
                Ok(())
            } else {
                Err(DomainError::MemoryTaskObsolete)
            };
        }

        Ok(())
    }
}

/// Summary of one [`OutboxRelay::flush`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayFlushReport {
    pub published: usize,
    pub skipped_obsolete: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

/// Relays pending transactional outbox rows into the configured [`TaskPublisher`].
pub struct OutboxRelay {
    outbox: Arc<dyn OutboxRepository>,
    publisher: Arc<dyn TaskPublisher>,
    authority: Option<Arc<dyn MemoryTaskAuthority>>,
    processing_policy_id: String,
    batch_size: usize,
    retry_base_delay: Duration,
    retry_max_delay: Duration,
}

impl OutboxRelay {
    pub fn new(outbox: Arc<dyn OutboxRepository>, publisher: Arc<dyn TaskPublisher>) -> Self {
        Self {
            outbox,
            publisher,
            authority: None,
            processing_policy_id: String::new(),
            batch_size: DEFAULT_RELAY_BATCH_SIZE,
            retry_base_delay: DEFAULT_RELAY_RETRY_BASE,
            retry_max_delay: DEFAULT_RELAY_RETRY_MAX,
        }
    }

    pub fn with_authority(mut self, authority: Arc<dyn MemoryTaskAuthority>) -> Self {
        self.authority = Some(authority);
        self
    }

    pub fn with_processing_policy(mut self, policy_id: impl Into<String>) -> Self {
        self.processing_policy_id = policy_id.into().trim().to_string();
        self
    }

    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    pub fn with_retry_backoff(mut self, base_delay: Duration, max_delay: Duration) -> Self {
        self.retry_base_delay = base_delay;
        self.retry_max_delay = max_delay;
        self
    }

    /// Drains all currently due outbox events in bounded batches.
    ///
    /// - Valid events are mapped via [`map_outbox_to_task`], published, and marked processed.
    /// - Events rejected with [`DomainError::MemoryTaskObsolete`] by [`MemoryTaskAuthority`]
    ///   are marked processed immediately so stale rows never starve valid outbox work.
    /// - Events failing ownership validation or publishing are deferred via
    ///   [`OutboxRepository::mark_failed`] with exponential backoff.
    pub async fn flush(&self) -> DomainResult<RelayFlushReport> {
        let mut report = RelayFlushReport::default();

        // Keep new arrivals for the next tick so producers cannot starve retry recovery.
        let now = Utc::now();
        loop {
            let events = self.outbox.pending(now, self.batch_size).await?;
            if events.is_empty() {
                break;
            }
            let batch_len = events.len();
            let mut batch_had_failure = false;

            for event in events {
                let scope = match extract_and_verify_scope(&event) {
                    Ok(scope) => scope,
                    Err(err) => {
                        tracing::warn!(
                            event_id = %event.id,
                            event_type = %event.event_type,
                            error = %err,
                            "outbox event rejected by ownership validation"
                        );
                        self.defer_failed_event(&event).await?;
                        report.failed += 1;
                        report.errors.push(format!("{}: {err}", event.id));
                        batch_had_failure = true;
                        continue;
                    }
                };

                if let Some(authority) = &self.authority {
                    match authority.validate_task(&scope).await {
                        Ok(()) => {}
                        Err(DomainError::MemoryTaskObsolete) => {
                            tracing::info!(
                                event_id = %event.id,
                                event_type = %event.event_type,
                                user_id = %event.user_id,
                                "skipping obsolete outbox event"
                            );
                            self.outbox.mark_processed(&event.id, Utc::now()).await?;
                            report.skipped_obsolete += 1;
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(
                                event_id = %event.id,
                                event_type = %event.event_type,
                                error = %err,
                                "outbox task authority validation failed"
                            );
                            self.defer_failed_event(&event).await?;
                            report.failed += 1;
                            report.errors.push(format!("{}: {err}", event.id));
                            batch_had_failure = true;
                            continue;
                        }
                    }
                }

                let task = match bind_processing_policy(
                    map_outbox_to_task(&event),
                    &self.processing_policy_id,
                ) {
                    Ok(task) => task,
                    Err(err) => {
                        tracing::error!(
                            event_id = %event.id,
                            event_type = %event.event_type,
                            error = %err,
                            "outbox processing policy binding failed"
                        );
                        self.defer_failed_event(&event).await?;
                        report.failed += 1;
                        report.errors.push(format!("{}: {err}", event.id));
                        batch_had_failure = true;
                        continue;
                    }
                };

                if let Err(err) = self.publisher.publish(task).await {
                    tracing::error!(
                        event_id = %event.id,
                        event_type = %event.event_type,
                        error = %err,
                        "outbox publish failed"
                    );
                    self.defer_failed_event(&event).await?;
                    report.failed += 1;
                    report.errors.push(format!("{}: {err}", event.id));
                    batch_had_failure = true;
                    continue;
                }

                self.outbox.mark_processed(&event.id, Utc::now()).await?;
                report.published += 1;
            }

            if batch_had_failure || batch_len < self.batch_size {
                break;
            }
        }

        Ok(report)
    }

    async fn defer_failed_event(&self, event: &OutboxEvent) -> DomainResult<()> {
        let delay = retry_backoff_delay(
            event.retry_count.saturating_add(1),
            self.retry_base_delay,
            self.retry_max_delay,
        );
        let next_at = Utc::now()
            + chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(5));
        self.outbox.mark_failed(&event.id, next_at).await
    }
}

fn extract_and_verify_scope(event: &OutboxEvent) -> DomainResult<MemoryTaskScope> {
    let event_user = event.user_id.trim();
    if event_user.is_empty() {
        return Err(DomainError::AccessDenied);
    }
    let payload_user = str_field(&event.payload, "user_id");
    if !payload_user.is_empty() && payload_user != event_user {
        return Err(DomainError::AccessDenied);
    }
    let workspace_id = effective_workspace(event_user, &str_field(&event.payload, "workspace_id"));
    if workspace_id.is_empty() {
        return Err(DomainError::AccessDenied);
    }

    let mut conversation_id = str_field(&event.payload, "conversation_id");
    if conversation_id.is_empty() && event.aggregate_type == "conversation" {
        conversation_id = event.aggregate_id.trim().to_string();
    }
    let mut operation_id = str_field(&event.payload, "operation_id");
    if operation_id.is_empty() && event.aggregate_type == "operation" {
        operation_id = event.aggregate_id.trim().to_string();
    }

    Ok(MemoryTaskScope {
        event_type: event.event_type.trim().to_string(),
        user_id: event_user.to_string(),
        workspace_id,
        partition_id: str_field(&event.payload, "partition_id"),
        conversation_id,
        node_id: str_field(&event.payload, "node_id"),
        generation_id: str_field(&event.payload, "generation_id"),
        operation_id,
        receipt_id: str_field(&event.payload, "receipt_id"),
    })
}

fn str_field(map: &std::collections::HashMap<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::Utc;
    use memstation_domain::personal_workspace_id;
    use memstation_store::InMemoryStore;
    use serde_json::json;

    use super::*;
    use crate::queue::{InMemoryQueue, QueueBackend};
    use crate::tasks::{EVENT_CONVERSATION_FINALIZED, TYPE_SUMMARY_GENERATE};

    struct ObsoleteOrAllowAuthority {
        obsolete_conv: String,
    }

    #[async_trait]
    impl MemoryTaskAuthority for ObsoleteOrAllowAuthority {
        async fn validate_task(&self, scope: &MemoryTaskScope) -> DomainResult<()> {
            if scope.conversation_id == self.obsolete_conv {
                return Err(DomainError::MemoryTaskObsolete);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn outbox_relay_flushes_valid_skips_obsolete_and_rejects_mismatched_user() {
        let store = Arc::new(InMemoryStore::new());
        let queue = Arc::new(InMemoryQueue::new());
        let now = Utc::now();

        // 1. Valid event.
        store
            .enqueue(OutboxEvent {
                id: "ev-valid".into(),
                user_id: "u1".into(),
                event_type: EVENT_CONVERSATION_FINALIZED.into(),
                aggregate_type: "conversation".into(),
                aggregate_id: "conv-ok".into(),
                payload: HashMap::from([
                    ("user_id".into(), json!("u1")),
                    ("workspace_id".into(), json!(personal_workspace_id("u1"))),
                    ("conversation_id".into(), json!("conv-ok")),
                ]),
                status: "pending".into(),
                available_at: now,
                processed_at: None,
                retry_count: 0,
                created_at: now,
            })
            .await
            .unwrap();

        // 2. Obsolete event (must be marked processed so it does not starve outbox).
        store
            .enqueue(OutboxEvent {
                id: "ev-obsolete".into(),
                user_id: "u1".into(),
                event_type: EVENT_CONVERSATION_FINALIZED.into(),
                aggregate_type: "conversation".into(),
                aggregate_id: "conv-deleted".into(),
                payload: HashMap::from([
                    ("user_id".into(), json!("u1")),
                    ("conversation_id".into(), json!("conv-deleted")),
                ]),
                status: "pending".into(),
                available_at: now,
                processed_at: None,
                retry_count: 0,
                created_at: now,
            })
            .await
            .unwrap();

        // 3. Mismatched user ownership event (must be rejected & deferred, NOT published).
        store
            .enqueue(OutboxEvent {
                id: "ev-spoof".into(),
                user_id: "u1".into(),
                event_type: EVENT_CONVERSATION_FINALIZED.into(),
                aggregate_type: "conversation".into(),
                aggregate_id: "conv-spoof".into(),
                payload: HashMap::from([
                    ("user_id".into(), json!("u2")),
                    ("conversation_id".into(), json!("conv-spoof")),
                ]),
                status: "pending".into(),
                available_at: now,
                processed_at: None,
                retry_count: 0,
                created_at: now,
            })
            .await
            .unwrap();

        let relay = OutboxRelay::new(
            Arc::clone(&store) as Arc<dyn OutboxRepository>,
            Arc::clone(&queue) as Arc<dyn TaskPublisher>,
        )
        .with_authority(Arc::new(ObsoleteOrAllowAuthority {
            obsolete_conv: "conv-deleted".into(),
        }));

        let report = relay.flush().await.unwrap();
        assert_eq!(report.published, 1);
        assert_eq!(report.skipped_obsolete, 1);
        assert_eq!(report.failed, 1);

        // Only the valid event landed on the queue.
        let job = queue.dequeue_next(&[]).await.unwrap().unwrap();
        assert_eq!(job.task_type, TYPE_SUMMARY_GENERATE);
        assert_eq!(
            job.payload.get("conversation_id").and_then(Value::as_str),
            Some("conv-ok")
        );
        assert!(queue.dequeue_next(&[]).await.unwrap().is_none());

        // No immediately due events remain (valid + obsolete are processed, spoof is deferred).
        let remaining = store.pending(Utc::now(), 50).await.unwrap();
        assert!(remaining.is_empty());
    }
}
