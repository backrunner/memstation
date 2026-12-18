//! Independent event ingestion service with strict batch validation, idempotency,
//! media blob authorization checks, conversation window management, and recall watermarks.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::DateTime;
use memstation_domain::{
    AccessContext, CAPABILITY_EVENTS_WRITE, CAPABILITY_FILES_READ, CAPABILITY_SOURCES_READ,
    ContentBlockType, ConversationWindow, DomainError, DomainResult, IngestBatch, IngestionReceipt,
    MemoryJob, SourceRecord, SourceRef, StreamWatermark, WindowInput,
};
use memstation_store::{IngestionRepository, MediaRepository, Observer};

use crate::ports::RecallWatermarkReader;

impl crate::Services {
    pub async fn finalize_window(
        &self,
        access: &AccessContext,
        window_id: &str,
        expected_revision: i64,
    ) -> DomainResult<()> {
        if expected_revision < 1 {
            return Err(DomainError::Validation(
                "positive expected_revision required".into(),
            ));
        }
        let window = self.ingestion.get_window(access, window_id).await?;
        if window.revision != expected_revision || window.status == "invalidated" {
            return Err(DomainError::AccessConflict);
        }
        self.conversations
            .request_finalization(memstation_store::ConversationFinalizeInput {
                user_id: access.user_id.clone(),
                workspace_id: window.workspace_id,
                conversation_id: window.id,
                finalize_status: "ended".into(),
                reason: "explicit".into(),
                expected_revision: Some(expected_revision),
                ..Default::default()
            })
            .await?;
        Ok(())
    }
}

/// Validates and persists external source event streams, windows, jobs, and stream watermarks.
pub struct IngestionService {
    repo: Arc<dyn IngestionRepository>,
    media: Option<Arc<dyn MediaRepository>>,
    window_bytes: usize,
}

impl IngestionService {
    pub fn new(
        repo: Arc<dyn IngestionRepository>,
        media: Option<Arc<dyn MediaRepository>>,
        window_bytes: i32,
    ) -> Self {
        Self {
            repo,
            media,
            window_bytes: if window_bytes <= 0 {
                8192
            } else {
                window_bytes as usize
            },
        }
    }

