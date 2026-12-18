//! A repeated transcript can contain the same assistant response twice.
//! Preserve the separate user timelines even when the wording is identical.
use super::{
    ExcerptPool, Index, MemoryDocument, Selection, can_quote, coverage, message_time, replies,
    source_key, verified_reply_spans, verified_spans,
};
use crate::memory::{
    admission::refers_to_reply,
    aggregate::{is_calculation, needs_quantity_evidence},
    salience::{activity_statements, mentions_price},
};
use chrono::{DateTime, NaiveDate};
use memstation_store::lexical::extract_query_terms;
use std::collections::HashSet;

pub(super) fn trusted(d: &MemoryDocument) -> bool {
    let scope = source_key(d);
    d.revision > 0
        && !scope.generation.trim().is_empty()
        && scope.revision.is_some_and(|r| r > 0)
        && !d.metadata.contains_key("message_speakers")
}

// A missing message map is ordinary for a session with one recorded
// start. Never substitute an import timestamp for a malformed source time.
pub(super) fn dated(d: &MemoryDocument, seq: i32, day: NaiveDate) -> bool {
    let time = if d.metadata.contains_key("message_times") {
        message_time(d, seq)
    } else {
        d.metadata
            .get("session_started_at")
            .and_then(|value| value.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
    };
    time.is_some_and(|t| t.timestamp() != 0 && t.date_naive() <= day)
}

// Equal text alone cannot establish equal roles. Require the full verified
// byte ranges in both sources, including the assistant's own boundaries.
fn same_transcript(left: &MemoryDocument, right: &MemoryDocument, day: NaiveDate) -> bool {
    let a = source_key(left);
    let b = source_key(right);
    if a.conversation == b.conversation
        || a.generation != b.generation
        || a.partition != b.partition
        || left.content != right.content
        || !trusted(left)
        || !trusted(right)
    {
        return false;
    }
    let users = verified_spans(right);
    let answers = verified_reply_spans(right);
    answers.len() == 1
        && replies::alternating(right, &users, &answers)
        && users == verified_spans(left)
        && answers == verified_reply_spans(left)
        && users
            .iter()
            .chain(&answers)
            .all(|span| dated(left, span.sequence, day) && dated(right, span.sequence, day))
        && answers.iter().all(|span| {
            let text = &right.content[span.start..span.end];
            !coverage::qualified(text) && !mentions_price(text)
        })
}

fn subjects<'a>(index: &'a Index<'_>, body: &'a str) -> impl Iterator<Item = HashSet<usize>> + 'a {
    activity_statements(body).map(|part| {
        extract_query_terms(part)
            .into_iter()
            .filter(|s| replies::content_term(s))
            .filter_map(|s| index.terms.get(&s).copied())
            .collect()
    })
}

impl ExcerptPool<'_> {
    pub(in crate::memory) fn repeated_response(
        &self,
        records: &[MemoryDocument],
        shown: &Selection,
    ) -> Option<(usize, usize, Selection)> {
        let query = &self.input.query;
        if !shown.visible.is_empty()
            || !shown.withheld.is_empty()
            || records.len() < 2
            || self.ranked_count <= records.len()
            || !self.input.include_segments
            || !needs_quantity_evidence(query)
            || is_calculation(query)
            || refers_to_reply(query)
        {
            return None;
        }
        let omit = (1..records.len()).rev().find(|&i| {
            let doc = &records[i];
            can_quote(self.input, doc)
                && records[..i].iter().any(|other| {
                    can_quote(self.input, other) && same_transcript(other, doc, self.question_date)
                })
        })?;
        let scope = source_key(&records[omit]);
        let head = self.visible_ranks(records);
        let rank = self
            .candidates
            .iter()
            .position(|doc| doc.node_id == records[omit].node_id)?;
        if !head.contains(&rank)
            || !head.iter().any(|&i| {
                i < rank && same_transcript(&self.candidates[i], &records[omit], self.question_date)
            })
        {
            return None;
        }
        let index = self.index.get_or_init(|| Index::new(self));
        let mut keep = Vec::new();
        let mut represented = Vec::new();
        let mut observed = HashSet::new();
        for (i, q) in index
            .quotes
            .iter()
            .enumerate()
            .filter(|(_, q)| head.contains(&q.rank))
        {
            observed.insert((q.source, q.sequence));
            if q.rank == rank {
                keep.push(i);
            }
            represented.extend(subjects(index, &q.text["user: ".len()..]));
        }
        if keep.is_empty() {
            return None;
        }
        let limit = self.ranked_count.min(self.input.top_n.saturating_mul(2));
        let mut best = None;
        let mut strength = 1;
        for (i, q) in index
            .quotes
            .iter()
            .enumerate()
            .take_while(|(_, q)| q.rank < limit)
        {
            let key = source_key(q.doc);
            if observed.contains(&(q.source, q.sequence))
                || key.generation != scope.generation
                || key.partition != scope.partition
                || !trusted(q.doc)
                || !dated(q.doc, q.sequence, self.question_date)
                || mentions_price(q.text)
            {
                continue;
            }
            for terms in subjects(index, &q.text["user: ".len()..]) {
                if terms.len() > strength && !represented.iter().any(|seen| terms.is_subset(seen)) {
                    strength = terms.len();
                    best = Some(i);
                }
            }
        }
        keep.push(best?);
        Some((omit, rank, Selection::from_positions(keep)))
    }
}
