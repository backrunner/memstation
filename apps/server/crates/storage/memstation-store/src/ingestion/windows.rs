//! Stream-locked window projection shared by the transactional repositories.
use std::collections::BTreeMap;

use memstation_domain::{
    ConversationRecord, ConversationWindow, DomainError, DomainResult, MemoryDocument, MemoryType,
    MessageRole, MessageSource, OutboxEvent, SourceEvent, SourceRef, UnifiedMessage,
};
use uuid::Uuid;

use crate::{ConversationFinalizeInput, Observer};

#[derive(Clone, Debug)]
pub(crate) struct Link {
    pub message_id: String,
    pub revision: i64,
    pub parts: i32,
    pub speaker: String,
}

impl Link {
    pub fn attach(&self, doc: &mut MemoryDocument) {
        for part in 0..self.parts {
            doc.source_refs.push(SourceRef {
                workspace_id: doc.workspace_id.clone(),
                message_id: self.message_id.clone(),
                revision: self.revision,
                part_index: part,
                span: None,
            });
        }
    }
}

/// Only attribute an excerpt to messages in its persisted segment. Derived
/// documents keep their explicit citations and all inputs for invalidation.
/// Retiring a window invalidates every document in that window separately.
pub(crate) fn attach_links(
    doc: &mut MemoryDocument,
    links: &[Link],
    segment: Option<(i32, i32)>,
) -> DomainResult<()> {
    let mut refs = std::mem::take(&mut doc.source_refs);
    let links = if doc.memory_type == MemoryType::Segment {
        let (start, end) = segment
            .filter(|&(first, last)| first > 0 && first <= last)
            .ok_or(DomainError::AccessConflict)?;
        let selected = links
            .get((start - 1) as usize..end as usize)
            .ok_or(DomainError::AccessConflict)?;
        doc.metadata.insert("start_sequence".into(), start.into());
        doc.metadata.insert("end_sequence".into(), end.into());
        selected
    } else {
        links
    };
    for link in links {
        link.attach(doc);
    }
    if doc.memory_type == MemoryType::Segment {
        // A segment is the original text. Only its actual senders are
        // attributable here, never a quoted or merely mentioned participant.
        doc.subject_actor_ids = links
            .iter()
            .map(|l| &l.speaker)
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        doc.subject_actor_ids.sort_unstable();
        doc.subject_actor_ids.dedup();
        if !refs.is_empty() && refs != doc.source_refs {
            return Err(DomainError::AccessConflict);
        }
    } else {
        refs.retain(|reference| !doc.source_refs.contains(reference));
        refs.append(&mut doc.source_refs);
        doc.source_refs = refs;
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub link: Link,
    pub message: UnifiedMessage,
}

impl Entry {
    pub fn decode(ev: &SourceEvent, id: &str, actor: &str) -> DomainResult<Self> {
        let bot = ev.speaker.as_ref().is_some_and(|s| s.kind == "bot");
        if bot && (ev.delivery_status != "confirmed" || ev.delivery_receipt.trim().is_empty()) {
            return Err(DomainError::AccessDenied);
        }
        let mut text = Vec::new();
        let mut blocks = Vec::new();
        for part in &ev.parts {
            match part.part_type.as_str() {
                "text" => text.push(part.text.clone()),
                "quote" => text.push(format!("[quote] {}", part.text)),
                "mention" => text.push(format!("[mention] {}", part.text)),
                "media" => blocks.push(part.media.clone().ok_or(DomainError::AccessConflict)?),
                _ => return Err(DomainError::Validation("invalid event part".into())),
            }
        }
        Ok(Self {
            link: Link {
                message_id: id.into(),
                revision: ev.source_revision,
                parts: ev.parts.len() as i32,
                speaker: actor.into(),
            },
            message: UnifiedMessage {
                role: if bot {
                    MessageRole::Assistant
                } else {
                    MessageRole::User
                },
                source: Some(MessageSource {
                    message_id: id.into(),
                    speaker_actor_id: actor.into(),
                    occurred_at: ev.occurred_at.clone(),
                }),
                text: text.join("\n"),
                blocks,
                ..Default::default()
            },
        })
    }

    fn bytes(&self) -> DomainResult<usize> {
        serde_json::to_vec(&self.message)
            .map(|s| s.len() + 1)
            .map_err(|_| DomainError::Validation("invalid observed message".into()))
    }
}

#[derive(Debug)]
pub(crate) struct Window {
    pub id: String,
    pub agent: String,
    pub revision: i64,
    pub open: bool,
    pub entries: Vec<Entry>,
    pub start: usize,
    pub new: bool,
    pub retired: bool,
    pub seal_reason: Option<&'static str>,
    bytes: usize,
}

impl Window {
    pub fn loaded(id: String, agent: String, revision: i64, open: bool) -> Self {
        Self {
            id,
            agent,
            revision,
            open,
            entries: Vec::new(),
            start: 0,
            new: false,
            retired: false,
            seal_reason: None,
            bytes: 2,
        }
    }

    pub fn restore(&mut self, entry: Entry) -> DomainResult<()> {
        self.bytes += entry.bytes()?;
        self.entries.push(entry);
        self.start += 1;
        Ok(())
    }

    pub fn changed(&self) -> bool {
        self.new || self.retired || self.start != self.entries.len() || self.seal_reason.is_some()
    }

    pub fn view(&self, workspace: &str, stream: &str) -> ConversationWindow {
        ConversationWindow {
            id: self.id.clone(),
            workspace_id: workspace.to_owned(),
            stream_id: stream.to_owned(),
            revision: self.revision,
            status: "active".into(),
            ..Default::default()
        }
    }

    pub fn outbox(&self, user: &str, workspace: &str) -> Option<OutboxEvent> {
        if self.retired || self.entries.is_empty() {
            return None;
        }
        let reason = self.seal_reason?;
        Some(
            ConversationFinalizeInput {
                user_id: user.into(),
                workspace_id: workspace.into(),
                conversation_id: self.id.clone(),
                finalize_status: "ended".into(),
                reason: reason.into(),
                ..Default::default()
            }
            .event(),
        )
    }

    pub fn record(&self, user: &str, workspace: &str, stream: &str) -> ConversationRecord {
        let now = chrono::Utc::now();
        let status = if self.retired {
            "invalidated"
        } else if self.open {
            "active"
        } else {
            "ended"
        };
        ConversationRecord {
            user_id: user.into(),
            workspace_id: workspace.into(),
            conversation_id: self.id.clone(),
            agent_id: self.agent.clone(),
            revision: self.revision,
            finalize_status: status.into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            metadata: [("stream_id".into(), serde_json::json!(stream))].into(),
            created_at: now,
            updated_at: now,
            ..Default::default()
        }
    }

    fn seal(&mut self, reason: &'static str) {
        self.open = false;
        self.seal_reason = Some(reason);
    }
}

#[derive(Debug)]
pub(crate) struct Windows {
    pub rows: BTreeMap<String, Window>,
    pub current: String,
}

impl Windows {
    pub fn new(current: String) -> Self {
        Self {
            rows: BTreeMap::new(),
            current,
        }
    }

    pub fn open(&mut self, scope: Observer<'_>) -> &mut Window {
        if !self.rows.get(&self.current).is_some_and(|w| w.open) {
            self.current = Uuid::new_v4().to_string();
        }
        self.rows
            .entry(self.current.clone())
            .or_insert_with(|| Window {
                new: true,
                ..Window::loaded(self.current.clone(), scope.agent_id.into(), 1, true)
            })
    }

    fn append(&mut self, scope: Observer<'_>, entry: Entry) -> DomainResult<String> {
        let bytes = entry.bytes()?;
        if bytes + 2 > scope.window_bytes {
            return Err(DomainError::Validation(
                "one message exceeds the ingestion window budget".into(),
            ));
        }
        let prior = self.open(scope);
        if !prior.entries.is_empty() && prior.bytes + bytes > scope.window_bytes {
            prior.seal("budget");
        }
        let row = self.open(scope);
        row.bytes += bytes;
        row.revision += 1;
        row.entries.push(entry);
        if row.entries.len() >= 100 {
            row.seal("messages");
        } else if row.bytes >= scope.window_bytes {
            row.seal("budget");
        }
        Ok(row.id.clone())
    }

    /// Retraction is a strict subset of the already admitted window. Keep
    /// the original observer and never admit any new text in this operation.
    pub fn retract(&mut self, user_id: &str, source: &str) -> DomainResult<()> {
        let Some(agent) = self
            .rows
            .values()
            .find(|w| !w.retired && w.entries.iter().any(|e| e.link.message_id == source))
            .map(|w| w.agent.clone())
        else {
            return Ok(());
        };
        self.observe(
            Observer {
                user_id,
                agent_id: &agent,
                window_bytes: usize::MAX,
            },
            source,
            None,
        )?;
        Ok(())
    }

    /// Keep the old window for audit. A replacement is never spliced into
    /// unrelated traffic. Reprocess surviving messages in their original order.
    pub fn observe(
        &mut self,
        scope: Observer<'_>,
        id: &str,
        mut entry: Option<Entry>,
    ) -> DomainResult<String> {
        let old = self
            .rows
            .values_mut()
            .find(|w| !w.retired && w.entries.iter().any(|e| e.link.message_id == id));
        let Some(window) = old else {
            return entry.map_or(Ok(String::new()), |message| self.append(scope, message));
        };
        let old_id = window.id.clone();
        window.retired = true;
        window.open = false;
        window.revision += 1;
        let items: Vec<_> = window
            .entries
            .iter()
            .filter_map(|prior| {
                if prior.link.message_id == id {
                    entry.take()
                } else {
                    Some(Entry {
                        link: prior.link.clone(),
                        message: prior.message.clone(),
                    })
                }
            })
            .collect();
        let previous = std::mem::take(&mut self.current);
        let mut target = String::new();
        for item in items {
            let changed = item.link.message_id == id;
            let next = self.append(scope, item)?;
            if changed || target.is_empty() {
                target = next;
            }
        }
        if let Some(repair) = self.rows.get_mut(&self.current)
            && repair.open
        {
            repair.seal("source_repair");
        }
        if previous != old_id {
            self.current = previous;
        }
        Ok(target)
    }
}
