//! Deterministic memory scoring policy (`relevance_v1` vs `hybrid_v2`) and
//! channel-balanced seed admission (`balance_seed_channels`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use memstation_domain::{MemoryDocument, clamp_importance, stale_penalty, time_decay};
use serde::{Deserialize, Serialize};

/// Search scoring ablation variant (runtime search always uses [`SearchVariant::Full`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchVariant {
    #[default]
    Full,
    FullNoEntities,
    FullNoRelations,
    SemanticOnly,
    SemanticImportance,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct VariantFlags {
    pub use_relations: bool,
    pub use_importance: bool,
    pub use_time_decay: bool,
    pub use_entities: bool,
}

impl SearchVariant {
    pub(crate) fn flags(self) -> VariantFlags {
        match self {
            Self::SemanticOnly => VariantFlags {
                use_relations: false,
                use_importance: false,
                use_time_decay: false,
                use_entities: false,
            },
            Self::SemanticImportance => VariantFlags {
                use_relations: false,
                use_importance: true,
                use_time_decay: false,
                use_entities: false,
            },
            Self::FullNoRelations => VariantFlags {
                use_relations: false,
                use_importance: true,
                use_time_decay: true,
                use_entities: true,
            },
            Self::FullNoEntities => VariantFlags {
                use_relations: true,
                use_importance: true,
                use_time_decay: true,
                use_entities: false,
            },
            Self::Full => VariantFlags {
                use_relations: true,
                use_importance: true,
                use_time_decay: true,
                use_entities: true,
            },
        }
    }
}

/// Full breakdown of a document's retrieval score components.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ScoreComponents {
    pub score_policy: String,
    pub base_semantic_score: f64,
    pub keyword_score: f64,
    pub entity_score: f64,
    pub direct_score: f64,
    pub rerank_score: f64,
    pub rerank_applied: bool,
    pub relation_expansion: f64,
    pub supersession_boost: f64,
    pub conversation_boost: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub source_turn_score: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub summary_score: f64,
    pub semantic_score: f64,
    pub importance_weight: f64,
    pub time_decay: f64,
    pub freshness_penalty: f64,
    pub effective_score: f64,
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

/// Combines direct dense vector and lexical BM25 signals into a bounded `[0.0, 1.0]` score.
///
/// - When only one channel fires, preserves that channel's exact bounded score.
/// - When both dense and sparse channels agree on a candidate, applies bounded complementary
///   consensus (`primary + (1 - primary) * secondary * 0.50`) so multi-channel corroborated
///   evidence outranks single-channel ties without inflating raw single-channel scores.
#[inline]
pub fn combine_direct_signal(base: f64, keyword: f64) -> f64 {
    let b = base.clamp(0.0, 1.0);
    let k = keyword.clamp(0.0, 1.0);
    let primary = b.max(k);
    let secondary = b.min(k);
    if secondary <= 0.0 {
        primary
    } else {
        (primary + (1.0 - primary) * secondary * 0.50).clamp(0.0, 1.0)
    }
}

/// Computes scale-invariant Reciprocal Rank Fusion (RRF) across independent retrieval channels
/// (`dense`, `bm25`, `entity`) for pre-graph seed ordering and rerank pool admission.
pub fn fuse_channel_ranks_rrf(
    channels: &[&HashMap<String, f64>],
    rrf_k: f64,
) -> HashMap<String, f64> {
    let k = rrf_k.max(1.0);
    let mut fused: HashMap<String, f64> = HashMap::new();
    for channel in channels {
        if channel.is_empty() {
            continue;
        }
        let mut ranked: Vec<(&String, f64)> = channel
            .iter()
            .filter(|&(_, &s)| s > 0.0 && s.is_finite())
            .map(|(id, &s)| (id, s))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (idx, (id, _)) in ranked.into_iter().enumerate() {
            let rank = (idx + 1) as f64;
            *fused.entry(id.clone()).or_insert(0.0) += 1.0 / (k + rank);
        }
    }
    fused
}

