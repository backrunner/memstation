//! Fail-closed HMAC-chained [`DeletionJournal`] verification and tombstone replay recovery.
//!
//! Guarantees that if a database or vector backup is restored (resurrecting previously forgotten
//! documents, vectors, key memories, or blobs), replaying the independent authenticated deletion
//! journal detects any chain tampering fail-closed and forcibly re-deletes all covered records.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_domain::{DomainError, DomainResult, MemoryDocument};
use memstation_store::{
    BlobStore, DeletionIntent, DeletionJournal, LifecycleRepository, MediaRepository,
    MemoryRepository, MemoryTombstone, VectorStore,
};
use uuid::Uuid;

use crate::tasks::effective_workspace;

/// Dependencies required to verify and replay the deletion journal fail-closed.
#[derive(Clone)]
pub struct DeletionRecoveryDeps {
    pub journal: Arc<dyn DeletionJournal>,
    pub expected_deployment_id: Option<String>,
    pub memories: Arc<dyn MemoryRepository>,
    pub vectors: Option<Arc<dyn VectorStore>>,
    pub lifecycle: Option<Arc<dyn LifecycleRepository>>,
    pub media: Option<Arc<dyn MediaRepository>>,
    pub blobs: Option<Arc<dyn BlobStore>>,
}

/// Summary produced by [`verify_and_replay_deletion_journal`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionRecoveryReport {
    pub deployment_id: String,
    pub entries_verified: usize,
    pub nodes_deleted: usize,
    pub vectors_deleted: usize,
    pub key_memories_deleted: usize,
    pub blobs_deleted: usize,
    pub tombstones_ensured: usize,
}

/// Verifies the HMAC hash-chain integrity of [`DeletionJournal`] and replays every recorded
/// [`DeletionIntent`] fail-closed across repositories, vector stores, tombstones, and blobs.
///
/// Any chain tampering, truncation, wrong secret, deployment mismatch, or storage deletion
/// failure propagates immediately as an error so callers can fail readiness/recovery closed.
pub async fn verify_and_replay_deletion_journal(
    deps: &DeletionRecoveryDeps,
) -> DomainResult<DeletionRecoveryReport> {
    // 1. Fail-closed chain verification.
    let deployment_id = deps.journal.verify_chain().await?;
    if let Some(expected) = deps
        .expected_deployment_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && deployment_id != expected
    {
        return Err(DomainError::Conflict(format!(
            "deletion journal deployment_id mismatch: expected {expected}, got {deployment_id}"
        )));
    }

    // 2. Load all authenticated entries in append order.
    let entries = deps.journal.list_entries().await?;
    let mut report = DeletionRecoveryReport {
        deployment_id,
        entries_verified: entries.len(),
        ..Default::default()
    };

    let mut touched_scopes: HashSet<(String, String)> = HashSet::new();

    // 3. Replay every deletion intent deterministically.
    for entry in &entries {
        let intent = &entry.intent;
        let ws = effective_workspace(&intent.user_id, &intent.workspace_id);
        touched_scopes.insert((intent.user_id.clone(), ws.clone()));
        replay_deletion_intent(deps, intent, &ws, &mut report).await?;
    }

    // 4. Enforce all active tombstones for touched scopes.
    for (user_id, ws) in touched_scopes {
        enforce_workspace_tombstones(deps, &user_id, &ws, &mut report).await?;
    }

    Ok(report)
}

