//! Select complete, attributable user messages and verified replies within the shared budget.

mod budget;
pub(super) mod choices;
mod coverage;
mod duplicates;
mod holdings;
mod joint;
mod period;
mod promotions;
mod recurring;
mod replies;
pub(super) use budget::QuoteBudget;
use promotions::{add_inventory_detail, promotion_candidates};
pub(super) use replies::Completion;

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat};
use memstation_domain::{MemoryDocument, MemoryType, SearchInput};
use memstation_store::lexical::{extract_query_terms, tokenize_weighted};
use serde::Deserialize;
use serde_json::json;

use super::calendar::{References, without_date_references};
use super::evidence::{
    EvidenceOptions, MEMORY_FOOTER, MEMORY_READING_GUIDANCE, estimate_evidence_tokens,
};
use super::measurements::Dimension;
use super::salience::{Report, advice_subject, reports_event, states_constraint, states_price};
use super::timeline::{
    SourceKey, content_intact, conversation_numbers, message_time, session_time, source_key,
    speaker_number,
};
use crate::conversation::{MessageSpan, segment_id};

pub(super) const MAX_SUPPLEMENT_BYTES: usize = 12 * 1024;
const HEADER: &str = "\n\nUser excerpts (conversation, date, position, replies omitted)\n";

/// Sorted positions into this request's verified quotes. Intermediate
/// allocations do not need owned documents or serialized metadata.
#[derive(Default, Clone)]
pub(super) struct Selection {
    // One verified answer immediately after the leading user excerpt.
    reply: Option<MessageSpan>,
    visible: Vec<usize>,
    displacement: Option<Displacement>,
    // Reserve the original allocation when widening. Otherwise each
    // doubling can turn filtered examples into more unrelated quotes.
    withheld: Vec<usize>,
}

// A promoted statement can be shorter or longer than the original
// selection. Keep both costs so widening can try the original allocation.
#[derive(Clone)]
struct Displacement {
    original: Vec<usize>,
    before: Space,
    after: Space,
    // Exchanging several low-information requests for a complementary
    // statement must not open unrelated slots while the window grows.
    additions_only: bool,
}

pub(super) struct Repack {
    pub omit: Vec<(usize, usize)>,
    pub required: Selection,
}

impl Selection {
    pub(super) fn can_complete_inventory(&self) -> bool {
        self.reply.is_none() && self.withheld.is_empty() && self.displacement.is_none()
    }
    pub(super) fn added_to(&self, prior: &Selection) -> bool {
        self.visible.iter().any(|i| !prior.contains(*i))
    }
    fn from_positions(mut visible: Vec<usize>) -> Self {
        visible.sort_unstable();
        Self {
            visible,
            ..Self::default()
        }
    }

    pub(super) fn expansion_base(&self) -> Option<Selection> {
        self.displacement
            .as_ref()
            .map(|d| Self::from_positions(d.original.clone()))
    }

    // When an earlier promotion still needs its space, carry forward the
    // new positions from an ordinary expansion, but not the questions it
    // had to replace. Once both fit, use the ordinary rendering again.
    pub(super) fn with_additions(&self, base: &Self, expanded: &Self) -> Option<Self> {
        if !self.displacement.as_ref()?.additions_only {
            return None;
        }
        let mut positions = self.visible.clone();
        positions.extend(
            expanded
                .visible
                .iter()
                .copied()
                .filter(|&p| !base.contains(p) && !self.contains(p)),
        );
        Some(Self::from_positions(positions))
    }

    pub(super) fn supplement_cost(&self, bytes: usize, words: usize) -> usize {
        // Reverse only the replaced lines, keeping header and guidance.
        let Some(d) = self.displacement.as_ref() else {
            return bytes.div_ceil(4).max(2 * words);
        };
        let bytes = bytes.saturating_sub(d.after.bytes) + d.before.bytes;
        let words = words.saturating_sub(d.after.words) + d.before.words;
        bytes.div_ceil(4).max(2 * words)
    }

    fn contains(&self, position: usize) -> bool {
        self.visible.binary_search(&position).is_ok()
    }
}

/// A wider window can admit more excerpts. Removing a distraction at the
/// same budget must only re-render positions already selected.
#[derive(Clone, Copy)]
pub(super) enum QuotePlan<'a> {
    Expand(&'a Selection),
    Retain(&'a Selection),
    // Final allocation, limited to the original requests plus attributed reports.
    Inventory(&'a Selection),
    WidenInventory {
        prior: &'a Selection,
        allowed: &'a Selection,
    },
}

/// All references and derived signals are scoped to one authorized search.
/// Do no work for requests that have no room for excerpts.
pub(super) struct ExcerptPool<'a> {
    pub input: &'a SearchInput,
    pub candidates: &'a [MemoryDocument],
    question_date: NaiveDate,
    ranked_count: usize,
    index: OnceCell<Index<'a>>,
}

impl<'a> ExcerptPool<'a> {
    pub(super) fn has_recurring_reports(&self) -> bool {
        self.index
            .get()
            .is_some_and(|index| !index.repeated.is_empty())
    }

    pub(super) fn new(
        input: &'a SearchInput,
        question_date: NaiveDate,
        candidates: &'a [MemoryDocument],
        ranked_count: usize,
    ) -> Self {
        Self {
            input,
            question_date,
            candidates,
            ranked_count,
            index: OnceCell::new(),
        }
    }

    /// Do not use unselected matches as the sole reason to omit a complete
    /// exchange. Require the expense classifier to agree on the evidence
    /// actually available to the reader as well as the full candidate list.
    pub(super) fn competing_exchanges(
        &self,
        records: &[MemoryDocument],
        selected: &Selection,
    ) -> HashSet<String> {
        let query = &self.input.query;
        if records.is_empty() || !super::aggregate::is_calculation(query) {
            return HashSet::new();
        }
        let clean = without_date_references(query);
        let cost = super::aggregate::cost_subject(&clean);
        let count = super::aggregate::counts_occasions(query);
        let duration = super::aggregate::duration_subject(&clean);
        if cost.is_none() && !count && duration.is_none() {
            return HashSet::new();
        }
        let subject = cost.as_ref().or(duration.as_ref()).unwrap_or(&clean);
        let terms = extract_query_terms(subject);
        let topics: HashSet<_> = terms.iter().map(String::as_str).collect();
        let index = self.index.get_or_init(|| Index::new(self));
        if index.distractions.is_empty() {
            return HashSet::new();
        }
        let categories = super::receipts::shared_categories(
            &topics,
            index
                .distractions
                .iter()
                .map(|&i| &index.quotes[i].text["user: ".len()..]),
        );
        let possible: HashSet<_> = records
            .iter()
            .filter(|d| {
                can_quote(self.input, d) && super::receipts::isolated_price(d, &topics, &categories)
            })
            .map(|d| d.node_id.as_str())
            .collect();
        if possible.is_empty() {
            return HashSet::new();
        }
        let visible = self.visible_ranks(records);
        let entries = index.quotes.iter().enumerate().filter_map(|(position, q)| {
            (speaker_number(q.doc, q.sequence).is_none()
                && (visible.contains(&q.rank) || selected.contains(position)))
            .then_some(super::receipts::Entry {
                position,
                source: q.source,
                sequence: q.sequence,
                text: &q.text["user: ".len()..],
            })
        });
        let (omit, confirmed) = if cost.is_some() {
            let (omit, confirmed) = if let Some(payments) = &index.payments
                && payments.matches(&topics)
            {
                payments.exclusions(query, |i| {
                    visible.contains(&index.quotes[i].rank) || selected.contains(i)
                })
            } else {
                // Stripping dates or units can expose a term that was not
                // in the original query index. Analyze that exact subject.
                super::receipts::Payments::new(query, topics.iter().copied(), entries)
                    .exclusions(query, |_| true)
            };
            (omit, Some(confirmed))
        } else if count {
            (super::receipts::activities(query, entries).competing, None)
        } else if let Some(unit) = index.dimension {
            (
                super::receipts::duration_distractions(query, unit, entries),
                None,
            )
        } else {
            return HashSet::new();
        };
        omit.intersection(&index.distractions)
            .filter_map(|&position| {
                let q = &index.quotes[position];
                let d = q.doc;
                let example = super::receipts::example_only(&q.text["user: ".len()..]);
                let hits = extract_query_terms(q.text);
                // A different item must lack a confirmed term. A quoted
                // or hypothetical amount needs visible receipts on topic.
                let corroborated = match &confirmed {
                    Some(paid) if example => paid.on_topic(&hits, &categories),
                    Some(paid) => paid.distinguishes(query, &hits),
                    // For activities, both checks already require separate
                    // conversations. Keep full actual charges intact.
                    None => example,
                };
                (possible.contains(d.node_id.as_str()) && corroborated && visible.contains(&q.rank))
                    .then(|| d.node_id.clone())
            })
            .collect()
    }

    // A node may have been hydrated, shortened or replaced. Only the
    // unambiguous original view can establish that its verified positions
    // are actually present. Display metadata and ranking scores may differ.
    pub(super) fn visible_ranks(&self, records: &[MemoryDocument]) -> HashSet<usize> {
        let mut by_node = HashMap::new();
        for doc in records {
            by_node
                .entry(doc.node_id.as_str())
                .and_modify(|d| *d = None)
                .or_insert(Some(doc));
        }
        self.candidates
            .iter()
            .enumerate()
            .filter_map(|(rank, doc)| {
                let visible = by_node.get(doc.node_id.as_str()).copied().flatten()?;
                (can_quote(self.input, visible)
                    && doc.id == visible.id
                    && doc.revision == visible.revision
                    && doc.status == visible.status
                    && source_key(doc) == source_key(visible)
                    && doc.content == visible.content
                    && [
                        "start_sequence",
                        "end_sequence",
                        "user_turn_spans",
                        "assistant_turn_spans",
                        "content_hash",
                        "message_speakers",
                        "message_times",
                        "segment_index",
                    ]
                    .iter()
                    .all(|&key| doc.metadata.get(key) == visible.metadata.get(key)))
                .then_some(rank)
            })
            .collect()
    }

    pub(super) fn views(&self, selected: &Selection) -> Vec<MemoryDocument> {
        let Some(index) = self.index.get() else {
            return Vec::new();
        };
        let quotes = &index.quotes;
        // The index follows candidate order and verified source order.
        selected
            .visible
            .chunk_by(|&a, &b| quotes[a].rank == quotes[b].rank)
            .map(|group| {
                let mut view = quotes[group[0]].doc.clone();
                let (mut sequences, mut parts): (Vec<_>, Vec<_>) = group
                    .iter()
                    .map(|&i| {
                        let q = &quotes[i];
                        (q.sequence, q.text)
                    })
                    .unzip();
                if group[0] == 0
                    && let Some(answer) = &selected.reply
                {
                    sequences.insert(1, answer.sequence);
                    parts.insert(1, &view.content[answer.start..answer.end]);
                }
                view.content = parts.join("\n[...]\n");
                for key in [
                    "user_turn_spans",
                    "assistant_turn_spans",
                    "content_hash",
                    "message_times",
                    "message_speakers",
                    "overlap_prefix",
                    "overlap_suffix",
                ] {
                    view.metadata.remove(key);
                }
                view.metadata
                    .insert("excerpt_sequences".into(), json!(sequences));
                view
            })
            .collect()
    }

    /// Recover context around an exchange that was already quoted on both
    /// sides. Never bring in an unselected assistant or tool response.
    pub(super) fn dialogues(
        &self,
        selected: &Selection,
        primary: &[MemoryDocument],
        max_bytes: usize,
    ) -> Vec<&'a MemoryDocument> {
        let Some(index) = self.index.get() else {
            return Vec::new();
        };
        let quotes = &index.quotes;
        selected
            .visible
            .chunk_by(|&a, &b| quotes[a].rank == quotes[b].rank)
            .filter_map(|group| {
                let (&first, others) = group.split_first()?;
                let doc = quotes[first].doc;
                let speaker = quotes[first].signals.get()?.speaker?;
                if !others.iter().any(|&i| {
                    quotes[i]
                        .signals
                        .get()
                        .and_then(|s| s.speaker)
                        .is_some_and(|p| p != speaker)
                }) || doc.content.len() > max_bytes
                    || doc.generation_id.trim().is_empty()
                    || source_key(doc).revision? <= 0
                {
                    return None;
                }
                // Every byte must belong to an attributed user message or the
                // single newline between messages. Missing roles stay unknown.
                let spans = verified_spans(doc);
                let mut start = 0;
                for span in &spans {
                    if span.start != start || speaker_number(doc, span.sequence).is_none() {
                        return None;
                    }
                    start = span.end + 1;
                }
                if start != doc.content.len() + 1 || group.len() == spans.len() {
                    return None;
                }
                // Hydrated individual messages have no segment overlap
                // boundary. Do not repeat them by promoting their parent.
                if primary.iter().any(|d| {
                    hydrated_user_sequence(d).is_some_and(|seq| {
                        source_key(d) == source_key(doc) && spans.iter().any(|s| s.sequence == seq)
                    })
                }) {
                    return None;
                }
                Some(doc)
            })
            .collect()
    }

    /// An upgrade must preserve the original position, words and attribution.
    /// Overlapping segments can share a position even after conflicting edits.
    pub(super) fn preserves(
        &self,
        required: &Selection,
        whole: &[MemoryDocument],
        selected: &Selection,
    ) -> bool {
        if required.visible.is_empty() {
            return true;
        }
        let Some(index) = self.index.get() else {
            return false;
        };
        if required.reply.is_some()
            && required.reply != selected.reply
            && !self.visible_ranks(whole).contains(&0)
        {
            return false;
        }
        let mut missing = HashMap::new();
        for &i in &required.visible {
            if selected.visible.binary_search(&i).is_err() {
                let q = &index.quotes[i];
                missing.insert((q.source, q.sequence), q);
            }
        }
        if missing.is_empty() {
            return true;
        }
        let mut accept = |doc: &MemoryDocument, seq: i32, text: &str| {
            let Some(&source) = index.sources.get(&source_key(doc)) else {
                return;
            };
            let key = (source, seq);
            if let Some(q) = missing.get(&key)
                && q.text == text
                && speaker_number(q.doc, seq) == speaker_number(doc, seq)
                && preserves_recording_time(q.doc, doc, seq)
            {
                missing.remove(&key);
            }
        };
        for doc in whole
            .iter()
            .filter(|doc| doc.memory_type == MemoryType::Segment)
        {
            for span in verified_spans(doc) {
                accept(doc, span.sequence, &doc.content[span.start..span.end]);
            }
            if let Some(seq) = hydrated_user_sequence(doc) {
                accept(doc, seq, &format!("user: {}", doc.content.trim()));
            }
        }
        for &i in &selected.visible {
            let q = &index.quotes[i];
            accept(q.doc, q.sequence, q.text);
        }
        missing.is_empty()
    }
}

