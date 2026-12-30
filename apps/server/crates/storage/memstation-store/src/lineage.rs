//! Current-head resolution shared by the storage backends. The persisted
//! group is an index key. Normalization can fold distinct legal keys such
//! as "a.b" and "a-b" together, so it cannot establish identity by itself.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use memstation_domain::{FactLineage, MemoryDocument, metadata_bool, metadata_string};
use serde_json::Value;

use crate::{FactHead, lexical::revision_seq_from_metadata};

#[derive(sqlx::FromRow)]
pub(crate) struct FactRevision {
    id: String,
    node_id: String,
    generation_id: String,
    fact_key: String,
    lineage_group_id: String,
    #[sqlx(json)]
    subject_actor_ids: Vec<String>,
    applicability: Value,
    revision_seq: i32,
    created_at: DateTime<Utc>,
    superseded: bool,
}

impl From<&MemoryDocument> for FactRevision {
    fn from(doc: &MemoryDocument) -> Self {
        Self {
            id: doc.id.clone(),
            node_id: doc.node_id.clone(),
            generation_id: doc.generation_id.clone(),
            fact_key: metadata_string(&doc.metadata, "fact_key"),
            lineage_group_id: metadata_string(&doc.metadata, "lineage_group_id"),
            subject_actor_ids: doc.subject_actor_ids.clone(),
            applicability: doc
                .metadata
                .get("applicability")
                .cloned()
                .unwrap_or_default(),
            revision_seq: revision_seq_from_metadata(&doc.metadata),
            created_at: doc.created_at,
            superseded: metadata_bool(&doc.metadata, "is_superseded")
                || !metadata_string(&doc.metadata, "superseded_by_id").is_empty(),
        }
    }
}

impl FactRevision {
    // Caller has already isolated user, workspace, partition and generation.
    fn identity(&self) -> (String, String, Vec<String>, Value) {
        let mut actors = self.subject_actor_ids.clone();
        actors.sort_unstable();
        (
            self.lineage_group_id.clone(),
            self.fact_key.trim().to_ascii_lowercase(),
            actors,
            self.applicability.clone(),
        )
    }
}

fn resolve(mut revisions: Vec<FactRevision>) -> Option<FactHead> {
    revisions.sort_unstable_by(|a, b| {
        a.revision_seq
            .cmp(&b.revision_seq)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let head = revisions
        .iter()
        .rev()
        .find(|r| !r.superseded)
        .or_else(|| revisions.last())?;
    Some(FactHead {
        node_id: head.node_id.clone(),
        lineage: FactLineage {
            fact_key: head.fact_key.clone(),
            lineage_group_id: head.lineage_group_id.clone(),
            revision_seq: head.revision_seq,
            generation_id: head.generation_id.clone(),
            lineage_path: revisions.iter().map(|r| r.id.clone()).collect(),
            superseded_alias_node_ids: revisions
                .iter()
                .filter(|r| r.id != head.id)
                .map(|r| r.node_id.clone())
                .collect(),
            revision_depth: revisions.len() as i32,
            current_head_id: head.id.clone(),
        },
    })
}

pub(crate) fn workspace_heads(revisions: impl IntoIterator<Item = FactRevision>) -> Vec<FactHead> {
    let mut groups = HashMap::new();
    for rev in revisions {
        if !rev.lineage_group_id.trim().is_empty() {
            groups
                .entry(rev.identity())
                .or_insert_with(Vec::new)
                .push(rev);
        }
    }
    groups
        .into_values()
        .filter(|group| group.len() > 1 && group.iter().any(|r| !r.superseded))
        .filter_map(resolve)
        .collect()
}

pub(crate) fn lineage_for<'a>(
    target: &MemoryDocument,
    docs: impl IntoIterator<Item = &'a MemoryDocument>,
) -> FactLineage {
    let identity = FactRevision::from(target).identity();
    let revisions = docs
        .into_iter()
        .filter(|doc| {
            doc.user_id == target.user_id
                && doc.generation_id == target.generation_id
                && doc.workspace_id == target.workspace_id
                && doc.partition_id == target.partition_id
        })
        .map(FactRevision::from)
        .filter(|r| r.identity() == identity)
        .collect();
    resolve(revisions)
        .map(|head| head.lineage)
        .unwrap_or_default()
}
