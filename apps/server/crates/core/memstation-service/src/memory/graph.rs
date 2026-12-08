//! Bounded multi-hop relation path expansion (1–4 hops with stretched-exponential hop decay
//! and hub attenuation) and confirmed entity alias equivalence propagation.

use std::collections::HashMap;
use std::time::Duration;

use memstation_domain::{
    EntityAlias, MEMORY_RELATION_CONTRADICTS, MEMORY_RELATION_DEPENDS_ON,
    MEMORY_RELATION_DERIVED_FROM, MEMORY_RELATION_MENTIONS_ENTITY,
    MEMORY_RELATION_PRODUCED_ARTIFACT, MEMORY_RELATION_REPLACES, MEMORY_RELATION_RESULTED_IN,
    MEMORY_RELATION_SUPERSEDES, MEMORY_RELATION_SUPPORTS, MEMORY_RELATION_USED_TOOL,
    MemoryRelation, RecallPath, RelatedMemory, RelationQuery, SearchInput,
};
use serde::{Deserialize, Serialize};

/// Bounded graph traversal & hop decay settings for online memory recall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationRecallConfig {
    pub max_hops: usize,
    pub max_edges_per_node: usize,
    pub max_edges: usize,
    pub max_nodes: usize,
    pub timeout_ms: u64,
    pub mode: String,
    pub hop_decay_lambda: f64,
    pub hop_decay_exponent: f64,
}

impl Default for RelationRecallConfig {
    fn default() -> Self {
        Self {
            max_hops: 2,
            max_edges_per_node: 24,
            max_edges: 256,
            max_nodes: 128,
            timeout_ms: 150,
            mode: "neighborhood".into(),
            hop_decay_lambda: 0.35,
            hop_decay_exponent: 1.25,
        }
    }
}

impl RelationRecallConfig {
    pub fn normalized(&self) -> Self {
        let mut cfg = self.clone();
        cfg.max_hops = if cfg.max_hops == 0 {
            2
        } else {
            cfg.max_hops.min(4)
        };
        cfg.hop_decay_lambda = if !cfg.hop_decay_lambda.is_finite() || cfg.hop_decay_lambda < 0.0 {
            0.0
        } else {
            cfg.hop_decay_lambda.min(2.0)
        };
        cfg.hop_decay_exponent =
            if !cfg.hop_decay_exponent.is_finite() || cfg.hop_decay_exponent <= 0.0 {
                1.25
            } else {
                cfg.hop_decay_exponent.min(3.0)
            };
        let budget = RelationQuery {
            max_hops: cfg.max_hops,
            max_edges_per_node: cfg.max_edges_per_node,
            max_edges: cfg.max_edges,
            max_nodes: cfg.max_nodes,
            timeout_ms: cfg.timeout_ms,
            mode: cfg.mode.clone(),
            ..Default::default()
        }
        .normalized();
        cfg.max_edges_per_node = budget.max_edges_per_node;
        cfg.max_edges = budget.max_edges;
        cfg.max_nodes = budget.max_nodes;
        cfg.timeout_ms = budget.timeout_ms;
        cfg.mode = budget.mode;
        cfg
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.normalized().timeout_ms)
    }

    /// Stretched exponential hop decay: `exp(-lambda * hop^exponent)`.
    /// Hop index 0 (direct 1-hop neighbor) yields `1.0`, hop 1 (2-hop) yields `exp(-lambda)`, etc.
    pub fn hop_penalty(&self, hop: usize) -> f64 {
        let cfg = self.normalized();
        if cfg.hop_decay_lambda == 0.0 || hop == 0 {
            return 1.0;
        }
        let distance = hop as f64;
        (-cfg.hop_decay_lambda * distance.powf(cfg.hop_decay_exponent))
            .exp()
            .clamp(0.0, 1.0)
    }
}

/// Returns true for relation types reserved for temporal/supersession bookkeeping that should
/// never be expanded as semantic neighborhood associations.
pub fn is_temporal_relation_type(relation_type: &str) -> bool {
    matches!(
        relation_type.trim().to_ascii_lowercase().as_str(),
        "supersedes" | "replaces" | "superseded_by" | "valid_during"
    )
}

