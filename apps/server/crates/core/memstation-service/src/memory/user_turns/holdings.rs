//! Select intact user reports for inventory questions. Counts and
//! co-mentions are evidence for the reader, never an inferred fact.
mod copies;
mod statements;

use super::{
    ConversationTurns, Displacement, ExcerptPool, Index, Quote, Selection, Space, Turn, coverage,
    duplicates, extract_query_terms, promotions, source_key,
};
use crate::memory::{
    admission::refers_to_reply,
    aggregate::inventory,
    salience::{assertions, mentions_price},
};
use regex::Regex;
use statements::{ambiguous, confirms, item, own_statement, report};
use std::{collections::HashSet, sync::LazyLock};

fn eligible(pool: &ExcerptPool<'_>, index: &Index<'_>) -> bool {
    index.quotes.len() <= 1024
        && inventory(&pool.input.query)
        && !refers_to_reply(&pool.input.query)
        && index.distractions.is_empty()
        && index.advice_topics.is_none()
}

fn same_scope(a: &Quote<'_>, b: &Quote<'_>) -> bool {
    let a = source_key(a.doc);
    let b = source_key(b.doc);
    a.generation == b.generation
        && a.partition == b.partition
        && (a.conversation != b.conversation || a.revision == b.revision)
}

// Only match complete quoted spans that the ordinary path can already
// render. Support must come from a different identified position. An
// opening needs an independent account, a late turn can refer back to an
// earlier mention in the same conversation.
fn missing(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    shown: &HashSet<(usize, i32)>,
) -> Vec<(usize, usize)> {
    let mut candidates = vec![];
    let mut seen = HashSet::new();
    let mut mentions = vec![];
    for (i, q) in index
        .quotes
        .iter()
        .enumerate()
        .take_while(|(_, q)| q.rank < pool.ranked_count.min(128))
    {
        if !seen.insert((q.source, q.sequence))
            || !duplicates::trusted(q.doc)
            || !duplicates::dated(q.doc, q.sequence, pool.question_date)
            || mentions_price(q.text)
        {
            continue;
        }
        let text = &q.text["user: ".len()..];
        let topic = report(text, &pool.input.query).and_then(|s| item(s, index));
        if let Some(term) = topic
            && !shown.contains(&(q.source, q.sequence))
        {
            candidates.push((i, term));
        }
        for clause in assertions(text).filter(|s| own_statement(s) && !ambiguous(s)) {
            for term in extract_query_terms(clause)
                .into_iter()
                .filter_map(|t| index.terms.get(&t))
            {
                mentions.push((
                    i,
                    *term,
                    topic == Some(*term) || confirms(clause, index, *term),
                ));
            }
        }
    }
    candidates.retain(|&(i, topic)| {
        let q = &index.quotes[i];
        mentions.iter().any(|&(j, subject, personal)| {
            if i == j || subject != topic {
                return false;
            }
            let s = &index.quotes[j];
            same_scope(q, s)
                && (if s.source != q.source {
                    personal
                } else {
                    q.sequence > 3
                        && s.sequence < q.sequence
                        && (personal || shown.contains(&(s.source, s.sequence)))
                })
        })
    });
    candidates
}

// An observed link is only a reason to show a quote. Never infer that
// different nouns denote the same entity or add counts ourselves.
fn associated(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    turns: &[Turn<'_>],
    shown: &HashSet<(usize, i32)>,
) -> Option<(usize, usize)> {
    static BROAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\bhow many ([a-z]{3,}) ",
            r"(belongings|possessions|objects|goods|items|things|pieces|collectibles|valuables) do (?:i|we)\b",
        ))
        .unwrap()
    });
    static FIRST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|,\s+|^(?:in|among|at|on)\s+[^.!?]{1,56}\s+)(?:i|we)\b").unwrap()
    });
    static CONFLICT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:never|not|no|none|without|except|excluding|example|belong|",
            r"hypothetical|maybe|could|might|would|plan|expect|pending|expecting|ordered)\b|n['’]t\b",
        ))
        .unwrap()
    });
    let query = pool.input.query.to_ascii_lowercase();
    let names = BROAD.captures(&query)?;
    let modifier = &names[1];
    let general = &names[2];
    let topic = *index
        .terms
        .get(&memstation_store::lexical::normalize_english_token(
            modifier,
        ))?;
    let limit = pool.input.top_n.saturating_mul(4).min(pool.ranked_count);
    let verified = |q: &Quote<'_>| {
        q.rank < limit
            && duplicates::trusted(q.doc)
            && duplicates::dated(q.doc, q.sequence, pool.question_date)
            && !mentions_price(q.text)
    };
    // Test only the first eligible phrase in ranking order. Require an
    // independent co-mention AND a visible anchor at a different position.
    let (candidate, head) = turns
        .iter()
        .filter(|t| {
            !shown.contains(&(t.source, t.sequence))
                && t.signals.hits.contains(&topic)
                && verified(&index.quotes[t.position])
        })
        .find_map(|t| {
            let (m, head) = report(&t.quote["user: ".len()..], &query)?.split_once(' ')?;
            if !m.eq_ignore_ascii_case(modifier)
                || head.contains(' ')
                || head.eq_ignore_ascii_case(general)
            {
                return None;
            }
            Some((t, head.to_ascii_lowercase()))
        })?;
    let mut anchor = None;
    let mut link = None;
    for q in index
        .quotes
        .iter()
        .filter(|q| q.source == candidate.source && q.sequence != candidate.sequence && verified(q))
    {
        for part in assertions(&q.text["user: ".len()..])
            .filter(|t| FIRST.is_match(t.trim()) && !ambiguous(t) && !CONFLICT.is_match(t))
        {
            let lower = part.to_ascii_lowercase();
            let words = lower
                .split(|c: char| !c.is_ascii_alphabetic())
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>();
            if shown.contains(&(q.source, q.sequence))
                && words.windows(2).any(|s| s == [modifier, general])
            {
                anchor = Some(q.sequence);
            }
            if words.contains(&general)
                && words
                    .windows(3)
                    .any(|s| matches!(s[0], "my" | "our") && s[1] == modifier && s[2] == head)
            {
                link = Some(q.sequence);
            }
        }
        if link.is_some() && anchor.is_some() && link != anchor {
            return Some((candidate.position, topic));
        }
    }
    None
}

