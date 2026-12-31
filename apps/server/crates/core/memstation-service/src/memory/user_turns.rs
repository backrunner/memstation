//! Coordinate primary exchanges and short, attributable user turns within one prompt.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use memstation_domain::{MemoryDocument, MemoryType, SearchInput, metadata_bool};
use memstation_store::lexical::{LiteralMatcher, extract_query_terms};
use serde::Deserialize;
use serde_json::{Value, json};

use super::evidence::{
    EvidenceOptions, MEMORY_FOOTER, MEMORY_READING_GUIDANCE, estimate_evidence_tokens, word_count,
};
use super::timeline::{
    SourceKey, content_intact, conversation_numbers, message_time, session_time, source_key,
    speaker_number,
};
use crate::conversation::MessageSpan;

mod exchanges;
mod refill;
pub(super) use refill::{complete_after_compaction, refill_user_turns};

type RequiredTurns<'a> = HashSet<(SourceKey<'a>, &'a str, i32)>;
type Renderer = fn(&[MemoryDocument]) -> String;

pub(super) const MAX_SUPPLEMENT_BYTES: usize = 12 * 1024;
const HEADER: &str = "\n\nUser excerpts (conversation, date, position, replies omitted)\n";

/// First establish the affordable whole-record window and its spare excerpts.
/// An exchange may only yield space if its original user turns fit as well.
pub(super) fn supplement_injection(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    selected: &mut Vec<MemoryDocument>,
    prompt: &mut String,
    opts: &EvidenceOptions,
    under_pressure: Option<Renderer>,
) -> Option<ClockPatch> {
    let body = prompt.strip_suffix(MEMORY_FOOTER)?;
    let offset = body.len();
    let mut space = Space::remaining(prompt, opts);
    let has_guidance = opts.max_estimated_tokens > 0 && space.reserve_guidance();
    if has_guidance {
        prompt.insert_str(offset, &format!("\n{MEMORY_READING_GUIDANCE}"));
    }
    let whole_count = selected.len();
    let groups = pack_turns(input, candidates, selected, space, &RequiredTurns::new());
    let (excerpts, clocks) = append_reserved(candidates, groups, prompt, offset);
    selected.extend(excerpts);
    if let Some(render) = under_pressure
        && let Some((records, text, revised)) = exchanges::rebalance(
            input,
            candidates,
            selected.split_at(whole_count),
            prompt,
            has_guidance,
            render,
        )
    {
        *selected = records;
        *prompt = text;
        return revised;
    }
    clocks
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
    let groups = pack_turns(
        input,
        candidates,
        primary,
        Space::remaining(base, opts),
        &RequiredTurns::new(),
    );
    render_turns(candidates, groups, HEADER)
}

fn pack_turns<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    primary: &[MemoryDocument],
    space: Space,
    required: &RequiredTurns<'_>,
) -> Vec<ConversationTurns<'a>> {
    let Space { mut bytes, words } = space;
    if bytes <= HEADER.len()
        || !input.include_segments
        || (!input.memory_types.is_empty() && !input.memory_types.contains(&MemoryType::Segment))
        || input.query.trim().is_empty()
        || input.user_id.trim().is_empty()
        || input.workspace_id.trim().is_empty()
    {
        return Vec::new();
    }
    if !primary.is_empty() {
        bytes = bytes.min(MAX_SUPPLEMENT_BYTES);
    }
    bytes -= HEADER.len();
    let Some(words) = words.checked_sub(word_count(HEADER)) else {
        return Vec::new();
    };

    let space = Space { bytes, words };
    if !space.can_fit_line("user: ".len() + 1, true) {
        return Vec::new();
    }

    let mut turns = collect_turns(input, candidates, primary, bytes, |_| true);
    // A first turn must pay for a conversation stamp. Only skip the whole
    // ranking pass: even an unaffordable turn can influence a neighbour's score.
    if !turns.iter().any(|turn| space.can_start(turn.quote)) {
        return Vec::new();
    }
    prioritize(&mut turns, &input.query);

    if !required.is_empty() {
        let pinned =
            |t: &Turn<'_>| required.contains(&(source_key(t.doc), t.doc.id.as_str(), t.sequence));
        turns.sort_by_key(|t| !pinned(t));
        if turns.iter().take_while(|t| pinned(t)).count() != required.len() {
            return Vec::new();
        }
    }
    let groups = select_turns(&turns, space, required.len());
    // Trading away a complete reply must expose at least one additional
    // direct match. A larger set of incidental short messages is insufficient.
    if !required.is_empty()
        && !groups.iter().flat_map(|g| &g.turns).any(|(t, _)| {
            t.direct && !required.contains(&(source_key(t.doc), t.doc.id.as_str(), t.sequence))
        })
    {
        return Vec::new();
    }
    groups
}