/// Edge-type weight multiplier for graph neighborhood expansion.
pub fn relation_boost_factor(relation_type: &str) -> f64 {
    match relation_type.trim().to_ascii_lowercase().as_str() {
        MEMORY_RELATION_DERIVED_FROM | "promoted_to_key_memory" | MEMORY_RELATION_RESULTED_IN => {
            0.35
        }
        MEMORY_RELATION_SUPPORTS | MEMORY_RELATION_MENTIONS_ENTITY => 0.12,
        "summarized_into" | MEMORY_RELATION_PRODUCED_ARTIFACT => 0.20,
        MEMORY_RELATION_USED_TOOL | MEMORY_RELATION_DEPENDS_ON => 0.16,
        MEMORY_RELATION_CONTRADICTS | MEMORY_RELATION_REPLACES | MEMORY_RELATION_SUPERSEDES => 0.0,
        _ => 0.18,
    }
}

/// Result of bounded multi-hop relation path expansion.
pub struct ExpandedRelations {
    pub scores: HashMap<String, f64>,
    pub related: HashMap<String, Vec<RelatedMemory>>,
    pub paths: HashMap<String, RecallPath>,
}

/// Performs bounded multi-hop BFS score propagation across `relations` starting from `base` seeds.
pub fn expand_relation_paths(
    base: &HashMap<String, f64>,
    relations: &[MemoryRelation],
    cfg: &RelationRecallConfig,
) -> ExpandedRelations {
    let cfg = cfg.normalized();
    let mut scores = base.clone();
    let mut related: HashMap<String, Vec<RelatedMemory>> = HashMap::new();
    let mut paths: HashMap<String, RecallPath> = HashMap::new();
    let mut graph: HashMap<String, Vec<&MemoryRelation>> = HashMap::new();

    let mut max_seed = 0.0_f64;
    for (id, &v) in base {
        max_seed = max_seed.max(v);
        paths.insert(
            id.clone(),
            RecallPath {
                seed_node_id: id.clone(),
                node_ids: vec![id.clone()],
                relation_ids: Vec::new(),
                relation_types: Vec::new(),
                contribution: v,
            },
        );
    }

    for r in relations {
        if is_temporal_relation_type(&r.relation_type) || r.weight <= 0.0 || r.confidence() <= 0.0 {
            continue;
        }
        if r.relation_type == MEMORY_RELATION_SUPERSEDES
            || r.relation_type == MEMORY_RELATION_REPLACES
            || (r.relation_type == MEMORY_RELATION_CONTRADICTS && cfg.mode != "conflicts")
        {
            continue;
        }
        for from in [&r.src_node_id, &r.dst_node_id] {
            let Some(to) = r.destination(from, &cfg.mode) else {
                continue;
            };
            if to.is_empty() {
                continue;
            }
            graph.entry(from.clone()).or_default().push(r);
            related
                .entry(from.clone())
                .or_default()
                .push(RelatedMemory {
                    node_id: to.to_string(),
                    document_id: String::new(),
                    document_type: String::new(),
                    relation_type: r.relation_type.clone(),
                    weight: r.weight,
                });
        }
    }

    let mut frontier = base.clone();
    let mut discovered = 0usize;

    for hop in 0..cfg.max_hops {
        if frontier.is_empty() {
            break;
        }
        let mut next: HashMap<String, f64> = HashMap::new();
        let mut ids: Vec<String> = frontier.keys().cloned().collect();
        ids.sort_by(|a, b| {
            let sa = frontier.get(a).copied().unwrap_or(0.0);
            let sb = frontier.get(b).copied().unwrap_or(0.0);
            sb.total_cmp(&sa).then_with(|| a.cmp(b))
        });

        for id in ids {
            let frontier_score = frontier.get(&id).copied().unwrap_or(0.0);
            let Some(edges) = graph.get(&id) else {
                continue;
            };
            let mut sorted_edges = edges.clone();
            sorted_edges.sort_by(|a, b| {
                let sa = a.weight * a.confidence();
                let sb = b.weight * b.confidence();
                sb.total_cmp(&sa).then_with(|| {
                    (
                        a.id.as_str(),
                        a.src_node_id.as_str(),
                        a.dst_node_id.as_str(),
                    )
                        .cmp(&(
                            b.id.as_str(),
                            b.src_node_id.as_str(),
                            b.dst_node_id.as_str(),
                        ))
                })
            });

            let hub_penalty = 1.0 / ((sorted_edges.len() as f64 / 8.0).max(1.0)).sqrt();
            let edge_cap = sorted_edges.len().min(cfg.max_edges_per_node);

            for r in &sorted_edges[..edge_cap] {
                let Some(dst) = r.destination(&id, &cfg.mode) else {
                    continue;
                };
                if let Some(cur_path) = paths.get(&id)
                    && cur_path.node_ids.iter().any(|n| n == dst)
                {
                    continue;
                }
                let mut factor = relation_boost_factor(&r.relation_type);
                if cfg.mode == "conflicts" && r.relation_type == MEMORY_RELATION_CONTRADICTS {
                    factor = 0.35;
                }
                let mut score = frontier_score
                    * factor
                    * r.weight
                    * r.confidence()
                    * cfg.hop_penalty(hop)
                    * hub_penalty;
                let is_direct = base.contains_key(dst);
                if !is_direct {
                    score = score.min(max_seed * 0.95);
                }
                let existing_score = scores.get(dst).copied().unwrap_or(0.0);
                if score <= existing_score {
                    continue;
                }
                if !scores.contains_key(dst) {
                    if discovered >= cfg.max_nodes {
                        continue;
                    }
                    discovered += 1;
                }
                scores.insert(dst.to_string(), score);

                if let Some(base_path) = paths.get(&id).cloned() {
                    let mut p = base_path;
                    p.node_ids.push(dst.to_string());
                    p.relation_ids.push(r.id.clone());
                    p.relation_types.push(r.relation_type.clone());
                    p.contribution = score;
                    paths.insert(dst.to_string(), p);
                }

                if !is_direct {
                    next.insert(dst.to_string(), score);
                }
            }
        }
        frontier = next;
    }

    for id in base.keys() {
        paths.remove(id);
    }
    ExpandedRelations {
        scores,
        related,
        paths,
    }
}

