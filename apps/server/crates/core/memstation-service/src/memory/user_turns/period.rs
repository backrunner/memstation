//! A repeated request may leave a date range represented only at one
//! end. Offer one original report per missing interval.
use super::{
    ConversationTurns, ExcerptPool, Index, Selection, Turn, message_time, session_time, source_key,
    without_date_references,
};
use crate::memory::salience::{
    activity_statements, assertions, can_yield_to_dated_report, mentions_price, states_constraint,
};
use memstation_domain::MemoryDocument;
use memstation_store::lexical::extract_query_terms;
use std::collections::HashSet;

pub(super) fn allocation(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    primary: &[MemoryDocument],
    turns: &[Turn<'_>],
    groups: &[ConversationTurns<'_>],
    required: &Selection,
) -> Option<(Vec<usize>, Selection)> {
    let mut keep = required.visible.clone();
    let mut covered = HashSet::new();
    let mut available = false;
    let mut visible = HashSet::new();
    for (turn, _) in groups.iter().flat_map(|g| &g.turns) {
        visible.insert(turn.position);
        if can_yield_to_dated_report(turn.quote) && !required.contains(turn.position) {
            available = true;
        } else {
            keep.push(turn.position);
            covered.extend(index.dates.bucket(turn.quote, turn.time));
        }
    }
    if !available {
        return None;
    }
    let shown = pool.visible_ranks(primary);
    for quote in &index.quotes {
        if shown.contains(&quote.rank) {
            let time =
                message_time(quote.doc, quote.sequence).unwrap_or_else(|| session_time(quote.doc));
            covered.extend(index.dates.bucket(quote.text, time));
        }
    }
    let topics = extract_query_terms(&without_date_references(&pool.input.query))
        .into_iter()
        .filter(|s| s.chars().nth(1).is_some())
        .collect::<HashSet<_>>();
    if topics.is_empty() {
        return None;
    }
    let mut candidates = turns
        .iter()
        .filter_map(|turn| {
            if visible.contains(&turn.position)
                || turn.doc.metadata.contains_key("message_speakers")
                || turn.doc.generation_id.is_empty()
                || source_key(turn.doc).revision? <= 0
            {
                return None;
            }
            let text = turn.quote.strip_prefix("user: ")?;
            if mentions_price(text) || states_constraint(text) {
                return None;
            }
            // A number elsewhere in the message or the date of a follow-up
            // question must not locate an undated account in the window.
            let bucket = index.dates.bucket(text, turn.time)?;
            let mut best = 0;
            for original in assertions(text) {
                if index.dates.bucket(original, turn.time) != Some(bucket) {
                    continue;
                }
                let phrase = without_date_references(original);
                for clause in activity_statements(&phrase) {
                    let overlap = extract_query_terms(clause)
                        .iter()
                        .filter(|t| topics.contains(*t))
                        .count();
                    best = best.max(overlap);
                }
            }
            (best > 0 && !covered.contains(&bucket)).then_some((best, turn, bucket))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|(a, p, _), (b, q, _)| {
        b.cmp(a)
            .then_with(|| q.support.total_cmp(&p.support))
            .then_with(|| p.rank.cmp(&q.rank))
    });
    let positions = candidates
        .into_iter()
        .filter_map(|(_, t, bucket)| covered.insert(bucket).then_some(t.position))
        .collect::<Vec<_>>();
    (!positions.is_empty()).then(|| (positions, Selection::from_positions(keep)))
}