/// Never displace a primary record or the last piece of evidence for guidance.
pub(super) fn supplement_injection(
    pool: &ExcerptPool<'_>,
    selected: &[MemoryDocument],
    prompt: &mut String,
    opts: &EvidenceOptions,
    plan: QuotePlan<'_>,
) -> (Selection, Option<std::ops::Range<usize>>) {
    let Some(body) = prompt.strip_suffix(MEMORY_FOOTER) else {
        return (Selection::default(), None);
    };
    let offset = body.len();
    let guided = format!("{body}\n{MEMORY_READING_GUIDANCE}{MEMORY_FOOTER}");
    let fits = guided.len() <= opts.max_bytes
        && estimate_evidence_tokens(&guided) <= opts.max_estimated_tokens;
    let (mut extra, mut excerpts) = pack_turns(
        pool,
        selected,
        if fits { &guided } else { prompt },
        opts,
        plan,
    );
    let mut guidance = None;
    if fits && selected.is_empty() && excerpts.visible.is_empty() {
        (extra, excerpts) = pack_turns(pool, selected, prompt, opts, plan);
    } else if fits {
        *prompt = guided;
        let start = offset + extra.len() + 1;
        guidance = Some(start..start + MEMORY_READING_GUIDANCE.len());
    }
    prompt.insert_str(offset, &extra);
    (excerpts, guidance)
}

/// Return only the additional prompt text and its source views. The caller must
/// supply ranked, authorized candidates from the same search as the primary records.
/// The date is the local calendar date of the question. It never overrides a
/// search filter. No extra search or model call is made. A partial segment never
/// counts as a complete source record.
pub fn pack_supplemental_turns(
    input: &SearchInput,
    question_date: NaiveDate,
    candidates: &[MemoryDocument],
    primary: &[MemoryDocument],
    base: &str,
    opts: &EvidenceOptions,
) -> (String, Vec<MemoryDocument>) {
    let pool = ExcerptPool::new(input, question_date, candidates, candidates.len());
    let (text, selected) = pack_turns(
        &pool,
        primary,
        base,
        opts,
        QuotePlan::Expand(&Selection::default()),
    );
    (text, pool.views(&selected))
}

// Apply the receipt filter after selection. Never use the space it
// releases to admit a different turn. Withheld positions reserve room
// on expansion but do not count as previously visible.
fn omit_filing_notes(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    primary: &[MemoryDocument],
    groups: &mut Vec<ConversationTurns<'_>>,
    protected: &Selection,
    sources: &mut Selection,
) {
    let Some(payments) = &index.payments else {
        return;
    };
    if !index.dates.has_period() {
        return;
    }
    let turns = groups.iter().flat_map(|g| g.turns.iter().map(|(t, _)| t));
    let mut candidates = turns
        .clone()
        .filter(|t| {
            t.rank < pool.ranked_count
                && t.rank >= pool.input.top_n.saturating_mul(2)
                && !protected.contains(t.position)
                && t.sequence == 1
                && t.signals.speaker.is_none()
                && super::receipts::filing_note(t.doc, t.quote)
                && !payments.linked(&t.doc.content)
        })
        .peekable();
    if candidates.peek().is_none() {
        return;
    }

    // Count candidate documents, not just quoted turns. A continuation
    // can consist entirely of an assistant reply.
    let mut sizes = HashMap::new();
    for doc in pool.candidates.iter().filter(|d| can_quote(pool.input, d)) {
        *sizes.entry(source_key(doc)).or_insert(0) += 1;
    }
    let shown = turns.map(|t| t.position).collect::<HashSet<_>>();
    let whole = pool.visible_ranks(primary);
    let mut supported = HashMap::new();
    let before = sources.withheld.len();
    for t in candidates {
        if sizes.get(&source_key(t.doc)) != Some(&1) {
            continue;
        }
        let generation = &t.doc.generation_id;
        let confirmed = supported.entry(generation).or_insert_with(|| {
            payments.has_independent_receipts(&pool.input.query, |i| {
                let q = &index.quotes[i];
                (q.doc.generation_id == *generation
                    && (shown.contains(&i) || whole.contains(&q.rank))
                    && segment_index(q.doc).is_some()
                    && !q.doc.metadata.contains_key("message_speakers")
                    && q.doc.revision > 0)
                    .then_some(q.doc.conversation_id.as_str())
            })
        });
        if *confirmed {
            sources.withheld.push(t.position);
        }
    }
    if sources.withheld.len() > before {
        sources.withheld.sort_unstable();
        for g in &mut *groups {
            g.turns
                .retain(|(t, _)| sources.withheld.binary_search(&t.position).is_err());
        }
        groups.retain(|g| !g.turns.is_empty());
    }
}