/// Applies confirmed entity aliases matching the query or extracted query entity names,
/// plus up to 4 hops of reversible alias equivalence propagation (capped at 128 seeds).
pub fn apply_entity_seeds(
    input: &SearchInput,
    seeds: &mut HashMap<String, f64>,
    query_names: &[String],
    aliases: &[EntityAlias],
) {
    if aliases.is_empty() {
        return;
    }
    let scope = EntityAlias::normalize(&input.entity_scope);
    let mut queries = HashMap::new();
    let q_norm = EntityAlias::normalize(&input.query);
    if !q_norm.is_empty() {
        queries.insert(q_norm, true);
    }
    for name in query_names {
        let norm = EntityAlias::normalize(name);
        if !norm.is_empty() {
            queries.insert(norm, true);
        }
    }

    for alias in aliases {
        if alias.status != "confirmed" || EntityAlias::normalize(&alias.scope) != scope {
            continue;
        }
        let alias_norm = EntityAlias::normalize(&alias.alias);
        if queries.contains_key(&alias_norm) {
            let entry = seeds.entry(alias.target_node_id.clone()).or_insert(0.0);
            *entry = entry.max(0.9);
            if !alias.source_node_id.is_empty() {
                let src_entry = seeds.entry(alias.source_node_id.clone()).or_insert(0.0);
                *src_entry = src_entry.max(0.9);
            }
        }
    }

    for _hop in 0..4 {
        let mut changed = false;
        for alias in aliases {
            if alias.status != "confirmed"
                || EntityAlias::normalize(&alias.scope) != scope
                || alias.source_node_id.is_empty()
            {
                continue;
            }
            let src_score = seeds.get(&alias.source_node_id).copied().unwrap_or(0.0);
            let dst_score = seeds.get(&alias.target_node_id).copied().unwrap_or(0.0);
            let v = src_score.max(dst_score);
            if v <= 0.0 {
                continue;
            }
            for id in [&alias.source_node_id, &alias.target_node_id] {
                let cur = seeds.get(id).copied().unwrap_or(0.0);
                if cur < v && (seeds.contains_key(id) || seeds.len() < 128) {
                    seeds.insert(id.clone(), v);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}
