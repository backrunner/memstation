//! Change the priority of original messages without opening new slots
//! for unrelated evidence.

use std::collections::HashSet;

use super::{ConversationTurns, Displacement, Selection, Space, Turn, select_turns};
use crate::memory::salience::{Report, reports_event, simple_request};

// Changing which statement has priority must not free up space for
// unrelated new suggestions, quoted prices or hypothetical quantities.
pub(super) fn promotion_candidates<'a>(
    groups: &[ConversationTurns<'a>],
    turns: &[Turn<'a>],
    promote: impl Fn(&Turn<'a>) -> bool,
) -> Vec<Turn<'a>> {
    let visible: HashSet<_> = groups
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| t.position)
        .collect();
    turns
        .iter()
        .copied()
        .filter(|t| promote(t) || visible.contains(&t.position))
        .collect()
}

// Try one more inventory detail. Only a counted opening may displace a
// generic opening request. The first match and previous windows always win.
pub(super) fn add_inventory_detail<'a>(
    groups: &mut Vec<ConversationTurns<'a>>,
    turns: &[Turn<'a>],
    space: Space,
    numbers: &[usize],
    required: &Selection,
) {
    let selected = || groups.iter().flat_map(|g| &g.turns);
    let Some(extra) = turns
        .iter()
        .find(|t| t.signals.inventory_detail && !selected().any(|(s, _)| s.position == t.position))
    else {
        return;
    };
    let keep = selected()
        .filter_map(|(t, _)| {
            (t.position == turns[0].position
                || required.contains(t.position)
                || t.signals.inventory_detail
                || t.signals.event
                || matches!(t.signals.report, Report::Detailed { .. })
                || (t.sequence == 1
                    && (extra.sequence != 1
                        || t.signals.speaker.is_some()
                        || !simple_request(t.quote)))
                || reports_event(t.quote, true, None))
            .then_some(t.position)
        })
        .collect::<HashSet<_>>();
    if let Some(next) = reallocate(groups, turns, space, numbers, keep, &[extra.position]) {
        *groups = next;
    }
}

fn reallocate<'a>(
    groups: &[ConversationTurns<'a>],
    turns: &[Turn<'a>],
    space: Space,
    numbers: &[usize],
    mut keep: HashSet<usize>,
    additions: &[usize],
) -> Option<Vec<ConversationTurns<'a>>> {
    keep.extend(additions);
    let required = Selection::from_positions(keep.iter().copied().collect());
    let eligible = promotion_candidates(groups, turns, |t| additions.contains(&t.position));
    let next = select_turns(&eligible, space, numbers, &required);
    for (turn, _) in next.iter().flat_map(|g| &g.turns) {
        keep.remove(&turn.position);
    }
    keep.is_empty().then_some(next)
}

pub(super) fn text_space(groups: &[ConversationTurns<'_>]) -> Space {
    let mut size = Space::default();
    for group in groups {
        for line in std::iter::once(&group.stamp).chain(group.turns.iter().map(|(_, line)| line)) {
            size.bytes += line.len();
            size.words += line.split_whitespace().count();
        }
    }
    size
}

/// Admit every requested position together or keep the existing allocation.
/// Date coverage and user choices use different evidence but share the same
/// protection for the leading turn, prior windows and explicit reports.
pub(super) fn complete<'a>(
    groups: &mut Vec<ConversationTurns<'a>>,
    turns: &[Turn<'a>],
    space: Space,
    numbers: &[usize],
    required: &Selection,
    positions: &[usize],
) -> Option<Displacement> {
    let selected = || groups.iter().flat_map(|g| &g.turns);
    if selected()
        .filter(|(t, _)| positions.contains(&t.position))
        .count()
        == positions.len()
    {
        return None;
    }
    let keep = selected()
        .filter_map(|(t, _)| {
            (t.position == turns[0].position
                || required.contains(t.position)
                || t.signals.constraint
                || t.signals.event
                || t.signals.price_terms.is_some())
            .then_some(t.position)
        })
        .collect::<HashSet<_>>();
    let proposed = reallocate(groups, turns, space, numbers, keep, positions)?;
    let original = selected().map(|(t, _)| t.position).collect();
    let before = text_space(groups);
    let after = text_space(&proposed);
    *groups = proposed;
    Some(Displacement {
        original,
        before,
        after,
        additions_only: false,
    })
}