/// Computes exact MemStation scoring components at timestamp `now`.
///
/// Contract:
/// - When `rerank_applied` is true: `score_policy = "relevance_v1"` and `semantic_score = rerank`
///   (true zero relevance stays zero!).
/// - Otherwise: `score_policy = "hybrid_v2"` and `semantic_score = clamp(max(direct, entity, relation), 0.0, 1.0)`.
/// - `importance_weight = clamp(clamp_importance(doc.importance), 0.9, 1.1)` (when enabled).
/// - `time_decay = 0.9 + 0.1 * time_decay(...)` (when enabled).
/// - `freshness_penalty = stale_penalty(doc, now)` (`0.35` for stale/superseded facts, else `1.0`).
/// - `effective_score = semantic_score * importance_weight * time_decay * freshness_penalty`.
#[allow(clippy::too_many_arguments)]
pub fn score_document_at(
    doc: &MemoryDocument,
    base: f64,
    keyword: f64,
    entity: f64,
    relation: f64,
    supersession: f64,
    conversation: f64,
    rerank: f64,
    rerank_applied: bool,
    now: DateTime<Utc>,
    variant: SearchVariant,
) -> ScoreComponents {
    let flags = variant.flags();
    let direct = combine_direct_signal(base, keyword);
    let (score_policy, semantic_score) = if rerank_applied {
        ("relevance_v1".to_string(), rerank)
    } else {
        (
            "hybrid_v2".to_string(),
            direct.max(entity).max(relation).clamp(0.0, 1.0),
        )
    };
    let importance_weight = if flags.use_importance {
        clamp_importance(doc.importance).clamp(0.9, 1.1)
    } else {
        1.0
    };
    let decay = if flags.use_time_decay {
        0.9 + 0.1
            * time_decay(
                &doc.memory_type,
                doc.activity_at,
                doc.decay_factor,
                doc.importance,
                now,
            )
    } else {
        1.0
    };
    let freshness = stale_penalty(doc, now);
    let effective_score = semantic_score * importance_weight * decay * freshness;

    ScoreComponents {
        score_policy,
        base_semantic_score: base,
        keyword_score: keyword,
        entity_score: entity,
        direct_score: direct,
        rerank_score: rerank,
        rerank_applied,
        relation_expansion: relation,
        supersession_boost: supersession,
        conversation_boost: conversation,
        source_turn_score: 0.0,
        summary_score: 0.0,
        semantic_score,
        importance_weight,
        time_decay: decay,
        freshness_penalty: freshness,
        effective_score,
    }
}

/// Reserves equal per-channel seed slots by within-channel rank without altering
/// individual relevance scores. Overlapping nodes count toward each channel; unused
/// slots follow the original combined order. Returns the full reordered list so the
/// caller can truncate to `limit` and drop excluded seeds.
pub fn balance_seed_channels(
    ordered: &[String],
    limit: usize,
    channels: &[&HashMap<String, f64>],
) -> Vec<String> {
    if channels.is_empty() || ordered.len() <= limit {
        return ordered.to_vec();
    }
    let quota = limit / channels.len();
    if quota == 0 {
        return ordered.to_vec();
    }

    let mut out = Vec::with_capacity(ordered.len());
    let mut seen = HashSet::with_capacity(ordered.len());

    for scores in channels {
        let mut channel = ordered.to_vec();
        // Rust's `sort_by` is stable (merge/drift sort), preserving combined order ties.
        channel.sort_by(|a, b| {
            let sa = scores.get(a).copied().unwrap_or(0.0);
            let sb = scores.get(b).copied().unwrap_or(0.0);
            sb.total_cmp(&sa)
        });
        for (selected, id) in channel.into_iter().enumerate() {
            let s = scores.get(&id).copied().unwrap_or(0.0);
            if s <= 0.0 || selected >= quota {
                break;
            }
            if seen.insert(id.clone()) {
                out.push(id);
            }
        }
    }

    for id in ordered {
        if seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    out
}
