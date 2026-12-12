//! Periodic scheduler coordinating outbox relay flushing, timed-out conversation finalization,
//! queue retry promotion, and periodic deletion-journal verification until graceful shutdown.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use memstation_domain::DomainResult;
use memstation_service::ConversationService;
use parking_lot::RwLock;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::queue::QueueBackend;
use crate::recovery::{
    DeletionRecoveryDeps, DeletionRecoveryReport, verify_and_replay_deletion_journal,
};
use crate::relay::{OutboxRelay, RelayFlushReport};

/// Cadence and timeout parameters for [`Scheduler`].
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub relay_interval: Duration,
    pub retry_poll_interval: Duration,
    pub timeout_scan_interval: Duration,
    pub journal_verify_interval: Duration,
    pub conversation_timeout: Duration,
    pub timeout_scan_batch_size: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            relay_interval: Duration::from_secs(2),
            retry_poll_interval: Duration::from_secs(1),
            timeout_scan_interval: Duration::from_secs(60),
            journal_verify_interval: Duration::from_secs(60),
            conversation_timeout: Duration::from_secs(30 * 60),
            timeout_scan_batch_size: 100,
        }
    }
}

/// Runs MemStation's periodic maintenance loops on bounded intervals until shutdown.
pub struct Scheduler {
    relay: Option<Arc<OutboxRelay>>,
    conversations: Option<Arc<ConversationService>>,
    queue: Option<Arc<dyn QueueBackend>>,
    recovery: Option<DeletionRecoveryDeps>,
    config: SchedulerConfig,
    conversation_timeout: RwLock<Duration>,
}

impl Scheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        let timeout = config.conversation_timeout;
        Self {
            relay: None,
            conversations: None,
            queue: None,
            recovery: None,
            config,
            conversation_timeout: RwLock::new(timeout),
        }
    }

    pub fn with_relay(mut self, relay: Arc<OutboxRelay>) -> Self {
        self.relay = Some(relay);
        self
    }

    pub fn with_conversations(mut self, conversations: Arc<ConversationService>) -> Self {
        self.conversations = Some(conversations);
        self
    }

    pub fn with_queue(mut self, queue: Arc<dyn QueueBackend>) -> Self {
        self.queue = Some(queue);
        self
    }

    pub fn with_deletion_recovery(mut self, deps: DeletionRecoveryDeps) -> Self {
        self.recovery = Some(deps);
        self
    }

    /// Live-updates the conversation inactivity timeout window (wired to `SystemConfigHooks`).
    pub fn update_conversation_timeout(&self, timeout: Duration) {
        *self.conversation_timeout.write() = timeout;
    }

    pub fn conversation_timeout(&self) -> Duration {
        *self.conversation_timeout.read()
    }

    /// Runs a single outbox relay flush cycle.
    pub async fn tick_relay(&self) -> DomainResult<RelayFlushReport> {
        match &self.relay {
            Some(relay) => relay.flush().await,
            None => Ok(RelayFlushReport::default()),
        }
    }

    /// Promotes any due retry/scheduled jobs back into pending queues.
    pub async fn tick_retries(&self) -> DomainResult<usize> {
        match &self.queue {
            Some(queue) => queue.move_due_retries(Utc::now()).await,
            None => Ok(0),
        }
    }

    /// Finalizes conversations that have been idle longer than `conversation_timeout`.
    pub async fn tick_timeouts(&self) -> DomainResult<usize> {
        let Some(conversations) = &self.conversations else {
            return Ok(0);
        };
        let timeout = self.conversation_timeout();
        if timeout.is_zero() {
            return Ok(0);
        }
        let delta =
            chrono::Duration::from_std(timeout).unwrap_or_else(|_| chrono::Duration::minutes(30));
        let cutoff = Utc::now() - delta;
        conversations
            .finalize_timed_out(cutoff, self.config.timeout_scan_batch_size)
            .await
    }

    /// Verifies and replays the independent HMAC-chained deletion journal.
    pub async fn tick_journal_recovery(&self) -> DomainResult<Option<DeletionRecoveryReport>> {
        match &self.recovery {
            Some(deps) => verify_and_replay_deletion_journal(deps).await.map(Some),
            None => Ok(None),
        }
    }

    /// Runs all scheduled maintenance loops until `*shutdown.borrow()` becomes `true`.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> DomainResult<()> {
        let mut relay_ticker = make_interval(self.config.relay_interval);
        let mut retry_ticker = make_interval(self.config.retry_poll_interval);
        let mut timeout_ticker = make_interval(self.config.timeout_scan_interval);
        let mut journal_ticker = make_interval(self.config.journal_verify_interval);

        // Consume immediate first ticks so startup loops wait one cadence (callers can invoke
        // tick_* explicitly on boot when immediate startup verification is desired).
        relay_ticker.tick().await;
        retry_ticker.tick().await;
        timeout_ticker.tick().await;
        journal_ticker.tick().await;

        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = relay_ticker.tick() => {
                    if let Err(err) = self.tick_relay().await {
                        tracing::error!(error = %err, "scheduled outbox relay flush failed");
                    }
                }
                _ = retry_ticker.tick() => {
                    if let Err(err) = self.tick_retries().await {
                        tracing::error!(error = %err, "scheduled queue retry promotion failed");
                    }
                }
                _ = timeout_ticker.tick() => {
                    if let Err(err) = self.tick_timeouts().await {
                        tracing::error!(error = %err, "scheduled conversation timeout scan failed");
                    }
                }
                _ = journal_ticker.tick() => {
                    if let Err(err) = self.tick_journal_recovery().await {
                        tracing::error!(error = %err, "scheduled deletion journal verification failed");
                    }
                }
            }
        }
        Ok(())
    }
}

