//! Source-local timestamps and request-local aliases for memory prompts.

use std::{collections::HashMap, fmt::Write as _};

use chrono::{DateTime, FixedOffset};
use memstation_domain::MemoryDocument;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::conversation::SegmentOverlap;

pub(super) fn content_intact(doc: &MemoryDocument) -> bool {
    doc.metadata
        .get("content_hash")
        .and_then(|v| v.as_str())
        .is_some_and(|hash| hash == hex::encode(Sha256::digest(doc.content.as_bytes())))
}

/// Sequence numbers and speaker ordinals only identify a turn within a
/// particular revision. Never join statements from different source scopes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub(super) struct SourceKey<'a> {
    user: &'a str,
    workspace: &'a str,
    pub partition: &'a str,
    pub generation: &'a str,
    pub conversation: &'a str,
    pub revision: Option<i64>,
}

pub(super) fn source_key(doc: &MemoryDocument) -> SourceKey<'_> {
    SourceKey {
        user: &doc.user_id,
        workspace: &doc.workspace_id,
        partition: &doc.partition_id,
        generation: &doc.generation_id,
        conversation: &doc.conversation_id,
        revision: doc
            .metadata
            .get("source_conversation_revision")
            .and_then(Value::as_i64),
    }
}

/// Whole records precede both kinds of excerpts. Only this prefix seeds
/// aliases because the excerpt pass also numbers candidates it skips.
pub(super) fn whole_records(records: &[MemoryDocument]) -> &[MemoryDocument] {
    let end = records
        .iter()
        .position(|doc| doc.metadata.contains_key("excerpt_sequences"))
        .unwrap_or(records.len());
    &records[..end]
}

/// Aliases belong to this rendering only. Storage identifiers must not become
/// model inputs, including when two sessions have the same timestamp.
pub(super) fn conversation_numbers(memories: &[MemoryDocument]) -> HashMap<SourceKey<'_>, usize> {
    let mut numbers = HashMap::new();
    for doc in memories {
        if !doc.conversation_id.is_empty() {
            let next = numbers.len() + 1;
            numbers.entry(source_key(doc)).or_insert(next);
        }
    }
    numbers
}

pub(super) fn message_time(doc: &MemoryDocument, sequence: i32) -> Option<DateTime<FixedOffset>> {
    let raw = doc
        .metadata
        .get("message_times")?
        .get(sequence.to_string())?
        .as_str()?;
    DateTime::parse_from_rfc3339(raw).ok()
}

pub(super) fn speaker_number(doc: &MemoryDocument, sequence: i32) -> Option<u32> {
    let value = doc
        .metadata
        .get("message_speakers")?
        .get(sequence.to_string())?
        .as_u64()?;
    u32::try_from(value).ok().filter(|&n| n > 0)
}

pub(super) fn session_time(doc: &MemoryDocument) -> DateTime<FixedOffset> {
    doc.metadata
        .get("session_started_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .unwrap_or_else(|| doc.created_at.fixed_offset())
}

pub(super) fn segment_time(doc: &MemoryDocument) -> DateTime<FixedOffset> {
    doc.metadata
        .get("start_sequence")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .and_then(|n| message_time(doc, n))
        .unwrap_or_else(|| session_time(doc))
}

/// Track only segments already rendered in this prompt. Ranking and stored
/// memories keep complete records. Non-adjacent chunks cannot hide a turn.
pub(super) struct SegmentRenderer<'a> {
    numbers: HashMap<SourceKey<'a>, usize>,
    previous: Vec<Option<&'a MemoryDocument>>,
}

impl<'a> SegmentRenderer<'a> {
    pub fn new(memories: &'a [MemoryDocument]) -> Self {
        let numbers = conversation_numbers(memories);
        let previous = if memories
            .iter()
            .any(|m| m.metadata.contains_key("overlap_prefix"))
        {
            vec![None; numbers.len()]
        } else {
            Vec::new()
        };
        Self { numbers, previous }
    }

