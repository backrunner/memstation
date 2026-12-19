//! Offer one complete report that covers missing parts of the query.
//! A question may tie up space without actually stating anything on topic.

use super::{
    ConversationTurns, Displacement, ExcerptPool, Index, Selection, Space, Turn, promotions,
    source_key, tokenize_weighted,
};
use crate::memory::{
    admission::refers_to_reply,
    calendar::has_time_reference,
    salience::{
        Report, activity_statements, mentions_price, personal_request, states_choice,
        states_constraint, states_context,
    },
};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

pub(super) fn own(t: &Turn<'_>) -> bool {
    let key = source_key(t.doc);
    !t.doc.metadata.contains_key("message_speakers")
        && key.revision.is_some_and(|n| n > 0)
        && !key.generation.trim().is_empty()
}

pub(super) fn qualified(text: &str) -> bool {
    static QUALIFIER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:if|suppose|imagine|did|was|were|tomorrow|weekend|tonight|",
            r"previously|yesterday|zero|one|two|three|four|five|six|seven|eight|nine|",
            r"ten|eleven|twelve|(?:thir|four|fif|six|seven|eigh|nine)teen|twenty|",
            r"thirty|forty|fifty|sixty|seventy|eighty|ninety|dozen|hundred|thousand)\b",
            r"|一(?:$|[^下些点點])|[零二两兩三四五六七八九十百千万萬]|假设|假設|如果|明天|今晚|上周|上週"
        ))
        .unwrap()
    });
    text.chars().any(char::is_numeric) || QUALIFIER.is_match(text) || has_time_reference(text)
}

// A general request may have a short preamble asking for help. A separate
// declarative sentence or a quantity can carry evidence even with no hits.
pub(super) fn inquiry(t: &Turn<'_>) -> bool {
    let s = t.signals;
    !s.event
        && !s.constraint
        && !s.inventory_detail
        && matches!(s.report, Report::Absent)
        && s.price_terms.is_none()
        && request(&t.quote["user: ".len()..], s.hits.len())
}

pub(super) fn request(text: &str, hits: usize) -> bool {
    static ASK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:(?:can|could|would|do) you\b|(?:what|where|which|how)\b|",
            r"(?:请|請|能否|能不能|能|可以)[帮幫])"
        ))
        .unwrap()
    });
    static LEAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:i (?:need|want|would like) (?:some )?help\b|",
            r"i(?:['’]m| am) (?:eager|excited|hoping|looking|trying) to\b)"
        ))
        .unwrap()
    });
    let text = text.trim();
    if !text.ends_with(['?', '？']) || hits > 1 {
        return false;
    }
    let query = if let Some((lead, last)) = text.split_once(['.', '。']) {
        if hits > 0 || !LEAD.is_match(lead) {
            return false;
        }
        last.trim()
    } else {
        text
    };
    ASK.is_match(query)
        && !personal_request(query)
        && !query
            .trim_end_matches(['?', '？'])
            .contains(['.', '。', '?', '？'])
        && !text.contains(['"', '“', '”', '「', '」', '‘', '《', '!', '！', '\n'])
        && !qualified(text)
        && !mentions_price(text)
        && !states_choice(text)
        && !states_constraint(text)
        && !states_context(text)
}

// Match inside a first-person statement. A topic in a separate request,
// a negative example or a quotation cannot corroborate another statement.
fn terms(t: &Turn<'_>, index: &Index<'_>, topics: &HashSet<usize>) -> HashSet<usize> {
    activity_statements(&t.quote["user: ".len()..])
        .flat_map(tokenize_weighted)
        .filter_map(|(s, _)| index.terms.get(&s).copied())
        .filter(|id| topics.contains(id))
        .collect()
}

pub(super) fn admit<'a>(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    turns: &[Turn<'a>],
    groups: &mut Vec<ConversationTurns<'a>>,
    numbers: &[usize],
    space: Space,
    required: &Selection,
) -> Option<Displacement> {
    let topics = index.calculation_topics.as_ref()?;
    if topics.len() < 3
        || turns.len() > 1024
        || index.cost_topics.is_some()
        || index.dates.has_period()
        || !index.distractions.is_empty()
        || refers_to_reply(&pool.input.query)
    {
        return None;
    }
    let shown = groups
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| *t)
        .collect::<Vec<_>>();
    if shown.len() >= turns.len() {
        return None;
    }
    let visible: HashSet<_> = shown.iter().map(|t| t.position).collect();
    let covered: HashSet<_> = shown
        .iter()
        .flat_map(|t| &t.signals.hits)
        .copied()
        .collect();
    if topics.difference(&covered).take(2).count() < 2 {
        return None;
    }
    let head = pool.ranked_count.min(pool.input.top_n.saturating_mul(2));
    let mut candidates = turns
        .iter()
        .filter(|t| {
            t.rank < head
                && t.signals.hits.len() >= 3
                && !visible.contains(&t.position)
                && t.signals.event
                && own(t)
                && !mentions_price(t.quote)
        })
        .filter_map(|t| {
            let hits = terms(t, index, topics);
            let gain = hits.difference(&covered).count();
            (gain >= 2 && !hits.is_disjoint(&covered)).then_some((gain, hits, t))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return None;
    }
    // The source ordinal includes both partition and generation, and
    // the conversation revision. A repeated token in a different account,
    // another source or a previous revision cannot supply the link.
    let anchors = shown
        .iter()
        .filter(|t| !t.signals.hits.is_empty() && own(t))
        .map(|t| (t.source, terms(t, index, topics)))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    let (gain, _, extra) = candidates.into_iter().find(|(_, hits, t)| {
        anchors
            .iter()
            .any(|(source, known)| *source == t.source && !known.is_disjoint(hits))
    })?;
    let key = source_key(extra.doc);
    let mut keep = required.visible.clone();
    let mut released = HashSet::new();
    for t in &shown {
        let src = source_key(t.doc);
        if t.position == turns[0].position
            || required.contains(t.position)
            || key.generation != src.generation
            || key.partition != src.partition
            || !own(t)
            || !inquiry(t)
        {
            keep.push(t.position);
        } else {
            released.extend(t.signals.hits.iter().copied());
        }
    }
    // Even counting every matching word in displaced questions, the number
    // of distinct terms must grow.
    if released.len() >= gain || keep.len() >= shown.len() {
        return None;
    }
    let protected = Selection::from_positions(keep);
    let mut change =
        promotions::complete(groups, turns, space, numbers, &protected, &[extra.position])?;
    change.additions_only = true;
    Some(change)
}
