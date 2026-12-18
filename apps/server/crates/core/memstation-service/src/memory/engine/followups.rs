//! Resolve one verified continuation for an advisory request. Do not
//! change the ranked search result or use any text as a retrieval key.

use std::collections::HashSet;

use memstation_domain::{DomainResult, MemoryDocument, SearchInput};
use memstation_store::lexical::extract_query_terms;
use serde::Deserialize;

use super::{MAX_RANKED_POOL, MemoryEngine, conversation_companion_factor, source_key};
use crate::conversation::{SegmentOverlap, segment_id};
use crate::memory::salience::{advice_subject, states_choice};
use crate::memory::user_turns::choices::{topic_support, verifies_exchange};
use crate::memory::user_turns::{can_quote, segment_index, verified_reply_spans, verified_spans};

fn pending(doc: &MemoryDocument, topics: &HashSet<String>) -> Option<(usize, i32, i32)> {
    let index = segment_index(doc)?;
    if index < 0 || doc.metadata.contains_key("message_speakers") {
        return None;
    }
    let edge = SegmentOverlap::deserialize(doc.metadata.get("overlap_suffix")?).ok()?;
    let replies = verified_reply_spans(doc);
    let reply = replies.last()?;
    if edge.first != reply.sequence
        || edge.last != reply.sequence
        || edge.next != reply.sequence.checked_add(1)?
        || reply.end != doc.content.len()
        || edge.bytes != reply.end - reply.start
    {
        return None;
    }
    let asks = verified_spans(doc);
    let prior = asks.last()?;
    if prior.sequence.checked_add(1)? != reply.sequence || prior.end + 1 != reply.start {
        return None;
    }
    let text = &doc.content[prior.start + "user: ".len()..prior.end];
    let support = topic_support(text, |word| topics.contains(word));
    (support >= 2).then_some((support, index.checked_add(1)?, edge.next))
}

impl MemoryEngine {
    pub(in crate::memory) async fn add_choice(
        &self,
        input: &SearchInput,
        ranked: &mut Vec<MemoryDocument>,
    ) -> DomainResult<()> {
        if !input.include_segments
            || ranked.len() >= self.relation_recall_config().max_nodes.min(MAX_RANKED_POOL)
        {
            return Ok(());
        }
        let Some(subject) = advice_subject(&input.query) else {
            return Ok(());
        };
        let topics: HashSet<_> = extract_query_terms(&subject).into_iter().collect();
        if topics.len() < 2 {
            return Ok(());
        }
        let mut anchors = ranked
            .iter()
            .take(input.top_n.saturating_mul(4))
            .filter(|d| can_quote(input, d))
            .filter_map(|d| {
                pending(d, &topics).map(|(strength, index, seq)| (strength, index, seq, d))
            })
            .collect::<Vec<_>>();
        anchors.sort_by_key(|row| std::cmp::Reverse(row.0));
        let Some(&(best, index, seq, anchor)) = anchors.first() else {
            return Ok(());
        };
        if anchors.get(1).is_some_and(|row| row.0 == best) {
            return Ok(());
        }
        let source = source_key(anchor);
        let id = format!(
            "node:segment:{}",
            segment_id(source.generation, source.conversation, index)
        );
        if ranked.iter().any(|d| {
            d.node_id == id
                || (d.conversation_id == source.conversation
                    && (source_key(d) != source || segment_index(d) == Some(index)))
        }) {
            return Ok(());
        }

        let records = self
            .repo
            .list_documents_by_node_ids(
                &input.user_id,
                source.generation,
                std::slice::from_ref(&id),
            )
            .await?;
        let Ok([mut doc]) = <[_; 1]>::try_from(records) else {
            return Ok(());
        };
        doc.effective_score =
            anchor.effective_score * conversation_companion_factor(&anchor.memory_type);
        if doc.node_id != id
            || segment_index(&doc) != Some(index)
            || source_key(&doc) != source
            || !can_quote(input, &doc)
            || !verifies_exchange(&[anchor, &doc], seq)
        {
            return Ok(());
        }
        let positions = verified_spans(&doc);
        let [choice] = positions.as_slice() else {
            return Ok(());
        };
        if choice.sequence != seq || choice.end != doc.content.len() {
            return Ok(());
        }
        let text = &doc.content[choice.start + "user: ".len()..choice.end];
        if states_choice(text) {
            doc.metadata
                .insert("conversation_expanded".into(), true.into());
            ranked.push(doc);
        }
        Ok(())
    }
}
