//! Rebalance over-concentrated conversations after initial packing without
//! dropping any represented source, covered query term or substantive turn.

use std::collections::{HashMap, HashSet};

use memstation_domain::{MemoryDocument, MemoryType};

use super::{
    ConversationTurns, ExcerptPool, Index, Selection, Space, Turn, coverage,
    hydrated_user_sequence, promotions::promotion_candidates, segment_index, select_turns,
    source_key, verified_spans,
};
use crate::memory::{
    admission::refers_to_reply,
    salience::{Report, mentions_price, personal_request, states_choice, states_constraint},
};

// Only a non-opening follow-up question with no declarative assertion, no
// numeric/temporal qualifier, and no personal report, state, choice or price
// may yield a redundant 3rd+ slot in an over-represented conversation.
fn can_yield(t: &Turn<'_>) -> bool {
    let text = t.quote.strip_prefix("user: ").unwrap_or(t.quote).trim();
    text.ends_with(['?', '？'])
        && coverage::own(t)
        && !t.earliest
        && !t.focus
        && !t.signals.event
        && !t.signals.constraint
        && !t.signals.inventory_detail
        && t.signals.date == 0.0
        && t.signals.price_terms.is_none()
        && matches!(t.signals.report, Report::Absent)
        && !mentions_price(text)
        && !coverage::qualified(text)
        && !personal_request(text)
        && !states_choice(text)
        && !states_constraint(text)
}

fn try_swap<'a>(
    groups: &[ConversationTurns<'a>],
    turns: &[Turn<'a>],
    space: Space,
    numbers: &[usize],
    keep_set: &HashSet<usize>,
    visible_positions: &HashSet<usize>,
    additions: &[usize],
) -> Option<Vec<ConversationTurns<'a>>> {
    let mut required_pos: Vec<usize> = keep_set.iter().copied().collect();
    required_pos.extend_from_slice(additions);
    let required = Selection::from_positions(required_pos);
    let eligible = promotion_candidates(groups, turns, |t| additions.contains(&t.position));
    let next = select_turns(&eligible, space, numbers, &required);
    let next_pos: HashSet<usize> = next
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| t.position)
        .collect();
    if !keep_set.iter().all(|p| next_pos.contains(p))
        || !additions.iter().all(|p| next_pos.contains(p))
    {
        return None;
    }
    let evicted = visible_positions.difference(&next_pos).count();
    if evicted == 0 {
        return None;
    }
    if evicted <= additions.len() + 1 {
        return Some(next);
    }
    if additions.len() == 1 && evicted == 3 {
        let added_words: usize = turns
            .iter()
            .filter(|t| additions.contains(&t.position))
            .map(|t| t.signals.words)
            .sum();
        let evicted_words: usize = turns
            .iter()
            .filter(|t| visible_positions.contains(&t.position) && !next_pos.contains(&t.position))
            .map(|t| t.signals.words)
            .sum();
        if evicted_words <= added_words + 32 {
            return Some(next);
        }
    }
    None
}