    fn observer<'a>(
        &self,
        access: &'a AccessContext,
        workspace: &str,
        partition: &str,
    ) -> DomainResult<Observer<'a>> {
        if !access.allows(CAPABILITY_EVENTS_WRITE)
            || access.user_id.is_empty()
            || access.agent_id.is_empty()
            || workspace != access.workspace_id
            || partition != access.partition_id
        {
            return Err(DomainError::AccessDenied);
        }
        Ok(Observer {
            user_id: &access.user_id,
            agent_id: &access.agent_id,
            window_bytes: self.window_bytes,
        })
    }

    /// Validates and idempotently ingests a batch of external source events.
    pub async fn observe(
        &self,
        access: &AccessContext,
        idempotency_key: &str,
        batch: IngestBatch,
    ) -> DomainResult<IngestionReceipt> {
        let observer = self.observer(access, &batch.workspace_id, &batch.partition_id)?;

        validate_batch(&batch, idempotency_key)?;

        // Verify any referenced media blobs exist, are not deleted, and caller holds files.read.
        for event in &batch.events {
            for part in &event.parts {
                if let Some(ref media) = part.media
                    && !media.blob_id.trim().is_empty()
                {
                    if !access.allows(CAPABILITY_FILES_READ) {
                        return Err(DomainError::AccessDenied);
                    }
                    let repo = self.media.as_ref().ok_or(DomainError::AccessDenied)?;
                    let blob = repo
                        .get_blob_meta(&access.user_id, &batch.workspace_id, &media.blob_id)
                        .await?
                        .ok_or(DomainError::AccessDenied)?;
                    if blob.deleted_at.is_some() {
                        return Err(DomainError::AccessDenied);
                    }
                }
            }
        }

        self.repo
            .ingest_batch(observer, idempotency_key, batch)
            .await
    }

    pub async fn get_receipt(
        &self,
        access: &AccessContext,
        receipt_id: &str,
    ) -> DomainResult<IngestionReceipt> {
        if !access.allows(CAPABILITY_EVENTS_WRITE) {
            return Err(DomainError::AccessDenied);
        }
        validate_read_scope(access)?;
        self.repo
            .get_receipt(access, receipt_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("receipt not found: {receipt_id}")))
    }

    pub async fn get_window(
        &self,
        access: &AccessContext,
        window_id: &str,
    ) -> DomainResult<ConversationWindow> {
        let observer = self.observer(access, &access.workspace_id, &access.partition_id)?;
        let win = self
            .repo
            .observed_window(observer, &access.workspace_id, window_id)
            .await?;
        if win.partition_id != access.partition_id {
            return Err(DomainError::AccessNotFound);
        }
        Ok(win)
    }

    pub async fn list_receipts(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<IngestionReceipt>> {
        if !access.allows(CAPABILITY_EVENTS_WRITE) {
            return Err(DomainError::AccessDenied);
        }
        validate_read_scope(access)?;
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo.list_receipts(access, limit).await
    }

    pub async fn open_window(
        &self,
        access: &AccessContext,
        input: WindowInput,
    ) -> DomainResult<ConversationWindow> {
        let observer = self.observer(access, &input.workspace_id, &input.partition_id)?;
        if !valid_id(&input.workspace_id)
            || !valid_id(&input.integration_id)
            || !valid_id(&input.external_space_id)
            || input.thread_id.len() > 256
        {
            return Err(DomainError::Validation(
                "invalid conversation window input".into(),
            ));
        }
        self.repo.open_or_get_window(observer, input).await
    }

    pub async fn get_source(
        &self,
        access: &AccessContext,
        source_id: &str,
    ) -> DomainResult<SourceRecord> {
        if !access.allows(CAPABILITY_SOURCES_READ) {
            return Err(DomainError::AccessDenied);
        }
        validate_read_scope(access)?;
        self.repo
            .get_source_record(access, source_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("source not found: {source_id}")))
    }

    pub async fn list_sources(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<SourceRecord>> {
        if !access.allows(CAPABILITY_SOURCES_READ) {
            return Err(DomainError::AccessDenied);
        }
        validate_read_scope(access)?;
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo.list_source_records(access, limit).await
    }

    pub async fn upsert_job(&self, job: MemoryJob) -> DomainResult<MemoryJob> {
        self.repo.upsert_memory_job(job).await
    }

    pub async fn list_jobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryJob>> {
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo
            .list_memory_jobs(user_id, workspace_id, status, limit)
            .await
    }
}

