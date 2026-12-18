//! Matching fragments can refer to an event named differently in the
//! first message. Fetch at most one opening per corroborated conversation.

use memstation_domain::{DomainResult, MemoryDocument, SearchInput};

use super::{MAX_RANKED_POOL, MemoryEngine, SourceKey, conversation_companion_factor, source_key};
use crate::conversation::segment_id;
use crate::memory::salience::{Report, activity_statements, states_context, states_price};
use crate::memory::user_turns::{can_quote, segment_index, verified_spans};

/// At most one verified position per fragment, counted once across overlap.
/// Two early hits beat one corroborated early hit. A later conversation
/// needs a third position and can only use the remaining quota.
#[derive(Default)]
struct FragmentSupport {
    positions: [i32; 3],
    count: usize,
    leading: usize,
}

impl FragmentSupport {
    fn observe(&mut self, sequence: i32, leading: bool) {
        if self.count < self.positions.len() && !self.positions[..self.count].contains(&sequence) {
            self.positions[self.count] = sequence;
            self.count += 1;
            self.leading += usize::from(leading);
        }
    }

    fn strength(&self) -> u8 {
        match (self.leading, self.count) {
            (2.., _) => 3,
            (1, 2..) => 2,
            (0, 3) => 1,
            _ => 0,
        }
    }
}

struct Anchor<'a> {
    source: SourceKey<'a>,
    score: f64,
    support: FragmentSupport,
    top_segment: Option<i32>,
    overlap: bool,
}

fn anchors<'a>(input: &SearchInput, ranked: &'a [MemoryDocument]) -> Vec<Anchor<'a>> {
    let mut anchors: Vec<Anchor<'_>> = Vec::new();
    let head = input.top_n.saturating_mul(2);
    let limit = head.saturating_mul(2);
    for (rank, doc) in ranked.iter().take(limit).enumerate() {
        if !can_quote(input, doc) {
            continue;
        }
        let Some(index) = segment_index(doc).filter(|&i| i > 0) else {
            continue;
        };
        let Some(first) = verified_spans(doc).into_iter().next() else {
            continue;
        };
        let source = source_key(doc);
        if let Some(anchor) = anchors.iter_mut().find(|a| a.source == source) {
            anchor.overlap |= rank < head
                && anchor.top_segment.is_some_and(|i| i.abs_diff(index) == 1)
                && anchor.support.positions[0] == first.sequence;
            anchor.support.observe(first.sequence, rank < head);
        } else {
            let mut support = FragmentSupport::default();
            support.observe(first.sequence, rank < head);
            anchors.push(Anchor {
                source,
                score: doc.effective_score * conversation_companion_factor(&doc.memory_type),
                support,
                top_segment: (rank < input.top_n).then_some(index),
                overlap: false,
            });
        }
    }
    anchors.retain(|a| {
        if ranked.iter().any(|d| {
            d.conversation_id == a.source.conversation
                && (source_key(d) != a.source
                    || d.metadata.get("segment_index").and_then(|v| v.as_i64()) == Some(0))
        }) {
            return false;
        }
        // Adjacent fragments can repeat a single top hit. Consult only the
        // already ranked tail for an independent position. These sources
        // retain zero priority and can never displace a confirmed source.
        a.support.strength() > 0
            || a.overlap
                && ranked.iter().skip(limit).any(|d| {
                    source_key(d) == a.source
                        && can_quote(input, d)
                        && segment_index(d).is_some_and(|i| i > 0)
                        && verified_spans(d)
                            .first()
                            .is_some_and(|s| s.sequence != a.support.positions[0])
                })
    });
    // Strongly corroborated requests retain their original rank and quota.
    anchors.sort_by_key(|a| std::cmp::Reverse(a.support.strength()));
    anchors
}

