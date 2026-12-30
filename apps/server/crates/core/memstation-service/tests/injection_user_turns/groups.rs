use super::*;

#[test]
fn excerpt_grouping_preserves_revision_identity_and_numbering() {
    let case: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/excerpt_groups.json"
    ))
    .unwrap();
    let document = |id: &str, field: &str, conversation: &str, revision: i64| {
        let mut item = segments(
            &[(MessageRole::User, case[field].as_str().unwrap())],
            512,
            0,
        )
        .remove(0);
        item.id = id.into();
        item.node_id = id.into();
        item.conversation_id = conversation.into();
        item.metadata
            .insert("source_conversation_revision".into(), json!(revision));
        item.metadata
            .insert("message_speakers".into(), json!({"1": 2}));
        item.metadata.insert(
            "message_times".into(),
            json!({"1": "2026-04-02T14:26:00+08:00"}),
        );
        item
    };
    let mut excluded = document("outside", "excluded", "outside", 1);
    excluded.generation_id.push('x');
    let pool = [
        document("first", "initial", "same", 7),
        document("overlap", "duplicate", "same", 7),
        document("revised", "revision", "same", 8),
        document("different", "other", "another", 7),
        excluded,
    ];
    let (text, views) =
        pack_supplemental_turns(&input(), &pool, &[], "", &EvidenceOptions::default());
    assert_eq!(
        json!(views.iter().map(|v| &v.id).collect::<Vec<_>>()),
        case["expected"]
    );
    assert!(
        views
            .iter()
            .all(|v| v.metadata["excerpt_sequences"] == json!([1]))
    );
    for s in case["speakers"].as_array().unwrap() {
        assert_eq!(text.matches(s.as_str().unwrap()).count(), 1);
    }
    assert_eq!(text.matches("14:26:00+08:00").count(), 3);
    assert_eq!(text.matches(case["initial"].as_str().unwrap()).count(), 1);
    assert!(!text.contains(case["excluded"].as_str().unwrap()));
    let opts = EvidenceOptions {
        max_bytes: text.len(),
        max_estimated_tokens: estimate_evidence_tokens(&text),
        ..Default::default()
    };
    let (exact, _) = pack_supplemental_turns(&input(), &pool, &[], "", &opts);
    assert_eq!(exact, text);
    let (tight, _) = pack_supplemental_turns(
        &input(),
        &pool,
        &[],
        "",
        &EvidenceOptions {
            max_bytes: text.len() - 1,
            ..opts
        },
    );
    assert!(tight.len() < text.len());
    let (tail, remaining) =
        pack_supplemental_turns(&input(), &pool, &pool[..1], "", &EvidenceOptions::default());
    assert_eq!(remaining.len(), 2);
    assert!(!tail.contains("C1-P2"));
    assert!(tail.contains("C2-P2") && tail.contains("C3-P2"));
}
