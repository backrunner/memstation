//! Memory lifecycle service: candidate proposals & admin review, cross-workspace publication
//! & retraction, forget/retract erasure with HMAC-chained `DeletionJournal` durability,
//! export operations, and `MemoryCapabilities` runtime probing.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use memstation_domain::{
    AccessContext, CAPABILITY_CANDIDATES_WRITE, CAPABILITY_EVENTS_WRITE, CAPABILITY_MEMORY_EXPORT,
    CAPABILITY_MEMORY_FORGET, CAPABILITY_MEMORY_READ, CAPABILITY_SOURCES_READ,
    CAPABILITY_SOURCES_RETRACT, CAPABILITY_USAGE_READ, CandidateInput, DomainError, DomainResult,
    ForgetSelector, MemoryCandidate, MemoryCapabilities, MemoryDocument, MemoryOperation,
    MemoryPublication, MemoryRuntime, MemoryType, PublicationInput, TASK_TYPE_LIFECYCLE_EXECUTE,
    TaskMessage,
};
use memstation_store::{
    DeletionIntent, DeletionJournal, LifecycleRepository, MemoryRepository, MemoryTombstone,
    VectorStore,
};
use parking_lot::RwLock;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::TaskPublisher;

const ALLOWED_CANDIDATE_KINDS: &[&str] = &[
    "fact",
    "preference",
    "event",
    "relationship",
    "group_habit",
    "summary",
    "inference",
];

pub type ReadyCheckFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Coordinates memory governance lifecycle operations, durable deletion journals,
/// tombstones, publications, and capability discovery.
pub struct LifecycleService {
    repo: Arc<dyn LifecycleRepository>,
    memories: Arc<dyn MemoryRepository>,
    vectors: Option<Arc<dyn VectorStore>>,
    journal: Option<Arc<dyn DeletionJournal>>,
    publisher: Option<Arc<dyn TaskPublisher>>,
    runtime: RwLock<MemoryRuntime>,
    ready_check: RwLock<Option<ReadyCheckFn>>,
}

impl LifecycleService {
    pub fn new(
        repo: Arc<dyn LifecycleRepository>,
        memories: Arc<dyn MemoryRepository>,
        vectors: Option<Arc<dyn VectorStore>>,
        journal: Option<Arc<dyn DeletionJournal>>,
        publisher: Option<Arc<dyn TaskPublisher>>,
    ) -> Self {
        Self {
            repo,
            memories,
            vectors,
            journal,
            publisher,
            runtime: RwLock::new(MemoryRuntime {
                ai_backend: "direct".into(),
                role_aliases: HashMap::new(),
                usage_authority: "memstation".into(),
                ..Default::default()
            }),
            ready_check: RwLock::new(None),
        }
    }

    pub fn set_runtime(&self, runtime: MemoryRuntime) {
        *self.runtime.write() = runtime;
    }

    pub fn set_ready_check(&self, check: ReadyCheckFn) {
        *self.ready_check.write() = Some(check);
    }

    pub async fn inspect(
        &self,
        access: &AccessContext,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        if !access.allows(CAPABILITY_MEMORY_READ) {
            return Err(DomainError::AccessDenied);
        }
        let doc = self
            .memories
            .get_document(&access.user_id, id, kind)
            .await?;
        let ws = access.effective_workspace();
        if !access.is_admin && !doc.workspace_id.is_empty() && doc.workspace_id != ws {
            return Err(DomainError::AccessNotFound);
        }
        Ok(doc)
    }

    pub async fn propose(
        &self,
        access: &AccessContext,
        input: CandidateInput,
    ) -> DomainResult<MemoryCandidate> {
        if !access.allows(CAPABILITY_CANDIDATES_WRITE) {
            return Err(DomainError::AccessDenied);
        }
        if input.content.trim().is_empty()
            || input.content.len() > 65_536
            || input.subject_actor_ids.len() > 64
            || input.source_refs.len() > 100
            || !ALLOWED_CANDIDATE_KINDS.contains(&input.kind.as_str())
        {
            return Err(DomainError::Validation(
                "invalid memory candidate input".into(),
            ));
        }
        if input.target_node_id.is_empty() != (input.target_revision == 0)
            || input.target_revision < 0
        {
            return Err(DomainError::Validation(
                "target_node_id and positive target_revision must be paired".into(),
            ));
        }

        let origin = if access.is_admin { "human" } else { "tool" };
        let ws = access.effective_workspace();
        self.repo
            .create_candidate(&access.user_id, &ws, &access.agent_id, origin, input)
            .await
    }