impl MemoryEngine {
    pub(in crate::memory) async fn add_openings(
        &self,
        input: &SearchInput,
        ranked: &mut Vec<MemoryDocument>,
    ) -> DomainResult<()> {
        let limit = input
            .top_n
            .min(MAX_RANKED_POOL.saturating_sub(ranked.len()));
        if limit == 0 {
            return Ok(());
        }
        let mut anchors = anchors(input, ranked);
        anchors.truncate(limit);
        let Some(first) = anchors.first() else {
            return Ok(());
        };
        let generation = first.source.generation;
        if anchors.iter().any(|a| a.source.generation != generation) {
            return Ok(());
        }
        let ids: Vec<_> = anchors
            .iter()
            .map(|a| {
                format!(
                    "node:segment:{}",
                    segment_id(generation, a.source.conversation, 0)
                )
            })
            .collect();
        let mut docs = self
            .repo
            .list_documents_by_node_ids(&input.user_id, generation, &ids)
            .await?;
        let mut extra = Vec::new();
        // A current possession can answer an inventory question. By
        // itself it does not describe an additional purchase or activity.
        let include_states = !crate::memory::aggregate::is_calculation(&input.query);
        for (anchor, id) in anchors.into_iter().zip(ids) {
            let Some(i) = docs.iter().position(|d| d.node_id == id) else {
                continue;
            };
            let mut doc = docs.swap_remove(i);
            doc.effective_score = anchor.score;
            if source_key(&doc) != anchor.source
                || segment_index(&doc) != Some(0)
                || !can_quote(input, &doc)
                || !verified_spans(&doc).iter().any(|span| {
                    let text = &doc.content[span.start..span.end];
                    matches!(Report::parse(text, false), Report::Detailed { .. })
                        || states_price(text)
                        || activity_statements(text).next().is_some()
                        || (include_states && states_context(text))
                })
            {
                continue;
            }
            doc.metadata
                .insert("conversation_expanded".into(), true.into());
            extra.push(doc);
        }
        ranked.extend(extra);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memstation_domain::MemoryType;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn fragment(source: &str, seq: i32) -> MemoryDocument {
        let id = segment_id("current", source, seq);
        let text = format!("user: past visit {seq}");
        let mut doc = MemoryDocument {
            node_id: format!("node:segment:{id}"),
            id,
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            generation_id: "current".into(),
            memory_type: MemoryType::Segment,
            status: "active".into(),
            effective_score: 1.0,
            conversation_id: source.into(),
            ..Default::default()
        };
        for (key, value) in [
            ("segment_index", json!(seq)),
            ("source_conversation_revision", json!(2)),
            ("start_sequence", json!(seq)),
            ("end_sequence", json!(seq)),
            (
                "user_turn_spans",
                json!([{"sequence":seq,"start":0,"end":text.len()}]),
            ),
            ("content_hash", json!(hex::encode(Sha256::digest(&text)))),
        ] {
            doc.metadata.insert(key.into(), value);
        }
        doc.content = text;
        doc
    }

    #[test]
    fn overlapping_top_hits_need_a_different_position_under_the_same_revision() {
        let input = SearchInput {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            generation_id: "current".into(),
            include_segments: true,
            top_n: 1,
            ..Default::default()
        };
        let mut overlap = fragment("a", 5);
        overlap.id = segment_id("current", "a", 6);
        overlap.node_id = format!("node:segment:{}", overlap.id);
        overlap.metadata.insert("segment_index".into(), json!(6));
        let mut docs = [
            fragment("a", 5),
            overlap,
            fragment("b", 2),
            fragment("b", 2),
            fragment("a", 3),
        ];
        assert!(anchors(&input, &docs[..4]).is_empty());
        assert_eq!(anchors(&input, &docs).len(), 1);
        docs[4]
            .metadata
            .insert("source_conversation_revision".into(), json!(3));
        assert!(anchors(&input, &docs).is_empty());
        docs[4] = fragment("a", 5);
        assert!(anchors(&input, &docs).is_empty());
        docs[4] = fragment("a", 3);
        docs[1] = docs[0].clone();
        assert!(anchors(&input, &docs).is_empty());
        docs[1] = fragment("b", 2);
        assert!(anchors(&input, &docs).is_empty());
    }

    #[test]
    fn three_distinct_later_fragments_may_only_use_the_remaining_quota() {
        let input = SearchInput {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            generation_id: "current".into(),
            include_segments: true,
            top_n: 2,
            ..Default::default()
        };
        let mut docs = [
            fragment("a", 1),
            fragment("b", 1),
            fragment("b", 3),
            fragment("b", 3),
            fragment("c", 1),
            fragment("c", 3),
            fragment("c", 3),
            fragment("c", 5),
            fragment("a", 3),
        ];
        assert_eq!(anchors(&input, &docs[..7]).len(), 1);
        let sources = |rows: &[MemoryDocument]| {
            anchors(&input, rows)
                .iter()
                .map(|a| a.source.conversation.to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(sources(&docs), ["b", "c"]);
        docs[6] = fragment("a", 3);
        assert_eq!(sources(&docs), ["b", "a", "c"]);
        docs[7].metadata.remove("content_hash");
        assert_eq!(sources(&docs), ["b", "a"]);
    }

    #[test]
    fn later_corroboration_cannot_seed_or_displace_a_stronger_opening() {
        let input = SearchInput {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            generation_id: "current".into(),
            include_segments: true,
            top_n: 2,
            ..Default::default()
        };
        let mut docs = [
            fragment("a", 1),
            fragment("b", 1),
            fragment("b", 3),
            fragment("a", 1),
            fragment("c", 1),
            fragment("c", 3),
            fragment("a", 3),
        ];
        assert_eq!(anchors(&input, &docs[..6]).len(), 1);
        let sources = anchors(&input, &docs)
            .iter()
            .map(|a| a.source.conversation)
            .collect::<Vec<_>>();
        assert_eq!(sources, ["b", "a"]);
        docs[6]
            .metadata
            .insert("source_conversation_revision".into(), json!(1));
        assert_eq!(anchors(&input, &docs).len(), 1);
    }
}
