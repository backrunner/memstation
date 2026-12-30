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

#[test]
fn excerpt_limits_charge_the_first_stamp_only_once() {
    let data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/excerpt_groups.json"
    ))
    .unwrap();
    let budget = &data["budget"];
    let message = |key: &str| (MessageRole::User, budget[key].as_str().unwrap());
    for keys in [vec!["shortest"], vec!["spaced"], vec!["shortest", "next"]] {
        let messages: Vec<_> = keys.iter().map(|key| message(key)).collect();
        let mut docs = segments(&messages, 512, 0);
        docs[0]
            .metadata
            .insert("session_started_at".into(), json!("1970-01-01T00:00:00Z"));
        let pack = |base: &str, bytes, tokens| {
            pack_supplemental_turns(
                &input(),
                &docs,
                &[],
                base,
                &EvidenceOptions {
                    max_bytes: bytes,
                    max_estimated_tokens: tokens,
                    ..Default::default()
                },
            )
        };
        let (all, views) = pack("", 1024, 512);
        assert_eq!(all.matches("session date unavailable").count(), 1);
        assert_eq!(
            views[0].metadata["excerpt_sequences"]
                .as_array()
                .unwrap()
                .len(),
            messages.len()
        );
        assert_eq!(pack("", all.len(), 0).0, all);
        assert_ne!(pack("", all.len() - 1, 0).0, all);

        // Make the word limit bind independently of the byte limit.
        let base = "x ".repeat(all.len());
        let limit = estimate_evidence_tokens(&format!("{base}{all}"));
        assert_eq!(pack(&base, 4096, limit).0, all);
        assert_ne!(pack(&base, 4096, limit - 1).0, all);
    }
}

#[test]
fn expensive_first_turn_does_not_hide_a_shorter_match() {
    let data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/excerpt_groups.json"
    ))
    .unwrap();
    let case = &data["budget"];
    let short = case["shortest"].as_str().unwrap();
    let long = case["long"].as_str().unwrap();
    let docs = segments(
        &[(MessageRole::User, long), (MessageRole::User, short)],
        512,
        0,
    );
    let base = "x ".repeat(200);
    let (text, views) = pack_supplemental_turns(
        &input(),
        &docs,
        &[],
        &base,
        &EvidenceOptions {
            max_bytes: 2048,
            max_estimated_tokens: 440,
            ..Default::default()
        },
    );
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([2]));
    assert!(text.contains(short));
    assert!(!text.contains(long));
}
