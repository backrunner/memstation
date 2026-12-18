//! Keep a recommendation's context and the user's response together.
//! A verified intervening assistant message is evidence of adjacency only.

use std::collections::{HashMap, HashSet};

use memstation_domain::MemoryDocument;
use memstation_store::lexical::extract_query_terms;

use super::{
    ConversationTurns, ExcerptPool, Index, Turn, can_quote, segment_index, source_key,
    verified_reply_spans, verified_spans,
};
use crate::memory::salience::{assertions, states_choice};
use crate::memory::timeline::shared_boundary;

/// Count literal matches in one assertion. Two unrelated clauses cannot
/// jointly support a topic.
pub(in crate::memory) fn topic_support(text: &str, matches: impl Fn(&str) -> bool) -> usize {
    assertions(text)
        .map(|clause| {
            extract_query_terms(clause)
                .iter()
                .filter(|word| matches(word))
                .count()
        })
        .max()
        .unwrap_or_default()
}

// A Worker can split three consecutive messages into up to four
// overlapping records. Every repeated position must agree, even if a
// different copy won retrieval. Never infer the role from the body.
pub(in crate::memory) fn verifies_exchange(docs: &[&MemoryDocument], last: i32) -> bool {
    if last < 3 || docs.len() > 4 {
        return false;
    }
    let mut seen = [None; 3];
    for (i, &doc) in docs.iter().enumerate() {
        if doc.metadata.contains_key("message_speakers")
            || doc.generation_id.trim().is_empty()
            || source_key(doc).revision.is_none_or(|r| r <= 0)
            || (i > 0 && shared_boundary(docs[i - 1], doc).is_none())
        {
            return false;
        }
        let Some((first, end)) = doc
            .metadata
            .get("start_sequence")
            .and_then(|v| v.as_i64())
            .zip(doc.metadata.get("end_sequence").and_then(|v| v.as_i64()))
        else {
            return false;
        };
        let users = verified_spans(doc);
        let replies = verified_reply_spans(doc);
        let mut previous = None;
        for (j, value) in seen.iter_mut().enumerate() {
            let seq = last - 2 + j as i32;
            if !(first..=end).contains(&i64::from(seq)) {
                continue;
            }
            let (spans, other) = if j == 1 {
                (&replies, &users)
            } else {
                (&users, &replies)
            };
            if other.iter().any(|s| s.sequence == seq) {
                return false;
            }
            let Some(pos) = spans.iter().find(|s| s.sequence == seq) else {
                return false;
            };
            let body = &doc.content[pos.start..pos.end];
            if previous.is_some_and(|next| next != pos.start)
                || value.replace(body).is_some_and(|old| old != body)
            {
                return false;
            }
            previous = Some(pos.end + 1);
        }
        if previous.is_none() {
            return false;
        }
    }
    seen.iter().all(Option::is_some)
}

// A clarification can separate the context from the user's choice. The
// middle message proves adjacency but cannot express the user's preference.
pub(super) fn positions(
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
    primary: &[MemoryDocument],
    turns: &[Turn<'_>],
    groups: &[ConversationTurns<'_>],
    topics: &HashSet<usize>,
) -> Option<Vec<usize>> {
    if topics.len() < 2 {
        return None;
    }
    let overlap = |text: &str| {
        topic_support(text, |word| {
            index.terms.get(word).is_some_and(|id| topics.contains(id))
        })
    };
    // Reject ambiguous views of the same message or segment.
    let mut presented = HashMap::new();
    for rank in pool.visible_ranks(primary) {
        let doc = &pool.candidates[rank];
        let Some(&source) = index.sources.get(&source_key(doc)) else {
            continue;
        };
        for span in verified_spans(doc) {
            let coverage = overlap(&doc.content[span.start + "user: ".len()..span.end]);
            if coverage >= 2 {
                presented
                    .entry((source, span.sequence))
                    .or_insert_with(Vec::new)
                    .push((rank, coverage));
            }
        }
    }
    let mut order = HashMap::new();
    for (rank, doc) in pool.candidates.iter().enumerate() {
        if can_quote(pool.input, doc)
            && let Some(n) = doc.metadata.get("segment_index").and_then(|x| x.as_i64())
            && let Some(&source) = index.sources.get(&source_key(doc))
        {
            order
                .entry((source, n))
                .and_modify(|p| *p = None)
                .or_insert(Some(rank));
        }
    }
    let by_sequence: HashMap<_, _> = turns.iter().map(|t| ((t.source, t.sequence), t)).collect();
    let selected = groups
        .iter()
        .flat_map(|g| &g.turns)
        .map(|(t, _)| t.position)
        .collect::<HashSet<_>>();
    turns
        .iter()
        .filter_map(|detail| {
            if detail.sequence < 3 {
                return None;
            }
            let text = detail.quote.strip_prefix("user: ")?;
            if !states_choice(text) {
                return None;
            }
            let key = (detail.source, detail.sequence - 2);
            let (start, coverage, prior) = if let Some(entries) = presented.get(&key) {
                // Both primary records can show the same user turn. Only
                // an intact Worker overlap identifies one repeated position.
                let (rank, n) = match entries.as_slice() {
                    [one] => *one,
                    [(a, n), (b, m)] if n == m => {
                        let (left, right) = (&pool.candidates[*a], &pool.candidates[*b]);
                        if shared_boundary(left, right).is_some() {
                            (*a, *n)
                        } else {
                            shared_boundary(right, left)?;
                            (*b, *m)
                        }
                    }
                    _ => return None,
                };
                (rank, n, None)
            } else {
                let before = *by_sequence.get(&key)?;
                if before.rank != detail.rank && !selected.contains(&before.position) {
                    return None;
                }
                let coverage = overlap(before.quote.strip_prefix("user: ")?);
                if coverage < 2 {
                    return None;
                }
                (before.rank, coverage, Some(before))
            };
            if start == detail.rank {
                if !verifies_exchange(&[detail.doc], detail.sequence) {
                    return None;
                }
            } else {
                let first = pool.candidates[start]
                    .metadata
                    .get("segment_index")?
                    .as_i64()?;
                let last = detail.doc.metadata.get("segment_index")?.as_i64()?;
                if first < 0 || last <= first || last - first > 3 {
                    return None;
                }
                let path = (first..=last)
                    .map(|n| {
                        let rank = (*order.get(&(detail.source, n))?)?;
                        pool.candidates.get(rank)
                    })
                    .collect::<Option<Vec<_>>>()?;
                if (prior.is_some() && path.iter().any(|doc| segment_index(doc).is_none()))
                    || !verifies_exchange(&path, detail.sequence)
                {
                    return None;
                }
            }
            Some((
                coverage,
                prior.unwrap_or(detail),
                prior.map(|t| t.position),
                detail.position,
            ))
        })
        .max_by(|(a, p, ..), (b, q, ..)| {
            a.cmp(b)
                .then_with(|| p.priority.total_cmp(&q.priority))
                .then_with(|| q.rank.cmp(&p.rank))
        })
        .map(|(_, _, before, detail)| before.into_iter().chain([detail]).collect())
}
