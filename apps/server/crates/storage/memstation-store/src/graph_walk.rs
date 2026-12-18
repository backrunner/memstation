use std::collections::{HashMap, HashSet};
use std::future::Future;

use memstation_domain::{DomainError, DomainResult, MemoryRelation, RelationQuery};

/// Unique identity string for a relation edge used in deduplication and tie-breaking.
pub fn relation_identity(rel: &MemoryRelation) -> String {
    if !rel.id.is_empty() {
        rel.id.clone()
    } else {
        format!(
            "{}\x1f{}\x1f{}",
            rel.src_node_id, rel.dst_node_id, rel.relation_type
        )
    }
}

/// Deduplicate non-empty trimmed strings preserving order.
pub fn unique_non_empty(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Deterministic bounded breadth-first graph traversal shared by SQL and in-memory stores.
///
/// Respects `max_hops` (1..=4), `max_edges_per_node`, `max_edges`, `max_nodes` (for discovered
/// neighbors separately from seeds), `mode` directionality, and `timeout_ms`.
pub async fn walk_relations<F, Fut>(
    query: RelationQuery,
    mut fetch: F,
) -> DomainResult<Vec<MemoryRelation>>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: Future<Output = DomainResult<Vec<MemoryRelation>>>,
{
    let q = query.normalized();
    let deadline = tokio::time::Instant::now() + q.timeout();

    let mut frontier = unique_non_empty(&q.node_ids);
    if frontier.len() > q.max_nodes {
        frontier.truncate(q.max_nodes);
    }
    if frontier.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen_nodes: HashSet<String> = frontier.iter().cloned().collect();
    let mut seen_edges: HashSet<String> = HashSet::new();
    let mut discovered: usize = 0;
    let mut out: Vec<MemoryRelation> = Vec::new();

    'hops: for _hop in 0..q.max_hops {
        if frontier.is_empty() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DomainError::RelationTimeout);
        }
        let mut edges = tokio::time::timeout_at(deadline, fetch(frontier.clone()))
            .await
            .map_err(|_| DomainError::RelationTimeout)??;

        edges.sort_by(|a, b| {
            let av = a.weight * a.confidence();
            let bv = b.weight * b.confidence();
            bv.total_cmp(&av)
                .then_with(|| relation_identity(a).cmp(&relation_identity(b)))
        });

        let mut per_node_counts: HashMap<String, usize> = HashMap::new();
        let mut next_set: HashSet<String> = HashSet::new();

        for edge in edges {
            let edge_id = relation_identity(&edge);
            if seen_edges.contains(&edge_id) {
                continue;
            }
            for node in &frontier {
                let Some(dst) = edge.destination(node, &q.mode) else {
                    continue;
                };
                if dst.is_empty() {
                    continue;
                }
                let count = per_node_counts.get(node).copied().unwrap_or(0);
                if count >= q.max_edges_per_node {
                    continue;
                }
                if !seen_nodes.contains(dst) && discovered >= q.max_nodes {
                    continue;
                }
                seen_edges.insert(edge_id.clone());
                per_node_counts.insert(node.clone(), count + 1);
                let dst_owned = dst.to_string();
                out.push(edge);
                if !seen_nodes.contains(&dst_owned) {
                    seen_nodes.insert(dst_owned.clone());
                    next_set.insert(dst_owned);
                    discovered += 1;
                }
                break;
            }
            if out.len() >= q.max_edges {
                break 'hops;
            }
        }

        let mut next_frontier: Vec<String> = next_set.into_iter().collect();
        next_frontier.sort();
        frontier = next_frontier;
    }

    // A synchronous fetch or a large last hop may finish without yielding.
    if tokio::time::Instant::now() >= deadline {
        return Err(DomainError::RelationTimeout);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    fn first_edge() -> MemoryRelation {
        MemoryRelation {
            src_node_id: "anchor".into(),
            dst_node_id: "neighbor".into(),
            weight: 1.0,
            ..Default::default()
        }
    }

    async fn check_late_first_fetch(edges: Vec<MemoryRelation>) {
        let query = RelationQuery {
            node_ids: vec!["anchor".into()],
            timeout_ms: 10,
            max_hops: 2,
            ..Default::default()
        };
        let completed = Cell::new(false);
        let read = walk_relations(query, |ids| {
            assert_eq!(ids, ["anchor"], "a late result must not seed another hop");
            async {
                tokio::task::yield_now().await;
                completed.set(true);
                Ok(edges.clone())
            }
        });
        // Start the read before advancing. The next poll sees both the
        // completed read and an elapsed deadline, even on a busy machine.
        let (result, ()) =
            tokio::join!(biased; read, tokio::time::advance(Duration::from_millis(11)));
        assert!(completed.get());
        assert_eq!(result, Err(DomainError::RelationTimeout));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_empty_fetch_is_not_a_successful_traversal() {
        check_late_first_fetch(Vec::new()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_overdue_first_fetch_cannot_start_another_hop() {
        check_late_first_fetch(vec![first_edge()]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_second_hop_never_returns_the_first_hop() {
        let query = RelationQuery {
            node_ids: vec!["anchor".into()],
            timeout_ms: 10,
            max_hops: 2,
            ..Default::default()
        };
        let second_hop = &Cell::new(false);
        let result = walk_relations(query, |ids| async move {
            if ids == ["anchor"] {
                Ok(vec![first_edge()])
            } else {
                assert_eq!(ids, ["neighbor"]);
                second_hop.set(true);
                std::future::pending().await
            }
        })
        .await;
        assert!(second_hop.get());
        assert_eq!(result.unwrap_err(), DomainError::RelationTimeout);
    }
}