    pub fn render_with(
        &mut self,
        doc: &'a MemoryDocument,
        layout: ClockLayout,
    ) -> (String, &'a str) {
        let number = self.numbers.get(&source_key(doc)).copied();
        let mut overlap = None;
        if let Some(last) = number.and_then(|n| self.previous.get_mut(n - 1)) {
            overlap = last.and_then(|prev| shared_boundary(prev, doc));
            if doc.metadata.contains_key("overlap_suffix") {
                *last = Some(doc);
            }
        }
        let (start, text) = match overlap {
            Some((next, body)) => (Some(i64::from(next)), body),
            None => (
                doc.metadata.get("start_sequence").and_then(Value::as_i64),
                doc.content.as_str(),
            ),
        };
        (layout.header(doc, number, start), text.trim())
    }
}

/// Compare only recorded entries, never walk an untrusted sequence range.
fn matching_attribution(a: &MemoryDocument, b: &MemoryDocument, edge: &SegmentOverlap) -> bool {
    for key in ["message_times", "message_speakers"] {
        for (doc, other) in [(a, b), (b, a)] {
            let Some(raw) = doc.metadata.get(key) else {
                continue;
            };
            let Some(map) = raw.as_object() else {
                return false;
            };
            for (k, value) in map {
                let Ok(seq) = k.parse::<i32>() else {
                    return false;
                };
                if !(edge.first..=edge.last).contains(&seq) {
                    continue;
                }
                let valid = if key == "message_times" {
                    message_time(doc, seq).is_some()
                } else {
                    speaker_number(doc, seq).is_some()
                };
                if !valid || other.metadata.get(key).and_then(|m| m.get(k)) != Some(value) {
                    return false;
                }
            }
        }
    }
    true
}

/// Both chunks must attest to the same split. A repeated string alone or
/// an apparent role label inside a multiline message is never a boundary.
pub(super) fn shared_boundary<'a>(
    a: &MemoryDocument,
    b: &'a MemoryDocument,
) -> Option<(i32, &'a str)> {
    let raw = b.metadata.get("overlap_prefix")?;
    let scope = source_key(b);
    if raw != a.metadata.get("overlap_suffix")?
        || scope != source_key(a)
        || scope.revision? <= 0
        || b.user_id.trim().is_empty()
        || b.workspace_id.trim().is_empty()
        || b.generation_id.trim().is_empty()
        || b.conversation_id.trim().is_empty()
        || a.metadata.get("session_started_at") != b.metadata.get("session_started_at")
    {
        return None;
    }
    let edge = SegmentOverlap::deserialize(raw).ok()?;
    let field = |doc: &MemoryDocument, k: &str| i32::try_from(doc.metadata.get(k)?.as_i64()?).ok();
    let index = field(a, "segment_index")?;
    let first = field(a, "start_sequence")?;
    let (left, right) = (session_time(a), session_time(b));
    if index < 0
        || index.checked_add(1)? != field(b, "segment_index")?
        || first <= 0
        || first > edge.first
        || field(b, "start_sequence")? != edge.first
        || field(a, "end_sequence")? != edge.last
        || edge.first > edge.last
        || edge.last >= edge.next
        || edge.next > field(b, "end_sequence")?
        || edge.bytes == 0
        || left != right
        || left.offset() != right.offset()
    {
        return None;
    }
    let repeated = b.content.get(..edge.bytes)?;
    let body = b.content.get(edge.bytes..)?.strip_prefix('\n')?;
    let before = a.content.strip_suffix(repeated)?;
    let aligned = if first == edge.first {
        before.is_empty()
    } else {
        before.ends_with('\n')
    };
    if body.trim().is_empty()
        || !aligned
        || !matching_attribution(a, b, &edge)
        || !content_intact(a)
        || !content_intact(b)
    {
        return None;
    }
    Some((edge.next, body))
}

pub(super) fn segment_header(
    doc: &MemoryDocument,
    number: Option<usize>,
    start: Option<i64>,
) -> String {
    ClockLayout::Reservation.header(doc, number, start)
}