    pub async fn list_candidates(
        &self,
        access: &AccessContext,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryCandidate>> {
        if !access.allows(CAPABILITY_CANDIDATES_WRITE) {
            return Err(DomainError::AccessDenied);
        }
        let ws = access.effective_workspace();
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo
            .list_candidates(&access.user_id, &ws, status, limit)
            .await
    }

    /// Approves or rejects a pending candidate (admin-only). When approved, stores the
    /// resulting memory document and links `result_node_id`.
    pub async fn decide(
        &self,
        access: &AccessContext,
        candidate_id: &str,
        expected_revision: i64,
        decision: &str,
    ) -> DomainResult<MemoryCandidate> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        if candidate_id.trim().is_empty()
            || expected_revision < 1
            || !matches!(decision, "approve" | "reject")
        {
            return Err(DomainError::Validation("invalid candidate decision".into()));
        }

        let ws = access.effective_workspace();
        let cand = self
            .repo
            .get_candidate(&access.user_id, &ws, candidate_id)
            .await?
            .ok_or(DomainError::AccessNotFound)?;

        if decision == "reject" {
            return self
                .repo
                .update_candidate_status(
                    &access.user_id,
                    &ws,
                    candidate_id,
                    expected_revision,
                    "rejected",
                    "",
                )
                .await;
        }

        let mem_type = match cand.kind.as_str() {
            "summary" => MemoryType::Summary,
            "event" => MemoryType::Event,
            "inference" => MemoryType::Impression,
            _ => MemoryType::Fact,
        };
        let doc_id = Uuid::new_v4().to_string();
        let node_id = format!("node:{}:{doc_id}", mem_type.as_str());
        let now = Utc::now();
        let doc = MemoryDocument {
            id: doc_id,
            node_id: node_id.clone(),
            user_id: access.user_id.clone(),
            workspace_id: ws.clone(),
            partition_id: cand.partition_id.clone(),
            memory_type: mem_type,
            kind: cand.kind.clone(),
            content: cand.content.clone(),
            subject_actor_ids: cand.subject_actor_ids.clone(),
            source_refs: cand.source_refs.clone(),
            revision: 1,
            status: "active".into(),
            activity_at: Some(now),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        self.memories.store_document(doc).await?;

        self.repo
            .update_candidate_status(
                &access.user_id,
                &ws,
                candidate_id,
                expected_revision,
                "approved",
                &node_id,
            )
            .await
    }

    /// Executes durable memory erasure: records operation, persists HMAC-chained
    /// [`DeletionJournal`] intent BEFORE removing online state, writes tombstones,
    /// cleans online vectors/documents, and publishes async cleanup work.
    pub async fn forget(
        &self,
        access: &AccessContext,
        selector: ForgetSelector,
        idempotency_key: &str,
    ) -> DomainResult<MemoryOperation> {
        if !access.allows(CAPABILITY_MEMORY_FORGET) {
            return Err(DomainError::AccessDenied);
        }
        self.execute_forget(access, selector, idempotency_key).await
    }

    /// Retracts specific ingested source references (subset of forget).
    pub async fn retract(
        &self,
        access: &AccessContext,
        selector: ForgetSelector,
        idempotency_key: &str,
    ) -> DomainResult<MemoryOperation> {
        if !access.allows(CAPABILITY_SOURCES_RETRACT) {
            return Err(DomainError::AccessDenied);
        }
        if selector.source_refs.is_empty()
            || !selector.node_ids.is_empty()
            || !selector.actor_id.is_empty()
            || selector.workspace
        {
            return Err(DomainError::Validation(
                "retract requires non-empty source_refs only".into(),
            ));
        }
        self.execute_forget(access, selector, idempotency_key).await
    }

    async fn execute_forget(
        &self,
        access: &AccessContext,
        selector: ForgetSelector,
        idempotency_key: &str,
    ) -> DomainResult<MemoryOperation> {
        if !valid_key(idempotency_key)
            || selector.source_refs.len() > 1000
            || selector.node_ids.len() > 1000
            || (selector.source_refs.is_empty()
                && selector.node_ids.is_empty()
                && selector.actor_id.is_empty()
                && !selector.workspace)
        {
            return Err(DomainError::Validation("invalid forget selector".into()));
        }

        let ws = access.effective_workspace();
        let cutoff = Utc::now();
        let mut op = self
            .repo
            .create_operation(
                &access.user_id,
                &ws,
                &selector.partition_id,
                &access.agent_id,
                "forget",
                selector.clone(),
            )
            .await?;

        // 1. Append authenticated intent to the independent deletion journal first.
        let mut journal_persisted = false;
        if let Some(journal) = &self.journal {
            let req_hash = hex::encode(Sha256::digest(
                format!("{}:{ws}:{idempotency_key}", access.user_id).as_bytes(),
            ));
            let intent = DeletionIntent {
                request_hash: req_hash,
                operation_id: op.id.clone(),
                user_id: access.user_id.clone(),
                workspace_id: ws.clone(),
                partition_id: selector.partition_id.clone(),
                selector: selector.clone(),
                source_ids: selector
                    .source_refs
                    .iter()
                    .map(|r| r.message_id.clone())
                    .collect(),
                blob_ids: Vec::new(),
                node_ids: selector.node_ids.clone(),
                conversation_ids: Vec::new(),
                cutoff,
            };
            journal.append(intent).await?;
            journal_persisted = true;
        }

        // 2. Write immediate read-blocking tombstones and delete online vectors/documents.
        for node_id in &selector.node_ids {
            self.repo
                .put_tombstone(MemoryTombstone {
                    id: Uuid::new_v4().to_string(),
                    user_id: access.user_id.clone(),
                    workspace_id: ws.clone(),
                    partition_id: selector.partition_id.clone(),
                    operation_id: op.id.clone(),
                    target_type: "node".into(),
                    target_id: node_id.clone(),
                    cutoff,
                    created_at: cutoff,
                    updated_at: cutoff,
                })
                .await?;
            if let Some(vectors) = &self.vectors {
                let _ = vectors
                    .delete_embedding(&access.user_id, &ws, node_id)
                    .await;
            }
        }
        for sref in &selector.source_refs {
            self.repo
                .put_tombstone(MemoryTombstone {
                    id: Uuid::new_v4().to_string(),
                    user_id: access.user_id.clone(),
                    workspace_id: ws.clone(),
                    partition_id: selector.partition_id.clone(),
                    operation_id: op.id.clone(),
                    target_type: "source".into(),
                    target_id: sref.message_id.clone(),
                    cutoff,
                    created_at: cutoff,
                    updated_at: cutoff,
                })
                .await?;
        }
        if !selector.actor_id.is_empty() {
            self.repo
                .put_tombstone(MemoryTombstone {
                    id: Uuid::new_v4().to_string(),
                    user_id: access.user_id.clone(),
                    workspace_id: ws.clone(),
                    partition_id: selector.partition_id.clone(),
                    operation_id: op.id.clone(),
                    target_type: "actor".into(),
                    target_id: selector.actor_id.clone(),
                    cutoff,
                    created_at: cutoff,
                    updated_at: cutoff,
                })
                .await?;
        }

        // Remove matching documents by node_ids if present.
        if !selector.node_ids.is_empty() {
            let docs = self
                .memories
                .list_documents_by_node_ids(&access.user_id, "", &selector.node_ids)
                .await
                .unwrap_or_default();
            for doc in docs {
                let _ = self
                    .memories
                    .delete_document(&access.user_id, &doc.id, doc.memory_type)
                    .await;
            }
        }

        op.read_blocked = true;
        op.online_cleaned = true;
        op.journal_persisted = journal_persisted;
        op.status = "completed".into();
        op.backup_status = if journal_persisted {
            "journal_recorded".into()
        } else {
            "pending".into()
        };
        op.updated_at = Utc::now();
        let updated = self.repo.update_operation(&access.user_id, op).await?;

        if let Some(publisher) = &self.publisher {
            let mut payload = HashMap::new();
            payload.insert("user_id".into(), Value::String(access.user_id.clone()));
            payload.insert("workspace_id".into(), Value::String(ws));
            payload.insert("operation_id".into(), Value::String(updated.id.clone()));
            payload.insert("kind".into(), Value::String("forget".into()));
            let _ = publisher
                .publish(TaskMessage {
                    task_type: TASK_TYPE_LIFECYCLE_EXECUTE.into(),
                    queue: "critical".into(),
                    unique_key: format!("lifecycle:forget:{}", updated.id),
                    payload,
                })
                .await;
        }

        Ok(updated)
    }

    pub async fn get_operation(
        &self,
        access: &AccessContext,
        operation_id: &str,
    ) -> DomainResult<MemoryOperation> {
        let ws = access.effective_workspace();
        let op = self
            .repo
            .get_operation(&access.user_id, &ws, operation_id)
            .await?
            .ok_or(DomainError::AccessNotFound)?;

        let allowed = if op.kind == "forget" {
            access.allows(CAPABILITY_MEMORY_FORGET) || access.allows(CAPABILITY_SOURCES_RETRACT)
        } else {
            access.allows(CAPABILITY_MEMORY_EXPORT)
        };
        if !allowed {
            return Err(DomainError::AccessDenied);
        }
        Ok(op)
    }

    pub async fn list_operations(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<MemoryOperation>> {
        let ws = access.effective_workspace();
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo.list_operations(&access.user_id, &ws, limit).await
    }

    pub async fn export(
        &self,
        access: &AccessContext,
        idempotency_key: &str,
    ) -> DomainResult<MemoryOperation> {
        if !access.allows(CAPABILITY_MEMORY_EXPORT) {
            return Err(DomainError::AccessDenied);
        }
        if !valid_key(idempotency_key) {
            return Err(DomainError::Validation("invalid export key".into()));
        }
        let ws = access.effective_workspace();
        let mut op = self
            .repo
            .create_operation(
                &access.user_id,
                &ws,
                &access.partition_id,
                &access.agent_id,
                "export",
                ForgetSelector::default(),
            )
            .await?;

        let docs = self
            .memories
            .list_documents(&access.user_id, "", &[], 1000)
            .await?;
        let key_memories = self
            .memories
            .list_key_memories(&access.user_id, &ws, 500)
            .await?;

        op.status = "completed".into();
        op.result = Some(json!({
            "workspace_id": ws,
            "documents": docs,
            "key_memories": key_memories,
        }));
        op.updated_at = Utc::now();
        self.repo.update_operation(&access.user_id, op).await
    }

    pub async fn publish(
        &self,
        access: &AccessContext,
        input: PublicationInput,
    ) -> DomainResult<MemoryPublication> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        if input.replaces_publication_id.is_empty() != (input.expected_publication_revision == 0)
            || input.expected_publication_revision < 0
            || input.source_node_id.trim().is_empty()
            || input.source_revision < 1
            || input.target_workspace_id.trim().is_empty()
        {
            return Err(DomainError::Validation("invalid publication input".into()));
        }
        let source_ws = access.effective_workspace();
        let target_node_id = format!("node:pub:{}", Uuid::new_v4());
        self.repo
            .create_publication(&access.user_id, &source_ws, &target_node_id, input)
            .await
    }

    pub async fn list_publications(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<MemoryPublication>> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        let ws = access.effective_workspace();
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        self.repo
            .list_publications(&access.user_id, &ws, limit)
            .await
    }

    pub async fn retract_publication(
        &self,
        access: &AccessContext,
        publication_id: &str,
        operation_id: &str,
    ) -> DomainResult<MemoryPublication> {
        if !access.is_admin {
            return Err(DomainError::AccessDenied);
        }
        self.repo
            .retract_publication(&access.user_id, publication_id, operation_id)
            .await
    }

    /// Probes the runtime capability contract for the given [`AccessContext`].
    pub fn probe(&self, access: &AccessContext, server_version: &str) -> MemoryCapabilities {
        let runtime = self.runtime.read().clone();
        let is_broker = runtime.ai_backend == "broker";
        let mut caps = HashMap::from([
            ("server_isolation".into(), true),
            ("multi_workspace".into(), true),
            ("private_audience".into(), true),
            ("publishing".into(), access.is_admin),
            (
                "independent_ingestion".into(),
                access.allows(CAPABILITY_EVENTS_WRITE),
            ),
            ("actor_attribution".into(), true),
            ("external_actor_mentions".into(), true),
            ("batch_idempotency".into(), true),
            (
                "source_retraction".into(),
                access.allows(CAPABILITY_SOURCES_RETRACT),
            ),
            ("forget".into(), access.allows(CAPABILITY_MEMORY_FORGET)),
            ("source_read".into(), access.allows(CAPABILITY_SOURCES_READ)),
            (
                "processing_watermarks".into(),
                access.allows(CAPABILITY_EVENTS_WRITE),
            ),
            (
                "candidates".into(),
                access.allows(CAPABILITY_CANDIDATES_WRITE),
            ),
            (
                "memory_inspect".into(),
                access.allows(CAPABILITY_MEMORY_READ),
            ),
            ("candidate_review".into(), access.is_admin),
            (
                "usage".into(),
                access.allows(CAPABILITY_USAGE_READ) && is_broker,
            ),
            ("broker".into(), is_broker),
            ("recall_explanation".into(), true),
            ("export".into(), access.allows(CAPABILITY_MEMORY_EXPORT)),
        ]);

        let mut limitations = vec![
            "backup expiration is managed by the deployment retention policy; restore requires the latest independent deletion journal".into(),
        ];

        let is_ready = match self.ready_check.read().as_ref() {
            Some(f) => f(),
            None => true,
        };
        let status = if is_ready {
            "ready".to_string()
        } else {
            for v in caps.values_mut() {
                *v = false;
            }
            limitations.push("durable memory or deletion recovery barrier unavailable".into());
            "memory-disabled".to_string()
        };

        MemoryCapabilities {
            contract_version: "1.0".into(),
            server_version: server_version.to_string(),
            status,
            access: serde_json::to_value(access).ok(),
            capabilities: caps,
            limitations,
            runtime,
        }
    }
}

fn valid_key(key: &str) -> bool {
    !key.trim().is_empty() && key.len() <= 256 && !key.contains('\0')
}