/// A replacement for one generated section. Earlier selections pay the full
/// reservation, including links, even when a shorter rendering is possible.
pub(super) struct ClockPatch {
    offset: usize,
    reserved: String,
    compact: String,
    pub(super) sessions: SessionLabels,
}

impl ClockPatch {
    pub(super) fn apply(&self, prompt: &mut String, prefix_savings: usize) -> bool {
        let Some(start) = self.offset.checked_sub(prefix_savings) else {
            return false;
        };
        let range = start..start + self.reserved.len();
        if self.compact.len() >= self.reserved.len()
            || prompt.get(range.clone()) != Some(self.reserved.as_str())
        {
            return false;
        }
        prompt.replace_range(range, &self.compact);
        true
    }
}

/// Final layout edits. Only a renderer can register a group header. A
/// quotation may itself contain any number of identical-looking labels.
#[derive(Default)]
pub(super) struct SessionLabels(Vec<(usize, String, usize)>);

impl SessionLabels {
    fn record(&mut self, groups: &[ConversationTurns<'_>], mut offset: usize) {
        for group in groups {
            if group
                .turns
                .iter()
                .all(|(t, _)| message_time(t.doc, t.sequence).is_some())
                && let Some((stamp, _)) = group.stamp.split_once("]\n")
            {
                let number = group.turns[0].0.conversation_number;
                self.0.push((offset, format!("{stamp}]\n"), number));
            }
            offset += group.stamp.len()
                + group
                    .turns
                    .iter()
                    .map(|(_, line)| line.len())
                    .sum::<usize>();
        }
    }

    /// Rebuild the suffix in one pass. Commit only if every generated
    /// stamp is still at its expected position after earlier compaction.
    pub(super) fn apply(&self, prompt: &mut String, prefix_savings: usize) -> bool {
        let Some(first) = self.0.first().and_then(|v| v.0.checked_sub(prefix_savings)) else {
            return false;
        };
        let mut cursor = first;
        let mut suffix = String::with_capacity(prompt.len().saturating_sub(first));
        for (offset, stamp, number) in &self.0 {
            let start = offset - prefix_savings;
            let Some(text) = prompt.get(cursor..start) else {
                return false;
            };
            cursor = start + stamp.len();
            if prompt.get(start..cursor) != Some(stamp.as_str()) {
                return false;
            }
            suffix.push_str(text);
            let _ = writeln!(suffix, "\n[C{number}]");
        }
        suffix.push_str(&prompt[cursor..]);
        prompt.replace_range(first.., &suffix);
        true
    }
}

fn append_reserved(
    candidates: &[MemoryDocument],
    mut groups: Vec<ConversationTurns<'_>>,
    prompt: &mut String,
    offset: usize,
) -> (Vec<MemoryDocument>, Option<ClockPatch>) {
    // Retain the exact typed lines before compacting. Never infer a section
    // boundary from a speaker label or timestamp in an original quotation.
    let mut reserved = String::new();
    for group in &mut groups {
        if reserved.is_empty() {
            reserved.push_str(HEADER);
        }
        reserved.push_str(&group.stamp);
        for (_, line) in &group.turns {
            reserved.push_str(line);
        }
        refill::share_excerpt_clock(group);
    }
    prompt.insert_str(offset, &reserved);
    let mut sessions = SessionLabels::default();
    sessions.record(&groups, offset + HEADER.len());
    let (compact, views) = render_turns(candidates, groups, HEADER);
    let clocks = ((compact.len() < reserved.len() || !sessions.0.is_empty())
        && word_count(&compact) <= word_count(&reserved))
    .then_some(ClockPatch {
        offset,
        reserved,
        compact,
        sessions,
    });
    (views, clocks)
}

fn order_groups(groups: &mut [ConversationTurns<'_>]) {
    groups.sort_by_key(|group| (session_time(group.turns[0].0.doc), group.first_rank));
    for group in groups {
        group.turns.sort_by_key(|(turn, _)| turn.sequence);
    }
}

fn render_turns(
    candidates: &[MemoryDocument],
    groups: Vec<ConversationTurns<'_>>,
    heading: &str,
) -> (String, Vec<MemoryDocument>) {
    let (text, mut excerpts) = render_groups(groups, heading);
    let mut sources = Vec::new();
    for (rank, doc) in candidates.iter().enumerate() {
        if let Some(parts) = excerpts.remove(&rank) {
            sources.push(excerpt_view(doc, parts));
        }
    }
    (text, sources)
}

type ExcerptParts<'a> = Vec<(i32, &'a str)>;

fn render_groups<'a>(
    groups: Vec<ConversationTurns<'a>>,
    heading: &str,
) -> (String, HashMap<usize, ExcerptParts<'a>>) {
    let mut text = String::new();
    let mut excerpts = HashMap::<usize, ExcerptParts<'_>>::new();
    for group in groups {
        if text.is_empty() {
            text.push_str(heading);
        }
        text.push_str(&group.stamp);
        for (turn, line) in group.turns {
            text.push_str(&line);
            excerpts
                .entry(turn.rank)
                .or_default()
                .push((turn.sequence, turn.quote));
        }
    }
    (text, excerpts)
}

