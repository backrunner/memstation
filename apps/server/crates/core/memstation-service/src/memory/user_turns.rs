//! Preserve primary evidence and use spare context budget for short, attributable user turns.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use memstation_domain::{MemoryDocument, MemoryType, SearchInput, metadata_bool};
use memstation_store::lexical::extract_query_terms;
use serde::Deserialize;
use serde_json::{Value, json};

use super::evidence::{
    EvidenceOptions, MEMORY_FOOTER, MEMORY_READING_GUIDANCE, estimate_evidence_tokens,
};
use super::timeline::{
    SourceKey, content_intact, conversation_numbers, message_time, session_time, source_key,
    speaker_number,
};
use crate::conversation::MessageSpan;

pub(super) const MAX_SUPPLEMENT_BYTES: usize = 12 * 1024;
const HEADER: &str = "\n\nUser excerpts (conversation, date, position, replies omitted)\n";

/// Appends reading guidance and verified user excerpts into `[Memory Context]`
/// without ever displacing already-packed primary records.
pub(super) fn supplement_injection(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    selected: &mut Vec<MemoryDocument>,
    prompt: &mut String,
    opts: &EvidenceOptions,
) {
    let Some(body) = prompt.strip_suffix(MEMORY_FOOTER) else {
        return;
    };
    let offset = body.len();
    let guided = format!("{body}\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}");
    if guided.len() <= opts.max_bytes
        && estimate_evidence_tokens(&guided) <= opts.max_estimated_tokens
    {
        *prompt = guided;
    }
    let (extra, excerpts) = pack_supplemental_turns(input, candidates, selected, prompt, opts);
    if !extra.is_empty() {
        prompt.insert_str(offset, &extra);
        selected.extend(excerpts);
    }
}

/// Returns only the additional prompt text and its source views. The caller must
/// supply ranked, authorized candidates from the same search as the primary records.
/// No extra search or model call is made.
pub fn pack_supplemental_turns(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    primary: &[MemoryDocument],
    base: &str,
    opts: &EvidenceOptions,
) -> (String, Vec<MemoryDocument>) {
    let mut text = String::new();
    let mut sources = Vec::new();
    let mut bytes = opts.max_bytes.saturating_sub(base.len());
    if opts.max_estimated_tokens > 0 {
        bytes = bytes.min(
            opts.max_estimated_tokens
                .saturating_mul(4)
                .saturating_sub(base.len()),
        );
    }
    if bytes <= HEADER.len()
        || !input.include_segments
        || (!input.memory_types.is_empty() && !input.memory_types.contains(&MemoryType::Segment))
        || input.query.trim().is_empty()
        || input.user_id.trim().is_empty()
        || input.workspace_id.trim().is_empty()
    {
        return (text, sources);
    }
    let words = if opts.max_estimated_tokens == 0 {
        usize::MAX
    } else {
        (opts.max_estimated_tokens / 2).saturating_sub(base.split_whitespace().count())
    };
    if !primary.is_empty() {
        bytes = bytes.min(MAX_SUPPLEMENT_BYTES);
    }
    bytes -= HEADER.len();
    let Some(words) = words.checked_sub(HEADER.split_whitespace().count()) else {
        return (text, sources);
    };

    let mut all_docs: Vec<&MemoryDocument> = Vec::with_capacity(primary.len() + candidates.len());
    all_docs.extend(primary.iter());
    all_docs.extend(candidates.iter());
    let mut aliases: HashMap<SourceKey<'_>, usize> = HashMap::new();
    for (k, v) in conversation_numbers(primary) {
        aliases.insert(k, v);
    }
    for doc in &all_docs {
        if !doc.conversation_id.is_empty() {
            let next = aliases.len() + 1;
            aliases.entry(source_key(doc)).or_insert(next);
        }
    }

    let mut turns = collect_turns(input, candidates, primary, bytes);
    if turns.is_empty() {
        return (text, sources);
    }
    prioritize(&mut turns, &input.query);

    let mut groups = select_turns(&turns, &aliases, Space { bytes, words });
    groups.sort_by_key(|group| (session_time(group.turns[0].0.doc), group.first_rank));

    let mut excerpts = HashMap::<usize, Vec<(i32, &str)>>::new();
    for mut group in groups {
        if text.is_empty() {
            text.push_str(HEADER);
        }
        text.push_str(&group.stamp);
        group.turns.sort_by_key(|(turn, _)| turn.sequence);
        for (turn, line) in group.turns {
            text.push_str(&line);
            excerpts
                .entry(turn.rank)
                .or_default()
                .push((turn.sequence, turn.quote));
        }
    }

    for (rank, doc) in candidates.iter().enumerate() {
        let Some(parts) = excerpts.remove(&rank) else {
            continue;
        };
        let mut view = doc.clone();
        let (sequences, quotes): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
        view.content = quotes.join("\n[...]\n");
        view.metadata.remove("user_turn_spans");
        view.metadata.remove("assistant_turn_spans");
        view.metadata.remove("content_hash");
        view.metadata
            .insert("excerpt_sequences".into(), json!(sequences));
        sources.push(view);
    }
    (text, sources)
}

