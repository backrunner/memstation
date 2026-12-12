//! Shared identities and update rules for external source streams.
use memstation_domain::{DomainError, DomainResult, EventAcceptance, access_id};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(crate) fn payload_hash(payload: &impl Serialize) -> DomainResult<String> {
    let raw = serde_json::to_vec(payload)
        .map_err(|_| DomainError::Validation("invalid ingestion payload".into()))?;
    Ok(hex::encode(Sha256::digest(raw)))
}

pub(crate) fn stream_id(
    user: &str,
    workspace: &str,
    integration: &str,
    space: &str,
    thread: &str,
    partition: &str,
) -> String {
    access_id(
        "stream",
        &serde_json::json!([user, workspace, integration, space, thread, partition]).to_string(),
    )
}

pub(crate) fn source_id(user: &str, workspace: &str, integration: &str, external: &str) -> String {
    access_id(
        "srcmsg",
        &serde_json::json!([user, workspace, integration, external]).to_string(),
    )
}

#[derive(Debug, Clone)]
pub(crate) struct StoredEvent {
    pub stream_id: String,
    pub hash: String,
    pub acceptance: EventAcceptance,
}

impl StoredEvent {
    pub fn replay(&self, stream: &str, hash: &str) -> DomainResult<EventAcceptance> {
        if self.stream_id != stream || self.hash != hash {
            return Err(DomainError::Conflict(
                "event ID reused with different scope or payload".into(),
            ));
        }
        let mut duplicate = self.acceptance.clone();
        duplicate.status = "duplicate".into();
        Ok(duplicate)
    }
}

pub(crate) fn should_update_source(
    current_stream: &str,
    stream: &str,
    tombstoned: bool,
    current_revision: i64,
    revision: i64,
) -> DomainResult<bool> {
    if current_stream != stream {
        return Err(DomainError::Conflict(
            "source message belongs to another stream".into(),
        ));
    }
    if tombstoned || revision < current_revision {
        return Ok(false);
    }
    if revision == current_revision {
        return Err(DomainError::Conflict(
            "source revision already accepted".into(),
        ));
    }
    Ok(true)
}