/// Stored segments link consecutive messages in order. One message may
/// carry several parts. Never assign omitted replies to a user excerpt.
pub(super) fn links_match_range(doc: &MemoryDocument, start: i64, end: i64) -> bool {
    if doc.source_refs.is_empty() {
        return true;
    }
    let mut seen = HashSet::new();
    for parts in doc
        .source_refs
        .chunk_by(|a, b| a.message_id == b.message_id)
    {
        let first = &parts[0];
        if first.message_id.trim().is_empty()
            || first.revision <= 0
            || !seen.insert(&first.message_id)
            || parts.iter().enumerate().any(|(i, r)| {
                r.workspace_id != doc.workspace_id
                    || r.revision != first.revision
                    || usize::try_from(r.part_index) != Ok(i)
                    || r.span.is_some()
            })
        {
            return false;
        }
    }
    usize::try_from(end - start + 1) == Ok(seen.len())
}

/// Return a message body only when its position is visible. A role label
/// or an excerpt delimiter can also occur literally inside a message.
pub(super) fn cited_turn<'a>(
    view: &'a MemoryDocument,
    candidates: &'a [MemoryDocument],
    sequence: i64,
) -> Option<&'a str> {
    let excerpt = view.metadata.get("excerpt_sequences");
    let original = if excerpt.is_some() {
        candidates.iter().find(|d| {
            d.memory_type == MemoryType::Segment
                && d.id == view.id
                && d.node_id == view.node_id
                && d.revision == view.revision
                && source_key(d) == source_key(view)
        })?
    } else {
        view
    };
    let start = original.metadata.get("start_sequence")?.as_i64()?;
    let end = original.metadata.get("end_sequence")?.as_i64()?;
    if start <= 0 || !(start..=end).contains(&sequence) || !links_match_range(original, start, end)
    {
        return None;
    }
    if excerpt.is_none() && start == end {
        if metadata_bool(&view.metadata, "source_context") {
            let role = view.metadata.get("role")?.as_str()?;
            if !matches!(role, "user" | "tool") {
                return None;
            }
            return view.content.strip_prefix(role)?.strip_prefix(": ");
        }
        if let Some(body) = view.content.strip_prefix("tool: ")
            && content_intact(view)
        {
            return Some(body);
        }
    }

    let mut spans = verified_spans(original).into_iter();
    let line = if let Some(shown) = excerpt {
        // Rebuild the exact view from the ordered original spans. Never
        // infer positions from text or from a gap between two excerpts.
        let mut remaining = view.content.as_str();
        let mut cited = None;
        for (index, n) in shown.as_array()?.iter().enumerate() {
            if index > 0 {
                remaining = remaining.strip_prefix(EXCERPT_SEPARATOR)?;
            }
            let n = n.as_i64()?;
            let span = spans.find(|s| i64::from(s.sequence) == n)?;
            let line = &original.content[span.start..span.end];
            if n == sequence {
                cited = Some(line);
            }
            remaining = remaining.strip_prefix(line)?;
        }
        if !remaining.is_empty() {
            return None;
        }
        cited?
    } else {
        let span = spans.find(|s| i64::from(s.sequence) == sequence)?;
        &original.content[span.start..span.end]
    };
    line.strip_prefix("user: ")
}