/// Enforces all persisted tombstones for `(user_id, workspace_id)` by deleting any lingering
/// matching memory documents or vector embeddings.
pub async fn enforce_workspace_tombstones(
    deps: &DeletionRecoveryDeps,
    user_id: &str,
    workspace_id: &str,
    report: &mut DeletionRecoveryReport,
) -> DomainResult<()> {
    let Some(lifecycle) = &deps.lifecycle else {
        return Ok(());
    };
    let ws = effective_workspace(user_id, workspace_id);
    let tombstones = lifecycle.list_tombstones(user_id, &ws).await?;
    if tombstones.is_empty() {
        return Ok(());
    }

    // The empty partition is workspace-visible, never a wildcard.
    let mut partitions = std::collections::BTreeMap::<&str, Vec<_>>::new();
    for tombstone in &tombstones {
        partitions
            .entry(&tombstone.partition_id)
            .or_default()
            .push(tombstone);
    }
    for (partition, scoped) in partitions {
        let mut node_ids: Vec<String> = Vec::new();
        let mut source_ids: HashSet<String> = HashSet::new();
        let mut actor_cutoffs: Vec<(String, DateTime<Utc>, String)> = Vec::new();
        let mut workspace_cutoffs: Vec<(DateTime<Utc>, String)> = Vec::new();
        let mut conv_ids: HashSet<String> = HashSet::new();

        for ts in scoped {
            match ts.target_type.as_str() {
                "node" => {
                    if !ts.target_id.is_empty() {
                        node_ids.push(ts.target_id.clone());
                    }
                }
                "source" => {
                    if !ts.target_id.is_empty() {
                        source_ids.insert(ts.target_id.clone());
                    }
                }
                "actor" => {
                    if !ts.target_id.is_empty() {
                        actor_cutoffs.push((
                            ts.target_id.clone(),
                            ts.cutoff,
                            ts.partition_id.clone(),
                        ));
                    }
                }
                "conversation" => {
                    if !ts.target_id.is_empty() {
                        conv_ids.insert(ts.target_id.clone());
                    }
                }
                "workspace" => {
                    workspace_cutoffs.push((ts.cutoff, ts.partition_id.clone()));
                }
                _ => {}
            }
        }

        if !node_ids.is_empty() {
            delete_explicit_nodes(deps, user_id, &ws, partition, &node_ids, report).await?;
        }

        if !source_ids.is_empty()
            || !actor_cutoffs.is_empty()
            || !workspace_cutoffs.is_empty()
            || !conv_ids.is_empty()
        {
            delete_matching_documents(deps, user_id, &ws, report, |doc| {
                if doc.partition_id != partition {
                    return false;
                }
                (!conv_ids.is_empty() && conv_ids.contains(&doc.conversation_id))
                    || doc_matches_sources(doc, &source_ids)
                    || actor_cutoffs.iter().any(|(actor_id, cutoff, part)| {
                        doc.partition_id == *part
                            && doc.created_at <= *cutoff
                            && doc.subject_actor_ids.iter().any(|a| a == actor_id)
                    })
                    || workspace_cutoffs.iter().any(|(cutoff, part)| {
                        doc.partition_id == *part && doc.created_at <= *cutoff
                    })
            })
            .await?;
        }
    }
    Ok(())
}

async fn replay_deletion_intent(
    deps: &DeletionRecoveryDeps,
    intent: &DeletionIntent,
    ws: &str,
    report: &mut DeletionRecoveryReport,
) -> DomainResult<()> {
    let mut node_ids: Vec<String> = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    for nid in intent
        .node_ids
        .iter()
        .chain(intent.selector.node_ids.iter())
    {
        if !nid.trim().is_empty() && seen_nodes.insert(nid.clone()) {
            node_ids.push(nid.clone());
        }
    }

    let mut source_ids: HashSet<String> = HashSet::new();
    for sid in &intent.source_ids {
        if !sid.trim().is_empty() {
            source_ids.insert(sid.clone());
        }
    }
    for sref in &intent.selector.source_refs {
        if !sref.message_id.trim().is_empty() {
            source_ids.insert(sref.message_id.clone());
        }
    }

    let conv_ids: HashSet<String> = intent
        .conversation_ids
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();

    // 1. Ensure durable read-blocking tombstones are present in the store.
    if let Some(lifecycle) = &deps.lifecycle {
        let existing = lifecycle.list_tombstones(&intent.user_id, ws).await?;
        let existing_keys: HashSet<(String, String, String)> = existing
            .into_iter()
            .map(|t| (t.operation_id, t.target_type, t.target_id))
            .collect();

        let mut required: Vec<(&str, String)> = Vec::new();
        for nid in &node_ids {
            required.push(("node", nid.clone()));
        }
        for sid in &source_ids {
            required.push(("source", sid.clone()));
        }
        for cid in &conv_ids {
            required.push(("conversation", cid.clone()));
        }
        if !intent.selector.actor_id.trim().is_empty() {
            required.push(("actor", intent.selector.actor_id.clone()));
        }
        if intent.selector.workspace {
            required.push(("workspace", ws.to_string()));
        }

        let now = Utc::now();
        for (target_type, target_id) in required {
            let key = (
                intent.operation_id.clone(),
                target_type.to_string(),
                target_id.clone(),
            );
            if !existing_keys.contains(&key) {
                lifecycle
                    .put_tombstone(MemoryTombstone {
                        id: Uuid::new_v4().to_string(),
                        user_id: intent.user_id.clone(),
                        workspace_id: ws.to_string(),
                        partition_id: intent.partition_id.clone(),
                        operation_id: intent.operation_id.clone(),
                        target_type: target_type.to_string(),
                        target_id,
                        cutoff: intent.cutoff,
                        created_at: now,
                        updated_at: now,
                    })
                    .await?;
                report.tombstones_ensured += 1;
            }
        }
    }

    // 2. Delete explicit node IDs and their vectors fail-closed.
    if !node_ids.is_empty() {
        delete_explicit_nodes(
            deps,
            &intent.user_id,
            ws,
            &intent.partition_id,
            &node_ids,
            report,
        )
        .await?;
    }

    // 3. Delete documents matched by conversation, source refs, actor, or workspace selector.
    if intent.selector.workspace
        || !intent.selector.actor_id.trim().is_empty()
        || !source_ids.is_empty()
        || !conv_ids.is_empty()
    {
        delete_matching_documents(deps, &intent.user_id, ws, report, |doc| {
            if doc.partition_id != intent.partition_id {
                return false;
            }
            (intent.selector.workspace && doc.created_at <= intent.cutoff)
                || (!intent.selector.actor_id.trim().is_empty()
                    && doc.created_at <= intent.cutoff
                    && doc
                        .subject_actor_ids
                        .iter()
                        .any(|a| a == &intent.selector.actor_id))
                || (!conv_ids.is_empty() && conv_ids.contains(&doc.conversation_id))
                || doc_matches_sources(doc, &source_ids)
        })
        .await?;
    }

    // 4. Re-delete any recorded blob IDs.
    if !intent.blob_ids.is_empty()
        && let Some(media) = &deps.media
    {
        let now = Utc::now();
        for blob_id in &intent.blob_ids {
            if let Some(blob) = media.get_blob_meta(&intent.user_id, ws, blob_id).await? {
                if blob.deleted_at.is_none() {
                    media
                        .delete_blob_meta(&intent.user_id, ws, blob_id, now)
                        .await?;
                }
                if let Some(blobs) = &deps.blobs {
                    blobs.delete(&blob).await?;
                }
                report.blobs_deleted += 1;
            }
        }
    }

    Ok(())
}

