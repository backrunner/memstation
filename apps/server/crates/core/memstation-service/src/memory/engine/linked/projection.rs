//! Reconstruct a source window only from current, independently authorized
//! segments. Overlapping segments must agree on every detail of an original.

use std::collections::{BTreeMap, HashMap, HashSet};

use memstation_domain::{MemoryDocument, MemoryType, metadata_bool};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::conversation::MessageSpan;
use crate::memory::timeline::{
    SourceKey, content_intact, message_time, session_time, source_key, speaker_number,
};
use crate::memory::user_turns::links_match_range;
use crate::ports::SourceContextTurn;

pub(super) struct Window<'a> {
    pub turns: Vec<SourceContextTurn>,
    pub documents: Vec<&'a MemoryDocument>,
}

impl<'a> Window<'a> {
    pub fn from_segments(
        source: SourceKey<'_>,
        segments: impl IntoIterator<Item = &'a MemoryDocument>,
    ) -> Option<Self> {
        let mut positions = BTreeMap::<i32, (SourceContextTurn, &MemoryDocument)>::new();
        for doc in segments
            .into_iter()
            .filter(|d| d.conversation_id == source.conversation)
        {
            if source_key(doc) != source
                || doc.memory_type != MemoryType::Segment
                || !matches!(doc.status.as_str(), "active" | "current")
                || doc.node_id.is_empty()
                || doc.id.is_empty()
                || doc.revision <= 0
                || metadata_bool(&doc.metadata, "is_superseded")
                || metadata_bool(&doc.metadata, "source_context")
            {
                return None;
            }
            for turn in original_turns(doc)? {
                if let Some((previous, _)) = positions.get(&turn.sequence_num) {
                    if previous != &turn {
                        return None;
                    }
                } else {
                    positions.insert(turn.sequence_num, (turn, doc));
                }
            }
        }
        let mut messages = HashSet::new();
        if positions.is_empty()
            || positions.values().enumerate().any(|(i, (t, _))| {
                usize::try_from(t.sequence_num) != Ok(i + 1)
                    || !messages.insert(&t.refs[0].message_id)
            })
        {
            return None;
        }
        let (turns, documents) = positions.into_values().unzip();
        Some(Self { turns, documents })
    }
}

fn original_turns(doc: &MemoryDocument) -> Option<Vec<SourceContextTurn>> {
    let start = doc.metadata.get("start_sequence")?.as_i64()?;
    let end = doc.metadata.get("end_sequence")?.as_i64()?;
    if start <= 0
        || end < start
        || doc.source_refs.is_empty()
        || !links_match_range(doc, start, end)
        || !content_intact(doc)
    {
        return None;
    }
    let mut spans = Vec::new();
    for (role, key) in [
        ("user", "user_turn_spans"),
        ("assistant", "assistant_turn_spans"),
    ] {
        if let Some(raw) = doc.metadata.get(key) {
            let entries = Vec::<MessageSpan>::deserialize(raw).ok()?;
            spans.extend(entries.into_iter().map(|s| (s, role)));
        }
    }
    if usize::try_from(end - start + 1) != Ok(spans.len()) {
        return None;
    }
    spans.sort_unstable_by_key(|(s, _)| s.sequence);
    let mut turns = Vec::with_capacity(spans.len());
    let mut cursor = 0;
    let refs = doc
        .source_refs
        .chunk_by(|x, y| x.message_id == y.message_id);
    for ((span, role), parts) in spans.into_iter().zip(refs) {
        let text = doc.content.get(span.start..span.end)?;
        if span.start != cursor
            || i64::from(span.sequence) != start + turns.len() as i64
            || text
                .strip_prefix(role)?
                .strip_prefix(": ")?
                .trim()
                .is_empty()
            || (span.end < doc.content.len() && doc.content.as_bytes()[span.end] != b'\n')
        {
            return None;
        }
        cursor = span.end.checked_add(1)?;
        let mut metadata = HashMap::from([
            (
                "source_conversation_revision".into(),
                doc.metadata.get("source_conversation_revision")?.clone(),
            ),
            ("session_started_at".into(), json!(session_time(doc))),
        ]);
        if let Some(time) = message_time(doc, span.sequence) {
            metadata.insert("occurred_at".into(), Value::String(time.to_rfc3339()));
        }
        turns.push(SourceContextTurn {
            conversation_id: doc.conversation_id.clone(),
            sequence_num: span.sequence,
            role: role.into(),
            speaker: speaker_number(doc, span.sequence)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            text: text.to_owned(),
            refs: parts.to_vec(),
            metadata,
            ..Default::default()
        });
    }
    (cursor == doc.content.len() + 1).then_some(turns)
}
