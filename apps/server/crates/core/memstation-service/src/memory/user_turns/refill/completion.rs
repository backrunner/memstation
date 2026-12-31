//! Extend a user excerpt in place. The already rendered prefix stays intact.

use super::*;
use std::ops::Range;

pub(super) fn extend(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    selected: &mut [MemoryDocument],
    linked: Range<usize>,
    space: Space,
    heading: &str,
    (labels, offset): (&mut SessionLabels, usize),
) -> String {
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
        if let Some(parts) = verified_parts(input, doc, view) {
            verified.insert(doc.node_id.as_str(), (rank, index, parts));
        }
    }
    if verified.is_empty() {
        return String::new();
    }

    // Keep the original rank and conversation numbers, even for documents
    // that supplied no lines. The same exclusions apply across every section.
    let mut turns = collect_turns(input, candidates, whole, space.bytes, |doc| {
        verified.contains_key(doc.node_id.as_str())
    });
    retain_new_matches(&mut turns, selected, &input.query);
    // A high-ranked segment may already have supplied its strongest quote.
    // Compare the remaining turns directly. Stable ties retain source rank
    // and position, including queries with only ubiquitous terms.
    if turns.len() > 1 {
        weigh_direct_matches(&mut turns, &input.query);
        turns.sort_by(|a, b| b.priority.total_cmp(&a.priority));
    }
    let groups = select_turns(&turns, space, 0);
    labels.record(&groups, offset + heading.len());
    let (text, mut additions) = render_groups(groups, heading);
    for (rank, index, mut parts) in verified.into_values() {
        let Some(extra) = additions.remove(&rank) else {
            continue;
        };
        parts.extend(extra);
        parts.sort_unstable_by_key(|&(seq, _)| seq);
        selected[index] = excerpt_view(&candidates[rank], parts);
    }
    text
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
) -> Option<ExcerptParts<'a>> {
    let shown = view.metadata.get("excerpt_sequences")?.as_array()?;
    let spans = quotable_spans(input, doc);
    if shown.is_empty() || shown.len() >= spans.len() {
        return None;
    }
    // Walk source spans monotonically. Quoted text can itself contain
    // delimiters, speaker labels or other copies of the same message.
    let mut spans = spans.into_iter();
    let mut parts = Vec::with_capacity(shown.len());
    for value in shown {
        let sequence = i32::try_from(value.as_i64()?).ok()?;
        let span = spans.find(|s| s.sequence == sequence)?;
        parts.push((sequence, &doc.content[span.start..span.end]));
    }
    // Exact reconstruction also checks source scope, both revisions,
    // all message parts and the visible clock and speaker metadata.
    (excerpt_view(doc, parts.clone()) == *view).then_some(parts)
}