async fn delete_explicit_nodes(
    deps: &DeletionRecoveryDeps,
    user_id: &str,
    ws: &str,
    partition: &str,
    node_ids: &[String],
    report: &mut DeletionRecoveryReport,
) -> DomainResult<()> {
    let docs = deps
        .memories
        .list_documents_by_node_ids(user_id, "", node_ids)
        .await?;
    if docs.iter().any(|doc| {
        effective_workspace(&doc.user_id, &doc.workspace_id) != ws || doc.partition_id != partition
    }) {
        return Err(DomainError::AccessConflict);
    }
    for doc in docs {
        deps.memories
            .delete_document(user_id, &doc.id, doc.memory_type)
            .await?;
        report.nodes_deleted += 1;
    }
    if let Some(vectors) = &deps.vectors {
        for nid in node_ids {
            vectors.delete_embedding(user_id, ws, nid).await?;
            report.vectors_deleted += 1;
        }
    }
    Ok(())
}

async fn delete_matching_documents(
    deps: &DeletionRecoveryDeps,
    user: &str,
    ws: &str,
    report: &mut DeletionRecoveryReport,
    matches: impl Fn(&MemoryDocument) -> bool,
) -> DomainResult<()> {
    // Keyset pagination keeps the next page stable as earlier rows disappear.
    let mut cursor = String::new();
    loop {
        let docs = deps
            .memories
            .lifecycle_document_page(user, ws, &cursor, 256)
            .await?;
        let full = docs.len() == 256;
        if let Some(last) = docs.last() {
            cursor.clone_from(&last.node_id);
        }
        for doc in docs {
            if doc.workspace_id != ws || !matches(&doc) {
                continue;
            }
            // Preserve the lookup record until external deletion succeeds. It
            // contains the source/actor link needed to retry this operation.
            if let Some(vectors) = &deps.vectors {
                vectors.delete_embedding(user, ws, &doc.node_id).await?;
                report.vectors_deleted += 1;
            }
            if doc.memory_type == memstation_domain::MemoryType::KeyMemory {
                let key = doc
                    .metadata
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| DomainError::Internal("missing key memory identifier".into()))?;
                deps.memories.delete_key_memory(user, ws, key).await?;
                report.key_memories_deleted += 1;
            } else {
                deps.memories
                    .delete_document(user, &doc.id, doc.memory_type)
                    .await?;
                report.nodes_deleted += 1;
            }
        }
        if !full {
            return Ok(());
        }
    }
}

