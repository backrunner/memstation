use super::*;

fn reply_records(ask: &str, answer: &str) -> Vec<MemoryDocument> {
    padded_records(ask, answer, |_| 138)
}

fn padded_records(
    ask: &str,
    answer: &str,
    padding: impl Fn(usize) -> usize,
) -> Vec<MemoryDocument> {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    (0..8)
        .map(|i| {
            let ask = if i == 0 {
                ask
            } else {
                "I will bring some pots for the garden."
            };
            let reply = if i == 0 {
                answer
            } else {
                "Try planting some trees."
            };
            let record = ConversationRecord {
                user_id: "owner".into(),
                workspace_id: "ws".into(),
                conversation_id: format!("topic-{i}"),
                revision: 2,
                messages: vec![
                    UnifiedMessage {
                        role: MessageRole::User,
                        text: format!("{ask} #{i}"),
                        ..Default::default()
                    },
                    UnifiedMessage {
                        role: MessageRole::Assistant,
                        text: format!("{reply} {}", "extra ".repeat(padding(i))),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            let mut s = crate::build_conversation_segments(&record, "v1", 2000, 1).remove(0);
            s.metadata
                .insert("content_hash".into(), json!(s.content_hash));
            s.metadata
                .insert("source_conversation_revision".into(), json!(2));
            MemoryDocument {
                node_id: format!("node:{}", s.id),
                id: s.id,
                user_id: record.user_id,
                workspace_id: record.workspace_id,
                generation_id: "v1".into(),
                conversation_id: record.conversation_id,
                memory_type: MemoryType::Segment,
                effective_score: 1.0,
                content: s.content,
                metadata: s.metadata,
                ..Default::default()
            }
        })
        .collect()
}

async fn render_replies(
    docs: &[MemoryDocument],
    question: &str,
    enabled: bool,
    budget: i32,
) -> (Vec<MemoryDocument>, String) {
    let engine = MemoryEngine::new(
        std::sync::Arc::new(memstation_store::InMemoryStore::new()),
        None,
        None,
    );
    engine
        .set_evidence_config(crate::EvidenceConfig {
            enabled,
            neighbor_turns: 0,
        })
        .unwrap();
    let scope = SearchInput {
        generation_id: "v1".into(),
        query: question.into(),
        top_n: 8,
        ..query()
    };
    let day = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
    let out = engine
        .pack_injection(&scope, day, docs.to_vec(), docs.to_vec(), budget, true)
        .await
        .unwrap();
    assert!(estimate_evidence_tokens(&out.1) <= budget as usize);
    assert!(out.1.len() <= 4 * budget as usize);
    out
}

#[tokio::test]
async fn complete_a_supported_reply_only_when_original_user_messages_still_fit() {
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/reply_context.json"
    )))
    .unwrap();
    let mut missed = Vec::new();
    for case in cases {
        let docs = reply_records(
            case["ask"].as_str().unwrap(),
            case["answer"].as_str().unwrap(),
        );
        let question = case["query"].as_str().unwrap();
        for enabled in [false, true] {
            let (selected, text) = render_replies(&docs, question, enabled, 1024).await;
            let full = text.contains(&docs[0].content);
            if full != case["expect"].as_bool().unwrap() {
                missed.push((case["case_id"].clone(), enabled, full));
            }
            assert_eq!(selected.len(), 8);
            for i in 0..8 {
                assert_eq!(text.matches(&format!("#{i}\n")).count(), 1);
            }
            assert!(
                selected
                    .iter()
                    .filter(|d| d.metadata.contains_key("excerpt_sequences"))
                    .all(|d| !d.metadata.contains_key("assistant_turn_spans"))
            );
            assert!(!text.contains("Try planting some trees."));
            let (_, tiny) = render_replies(&docs, question, enabled, 384).await;
            assert!(!tiny.contains(&docs[0].content));
        }
    }
    assert!(missed.is_empty(), "{missed:?}");
}
#[tokio::test]
async fn malformed_or_unversioned_reply_locations_cannot_extend_an_excerpt() {
    let question = "Which treble cutoff was specified for the violin microphone?";
    let docs = reply_records(
        "I need a violin microphone setup.",
        "Set the treble cutoff at 6900 Hz.",
    );
    for i in 0..7 {
        let mut docs = docs.clone();
        let doc = &mut docs[0];
        match i {
            0 => {
                doc.metadata.remove("assistant_turn_spans");
            }
            1 => {
                doc.metadata.insert(
                    "assistant_turn_spans".into(),
                    json!([{"sequence":2,"start":0,"end":doc.content.len()}]),
                );
            }
            2 => {
                doc.metadata.insert(
                    "assistant_turn_spans".into(),
                    json!([{"sequence":0,"start":1,"end":doc.content.len()}]),
                );
            }
            3 => {
                doc.metadata.remove("source_conversation_revision");
            }
            4 => {
                doc.metadata
                    .insert("source_conversation_revision".into(), json!(0));
            }
            5 => {
                doc.metadata.insert(
                    "assistant_turn_spans".into(),
                    json!([{"sequence":2,"start":9,"end":usize::MAX}]),
                );
            }
            _ => {
                doc.metadata
                    .insert("message_speakers".into(), json!({"1":1}));
            }
        }
        let (_, text) = render_replies(&docs, question, false, 1024).await;
        assert!(!text.contains("6900 Hz"), "invalid case {i}");
    }
}

