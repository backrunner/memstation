//! Memory generation, source snapshot capture, and zero-downtime rebuild lifecycle service.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use memstation_domain::{
    ConversationRecord, DomainError, DomainResult, MemoryGeneration, TASK_TYPE_GENERATION_REBUILD,
    TaskMessage, personal_workspace_id,
};
use memstation_store::{
    MemoryGenerationCarry, MemoryGenerationRepository, MemoryGenerationSource, MemorySourceSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::TaskPublisher;

/// Input for initiating a new memory generation rebuild (full workspace or single conversation).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateRebuildInput {
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub embedding_model: String,
    #[serde(default)]
    pub structure_version: i32,
    #[serde(default)]
    pub embedding_version: i32,
    #[serde(default = "default_true")]
    pub activate_on_success: bool,
}

fn default_true() -> bool {
    true
}

/// Manages memory generations, source snapshots, and atomic generation activation.
pub struct MemoryGenerationService {
    repo: Arc<dyn MemoryGenerationRepository>,
    default_embedding_model: String,
    publisher: Option<Arc<dyn TaskPublisher>>,
}

impl MemoryGenerationService {
    pub fn new(
        repo: Arc<dyn MemoryGenerationRepository>,
        default_embedding_model: impl Into<String>,
        publisher: Option<Arc<dyn TaskPublisher>>,
    ) -> Self {
        Self {
            repo,
            default_embedding_model: default_embedding_model.into().trim().to_string(),
            publisher,
        }
    }

    /// Deterministic initial generation identifier for a workspace scope.
    pub fn current_generation_id(workspace_id: &str) -> String {
        let ws = workspace_id.trim();
        if ws.is_empty() {
            "gen-default".into()
        } else {
            format!("gen-{ws}-v1")
        }
    }

    pub async fn ensure_active(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .ensure_active_generation(user_id, &ws, &self.default_embedding_model)
            .await
    }