fn pack_turns(
    pool: &ExcerptPool<'_>,
    primary: &[MemoryDocument],
    base: &str,
    opts: &EvidenceOptions,
    plan: QuotePlan<'_>,
) -> (String, Selection) {
    let input = pool.input;
    let mut text = String::new();
    let mut sources = Selection::default();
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
    let index = pool.index.get_or_init(|| Index::new(pool));
    let allocation;
    let required = match plan {
        QuotePlan::Expand(prior) if !prior.withheld.is_empty() => {
            allocation = Selection::from_positions(
                prior
                    .visible
                    .iter()
                    .chain(&prior.withheld)
                    .copied()
                    .collect(),
            );
            &allocation
        }
        QuotePlan::Retain(prior) => {
            sources.withheld.clone_from(&prior.withheld);
            sources.displacement.clone_from(&prior.displacement);
            prior
        }
        QuotePlan::Expand(prior)
        | QuotePlan::Inventory(prior)
        | QuotePlan::WidenInventory { prior, .. } => prior,
    };
    let inventory = matches!(
        plan,
        QuotePlan::Inventory(_) | QuotePlan::WidenInventory { .. }
    );
    let retain_only = !matches!(plan, QuotePlan::Expand(_));
    let mut turns = collect_turns(
        index,
        primary,
        bytes,
        required,
        matches!(plan, QuotePlan::Retain(_)),
    );
    if turns.is_empty() {
        return (text, sources);
    }
    // One recovered successor can be offered as a pair, never as a
    // free-standing match. Opening lookups have segment index zero.
    let follow_up = turns.pop_if(|turn| {
        turn.rank >= pool.ranked_count
            && segment_index(turn.doc).is_some_and(|i| i > 0)
            && !required.contains(turn.position)
    });
    prioritize(&mut turns, input, index.terms.len());

    let primary_numbers = conversation_numbers(primary);
    let mut numbers = vec![0; index.sources.len()];
    for (key, n) in &primary_numbers {
        if let Some(&source) = index.sources.get(key) {
            numbers[source] = *n;
        }
    }
    let mut count = primary_numbers.len();
    for turn in &turns {
        if numbers[turn.source] == 0 {
            count += 1;
            numbers[turn.source] = count;
        }
    }
    let mut space = Space { bytes, words };
    // An expansion can promote the whole source. In that case the answer
    // is already visible and must not be charged a second time.
    let answer = required
        .reply
        .as_ref()
        .filter(|_| turns.iter().any(|t| t.position == 0))
        .map(|span| {
            let raw = &index.quotes[0].doc.content[span.start..span.end];
            let line = format!("{} {}\n", span.sequence, raw);
            space.bytes = space.bytes.saturating_sub(line.len());
            space.words = space.words.saturating_sub(line.split_whitespace().count());
            line
        });
    let mut groups = if let QuotePlan::WidenInventory { prior, allowed } = plan {
        turns.retain(|t| prior.contains(t.position) || allowed.contains(t.position));
        turns.sort_by_cached_key(holdings::growth_priority);
        select_turns(&turns, space, &numbers, prior)
    } else if inventory {
        let visible = turns
            .iter()
            .copied()
            .filter(|t| required.contains(t.position))
            .collect::<Vec<_>>();
        let mut prior = select_turns(&visible, space, &numbers, required);
        if prior.iter().map(|g| g.turns.len()).sum::<usize>() != required.visible.len()
            || holdings::admit(
                pool,
                index,
                &turns,
                &mut prior,
                &numbers,
                space,
                &Selection::default(),
            )
            .is_none()
        {
            return (text, sources);
        }
        prior
    } else {
        select_turns(&turns, space, &numbers, required)
    };
    // A useful event may already be visible. Only spend space on a
    // promotion if it adds an event without losing another. Keep aliases
    // and all earlier required positions stable across both allocations.
    let focused = |groups: &[ConversationTurns<'_>]| {
        groups
            .iter()
            .flat_map(|g| &g.turns)
            .filter_map(|(turn, _)| turn.focus.then_some(turn.position))
            .collect::<HashSet<_>>()
    };
    let count = turns.iter().filter(|t| t.focus).count();
    if !inventory && count > 0 {
        let visible = focused(&groups);
        if visible.len() < count {
            for turn in turns.iter_mut().filter(|t| t.focus) {
                turn.priority += 1.5;
            }
            turns.sort_by(|a, b| b.priority.total_cmp(&a.priority));
            let eligible = index
                .dimension
                .map(|_| promotion_candidates(&groups, &turns, |turn| turn.focus));
            let expanded = select_turns(
                eligible.as_deref().unwrap_or(&turns),
                space,
                &numbers,
                required,
            );
            let next = focused(&expanded);
            if next.len() > visible.len() && visible.is_subset(&next) {
                groups = expanded;
            }
        }
    }
    if !inventory {
        add_inventory_detail(&mut groups, &turns, space, &numbers, required);
    }
    turns.extend(follow_up);
    if !retain_only
        && let Some(topics) = &index.advice_topics
        && let Some(positions) = choices::positions(pool, index, primary, &turns, &groups, topics)
    {
        sources.displacement =
            promotions::complete(&mut groups, &turns, space, &numbers, required, &positions);
    }
    if !retain_only
        && index.dates.has_period()
        && index.calculation_topics.is_none()
        && index.advice_topics.is_none()
        && sources.displacement.is_none()
        && let Some((positions, protected)) =
            period::allocation(pool, index, primary, &turns, &groups, required)
    {
        for n in (1..=positions.len()).rev() {
            sources.displacement = promotions::complete(
                &mut groups,
                &turns,
                space,
                &numbers,
                &protected,
                &positions[..n],
            );
            if sources.displacement.is_some() {
                break;
            }
        }
    }
    if !retain_only
        && !index.repeated.is_empty()
        && index.distractions.is_empty()
        && sources.displacement.is_none()
    {
        sources.displacement = recurring::allocate(
            &mut groups,
            &turns,
            &numbers,
            required,
            &index.repeated,
            space,
        );
    }
    if !retain_only
        && required.visible.is_empty()
        && answer.is_none()
        && sources.displacement.is_none()
    {
        sources.displacement =
            coverage::admit(pool, index, &turns, &mut groups, &numbers, space, required);
    }
    if !retain_only
        && !inventory
        && required.visible.is_empty()
        && answer.is_none()
        && sources.displacement.is_none()
    {
        joint::rebalance(pool, index, primary, &turns, &mut groups, &numbers, space);
    }
    if !index.distractions.is_empty() {
        // Filtering before scoring changes document frequencies and can
        // evict an unrelated receipt. Keep the selected positions, then
        // offer reclaimed space only to matching charges or activities.
        let mut retained = Selection::default();

        for (turn, _) in groups.iter().flat_map(|g| &g.turns) {
            if index.distractions.contains(&turn.position) {
                sources.withheld.push(turn.position);
            } else {
                retained.visible.push(turn.position);
            }
        }
        if matches!(plan, QuotePlan::Expand(_)) && !sources.withheld.is_empty() {
            sources.withheld.sort_unstable();
            retained.visible.sort_unstable();
            turns.retain(|t| {
                retained.contains(t.position)
                    || (!index.distractions.contains(&t.position)
                        && (index.activity_matches.contains(&t.position)
                            || t.signals
                                .price_terms
                                .as_ref()
                                .is_some_and(|v| !v.is_empty())))
            });
            groups = select_turns(&turns, space, &numbers, &retained);
        }
    }
    if let QuotePlan::Expand(prior) = plan
        && answer.is_none()
        && sources.displacement.is_none()
    {
        omit_filing_notes(pool, index, primary, &mut groups, prior, &mut sources);
    }
    // Render by source time and message position, keeping even simultaneous
    // conversations separate. The first selected rank breaks timestamp ties.
    let anchor = answer
        .as_ref()
        .and_then(|_| turns.iter().find(|t| t.position == 0));
    groups.sort_by_key(|group| {
        let first = group.turns[0].0;
        // An undated follow-up must not sort before the verified exchange
        // it follows. This key never changes its original date label.
        let order = anchor
            .filter(|a| {
                first.source == a.source
                    && first.sequence > a.sequence
                    && first.time.timestamp() == 0
            })
            .map_or(first.time, |a| a.time);
        (order, group.first_rank, first.sequence)
    });
    for mut group in groups {
        if text.is_empty() {
            text.push_str(if answer.is_some() {
                "\n\nConversation excerpts (conversation, date, position)\n"
            } else {
                HEADER
            });
        }
        text.push_str(&group.stamp);
        group.turns.sort_by_key(|(turn, _)| turn.sequence);
        for (turn, line) in group.turns {
            text.push_str(&line);
            if turn.position == 0
                && let Some(line) = &answer
            {
                text.push_str(line);
                sources.reply = required.reply.clone();
            }
            sources.visible.push(turn.position);
        }
    }
    sources.visible.sort_unstable();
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
    position: usize,
    source: usize,
    time: DateTime<FixedOffset>,
    rank: usize,
    sequence: i32,
    quote: &'a str,
    signals: &'a Signals,
    priority: f64,
    support: f64,
    context: f64,
    earliest: bool,
    focus: bool,
    separate_report: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct Space {
    bytes: usize,
    words: usize,
}

// Keep the strongest matches first. A conversation's earliest available
// user message can supply background that later, higher-ranked turns omit.
fn select_turns<'a>(
    turns: &[Turn<'a>],
    mut available: Space,
    numbers: &[usize],
    required: &Selection,
) -> Vec<ConversationTurns<'a>> {
    let mut groups = HashMap::new();
    let mut admit = |turn: Turn<'a>, space: &mut Space| {
        if turn.quote.len() > space.bytes || turn.signals.words >= space.words {
            return false;
        }
        let number = numbers[turn.source];
        let key = (turn.source, turn.time, *turn.time.offset());
        let line = if let Some(person) = turn.signals.speaker {
            format!("{} C{number}-P{person} {}\n", turn.sequence, turn.quote)
        } else {
            format!("{} {}\n", turn.sequence, turn.quote)
        };
        let stamp = if groups.contains_key(&key) {
            String::new()
        } else {
            format!("{} C{number}\n", turn.signals.stamp())
        };
        let words = turn.signals.words
            + 1
            + usize::from(turn.signals.speaker.is_some())
            + stamp.split_whitespace().count();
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
    if required.visible.is_empty() {
        admit_ranked(turns, available, &mut admit);
    } else {
        let remaining: Vec<_> = turns
            .iter()
            .copied()
            .filter(|&turn| !required.contains(turn.position) || !admit(turn, &mut available))
            .collect();
        admit_ranked(&remaining, available, &mut admit);
    }
    groups.into_values().collect()
}