const EXCERPT_SEPARATOR: &str = "\n[...]\n";

pub(super) fn excerpt_view(doc: &MemoryDocument, parts: Vec<(i32, &str)>) -> MemoryDocument {
    let (sequences, quotes): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
    let mut view = doc.clone();
    view.content = quotes.join(EXCERPT_SEPARATOR);
    if !view.source_refs.is_empty() {
        let mut seq = doc.metadata["start_sequence"].as_i64().unwrap() - 1;
        view.source_refs.retain(|r| {
            if r.part_index == 0 {
                seq += 1;
            }
            i32::try_from(seq).is_ok_and(|n| sequences.binary_search(&n).is_ok())
        });
    }
    for field in ["message_times", "message_speakers"] {
        if let Some(values) = view.metadata.get_mut(field).and_then(Value::as_object_mut) {
            values.retain(|k, _| k.parse().is_ok_and(|n| sequences.binary_search(&n).is_ok()));
        }
    }
    for key in [
        "user_turn_spans",
        "assistant_turn_spans",
        "content_hash",
        "overlap_prefix",
        "overlap_suffix",
        "start_sequence",
        "end_sequence",
        "source_turn",
    ] {
        view.metadata.remove(key);
    }
    view.metadata
        .insert("excerpt_sequences".into(), json!(sequences));
    view
}

pub(super) fn can_quote(input: &SearchInput, doc: &MemoryDocument) -> bool {
    !quotable_spans(input, doc).is_empty()
}

fn quotable_spans(input: &SearchInput, doc: &MemoryDocument) -> Vec<MessageSpan> {
    if doc.memory_type != MemoryType::Segment
        || !super::engine::in_workspace_scope(doc, &input.user_id, &input.workspace_id)
        || (!input.generation_id.is_empty() && doc.generation_id != input.generation_id)
        || doc.conversation_id.is_empty()
        || !doc.effective_score.is_finite()
        || doc.effective_score <= 0.0
        || metadata_bool(&doc.metadata, "is_superseded")
    {
        return Vec::new();
    }
    let start = doc.metadata.get("start_sequence").and_then(Value::as_i64);
    let end = doc.metadata.get("end_sequence").and_then(Value::as_i64);
    let Some((s, e)) = start.zip(end) else {
        return Vec::new();
    };
    if s <= 0 || e < s || !links_match_range(doc, s, e) {
        return Vec::new();
    }
    verified_spans(doc)
}

struct ConversationTurns<'a> {
    first_rank: usize,
    stamp: String,
    turns: Vec<(Turn<'a>, String)>,
}

#[derive(Clone, Copy)]
struct Turn<'a> {
    doc: &'a MemoryDocument,
    conversation_number: usize,
    rank: usize,
    sequence: i32,
    quote: &'a str,
    priority: f64,
    direct: bool,
    earliest: bool,
}

#[derive(Clone, Copy)]
struct Space {
    bytes: usize,
    words: usize,
}