pub(super) fn can_quote(input: &SearchInput, doc: &MemoryDocument) -> bool {
    if doc.memory_type != MemoryType::Segment
        || doc.user_id != input.user_id
        || doc.workspace_id != input.workspace_id
        || (!input.generation_id.is_empty() && doc.generation_id != input.generation_id)
        || doc.conversation_id.is_empty()
        || !doc.effective_score.is_finite()
        || doc.effective_score <= 0.0
        || metadata_bool(&doc.metadata, "is_superseded")
        || matches!(
            doc.status.as_str(),
            "source_invalidated" | "archived" | "deleted"
        )
    {
        return false;
    }
    let start = doc.metadata.get("start_sequence").and_then(Value::as_i64);
    let end = doc.metadata.get("end_sequence").and_then(Value::as_i64);
    let Some((s, e)) = start.zip(end) else {
        return false;
    };
    s > 0 && e >= s && !verified_spans(doc).is_empty()
}

struct ConversationTurns<'a> {
    first_rank: usize,
    stamp: String,
    turns: Vec<(Turn<'a>, String)>,
}

#[derive(Clone, Copy)]
struct Turn<'a> {
    doc: &'a MemoryDocument,
    source: SourceKey<'a>,
    rank: usize,
    sequence: i32,
    quote: &'a str,
    priority: f64,
    earliest: bool,
}

#[derive(Clone, Copy)]
struct Space {
    bytes: usize,
    words: usize,
}

fn format_turn_line(turn: &Turn<'_>, conv_num: usize) -> String {
    let mut prefix = format!("#{}", turn.sequence);
    if let Some(ts) = message_time(turn.doc, turn.sequence) {
        let _ = write!(prefix, " {}", ts.format("%Y-%m-%d %a %H:%M:%S%:z"));
    }
    if let Some(person) = speaker_number(turn.doc, turn.sequence) {
        let _ = write!(prefix, " C{conv_num}-P{person}");
    }
    format!("{prefix} {}\n", turn.quote)
}

fn format_group_stamp(doc: &MemoryDocument, conv_num: usize) -> String {
    let session = session_time(doc);
    if session.timestamp() == 0 {
        format!("\n[C{conv_num} session date unavailable]\n")
    } else {
        format!(
            "\n[C{conv_num} session {}]\n",
            session.format("%Y-%m-%d %a %H:%M%:z")
        )
    }
}

fn select_turns<'a>(
    turns: &[Turn<'a>],
    aliases: &HashMap<SourceKey<'a>, usize>,
    mut available: Space,
) -> Vec<ConversationTurns<'a>> {
    let mut groups: HashMap<SourceKey<'a>, ConversationTurns<'a>> = HashMap::new();
    let mut admit = |turn: Turn<'a>, space: &mut Space| {
        if turn.quote.len() > space.bytes {
            return false;
        }
        let conv_num = aliases.get(&turn.source).copied().unwrap_or(1);
        let line = format_turn_line(&turn, conv_num);
        let stamp = if groups.contains_key(&turn.source) {
            String::new()
        } else {
            format_group_stamp(turn.doc, conv_num)
        };
        let words = line.split_whitespace().count() + stamp.split_whitespace().count();
        let bytes = stamp.len() + line.len();
        if bytes > space.bytes || words > space.words {
            return false;
        }
        space.bytes -= bytes;
        space.words -= words;
        let group = groups
            .entry(turn.source)
            .or_insert_with(|| ConversationTurns {
                first_rank: turn.rank,
                stamp,
                turns: Vec::new(),
            });
        group.turns.push((turn, line));
        true
    };

    let mut reserve = Space {
        bytes: available.bytes / 3,
        words: available.words / 3,
    };
    available.bytes -= reserve.bytes;
    available.words -= reserve.words;

    let prefix = turns
        .iter()
        .take_while(|&&turn| admit(turn, &mut available))
        .count();
    let tail = &turns[prefix..];

    let compact = |turn: &Turn<'_>| {
        turn.quote.len() <= reserve.bytes / 4
            && turn.quote.split_whitespace().count() <= reserve.words / 4
    };
    let sufficient_room =
        prefix > 0 && turns.iter().filter(|turn| compact(turn)).count() >= turns.len().div_ceil(2);
    let mut leads: Vec<_> = tail
        .iter()
        .enumerate()
        .filter(|(_, turn)| sufficient_room && turn.earliest && compact(turn))
        .collect();
    leads.sort_by_key(|(_, turn)| turn.sequence);
    let mut promoted = HashSet::new();
    for (index, &turn) in leads {
        if admit(turn, &mut reserve) {
            promoted.insert(index);
        }
    }
    available.bytes += reserve.bytes;
    available.words += reserve.words;
    for (index, &turn) in tail.iter().enumerate() {
        if !promoted.contains(&index) {
            admit(turn, &mut available);
        }
    }
    groups.into_values().collect()
}