// Reserve at most a third for short openings and corroborating evidence.
// The strongest match gets first use of the *whole* window. Give all unused
// space back to ranked statements after the reserve has been spent.
fn admit_ranked<'a>(
    turns: &[Turn<'a>],
    mut available: Space,
    admit: &mut impl FnMut(Turn<'a>, &mut Space) -> bool,
) {
    let Some((&best, rest)) = turns.split_first() else {
        return;
    };
    let mut reserve = Space {
        bytes: available.bytes / 3,
        words: available.words / 3,
    };
    if !admit(best, &mut available) {
        for &turn in rest {
            admit(turn, &mut available);
        }
        return;
    }
    reserve.bytes = reserve.bytes.min(available.bytes);
    reserve.words = reserve.words.min(available.words);
    available.bytes -= reserve.bytes;
    available.words -= reserve.words;
    let prefix = rest
        .iter()
        .take_while(|&&turn| admit(turn, &mut available))
        .count();
    let tail = &rest[prefix..];
    if tail.is_empty() {
        return;
    }
    let promoted = admit_support(turns, tail, &mut reserve, available, admit);
    available.bytes += reserve.bytes;
    available.words += reserve.words;
    for (index, &turn) in tail.iter().enumerate() {
        if !promoted.contains(&index) {
            admit(turn, &mut available);
        }
    }
}

fn admit_support<'a>(
    turns: &[Turn<'a>],
    tail: &[Turn<'a>],
    reserve: &mut Space,
    remaining: Space,
    admit: &mut impl FnMut(Turn<'a>, &mut Space) -> bool,
) -> HashSet<usize> {
    // A small residual budget can favor fragments over full statements. Only
    // promote when a typical turn could use one of four shares, in both
    // dimensions. Keep the highest-priority match ahead of this reservation.
    let (max_bytes, max_words) = (reserve.bytes / 4, reserve.words / 4);
    let compact =
        |turn: &Turn<'_>| turn.quote.len() <= max_bytes && turn.signals.words <= max_words;
    let sufficient_room =
        turns.iter().filter(|turn| compact(turn)).count() >= turns.len().div_ceil(2);
    let protect_next = tail.first().is_some_and(compact);
    let mut leads: Vec<_> = tail
        .iter()
        .enumerate()
        .filter(|(_, turn)| sufficient_room && turn.earliest && compact(turn))
        .collect();
    leads.sort_by_key(|(_, turn)| turn.sequence);
    let mut promoted = HashSet::new();
    if protect_next && admit(tail[0], reserve) {
        promoted.insert(0);
    }
    // A later constraint can be more useful for a recommendation than a
    // second opening. Keep the ranked prefix, and never spend both slots on
    // this cue. An already admitted preference uses no extra reservation.
    let mut openings = 2;
    if let Some((index, turn)) = tail
        .iter()
        .enumerate()
        .filter(|(_, t)| t.signals.constraint && compact(t))
        .max_by(|(_, a), (_, b)| {
            (a.context + a.priority)
                .total_cmp(&(b.context + b.priority))
                .then_with(|| b.rank.cmp(&a.rank))
        })
        && !promoted.contains(&index)
        && !turns[..turns.len() - tail.len()]
            .iter()
            .any(|t| t.signals.constraint)
        && admit(*turn, reserve)
    {
        promoted.insert(index);
        openings -= 1;
    }
    // Preserve an opening before filling the reserve with follow-ups.
    for &(index, turn) in leads.iter().take(openings) {
        if !promoted.contains(&index) && admit(*turn, reserve) {
            promoted.insert(index);
        }
    }
    // A comparison may need two dates or two different reports. Let these
    // compete within the reserve, never at the expense of the ranked prefix.
    let mut reports: Vec<_> = tail
        .iter()
        .enumerate()
        .filter(|(index, turn)| {
            !promoted.contains(index)
                && turn.support >= 1.0
                && turn.quote.len() <= (reserve.bytes + remaining.bytes) / 2
                && turn.signals.words <= (reserve.words + remaining.words) / 2
        })
        .collect();
    // First choose a statement supported by other matches in the same
    // source. Its score cannot squeeze a second event out of the ranking.
    if let Some(&(index, turn)) = reports
        .iter()
        .filter(|(_, turn)| turn.context > 0.0)
        .max_by(|(_, a), (_, b)| {
            a.context
                .total_cmp(&b.context)
                .then_with(|| b.rank.cmp(&a.rank))
        })
        && admit(*turn, reserve)
    {
        promoted.insert(index);
    }
    reports.retain(|(index, _)| !promoted.contains(index));
    reports.sort_by(|(_, a), (_, b)| b.support.total_cmp(&a.support));
    prefer_separate_report(
        &mut reports,
        &turns[..turns.len() - tail.len()],
        tail,
        &promoted,
    );
    for (index, turn) in reports.into_iter().take(2) {
        if admit(*turn, reserve) {
            promoted.insert(index);
        }
    }
    for (index, &turn) in leads {
        if !promoted.contains(&index) && admit(turn, reserve) {
            promoted.insert(index);
        }
    }
    promoted
}

// A calculation may depend on an occasion buried below several follow-ups
// about another. Give one existing slot to an unrepresented conversation.
// Admit the strongest report first. A pair that fits the byte limit might
// exceed the word limit, leaving room for only one of the two statements.
// This is evidence diversity, not a claim that the events are distinct.
fn prefer_separate_report(
    reports: &mut [(usize, &Turn<'_>)],
    prefix: &[Turn<'_>],
    tail: &[Turn<'_>],
    promoted: &HashSet<usize>,
) {
    if !reports.iter().any(|(_, t)| t.separate_report.is_some()) {
        return;
    }
    let represented: HashSet<_> = prefix
        .iter()
        .map(|t| t.source)
        .chain(promoted.iter().map(|&i| tail[i].source))
        .collect();
    if let Some((place, _)) = reports
        .iter()
        .enumerate()
        .filter(|(_, (_, t))| !represented.contains(&t.source))
        .filter_map(|(i, (_, t))| Some((i, t.support + t.separate_report?)))
        .max_by(|(a, u), (b, v)| u.total_cmp(v).then_with(|| b.cmp(a)))
        && place > 1
    {
        reports[1..=place].rotate_right(1);
    }
}

/// Only canonical Worker segments with a versioned public source can
/// supply an opening or be dropped as an isolated competing exchange.
pub(super) fn segment_index(doc: &MemoryDocument) -> Option<i32> {
    let index = i32::try_from(doc.metadata.get("segment_index")?.as_i64()?).ok()?;
    (doc.status == "active"
        && doc.partition_id.is_empty()
        && !doc.generation_id.trim().is_empty()
        && source_key(doc).revision? > 0
        && doc.id == segment_id(&doc.generation_id, &doc.conversation_id, index)
        && doc.node_id.strip_prefix("node:segment:")? == doc.id)
        .then_some(index)
}

pub(super) fn can_quote(input: &SearchInput, doc: &MemoryDocument) -> bool {
    doc.memory_type == MemoryType::Segment
        && doc.user_id == input.user_id
        && doc.workspace_id == input.workspace_id
        && (input.generation_id.is_empty() || doc.generation_id == input.generation_id)
        && !doc.conversation_id.is_empty()
        && doc.effective_score.is_finite()
        && doc.effective_score > 0.0
}

fn preserves_recording_time(old: &MemoryDocument, new: &MemoryDocument, seq: i32) -> bool {
    let message = message_time(new, seq);
    if let Some(at) = message_time(old, seq) {
        return message.is_some_and(|other| at == other && at.offset() == other.offset());
    }
    // Relative dates in an untimed turn use its session clock. An explicit
    // message time can refine that clock without moving the local day.
    let at = session_time(old);
    if at.timestamp() == 0 {
        return true;
    }
    if let Some(other) = message {
        return other.timestamp() != 0
            && at.date_naive() == other.date_naive()
            && at.offset() == other.offset();
    }
    let other = session_time(new);
    at == other && at.offset() == other.offset()
}

fn hydrated_user_sequence(doc: &MemoryDocument) -> Option<i32> {
    if doc.metadata.get("source_context")?.as_bool()?
        && doc.metadata.get("role")?.as_str()? == "user"
    {
        i32::try_from(doc.metadata.get("start_sequence")?.as_i64()?).ok()
    } else {
        None
    }
}

// Verification and message analysis are independent of the current window.
// Only the subset that fits participates in document frequency and ranking.
struct Index<'a> {
    terms: HashMap<String, usize>,
    dates: References,
    distinct_dates: bool,
    calculation_topics: Option<HashSet<usize>>,
    include_states: bool,
    inventory: bool,
    dimension: Option<&'static Dimension>,
    cost_topics: Option<HashSet<usize>>,
    payments: Option<super::receipts::Payments<'a>>,
    advice_topics: Option<HashSet<usize>>,
    distractions: HashSet<usize>,
    activity_matches: HashSet<usize>,
    repeated: HashSet<usize>,
    quotes: Vec<Quote<'a>>,
    sources: HashMap<SourceKey<'a>, usize>,
}

struct Quote<'a> {
    doc: &'a MemoryDocument,
    source: usize,
    rank: usize,
    sequence: i32,
    text: &'a str,
    context: f64,
    signals: OnceCell<Signals>,
}

struct Signals {
    time: DateTime<FixedOffset>,
    date: f64,
    stamp: OnceCell<String>,
    words: usize,
    speaker: Option<u32>,
    report: Report,
    // None for an unrelated statement. An empty match can be backed by
    // two distinct high-ranking positions in the same conversation.
    price_terms: Option<Box<[usize]>>,
    inventory_detail: bool,
    event: bool,
    constraint: bool,
    hits: Vec<usize>,
}

fn stamp(time: DateTime<FixedOffset>) -> String {
    if time.timestamp() == 0 {
        "\n[date unavailable]".to_owned()
    } else {
        format!(
            "\n[{}] {}",
            time.to_rfc3339_opts(SecondsFormat::Secs, true),
            time.format("%a")
        )
    }
}

impl Signals {
    fn stamp(&self) -> &str {
        self.stamp.get_or_init(|| stamp(self.time))
    }
}

impl<'a> Index<'a> {
    fn new(pool: &ExcerptPool<'a>) -> Self {
        let mut quotes = Vec::new();
        let mut sources = HashMap::new();
        let mut hits = HashMap::<usize, HashSet<i32>>::new();
        let head = pool.input.top_n.saturating_mul(2);
        let query = &pool.input.query;
        let calculation = super::aggregate::is_calculation(query);
        let quantity = super::aggregate::needs_quantity_evidence(query);
        let include_states = quantity && !calculation;
        for (rank, doc) in pool.candidates.iter().enumerate() {
            if !can_quote(pool.input, doc) {
                continue;
            }
            let spans = verified_spans(doc);
            // Compact, request-local keys for joins. They never appear in
            // the prompt and do not affect the order of conversation labels.
            let next = sources.len();
            let source = *sources.entry(source_key(doc)).or_insert(next);
            if rank < head.min(pool.ranked_count)
                && let Some(first) = spans.first()
            {
                hits.entry(source).or_default().insert(first.sequence);
            }
            quotes.extend(spans.into_iter().map(|span| Quote {
                doc,
                source,
                rank,
                sequence: span.sequence,
                text: &doc.content[span.start..span.end],
                context: 0.0,
                signals: OnceCell::new(),
            }));
        }
        // Two independent positions corroborate a source. More hits from a
        // long exchange should not crowd out a separate event.
        for quote in &mut quotes {
            // The request's own verified lookup established corroboration.
            // Never infer that a ranked source was recovered from metadata.
            if include_states && quote.sequence == 1 && quote.rank >= pool.ranked_count {
                quote.context = 1.0;
            } else if let Some(hits) = hits.get(&quote.source) {
                quote.context = 0.5 * hits.len().min(2) as f64;
            }
        }
        let terms = query_terms(&pool.input.query);
        let topic_ids = |subject: &str| -> HashSet<usize> {
            extract_query_terms(subject)
                .into_iter()
                .filter(|term| term.chars().nth(1).is_some())
                .filter_map(|term| terms.get(&term).copied())
                .collect()
        };
        let (calculation_topics, cost_topics, advice_topics) = if quantity {
            let subject = without_date_references(query);
            let cost = calculation
                .then(|| super::aggregate::cost_subject(&subject))
                .flatten();
            (
                Some(topic_ids(&subject)),
                cost.as_deref().map(topic_ids),
                None,
            )
        } else {
            (None, None, advice_subject(query).as_deref().map(topic_ids))
        };
        let entries = || {
            quotes.iter().enumerate().filter_map(|(position, q)| {
                speaker_number(q.doc, q.sequence)
                    .is_none()
                    .then_some(super::receipts::Entry {
                        position,
                        source: q.source,
                        sequence: q.sequence,
                        text: &q.text["user: ".len()..],
                    })
            })
        };
        let activities = if super::aggregate::counts_occasions(query) {
            super::receipts::activities(query, entries())
        } else {
            Default::default()
        };
        let dimension = calculation_topics
            .as_ref()
            .and_then(|_| Dimension::requested(query));
        let dates = References::parse(query, pool.question_date);
        let mut repeated = HashSet::new();
        if calculation
            && dimension.is_none()
            && cost_topics.is_none()
            && super::aggregate::operation(query) == Some(super::aggregate::Operation::Count)
        {
            recurring::support(query, &dates, &quotes, &mut repeated);
        }
        // When every recorded expense falls in the same reporting
        // window, the filing date cannot distinguish a related amount.
        let distinct_dates = cost_topics.is_none()
            || !dates.current_calendar
            || quotes.iter().any(|q| {
                let t = message_time(q.doc, q.sequence).unwrap_or_else(|| session_time(q.doc));
                t.timestamp() != 0 && !dates.in_period(t)
            });
        let payments = cost_topics.as_ref().map(|topics| {
            super::receipts::Payments::new(
                query,
                terms
                    .iter()
                    .filter_map(|(term, id)| topics.contains(id).then_some(term.as_str())),
                entries(),
            )
        });
        let distractions = if let Some(payments) = &payments {
            payments.exclusions(query, |_| true).0
        } else if let Some(unit) = dimension {
            super::receipts::duration_distractions(query, unit, entries())
        } else {
            activities.competing
        };
        Self {
            quotes,
            distractions,
            activity_matches: activities.direct,
            repeated,
            sources,
            terms,
            dates,
            distinct_dates,
            dimension,
            calculation_topics,
            include_states,
            inventory: include_states && super::aggregate::inventory(query),
            cost_topics,
            payments,
            advice_topics,
        }
    }
}

fn collect_turns<'a>(
    index: &'a Index<'_>,
    primary: &[MemoryDocument],
    bytes: usize,
    required: &Selection,
    retain_only: bool,
) -> Vec<Turn<'a>> {
    if retain_only && required.visible.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::with_capacity(index.quotes.len());
    for doc in primary {
        if doc.memory_type == MemoryType::Segment
            && let Some(&source) = index.sources.get(&source_key(doc))
        {
            for span in verified_spans(doc) {
                seen.insert((source, span.sequence));
            }
            if let Some(seq) = hydrated_user_sequence(doc) {
                seen.insert((source, seq));
            }
        }
    }
    let mut turns = Vec::with_capacity(index.quotes.len());
    let mut represented = HashSet::new();
    if index.calculation_topics.is_some() {
        represented.extend(seen.iter().map(|&(source, _)| source));
        represented.extend(required.visible.iter().map(|&i| index.quotes[i].source));
    }
    let whole: HashSet<_> = primary.iter().map(|m| m.node_id.as_str()).collect();
    let mut last_seen = vec![usize::MAX; index.terms.len()];
    for (i, q) in index.quotes.iter().enumerate() {
        if whole.contains(q.doc.node_id.as_str())
            || q.text.len() > bytes
            || !seen.insert((q.source, q.sequence))
        {
            continue;
        }
        // Keep overlaps and the earliest sequence identical to expansion.
        // A fixed selection never needs the other positions' signals.
        if retain_only && !required.contains(i) {
            continue;
        }
        let signals = q.signals.get_or_init(|| {
            let time = message_time(q.doc, q.sequence).unwrap_or_else(|| session_time(q.doc));
            let speaker = speaker_number(q.doc, q.sequence);
            let text = &q.text["user: ".len()..];
            let hits = query_matches(&index.terms, text, i, &mut last_seen);
            // A generic request alone cannot link a preference or receipt
            // to this topic. Require a direct match or two independent hits.
            // Do not assign a named speaker's statements to the requester.
            let related = |topics: &HashSet<usize>| {
                speaker.is_none() && (q.context >= 1.0 || hits.iter().any(|id| topics.contains(id)))
            };
            let in_period = index.dates.in_period(time);
            let report = match Report::parse(q.text, index.distinct_dates && in_period) {
                Report::Detailed { .. }
                    if !index.distinct_dates
                        && in_period
                        && !q.doc.metadata.contains_key("message_speakers")
                        && index
                            .payments
                            .as_ref()
                            .is_some_and(|p| p.price_target(text, q.source)) =>
                {
                    Report::Plain
                }
                report => report,
            };
            Signals {
                time,
                date: index.dates.support(q.text, time),
                stamp: OnceCell::new(),
                words: q.text.split_whitespace().count(),
                speaker,
                inventory_detail: index.inventory
                    && speaker.is_none()
                    && match q.sequence {
                        1 => super::salience::possessive_items(text).any(|phrase| {
                            extract_query_terms(phrase)
                                .iter()
                                .any(|t| index.terms.contains_key(t))
                        }),
                        2 | 3 => q.context >= 1.0 && super::salience::states_context(text),
                        _ => false,
                    },
                report,
                event: index.activity_matches.contains(&i)
                    || speaker.is_none()
                        && index.calculation_topics.as_ref().is_some_and(|topics| {
                            let supported = |subject: &HashSet<usize>| {
                                hits.iter().any(|id| subject.contains(id))
                            };
                            if let Some(subject) = &index.cost_topics {
                                return q.context > 0.0 && supported(subject) && states_price(text);
                            }
                            (index.include_states
                                && q.sequence == 1
                                && q.context >= 1.0
                                && super::salience::states_context(text))
                                || ((index.dimension.is_some() || q.context >= 1.0)
                                    && reports_event(text, related(topics), index.dimension))
                                || (index.dimension.is_none()
                                    && (q.context >= 1.0 && q.sequence == 1
                                        || q.context > 0.0 && supported(topics))
                                    && super::salience::activity_statements(text).next().is_some())
                        }),
                price_terms: index.cost_topics.as_ref().and_then(|topics| {
                    (related(topics) && states_price(text)).then(|| {
                        hits.iter()
                            .copied()
                            .filter(|id| topics.contains(id))
                            .collect()
                    })
                }),
                constraint: index.advice_topics.as_ref().is_some_and(related)
                    && states_constraint(text),
                hits,
            }
        });
        turns.push(Turn {
            doc: q.doc,
            position: i,
            source: q.source,
            rank: q.rank,
            time: signals.time,
            sequence: q.sequence,
            quote: q.text,
            signals,
            priority: 0.0,
            support: 0.0,
            context: q.context,
            earliest: false,
            focus: false,
            // Two high-ranking positions can support a paraphrase with no
            // literal match. Count only independent positions, before any
            // neighbor, topical or speaker bonuses are added to context.
            // A report about a different subject may share the reporting
            // period. Keep its regular score, but don't promote it for that
            // overlap alone.
            separate_report: index.calculation_topics.as_ref().and_then(|topics| {
                (!represented.contains(&q.source)
                    && matches!(signals.report, Report::Detailed { .. })
                    && (q.context >= 1.0 || signals.hits.iter().any(|id| topics.contains(id))))
                .then_some(q.context)
            }),
        });
    }
    // Include primary spans so an already visible opening is never promoted
    // again via a later turn. No assumption about leading system messages.
    let mut first = vec![i32::MAX; index.sources.len()];
    for (source, sequence) in seen {
        first[source] = first[source].min(sequence);
    }
    for turn in &mut turns {
        turn.earliest = first[turn.source] == turn.sequence;
    }
    turns
}

fn query_terms(query: &str) -> HashMap<String, usize> {
    extract_query_terms(query)
        .into_iter()
        .enumerate()
        .map(|(id, term)| (term, id))
        .collect()
}

// Count each query term once per message, in order of first occurrence.
fn query_matches(
    ids: &HashMap<String, usize>,
    text: &str,
    position: usize,
    last_seen: &mut [usize],
) -> Vec<usize> {
    let mut hits = Vec::new();
    for (term, _) in tokenize_weighted(text) {
        if let Some(&id) = ids.get(&term)
            && last_seen[id] != position
        {
            last_seen[id] = position;
            hits.push(id);
        }
    }
    hits
}

struct DirectMatch {
    priority: f64,
    terms: HashSet<usize>,
    speaker: Option<u32>,
    local_segment: Option<usize>,
    topic: f64,
}

impl DirectMatch {
    /// A question and its immediate response can be written by two different
    /// people. Use only the direct matches, so support stops at one message.
    fn dialogue_bonus(&self, neighbors: [Option<&Self>; 2]) -> f64 {
        let Some(person) = self.speaker else {
            return 0.0;
        };
        let strongest = neighbors
            .into_iter()
            .flatten()
            .filter(|n| n.local_segment == self.local_segment)
            .filter(|n| n.speaker.is_some_and(|other| other != person))
            .map(|n| n.topic)
            .reduce(f64::max);
        strongest.map_or(0.0, |nearby| self.topic + 0.5 * nearby)
    }
}

// A shared noun such as "tickets" can match many unrelated prices. For
// each subject term track the strongest coverage by any eligible receipt.
// A distinct subject can still qualify even if mentioned more briefly.
#[derive(Default)]
struct PriceCoverage(HashMap<usize, PriceTerm>);

#[derive(Default)]
struct PriceTerm {
    receipts: usize,
    best_coverage: usize,
}

impl PriceCoverage {
    fn observe(&mut self, terms: &[usize]) {
        for &id in terms {
            let term = self.0.entry(id).or_default();
            term.receipts += 1;
            term.best_coverage = term.best_coverage.max(terms.len());
        }
    }

    fn supports(&self, terms: &[usize]) -> bool {
        let Some(first) = terms.first() else {
            // No literal match. This route already required corroboration.
            return true;
        };
        // Even a shorter description can distinguish a purchase. If one
        // matched term occurs on fewer receipts than another, it narrows
        // the subject. No missing qualifier is inferred from that overlap.
        let count = self.0[first].receipts;
        terms.iter().any(|id| {
            let term = &self.0[id];
            term.best_coverage == terms.len() || term.receipts != count
        })
    }
}

// A segment's high rank may come from an omitted reply. Reward matches in
// the user text itself, discounting query terms common across the pool.
fn prioritize(turns: &mut [Turn<'_>], input: &SearchInput, terms: usize) {
    let mut frequency = vec![0; terms];
    let mut prices = PriceCoverage::default();
    let mut openings = HashMap::<usize, [i32; 2]>::new();
    for turn in turns.iter() {
        // A second dated statement can introduce another occasion. Keep
        // this bonus bounded per source. All other turns keep their rank.
        if turn.signals.event {
            let pair = openings.entry(turn.source).or_insert([i32::MAX; 2]);
            if turn.sequence < pair[1] {
                pair[1] = turn.sequence;
                pair.sort_unstable();
            }
        }
        for &id in &turn.signals.hits {
            frequency[id] += 1;
        }
        if let Some(terms) = &turn.signals.price_terms {
            prices.observe(terms);
        }
    }
    let turns_count = turns.len();
    let idf: Vec<_> = frequency
        .iter()
        .map(|&count| ((1.0 + turns_count as f64) / (1.0 + count as f64)).ln())
        .collect();
    let mut direct = HashMap::with_capacity(turns_count);
    let mut dated_names = HashSet::new();
    for turn in turns.iter_mut() {
        let terms = &turn.signals.hits;
        let weight: f64 = terms.iter().map(|&id| idf[id]).sum();
        // The rank prior keeps semantic matches with no literal overlap.
        // A first-page result still carries its semantic rank when rendered
        // as a quote. Tail turns can compete on distinctive literal matches.
        let head = 0.5 * (1.0 - turn.rank as f64 / (input.top_n.max(1) as f64 * 2.0)).max(0.0);
        turn.priority = head + 1.0 / (1.0 + turn.rank as f64 / 32.0) + weight / (weight + 3.0);
        let date = turn.signals.date;
        if date > 0.0 {
            for name in super::salience::quoted_names(turn.quote) {
                dated_names.insert((
                    turn.doc.generation_id.as_str(),
                    turn.doc.partition_id.as_str(),
                    name,
                ));
            }
        }
        turn.priority += date;
        turn.support = 0.25 * turn.priority + turn.signals.report.weight(turn.earliest, weight);
        // An explicit charge is more useful for a cost question than an
        // invoice number. Only the competition for supplemental space changes.
        if turn
            .signals
            .price_terms
            .as_deref()
            .is_some_and(|terms| prices.supports(terms))
        {
            turn.support += 1.0;
        }
        // A reply can push a top result below many direct lexical matches.
        // Keep its original rank in the competition for supporting context.
        turn.context += 2.0 * head;
        // A whole segment has one rank even if several people discuss
        // unrelated subjects. Focus on words rarer than the existing
        // one-quarter cutoff, discounting ubiquitous names and common terms.
        let topic = if turn.signals.speaker.is_some() {
            let cutoff = 1.0 + turns_count as f64 / 4.0;
            let specificity: f64 = terms
                .iter()
                .map(|&id| (cutoff / (1.0 + frequency[id] as f64)).ln().max(0.0))
                .sum();
            1.5 * specificity / (specificity + 3.0)
        } else {
            0.0
        };
        let terms: HashSet<_> = terms
            .iter()
            .copied()
            .filter(|&id| frequency[id] <= turns_count / 4)
            .collect();
        // With no recorded revision, compare senders only inside one
        // verified segment. A rank identifies one segment in this request.
        let local_segment = (turn.signals.speaker.is_some()
            && source_key(turn.doc).revision.is_none_or(|r| r <= 0))
        .then_some(turn.rank);
        direct.insert(
            (turn.source, turn.sequence),
            DirectMatch {
                priority: turn.priority,
                terms,
                speaker: turn.signals.speaker,
                local_segment,
                topic,
            },
        );
    }
    // A follow-up may rely on a nearby user statement. Look across one
    // missing exchange only for corroboration, never for further propagation.
    for turn in turns.iter_mut() {
        if !dated_names.is_empty()
            && super::salience::quoted_names(turn.quote).any(|name| {
                dated_names.contains(&(
                    turn.doc.generation_id.as_str(),
                    turn.doc.partition_id.as_str(),
                    name,
                ))
            })
        {
            turn.support += 1.5;
        }
        let key = turn.source;
        let current = &direct[&(key, turn.sequence)];
        for step in 1..=4 {
            if let Some(next) = turn.sequence.checked_add(step)
                && let Some(other) = direct.get(&(key, next))
            {
                if step <= 2 {
                    turn.priority = turn.priority.max(0.75 * other.priority);
                }
                turn.support += other.priority * 0.25;
                if current.terms.intersection(&other.terms).nth(1).is_some() {
                    turn.context += 1.5;
                }
                break;
            }
        }
        if turn.context > 0.0 {
            turn.context += 0.5 * (turn.support + turn.priority);
        }
        if current.speaker.is_some() {
            let adjacent = |step| {
                turn.sequence
                    .checked_add(step)
                    .and_then(|n| direct.get(&(key, n)))
            };
            turn.priority += current.dialogue_bonus([adjacent(-1), adjacent(1)]);
        }
        // A detailed statement must be able to compete for the main
        // excerpt budget. It may be too long for a supporting slot. Add
        // this after neighbor scoring so it cannot boost a nearby question.
        turn.focus = turn.signals.event && openings[&turn.source].contains(&turn.sequence);
        if turn
            .signals
            .price_terms
            .as_deref()
            .is_some_and(|t| !t.is_empty() && prices.supports(t))
        {
            turn.priority += 1.5;
        }
    }
    turns.sort_by(|a, b| b.priority.total_cmp(&a.priority));
}

pub(super) fn verified_spans(doc: &MemoryDocument) -> Vec<MessageSpan> {
    verified_role_spans(doc, "user_turn_spans", "user: ")
}

pub(super) fn verified_reply_spans(doc: &MemoryDocument) -> Vec<MessageSpan> {
    verified_role_spans(doc, "assistant_turn_spans", "assistant: ")
}

/// Edits can invalidate both the role and the byte boundaries. Fail closed on
/// stale content, invalid UTF-8 offsets, overlapping spans or unknown provenance.
fn verified_role_spans(doc: &MemoryDocument, key: &str, prefix: &str) -> Vec<MessageSpan> {
    let Some(raw) = doc.metadata.get(key) else {
        return Vec::new();
    };
    if !content_intact(doc) {
        return Vec::new();
    }
    let Ok(spans) = Vec::<MessageSpan>::deserialize(raw) else {
        return Vec::new();
    };
    let Some((start, end)) = doc
        .metadata
        .get("start_sequence")
        .and_then(|x| x.as_i64())
        .zip(doc.metadata.get("end_sequence").and_then(|x| x.as_i64()))
    else {
        return Vec::new();
    };
    if start <= 0 || start > end || end > i64::from(i32::MAX) {
        return Vec::new();
    }
    let mut last_sequence = 0;
    let mut last_end = 0;
    for span in &spans {
        if !(start..=end).contains(&i64::from(span.sequence))
            || (i64::from(span.sequence) == start) != (span.start == 0)
            || (i64::from(span.sequence) == end) != (span.end == doc.content.len())
            || span.sequence <= last_sequence
            || span.start < last_end
            || !doc
                .content
                .get(span.start..span.end)
                .and_then(|s| s.strip_prefix(prefix))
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

#[cfg(test)]
mod tests {
    mod coverage;
    mod current_recency;
    mod dialogue;
    mod holdings;
    mod inventory_additions;
    mod joint;
    mod numbers;
    mod period;
    mod proposed_amounts;
    mod recurring;

    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn only_a_distinct_recorded_sender_can_support_an_adjacent_statement() {
        let hit = |speaker, topic, local_segment| DirectMatch {
            speaker,
            topic,
            local_segment,
            priority: 3.5,
            terms: HashSet::new(),
        };
        let current = hit(Some(1), 0.5, None);
        let left = hit(Some(2), 0.75, None);
        let right = hit(Some(3), 1.0, None);
        let other = hit(Some(1), 1.25, None);
        let unknown = hit(None, 1.25, None);
        assert_eq!(current.dialogue_bonus([None, None]), 0.0);
        assert_eq!(unknown.dialogue_bonus([Some(&left), None]), 0.0);
        assert_eq!(current.dialogue_bonus([Some(&other), Some(&unknown)]), 0.0);
        assert_eq!(current.dialogue_bonus([Some(&left), Some(&right)]), 1.0);
        assert_eq!(current.dialogue_bonus([Some(&right), Some(&left)]), 1.0);
        assert_eq!(current.dialogue_bonus([None, Some(&left)]), 0.875);
        // Missing revisions must not link positions across segments.
        let a = hit(Some(1), 0.5, Some(7));
        let b = hit(Some(2), 0.5, Some(8));
        let c = hit(Some(2), 0.5, Some(7));
        assert_eq!(a.dialogue_bonus([Some(&b), Some(&left)]), 0.0);
        assert_eq!(a.dialogue_bonus([Some(&c), None]), 0.75);
    }

    fn exchange(words: &str) -> MemoryDocument {
        let content = format!("user: {words}\nassistant: thank you");
        MemoryDocument {
            id: "doc".into(),
            node_id: "node".into(),
            conversation_id: "c".into(),
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            partition_id: "p".into(),
            memory_type: MemoryType::Segment,
            effective_score: 1.0,
            metadata: [
                (
                    "content_hash".into(),
                    json!(hex::encode(Sha256::digest(content.as_bytes()))),
                ),
                ("source_conversation_revision".into(), json!(3)),
                ("start_sequence".into(), json!(1)),
                ("end_sequence".into(), json!(2)),
                (
                    "user_turn_spans".into(),
                    json!([{"sequence":1,"start":0,"end":words.len()+6}]),
                ),
                (
                    "message_times".into(),
                    json!({"1":"2026-05-13T07:00:00+08:00"}),
                ),
                ("message_speakers".into(), json!({"1":2})),
            ]
            .into(),
            content,
            ..Default::default()
        }
    }

    #[test]
    fn an_already_ranked_opening_cannot_confirm_itself_from_metadata() {
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            top_n: 1,
            query: "How many instruments do I own?".into(),
            ..Default::default()
        };
        let mut later = exchange("Can you organize my instruments?");
        later.metadata.insert("start_sequence".into(), json!(3));
        later.metadata.insert("end_sequence".into(), json!(4));
        later.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(3);
        let mut other = exchange("Other conversation.");
        other.conversation_id = "d".into();
        let mut first = exchange("I own a flute.");
        first
            .metadata
            .insert("conversation_expanded".into(), json!(true));
        let docs = [later, other, first];
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            &docs,
            docs.len(),
        );
        let index = Index::new(&pool);
        assert_eq!(index.quotes.len(), 3);
        assert_eq!(index.quotes[2].context, 0.5);
    }

    #[test]
    fn advice_support_needs_a_related_statement_without_a_different_speaker() {
        let selected = |query: &str, words: &str, named: bool| {
            let input = SearchInput {
                user_id: "u".into(),
                workspace_id: "w".into(),
                generation_id: "g".into(),
                top_n: 8,
                query: query.into(),
                ..Default::default()
            };
            let mut doc = exchange(words);
            if !named {
                doc.metadata.remove("message_speakers");
            }
            let docs = [doc];
            let pool = ExcerptPool::new(
                &input,
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                &docs,
                docs.len(),
            );
            let index = Index::new(&pool);
            let turns = collect_turns(&index, &[], 2048, &Selection::default(), false);
            turns[0].signals.constraint
        };
        let question = "Could you recommend a painting class?";
        let detail = "I prefer painting outdoors.";
        assert!(selected(question, detail, false));
        assert!(!selected(question, detail, true));
        assert!(!selected(question, "I prefer shorter flights.", false));
        assert!(!selected("When did I go painting?", detail, false));
        assert!(!selected(
            "How many painting classes did I take?",
            detail,
            false
        ));
        assert!(selected("请推荐一些绘画课程。", "我喜欢户外绘画。", false));
        assert!(!selected("给我推荐几种绘画工具。", "我喜欢唱歌。", false));
    }

    #[test]
    fn price_specificity_is_per_subject_and_keeps_ties_and_paraphrases() {
        let mut prices = PriceCoverage::default();
        let tickets = [0];
        let rail_tickets = [0, 1];
        let bus_tickets = [2, 0];
        let lodging = [3];
        for terms in [&tickets[..], &rail_tickets, &bus_tickets, &lodging] {
            prices.observe(terms);
        }
        assert!(!prices.supports(&tickets));
        assert!(prices.supports(&rail_tickets));
        assert!(prices.supports(&bus_tickets));
        assert!(prices.supports(&lodging));
        assert!(prices.supports(&[]));
        let weekend_rail_tickets = [4, 1, 0];
        prices.observe(&weekend_rail_tickets);
        assert!(prices.supports(&weekend_rail_tickets));
        assert!(prices.supports(&rail_tickets));
        assert!(prices.supports(&[1, 0]));
        assert!(!prices.supports(&tickets));
        // Two terms always seen together do not narrow one another.
        let mut duplicates = PriceCoverage::default();
        duplicates.observe(&[0, 1]);
        duplicates.observe(&[0, 1, 2]);
        assert!(!duplicates.supports(&[0, 1]));
    }

    #[test]
    fn cost_support_requires_a_relevant_statement_and_a_monetary_question() {
        let signal = |query: &str, words: &str, named: bool| {
            let input = SearchInput {
                user_id: "u".into(),
                workspace_id: "w".into(),
                generation_id: "g".into(),
                top_n: 8,
                query: query.into(),
                ..Default::default()
            };
            let mut doc = exchange(words);
            if !named {
                doc.metadata.remove("message_speakers");
            }
            let docs = [doc];
            let pool = ExcerptPool::new(
                &input,
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                &docs,
                docs.len(),
            );
            let index = Index::new(&pool);
            let turns = collect_turns(&index, &[], 2048, &Selection::default(), false);
            turns[0].signals.price_terms.is_some()
        };
        let cost = "How much did I spend on train tickets this month?";
        let ticket = "I paid $20 for the train tickets.";
        assert!(signal(cost, ticket, false));
        assert!(!signal(cost, ticket, true));
        assert!(!signal(cost, "I spent $35 on groceries this month.", false));
        assert!(!signal(
            "How many hours did I spend on the train?",
            ticket,
            false
        ));
        assert!(!signal("How many train tickets did I buy?", ticket, false));
        assert!(signal(
            "我这个月买火车票总共花了多少钱？",
            "我买了80元的火车票。",
            false
        ));
    }

    #[test]
    fn time_only_overlap_cannot_promote_an_unrelated_calculation_report() {
        for (q, unrelated, related) in [
            (
                "How many races did I enter in the last two weeks?",
                "I took 5 photographs in the last two weeks.",
                "I entered 2 races.",
            ),
            (
                "How much did I spend on tickets yesterday?",
                "I walked 10 miles yesterday.",
                "I bought two tickets for $18.",
            ),
            (
                "过去十天我参加了几次合唱？",
                "过去十天我拍了8张照片。",
                "我参加了2次合唱排练。",
            ),
            (
                "上个月我交了几次房租？",
                "上个月我拍了3次照片。",
                "我付了2次房租。",
            ),
        ] {
            let input = SearchInput {
                user_id: "u".into(),
                workspace_id: "w".into(),
                generation_id: "g".into(),
                top_n: 8,
                query: q.into(),
                ..Default::default()
            };
            let mut docs = [exchange(unrelated), exchange(related)];
            docs[1].conversation_id = "other".into();
            docs[1].node_id = "other-node".into();
            let pool = ExcerptPool::new(
                &input,
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                &docs,
                docs.len(),
            );
            let index = Index::new(&pool);
            let turns = collect_turns(&index, &[], 2048, &Selection::default(), false);
            assert_eq!(turns.len(), 2);
            assert!(!turns[0].signals.hits.is_empty(), "{q}");
            assert!(matches!(turns[0].signals.report, Report::Detailed { .. }));
            assert_eq!(turns[0].separate_report, None, "{q}");
            assert_eq!(turns[1].separate_report, Some(0.5), "{q}");
        }
    }

    #[test]
    fn aggregate_support_requires_a_new_source_and_a_verified_match() {
        let mut input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "How many excursions?".into(),
            top_n: 8,
            ..Default::default()
        };
        let doc = |id: &str, seq: usize, words: &str| {
            let mut d = exchange(words);
            d.conversation_id = id.into();
            d.node_id = format!("{id}-{seq}");
            d.metadata.insert("start_sequence".into(), json!(seq));
            d.metadata.insert("end_sequence".into(), json!(seq + 1));
            d.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(seq);
            d
        };
        let first = doc("a", 1, "I walked 9 miles.");
        let docs = [
            first.clone(),
            doc("a", 3, "Does this count?"),
            doc("b", 1, "I walked 5 miles."),
            doc("b", 1, "I walked 5 miles."),
            doc("c", 1, "I booked 3 excursions."),
            doc("d", 1, "Any ideas for 2 excursions?"),
        ];
        let collect = |q: &SearchInput, primary: &[MemoryDocument], required: &Selection| {
            let pool = ExcerptPool::new(
                q,
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                &docs,
                docs.len(),
            );
            let index = Index::new(&pool);
            let turns = collect_turns(&index, primary, 5000, required, false);
            let mut reports: Vec<_> = turns.iter().enumerate().rev().collect();
            let first = reports[0].0;
            prefer_separate_report(&mut reports, &[], &turns, &HashSet::new());
            assert_eq!(reports[0].0, first);
            reports
                .iter()
                .filter_map(|(_, t)| t.separate_report.map(|_| t.rank))
                .collect::<Vec<_>>()
        };
        let empty = Selection::default();
        // A has two distinct hits, B only duplicates, C a direct match, D a question.
        assert_eq!(collect(&input, &[], &empty), [0, 4]);
        assert_eq!(collect(&input, &[first], &empty), [4]);
        assert_eq!(
            collect(&input, &[], &Selection::from_positions(vec![1])),
            [4]
        );
        input.query = "Do you recommend these excursions?".into();
        assert!(collect(&input, &[], &empty).is_empty());
    }

    #[test]
    fn a_reused_node_or_changed_view_cannot_corroborate_a_price_omission() {
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "How much did I pay for welding lessons?".into(),
            ..Default::default()
        };
        let mut docs = [
            exchange("I paid $28 for welding lessons."),
            exchange("I paid $33 for welding lessons."),
            exchange("I paid $81 for dance lessons."),
        ];
        for (i, doc) in docs.iter_mut().enumerate() {
            doc.metadata.remove("message_speakers");
            doc.metadata.insert("segment_index".into(), json!(0));
            doc.metadata
                .insert("injection_bucket".into(), json!("general_search"));
            doc.partition_id.clear();
            doc.status = "active".into();
            doc.revision = 1;
            doc.conversation_id = format!("course-{i}");
            doc.id = segment_id(&doc.generation_id, &doc.conversation_id, 0);
            doc.node_id = format!("node:segment:{}", doc.id);
        }
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            &docs,
            docs.len(),
        );
        let omit =
            |records: &[MemoryDocument]| pool.competing_exchanges(records, &Selection::default());
        assert_eq!(omit(&docs), HashSet::from([docs[2].node_id.clone()]));
        for change in [
            "speaker",
            "time",
            "duplicate",
            "ambiguous",
            "body",
            "span",
            "actor",
            "partition",
            "revision",
            "source",
            "id",
        ] {
            let mut visible = docs.to_vec();
            let doc = &mut visible[1];
            match change {
                "speaker" => {
                    doc.metadata
                        .insert("message_speakers".into(), json!({"1":1}));
                }
                "time" => {
                    doc.metadata.remove("message_times");
                }
                "duplicate" => visible.push(docs[1].clone()),
                "ambiguous" => visible.push(docs[2].clone()),
                "body" => doc.content.push_str(" Different text."),
                "span" => {
                    doc.metadata.remove("user_turn_spans");
                }
                "actor" => doc.user_id.push('2'),
                "partition" => doc.partition_id.push('p'),
                "revision" => doc.revision += 1,
                "source" => {
                    doc.metadata
                        .insert("source_conversation_revision".into(), json!(4));
                }
                "id" => doc.id.push('2'),
                _ => unreachable!(),
            }
            assert!(omit(&visible).is_empty(), "{change}");
            assert_eq!(omit(&docs), HashSet::from([docs[2].node_id.clone()]));
        }
        let partial = [docs[0].clone(), docs[2].clone()];
        assert!(omit(&partial).is_empty());
        let with_support = Selection::from_positions(vec![1]);
        assert_eq!(
            pool.competing_exchanges(&partial, &with_support),
            HashSet::from([docs[2].node_id.clone()])
        );
        assert!(omit(&partial).is_empty());
    }

    #[test]
    fn filtered_positions_reserve_space_but_never_become_source_views() {
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "How much was paid for rowing lessons?".into(),
            ..Default::default()
        };
        let mut docs = [
            exchange("I paid $24 for rowing lessons."),
            exchange("I paid $36 for rowing lessons."),
            exchange("If I paid $54 for rowing lessons, would I get a discount?"),
        ];
        for (i, doc) in docs.iter_mut().enumerate() {
            doc.metadata.remove("message_speakers");
            doc.node_id = format!("node-{i}");
            doc.conversation_id = format!("conv-{i}");
        }
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            &docs,
            docs.len(),
        );
        let mut selected = Selection::default();
        for retain in [false, true, false] {
            let plan = if retain {
                QuotePlan::Retain(&selected)
            } else {
                QuotePlan::Expand(&selected)
            };
            let (text, next) = pack_turns(&pool, &[], "", &EvidenceOptions::default(), plan);
            assert_eq!(next.visible, [0, 1]);
            assert_eq!(next.withheld, [2]);
            assert!(!text.contains("$54"));
            assert_eq!(pool.views(&next).len(), 2);
            selected = next;
        }
    }

    #[test]
    fn rerendering_an_omission_cannot_admit_new_excerpts() {
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "How much was paid for climbing lessons in total?".into(),
            ..Default::default()
        };
        let mut docs = [
            exchange("I paid $25 for climbing lessons."),
            exchange("An instructor said, “I paid $32 for climbing lessons.”"),
        ];
        docs[1].conversation_id = "other".into();
        docs[1].node_id = "other-node".into();
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            &docs,
            docs.len(),
        );
        let opts = EvidenceOptions::default();
        let prior = Selection::from_positions(vec![0]);
        let (initial, retained) = pack_turns(&pool, &[], "", &opts, QuotePlan::Retain(&prior));
        assert_eq!(retained.visible, prior.visible);
        let index = pool.index.get().unwrap();
        assert!(index.quotes[0].signals.get().is_some());
        assert!(index.quotes[1].signals.get().is_none());
        let (_, wider) = pack_turns(&pool, &[], "", &opts, QuotePlan::Expand(&prior));
        assert_eq!(wider.visible, [0, 1]);
        assert!(index.quotes[1].signals.get().is_some());
        let (text, fixed) = pack_turns(&pool, &[], "", &opts, QuotePlan::Retain(&prior));
        assert_eq!(initial, text);
        assert_eq!(fixed.visible, prior.visible);
        assert!(text.contains("$25") && !text.contains("$32"));
    }

    #[test]
    fn promoting_an_excerpt_requires_the_same_source_text_speaker_and_local_date() {
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "pruning".into(),
            ..Default::default()
        };
        let docs = [exchange("I finished pruning")];
        let pool = ExcerptPool::new(
            &input,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            &docs,
            docs.len(),
        );
        let empty = Selection::default();
        let (_, quote) = pack_turns(
            &pool,
            &[],
            "",
            &EvidenceOptions::default(),
            QuotePlan::Expand(&empty),
        );
        assert_eq!(quote.visible.len(), 1);
        let accepts = |doc| pool.preserves(&quote, &[doc], &empty);
        assert!(accepts(docs[0].clone()));
        assert!(!accepts(exchange("I skipped pruning")));
        let mut other = docs[0].clone();
        other.partition_id = "different".into();
        assert!(!accepts(other));
        for (key, change) in [
            ("source_conversation_revision", json!(4)),
            ("message_speakers", json!({"1":3})),
            ("message_times", json!({"1":"2026-05-12T23:00:00Z"})),
            ("content_hash", json!("stale")),
        ] {
            let mut other = docs[0].clone();
            other.metadata.insert(key.into(), change);
            assert!(!accepts(other), "{key}");
        }
    }

    #[test]
    fn expanding_a_window_preserves_the_local_recording_date() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../tests/eval/testdata/excerpt_time.json"
        ))
        .unwrap();
        let input = SearchInput {
            user_id: "u".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            include_segments: true,
            query: "pruning".into(),
            ..Default::default()
        };
        let make = |clock: &serde_json::Value| {
            let mut doc = exchange("I finished pruning yesterday");
            doc.metadata.remove("message_times");
            if let Some(at) = clock["message"].as_str() {
                doc.metadata.insert("message_times".into(), json!({"1":at}));
            }
            if let Some(at) = clock["session"].as_str() {
                doc.metadata.insert("session_started_at".into(), json!(at));
            }
            if let Some(at) = clock["created"].as_str() {
                doc.created_at = at.parse().unwrap();
            }
            doc
        };
        for case in cases.as_array().unwrap() {
            let docs = [make(&case["from"]), make(&case["to"])];
            let pool = ExcerptPool::new(
                &input,
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                &docs,
                docs.len(),
            );
            let index = pool.index.get_or_init(|| Index::new(&pool));
            assert_eq!(index.quotes.len(), 2);
            let original = Selection::from_positions(vec![0]);
            let alternate = Selection::from_positions(vec![1]);
            let expected = case["retain"].as_bool().unwrap();
            assert_eq!(
                pool.preserves(&original, &docs[1..], &Selection::default()),
                expected,
                "whole record {case}"
            );
            assert_eq!(
                pool.preserves(&original, &[], &alternate),
                expected,
                "overlap {case}"
            );
            assert!(pool.preserves(&original, &[], &original));
        }
    }

    #[test]
    fn query_hits_preserve_tokenization_order_and_per_message_frequency() {
        let messages = [
            "太空站 太空站! OrbitLog AC-17 orbitLog. Visits and visited.",
            "Visits? AC ac-17. VISIT the 太空站",
            "the the of of",
            "太",
            "OrbitLog AC-17 visits",
            "",
        ];
        for query in ["AC-17 visits 太空站 OrbitLog", "the of", "太", ""] {
            let terms = extract_query_terms(query);
            let lookup = query_terms(query);
            let mut last_seen = vec![usize::MAX; terms.len()];
            for (i, text) in messages.iter().enumerate() {
                let got = query_matches(&lookup, text, i, &mut last_seen);
                let ids: Vec<_> = extract_query_terms(text)
                    .iter()
                    .filter_map(|term| terms.iter().position(|q| q == term))
                    .collect();
                assert_eq!(got, ids);
            }
        }
    }
}