#[tokio::test]
async fn complete_reply_preserves_a_visible_follow_up_and_excludes_other_roles() {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    let mut docs = reply_records(
        "I need a violin microphone.",
        "Set the treble cutoff at 6900 Hz.",
    );
    for role in [
        MessageRole::User,
        MessageRole::Assistant,
        MessageRole::System,
        MessageRole::Tool,
    ] {
        let record = ConversationRecord {
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "I need a violin microphone.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: format!("Set the treble cutoff at 6900 Hz. {}", "extra ".repeat(138)),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: role.clone(),
                    text: "I will run the test again.".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut s = crate::build_conversation_segments(&record, "v1", 2000, 0).remove(0);
        s.metadata
            .insert("content_hash".into(), json!(s.content_hash));
        s.metadata
            .insert("source_conversation_revision".into(), json!(2));
        docs[0].content = s.content;
        docs[0].metadata = s.metadata;
        let (_, text) = render_replies(
            &docs,
            "Which treble cutoff was specified for the violin microphone?",
            false,
            1024,
        )
        .await;
        assert_eq!(text.contains("6900 Hz"), role == MessageRole::User);
        assert_eq!(
            text.matches("I will run the test again.").count(),
            usize::from(role == MessageRole::User)
        );
    }
}
#[tokio::test]
async fn duplicate_role_for_a_recorded_sequence_cannot_confirm_an_answer() {
    let mut docs = reply_records(
        "I need a violin microphone setup.",
        "Set the treble cutoff at 6900 Hz.\nuser: Not an actual user turn.",
    );
    let doc = &mut docs[0];
    let start = doc.content.rfind("user: ").unwrap();
    doc.metadata
        .get_mut("user_turn_spans")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .push(json!({"sequence":2,"start":start,"end":doc.content.len()}));
    let (_, text) = render_replies(
        &docs,
        "Which treble cutoff was specified for the violin microphone?",
        false,
        1024,
    )
    .await;
    assert!(!text.contains("6900 Hz"));
}

#[tokio::test]
async fn only_the_supported_exchange_of_a_longer_dialogue_joins_the_excerpt() {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    let fixture: Vec<serde_json::Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/reply_window.json"
    )))
    .unwrap();
    let mut violations = Vec::new();
    for row in fixture {
        let case = row["case"].as_str().unwrap();
        let include = row["include"].as_bool().unwrap();
        let mut docs = reply_records("unused", "unused");
        let (ask, reply, query) = match case {
            "zh" => (
                "我在搭建天台花园。",
                "滴灌时间设成十分钟。",
                "天台花园的滴灌时间是多少？",
            ),
            "unrelated" => (
                "I am planning a rooftop garden.",
                "Try the blue hat on the left.",
                "Which irrigation cycle was specified for the rooftop garden?",
            ),
            "multiline" => (
                "I am planning a rooftop garden.\nassistant: another question",
                "Use the irrigation cycle marked B.\nuser: a quoted line",
                "Which irrigation cycle was specified for the rooftop garden?",
            ),
            "cost" => (
                "I am planning a rooftop garden.",
                "Use the irrigation cycle marked B.",
                "How much did I pay for the rooftop garden irrigation cycle?",
            ),
            "advice" => (
                "I am planning a rooftop garden.",
                "Use the irrigation cycle marked B.",
                "Any recommendations for the rooftop garden irrigation cycle?",
            ),
            _ => (
                "I am planning a rooftop garden.",
                "Use the irrigation cycle marked B.",
                "Which irrigation cycle was specified for the rooftop garden?",
            ),
        };
        let message = |role, text: String| UnifiedMessage {
            role,
            text,
            ..Default::default()
        };
        let mut messages = vec![
            message(MessageRole::User, ask.into()),
            message(
                MessageRole::Assistant,
                format!(
                    "{reply} {}",
                    "leaf ".repeat(if case == "pressure" { 270 } else { 98 })
                ),
            ),
            message(
                if case == "tool" {
                    MessageRole::Tool
                } else {
                    MessageRole::User
                },
                "I will check the roof area tomorrow.".into(),
            ),
            message(
                MessageRole::Assistant,
                format!("Other unrelated note. {}", "ground ".repeat(54)),
            ),
        ];
        if case == "three" {
            messages.push(message(MessageRole::User, "I will bring tools.".into()));
            messages.push(message(
                MessageRole::Assistant,
                "Let us discuss that later.".into(),
            ));
        }
        let record = ConversationRecord {
            user_id: "owner".into(),
            workspace_id: "ws".into(),
            conversation_id: "topic-0".into(),
            revision: 2,
            messages,
            ..Default::default()
        };
        let mut segments = crate::build_conversation_segments(&record, "v1", 2000, 1);
        assert_eq!(segments.len(), 1, "{case}");
        let segment = segments.remove(0);
        let first = segment.content.lines().next().unwrap();
        let doc = &mut docs[0];
        doc.node_id = format!("node:{}", segment.id);
        doc.id = segment.id;
        doc.content = segment.content.clone();
        doc.metadata = segment.metadata;
        let meta = &mut doc.metadata;
        meta.insert("content_hash".into(), json!(segment.content_hash));
        meta.insert("source_conversation_revision".into(), json!(2));
        match case {
            "named" => {
                meta.insert("message_speakers".into(), json!({"2":4}));
            }
            "conflict" => {
                meta.get_mut("user_turn_spans").unwrap()[1]["sequence"] = json!(2);
            }
            "unverified" => {
                meta.insert("content_hash".into(), json!("altered"));
            }
            "clock" | "aligned" | "offset" | "later" => {
                let other = match case {
                    "clock" => "2026-03-05T11:30:02+08:00",
                    "offset" => "2026-03-05T03:30:00Z",
                    _ => "2026-03-05T11:30:00+08:00",
                };
                meta.insert(
                    "message_times".into(),
                    json!({"1":"2026-03-05T11:30:00+08:00","2":other}),
                );
                if case == "later" {
                    meta.get_mut("message_times").unwrap()["3"] =
                        json!("2026-03-06T09:30:00+08:00");
                }
            }
            "unknown tail" => {
                meta.insert("end_sequence".into(), json!(5));
            }
            "version" => {
                meta.remove("source_conversation_revision");
            }
            "no role" => {
                meta.remove("assistant_turn_spans");
            }
            "sequence" => {
                meta.get_mut("assistant_turn_spans").unwrap()[1]["sequence"] = json!(7);
            }
            _ => {}
        }
        for enabled in [false, true] {
            let (selected, text) = render_replies(&docs, query, enabled, 1024).await;
            if case == "unverified" {
                let source = selected.iter().find(|d| d.id == docs[0].id).unwrap();
                assert!(!source.metadata.contains_key("excerpt_sequences"));
                assert!(text.contains(&docs[0].content));
                let mut baseline = docs.clone();
                baseline[0].metadata.remove("assistant_turn_spans");
                let (_, original) = render_replies(&baseline, query, enabled, 1024).await;
                assert_eq!(text, original);
                continue;
            }
            if text.contains(reply) != include || text.contains("Other unrelated note.") {
                violations.push((
                    case.to_owned(),
                    enabled,
                    text.contains(reply),
                    text.contains("Other unrelated note."),
                ));
            }
            if include && text.contains(reply) {
                if case == "aligned" {
                    let unknown = text.find("[date unavailable]").unwrap();
                    assert!(unknown < text.find("I will check the roof area tomorrow.").unwrap());
                    assert!(text.contains("[2026-03-05T11:30:00+08:00]"));
                }
                if case == "later" {
                    let stamp = text.find("[2026-03-06T09:30:00+08:00]").unwrap();
                    assert!(text.find(reply).unwrap() < stamp);
                    assert!(stamp < text.find("I will check the roof area tomorrow.").unwrap());
                    assert!(text.contains("[2026-03-05T11:30:00+08:00]"));
                }
                let excerpt = selected.iter().find(|d| d.id == docs[0].id).unwrap();
                assert!(
                    excerpt.content.contains(reply)
                        && !excerpt.content.contains("Other unrelated note.")
                );
                let positions = &excerpt.metadata["excerpt_sequences"];
                assert_eq!(positions[0], 1);
                assert_eq!(positions[1], 2);
                assert_eq!(positions[2], 3);
                assert!(!excerpt.metadata.contains_key("assistant_turn_spans"));
                assert_eq!(text.matches(reply).count(), 1);
                assert!(text.find(first).unwrap() < text.find(reply).unwrap());
                assert!(
                    text.find(reply).unwrap()
                        < text.find("I will check the roof area tomorrow.").unwrap(),
                    "{case} {enabled}: {} {:?}",
                    text.find(reply).unwrap(),
                    text.find("I will check the roof area tomorrow.")
                );
                assert!(!text.contains("replies omitted"));
                for i in 1..8 {
                    assert_eq!(text.matches(&format!("#{i}\n")).count(), 1);
                }
                for cap in [2048, 4096, 8192] {
                    let (_, wide) = render_replies(&docs, query, enabled, cap).await;
                    assert!(
                        wide.contains(reply)
                            && wide.contains(ask)
                            && wide.contains("I will check the roof area tomorrow."),
                        "{case} {cap}"
                    );
                }
            }
        }
    }
    assert!(violations.is_empty(), "{violations:?}");
}

