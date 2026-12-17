//! Additional support for directly retrieved, attributed dialogue turns.
//! An isolated answer can be terse, while the preceding question names the
//! topic. Consult adjacent hits without retrieving or exposing new records.

use std::collections::HashMap;

use memstation_domain::{MemoryDocument, metadata_bool};

use super::reranking::SearchCandidate;
use super::scoring::{ScoreComponents, SearchVariant, combine_direct_signal};
use super::timeline::{SourceKey, source_key};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Position<'a> {
    source: SourceKey<'a>,
    sequence: i64,
}

fn position(doc: &MemoryDocument) -> Option<Position<'_>> {
    if doc.user_id.is_empty()
        || doc.workspace_id.is_empty()
        || doc.generation_id.is_empty()
        || doc.conversation_id.is_empty()
        || !metadata_bool(&doc.metadata, "source_turn")
        || metadata_bool(&doc.metadata, "is_superseded")
    {
        return None;
    }
    let source = source_key(doc);
    let sequence = doc.metadata.get("start_sequence")?.as_i64()?;
    if source.revision? <= 0
        || sequence < 0
        || doc.metadata.get("end_sequence")?.as_i64()? != sequence
    {
        return None;
    }
    Some(Position { source, sequence })
}

// This is a textual relevance cue, never an actor resolution or permission
// check. Match complete names rather than stems or parts of other words.
fn mentions_speaker(query: &str, doc: &MemoryDocument) -> bool {
    let Some(speaker) = doc.metadata.get("speaker").and_then(|s| s.as_str()) else {
        return false;
    };
    let speaker = speaker.trim().to_lowercase();
    if speaker.is_empty() || !speaker.chars().any(char::is_alphabetic) {
        return false;
    }
    // Unsegmented Han/Kana text does not have whitespace boundaries.
    // A single character is too ambiguous without a word boundary.
    if speaker.chars().count() >= 2
        && speaker
            .chars()
            .all(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'))
    {
        return query.contains(&speaker);
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    query.match_indices(&speaker).any(|(i, name)| {
        !query[..i].chars().next_back().is_some_and(word)
            && !query[i + name.len()..].chars().next().is_some_and(word)
    })
}

/// Only existing, above-zero direct hits participate. Duplicate positions
/// are ambiguous, so neither propagate nor receive credit through them.
pub(super) fn turn_support(
    query: &str,
    candidates: &[SearchCandidate],
    variant: SearchVariant,
) -> HashMap<String, f64> {
    let flags = variant.flags();
    let mut support = HashMap::new();
    if query.trim().is_empty() || (!flags.use_entities && !flags.use_relations) {
        return support;
    }
    let mut positions = HashMap::new();
    for c in candidates {
        let Some(p) = position(&c.document) else {
            continue;
        };
        let direct = combine_direct_signal(c.base_semantic_score, c.keyword_score);
        if direct.is_finite() && direct > 0.0 {
            // A neighboring turn is weaker evidence than a direct hit. Give
            // half of its weight to agreement between independent channels.
            // A paraphrase with only dense support still carries context.
            let shared = c.base_semantic_score.min(c.keyword_score).clamp(0.0, 1.0);
            let context = direct * (direct + shared) * 0.5;
            positions
                .entry(p)
                .and_modify(|v| *v = None)
                .or_insert(Some((&c.document, direct, context)));
        }
    }
    if positions.is_empty() {
        return support;
    }
    let query = query.to_lowercase();
    for (&p, &value) in &positions {
        let Some((doc, direct, _)) = value else {
            continue;
        };
        let speaker = if flags.use_entities && mentions_speaker(&query, doc) {
            0.25
        } else {
            0.0
        };
        let adjacent = if flags.use_relations {
            [p.sequence.checked_sub(1), p.sequence.checked_add(1)]
                .into_iter()
                .flatten()
                .filter_map(|sequence| {
                    let (_, _, context) = positions.get(&Position { sequence, ..p })?.as_ref()?;
                    Some(*context)
                })
                .fold(0.0_f64, f64::max)
                * 0.25
        } else {
            0.0
        };
        let credit = (1.0 - direct) * direct * (speaker + adjacent);
        if credit > 0.0 {
            support.insert(doc.node_id.clone(), direct + credit);
        }
    }
    support
}

pub(super) fn apply_turn_support(score: &mut ScoreComponents, support: Option<&f64>) {
    if score.rerank_applied {
        return;
    }
    if let Some(&supported) = support
        && supported > score.semantic_score
    {
        score.source_turn_score = supported;
        score.semantic_score = supported;
        score.effective_score =
            supported * score.importance_weight * score.time_decay * score.freshness_penalty;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(n: i64, speaker: &str) -> SearchCandidate {
        SearchCandidate {
            document: MemoryDocument {
                node_id: format!("n{n}"),
                generation_id: "g".into(),
                workspace_id: "w".into(),
                conversation_id: "c".into(),
                user_id: "u".into(),
                metadata: [
                    ("source_turn".into(), json!(true)),
                    ("source_conversation_revision".into(), json!(10)),
                    ("start_sequence".into(), json!(n)),
                    ("end_sequence".into(), json!(n)),
                    ("speaker".into(), json!(speaker)),
                ]
                .into(),
                ..Default::default()
            },
            preliminary_score: 0.5,
            base_semantic_score: 0.5,
            keyword_score: 0.0,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        }
    }

    #[test]
    fn typed_names_require_real_boundaries_and_do_not_replace_reranker_scores() {
        let turns = [turn(0, "Anne"), turn(3, "Li Ming"), turn(8, "小林")];
        let support = turn_support(
            "What did JoAnne and LI MING say? 小林呢？",
            &turns,
            SearchVariant::Full,
        );
        assert_eq!(support.len(), 2);
        assert_eq!(support["n3"], support["n8"]);
        assert!(!support.contains_key("n0"));
        assert!(turn_support("Anne", &turns, SearchVariant::FullNoEntities).is_empty());
        assert!(turn_support("Anne", &turns, SearchVariant::SemanticOnly).is_empty());
        let mut score = ScoreComponents {
            rerank_applied: true,
            semantic_score: 0.0,
            importance_weight: 1.1,
            time_decay: 0.9,
            freshness_penalty: 0.35,
            ..Default::default()
        };
        apply_turn_support(&mut score, support.get("n3"));
        assert_eq!(score.effective_score, 0.0);
        score.rerank_applied = false;
        apply_turn_support(&mut score, support.get("n3"));
        assert!(score.source_turn_score > 0.5 && score.semantic_score < 1.0);
        assert_eq!(
            score.effective_score,
            score.source_turn_score * 1.1 * 0.9 * 0.35
        );
    }

    #[test]
    fn a_neighbor_cannot_bridge_scopes_revisions_or_ambiguous_positions() {
        let first = turn(0, "A");
        let other = turn(1, "B");
        let score = |next: SearchCandidate| {
            turn_support("garden", &[first.clone(), next], SearchVariant::Full)
        };
        assert_eq!(score(other.clone()).len(), 2);
        assert!(score(turn(2, "C")).is_empty());
        for n in 0..11 {
            let mut changed = other.clone();
            let doc = &mut changed.document;
            match n {
                0 => doc.workspace_id = "foreign".into(),
                1 => doc.generation_id = "archive".into(),
                2 => doc.user_id = "foreign".into(),
                3 => doc.conversation_id = "other".into(),
                4 => {
                    doc.metadata
                        .insert("source_conversation_revision".into(), json!(11));
                }
                5 => {
                    doc.metadata.insert("end_sequence".into(), json!(3));
                }
                6 => {
                    doc.metadata.insert("source_turn".into(), json!(false));
                }
                7 => {
                    doc.metadata.insert("is_superseded".into(), json!(true));
                }
                8 => {
                    doc.metadata.remove("source_conversation_revision");
                }
                9 => doc.partition_id = "elsewhere".into(),
                _ => changed.base_semantic_score = 0.0,
            }
            assert!(score(changed).is_empty(), "scope {n}");
        }
        let duplicate = turn(1, "C");
        assert!(turn_support("garden", &[first, other, duplicate], SearchVariant::Full).is_empty());
    }

    #[test]
    fn context_signal_cannot_cascade_or_create_a_zero_hit() {
        let mut turns = [turn(0, "A"), turn(1, "B"), turn(2, "C")];
        let score = |turns: &[SearchCandidate]| turn_support("garden", turns, SearchVariant::Full);
        let before = score(&turns);
        turns[2].keyword_score = 0.98;
        let after = score(&turns);
        assert!(after["n1"] > before["n1"]);
        assert_eq!(after["n0"], before["n0"]);
        turns[0].base_semantic_score = 0.0;
        assert!(!score(&turns).contains_key("n0"));
        assert!(turn_support("garden", &turns, SearchVariant::FullNoRelations).is_empty());
    }
}
