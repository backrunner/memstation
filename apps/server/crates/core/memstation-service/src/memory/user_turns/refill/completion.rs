//! Extend a user excerpt in place. The already rendered prefix stays intact.

use super::*;
use std::ops::Range;

pub(super) fn extend<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    selected: &mut [MemoryDocument],
    linked: Range<usize>,
    space: Space,
    heading: &str,
    (labels, offset): (&mut SessionLabels<'a>, usize),
) -> String {
    let remaining = matches(input, candidates, selected, linked, space.bytes);
    let groups = select_turns(&remaining.turns, space, 0);
    labels.record(&groups, offset + heading.len());
    let (text, additions) = render_groups(groups, heading);
    remaining.commit(candidates, selected, additions);
    text
}

pub(in crate::memory::user_turns) struct Matches<'a> {
    pub(in crate::memory::user_turns) turns: Vec<Turn<'a>>,
    views: HashMap<usize, PartialView<'a>>,
}

struct PartialView<'a> {
    index: usize,
    parts: ExcerptParts<'a>,
    spans: Vec<MessageSpan>,
}

pub(in crate::memory::user_turns) fn matches<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    selected: &[MemoryDocument],
    linked: Range<usize>,
    bytes: usize,
) -> Matches<'a> {
    let whole = whole_records(selected);
    let mut verified = HashMap::new();
    for (index, view) in selected.iter().enumerate().skip(whole.len()) {
        // Linked excerpts are independent store projections and can contain
        // entire exchanges. Only expand our own user-only projections.
        if linked.contains(&index) || view.memory_type != MemoryType::Segment {
            continue;
        }
        let Some((rank, doc)) = unique_match(candidates, view) else {
            continue;
        };
        if unique_match(selected, view).is_none()
            || !eligible_source(doc)
            || doc.revision <= 0
            || metadata_bool(&doc.metadata, "source_context")
        {
            continue;
        }
        if let Some(partial) = verified_parts(input, doc, view, index) {
            verified.insert(rank, partial);
        }
    }
    if verified.is_empty() {
        return Matches {
            turns: Vec::new(),
            views: verified,
        };
    }

    // Keep the original rank and conversation numbers, even for documents
    // that supplied no lines. The same exclusions apply across every section.
    // Both passes walk the same immutable candidates. Consume the exact
    // spans that proved each view, including the already quoted positions.
    let mut turns = collect_turns(candidates, whole, bytes, |rank, _| {
        verified
            .get_mut(&rank)
            .map(|view| std::mem::take(&mut view.spans))
            .unwrap_or_default()
    });
    if !turns.is_empty() {
        retain_new_matches(&mut turns, selected, &input.query);
    }
    // A high-ranked segment may already have supplied its strongest quote.
    // Compare the remaining turns directly. Stable ties retain source rank
    // and position, including queries with only ubiquitous terms.
    if turns.len() > 1 {
        weigh_direct_matches(&mut turns, &input.query);
        turns.sort_by(|a, b| b.priority.total_cmp(&a.priority));
    }
    Matches {
        turns,
        views: verified,
    }
}

impl<'a> Matches<'a> {
    pub(in crate::memory::user_turns) fn shown(&self, turn: Turn<'a>) -> &[(i32, &'a str)] {
        // Only verified partial views supply candidates to this collection.
        &self.views[&turn.rank].parts
    }

    pub(in crate::memory::user_turns) fn commit(
        self,
        candidates: &[MemoryDocument],
        selected: &mut [MemoryDocument],
        mut additions: HashMap<usize, ExcerptParts<'a>>,
    ) {
        for (rank, view) in self.views {
            let Some(extra) = additions.remove(&rank) else {
                continue;
            };
            let mut parts = view.parts;
            parts.extend(extra);
            parts.sort_unstable_by_key(|&(seq, _)| seq);
            selected[view.index] = excerpt_view(&candidates[rank], parts);
        }
    }
}

fn unique_match<'a>(
    records: &'a [MemoryDocument],
    view: &MemoryDocument,
) -> Option<(usize, &'a MemoryDocument)> {
    let mut matches = records
        .iter()
        .enumerate()
        .filter(|(_, d)| d.id == view.id || d.node_id == view.node_id);
    let (rank, doc) = matches.next()?;
    (doc.id == view.id && doc.node_id == view.node_id && matches.next().is_none())
        .then_some((rank, doc))
}

fn verified_parts<'a>(
    input: &SearchInput,
    doc: &'a MemoryDocument,
    view: &MemoryDocument,
    index: usize,
) -> Option<PartialView<'a>> {
    let shown = view.metadata.get("excerpt_sequences")?.as_array()?;
    // Verification accepts the entire array or rejects it. Its raw length
    // can rule out an extension, but can never authorize a quote.
    if shown.is_empty() || shown.len() >= doc.metadata.get("user_turn_spans")?.as_array()?.len() {
        return None;
    }
    let spans = quotable_spans(input, doc);
    // Walk source spans monotonically. Quoted text can itself contain
    // delimiters, speaker labels or other copies of the same message.
    let mut remaining = spans.iter();
    let mut parts = Vec::with_capacity(shown.len());
    for value in shown {
        let sequence = i32::try_from(value.as_i64()?).ok()?;
        let span = remaining.find(|s| s.sequence == sequence)?;
        parts.push((sequence, &doc.content[span.start..span.end]));
    }
    // Exact reconstruction also checks source scope, both revisions,
    // all message parts and the visible clock and speaker metadata.
    (excerpt_view(doc, parts.clone()) == *view).then_some(PartialView {
        index,
        parts,
        spans,
    })
}
