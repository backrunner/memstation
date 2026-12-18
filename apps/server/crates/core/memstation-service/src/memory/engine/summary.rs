//! One current, unambiguous summary can corroborate one existing fact.
//! This runs after ordinary scoring, never during graph traversal.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use memstation_domain::{
    KeywordMatch, MEMORY_RELATION_CONTRADICTS, MEMORY_RELATION_DERIVED_FROM,
    MEMORY_RELATION_REPLACES, MEMORY_RELATION_SUPERSEDES, MemoryDocument, MemoryRelation,
    MemoryType, SearchInput, metadata_bool, metadata_string, metadata_time,
};
use memstation_store::{LinkProjection, lexical::tokenize_weighted};
use serde_json::json;

use super::{ScoreComponents, conversation_companion_factor};

fn current(doc: &MemoryDocument, now: DateTime<Utc>) -> bool {
    !metadata_bool(&doc.metadata, "is_superseded")
        && metadata_string(&doc.metadata, "superseded_by_id").is_empty()
        && doc
            .valid_from
            .or_else(|| metadata_time(&doc.metadata, "valid_from"))
            .is_none_or(|from| from <= now)
        && doc
            .valid_to
            .or_else(|| metadata_time(&doc.metadata, "valid_to"))
            .is_none_or(|to| now < to)
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

type Links = HashMap<String, Vec<MemoryRelation>>;

// Conflicts and supersessions must never enter the positive graph walk.
// Inspect just enough of the same summary's live links to prove uniqueness.
pub(in crate::memory) fn projection(workspace_id: &str) -> LinkProjection<'_> {
    LinkProjection {
        workspace_id,
        memory_type: MemoryType::Summary,
        relation_types: &[
            MEMORY_RELATION_DERIVED_FROM,
            MEMORY_RELATION_CONTRADICTS,
            MEMORY_RELATION_SUPERSEDES,
            MEMORY_RELATION_REPLACES,
        ],
    }
}

fn citation_weight(edge: &MemoryRelation) -> Option<f64> {
    let weight = edge.weight * edge.confidence();
    ((0.0..=1.0).contains(&edge.weight) && weight > 0.0).then_some(weight)
}

/// A document can remain current while the citation itself changes.
pub(in crate::memory) fn retain_supported(docs: &mut Vec<MemoryDocument>, links: &Links) {
    let verified = docs
        .first()
        .filter(|d| d.memory_type == MemoryType::Summary)
        .and_then(|summary| {
            let incident = links.get(&summary.node_id)?;
            let detail = docs
                .iter()
                .find(|d| d.metadata.contains_key("summary_support"))?;
            let support = &detail.metadata["summary_support"];
            if detail.generation_id != summary.generation_id
                || support["node_id"] != summary.node_id
            {
                return None;
            }
            let valid = match incident.as_slice() {
                [] => {
                    support["method"] == "conversation"
                        && !summary.conversation_id.is_empty()
                        && detail.conversation_id == summary.conversation_id
                }
                [edge] => {
                    support["method"] == MEMORY_RELATION_DERIVED_FROM
                        && edge.relation_type == MEMORY_RELATION_DERIVED_FROM
                        && edge.src_node_id == summary.node_id
                        && edge.dst_node_id == detail.node_id
                        && support["relation_id"] == edge.id
                        && citation_weight(edge)
                            .is_some_and(|w| Some(w) == support["weight"].as_f64())
                }
                _ => false,
            };
            valid.then(|| detail.node_id.clone())
        });
    docs.retain(|doc| {
        !doc.metadata.contains_key("summary_support") || verified.as_ref() == Some(&doc.node_id)
    });
}

enum Association<'a> {
    Citation(&'a MemoryRelation),
    Conversation,
}

fn associated<'a>(
    summary: &MemoryDocument,
    rest: &[MemoryDocument],
    edges: &'a [MemoryRelation],
    links: &Links,
    expand: bool,
) -> Option<(usize, Association<'a>)> {
    let mut cited = edges
        .iter()
        .filter(|edge| {
            edge.src_node_id == summary.node_id
                && edge.relation_type == MEMORY_RELATION_DERIVED_FROM
        })
        .peekable();
    match links.get(&summary.node_id)?.as_slice() {
        [link] => {
            let edge = unique(cited)?;
            if link.id != edge.id
                || link.src_node_id != summary.node_id
                || link.dst_node_id != edge.dst_node_id
                || link.relation_type != MEMORY_RELATION_DERIVED_FROM
                || citation_weight(link) != citation_weight(edge)
            {
                return None;
            }
            let pos = rest
                .iter()
                .position(|doc| doc.node_id == edge.dst_node_id)?;
            Some((pos, Association::Citation(edge)))
        }
        [] if expand && !summary.conversation_id.is_empty() && cited.peek().is_none() => {
            let (pos, target) = unique(rest.iter().enumerate().filter(|(_, doc)| {
                doc.memory_type == MemoryType::Fact
                    && doc.conversation_id == summary.conversation_id
            }))?;
            if edges.iter().any(|edge| {
                edge.src_node_id == target.node_id && edge.dst_node_id == summary.node_id
            }) {
                return None;
            }
            Some((pos, Association::Conversation))
        }
        _ => None,
    }
}