#[async_trait]
impl RecallWatermarkReader for IngestionService {
    async fn watermarks(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<(Vec<StreamWatermark>, bool)> {
        let items = self
            .repo
            .list_stream_watermarks(user_id, workspace_id)
            .await?;
        Ok((items, false))
    }
}

/// Validates an [`IngestBatch`] and its idempotency key according to MemStation's strict
/// source-event contract.
pub fn validate_batch(batch: &IngestBatch, idempotency_key: &str) -> DomainResult<()> {
    if batch.events.is_empty()
        || batch.events.len() > 100
        || !valid_id(idempotency_key)
        || !valid_id(&batch.workspace_id)
        || !valid_id(&batch.integration_id)
        || !valid_id(&batch.external_space_id)
        || batch.thread_id.len() > 256
    {
        return Err(DomainError::Validation("invalid source event batch".into()));
    }

    let mut total_bytes = 0usize;
    for event in &batch.events {
        if !valid_id(&event.event_id)
            || !valid_id(&event.source_message_id)
            || event.source_revision < 1
            || DateTime::parse_from_rfc3339(event.occurred_at.trim()).is_err()
        {
            return Err(DomainError::Validation(
                "invalid source event header".into(),
            ));
        }
        match event.event_type.as_str() {
            "message.deleted" => {
                if !event.parts.is_empty() {
                    return Err(DomainError::Validation(
                        "message.deleted event must not include parts".into(),
                    ));
                }
                continue;
            }
            "message.created" | "message.edited" => {}
            _ => {
                return Err(DomainError::Validation(format!(
                    "unsupported event type: {}",
                    event.event_type
                )));
            }
        }

        if event.parts.is_empty() || event.parts.len() > 64 {
            return Err(DomainError::Validation(
                "source event requires 1..=64 parts".into(),
            ));
        }

        if let Some(ref speaker) = event.speaker {
            match speaker.kind.as_str() {
                "human" => {
                    if !valid_id(&speaker.external_id) {
                        return Err(DomainError::Validation(
                            "human speaker requires external_id".into(),
                        ));
                    }
                }
                "bot" => {
                    if !valid_id(&speaker.external_id)
                        || event.delivery_status != "confirmed"
                        || !valid_id(&event.delivery_receipt)
                    {
                        return Err(DomainError::Validation(
                            "bot speaker requires confirmed delivery_status and delivery_receipt"
                                .into(),
                        ));
                    }
                }
                "unknown" => {
                    if !speaker.external_id.is_empty() || !speaker.actor_id.is_empty() {
                        return Err(DomainError::Validation(
                            "unknown speaker must not specify external_id or actor_id".into(),
                        ));
                    }
                }
                _ => {
                    return Err(DomainError::Validation(format!(
                        "invalid speaker kind: {}",
                        speaker.kind
                    )));
                }
            }
        }

        for part in &event.parts {
            if part.part_type != "media" && part.media.is_some() {
                return Err(DomainError::Validation(
                    "only media parts may attach media blocks".into(),
                ));
            }
            if part.text.len() > 65_536 {
                return Err(DomainError::Validation(
                    "source part text exceeds 64 KiB".into(),
                ));
            }
            total_bytes += part.text.len();

            match part.part_type.as_str() {
                "media" => {
                    let media = part.media.as_ref().ok_or_else(|| {
                        DomainError::Validation("media part requires media payload".into())
                    })?;
                    if !matches!(
                        media.block_type,
                        ContentBlockType::Image
                            | ContentBlockType::Audio
                            | ContentBlockType::Video
                            | ContentBlockType::File
                    ) {
                        return Err(DomainError::Validation(
                            "invalid media block type in source part".into(),
                        ));
                    }
                    if media.blob_id.is_empty()
                        && media.source_url.is_empty()
                        && media.provider_file_id.is_empty()
                    {
                        return Err(DomainError::Validation(
                            "media part requires blob_id, source_url, or provider_file_id".into(),
                        ));
                    }
                    if let Ok(encoded) = serde_json::to_vec(media) {
                        total_bytes += encoded.len();
                    }
                }
                "text" | "quote" => {}
                "mention" => {
                    let has_external = part.author.as_ref().is_some_and(|a| {
                        valid_id(&a.external_id) && matches!(a.kind.as_str(), "human" | "bot")
                    });
                    if !valid_id(&part.actor_id) && !has_external {
                        return Err(DomainError::Validation(
                            "mention part requires actor_id or external human/bot author".into(),
                        ));
                    }
                }
                other => {
                    return Err(DomainError::Validation(format!(
                        "unsupported source part type: {other}"
                    )));
                }
            }

            if let Some(ref source_ref) = part.source {
                validate_source_ref(&batch.workspace_id, source_ref)?;
            }
        }

        if let Some(ref reply_to) = event.reply_to {
            validate_source_ref(&batch.workspace_id, reply_to)?;
        }
    }

    if total_bytes > (1 << 20) {
        return Err(DomainError::Validation(
            "source event batch exceeds 1 MiB total budget".into(),
        ));
    }
    Ok(())
}

fn validate_source_ref(workspace_id: &str, r: &SourceRef) -> DomainResult<()> {
    if r.workspace_id != workspace_id
        || !valid_id(&r.message_id)
        || r.revision < 1
        || r.part_index < 0
    {
        return Err(DomainError::Validation("invalid source reference".into()));
    }
    if let Some(ref span) = r.span
        && (span.start < 0 || span.end <= span.start)
    {
        return Err(DomainError::Validation("invalid source span".into()));
    }
    Ok(())
}

fn validate_read_scope(access: &AccessContext) -> DomainResult<()> {
    if access.user_id.is_empty()
        || access.workspace_id.is_empty()
        || (!access.is_admin && access.agent_id.is_empty())
    {
        return Err(DomainError::AccessDenied);
    }
    Ok(())
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.contains('\0')
}
