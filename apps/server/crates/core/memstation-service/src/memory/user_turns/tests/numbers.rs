use super::*;

#[test]
fn unrelated_numbers_need_independent_visible_receipts_and_no_link_to_the_topic() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        first: String,
        second: String,
        extra: String,
        reply: String,
        show: bool,
        #[serde(default)]
        change: String,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/related_numbers.json"
    )))
    .unwrap();
    let mut failed = vec![];
    for (i, c) in cases.into_iter().enumerate() {
        let input = SearchInput {
            query: c.query,
            user_id: "u".into(),
            workspace_id: "w".into(),
            include_segments: true,
            top_n: 2,
            ..Default::default()
        };
        let canonical = |d: &mut MemoryDocument| {
            d.id = segment_id(&d.generation_id, &d.conversation_id, 0);
            d.node_id = format!("node:segment:{}", d.id);
        };
        let record = |id: &str, user: &str, reply: &str| {
            let mut d = exchange(user);
            d.partition_id.clear();
            d.conversation_id = id.into();
            d.status = "active".into();
            d.revision = 4;
            canonical(&mut d);
            d.content = format!("user: {user}\nassistant: {reply}");
            d.metadata.insert(
                "assistant_turn_spans".into(),
                json!([{"start":user.len()+7,"end":d.content.len(),"sequence":2}]),
            );
            d.metadata.insert(
                "content_hash".into(),
                json!(hex::encode(Sha256::digest(&d.content))),
            );
            d.metadata.insert("segment_index".into(), json!(0));
            d.metadata
                .insert("injection_bucket".into(), json!("general_search"));
            d.metadata.remove("message_speakers");
            d
        };
        let mut docs = vec![
            record("a", &c.first, "Thank you."),
            record("b", &c.second, "Thank you."),
            record("c", "What about the weather?", "Okay."),
            record("d", "Tell me more.", "Okay."),
            record("e", &c.extra, &c.reply),
        ];
        let mut prior = Selection::default();
        match c.change.as_str() {
            "" => {}
            "untagged" | "hydrated" => {
                docs[4].metadata.remove("injection_bucket");
            }
            "conflicting-bucket" => {
                docs[4]
                    .metadata
                    .insert("injection_bucket".into(), json!("key_memory"));
            }
            "speaker" => {
                docs[4]
                    .metadata
                    .insert("message_speakers".into(), json!({"1":7}));
            }
            "no-revision" => {
                docs[4].metadata.remove("source_conversation_revision");
            }
            "stale" => docs[4].status = "obsolete".into(),
            "other-topic-source" => {
                let mut d = record("e", "The winter coats are here.", "Okay.");
                d.id = "follow".into();
                d.node_id = "next".into();
                docs.push(d);
            }
            "other-generation" => {
                docs[1].generation_id = "v2".into();
                canonical(&mut docs[1]);
            }
            "first-page" => docs.swap(2, 4),
            "required" => prior = Selection::from_positions(vec![4]),
            "private" => docs[4].partition_id = "private".into(),
            "overlap" => {
                docs[4].metadata.insert("overlap_suffix".into(), json!({}));
            }
            "same" => {
                docs[1].conversation_id = "a".into();
                canonical(&mut docs[1]);
            }
            "foreign" => docs[1].user_id = "other".into(),
            "missing" => docs[1].metadata.clear(),
            "bad-ack" => {
                docs[4].metadata.get_mut("assistant_turn_spans").unwrap()[0]["end"] = json!(1);
            }
            "edited-reply" => {
                docs[4].content.push_str(" A new receipt arrived.");
                let hash = hex::encode(Sha256::digest(&docs[4].content));
                docs[4].metadata.insert("content_hash".into(), json!(hash));
            }
            "foreign-revision" => {
                docs[4].revision = 0;
            }
            "trailing-turn" => {
                docs[4].metadata.insert("end_sequence".into(), json!(3));
            }
            "invalid-second" => {
                docs[1]
                    .metadata
                    .insert("message_speakers".into(), json!({"1":1}));
            }
            "reissued" => {
                docs[4].metadata.insert("overlap_prefix".into(), json!({}));
            }
            "bad-secondary" | "assistant-only" => {
                let mut tail = record("e", "Updated my note.", "Okay.");
                tail.id = segment_id("g", "e", 1);
                tail.node_id = format!("node:segment:{}", tail.id);
                tail.metadata.insert("segment_index".into(), json!(1));
                tail.metadata.remove("user_turn_spans");
                if c.change == "assistant-only" {
                    tail.content = "assistant: I updated the amount.".into();
                    tail.metadata.insert(
                        "content_hash".into(),
                        json!(hex::encode(Sha256::digest(&tail.content))),
                    );
                    tail.metadata.insert(
                        "assistant_turn_spans".into(),
                        json!([{"sequence":3,"start":0,"end":tail.content.len()}]),
                    );
                }
                docs.push(tail);
            }
            "two" => {
                let mut other = record("e", "I remember the receipt.", "Okay.");
                other.id = "other".into();
                other.node_id = "tail".into();
                docs.push(other);
            }
            "not-visible" => {
                docs[1] = record(
                    "b",
                    &format!("{} {}", c.second, "more ".repeat(2500)),
                    "Okay.",
                );
            }
            flag => panic!("{flag}"),
        }
        let date = NaiveDate::from_ymd_opt(2026, 5, 14).unwrap();
        let pool = ExcerptPool::new(
            &input,
            date,
            &docs,
            docs.len() - usize::from(c.change == "hydrated"),
        );
        let (text, selected) = pack_turns(
            &pool,
            &[],
            "",
            &EvidenceOptions::default(),
            QuotePlan::Expand(&prior),
        );
        // Widening must not confuse the room originally reserved for a
        // withheld line with an actual visible, protected user turn.
        if !c.show {
            for plan in [QuotePlan::Retain(&selected), QuotePlan::Expand(&selected)] {
                let (larger, positions) =
                    pack_turns(&pool, &[], "", &EvidenceOptions::default(), plan);
                assert!(!larger.contains(&c.extra), "{i}");
                assert_eq!(positions.visible, selected.visible);
            }
        }
        let records = pool.views(&selected);
        if text.contains(&c.extra) != c.show
            || records.iter().any(|d| d.content.contains(&c.extra)) != c.show
            || !text.contains(&c.first)
        {
            failed.push((i, c.change, c.show, text.contains(&c.extra)));
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}
