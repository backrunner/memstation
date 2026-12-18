//! Recover space only from verified, repeated replies to ordinary requests.
use super::super::{MemoryDocument, Repack, replies, verified_reply_spans, verified_spans};
use super::{
    ExcerptPool, Index, Selection, coverage, duplicates, eligible, extract_query_terms, inventory,
    mentions_price, missing, same_scope, source_key,
};
use std::collections::HashMap;

// An ordinary, dated question and its complete answer. Do not rely on
// role-like strings embedded in a message to recover boundaries.
fn ordinary<'a>(
    doc: &'a MemoryDocument,
    pool: &ExcerptPool<'_>,
    index: &Index<'_>,
) -> Option<&'a str> {
    let turns = verified_spans(doc);
    let answers = verified_reply_spans(doc);
    let ([user], [answer]) = (turns.as_slice(), answers.as_slice()) else {
        return None;
    };
    if !duplicates::trusted(doc)
        || !replies::alternating(doc, &turns, &answers)
        || !duplicates::dated(doc, user.sequence, pool.question_date)
        || !duplicates::dated(doc, answer.sequence, pool.question_date)
    {
        return None;
    }
    let text = doc.content[user.start..user.end].strip_prefix("user: ")?;
    let hits = extract_query_terms(text)
        .iter()
        .filter(|t| index.terms.contains_key(*t))
        .count();
    let reply = &doc.content[answer.start..answer.end];
    (coverage::request(text, hits) && !coverage::qualified(reply) && !mentions_price(reply))
        .then_some(reply)
}

impl ExcerptPool<'_> {
    pub(in crate::memory) fn inventory_space(
        &self,
        records: &[MemoryDocument],
        shown: &Selection,
    ) -> Option<Vec<Repack>> {
        if records.len() < 4
            || !self.input.include_segments
            || self.ranked_count <= records.len()
            || shown.reply.is_some()
            || !shown.withheld.is_empty()
            || !inventory(&self.input.query)
        {
            return None;
        }
        let index = self.index.get_or_init(|| Index::new(self));
        if !eligible(self, index) {
            return None;
        }
        let head = self.visible_ranks(records);
        let visible = index
            .quotes
            .iter()
            .enumerate()
            .filter(|(i, q)| head.contains(&q.rank) || shown.contains(*i))
            .map(|(_, q)| (q.source, q.sequence))
            .collect();
        let extra = missing(self, index, &visible);
        let &(first, topic) = extra.first()?;
        let target = &index.quotes[first];
        let mut keep = shown.visible.clone();
        let mut seen = HashMap::new();
        let mut copies = vec![];
        for (i, doc) in records.iter().enumerate() {
            let Some((pos, q)) = index
                .quotes
                .iter()
                .enumerate()
                .find(|(_, q)| q.doc.node_id == doc.node_id && head.contains(&q.rank))
            else {
                continue;
            };
            if !same_scope(target, q) {
                continue;
            }
            let Some(reply) = ordinary(q.doc, self, index) else {
                continue;
            };
            let witness = seen.entry(reply).or_insert(q);
            if i >= 3
                && source_key(witness.doc).conversation != source_key(q.doc).conversation
                && same_scope(witness, q)
            {
                copies.push((reply.len(), i, q.rank, pos));
            }
        }
        if copies.is_empty() {
            return None;
        }
        // Prefer the largest savings, then the later record. Each possible
        // omission is a second copy, so none removes a witness.
        copies.sort_unstable_by(|a, b| b.cmp(a));
        keep.extend(
            extra
                .iter()
                .filter(|(i, term)| *term == topic && same_scope(target, &index.quotes[*i]))
                .take(2)
                .map(|&(i, _)| i),
        );
        let mut omit = vec![];
        let mut plans = vec![];
        for (_, slot, rank, pos) in copies.into_iter().take(3) {
            omit.push((slot, rank));
            keep.push(pos);
            let mut required = Selection::from_positions(keep.clone());
            required.displacement.clone_from(&shown.displacement);
            plans.push(Repack {
                omit: omit.clone(),
                required,
            });
        }
        Some(plans)
    }
}
