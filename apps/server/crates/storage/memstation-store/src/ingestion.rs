//! Shared identities and update rules for external source streams.
pub(crate) mod progress;
pub(crate) mod windows;
use memstation_domain::{DomainError, DomainResult, EventAcceptance, access_id};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub(crate) fn authorize(
    observer: crate::Observer<'_>,
    partition: &str,
    allowed: &[String],
    events: &[memstation_domain::SourceEvent],
) -> DomainResult<()> {
    // Integration events have no private output audience proof.
    if observer.user_id.is_empty()
        || observer.agent_id.is_empty()
        || !partition.is_empty()
        || allowed.is_empty()
        || events.iter().any(|ev| !allowed.contains(&ev.event_type))
    {
        return Err(DomainError::AccessDenied);
    }
    Ok(())
}

pub(crate) fn namespace(user: &str, integration: &str) -> String {
    access_id("ns", &format!("{user}:{integration}"))
}

/// A display label is never an identity. An external service can only
/// introduce actors in its own namespace, separate from local agents.
pub(crate) fn actor(
    user: &str,
    namespace: &str,
    who: Option<&memstation_domain::SourceSpeaker>,
) -> DomainResult<Option<crate::ActorRecord>> {
    let Some(who) = who else {
        return Ok(None);
    };
    let kind = match who.kind.as_str() {
        "human" => "human",
        "bot" => "agent",
        "unknown" if who.actor_id.is_empty() && who.external_id.is_empty() => return Ok(None),
        _ => return Err(DomainError::AccessDenied),
    };
    if who.external_id.trim().is_empty() {
        return Err(DomainError::AccessDenied);
    }
    let id = access_id(
        "external",
        &serde_json::json!([user, namespace, who.external_id]).to_string(),
    );
    if !who.actor_id.is_empty() && who.actor_id != id {
        return Err(DomainError::AccessDenied);
    }
    let now = chrono::Utc::now();
    Ok(Some(crate::ActorRecord {
        id,
        user_id: user.to_owned(),
        kind: kind.into(),
        display_name: who.display_name.clone(),
        status: "active".into(),
        revision: 1,
        created_at: now,
        updated_at: now,
    }))
}

/// Resolve external mentions using the same identity as future senders.
pub(crate) fn set_mention(
    part: &mut memstation_domain::SourcePart,
    id: String,
) -> DomainResult<()> {
    if id.is_empty() || (!part.actor_id.is_empty() && part.actor_id != id) {
        return Err(DomainError::AccessDenied);
    }
    part.actor_id = id;
    Ok(())
}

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
#[cfg(test)]
mod actor_tests {
    use super::*;
    use memstation_domain::{SourcePart, SourceSpeaker};
    #[test]
    fn stable_external_mention_matches_the_speaker_only_in_its_namespace() {
        let ns = namespace("u", "i");
        let speaker = SourceSpeaker {
            external_id: "actor-1".into(),
            kind: "human".into(),
            ..Default::default()
        };
        let id = actor("u", &ns, Some(&speaker)).unwrap().unwrap().id;
        assert_eq!(
            id,
            "external-f62dd7c4bfdb71ae395b22e4c751e3e543688ae7e481a223239fa7f212709897"
        );
        let mut mention = SourcePart {
            part_type: "mention".into(),
            author: Some(speaker.clone()),
            ..Default::default()
        };
        set_mention(&mut mention, id.clone()).unwrap();
        assert_eq!(mention.actor_id, id);
        let outside = actor("u", &namespace("u", "other"), Some(&speaker))
            .unwrap()
            .unwrap()
            .id;
        assert!(set_mention(&mut mention, outside.clone()).is_err());
        assert!(
            actor(
                "u",
                &ns,
                Some(&SourceSpeaker {
                    actor_id: outside,
                    ..speaker
                })
            )
            .is_err()
        );
    }
}
