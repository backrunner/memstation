//! Recover a complete verified question and reply without replacing user messages.

use std::collections::{HashMap, HashSet};

use memstation_domain::MemoryDocument;
use memstation_store::lexical::{extract_query_terms, tokenize_weighted};

use super::{
    ExcerptPool, Index, MAX_SUPPLEMENT_BYTES, Quote, Selection, source_key, verified_reply_spans,
    verified_spans,
};
use crate::conversation::MessageSpan;
use crate::memory::timeline::message_time;

pub(in crate::memory) enum Completion {
    Whole,
    Excerpt(Selection),
}

/// A longer record must actually consist of alternating, contiguous
/// messages. A string resembling a role tag supplies no boundary.
pub(super) fn alternating(
    doc: &MemoryDocument,
    users: &[MessageSpan],
    replies: &[MessageSpan],
) -> bool {
    if users.len() < replies.len() || users.len() > replies.len() + 1 {
        return false;
    }
    let mut cursor = 0;
    let mut seq = doc.metadata.get("start_sequence").and_then(|n| n.as_i64());
    for i in 0..users.len() + replies.len() {
        let part = if i % 2 == 0 {
            &users[i / 2]
        } else {
            &replies[i / 2]
        };
        if part.start != cursor || seq != Some(i64::from(part.sequence)) {
            return false;
        }
        cursor = part.end + 1;
        seq = Some(i64::from(part.sequence) + 1);
    }
    cursor == doc.content.len() + 1
}

fn same_clock(doc: &MemoryDocument, first: i32, second: i32) -> bool {
    let Some(raw) = doc.metadata.get("message_times") else {
        return true;
    };
    let Some(times) = raw.as_object() else {
        return false;
    };
    match (
        times.get(&first.to_string()),
        times.get(&second.to_string()),
    ) {
        (None, None) => true,
        (Some(l), Some(r)) => l == r && message_time(doc, first).is_some(),
        _ => false,
    }
}

// A two-character shingle that straddles a possessive particle is
// not an independent attribute of the item. Keep ordinary short names.
pub(super) fn content_term(word: &str) -> bool {
    let mut chars = word.chars();
    let (Some(a), Some(b)) = (chars.next(), chars.next()) else {
        return false;
    };
    chars.next().is_some() || (a != '的' && b != '的')
}

