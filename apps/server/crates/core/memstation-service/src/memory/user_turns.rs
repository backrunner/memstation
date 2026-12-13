//! Preserve the primary evidence and use spare context for short, verbatim user turns.

use std::collections::{HashMap, HashSet};

use memstation_domain::{MemoryDocument, MemoryType, SearchInput};
use memstation_store::lexical::extract_query_terms;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::evidence::{
    EvidenceOptions, MEMORY_FOOTER, MEMORY_READING_GUIDANCE, estimate_evidence_tokens,
};
use crate::conversation::UserTurnSpan;

const MAX_SUPPLEMENT_BYTES: usize = 12 * 1024;
const HEADER: &str = "\n\nUser turns by conversation (recorded time, position, replies omitted)\n";

/// Never displace a primary record to fit interpretation guidance or excerpts.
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
    prompt.insert_str(offset, &extra);
    selected.extend(excerpts);
}

/// Return only the additional prompt text and its source views. The caller must
/// supply ranked, authorized candidates from the same search as the primary records.
/// No extra search or model call is made. A partial segment never counts as a
/// complete source record.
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
    // Leave room for the original records. A long tail of marginal matches
    // should not expand linearly with a deployment's context window.
    if !primary.is_empty() {
        bytes = bytes.min(MAX_SUPPLEMENT_BYTES);
    }
    bytes -= HEADER.len();
    let Some(words) = words.checked_sub(HEADER.split_whitespace().count()) else {
        return (text, sources);
    };
    let mut turns = collect_turns(input, candidates, primary, bytes);
    if turns.is_empty() {
        return (text, sources);
    }
    prioritize(&mut turns, &input.query);

    let mut groups = select_turns(&turns, Space { bytes, words });
    // Render by source time and message position, keeping even simultaneous
    // conversations separate. The first selected rank breaks timestamp ties.
    groups.sort_by_key(|group| (group.turns[0].0.doc.created_at, group.first_rank));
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
        view.metadata.remove("content_hash");
        view.metadata
            .insert("excerpt_sequences".into(), json!(sequences));
        sources.push(view);
    }
    (text, sources)
}

struct ConversationTurns<'a> {
    first_rank: usize,
    stamp: String,
    turns: Vec<(Turn<'a>, String)>,
}

#[derive(Clone, Copy)]
struct Turn<'a> {
    doc: &'a MemoryDocument,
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

// Keep the strongest matches first. A conversation's earliest available
// user message can supply background that later, higher-ranked turns omit.
fn select_turns<'a>(turns: &[Turn<'a>], mut available: Space) -> Vec<ConversationTurns<'a>> {
    let mut groups = HashMap::new();
    let mut admit = |turn: Turn<'a>, space: &mut Space| {
        if turn.quote.len() > space.bytes {
            return false;
        }
        let key = (turn.doc.conversation_id.as_str(), turn.doc.created_at);
        let line = format!("{} {}\n", turn.sequence, turn.quote);
        let stamp = if groups.contains_key(&key) {
            String::new()
        } else {
            format!("\n[{}]\n", turn.doc.created_at.format("%Y-%m-%dT%H:%M:%SZ"))
        };
        let words = line.split_whitespace().count() + usize::from(!stamp.is_empty());
        let bytes = stamp.len() + line.len();
        if bytes > space.bytes || words > space.words {
            return false;
        }
        space.bytes -= bytes;
        space.words -= words;
        let group = groups.entry(key).or_insert_with(|| ConversationTurns {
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

    // A small residual budget can favor fragments over full statements. Only
    // promote when a typical turn could use one of four shares, in both
    // dimensions. Keep the highest-priority match ahead of this reservation.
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
    primary: &[MemoryDocument],
    bytes: usize,
) -> Vec<Turn<'a>> {
    let mut seen = HashSet::new();
    for doc in primary {
        if doc.memory_type == MemoryType::Segment {
            for span in verified_spans(doc) {
                seen.insert((doc.conversation_id.as_str(), span.sequence));
            }
        }
    }
    let mut turns = Vec::new();
    for (rank, doc) in candidates.iter().enumerate() {
        if doc.memory_type != MemoryType::Segment
            || doc.user_id != input.user_id
            || doc.workspace_id != input.workspace_id
            || (!input.generation_id.is_empty() && doc.generation_id != input.generation_id)
            || doc.conversation_id.is_empty()
            || !doc.effective_score.is_finite()
            || doc.effective_score <= 0.0
            || primary.iter().any(|m| m.node_id == doc.node_id)
        {
            continue;
        }
        for span in verified_spans(doc) {
            if span.end - span.start > bytes
                || !seen.insert((doc.conversation_id.as_str(), span.sequence))
            {
                continue;
            }
            turns.push(Turn {
                doc,
                rank,
                sequence: span.sequence,
                quote: &doc.content[span.start..span.end],
                priority: 0.0,
                earliest: false,
            });
        }
    }
    // Include primary spans so an already visible opening is never promoted
    // again via a later turn. No assumption about leading system messages.
    let mut first = HashMap::<&str, i32>::new();
    for (source, sequence) in seen {
        first
            .entry(source)
            .and_modify(|n| *n = (*n).min(sequence))
            .or_insert(sequence);
    }
    for turn in &mut turns {
        turn.earliest = first.get(turn.doc.conversation_id.as_str()) == Some(&turn.sequence);
    }
    turns
}

// A segment's high rank may come from an omitted reply. Reward matches in
// the user text itself, discounting query terms common across the pool.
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
        // The rank prior keeps semantic matches with no literal overlap.
        turn.priority = 1.0 / (1.0 + turn.rank as f64 / 32.0) + weight / (weight + 3.0);
        direct.insert(
            (turn.doc.conversation_id.as_str(), turn.sequence),
            turn.priority,
        );
    }
    // A follow-up often relies on the previous user statement. Propagate
    // only one hop, never across a conversation or a longer gap.
    for turn in turns.iter_mut() {
        for step in [1, 2] {
            if let Some(next) = turn.sequence.checked_add(step)
                && let Some(&score) = direct.get(&(turn.doc.conversation_id.as_str(), next))
            {
                turn.priority = turn.priority.max(0.75 * score);
                break;
            }
        }
    }
    turns.sort_by(|a, b| b.priority.total_cmp(&a.priority));
}

/// Edits can invalidate both the role and the byte boundaries. Fail closed on
/// stale content, invalid UTF-8 offsets, overlapping spans or unknown provenance.
fn verified_spans(doc: &MemoryDocument) -> Vec<UserTurnSpan> {
    let Some(raw) = doc.metadata.get("user_turn_spans") else {
        return Vec::new();
    };
    let Some(hash) = doc.metadata.get("content_hash").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    if hash != hex::encode(Sha256::digest(doc.content.as_bytes())) {
        return Vec::new();
    }
    let Ok(spans) = Vec::<UserTurnSpan>::deserialize(raw) else {
        return Vec::new();
    };
    let mut last_sequence = 0;
    let mut last_end = 0;
    for span in &spans {
        if span.sequence <= last_sequence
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