// Only a standalone, off-topic question or teaching request may yield.
// Keep mentions of people, dates, ownership and quantities even when
// lexical overlap is zero.
fn impersonal(t: &Turn<'_>) -> bool {
    static ASK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:do|does|is|are)\s+").unwrap());
    static TEACH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:please )?(?:define|describe|explain|outline|illustrate|demonstrate) ")
            .unwrap()
    });
    static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:i|me|mine|my|we|us|our|ours|you|your|his|her|hers|they|their|he|she|who|",
            r"him|them|theirs|was|were|had|did|when|before|after|next|last|previous|earlier|",
            r"recent|ever|once|only|not|never|monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b",
        ))
        .unwrap()
    });
    static POSSESSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:belong\w*|own\w*|possess\w*|inventory|objects?|items?|things?|goods|",
            r"pieces?|collectibles?|valuables?)\b",
        ))
        .unwrap()
    });
    let s = t.signals;
    let text = t.quote["user: ".len()..].trim();
    let body = text.strip_suffix('?').unwrap_or(text);
    s.hits.is_empty()
        && !s.event
        && !s.constraint
        && !s.inventory_detail
        && matches!(s.report, crate::memory::salience::Report::Absent)
        && s.price_terms.is_none()
        && ((ASK.is_match(text) && text.ends_with('?'))
            || (TEACH.is_match(text)
                && !statements::qualified_context(body)
                && !POSSESSION.is_match(body)))
        && body.chars().all(|c| c.is_alphabetic() || " ,-".contains(c))
        && !DETAIL.is_match(body)
        && !coverage::qualified(text)
        && !mentions_price(text)
}

// Among the newly available positions, restore dated and quantified
// details before optional questions. The earlier excerpts have already
// been reserved, so this cannot reorder or enlarge the search.
pub(super) fn growth_priority(turn: &Turn<'_>) -> u8 {
    let body = &turn.quote["user: ".len()..];
    if turn.signals.inventory_detail
        || turn.signals.price_terms.is_some()
        || mentions_price(body)
        || coverage::qualified(body)
    {
        0
    } else if coverage::inquiry(turn) || impersonal(turn) {
        2
    } else {
        1
    }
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
    if !eligible(pool, index) {
        return None;
    }
    let shown = groups
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| *t)
        .collect::<Vec<_>>();
    if shown.is_empty() || shown.len() == turns.len() {
        return None;
    }
    let used = shown
        .iter()
        .map(|t| (t.source, t.sequence))
        .collect::<HashSet<_>>();
    let mut options = missing(pool, index, &used);
    let present = turns.iter().map(|t| t.position).collect::<HashSet<_>>();
    options.retain(|(i, _)| present.contains(i));
    if options.is_empty() {
        options.push(associated(pool, index, turns, &used)?);
    }
    let &(first, topic) = options.first()?;
    let extra = &index.quotes[first];
    let additions = options
        .iter()
        .filter(|(i, term)| *term == topic && same_scope(extra, &index.quotes[*i]))
        .take(2)
        .map(|&(i, _)| i)
        .collect::<Vec<_>>();
    let mut keep = vec![];
    for t in shown {
        if t.position == turns[0].position
            || required.contains(t.position)
            || !same_scope(&index.quotes[t.position], extra)
            || !coverage::own(&t)
            || !(coverage::inquiry(&t) || impersonal(&t))
            || t.signals.hits.iter().any(|id| *id != topic)
        {
            keep.push(t.position);
        }
    }
    let protected = Selection::from_positions(keep);
    for n in (1..=additions.len()).rev() {
        if let Some(mut result) =
            promotions::complete(groups, turns, space, numbers, &protected, &additions[..n])
        {
            result.additions_only = true;
            return Some(result);
        }
    }
    None
}
