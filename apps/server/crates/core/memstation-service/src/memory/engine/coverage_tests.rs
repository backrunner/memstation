use super::*;
use memstation_domain::{SourceRef, SourceSpan};
use memstation_store::InMemoryStore;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../../tests/eval/testdata/turn_coverage.json"
    ))
    .unwrap()
}
fn doc(id: &str, kind: MemoryType, score: f64) -> MemoryDocument {
    MemoryDocument {
        id: id.into(),
        node_id: id.into(),
        user_id: "requester".into(),
        workspace_id: "desk".into(),
        generation_id: "gen".into(),
        conversation_id: "revisioned".into(),
        memory_type: kind,
        status: "active".into(),
        effective_score: score,
        content: id.into(),
        metadata: HashMap::from([("source_conversation_revision".into(), json!(5))]),
        ..Default::default()
    }
}
fn segment(id: &str, bounds: &Value, score: f64) -> MemoryDocument {
    let mut row = doc(id, MemoryType::Segment, score);
    row.metadata
        .insert("start_sequence".into(), bounds[0].clone());
    row.metadata
        .insert("end_sequence".into(), bounds[1].clone());
    row
}
fn keeps(prefix: &[MemoryDocument], candidate: MemoryDocument) -> bool {
    let mut pool = prefix.to_vec();
    while pool.len() < 5 {
        pool.push(doc(&format!("p-{}", pool.len()), MemoryType::Summary, 1.0))
    }
    for i in 0..4 {
        pool.push(doc(&format!("h-{i}"), MemoryType::Summary, 0.9));
    }
    pool.push(candidate);
    pool.push(doc("alternative", MemoryType::Summary, 0.55));
    let (selected, _) = split_ranked_pool(pool, 10, "", true);
    assert_eq!(selected.len(), 10);
    selected.last().unwrap().id == "target"
}

#[test]
fn turn_coverage_requires_the_entire_original_range() {
    let mut errors = Vec::new();
    for case in fixture()["selection"].as_array().unwrap() {
        if case["case"] == "untrusted bounds" {
            continue;
        }
        let mut prefix: Vec<_> = case["ranges"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, x)| segment(&format!("source-{i}"), x, 1.0))
            .collect();
        if case["partial"] == true {
            prefix[0].source_refs.push(SourceRef {
                workspace_id: "desk".into(),
                message_id: "message".into(),
                revision: 1,
                part_index: 0,
                span: Some(SourceSpan { start: 1, end: 4 }),
            });
        }
        let mut next = segment("target", &case["candidate"], 0.8);
        if case["other_revision"] == true {
            next.metadata
                .insert("source_conversation_revision".into(), json!(6));
        }
        if keeps(&prefix, next) != case["keep"].as_bool().unwrap() {
            errors.push(case["case"].clone());
        }
    }
    assert!(errors.is_empty(), "false coverage decisions {errors:?}");
}

#[test]
fn turn_coverage_validates_bounds_without_overflow() {
    let value = fixture();
    let case = value["selection"].as_array().unwrap().last().unwrap();
    assert!(keeps(
        &[segment("untrusted", &case["ranges"][0], 1.)],
        segment("target", &case["candidate"], 0.8)
    ));
}

#[test]
fn turn_coverage_duplicate_quotes_refer_to_the_same_revision() {
    let quote = |name: &str, rev: i32, score: f64| {
        let mut d = doc(name, MemoryType::Fact, score);
        d.metadata
            .insert("source_conversation_revision".into(), json!(rev));
        d.metadata.insert(
            "source_quotes".into(),
            json!([{"sequence_num":3},{"sequence_num":3}]),
        );
        d
    };
    let target = quote("target", 5, 0.8);
    let raw = segment("raw", &json!([1, 4]), 1.);
    assert!(keeps(&[raw.clone(), quote("other", 4, 1.)], target.clone()));
    assert!(!keeps(&[raw, quote("duplicate", 5, 1.)], target.clone()));
    assert!(keeps(
        &[
            segment("different", &json!([4, 5]), 1.),
            quote("once", 5, 1.)
        ],
        target
    ));
}
#[tokio::test]
async fn turn_coverage_expands_only_matching_positions() {
    let store = Arc::new(InMemoryStore::new());
    let value = fixture();
    let cases = value["anchors"].as_array().unwrap();
    for c in cases {
        let mut d = doc(c["case"].as_str().unwrap(), MemoryType::Fact, 1.);
        d.metadata
            .insert("source_conversation_revision".into(), c["revision"].clone());
        d.metadata.insert(
            "source_quotes".into(),
            json!([{"sequence_num":c["sequence"]}]),
        );
        store.store_document(d).await.unwrap();
    }
    let engine = MemoryEngine::new(store, None, None);
    let input = SearchInput {
        user_id: "requester".into(),
        workspace_id: "desk".into(),
        generation_id: "gen".into(),
        include_segments: true,
        include_conversation: true,
        ..Default::default()
    };
    let (_, boost, _) = engine
        .expand_conversation_candidates(
            &input,
            &HashMap::from([("source".into(), 1.)]),
            vec![segment("source", &json!([1, 120]), 1.)],
        )
        .await
        .unwrap();
    let misses: Vec<_> = cases
        .iter()
        .filter(|c| boost.get(c["case"].as_str().unwrap()).copied() != c["score"].as_f64())
        .map(|c| c["case"].clone())
        .collect();
    assert!(misses.is_empty(), "unexpected grounding {misses:?}");
}
