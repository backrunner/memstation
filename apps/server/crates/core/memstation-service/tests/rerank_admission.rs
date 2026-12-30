//! Contracts for channel order, borrowed records and the exact submitted payload.

use async_trait::async_trait;
use memstation_domain::{
    DomainResult, MemoryDocument, MemoryType, RerankInput, RerankResult, SearchInput,
};
use memstation_service::Reranker;
use memstation_service::memory::{
    RerankConfig, SearchCandidate, balance_rerank_channels, rerank_candidates,
};
use serde_json::Value;
use std::sync::Mutex;

fn fixture() -> (Vec<SearchCandidate>, Value) {
    let data: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/rerank_channels.json"
    ))
    .unwrap();
    let rows = data["channels"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, x)| SearchCandidate {
            document: MemoryDocument {
                node_id: x[0].as_str().unwrap().into(),
                content: x[1].as_str().unwrap().into(),
                memory_type: MemoryType::Segment,
                ..Default::default()
            },
            preliminary_score: 1.0 - (i as f64) / 100.0,
            base_semantic_score: x[2].as_f64().unwrap(),
            keyword_score: x[3].as_f64().unwrap(),
            entity_score: x[4].as_f64().unwrap(),
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        })
        .collect();
    (rows, data)
}

fn is_original(row: &SearchCandidate, candidates: &[SearchCandidate]) -> bool {
    candidates
        .iter()
        .any(|candidate| std::ptr::eq(row, candidate))
}

#[test]
fn ordered_views_retain_the_original_documents() {
    let (mut input, data) = fixture();
    let ordered = balance_rerank_channels(&input, 3);
    let ids: Vec<_> = ordered
        .iter()
        .map(|c| c.document.node_id.as_str())
        .collect();
    assert_eq!(serde_json::json!(ids), data["order"]);
    assert_eq!(ordered[3].document.content, " cotton ");
    let mut retained = ordered.iter().all(|c| is_original(c, &input));
    for i in 0..64 {
        let mut item = input[i % 4].clone();
        item.document.node_id = format!("record-{i}");
        item.document.conversation_id = format!("session-{}", i / 2);
        if i % 3 != 0 {
            item.document.memory_type = MemoryType::Fact;
        }
        input.push(item);
    }
    for limit in [1, 3, 11, 12, 16, 50, 100] {
        let selection = balance_rerank_channels(&input, limit);
        assert!(!selection.is_empty());
        retained &= selection.iter().all(|c| is_original(c, &input));
    }
    assert!(retained, "admission copied full memory documents");
}

#[derive(Default)]
struct Recorder(Mutex<Vec<RerankInput>>);

#[async_trait]
impl Reranker for Recorder {
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        let results = input
            .documents
            .iter()
            .enumerate()
            .map(|(index, d)| RerankResult {
                document_id: d.id.clone(),
                index,
                score: 1.0 / ((index + 1) as f64),
            })
            .collect();
        self.0.lock().unwrap().push(input);
        Ok(results)
    }
}

#[tokio::test]
async fn blank_and_duplicate_rows_do_not_change_the_payload() {
    let (input, data) = fixture();
    for stages in 1..=2 {
        let recorder = Recorder::default();
        let cfg = RerankConfig {
            model: "first".into(),
            stage2_model: if stages == 2 {
                "second".into()
            } else {
                String::new()
            },
            cascade_top_k: 2,
            min_candidates: 3,
            max_candidates: 3,
            ..Default::default()
        };
        let query = SearchInput {
            user_id: "reader".into(),
            workspace_id: "desk".into(),
            top_n: 2,
            query: data["query"].as_str().unwrap().into(),
            ..Default::default()
        };
        let (_, _, diag) = rerank_candidates(Some(&recorder), &cfg, &query, &input).await;
        let calls = recorder.0.lock().unwrap();
        assert_eq!(diag.status, "applied");
        assert_eq!(calls.len(), stages);
        assert_eq!(diag.candidates, 3);
        assert_eq!(diag.admission.query_scored.submitted, 3);
        assert_eq!(
            diag.input_bytes,
            data["text"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().len())
                .sum::<usize>()
        );
        for (stage, call) in calls.iter().enumerate() {
            assert_eq!(call.query, query.query);
            assert_eq!(call.top_n, 3 - stage);
            assert_eq!(call.documents.len(), call.top_n);
            for (i, item) in call.documents.iter().enumerate() {
                assert_eq!(item.id, data["order"][i]);
                assert_eq!(item.text, data["text"][i]);
            }
        }
    }
}