fn doc_matches_sources(doc: &MemoryDocument, source_ids: &HashSet<String>) -> bool {
    if source_ids.is_empty() {
        return false;
    }
    doc.source_refs
        .iter()
        .any(|r| !r.message_id.is_empty() && source_ids.contains(&r.message_id))
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use memstation_domain::{ForgetSelector, MemoryDocument, MemoryType, personal_workspace_id};
    use memstation_store::{
        FileDeletionJournal, InMemoryStore, InMemoryVectorStore, VectorSearchInput, VectorUpsert,
    };

    use super::*;

    #[tokio::test]
    async fn verify_and_replay_redeletes_resurrected_records_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("memstation-recovery-test-{}", Uuid::new_v4()));
        let journal_path = dir.join("deletion.jsonl");
        let journal =
            Arc::new(FileDeletionJournal::new(&journal_path, "test-journal-secret").unwrap());
        let deployment_id = journal.initialize(None).await.unwrap();

        let store = Arc::new(InMemoryStore::new());
        let vectors = Arc::new(InMemoryVectorStore::new());
        let ws = personal_workspace_id("u1");
        let now = Utc::now();

        // Simulate a restored backup containing a previously forgotten document + vector.
        store
            .store_document(MemoryDocument {
                id: "fact-secret".into(),
                node_id: "node:fact:secret".into(),
                generation_id: "gen-1".into(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Fact,
                content: "Sensitive secret to forget".into(),
                created_at: now - chrono::Duration::minutes(5),
                updated_at: now - chrono::Duration::minutes(5),
                ..Default::default()
            })
            .await
            .unwrap();

        vectors
            .upsert_embedding(VectorUpsert {
                embedding_id: "emb-1".into(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "gen-1".into(),
                node_id: "node:fact:secret".into(),
                node_type: MemoryType::Fact,
                embedding_version: 1,
                embedding_model: "mock".into(),
                content_hash: "h".into(),
                vector: vec![1.0, 0.0, 0.0],
                ..Default::default()
            })
            .await
            .unwrap();

        // Record authenticated deletion intent in the independent journal.
        journal
            .append(DeletionIntent {
                request_hash: "req-hash-1".into(),
                operation_id: "op-forget-1".into(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                partition_id: String::new(),
                selector: ForgetSelector {
                    node_ids: vec!["node:fact:secret".into()],
                    ..Default::default()
                },
                node_ids: vec!["node:fact:secret".into()],
                cutoff: now,
                ..Default::default()
            })
            .await
            .unwrap();

        let deps = DeletionRecoveryDeps {
            journal: Arc::clone(&journal) as Arc<dyn DeletionJournal>,
            expected_deployment_id: Some(deployment_id.clone()),
            memories: Arc::clone(&store) as Arc<dyn MemoryRepository>,
            vectors: Some(Arc::clone(&vectors) as Arc<dyn VectorStore>),
            lifecycle: Some(Arc::clone(&store) as Arc<dyn LifecycleRepository>),
            media: Some(Arc::clone(&store) as Arc<dyn MediaRepository>),
            blobs: None,
        };

        let report = verify_and_replay_deletion_journal(&deps).await.unwrap();
        assert_eq!(report.deployment_id, deployment_id);
        assert_eq!(report.entries_verified, 1);
        assert_eq!(report.nodes_deleted, 1);
        assert_eq!(report.tombstones_ensured, 1);

        // Both document and vector must be gone, and tombstone must be present.
        assert!(
            store
                .get_document("u1", "fact-secret", MemoryType::Fact)
                .await
                .is_err()
        );
        let hits = vectors
            .search_similar(VectorSearchInput {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "gen-1".into(),
                query_vector: vec![1.0, 0.0, 0.0],
                top_k: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(hits.is_empty());
        assert_eq!(store.list_tombstones("u1", &ws).await.unwrap().len(), 1);

        // Deleting earlier pages must neither skip later nodes nor treat
        // workspace visibility as a wildcard for private partitions.
        for i in 0..258 {
            store
                .store_document(MemoryDocument {
                    id: format!("page-{i:03}"),
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    partition_id: if i == 0 { "private" } else { "" }.into(),
                    created_at: now - chrono::Duration::minutes(1),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        store
            .put_tombstone(MemoryTombstone {
                id: Uuid::new_v4().to_string(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                partition_id: String::new(),
                target_id: ws.clone(),
                target_type: "workspace".into(),
                operation_id: "clear".into(),
                cutoff: now,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let mut replay = DeletionRecoveryReport::default();
        enforce_workspace_tombstones(&deps, "u1", &ws, &mut replay)
            .await
            .unwrap();
        assert_eq!(replay.nodes_deleted, 257);
        assert!(
            store
                .get_document("u1", "page-000", MemoryType::Fact)
                .await
                .is_ok()
        );

        // Tamper with the journal file -> fail-closed validation error!
        let raw = std::fs::read_to_string(&journal_path).unwrap();
        std::fs::write(&journal_path, raw.replace("op-forget-1", "op-tampered")).unwrap();
        let err = verify_and_replay_deletion_journal(&deps).await.unwrap_err();
        assert!(matches!(err, DomainError::Validation(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