impl Space {
    fn remaining(base: &str, opts: &EvidenceOptions) -> Self {
        let cap = opts.max_estimated_tokens;
        if cap == 0 {
            return Self {
                bytes: opts.max_bytes.saturating_sub(base.len()),
                words: usize::MAX,
            };
        }
        // The estimate is the larger of ceil(bytes / 4) and twice the
        // word count. Both limits must hold after adding each part.
        let bytes = opts
            .max_bytes
            .min(cap.saturating_mul(4))
            .saturating_sub(base.len());
        let words = if bytes == 0 {
            0
        } else {
            (cap / 2).saturating_sub(word_count(base))
        };
        Self { bytes, words }
    }

    fn after(self, text: &str) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(text.len()),
            words: self.words.saturating_sub(word_count(text)),
        }
    }

    // Guidance and the footer both start on a new line, so their word
    // counts add exactly. Reuse the balance for the excerpt pass.
    fn reserve_guidance(&mut self) -> bool {
        let bytes = 1 + MEMORY_READING_GUIDANCE.len();
        let words = word_count(MEMORY_READING_GUIDANCE);
        if bytes > self.bytes || words > self.words {
            return false;
        }
        self.bytes -= bytes;
        self.words -= words;
        true
    }

    // Lower bounds for a single-digit position and the shortest group header.
    // Timestamps, speaker labels and larger numbers can only add to these.
    const LINE_BYTES: usize = "#1 \n".len();
    const STAMP_BYTES: usize = "\n[C1 session date unavailable]\n".len();
    const STAMP_WORDS: usize = 4;

    fn can_fit_line(self, quote_bytes: usize, new_group: bool) -> bool {
        // Position, role and nonempty body, plus a stamp once per group.
        let (bytes, words) = if new_group {
            (Self::LINE_BYTES + Self::STAMP_BYTES, 3 + Self::STAMP_WORDS)
        } else {
            (Self::LINE_BYTES, 3)
        };
        self.bytes >= quote_bytes + bytes && self.words >= words
    }

    fn can_start(self, quote: &str) -> bool {
        if !self.can_fit_line(quote.len(), true) {
            return false;
        }
        let words = self.words - Self::STAMP_WORDS - 1;
        // Each word after the first needs at least one separator byte.
        words >= quote.len().div_ceil(2) || quote.split_whitespace().nth(words).is_none()
    }
}

pub(super) fn format_excerpt_line(
    doc: &MemoryDocument,
    sequence: i32,
    quote: &str,
    conv_num: usize,
) -> String {
    let mut prefix = format!("#{sequence}");
    if let Some(ts) = message_time(doc, sequence) {
        let _ = write!(prefix, " {}", ts.format("%Y-%m-%d %a %H:%M:%S%:z"));
    }
    speaker_line(prefix, doc, sequence, quote, conv_num)
}

fn speaker_line(
    mut prefix: String,
    doc: &MemoryDocument,
    sequence: i32,
    quote: &str,
    conv_num: usize,
) -> String {
    if let Some(person) = speaker_number(doc, sequence) {
        let _ = write!(prefix, " C{conv_num}-P{person}");
    }
    format!("{prefix} {quote}\n")
}

pub(super) fn format_group_stamp(doc: &MemoryDocument, conv_num: usize) -> String {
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
    mut available: Space,
    pinned: usize,
) -> Vec<ConversationTurns<'a>> {
    let mut groups: HashMap<usize, ConversationTurns<'a>> = HashMap::new();
    let mut admit = |turn: Turn<'a>, space: &mut Space| {
        let conv_num = turn.conversation_number;
        if space.words < 3 || turn.quote.len() > space.bytes {
            return false;
        }
        let started = groups.contains_key(&conv_num);
        if !space.can_fit_line(turn.quote.len(), !started) {
            return false;
        }
        let line = format_excerpt_line(turn.doc, turn.sequence, turn.quote, conv_num);
        let stamp = if started {
            String::new()
        } else {
            format_group_stamp(turn.doc, conv_num)
        };
        let words = word_count(&line) + word_count(&stamp);
        let bytes = stamp.len() + line.len();
        if bytes > space.bytes || words > space.words {
            return false;
        }
        space.bytes -= bytes;
        space.words -= words;
        let group = groups.entry(conv_num).or_insert_with(|| ConversationTurns {
            first_rank: turn.rank,
            stamp,
            turns: Vec::new(),
        });
        group.turns.push((turn, line));
        true
    };

    let (fixed, turns) = turns.split_at(pinned);
    if !fixed.iter().all(|&turn| admit(turn, &mut available)) {
        return Vec::new();
    }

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
        turn.quote.len() <= reserve.bytes / 4 && word_count(turn.quote) <= reserve.words / 4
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
    let mut groups: Vec<_> = groups.into_values().collect();
    order_groups(&mut groups);
    groups
}

