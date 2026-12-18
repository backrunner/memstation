use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use memstation_domain::{DomainError, DomainResult, IngestionReceipt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{IngestionOutcome, IngestionStep};

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Failure {
    task: String,
    retries: i32,
    retry_at: Option<DateTime<Utc>>,
    dead_letter: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Progress {
    pub generation: String,
    pub complete: bool,
    processed: bool,
    embedded: BTreeMap<String, i64>,
    failures: BTreeMap<String, Failure>,
    stage: String,
    // Keep the active prefix unchanged while a new generation is being built.
    // An edit retires the window, so this cannot authorize its replacement.
    indexed: BTreeMap<String, String>,
}

fn fingerprint(nodes: &[(String, i64, bool)]) -> String {
    let mut rows = nodes.iter().collect::<Vec<_>>();
    rows.sort_unstable();
    let mut digest = Sha256::new();
    for (id, revision, segment) in rows {
        digest.update((id.len() as u64).to_be_bytes());
        digest.update(id.as_bytes());
        digest.update(revision.to_be_bytes());
        digest.update([u8::from(*segment)]);
    }
    hex::encode(digest.finalize())
}

impl Progress {
    pub fn activate(
        &mut self,
        generation: &str,
        nodes: &[(String, i64, bool)],
    ) -> DomainResult<()> {
        if !nodes.iter().any(|(_, _, segment)| *segment)
            || self.indexed.get(generation) != Some(&fingerprint(nodes))
        {
            return Err(DomainError::Conflict(
                "generation lacks a verified index for an observed window".into(),
            ));
        }
        *self = Self {
            generation: generation.into(),
            complete: true,
            processed: true,
            indexed: std::mem::take(&mut self.indexed),
            ..Default::default()
        };
        Ok(())
    }
    pub fn record(
        &mut self,
        step: IngestionStep<'_>,
        generation: &str,
        summary: &str,
        analysis: &str,
        nodes: &[(String, i64, bool)],
    ) -> DomainResult<()> {
        if let IngestionOutcome::Rebuilt(indexed) = step.outcome {
            let batch: BTreeMap<_, _> = indexed.iter().map(|(id, r)| (id, r)).collect();
            if generation.is_empty()
                || batch.len() != indexed.len()
                || batch.len() != nodes.len()
                || !nodes.iter().any(|(_, _, segment)| *segment)
                || !nodes.iter().all(|(id, r, _)| batch.get(id) == Some(&r))
            {
                return Err(DomainError::MemoryTaskObsolete);
            }
            self.indexed.insert(generation.into(), fingerprint(nodes));
            return Ok(());
        }
        if self.generation != generation {
            *self = Self {
                generation: generation.to_owned(),
                indexed: std::mem::take(&mut self.indexed),
                ..Default::default()
            };
        }
        if self.complete {
            return Ok(());
        }
        let key = if step.node_id.is_empty() {
            step.task_type
        } else {
            step.node_id
        };
        match step.outcome {
            IngestionOutcome::Rebuilt(_) => unreachable!(),
            IngestionOutcome::Failed {
                retries,
                retry_at,
                dead_letter,
            } => {
                self.failures.insert(
                    key.into(),
                    Failure {
                        task: step.task_type.into(),
                        retries,
                        retry_at,
                        dead_letter,
                    },
                );
                return Ok(());
            }
            IngestionOutcome::Embedded { revision } => {
                if !nodes
                    .iter()
                    .any(|(node, rev, _)| node == step.node_id && *rev == revision)
                {
                    return Ok(());
                }
                self.embedded.insert(key.into(), revision);
            }
            IngestionOutcome::Processed => {
                let finished =
                    |status: &str| matches!(status, "completed" | "skipped" | "deferred");
                self.processed = finished(summary) && finished(analysis);
                self.stage = if self.processed {
                    "embedding.generate"
                } else if finished(summary) {
                    "analysis.extract"
                } else {
                    "summary.generate"
                }
                .to_owned();
            }
        }
        self.failures.remove(key);
        self.complete = !self.generation.is_empty()
            && self.processed
            && self.failures.is_empty()
            && nodes.iter().any(|(_, _, segment)| *segment)
            && nodes
                .iter()
                .all(|(id, rev, _)| self.embedded.get(id) == Some(rev));
        if self.complete {
            self.embedded.clear();
            self.indexed.insert(generation.into(), fingerprint(nodes));
        }
        Ok(())
    }

    pub fn apply(&self, receipt: &mut IngestionReceipt) {
        if receipt.accepted_sequence > 0 && receipt.indexed_sequence >= receipt.accepted_sequence {
            receipt.status = "complete".into();
            receipt.stage = "indexed".into();
        } else if let Some(failure) = self
            .failures
            .values()
            .max_by_key(|f| (f.dead_letter, f.retries))
        {
            receipt.status = if failure.dead_letter {
                "failed"
            } else {
                "processing"
            }
            .into();
            receipt.stage = failure.task.clone();
            receipt.retry_count = failure.retries;
            receipt.failure_code = "worker_task_failed".into();
            receipt.next_retry_at = failure.retry_at;
            receipt.dead_letter = failure.dead_letter;
        } else if !self.stage.is_empty() {
            receipt.status = "processing".into();
            receipt.stage = self.stage.clone();
        }
    }
}
