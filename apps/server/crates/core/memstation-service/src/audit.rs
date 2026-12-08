//! Audit event recording and filtered query service.

use std::sync::Arc;

use chrono::Utc;
use memstation_domain::{AuditEvent, DomainResult};
use memstation_store::AuditRepository;
use uuid::Uuid;

/// Optional filters for listing audit events.
#[derive(Debug, Clone, Default)]
pub struct AuditListOptions {
    pub limit: usize,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
}

/// Persists and queries security/administrative [`AuditEvent`] records.
pub struct AuditService {
    repo: Arc<dyn AuditRepository>,
}

impl AuditService {
    pub fn new(repo: Arc<dyn AuditRepository>) -> Self {
        Self { repo }
    }

    pub async fn record(&self, mut event: AuditEvent) -> DomainResult<()> {
        if event.id.trim().is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.created_at.timestamp() == 0 {
            event.created_at = Utc::now();
        }
        self.repo.append_audit_event(event).await
    }

    pub async fn list(&self, limit: usize) -> DomainResult<Vec<AuditEvent>> {
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.repo.list_audit_events(None, limit).await
    }

    pub async fn list_filtered(&self, opts: AuditListOptions) -> DomainResult<Vec<AuditEvent>> {
        let limit = if opts.limit == 0 {
            100
        } else {
            opts.limit.min(500)
        };
        let fetch_limit = (limit * 4).min(1000);
        let events = self
            .repo
            .list_audit_events(opts.actor_id.as_deref(), fetch_limit)
            .await?;

        let actor_type = opts.actor_type.trim();
        let action = opts.action.trim();
        let target_type = opts.target_type.trim();
        let target_id = opts.target_id.trim();

        let filtered = events
            .into_iter()
            .filter(|ev| {
                (actor_type.is_empty() || ev.actor_type == actor_type)
                    && (action.is_empty() || ev.action == action)
                    && (target_type.is_empty() || ev.target_type == target_type)
                    && (target_id.is_empty() || ev.target_id == target_id)
            })
            .take(limit)
            .collect();
        Ok(filtered)
    }
}