pub(super) fn rebalance<'a>(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    primary: &[MemoryDocument],
    turns: &[Turn<'a>],
    groups: &mut Vec<ConversationTurns<'a>>,
    numbers: &[usize],
    space: Space,
) {
    if turns.is_empty()
        || turns.len() > 1024
        || space.words < 512
        || !index.distractions.is_empty()
        || index.cost_topics.is_some()
        || refers_to_reply(&pool.input.query)
    {
        return;
    }

    let shown: Vec<Turn<'a>> = groups
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| *t)
        .collect();
    if shown.len() < 4 || shown.len() >= turns.len() {
        return;
    }

    let mut by_source: HashMap<usize, Vec<Turn<'a>>> = HashMap::new();
    let mut visible_positions = HashSet::with_capacity(shown.len());
    let mut visible_seqs: HashMap<usize, Vec<i32>> = HashMap::new();
    for &t in &shown {
        by_source.entry(t.source).or_default().push(t);
        visible_positions.insert(t.position);
        visible_seqs.entry(t.source).or_default().push(t.sequence);
    }

    // Only intervene when at least one conversation monopolizes 3+ user excerpts.
    if !by_source.values().any(|xs| xs.len() >= 3) {
        return;
    }

    let mut primary_counts: HashMap<usize, usize> = HashMap::new();
    for doc in primary {
        if doc.memory_type == MemoryType::Segment
            && let Some(&source) = index.sources.get(&source_key(doc))
        {
            for span in verified_spans(doc) {
                *primary_counts.entry(source).or_insert(0) += 1;
                visible_seqs.entry(source).or_default().push(span.sequence);
            }
            if let Some(seq) = hydrated_user_sequence(doc) {
                *primary_counts.entry(source).or_insert(0) += 1;
                visible_seqs.entry(source).or_default().push(seq);
            }
        }
    }

    // Lock every <=2-turn conversation, at least two strongest turns of every
    // >=3-turn conversation, and every substantive statement or qualified question.
    let mut keep_set: HashSet<usize> = HashSet::with_capacity(shown.len());
    let mut unlocked: Vec<Turn<'a>> = Vec::new();
    for (_, mut list) in by_source {
        if list.len() <= 2 {
            keep_set.extend(list.into_iter().map(|t| t.position));
            continue;
        }
        list.sort_by(|a, b| {
            (b.priority + b.support)
                .total_cmp(&(a.priority + a.support))
                .then_with(|| a.rank.cmp(&b.rank))
        });
        let mut kept_in_source = 0usize;
        let mut rest = Vec::new();
        for t in list {
            if t.position == turns[0].position || !can_yield(&t) {
                keep_set.insert(t.position);
                kept_in_source += 1;
            } else {
                rest.push(t);
            }
        }
        for t in rest {
            if kept_in_source < 2 {
                keep_set.insert(t.position);
                kept_in_source += 1;
            } else {
                unlocked.push(t);
            }
        }
    }

    if unlocked.is_empty() {
        return;
    }

    // Preserve 100% of query-term coverage across the selected set.
    let mut covered_terms: HashSet<usize> = shown
        .iter()
        .filter(|t| keep_set.contains(&t.position))
        .flat_map(|t| t.signals.hits.iter().copied())
        .collect();
    unlocked.sort_by(|a, b| {
        (b.priority + b.support)
            .total_cmp(&(a.priority + a.support))
            .then_with(|| a.rank.cmp(&b.rank))
    });
    let mut yieldable_count = 0usize;
    for t in unlocked {
        if t.signals.hits.iter().any(|id| !covered_terms.contains(id)) {
            covered_terms.extend(t.signals.hits.iter().copied());
            keep_set.insert(t.position);
        } else {
            yieldable_count += 1;
        }
    }
    if yieldable_count == 0 {
        return;
    }

    // Collect true segment-0 openings of >=3-turn conversations first, or one
    // omitted internal declarative statement inside a >=4-turn conversation.
    let mut lead_offers: Vec<(f64, usize, usize, usize)> = Vec::new();
    let mut bridge_offers: Vec<(f64, usize, usize)> = Vec::new();
    for t in turns {
        if visible_positions.contains(&t.position)
            || !coverage::own(t)
            || can_yield(t)
            || t.signals.words > 96
            || (mentions_price(t.quote) && t.signals.price_terms.is_none())
        {
            continue;
        }
        let quote_cnt = shown.iter().filter(|s| s.source == t.source).count();
        let prim_cnt = primary_counts.get(&t.source).copied().unwrap_or(0);
        let total_cnt = quote_cnt + prim_cnt;
        let score = t.support + t.context + t.priority;

        if t.earliest && total_cnt >= 3 && segment_index(t.doc).is_none_or(|i| i == 0) {
            lead_offers.push((score + 0.5 * total_cnt as f64, t.rank, t.position, t.source));
            continue;
        }

        let text = t.quote.strip_prefix("user: ").unwrap_or(t.quote).trim();
        if total_cnt >= 4
            && t.signals.words <= 72
            && !text.ends_with(['?', '？'])
            && let Some(seqs) = visible_seqs.get(&t.source)
        {
            let before = seqs.iter().any(|&s| s < t.sequence && t.sequence - s <= 6);
            let after = seqs.iter().any(|&s| s > t.sequence && s - t.sequence <= 6);
            if before && after {
                bridge_offers.push((score + 0.25 * total_cnt as f64, t.rank, t.position));
            }
        }
    }

    let additions: Vec<usize> = if !lead_offers.is_empty() {
        lead_offers.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen_src = HashSet::new();
        lead_offers
            .into_iter()
            .filter(|o| seen_src.insert(o.3))
            .take(2)
            .map(|o| o.2)
            .collect()
    } else if !bridge_offers.is_empty() {
        bridge_offers.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        vec![bridge_offers[0].2]
    } else {
        return;
    };

    for n in (1..=additions.len()).rev() {
        if let Some(next) = try_swap(
            groups,
            turns,
            space,
            numbers,
            &keep_set,
            &visible_positions,
            &additions[..n],
        ) {
            *groups = next;
            return;
        }
    }
    if additions.len() == 2
        && let Some(next) = try_swap(
            groups,
            turns,
            space,
            numbers,
            &keep_set,
            &visible_positions,
            &additions[1..2],
        )
    {
        *groups = next;
    }
}