impl ExcerptPool<'_> {
    pub(in crate::memory) fn completion(
        &self,
        selected: &Selection,
        doc: &MemoryDocument,
        limit: usize,
    ) -> Option<Completion> {
        let index = self.index.get()?;
        let q = index.quotes.first()?;
        if q.rank != 0
            || !selected.contains(0)
            || doc.generation_id.trim().is_empty()
            || source_key(doc).revision.is_none_or(|r| r <= 0)
            || doc.metadata.contains_key("message_speakers")
            || !self.visible_ranks(std::slice::from_ref(doc)).contains(&0)
            || !doc.content.starts_with(q.text)
        {
            return None;
        }
        let replies = verified_reply_spans(doc);
        let answer = replies.first()?;
        if q.sequence.checked_add(1) != Some(answer.sequence) || answer.start != q.text.len() + 1 {
            return None;
        }
        let users = verified_spans(doc);
        if !alternating(doc, &users, &replies) || (0..users.len()).any(|i| !selected.contains(i)) {
            return None;
        }
        let hits = &q.signals.get()?.hits;
        let text = &doc.content[answer.start + "assistant: ".len()..answer.end];
        if !self.reply_complements(index, q, hits, text) && !self.addressed_note(index, q, text) {
            return None;
        }
        if replies.len() == 1 {
            return Some(Completion::Whole);
        }
        if !same_clock(doc, q.sequence, answer.sequence)
            || crate::memory::evidence::estimate_evidence_tokens(&doc.content[..answer.end]) > limit
        {
            return None;
        }
        let mut keep = selected.clone();
        keep.reply = Some(answer.clone());
        Some(Completion::Excerpt(keep))
    }

    fn reply_complements(
        &self,
        index: &Index<'_>,
        q: &Quote<'_>,
        hits: &[usize],
        text: &str,
    ) -> bool {
        let mut novel: HashSet<usize> = tokenize_weighted(text)
            .into_iter()
            .filter(|(word, _)| content_term(word.as_str()))
            .filter_map(|(word, _)| index.terms.get(&word).copied())
            .filter(|id| !hits.contains(id))
            .collect();
        if novel.is_empty() {
            return false;
        }
        self.discount_common_terms(index, q.source, &mut novel);
        if novel.is_empty() {
            return false;
        }
        // Ignore overlap in another question or introductory sentence.
        self.input
            .query
            .split(['.', '?', '!', '。', '？', '！', '\n'])
            .any(|sentence| {
                let terms = extract_query_terms(sentence);
                let mut anchors = 0;
                let mut supported = false;
                for word in terms {
                    if !content_term(word.as_str()) {
                        continue;
                    }
                    if let Some(id) = index.terms.get(&word) {
                        anchors += usize::from(hits.contains(id));
                        supported |= novel.contains(id);
                    }
                }
                anchors >= 2 && supported
            })
    }

    // A note may repeat a subject without resolving it. Look for a phrase
    // shared by that note, one actual reply sentence with additional content,
    // and the same question that names the opening subject.
    fn addressed_note(&self, index: &Index<'_>, q: &Quote<'_>, answer: &str) -> bool {
        const END: [char; 7] = ['.', '!', '?', '。', '！', '？', '\n'];
        let Some((first, rest)) = q
            .text
            .strip_prefix("user: ")
            .and_then(|s| s.split_once(END))
        else {
            return false;
        };
        if rest.trim().is_empty()
            || self.input.query.len() + q.text.len() + answer.len() > MAX_SUPPLEMENT_BYTES
        {
            return false;
        }
        let words = |s: &str| {
            tokenize_weighted(s)
                .into_iter()
                .filter_map(|(word, weight)| (weight >= 1.0 && content_term(&word)).then_some(word))
                .collect::<Vec<_>>()
        };
        let opening = words(first).into_iter().collect::<HashSet<_>>();
        let pair = |w: &[String]| {
            let a = *index.terms.get(&w[0])?;
            let b = *index.terms.get(&w[1])?;
            (a != b).then_some((a, b))
        };
        let mut requested = HashSet::new();
        for sentence in self.input.query.split(END) {
            let terms = words(sentence);
            let anchors = terms
                .iter()
                .filter(|word| opening.contains(*word))
                .collect::<HashSet<_>>();
            if anchors.len() >= 2 {
                requested.extend(
                    terms
                        .windows(2)
                        .filter(|w| !opening.contains(&w[0]) && !opening.contains(&w[1]))
                        .filter_map(pair),
                );
            }
        }
        if requested.is_empty() {
            return false;
        }
        let mut known = opening;
        let mut repeated = HashSet::new();
        for part in rest.split(END) {
            let terms = words(part);
            repeated.extend(
                terms
                    .windows(2)
                    .filter_map(pair)
                    .filter(|p| requested.contains(p)),
            );
            known.extend(terms);
        }
        if repeated.is_empty() {
            return false;
        }
        let mut allowed = repeated
            .iter()
            .flat_map(|&(a, b)| [a, b])
            .collect::<HashSet<_>>();
        self.discount_common_terms(index, q.source, &mut allowed);
        answer.split(END).any(|part| {
            let terms = words(part);
            terms
                .iter()
                .any(|word| !known.contains(word) && !index.terms.contains_key(word))
                && terms.windows(2).filter_map(pair).any(|(a, b)| {
                    allowed.contains(&a) && allowed.contains(&b) && repeated.contains(&(a, b))
                })
        })
    }

    fn discount_common_terms(&self, index: &Index<'_>, source: usize, novel: &mut HashSet<usize>) {
        // One vote per other conversation in the authorized head. A
        // repeated footer or stock reply is weak evidence of relevance.
        let mut sources = HashSet::new();
        let mut frequency = HashMap::new();
        for other in &index.quotes {
            if other.rank >= self.ranked_count.min(self.input.top_n).min(8) {
                break;
            }
            if other.source == source
                || other.doc.content.len() > MAX_SUPPLEMENT_BYTES
                || !sources.insert(other.source)
            {
                continue;
            }
            for word in extract_query_terms(&other.doc.content) {
                if let Some(id) = index.terms.get(&word)
                    && novel.contains(id)
                {
                    *frequency.entry(*id).or_insert(0_usize) += 1;
                }
            }
        }
        novel.retain(|id| {
            let peers = frequency.get(id).copied().unwrap_or_default();
            peers < 2 || peers * 2 < sources.len()
        });
    }
}