fn collect_turns<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    primary: &[MemoryDocument],
    bytes: usize,
    eligible: impl Fn(&MemoryDocument) -> bool,
) -> Vec<Turn<'a>> {
    // Resolve the full source key once per document. Request-local numbers
    // preserve revision and scope boundaries in every per-turn lookup.
    let mut aliases = conversation_numbers(primary);
    let mut seen = HashSet::new();
    for doc in primary {
        if doc.memory_type == MemoryType::Segment
            && let Some(&number) = aliases.get(&source_key(doc))
        {
            for span in verified_spans(doc) {
                seen.insert((number, span.sequence));
            }
            if metadata_bool(&doc.metadata, "source_context")
                && let Some(seq) = doc
                    .metadata
                    .get("start_sequence")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
            {
                seen.insert((number, seq));
            }
        }
    }

    let mut turns = Vec::new();
    for (rank, doc) in candidates.iter().enumerate() {
        if doc.conversation_id.is_empty() {
            continue;
        }
        // Number candidates in their original order, including those whose
        // turns will be omitted, so speaker labels agree with the primary text.
        let next = aliases.len() + 1;
        let number = *aliases.entry(source_key(doc)).or_insert(next);
        if !eligible(doc)
            || primary
                .iter()
                .any(|m| !m.node_id.is_empty() && m.node_id == doc.node_id)
        {
            continue;
        }
        for span in quotable_spans(input, doc) {
            if span.end - span.start > bytes || !seen.insert((number, span.sequence)) {
                continue;
            }
            turns.push(Turn {
                doc,
                conversation_number: number,
                rank,
                sequence: span.sequence,
                quote: &doc.content[span.start..span.end],
                priority: 0.0,
                direct: false,
                earliest: false,
            });
        }
    }

    let mut first = vec![i32::MAX; aliases.len() + 1];
    for (number, sequence) in seen {
        first[number] = first[number].min(sequence);
    }
    for turn in &mut turns {
        turn.earliest = first[turn.conversation_number] == turn.sequence;
    }
    turns
}

fn weigh_direct_matches(turns: &mut [Turn<'_>], query: &str) {
    let query_terms: HashSet<_> = extract_query_terms(query).into_iter().collect();
    let matcher = LiteralMatcher::new(&query_terms);
    let mut frequency = HashMap::<&str, usize>::new();
    let matches: Vec<_> = turns
        .iter()
        .map(|turn| {
            let terms = matcher.matches(&turn.quote["user: ".len()..]);
            for &term in &terms {
                *frequency.entry(term).or_default() += 1;
            }
            terms
        })
        .collect();
    let count = turns.len() as f64;
    for (turn, terms) in turns.iter_mut().zip(matches) {
        turn.direct = !terms.is_empty();
        let weight: f64 = terms
            .iter()
            .map(|term| ((1.0 + count) / (1.0 + frequency[term] as f64)).ln())
            .sum();
        turn.priority = weight;
    }
}

fn prioritize(turns: &mut [Turn<'_>], query: &str) {
    weigh_direct_matches(turns, query);
    let mut direct = HashMap::new();
    for turn in turns.iter_mut() {
        let weight = turn.priority;
        turn.priority = 1.0 / (1.0 + turn.rank as f64 / 32.0) + weight / (weight + 3.0);
        direct.insert((turn.conversation_number, turn.sequence), turn.priority);
    }
    for turn in turns.iter_mut() {
        for step in [1, 2] {
            if let Some(next) = turn.sequence.checked_add(step)
                && let Some(&score) = direct.get(&(turn.conversation_number, next))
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
