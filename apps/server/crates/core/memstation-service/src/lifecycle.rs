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
        let mut doc = self
            .memories
            .get_document(&access.user_id, id, kind)
            .await?;
        let ws = access.effective_workspace();
        if doc.workspace_id != ws
            || doc.partition_id != access.partition_id
            || !crate::memory::visibility::SourceAccess::from_access(access).project(&mut doc)
        {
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
        self.repo
            .decide_candidate(
                &access.user_id,
                &ws,
                candidate_id,
                expected_revision,
                decision == "approve",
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
        if (!access.is_admin && access.partition_id != selector.partition_id)
            || selector.source_refs.iter().any(|r| r.workspace_id != ws)
        {
            return Err(DomainError::AccessDenied);
        }
        let docs = self
            .memories
            .list_documents_by_node_ids(&access.user_id, "", &selector.node_ids)
            .await?;
        if docs
            .iter()
            .any(|doc| doc.workspace_id != ws || doc.partition_id != selector.partition_id)
        {
            return Err(DomainError::AccessNotFound);
        }
        let requires_worker =
            selector.workspace || !selector.source_refs.is_empty() || !selector.actor_id.is_empty();
        if requires_worker && self.publisher.is_none() {
            return Err(DomainError::Unavailable(
                "lifecycle worker queue unavailable".into(),
            ));
        }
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

        let cleanup = async {
            // 1. Append authenticated intent to the independent deletion journal first.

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
                op.journal_persisted = true;
                op.backup_status = "journal_recorded".into();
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
                    vectors
                        .delete_embedding(&access.user_id, &ws, node_id)
                        .await?;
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

            if selector.workspace {
                self.repo
                    .put_tombstone(MemoryTombstone {
                        id: Uuid::new_v4().to_string(),
                        user_id: access.user_id.clone(),
                        workspace_id: ws.clone(),
                        partition_id: selector.partition_id.clone(),
                        operation_id: op.id.clone(),
                        target_type: "workspace".into(),
                        target_id: ws.clone(),
                        cutoff,
                        created_at: cutoff,
                        updated_at: cutoff,
                    })
                    .await?;
            }
            for doc in docs {
                self.memories
                    .delete_document(&access.user_id, &doc.id, doc.memory_type)
                    .await?;
            }
            Ok::<(), DomainError>(())
        }
        .await;

        if let Err(err) = cleanup {
            op.status = "failed".into();
            op.failure_code = "cleanup_failed".into();
            self.repo.update_operation(&access.user_id, op).await?;
            return Err(err);
        }
        if !requires_worker {
            op.read_blocked = true;
            op.online_cleaned = true;
            op.status = "completed".into();
        }
        op.updated_at = Utc::now();
        let mut updated = self.repo.update_operation(&access.user_id, op).await?;
        // Persist pending state before publishing. A fast worker may finish
        // immediately, so the producer must not write pending again afterwards.
        if requires_worker && let Some(publisher) = &self.publisher {
            let mut payload = HashMap::new();
            payload.insert("user_id".into(), Value::String(access.user_id.clone()));
            payload.insert("workspace_id".into(), Value::String(ws));
            payload.insert("operation_id".into(), Value::String(updated.id.clone()));
            payload.insert("kind".into(), Value::String("forget".into()));
            if let Err(err) = publisher
                .publish(TaskMessage {
                    task_type: TASK_TYPE_LIFECYCLE_EXECUTE.into(),
                    queue: "critical".into(),
                    unique_key: format!("lifecycle:forget:{}", updated.id),
                    payload,
                })
                .await
            {
                updated.status = "failed".into();
                updated.failure_code = "publish_failed".into();
                self.repo.update_operation(&access.user_id, updated).await?;
                return Err(err);
            }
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
        if !allowed || (!access.is_admin && op.partition_id != access.partition_id) {
            return Err(DomainError::AccessDenied);
        }
        Ok(operation_view(access, op))
    }

    pub async fn list_operations(
        &self,
        access: &AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<MemoryOperation>> {
        let ws = access.effective_workspace();
        let limit = if limit == 0 { 50 } else { limit.min(200) };
        let mut operations = self
            .repo
            .list_operations(&access.user_id, &ws, limit)
            .await?;
        operations.retain(|op| {
            access.is_admin
                || (op.partition_id == access.partition_id
                    && if op.kind == "forget" {
                        access.allows(CAPABILITY_MEMORY_FORGET)
                            || access.allows(CAPABILITY_SOURCES_RETRACT)
                    } else {
                        access.allows(CAPABILITY_MEMORY_EXPORT)
                    })
        });
        Ok(operations
            .into_iter()
            .map(|op| operation_view(access, op))
            .collect())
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

        match export_workspace(
            self.memories.as_ref(),
            &access.user_id,
            &ws,
            &access.partition_id,
            access.allows(CAPABILITY_SOURCES_READ),
        )
        .await
        {
            Ok(result) => {
                op.status = "completed".into();
                op.result = Some(result);
                op.expires_at = Some(Utc::now() + chrono::Duration::hours(24));
            }
            Err(err) => {
                op.status = "failed".into();
                op.failure_code = "export_failed".into();
                self.repo.update_operation(&access.user_id, op).await?;
                return Err(err);
            }
        }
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
                access.partition_id.is_empty() && access.allows(CAPABILITY_EVENTS_WRITE),
            ),
            (
                "memory_search".into(),
                access.partition_id.is_empty() && access.allows(CAPABILITY_MEMORY_READ),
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

/// Both the request path and worker must export exactly the operation scope.
/// An oversized export fails explicitly instead of returning a truncated result.
pub async fn export_workspace(
    memories: &dyn MemoryRepository,
    user: &str,
    ws: &str,
    partition: &str,
    allow_sources: bool,
) -> DomainResult<Value> {
    let mut docs = Vec::new();
    let mut cursor = String::new();
    loop {
        let page = memories
            .lifecycle_document_page(user, ws, &cursor, 256)
            .await?;
        let more = page.len() == 256;
        if let Some(last) = page.last() {
            cursor.clone_from(&last.node_id);
        }
        docs.extend(page.into_iter().filter(|doc| {
            doc.workspace_id == ws
                && doc.partition_id == partition
                && doc.status != "source_invalidated"
                && doc.memory_type != MemoryType::KeyMemory
        }));
        if docs.len() > 1000 {
            return Err(DomainError::Validation(
                "export exceeds 1000 documents".into(),
            ));
        }
        if !more {
            break;
        }
    }
    let key_memories = if partition.is_empty() {
        memories.list_key_memories(user, ws, 501).await?
    } else {
        Vec::new()
    };
    if key_memories.len() > 500 {
        return Err(DomainError::Validation(
            "export exceeds 500 key memories".into(),
        ));
    }
    let mut result = json!({"workspace_id": ws, "documents": docs, "key_memories": key_memories});
    if !allow_sources {
        strip_sources(&mut result);
    }
    Ok(result)
}

fn operation_view(access: &AccessContext, mut op: MemoryOperation) -> MemoryOperation {
    if op.kind == "export" {
        if op.expires_at.is_some_and(|expires| expires <= Utc::now()) {
            op.result = None;
        } else if !access.allows(CAPABILITY_SOURCES_READ)
            && let Some(value) = &mut op.result
        {
            strip_sources(value);
        }
    }
    op
}

fn strip_sources(result: &mut Value) {
    if let Some(docs) = result.get_mut("documents").and_then(Value::as_array_mut) {
        docs.retain(|doc| doc["type"] != "segment");
        for doc in docs {
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("evidences");
                obj.remove("metadata");
                obj.remove("related");
                obj.remove("lineage");
            }
        }
    }
}