// A word shared by unrelated facts (for example a venue or an activity)
// does not identify a topic. For repeated cues require matching adjacent
// language. This checks subject matter only, never the truth of either claim.
fn distinct_cue<'a>(
    query: &str,
    summary: &MemoryDocument,
    detail: &MemoryDocument,
    peers: impl Iterator<Item = &'a MemoryDocument>,
) -> bool {
    // An auxiliary comparison must stay bounded even with a very long
    // query or many peers. Truncating the text could hide a rival cue.
    const MAX_CUE_BYTES: usize = 12 * 1024;
    let mut remaining = MAX_CUE_BYTES;
    let mut terms = |text: &str| {
        remaining = remaining.checked_sub(text.len())?;
        Some(
            tokenize_weighted(text)
                .into_iter()
                .filter_map(|(term, weight)| {
                    (weight >= 1.0 && term.chars().nth(1).is_some()).then_some(term)
                })
                .collect::<Vec<_>>(),
        )
    };
    let (Some(question), Some(topic), Some(words)) = (
        terms(query),
        terms(&summary.content),
        terms(&detail.content),
    ) else {
        return false;
    };
    let mut cues: HashSet<_> = question.into_iter().collect();
    for text in [&topic, &words] {
        let present: HashSet<_> = text.iter().collect();
        cues.retain(|cue| present.contains(cue));
    }
    let adjacent: HashSet<_> = words.windows(2).collect();
    for peer in peers {
        if cues.is_empty() {
            return false;
        }
        let Some(other) = terms(&peer.content) else {
            return false;
        };
        let mut unmatched: HashSet<_> = other.iter().collect();
        for pair in other.windows(2).filter(|pair| adjacent.contains(pair)) {
            unmatched.remove(&pair[0]);
            unmatched.remove(&pair[1]);
        }
        cues.retain(|cue| !unmatched.contains(cue));
    }
    !cues.is_empty()
}

pub(super) fn reinforce(
    docs: &mut [MemoryDocument],
    scores: &mut HashMap<String, ScoreComponents>,
    keywords: &HashMap<String, KeywordMatch>,
    edges: &[MemoryRelation],
    links: &Links,
    input: &SearchInput,
    now: DateTime<Utc>,
) {
    let Some((summary, rest)) = docs.split_first_mut() else {
        return;
    };
    if summary.memory_type != MemoryType::Summary
        || summary.generation_id.is_empty()
        || !current(summary, now)
        || keywords
            .get(&summary.node_id)
            .is_none_or(|k| k.matched_terms < 2)
    {
        return;
    }
    let lead = &scores[&summary.id];
    if lead.rerank_applied
        || rest.iter().any(|other| {
            other.effective_score >= summary.effective_score
                || scores[&other.id].direct_score >= lead.direct_score
        })
    {
        return;
    }
    let Some((pos, association)) =
        associated(summary, rest, edges, links, input.include_conversation)
    else {
        return;
    };
    let detail = &rest[pos];
    if detail.memory_type != MemoryType::Fact
        || detail.generation_id != summary.generation_id
        || !current(detail, now)
    {
        return;
    }
    let c = &scores[&detail.id];
    let d = c.direct_score;
    if c.rerank_applied || d <= 0.0 {
        return;
    }
    let (method, r) = match association {
        Association::Citation(edge) => {
            let Some(weight) = citation_weight(edge) else {
                return;
            };
            (MEMORY_RELATION_DERIVED_FROM, weight)
        }
        Association::Conversation => {
            let peers = rest.iter().filter(|doc| {
                doc.memory_type == MemoryType::Fact
                    && doc.node_id != detail.node_id
                    && doc.generation_id == summary.generation_id
                    && keywords.contains_key(&doc.node_id)
                    && current(doc, now)
            });
            if !keywords.contains_key(&detail.node_id)
                || !distinct_cue(&input.query, summary, detail, peers)
            {
                return;
            }
            (
                "conversation",
                conversation_companion_factor(&detail.memory_type),
            )
        }
    };
    let scale = c.time_decay * c.importance_weight * c.freshness_penalty;
    // Interpolate toward the leading direct signal without overtaking
    // its effective rank, even when the fact has greater importance.
    let ceiling = lead.direct_score.min(summary.effective_score / scale);
    let score = d + d * (ceiling - d) * r;
    if score <= c.semantic_score {
        return;
    }
    let Some(comp) = scores.get_mut(&detail.id) else {
        return;
    };
    comp.summary_score = score;
    comp.semantic_score = score;
    comp.effective_score = score * scale;
    rest[pos].score = score;
    rest[pos].effective_score = comp.effective_score;
    let mut support =
        json!({"node_id": summary.node_id, "method": method, "weight": r, "score": score});
    if let Association::Citation(edge) = association {
        support["relation_id"] = json!(edge.id);
    }
    rest[pos].metadata.insert("summary_support".into(), support);
    let start = rest[..pos].partition_point(|d| d.effective_score >= comp.effective_score);
    rest[start..=pos].rotate_right(1);
}