    /// Resolves an explicit generation ID or falls back to the active generation for `(user_id, workspace_id)`.
    pub async fn resolve_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = effective_ws(user_id, workspace_id);
        let gen_id = generation_id.trim();
        if !gen_id.is_empty() {
            return self
                .repo
                .get_generation(user_id, &ws, gen_id)
                .await?
                .ok_or_else(|| DomainError::NotFound(format!("generation not found: {gen_id}")));
        }
        self.ensure_active(user_id, &ws).await
    }

    pub async fn get_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .get_generation(user_id, &ws, generation_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("generation not found: {generation_id}")))
    }

    pub async fn list_generations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryGeneration>> {
        let ws = effective_ws(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo.list_generations(user_id, &ws, limit).await
    }

    /// Creates a new pending rebuild generation, registers any target conversation snapshot
    /// sources, and enqueues a `memory.generation.rebuild` background task when a publisher is attached.
    pub async fn create_rebuild(
        &self,
        input: CreateRebuildInput,
    ) -> DomainResult<(MemoryGeneration, Vec<MemoryGenerationSource>)> {
        if input.user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        let ws = effective_ws(&input.user_id, &input.workspace_id);
        let scope = if input.scope.trim().is_empty() {
            if input.conversation_id.trim().is_empty() {
                "workspace"
            } else {
                "conversation"
            }
        } else {
            input.scope.trim()
        };
        if !matches!(scope, "workspace" | "conversation") {
            return Err(DomainError::Validation(format!(
                "invalid rebuild scope: {scope}"
            )));
        }
        if scope == "conversation" && input.conversation_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "conversation_id is required for conversation rebuild".into(),
            ));
        }

        let existing = self.repo.list_generations(&input.user_id, &ws, 100).await?;
        let next_embed_ver = if input.embedding_version > 0 {
            input.embedding_version
        } else {
            existing
                .iter()
                .map(|g| g.embedding_version)
                .max()
                .unwrap_or(0)
                + 1
        };
        let structure_version = if input.structure_version > 0 {
            input.structure_version
        } else {
            1
        };
        let embedding_model = if !input.embedding_model.trim().is_empty() {
            input.embedding_model.trim().to_string()
        } else {
            self.default_embedding_model.clone()
        };

        let now = Utc::now();
        let generation_id = format!("gen-{}", Uuid::new_v4());
        let mut sources = Vec::new();

        if scope == "conversation"
            && let Some(snap) = self
                .repo
                .get_latest_source_snapshot(&input.user_id, &ws, input.conversation_id.trim())
                .await?
        {
            sources.push(MemoryGenerationSource {
                id: Uuid::new_v4().to_string(),
                generation_id: generation_id.clone(),
                user_id: input.user_id.clone(),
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
            });
        }

        let generation = MemoryGeneration {
            generation_id: generation_id.clone(),
            user_id: input.user_id.clone(),
            workspace_id: ws.clone(),
            status: "building".into(),
            scope: scope.to_string(),
            conversation_id: input.conversation_id.trim().to_string(),
            is_active: false,
            structure_version,
            embedding_version: next_embed_ver,
            embedding_model,
            activate_on_success: input.activate_on_success,
            source_count: sources.len() as i32,
            processed_count: 0,
            embedding_count: 0,
            failure_count: 0,
            last_error: String::new(),
            metadata: HashMap::new(),
            created_at: now,
            updated_at: now,
            activated_at: None,
        };

        let created = self.repo.create_generation(generation).await?;
        let mut stored_sources = Vec::with_capacity(sources.len());
        for src in sources {
            stored_sources.push(self.repo.put_generation_source(src).await?);
        }

        if let Some(publisher) = &self.publisher {
            let mut payload = HashMap::new();
            payload.insert("user_id".into(), Value::String(created.user_id.clone()));
            payload.insert(
                "workspace_id".into(),
                Value::String(created.workspace_id.clone()),
            );
            payload.insert(
                "generation_id".into(),
                Value::String(created.generation_id.clone()),
            );
            payload.insert("scope".into(), Value::String(created.scope.clone()));
            if !created.conversation_id.is_empty() {
                payload.insert(
                    "conversation_id".into(),
                    Value::String(created.conversation_id.clone()),
                );
            }
            let task = TaskMessage {
                task_type: TASK_TYPE_GENERATION_REBUILD.into(),
                queue: "default".into(),
                unique_key: format!("rebuild:{}:{}", created.workspace_id, created.generation_id),
                payload,
            };
            publisher.publish(task).await?;
        }

        Ok((created, stored_sources))
    }

    pub async fn activate_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = effective_ws(user_id, workspace_id);
        let generation = self
            .repo
            .get_generation(user_id, &ws, generation_id)
            .await?
            .ok_or_else(|| {
                DomainError::NotFound(format!("generation not found: {generation_id}"))
            })?;
        if generation.status == "failed" {
            return Err(DomainError::Conflict(
                "cannot activate a failed generation".into(),
            ));
        }
        self.repo
            .activate_generation(user_id, &ws, generation_id)
            .await
    }

    pub async fn update_generation(
        &self,
        generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration> {
        self.repo.update_generation(generation).await
    }

    /// Captures an immutable source snapshot for a conversation. Returns `(snapshot, created_new)`.
    pub async fn capture_source_snapshot(
        &self,
        conversation: &ConversationRecord,
    ) -> DomainResult<(MemorySourceSnapshot, bool)> {
        let ws = effective_ws(&conversation.user_id, &conversation.workspace_id);
        let source_hash = compute_conversation_source_hash(conversation);

        if let Some(existing) = self
            .repo
            .get_latest_source_snapshot(&conversation.user_id, &ws, &conversation.conversation_id)
            .await?
            && existing.source_hash == source_hash
        {
            return Ok((existing, false));
        }

        let prev_version = self
            .repo
            .get_latest_source_snapshot(&conversation.user_id, &ws, &conversation.conversation_id)
            .await?
            .map(|s| s.snapshot_version)
            .unwrap_or(0);

        let now = Utc::now();
        let mut metadata = conversation.metadata.clone();
        metadata.insert(
            "captured_from_conversation".into(),
            Value::String(conversation.conversation_id.clone()),
        );
        metadata.insert("captured_at".into(), Value::String(now.to_rfc3339()));

        let snap = MemorySourceSnapshot {
            snapshot_id: format!("snap-{}", Uuid::new_v4()),
            user_id: conversation.user_id.clone(),
            workspace_id: ws,
            partition_id: String::new(),
            conversation_id: conversation.conversation_id.clone(),
            snapshot_version: prev_version + 1,
            source_hash,
            request_format: conversation.request_format.clone(),
            upstream_provider: conversation.provider.clone(),
            mode: conversation.mode.clone(),
            finalize_status: conversation.finalize_status.clone(),
            content_status: "active".into(),
            metadata,
            usage: conversation.usage.clone(),
            message_count: conversation.messages.len() as i32,
            message_parts: Vec::new(),
            part_artifacts: Vec::new(),
            messages: conversation.messages.clone(),
            created_at: now,
            updated_at: now,
        };
        let saved = self.repo.put_source_snapshot(snap).await?;
        Ok((saved, true))
    }

    pub async fn get_latest_source_snapshot(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Option<MemorySourceSnapshot>> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .get_latest_source_snapshot(user_id, &ws, conversation_id)
            .await
    }

    pub async fn put_generation_source(
        &self,
        source: MemoryGenerationSource,
    ) -> DomainResult<MemoryGenerationSource> {
        self.repo.put_generation_source(source).await
    }

    pub async fn list_generation_sources(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationSource>> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .list_generation_sources(user_id, &ws, generation_id)
            .await
    }

    pub async fn put_generation_carry(
        &self,
        carry: MemoryGenerationCarry,
    ) -> DomainResult<MemoryGenerationCarry> {
        self.repo.put_generation_carry(carry).await
    }

    pub async fn list_generation_carries(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationCarry>> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .list_generation_carries(user_id, &ws, generation_id)
            .await
    }
}

fn effective_ws(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id.trim())
    } else {
        String::new()
    }
}

fn compute_conversation_source_hash(conv: &ConversationRecord) -> String {
    let payload = json!({
        "request_format": conv.request_format.as_str(),
        "provider": conv.provider.as_str(),
        "mode": conv.mode.as_str(),
        "messages": conv.messages,
    });
    let raw = serde_json::to_vec(&payload).unwrap_or_default();
    hex::encode(Sha256::digest(&raw))
}