fn make_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period.max(Duration::from_millis(10)));
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use memstation_domain::{
        ConversationRecord, MessageRole, UnifiedMessage, personal_workspace_id,
    };
    use memstation_service::TaskPublisher;
    use memstation_store::{ConversationRepository, InMemoryStore, OutboxRepository};

    use super::*;
    use crate::queue::InMemoryQueue;

    #[tokio::test]
    async fn scheduler_stops_on_closed_shutdown_channel() {
        let (tx, rx) = watch::channel(false);
        drop(tx);
        let scheduler = Scheduler::new(SchedulerConfig::default());
        tokio::time::timeout(Duration::from_secs(1), scheduler.run(rx))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn scheduler_finalizes_timed_out_flushes_outbox_and_shuts_down_cleanly() {
        let store = Arc::new(InMemoryStore::new());
        let queue = Arc::new(InMemoryQueue::new());
        let ws = personal_workspace_id("u1");

        // Persist an active conversation with an old updated_at timestamp.
        let old = Utc::now() - chrono::Duration::hours(2);
        store
            .persist_exchange(ConversationRecord {
                conversation_id: "conv-stale".into(),
                user_id: "u1".into(),
                workspace_id: ws,
                finalize_status: "active".into(),
                summary_status: "pending".into(),
                analysis_status: "pending".into(),
                messages: vec![UnifiedMessage {
                    role: MessageRole::User,
                    text: "hello world".into(),
                    ..Default::default()
                }],
                created_at: old,
                updated_at: old,
                ..Default::default()
            })
            .await
            .unwrap();

        let conv_svc = Arc::new(ConversationService::new(
            Arc::clone(&store) as Arc<dyn ConversationRepository>,
            100,
            100_000,
        ));
        let relay = Arc::new(OutboxRelay::new(
            Arc::clone(&store) as Arc<dyn OutboxRepository>,
            Arc::clone(&queue) as Arc<dyn TaskPublisher>,
        ));

        let scheduler = Scheduler::new(SchedulerConfig {
            relay_interval: Duration::from_millis(20),
            retry_poll_interval: Duration::from_millis(20),
            timeout_scan_interval: Duration::from_millis(20),
            journal_verify_interval: Duration::from_millis(50),
            conversation_timeout: Duration::from_millis(10),
            timeout_scan_batch_size: 50,
        })
        .with_relay(relay)
        .with_conversations(conv_svc)
        .with_queue(Arc::clone(&queue) as Arc<dyn QueueBackend>);

        tokio::time::sleep(Duration::from_millis(25)).await;
        let finalized = scheduler.tick_timeouts().await.unwrap();
        assert_eq!(finalized, 1);

        let report = scheduler.tick_relay().await.unwrap();
        assert_eq!(report.published, 1);

        // Verify background loop exits cleanly on shutdown signal.
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move { scheduler.run(rx).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = tx.send(true);
        handle.await.unwrap().unwrap();
    }
}