fn collect_turns<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    primary: &'a [MemoryDocument],
    bytes: usize,
) -> Vec<Turn<'a>> {
    let mut seen: HashSet<(SourceKey<'a>, i32)> = HashSet::new();
    for doc in primary {
        if doc.memory_type == MemoryType::Segment {
            let sk = source_key(doc);
            for span in verified_spans(doc) {
                seen.insert((sk, span.sequence));
            }
            if metadata_bool(&doc.metadata, "source_context")
                && let Some(seq) = doc
                    .metadata
                    .get("start_sequence")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
            {
                seen.insert((sk, seq));
            }
        }
    }

    let mut turns = Vec::new();
    for (rank, doc) in candidates.iter().enumerate() {
        if !can_quote(input, doc)
            || primary
                .iter()
                .any(|m| !m.node_id.is_empty() && m.node_id == doc.node_id)
        {
            continue;
        }
        let sk = source_key(doc);
        for span in verified_spans(doc) {
            if span.end - span.start > bytes || !seen.insert((sk, span.sequence)) {
                continue;
            }
            turns.push(Turn {
                doc,
                source: sk,
                rank,
                sequence: span.sequence,
                quote: &doc.content[span.start..span.end],
                priority: 0.0,
                earliest: false,
            });
        }
    }

    let mut first = HashMap::<SourceKey<'a>, i32>::new();
    for &(sk, sequence) in &seen {
        first
            .entry(sk)
            .and_modify(|n| *n = (*n).min(sequence))
            .or_insert(sequence);
    }
    for turn in &mut turns {
        turn.earliest = first.get(&turn.source) == Some(&turn.sequence);
    }
    turns
}

fn prioritize(turns: &mut [Turn<'_>], query: &str) {
    let query_terms: HashSet<_> = extract_query_terms(query).into_iter().collect();
    let mut frequency = HashMap::<String, usize>::new();
    let matches: Vec<_> = turns
        .iter()
        .map(|turn| {
            let mut terms = extract_query_terms(&turn.quote["user: ".len()..]);
            terms.retain(|term| query_terms.contains(term));
            for term in &terms {
                *frequency.entry(term.clone()).or_default() += 1;
            }
            terms
        })
        .collect();
    let count = turns.len() as f64;
    let mut direct = HashMap::new();
    for (turn, terms) in turns.iter_mut().zip(matches) {
        let weight: f64 = terms
            .iter()
            .map(|term| ((1.0 + count) / (1.0 + frequency[term] as f64)).ln())
            .sum();
        turn.priority = 1.0 / (1.0 + turn.rank as f64 / 32.0) + weight / (weight + 3.0);
        direct.insert((turn.source, turn.sequence), turn.priority);
    }
    for turn in turns.iter_mut() {
        for step in [1, 2] {
            if let Some(next) = turn.sequence.checked_add(step)
                && let Some(&score) = direct.get(&(turn.source, next))
            {
                turn.priority = turn.priority.max(0.75 * score);
                break;
            }
        }
    }
    turns.sort_by(|a, b| {
        b.priority
            .total_cmp(&a.priority)
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| a.sequence.cmp(&b.sequence))
    });
}

/// Edits can invalidate both the role and the byte boundaries. Fail closed on
/// stale content, invalid UTF-8 offsets, overlapping spans or unknown provenance.
pub(super) fn verified_spans(doc: &MemoryDocument) -> Vec<MessageSpan> {
    let Some(raw) = doc.metadata.get("user_turn_spans") else {
        return Vec::new();
    };
    if !content_intact(doc) {
        return Vec::new();
    }
    let start_bound = doc
        .metadata
        .get("start_sequence")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let end_bound = doc
        .metadata
        .get("end_sequence")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    if start_bound <= 0 || end_bound < start_bound {
        return Vec::new();
    }
    let Ok(spans) = Vec::<MessageSpan>::deserialize(raw) else {
        return Vec::new();
    };
    let mut last_sequence = 0;
    let mut last_end = 0;
    for span in &spans {
        let seq_i64 = i64::from(span.sequence);
        if span.sequence <= last_sequence
            || seq_i64 < start_bound
            || seq_i64 > end_bound
            || span.start < last_end
            || !doc
                .content
                .get(span.start..span.end)
                .and_then(|s| s.strip_prefix("user: "))
                .is_some_and(|s| !s.trim().is_empty())
            || (span.start > 0 && doc.content.as_bytes()[span.start - 1] != b'\n')
            || (span.end < doc.content.len() && doc.content.as_bytes()[span.end] != b'\n')
        {
            return Vec::new();
        }
        last_sequence = span.sequence;
        last_end = span.end;
    }
    spans
}