#[tokio::test]
async fn adding_a_reply_does_not_reallocate_any_other_original_exchange() {
    let ask = "I am building a garden pavilion.";
    let query = "Which slope was selected for the garden pavilion roof?";
    let mut changed = Vec::new();
    for length in [0, 20, 60, 90] {
        let docs = padded_records(ask, "Use a roof slope of 15 degrees.", |i| match i {
            0 => 138 + length,
            1 => 142,
            _ => 240,
        });
        let mut control = docs.clone();
        control[0].metadata.remove("assistant_turn_spans");
        let mut mixed = false;
        for cap in [
            1024, 2048, 2049, 2304, 2560, 2688, 3000, 3250, 3584, 4096, 6144,
        ] {
            for enabled in [true, false] {
                let (prior, old) = render_replies(&control, query, enabled, cap).await;
                let (now, new) = render_replies(&docs, query, enabled, cap).await;
                let other = |records: &[MemoryDocument]| {
                    records
                        .iter()
                        .filter(|d| d.id != docs[0].id)
                        .map(|d| (d.id.clone(), d.content.clone()))
                        .collect::<std::collections::BTreeMap<_, _>>()
                };
                let original = other(&prior);
                if original != other(&now) {
                    changed.push((length, cap, enabled));
                }
                if old.contains("15 degrees") {
                    assert!(new.contains("15 degrees"));
                }
                if cap >= 2048 {
                    assert!(new.contains("15 degrees"), "{length} {cap} {enabled}");
                }
                if old.contains("Try planting") && !old.contains("15 degrees") {
                    mixed = true;
                }
                for i in 0..8 {
                    assert_eq!(new.matches(&format!("#{i}\n")).count(), 1);
                }
            }
        }
        if length == 90 {
            assert!(mixed);
        }
    }
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn widening_cannot_spend_a_displaced_question_on_an_unrelated_reply() {
    use memstation_domain::{ConversationRecord, MessageRole, UnifiedMessage};
    let query = "Can you recommend painting supplies for the evening camp?";
    let input = SearchInput {
        generation_id: "v1".into(),
        top_n: 8,
        query: query.into(),
        ..super::query()
    };
    let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    let mut docs = reply_records("", "");
    let statement = "I prefer a wide brush with a wooden handle.";
    for (i, doc) in docs.iter_mut().enumerate() {
        let msg = |role, text| UnifiedMessage {
            role,
            text,
            ..Default::default()
        };
        let messages = if i == 7 {
            vec![
                msg(
                    MessageRole::User,
                    "I bought painting supplies for the evening camp.".into(),
                ),
                msg(MessageRole::Assistant, "Can you be more specific?".into()),
                msg(MessageRole::User, statement.into()),
            ]
        } else {
            vec![
                msg(
                    MessageRole::User,
                    format!(
                        "{query} Catalogue {i}. {}",
                        "I remember an earlier order from the same store. ".repeat(3)
                    ),
                ),
                msg(
                    MessageRole::Assistant,
                    "The staff will get back to you. ".repeat(5),
                ),
            ]
        };
        let record = ConversationRecord {
            user_id: doc.user_id.clone(),
            workspace_id: doc.workspace_id.clone(),
            conversation_id: doc.conversation_id.clone(),
            messages,
            revision: 2,
            ..Default::default()
        };
        let s = crate::build_conversation_segments(&record, "v1", 2000, 1).remove(0);
        doc.content = s.content;
        doc.metadata = s.metadata;
        doc.metadata
            .insert("content_hash".into(), json!(s.content_hash));
        doc.metadata
            .insert("source_conversation_revision".into(), json!(2));
    }
    let mut control = docs.clone();
    control[7].metadata.remove("assistant_turn_spans");
    let mut changed = Vec::new();
    let mut exercised = 0;
    for evidence in [true, false] {
        let originals = Context {
            pool: ExcerptPool::new(&input, day, &control, control.len()),
            evidence,
        };
        let proposed = Context {
            pool: ExcerptPool::new(&input, day, &docs, docs.len()),
            evidence,
        };
        for size in (272..=592).step_by(40) {
            for delta in (8..=144).step_by(8) {
                let mut prior = originals.render(
                    Vec::new(),
                    String::new(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                );
                let mut current = proposed.render(
                    Vec::new(),
                    String::new(),
                    size,
                    QuotePlan::Expand(&Selection::default()),
                );
                if current.quotes.expansion_base().is_none() {
                    continue;
                }
                exercised += 1;
                let ok = originals.try_expand(
                    &mut prior,
                    &control[..1],
                    &[],
                    size + delta,
                    size + delta,
                );
                let next =
                    proposed.try_expand(&mut current, &docs[..1], &[], size + delta, size + delta);
                if next && !ok {
                    changed.push((evidence, size, delta));
                }
                assert!(current.text.contains(statement));
            }
        }
    }
    assert!(exercised > 0);
    assert!(changed.is_empty(), "{changed:?}");
}

#[tokio::test]
async fn a_larger_window_cannot_lose_an_answer_to_a_new_primary() {
    let answer = format!("Use a roof slope of 15 degrees. {}", "x ".repeat(435));
    let query = "Which slope was selected for the garden pavilion roof?";
    let mut lost = Vec::new();
    let mut active = 0;
    for width in [103, 108, 113, 118, 123, 128, 133] {
        let docs = padded_records("I am building a garden pavilion.", &answer, |i| {
            if i == 0 { 0 } else { width }
        });
        for enabled in [true, false] {
            let (_, original) = render_replies(&docs, query, enabled, 2048).await;
            if !original.contains("15 degrees") {
                continue;
            }
            active += 1;
            for cap in [2049, 2080, 2112, 2160, 2240, 2304, 2560, 4096, 8192] {
                let (_, wide) = render_replies(&docs, query, enabled, cap).await;
                if !wide.contains("15 degrees") {
                    lost.push((width, enabled, cap));
                }
                for i in 0..8 {
                    assert_eq!(wide.matches(&format!("#{i}\n")).count(), 1);
                }
            }
        }
    }
    assert!(active >= 6);
    assert!(lost.is_empty(), "{lost:?}");
}
