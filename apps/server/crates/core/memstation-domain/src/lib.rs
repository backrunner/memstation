//! Core MemStation domain models, error types, scoring/temporal math, and capability contracts.

pub mod access;
pub mod conversation;
pub mod error;
pub mod gateway;
pub mod ingestion;
pub mod lifecycle;
pub mod memory;
pub mod multimodal;
pub mod tasks;
pub mod temporal;

pub use access::*;
pub use conversation::*;
pub use error::*;
pub use gateway::*;
pub use ingestion::*;
pub use lifecycle::*;
pub use memory::*;
pub use multimodal::*;
pub use tasks::*;
pub use temporal::*;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn parse_rerank_model_preserves_vendor_namespaces_and_tags() {
        let (prov, model) =
            parse_rerank_model("mlx:mlx-community/Qwen3-Reranker-4B-mxfp8").unwrap();
        assert_eq!(prov, Provider::Mlx);
        assert_eq!(model, "mlx-community/Qwen3-Reranker-4B-mxfp8");

        let (prov, model) = parse_rerank_model("openrouter:cohere/rerank-v3.5:nitro").unwrap();
        assert_eq!(prov, Provider::OpenRouter);
        assert_eq!(model, "cohere/rerank-v3.5:nitro");

        assert!(parse_rerank_model("openai:gpt-4o").is_err());
        assert!(parse_rerank_model("mlx:").is_err());
    }

    #[test]
    fn time_decay_and_stale_penalty_match_contract() {
        let now = Utc::now();
        let fresh = time_decay(&MemoryType::Fact, Some(now), 1.0, 1.0, now);
        assert!((fresh - 1.0).abs() < 1e-9);

        let ancient = time_decay(
            &MemoryType::Segment,
            Some(now - Duration::days(365)),
            1.0,
            1.0,
            now,
        );
        assert!((ancient - 0.15).abs() < 1e-9);

        let mut doc = MemoryDocument {
            memory_type: MemoryType::Fact,
            ..Default::default()
        };
        assert_eq!(stale_penalty(&doc, now), 1.0);
        doc.metadata
            .insert("is_superseded".into(), serde_json::Value::Bool(true));
        assert_eq!(stale_penalty(&doc, now), 0.35);
    }

    #[test]
    fn relation_query_normalizes_bounds() {
        let q = RelationQuery {
            max_hops: 99,
            max_edges_per_node: 0,
            max_edges: 9999,
            max_nodes: 0,
            timeout_ms: 5000,
            ..Default::default()
        }
        .normalized();
        assert_eq!(q.max_hops, 4);
        assert_eq!(q.max_edges_per_node, 24);
        assert_eq!(q.max_edges, 1024);
        assert_eq!(q.max_nodes, 128);
        assert_eq!(q.timeout_ms, 1000);
        assert_eq!(q.mode, "neighborhood");
    }

    #[test]
    fn stored_tool_result_roundtrip() {
        let items = vec![ToolResult {
            tool_call_id: "call_1".into(),
            name: "recall_memory".into(),
            output: serde_json::json!({"ok": true}),
        }];
        let payload = stored_tool_result_payload(&items);
        let decoded = decode_stored_tool_result(&payload).unwrap();
        assert_eq!(decoded.tool_call_id, "call_1");
        assert_eq!(decoded.name, "recall_memory");
        assert_eq!(decoded.output, serde_json::json!({"ok": true}));
    }

    #[test]
    fn controlled_fact_facets_topics_and_indexed_text_work_cleanly() {
        assert_eq!(parse_fact_category("  Health "), Some("health"));
        assert_eq!(parse_fact_category("WORK"), Some("work"));
        assert_eq!(parse_fact_category("unknown_facet"), None);

        let topics = normalize_topics(["Food", "peanut allergy", "food", "Kyoto/Trip"]);
        assert_eq!(topics, vec!["food", "peanut_allergy", "kyoto_trip"]);

        let mut meta = std::collections::HashMap::new();
        meta.insert("category".into(), serde_json::json!("health"));
        meta.insert("topics".into(), serde_json::json!(["food", "allergy"]));
        meta.insert("subject".into(), serde_json::json!("Alice"));
        meta.insert("fact_key".into(), serde_json::json!("peanut_allergy"));
        let doc = MemoryDocument {
            id: "f1".into(),
            node_id: "node:fact:f1".into(),
            memory_type: MemoryType::Fact,
            content: "Severely allergic to peanuts.".into(),
            metadata: meta,
            ..Default::default()
        };
        let indexed = indexed_document_text(&doc);
        assert!(indexed.contains("category: health"));
        assert!(indexed.contains("topics: food, allergy"));
        assert!(indexed.contains("subject: Alice"));
        assert!(indexed.contains("key: peanut_allergy"));
        assert!(indexed.ends_with("Severely allergic to peanuts."));
    }
}