/// A speaker can recur at disjoint positions under one clock. List every
/// position explicitly and order aliases by their first visible turn.
fn write_speakers(
    out: &mut String,
    conversation: usize,
    speakers: impl Iterator<Item = (i32, u32)>,
) {
    let mut speakers = speakers.peekable();
    let Some((pos, person)) = speakers.next() else {
        return;
    };
    if speakers.peek().is_none() {
        let _ = write!(out, "#{pos} speaker C{conversation}-P{person} ");
        return;
    }

    let mut positions = HashMap::<u32, Vec<i32>>::new();
    positions.insert(person, vec![pos]);
    for (pos, person) in speakers {
        positions.entry(person).or_default().push(pos);
    }
    let mut groups: Vec<_> = positions.into_iter().collect();
    groups.sort_unstable_by_key(|(_, turns)| turns[0]);
    out.push_str("speakers ");
    for (person, turns) in groups {
        let _ = write!(out, "#{}", turns[0]);
        for pos in &turns[1..] {
            let _ = write!(out, ",#{pos}");
        }
        let _ = write!(out, "=C{conversation}-P{person} ");
    }
}

/// Reserve exact individual timestamps throughout selection. Only the
/// final, immutable window can share a clock across consecutive messages.
#[derive(Clone, Copy)]
pub(super) enum ClockLayout {
    Reservation,
    Final,
}
impl ClockLayout {
    fn header(self, doc: &MemoryDocument, number: Option<usize>, start: Option<i64>) -> String {
        let mut label = String::new();
        if let Some(number) = number {
            let _ = write!(label, "C{number} ");
        }
        let range_start = label.len();
        let end = doc.metadata.get("end_sequence").and_then(Value::as_i64);
        if let (Some(start), Some(end)) = (start, end)
            && start > 0
            && end >= start
        {
            let _ = write!(label, "#{start}");
            if end > start {
                let _ = write!(label, "-{end}");
            }
            label.push(' ');
        }
        // Iterate the recorded keys, never a potentially untrusted numeric range.
        let mut positions = ["message_times", "message_speakers"]
            .into_iter()
            .filter_map(|key| doc.metadata.get(key)?.as_object())
            .flat_map(|m| m.keys())
            .filter_map(|k| k.parse::<i32>().ok())
            .filter(|&seq| {
                seq > 0
                    && start.is_some_and(|v| v <= i64::from(seq))
                    && end.is_some_and(|v| v >= i64::from(seq))
            })
            .collect::<Vec<_>>();
        positions.sort_unstable();
        positions.dedup();
        let mut details = String::new();
        let mut timed = 0;
        let mut positions = positions.into_iter().peekable();
        while let Some(seq) = positions.next() {
            let mut last = seq;
            if let Some(time) = message_time(doc, seq) {
                if matches!(self, Self::Final) {
                    while let Some(&next) = positions.peek() {
                        if last.checked_add(1) != Some(next)
                            || !message_time(doc, next)
                                .is_some_and(|t| t == time && t.offset() == time.offset())
                        {
                            break;
                        }
                        last = next;
                        positions.next();
                    }
                }
                timed += i64::from(last - seq) + 1;
                let _ = write!(details, "#{seq}");
                if last != seq {
                    let _ = write!(details, "-{last}");
                }
                // A shared clock can also identify the entire visible segment,
                // including when an overlapping prefix was already rendered.
                let whole =
                    last > seq && start == Some(i64::from(seq)) && end == Some(i64::from(last));
                if whole {
                    label.truncate(range_start);
                }
                let format = if whole && time.offset().local_minus_utc() == 0 {
                    "%Y-%m-%d %a %H:%M:%SZ"
                } else {
                    "%Y-%m-%d %a %H:%M:%S%:z"
                };
                let _ = write!(details, "={} ", time.format(format));
            }
            // This interval only includes keys actually consumed above.
            if let Some(c) = number {
                let speakers = (seq..=last)
                    .filter_map(|pos| speaker_number(doc, pos).map(|person| (pos, person)));
                write_speakers(&mut details, c, speakers);
            }
        }
        if timed == 0
            || start
                .zip(end)
                .is_some_and(|(a, b)| b.saturating_sub(a) >= timed)
        {
            let session = session_time(doc);
            if session.timestamp() == 0 {
                label.push_str("session date and time unavailable");
            } else {
                let _ = write!(label, "session {}", session.format("%Y-%m-%d %a %H:%M%:z"));
            }
            label.push(' ');
        }
        label.push_str(&details);
        label.truncate(label.trim_end().len());
        label
    }
}
