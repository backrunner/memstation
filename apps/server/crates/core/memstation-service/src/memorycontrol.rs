//! Admin memory control plane: overview of actors, sources, receipts, jobs, and operations,
//! plus dead-letter / failed job replay.

use std::collections::HashMap;
use std::sync::Arc;

use memstation_domain::{
    AccessContext, DomainError, DomainResult, MemoryControlOverview, TaskMessage,
};
use memstation_store::{IngestionRepository, LifecycleRepository};
use serde_json::Value;

use crate::ports::TaskPublisher;

/// Admin control plane service for inspecting memory ingestion & replaying jobs.
pub struct MemoryControlService {
    lifecycle: Arc<dyn LifecycleRepository>,
    ingestion: Arc<dyn IngestionRepository>,
    publisher: Option<Arc<dyn TaskPublisher>>,
}

impl MemoryControlService {
    pub fn new(
        lifecycle: Arc<dyn LifecycleRepository>,
        ingestion: Arc<dyn IngestionRepository>,
        publisher: Option<Arc<dyn TaskPublisher>>,
    ) -> Self {
        Self {
            lifecycle,
            ingestion,
            publisher,
        }
    }

    pub async fn overview(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<MemoryControlOverview> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        let limit = if limit == 0 || limit > 100 { 50 } else { limit };
        let ws = access.effective_workspace();
        self.lifecycle
            .control_overview(&access.user_id, &ws, limit)
            .await
    }

    pub async fn replay_job(&self, access: &AccessContext, job_id: &str) -> DomainResult<()> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        let publisher = self.publisher.as_ref().ok_or(DomainError::AccessDenied)?;
        let ws = access.effective_workspace();
        let jobs = self
            .ingestion
            .list_memory_jobs(&access.user_id, &ws, None, 500)
            .await?;
        let mut job = jobs
            .into_iter()
            .find(|j| j.id == job_id)
            .ok_or_else(|| DomainError::NotFound(format!("memory job not found: {job_id}")))?;

        let mut payload = HashMap::new();
        payload.insert("user_id".into(), Value::String(job.user_id.clone()));
        payload.insert(
            "workspace_id".into(),
            Value::String(job.workspace_id.clone()),
        );
        payload.insert(
            "conversation_id".into(),
            Value::String(job.conversation_id.clone()),
        );
        payload.insert(
            "generation_id".into(),
            Value::String(job.generation_id.clone()),
        );
        payload.insert("job_id".into(), Value::String(job.id.clone()));

        publisher
            .publish(TaskMessage {
                task_type: job.task_type.clone(),
                queue: if job.queue.is_empty() {
                    "default".into()
                } else {
                    job.queue.clone()
                },
                unique_key: format!("replay:{}:{}", job.id, job.attempt + 1),
                payload,
            })
            .await?;

        job.status = "queued".into();
        job.attempt += 1;
        job.failure_code.clear();
        self.ingestion.upsert_memory_job(job).await?;
        Ok(())
    }
}
