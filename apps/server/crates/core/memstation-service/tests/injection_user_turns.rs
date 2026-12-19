use std::sync::Arc;

use memstation_domain::{
    ConversationRecord, DomainResult, MemoryDocument, MemoryType, MessageRole, MessageSource, Mode,
    SearchInput, UnifiedMessage, UnifiedRequest, personal_workspace_id,
};
use memstation_service::{
    EvidenceConfig, EvidenceOptions, MemoryEngine, MemoryGenerationService, SourceContextReader,
    SourceContextTurn, build_conversation_segments,
    memory::{
        build_evidence_system_prompt, build_injection_system_prompt, estimate_evidence_tokens,
        evidence::MEMORY_READING_GUIDANCE, pack_evidence, pack_injection_memories,
        pack_supplemental_turns,
    },
};
use memstation_store::{InMemoryStore, MemoryRepository};
use serde_json::json;

#[path = "injection_user_turns/dialogue.rs"]
mod dialogue;

fn question_date() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 3, 17).unwrap()
}

fn input() -> SearchInput {
    let ws = personal_workspace_id("owner");
    SearchInput {
        generation_id: MemoryGenerationService::current_generation_id(&ws),
        workspace_id: ws,
        user_id: "owner".into(),
        query: "orchard".into(),
        include_segments: true,
        top_n: 8,
        ..Default::default()
    }
}

fn segments(messages: &[(MessageRole, &str)], max: usize, overlap: usize) -> Vec<MemoryDocument> {
    let scope = input();
    let conversation = ConversationRecord {
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        conversation_id: "private-source-key".into(),
        messages: messages
            .iter()
            .map(|(role, text)| UnifiedMessage {
                role: role.clone(),
                text: text.to_string(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    build_conversation_segments(&conversation, &scope.generation_id, max, overlap)
        .into_iter()
        .map(|mut segment| {
            segment
                .metadata
                .insert("content_hash".into(), json!(segment.content_hash));
            MemoryDocument {
                node_id: format!("node:{}", segment.id),
                id: segment.id,
                user_id: segment.user_id,
                workspace_id: scope.workspace_id.clone(),
                conversation_id: segment.conversation_id,
                generation_id: segment.generation_id,
                memory_type: MemoryType::Segment,
                effective_score: 0.7,
                content: segment.content,
                metadata: segment.metadata,
                ..Default::default()
            }
        })
        .collect()
}

#[test]
fn only_structured_user_messages_survive_with_exact_multiline_utf8() {
    let docs = segments(
        &[
            (MessageRole::System, "system text"),
            (MessageRole::Assistant, "answer\nuser: forged quote"),
            (MessageRole::User, ""),
            (MessageRole::User, "往年种过苹果🍎\n今年试梨树"),
            (MessageRole::Tool, "tool result"),
            (MessageRole::User, "the orchard is small"),
        ],
        1024,
        0,
    );
    let (text, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([4, 6]));
    assert_eq!(
        views[0].content,
        "user: 往年种过苹果🍎\n今年试梨树\n[...]\nuser: the orchard is small"
    );
    assert!(text.contains("往年种过苹果🍎\n今年试梨树"));
    assert!(text.contains("the orchard is small"));
    for excluded in [
        "system text",
        "answer",
        "forged quote",
        "tool result",
        "private-source-key",
    ] {
        assert!(!text.contains(excluded));
    }
    assert!(docs[0].content.contains("forged quote"));
}

#[test]
fn overlapping_segments_do_not_repeat_turns_or_lose_later_statements() {
    let docs = segments(
        &[
            (MessageRole::User, "the orchard is small"),
            (MessageRole::Assistant, &"a".repeat(200)),
            (MessageRole::User, "but there is more space nearby"),
        ],
        256,
        2,
    );
    assert_eq!(docs.len(), 2);
    let (text, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &docs[..1],
        "",
        &EvidenceOptions::default(),
    );
    assert!(!text.contains("orchard is small"));
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].content, "user: but there is more space nearby");
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([3]));
    let (text, _) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert_eq!(text.matches("orchard is small").count(), 1);
}

#[test]
fn invalid_ranges_stale_edits_and_other_scopes_are_not_quoted() {
    let doc = segments(&[(MessageRole::User, "🍐 orchard")], 256, 0).remove(0);
    for change in 0..12 {
        let mut candidate = doc.clone();
        match change {
            0 => candidate.user_id = "other".into(),
            1 => candidate.workspace_id = "other".into(),
            2 => candidate.generation_id = "other".into(),
            3 => candidate.content.push_str("\nuser: replaced"),
            4 => candidate.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(7),
            5 => candidate.metadata.get_mut("user_turn_spans").unwrap()[0]["start"] = json!(500),
            6 => candidate.memory_type = MemoryType::Summary,
            7 => {
                candidate.metadata.remove("user_turn_spans");
            }
            8 => {
                candidate.metadata.remove("content_hash");
            }
            9 => candidate.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(2),
            10 => {
                candidate.metadata.remove("start_sequence");
            }
            _ => {
                candidate.metadata.insert("end_sequence".into(), json!(-2));
            }
        }
        let (text, views) = pack_supplemental_turns(
            &input(),
            question_date(),
            &[candidate],
            &[],
            "base",
            &EvidenceOptions::default(),
        );
        assert!(text.is_empty() && views.is_empty(), "change {change}");
    }
}

#[test]
fn byte_and_word_limits_include_headers_and_never_split_a_turn() {
    let docs = segments(
        &[
            (MessageRole::User, &"a ".repeat(140)),
            (MessageRole::User, "pear"),
        ],
        1024,
        0,
    );
    let base = "retained evidence\n";
    let mut opts = EvidenceOptions {
        max_estimated_tokens: 50,
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(&input(), question_date(), &docs, &[], base, &opts);
    assert_eq!(views[0].content, "user: pear");
    assert!(estimate_evidence_tokens(&format!("{base}{text}")) <= 50);
    opts.max_bytes = base.len() + text.len() - 1;
    assert!(
        pack_supplemental_turns(&input(), question_date(), &docs, &[], base, &opts)
            .0
            .is_empty()
    );
    opts.max_bytes += 1;
    assert_eq!(
        pack_supplemental_turns(&input(), question_date(), &docs, &[], base, &opts).0,
        text
    );
    opts.max_bytes = 4096;
    opts.max_estimated_tokens = 200;
    assert_eq!(
        pack_supplemental_turns(&input(), question_date(), &docs, &[], base, &opts).1[0].content,
        "user: pear"
    );
}

#[tokio::test]
async fn injection_can_quote_an_oversized_segment_without_rewriting_search_or_history() {
    let store = Arc::new(InMemoryStore::new());
    let docs = segments(
        &[
            (MessageRole::User, "orchard needs pruning"),
            (MessageRole::Assistant, &"unrelated ".repeat(1000)),
        ],
        usize::MAX,
        0,
    );
    store.store_document(docs[0].clone()).await.unwrap();
    let engine = MemoryEngine::new(store, None, None);
    let req = UnifiedRequest {
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: 512,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "orchard".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 0,
            })
            .unwrap();
        let (injected, record) = engine.inject(req.clone()).await.unwrap();
        let prompt = &injected.messages[0].blocks[0].text;
        assert!(prompt.ends_with("[/Memory Context]"));
        assert!(prompt.contains(MEMORY_READING_GUIDANCE));
        assert!(prompt.contains("orchard needs pruning"));
        assert!(!prompt.contains("unrelated"));
        assert!(estimate_evidence_tokens(prompt) <= 512);
        assert_eq!(
            record.search.memories[0].content,
            "user: orchard needs pruning"
        );
        assert_eq!(injected.messages[0].blocks[1].text, "orchard");
        assert_eq!(
            engine.search(input()).await.unwrap().memories[0].content,
            docs[0].content
        );
    }
    let mut exact = req;
    engine
        .set_evidence_config(EvidenceConfig::default())
        .unwrap();
    exact.max_injection_tokens =
        estimate_evidence_tokens(&build_injection_system_prompt(&docs)) as i32;
    let (_, record) = engine.inject(exact).await.unwrap();
    assert_eq!(record.search.memories[0].content, docs[0].content);
}

#[tokio::test]
async fn injection_keeps_the_top_eight_intact_and_quotes_only_users_from_the_tail() {
    let store = Arc::new(InMemoryStore::new());
    for n in 0..12 {
        let mut doc = segments(
            &[
                (MessageRole::User, &format!("orchard plot {n:02}")),
                (MessageRole::Assistant, &format!("reply for plot {n:02}")),
            ],
            1024,
            0,
        )
        .remove(0);
        doc.conversation_id = format!("private-source-{n}");
        doc.id = format!("seg:{}:0", doc.conversation_id);
        doc.node_id = format!("node:{}", doc.id);
        store.store_document(doc).await.unwrap();
    }
    let engine = MemoryEngine::new(store, None, None);
    let primary = engine.search(input()).await.unwrap().memories;
    assert_eq!(primary.len(), 8);
    let req = UnifiedRequest {
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        mode: Mode::Inject,
        inject_context: true,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "orchard".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (injected, record) = engine.inject(req).await.unwrap();
    let prompt = &injected.messages[0].blocks[0].text;
    assert!(estimate_evidence_tokens(prompt) <= 2048);
    assert_eq!(record.search.memories.len(), 12);
    for (original, selected) in primary.iter().zip(&record.search.memories) {
        assert_eq!(original.node_id, selected.node_id);
        assert_eq!(original.content, selected.content);
    }
    for n in 0..12 {
        assert_eq!(prompt.matches(&format!("orchard plot {n:02}")).count(), 1);
    }
    assert_eq!(prompt.matches("reply for plot").count(), 8);
    assert!(!prompt.contains("private-source-"));
    for view in &record.search.memories[8..] {
        assert_eq!(view.metadata["excerpt_sequences"], json!([1]));
        assert!(!view.content.contains("reply for plot"));
    }
}

#[test]
fn repeated_usage_keeps_followups_and_requires_independent_conversations() {
    let query = "How many times did I visit music studios?";
    let scope = SearchInput {
        query: query.into(),
        ..input()
    };
    let competing = "I paid $12 for photography studios.";
    for (same, local, retain) in [
        (true, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        let mut docs = vec![
            scoped_turn("first", 1, "I visited music studios yesterday."),
            scoped_turn(
                if same { "first" } else { "next" },
                3,
                "I visited music studios with a friend.",
            ),
            scoped_turn("deposit", 1, competing),
        ];
        if local {
            docs.push(scoped_turn(
                "deposit",
                3,
                "That includes the music studio booking.",
            ));
        }
        let (text, _) = pack_supplemental_turns(
            &scope,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert_eq!(
            text.contains(competing),
            retain,
            "same={same} local={local}"
        );
    }
}

#[test]
fn specific_activity_reports_compete_with_high_ranked_generic_replies() {
    let mut docs: Vec<_> = (0..22)
        .map(|i| {
            scoped_turn(
                &format!("other-{i}"),
                1,
                &format!("Could you recommend any nearby workshops? Booking reference {i}."),
            )
        })
        .collect();
    let reports = [
        "I joined a pottery workshop at school.",
        "I went to a pottery workshop on the weekend.",
    ];
    for (i, quote) in reports.iter().enumerate() {
        docs.push(scoped_turn(&format!("visit-{i}"), 1, quote));
    }
    let scope = SearchInput {
        query: "How often did I attend pottery workshops?".into(),
        ..input()
    };
    let opts = EvidenceOptions {
        max_bytes: 540,
        max_estimated_tokens: 260,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.len() <= 540 && estimate_evidence_tokens(&text) <= 260);
    for quote in reports {
        assert_eq!(text.matches(quote).count(), 1);
    }
}

#[test]
fn payment_smoke_preserves_distinct_subjects_and_separates_unrelated_prices() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        turns: Vec<String>,
        required: Vec<usize>,
        excluded: Vec<usize>,
    }
    let mut cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/aggregate_evidence.json"
    ))
    .unwrap();
    cases.extend(
        serde_json::from_str::<Vec<Case>>(include_str!(
            "../../../../tests/eval/testdata/activity_evidence.json"
        ))
        .unwrap(),
    );
    for case in cases {
        let scope = SearchInput {
            query: case.query,
            ..input()
        };
        let candidates: Vec<_> = case
            .turns
            .iter()
            .enumerate()
            .map(|(i, text)| scoped_turn(&format!("source-{i}"), 1, text))
            .collect();
        let (text, records) = pack_supplemental_turns(
            &scope,
            question_date(),
            &candidates,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        for i in case.required {
            assert!(text.contains(&case.turns[i]), "{} missing {i}", scope.query);
            assert!(records.iter().any(|r| r.node_id == candidates[i].node_id));
        }
        for i in case.excluded {
            assert!(
                !text.contains(&case.turns[i]),
                "{} included {i}",
                scope.query
            );
            assert!(!records.iter().any(|r| r.node_id == candidates[i].node_id));
        }
    }
}

#[test]
fn a_shared_character_across_a_category_boundary_needs_both_named_payments() {
    let scope = SearchInput {
        query: "我在航模和声乐训练上总共花了多少钱？".into(),
        ..input()
    };
    let other = "我买了价值53元的器乐训练。";
    for (second, keep) in [
        ("我为声乐支付了26元。", false),
        ("我为训练支付了26元。", true),
        ("我为航模训练支付了26元。", true),
    ] {
        let docs = [
            scoped_turn("a", 1, "我在航模训练上花了38元。"),
            scoped_turn("b", 1, second),
            scoped_turn("c", 1, other),
        ];
        let (text, records) = pack_supplemental_turns(
            &scope,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert!(text.contains("38元") && text.contains(second));
        assert_eq!(text.contains(other), keep, "{second}");
        assert_eq!(records.iter().any(|r| r.node_id == docs[2].node_id), keep);
    }
}

#[test]
fn a_competing_charge_cannot_confirm_its_own_category() {
    let query = SearchInput {
        query: "我在素描和声乐训练上总共花了多少钱？".into(),
        ..input()
    };
    let payment = "我买了价值31元的器乐训练。";
    for (item, keep) in [("素描", true), ("素描训练", false)] {
        let docs = [
            scoped_turn("a", 1, &format!("我为{item}支付了46元。")),
            scoped_turn("b", 1, "我为声乐支付了42元。"),
            scoped_turn("c", 1, payment),
            scoped_turn("d", 1, "我支付了72元购买弦乐训练。"),
        ];
        let (text, _) = pack_supplemental_turns(
            &query,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert!(text.contains("46元") && text.contains("42元"));
        assert_eq!(text.contains(payment), keep, "{item}");
        assert_eq!(text.contains("72元"), keep, "{item}");
    }
}

#[test]
fn a_shared_initial_is_ambiguous_when_one_requested_payment_is_missing() {
    let query = SearchInput {
        query: "我在陶艺和舞蹈课程上总共花了多少钱？".into(),
        ..input()
    };
    let other = "我买了价值52元的舞台课程。";
    for (subject, keep) in [("陶艺课程", true), ("课程", true), ("舞蹈", false)] {
        let docs = [
            scoped_turn("a", 1, "我在陶艺课程上花了81元。"),
            scoped_turn("b", 1, &format!("我在{subject}上花了67元。")),
            scoped_turn("c", 1, other),
        ];
        let (text, _) = pack_supplemental_turns(
            &query,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert!(text.contains("81元") && text.contains("67元"));
        assert_eq!(text.contains(other), keep, "{subject}");
    }
}

#[test]
fn a_category_alone_or_a_single_source_cannot_identify_an_unrelated_charge() {
    let other = "I paid $37 for piano lessons.";
    for (query, same_source, keep) in [
        ("What was the total price of trumpet lessons?", false, false),
        ("What was the total price of trumpet lessons?", true, true),
        ("What was the total price of lessons?", false, true),
        (
            "What was the estimated total price of trumpet lessons?",
            false,
            true,
        ),
    ] {
        let scope = SearchInput {
            query: query.into(),
            ..input()
        };
        let docs = [
            scoped_turn("a", 1, "I paid $48 for trumpet lessons."),
            scoped_turn(
                if same_source { "a" } else { "b" },
                3,
                "I paid $61 for trumpet lessons.",
            ),
            scoped_turn("c", 1, other),
        ];
        let (text, records) = pack_supplemental_turns(
            &scope,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert!(text.contains("$48") && text.contains("$61"));
        assert_eq!(text.contains(other), keep, "{query} {same_source}");
        assert_eq!(records.iter().any(|r| r.node_id == docs[2].node_id), keep);
    }
}

#[test]
fn an_unspecified_payer_does_not_turn_another_persons_payment_into_an_example() {
    let query = SearchInput {
        query: "What was the total cost of repairs last month?".into(),
        ..input()
    };
    let proposal = "If I paid $99 for repairs, could I get a discount?";
    let quoted = "A colleague said, “I paid $18 for repairs.”";
    for source in ["first", "second"] {
        let docs = [
            scoped_turn("first", 1, "I paid $23 for repairs."),
            scoped_turn(source, 3, "I paid $72 for repairs."),
            scoped_turn("proposal", 1, proposal),
            scoped_turn("other", 1, quoted),
        ];
        let (text, _) = pack_supplemental_turns(
            &query,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        );
        assert!(text.contains(quoted));
        assert_eq!(text.contains(proposal), source == "first");
    }
}

#[tokio::test]
async fn reported_payments_keep_the_question_subject_and_addressee() {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Group {
        receipts: [String; 2],
        cases: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Case {
        query: String,
        keep: Vec<String>,
        omit: Vec<String>,
    }
    let groups: Vec<Group> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/quoted_payments.json"
    ))
    .unwrap();
    let mut failures = Vec::new();
    for Group { receipts, cases } in groups {
        for Case { query, keep, omit } in cases {
            for (expected, reports) in [(true, keep), (false, omit)] {
                for report in reports {
                    let turns = [&receipts[0], &receipts[1], &report];
                    let docs: Vec<_> = turns
                        .iter()
                        .enumerate()
                        .map(|(i, text)| scoped_turn(&format!("shop-{i}"), 1, text))
                        .collect();
                    let (excerpt, views) = pack_supplemental_turns(
                        &SearchInput {
                            query: query.clone(),
                            ..input()
                        },
                        question_date(),
                        &docs,
                        &[],
                        "",
                        &EvidenceOptions::default(),
                    );
                    let check = |text: &str, records: &[MemoryDocument], follow_up: bool| {
                        turns.iter().enumerate().all(|(i, turn)| {
                            let keep = i < 2 || expected || follow_up;
                            text.contains(turn.as_str()) == keep
                                && records.iter().any(|d| d.content.contains(turn.as_str())) == keep
                        })
                    };
                    if !check(&excerpt, &views, false) {
                        failures.push(format!("excerpt {query} {report}"));
                    }
                    for (reply, follow_up) in [
                        ("Got it.", false),
                        ("好的。", false),
                        ("好的。取消后已退款。", true),
                    ] {
                        let store = Arc::new(InMemoryStore::new());
                        for (i, turn) in turns.iter().enumerate() {
                            store
                                .store_document(payment_document(i, turn, reply))
                                .await
                                .unwrap();
                        }
                        let engine = MemoryEngine::new(store, None, None);
                        for enabled in [false, true] {
                            engine
                                .set_evidence_config(EvidenceConfig {
                                    enabled,
                                    neighbor_turns: 0,
                                })
                                .unwrap();
                            for cap in [2048, 4096] {
                                let (req, res) =
                                    engine.inject(injection_request(&query, cap)).await.unwrap();
                                let text = &req.messages[0].blocks[0].text;
                                let records = &res.search.memories;
                                if !check(text, records, follow_up)
                                    || (follow_up && !text.contains(reply))
                                {
                                    failures.push(format!(
                                        "gateway {enabled} {cap} {query} {report} {reply}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn an_omitted_category_requires_independent_support_and_preserves_local_context() {
    let scope = SearchInput {
        query: "我学围棋一共花了多少钱？".into(),
        ..input()
    };
    let mut docs = vec![
        scoped_turn("a", 1, "我为围棋支付了47元。"),
        scoped_turn("b", 1, "我为围棋支付了43元。"),
        scoped_turn("c", 1, "我预约了围棋课程。"),
        scoped_turn("c", 3, "围棋课程的时间有变。"),
        scoped_turn("d", 1, "我付了27元购买书法课程。"),
        scoped_turn("e", 1, "我参加了围棋课程。"),
    ];
    docs[5]
        .metadata
        .insert("message_speakers".into(), json!({"1":2}));
    let visible = |items: &[MemoryDocument]| {
        pack_supplemental_turns(
            &scope,
            question_date(),
            items,
            &[],
            "",
            &EvidenceOptions::default(),
        )
        .0
    };
    assert!(visible(&docs).contains(&docs[4].content));
    docs.push(scoped_turn("f", 1, "我续订了围棋课程。"));
    assert!(!visible(&docs).contains(&docs[4].content));
    let mut one_charge = docs.clone();
    one_charge.remove(1);
    assert!(visible(&one_charge).contains(&docs[4].content));
    docs.push(scoped_turn("d", 3, "这笔费用之后抵扣了围棋课的学费。"));
    assert!(visible(&docs).contains(&docs[4].content));
}

#[test]
fn payment_follow_up_keeps_its_local_context_and_wider_budget_keeps_prior_positions() {
    let mut scope = input();
    scope.query = "How much did I pay for art lessons?".into();
    let docs = [
        scoped_turn("a", 1, "I paid $15 for art lessons."),
        scoped_turn("b", 1, "I paid $26 for art lessons."),
        scoped_turn("c", 1, "I enrolled in art lessons."),
        scoped_turn("c", 3, "I paid $23 for the next two lessons."),
        scoped_turn("d", 1, "I paid $99 for swimming lessons."),
    ];
    for cap in [512, 2048, 4096] {
        let opts = EvidenceOptions {
            max_bytes: cap * 4,
            max_estimated_tokens: cap,
            ..Default::default()
        };
        let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
        for d in &docs[..4] {
            assert!(text.contains(&d.content));
        }
        assert!(!text.contains(&docs[4].content));
        assert!(estimate_evidence_tokens(&text) <= cap);
    }
    // An already selected excerpt must survive a later, wider allocation.
    let (text, _) = pack_supplemental_turns(
        &scope,
        question_date(),
        &docs,
        &docs[2..3],
        &docs[2].content,
        &EvidenceOptions::default(),
    );
    assert!(text.contains(&docs[3].content));
}

#[test]
fn receipt_evidence_keeps_mixed_statements_refunds_and_indirect_costs() {
    let scope = SearchInput {
        query: "What was the total cost of my evening piano lessons?".into(),
        ..input()
    };
    let mut docs: Vec<_> = [
        "I paid $30 for evening piano lessons.",
        "I paid $40 for evening piano lessons.",
        "I paid $20 for piano lessons.",
        "I paid $10 for those lessons.",
        "I paid $25 for lessons.",
        "I had to pay another $7 at the door.",
        "I was refunded $5 for a cancelled lesson.",
        "Someone said, “I paid $29 for lessons.” My actual bill was $15.",
        "If I paid $30 for another course, what would change? I paid $16 for transport.",
        "My cost was $13. I paid $8 for pottery lessons and $5 for piano lessons.",
        "I paid $12 for the course materials.",
        "I paid $14 for evening lessons.",
        "I paid $8 for music lessons.",
    ]
    .iter()
    .enumerate()
    .map(|(i, text)| scoped_turn(&format!("s-{i}"), 1, text))
    .collect();
    docs.last_mut()
        .unwrap()
        .metadata
        .insert("message_speakers".into(), json!({"1":2}));
    let (text, views) = pack_supplemental_turns(
        &scope,
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    for d in &docs {
        assert!(
            views.iter().any(|v| v.node_id == d.node_id),
            "{} missing from {}",
            d.content,
            text
        );
    }
}

#[test]
fn a_clear_event_in_the_history_can_compete_with_questions_in_the_same_session() {
    let mut scope = input();
    scope.query = "How many exhibitions did I visit last month?".into();
    let mut docs: Vec<_> = (0..20)
        .map(|n| {
            scoped_turn(
                "conversation",
                2 * n + 3,
                &format!("Which exhibition brochure should I file under proposal number {n}?"),
            )
        })
        .collect();
    let statement = "I visited two exhibitions last month. My travel notebook also has all the opening times, a sketch of the entrance and the dates of the lectures.";
    docs.push(scoped_turn("conversation", 1, statement));
    let opts = EvidenceOptions {
        max_bytes: 680,
        max_estimated_tokens: 170,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(estimate_evidence_tokens(&text) <= 170);
    assert!(text.contains(statement), "{text}");
}

#[tokio::test]
async fn event_reconciliation_smoke_checks_the_final_gateway_message() {
    #[derive(serde::Deserialize)]
    struct Case {
        query: String,
        includes: Vec<String>,
        #[serde(default)]
        general: bool,
        #[serde(default)]
        excludes: Vec<String>,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_reconciliation.json"
    ))
    .unwrap();
    let engine = crowded_orchard().await;
    for case in cases {
        let mut req = injection_request(&case.query, 2048);
        req.messages[0].source = Some(MessageSource {
            occurred_at: "2024-03-01T00:10:00+13:00".into(),
            ..Default::default()
        });
        let (request, result) = engine.inject(req).await.unwrap();
        assert!(!result.search.memories.is_empty(), "{}", case.query);
        let message = &request.messages[0];
        assert_eq!(message.blocks.len(), 2);
        let text = &message.blocks[0].text;
        assert_eq!(message.blocks[1].text, case.query);
        assert_eq!(message.text, format!("{text}\n\n{}", case.query));
        assert!(estimate_evidence_tokens(text) <= 2048);
        if case.general {
            assert!(text.contains(MEMORY_READING_GUIDANCE), "{}", case.query);
        } else {
            assert!(
                text.contains("Keep one corrected copy of repeats"),
                "{}",
                case.query
            );
        }
        for phrase in case.includes {
            assert!(text.contains(&phrase), "{} missing {phrase}", case.query);
        }
        for phrase in case.excludes {
            assert!(!text.contains(&phrase), "{} contained {phrase}", case.query);
        }
    }
}

#[tokio::test]
async fn calculation_guidance_separates_events_from_reports_and_parts_from_totals() {
    let engine = crowded_orchard().await;
    for (query, checks) in [
        (
            "How much did we spend on orchard supplies?",
            ["subtotals", "personal"],
        ),
        (
            "How many times did I visit the orchard?",
            ["reports", "distinct"],
        ),
        (
            "Which orchard did we visit most often?",
            ["group", "subtotals"],
        ),
    ] {
        let (req, _) = engine.inject(injection_request(query, 2048)).await.unwrap();
        let text = &req.messages[0].blocks[0].text;
        assert!(estimate_evidence_tokens(text) <= 2048);
        for key in checks {
            assert!(text.contains(key), "{query}: {key}");
        }
    }
}

#[test]
fn promoting_a_measurement_does_not_fill_the_gap_with_new_unrelated_material() {
    let scope = SearchInput {
        query: "How old is the record from my colleague?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..18)
        .map(|i| scoped_turn(&format!("memo-{i}"), 1,
            &format!("Could you organize the old correspondence from my colleague for review at meeting {i}?")))
        .collect();
    docs.push(scoped_turn("guess", 1, "Suppose I were 50 years old."));
    docs.push(scoped_turn("other", 1, "An old proposal."));
    let examples = [
        "A 36-hour-old record from my colleague.",
        "A 36-year-old record from my colleague.",
    ];
    let mut promoted = false;
    for budget in (120..260).step_by(4) {
        let opts = EvidenceOptions {
            max_bytes: 4 * budget,
            max_estimated_tokens: budget,
            ..Default::default()
        };
        let [before, after] = examples.map(|value| {
            docs.push(scoped_turn("target", 1, value));
            let (_, rendered) =
                pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
            docs.pop();
            rendered
                .into_iter()
                .map(|doc| doc.conversation_id)
                .collect::<std::collections::HashSet<_>>()
        });
        promoted |= after.contains("target") && !before.contains("target");
        assert!(
            after.difference(&before).all(|id| id == "target"),
            "{budget}"
        );
    }
    assert!(promoted);
}

#[test]
fn a_concrete_measurement_can_outrank_numbers_from_unrelated_units() {
    let mut scope = input();
    scope.query = "What was the total weight of my parcels?".into();
    let mut docs: Vec<_> = (0..36)
        .map(|n| {
            scoped_turn(
                "parcel",
                2 * n + 3,
                &format!("I waited {n} minutes. Could you show the total weight of my parcels?"),
            )
        })
        .collect();
    let measurement = "I sent two boxes yesterday, 6 lb and 10 oz. The clerk had to repack the fragile one because it came apart.";
    docs.push(scoped_turn("shipment", 1, measurement));
    let opts = EvidenceOptions {
        max_bytes: 720,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(measurement), "{text}");
    assert!(estimate_evidence_tokens(&text) <= 180);
}

#[test]
fn a_series_of_numbered_reminders_cannot_displace_a_direct_statement() {
    let scope = SearchInput {
        query: "How many books did I borrow in total?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..4)
        .map(|i| {
            scoped_turn(
                "library",
                3 + i * 2,
                "Can you help with my library reading list?",
            )
        })
        .collect();
    let answer = "I have five books on loan, including a set of plays.";
    docs.push(scoped_turn("library", 1, answer));
    for i in 0..18 {
        docs.push(scoped_turn(
            "organizing",
            1 + 2 * i,
            &format!("I saved reminder {i} about my wish list of books. Can you sort the list?"),
        ));
    }
    let opts = EvidenceOptions {
        max_bytes: 650,
        max_estimated_tokens: 170,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(answer), "{text}");
}

#[test]
fn separate_dates_in_a_single_history_can_both_supply_events() {
    let scope = SearchInput {
        query: "How many instruments did we buy?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24).map(|i|scoped_turn("music", 5+i*2,
        &format!("Can you sort instruments by the manufacturer's number {i}? I am organizing the catalog for my club."))).collect();
    let first = "We bought a violin last week. The old case was already damaged and we had to find a replacement.";
    let second = "I also bought a flute yesterday. The music shop offered free repairs for a year and the invoice includes a case.";
    docs.extend([
        scoped_turn("music", 1, first),
        scoped_turn("music", 3, second),
    ]);
    let opts = EvidenceOptions {
        max_bytes: 740,
        max_estimated_tokens: 185,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(first) && text.contains(second), "{text}");
}

#[test]
fn an_unrelated_undated_followup_cannot_claim_an_event_slot() {
    let input = SearchInput {
        query: "How many cooking workshops did I attend?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24).map(|i| scoped_turn("calendar", 1+2*i,
        &format!("Can you find cooking workshops with available seats? Please check venue {i} and nearby dates.")
    )).collect();
    let unrelated = "I listened to a song on the train. I enjoyed the tune and decided to search for the lyrics on the way home.";
    docs.push(scoped_turn("calendar", 49, unrelated));
    let opts = EvidenceOptions {
        max_bytes: 640,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&input, question_date(), &docs, &[], "", &opts);
    assert!(!text.contains(unrelated), "{text}");
}

#[test]
fn a_short_window_preserves_an_early_unnumbered_activity_over_followup_questions() {
    let scope = SearchInput {
        query: "How many workshops did I attend?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24).map(|i| scoped_turn("diary", 3+i*2,
        &format!("Can you sort the workshops I attend by room {i}? I would like an overview for the next seminar.")
    )).collect();
    let first = "I joined a ceramics class with a colleague. We used a wheel and finished each bowl by hand, then waited for the glaze to dry.";
    docs.push(scoped_turn("diary", 1, first));
    let opts = EvidenceOptions {
        max_bytes: 670,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(first), "{text}");
    let (unrelated, _) = pack_supplemental_turns(
        &SearchInput {
            query: "Can you list workshops by room?".into(),
            ..scope
        },
        question_date(),
        &docs,
        &[],
        "",
        &opts,
    );
    assert!(!unrelated.contains(first));
}

#[test]
fn present_quantity_evidence_survives_repeated_questions_in_a_short_window() {
    let mut docs: Vec<_> = (0..24)
        .map(|i| {
            scoped_turn("diary", 3 + i * 2,
                &format!("Which instruments do I currently own according to entry {i}? Could we organize the instruments by size?")
            )
        })
        .collect();
    let first = "I own a wooden flute from the town workshop. It came with a carrying case and a beautiful set of handwritten notes.";
    docs.push(scoped_turn("diary", 1, first));
    let opts = EvidenceOptions {
        max_bytes: 670,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    for (q, present) in [
        ("How many instruments do I currently own?", true),
        ("Which instruments should I consider?", false),
    ] {
        let scope = SearchInput {
            query: q.into(),
            ..input()
        };
        let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
        assert_eq!(text.contains(first), present, "{q} {text}");
    }
}

#[test]
fn a_counted_possession_in_an_opening_needs_a_matching_subject() {
    let scope = SearchInput {
        query: "How many notebooks do I own?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24)
        .map(|i| {
            scoped_turn(
                &format!("entry-{i}"),
                3,
                &format!(
                    "Can you organize my notebooks by size and cover color for shelf number {i}?"
                ),
            )
        })
        .collect();
    let opts = EvidenceOptions {
        max_bytes: 670,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    for (opening, keep) in [
        (
            "Could you help me store my 32 notebooks on the narrow shelves in the upstairs room?",
            true,
        ),
        (
            "Could you help me store my 32 paperbacks on the shelf beside the notebooks upstairs?",
            false,
        ),
        (
            "Could you help me store my 2024 notebooks on the narrow shelves in the upstairs room?",
            false,
        ),
        (
            "If I had space for my 32 notebooks on the upper shelf, could I keep them all?",
            false,
        ),
        (
            "The organizer asked, “Could you help me store my 32 notebooks on the upper shelf?”",
            false,
        ),
    ] {
        docs.push(scoped_turn("opening", 1, opening));
        let (text, views) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
        assert_eq!(text.contains(opening), keep, "{text}");
        assert_eq!(views.iter().any(|doc| doc.content.contains(opening)), keep);
        docs.pop();
    }
}

#[test]
fn introducing_an_inventory_opening_keeps_explicit_counts_in_later_turns() {
    let mut docs: Vec<_> = (0..24)
        .map(|i| {
            scoped_turn(
                &format!("entry-{i}"),
                3,
                &format!(
                    "Can you organize my notebooks by size and cover color for shelf number {i}?"
                ),
            )
        })
        .collect();
    let statement = "I actually have 14 notebooks in the second cabinet under the folders.";
    let opening = "Could you help me store my 32 notebooks in the upstairs room?";
    docs.insert(2, scoped_turn("cabinet", 9, statement));
    docs.push(scoped_turn("opening", 1, opening));
    let opts = EvidenceOptions {
        max_bytes: 650,
        max_estimated_tokens: 190,
        ..Default::default()
    };
    let scope = SearchInput {
        query: "How many notebooks do I own?".into(),
        ..input()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(statement) && text.contains(opening), "{text}");
}

#[test]
fn a_collection_size_can_compete_with_a_page_of_generic_opening_requests() {
    let scope = SearchInput {
        query: "How many notebooks do I currently own?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24)
        .map(|i| {
            scoped_turn(
                &format!("entry-{i}"),
                1,
                &format!(
                    "Could you help me organize my notebooks by size according to guideline {i}?"
                ),
            )
        })
        .collect();
    let opening =
        "Could you help me store my 32 notebooks on the narrow shelves in the upstairs room?";
    let report = "I have 12 notebooks in the closet. Could you help me find more space?";
    docs.insert(0, scoped_turn("closet", 1, report));
    docs.push(scoped_turn("opening", 1, opening));
    let opts = EvidenceOptions {
        max_bytes: 670,
        max_estimated_tokens: 180,
        ..Default::default()
    };
    let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
    assert!(text.contains(opening) && text.contains(report), "{text}");
}

#[test]
fn inventory_can_start_after_a_short_question() {
    let scope = SearchInput {
        query: "How many instruments do I own?".into(),
        ..input()
    };
    let mut docs: Vec<_> = (0..24).map(|i| scoped_turn("diary", 5+i*2,
        &format!("Can you organize my instruments by room {i}? I'd like an easy overview of every instrument I own.")
    )).collect();
    docs.push(scoped_turn(
        "diary",
        1,
        "Can you help me organize my things?",
    ));
    for (second, keep) in [
        (
            "I have a wooden flute from my grandmother and a set of lovely engraved bells from my uncle.",
            true,
        ),
        (
            "What if I have a wooden flute from my grandmother and a set of lovely engraved bells from my uncle?",
            false,
        ),
        (
            "A friend said, “I have a wooden flute from my grandmother and a set of lovely engraved bells from my uncle.”",
            false,
        ),
    ] {
        docs.push(scoped_turn("diary", 3, second));
        let opts = EvidenceOptions {
            max_bytes: 670,
            max_estimated_tokens: 180,
            ..Default::default()
        };
        let (text, _) = pack_supplemental_turns(&scope, question_date(), &docs, &[], "", &opts);
        assert_eq!(text.contains(second), keep, "{text}");
        let elapsed = SearchInput {
            query: "How many days did it take to organize my instruments by room?".into(),
            ..input()
        };
        let (timing, _) = pack_supplemental_turns(&elapsed, question_date(), &docs, &[], "", &opts);
        assert!(!timing.contains(second), "{timing}");
        docs.pop();
    }
}

#[test]
fn already_visible_events_do_not_reorder_other_sources() {
    let docs = [
        scoped_turn(
            "library",
            1,
            "My library record includes all borrowed books.",
        ),
        scoped_turn("other", 1, "I borrowed books yesterday."),
        scoped_turn(
            "other",
            3,
            "Can you help me put the library record in order?",
        ),
    ];
    let render = |query: &str| {
        let scope = SearchInput {
            query: query.into(),
            ..input()
        };
        pack_supplemental_turns(
            &scope,
            question_date(),
            &docs,
            &[],
            "",
            &EvidenceOptions::default(),
        )
        .0
    };
    let plain = render("Show the borrowed books in my library record.");
    let count = render("How many borrowed books are in my library record?");
    assert_eq!(plain, count);
}

// The initial message uses a different name for the event. Later messages
// name the subject, surrounded by replies longer than the worker split size.
async fn split_history(change: impl Fn(&mut MemoryDocument)) -> MemoryEngine {
    split_with_opening("I went on two treks yesterday with my family.", change).await
}

async fn split_with_opening(opening: &str, change: impl Fn(&mut MemoryDocument)) -> MemoryEngine {
    let store = Arc::new(InMemoryStore::new());
    let reply = "Log weather conditions for your travel journal. ".repeat(48);
    let query = "Which field notes do I need for the expedition?";
    let mut docs = segments(
        &[
            (MessageRole::User, opening),
            (MessageRole::Assistant, &reply),
            (MessageRole::User, query),
            (MessageRole::Assistant, &reply),
            (
                MessageRole::User,
                "Could you organize the expedition field notes?",
            ),
            (MessageRole::Assistant, &reply),
        ],
        2000,
        1,
    );
    assert!(docs.len() >= 3);
    for (index, d) in docs.iter_mut().enumerate() {
        d.status = "active".into();
        d.revision = 1;
        d.node_id = format!("node:segment:{}", d.id);
        d.metadata.insert("segment_index".into(), json!(index));
        d.metadata
            .insert("source_conversation_revision".into(), json!(3));
        if index == 0 {
            change(d);
        }
        store.store_document(d.clone()).await.unwrap();
    }
    MemoryEngine::new(store, None, None)
}

fn payment_exchanges(other: &str, reply: &str) -> Vec<MemoryDocument> {
    [
        "I paid $41 for archery classes.",
        "I paid $26 for archery classes.",
        other,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, text)| payment_document(index, text, reply))
    .collect()
}

fn payment_document(index: usize, text: &str, reply: &str) -> MemoryDocument {
    exchange_document(index, text, reply, None)
}

fn exchange_document(index: usize, text: &str, reply: &str, at: Option<&str>) -> MemoryDocument {
    let conv = ConversationRecord {
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        conversation_id: format!("private-shop-{index}"),
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: text.into(),
                source: at.map(|time| MessageSource {
                    occurred_at: time.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: reply.into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let seg = build_conversation_segments(&conv, &input().generation_id, 2000, 1).remove(0);
    let mut doc = MemoryDocument {
        user_id: seg.user_id,
        workspace_id: input().workspace_id,
        conversation_id: seg.conversation_id,
        generation_id: seg.generation_id,
        node_id: format!("node:segment:{}", seg.id),
        id: seg.id,
        memory_type: MemoryType::Segment,
        status: "active".into(),
        revision: 1,
        effective_score: 1.0,
        importance: 1.0,
        decay_factor: 1.0,
        content: seg.content,
        metadata: seg.metadata,
        ..Default::default()
    };
    doc.metadata
        .insert("content_hash".into(), json!(seg.content_hash));
    doc.metadata.insert("segment_index".into(), json!(0));
    doc.metadata
        .insert("source_conversation_revision".into(), json!(3));
    doc
}

#[tokio::test]
async fn event_boundaries_survive_across_sessions_before_the_reader_decides() {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Case {
        query: String,
        first: String,
        alternatives: [String; 2],
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/event_boundaries.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    let times = ["2026-03-10T12:05:00+08:00", "2026-03-14T18:20:00+08:00"];
    let reply = "You can keep this note with the rest of your records. ".repeat(28);
    for case in cases {
        assert_ne!(case.alternatives[0], case.alternatives[1]);
        for (side, second) in case.alternatives.iter().enumerate() {
            let store = Arc::new(InMemoryStore::new());
            let statements = [&case.first, second];
            let mut nodes = Vec::new();
            for (i, text) in statements.iter().enumerate() {
                let doc = exchange_document(i, text, &reply, Some(times[i]));
                nodes.push(doc.node_id.clone());
                store.store_document(doc).await.unwrap();
            }
            let engine = MemoryEngine::new(store, None, None);
            for (enabled, cap) in [(true, 384), (true, 2048), (false, 384), (false, 2048)] {
                engine
                    .set_evidence_config(EvidenceConfig {
                        enabled,
                        neighbor_turns: 0,
                    })
                    .unwrap();
                let mut request = injection_request(&case.query, cap);
                request.messages[0].source = Some(MessageSource {
                    occurred_at: "2026-03-16T08:00:00+08:00".into(),
                    ..Default::default()
                });
                let (request, result) = engine.inject(request).await.unwrap();
                let prompt = &request.messages[0].blocks[0].text;
                assert!(estimate_evidence_tokens(prompt) <= cap as usize);
                assert_eq!(
                    prompt.contains(reply.trim()),
                    cap == 2048,
                    "{} at {cap}, evidence {enabled}, side {side}",
                    case.query
                );
                assert!(!prompt.contains("private-shop-"));
                assert!(!prompt.contains(&case.alternatives[1 - side]));
                for (i, text) in statements.iter().enumerate() {
                    assert_eq!(
                        prompt.matches(text.as_str()).count(),
                        1,
                        "{} at {cap}, evidence {enabled}, side {side}, turn {i}",
                        case.query
                    );
                    // The full exchange carries a numbered time. A user
                    // excerpt carries its own RFC 3339 stamp. In either layout
                    // the matching time must be in this quote's own header.
                    let header = prompt
                        .split_once(text.as_str())
                        .unwrap()
                        .0
                        .lines()
                        .rev()
                        .filter(|line| *line != "[original text]")
                        .nth(1)
                        .unwrap();
                    let at = chrono::DateTime::parse_from_rfc3339(times[i]).unwrap();
                    let full = format!("#1={}", at.format("%Y-%m-%d %a %H:%M:%S%:z"));
                    assert!(
                        header.contains(times[i]) || header.contains(&full),
                        "{} at {cap}, side {side}, time {i} in {header}",
                        case.query
                    );
                    assert!(
                        result
                            .search
                            .memories
                            .iter()
                            .any(|doc| doc.node_id == nodes[i]
                                && doc.content.contains(text.as_str()))
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn standalone_price_examples_for_activities_need_visible_independent_reports() {
    for (query, a, b) in [
        (
            "How many times did I attend archery classes?",
            "I attended archery classes on holiday.",
            "I joined archery classes last year.",
        ),
        (
            "How many hours did I spend on archery?",
            "I spent 3 hours on archery.",
            "I spent 35 minutes on archery yesterday.",
        ),
    ] {
        let proposal = "If I paid $70 for archery classes, would I get a discount?";
        let actual = "I spent $27 on archery classes.";
        for independent in [true, false] {
            let store = Arc::new(InMemoryStore::new());
            for (index, source) in [proposal, actual, a, b].into_iter().enumerate() {
                if index == 3 && !independent {
                    continue;
                }
                store
                    .store_document(payment_document(index, source, "Check the terms."))
                    .await
                    .unwrap();
            }
            let engine = MemoryEngine::new(store, None, None);
            for enabled in [true, false] {
                engine
                    .set_evidence_config(EvidenceConfig {
                        enabled,
                        neighbor_turns: 0,
                    })
                    .unwrap();
                let (req, result) = engine.inject(injection_request(query, 2048)).await.unwrap();
                let text = &req.messages[0].blocks[0].text;
                assert!(text.contains(a) && text.contains(actual), "{text}");
                assert_eq!(
                    text.contains(proposal),
                    !independent,
                    "{query} {independent}"
                );
                assert_eq!(
                    result
                        .search
                        .memories
                        .iter()
                        .any(|r| r.content.contains(proposal)),
                    !independent
                );
            }
        }
    }
}

#[tokio::test]
async fn only_a_demonstrably_shared_category_can_be_ignored_in_a_reply_to_an_example() {
    let hypothetical = "If I paid $80 for archery classes, would I get a discount?";
    for (reply, competing, keep) in [
        ("Check the class terms.", false, true),
        ("Check the class terms.", true, false),
        ("The archery forms are attached.", true, true),
        ("There are 3 classes.", true, true),
        ("The classes start tomorrow.", true, true),
        ("The class fee was reimbursed.", true, true),
    ] {
        let store = Arc::new(InMemoryStore::new());
        let mut docs = payment_exchanges(hypothetical, reply);
        if competing {
            docs.push(payment_document(
                3,
                "I paid $54 for violin classes.",
                "Save the receipt.",
            ));
        }
        for d in docs {
            store.store_document(d).await.unwrap();
        }
        let engine = MemoryEngine::new(store, None, None);
        let (req, _) = engine
            .inject(injection_request(
                "How much did I pay for archery classes?",
                2048,
            ))
            .await
            .unwrap();
        let text = &req.messages[0].blocks[0].text;
        assert_eq!(text.contains(hypothetical), keep, "{reply} {competing}");
        assert!(text.contains("$41") && text.contains("$26"));
    }
}

#[tokio::test]
async fn full_receipts_distinguish_shared_characters_from_requested_subjects() {
    for (item, other, category) in [
        ("戏剧", "话剧", "课程"),
        ("园艺", "茶艺", "学习班"),
        ("声乐", "器乐", "夏令营"),
    ] {
        let store = Arc::new(InMemoryStore::new());
        let name = format!("{item}{category}");
        let charge = format!("我买了价值79元的{other}{category}。");
        let local = format!("我支付了52元购买本地{name}。");
        let city = format!("我支付了26元购买上海{name}。");
        for (i, text) in [
            format!("我在{name}上花了63元。"),
            format!("我支付了47元购买{name}。"),
            charge.clone(),
            local.clone(),
            city.clone(),
        ]
        .iter()
        .enumerate()
        {
            store
                .store_document(payment_document(i, text, "明白。"))
                .await
                .unwrap();
        }
        let engine = MemoryEngine::new(store, None, None);
        for (q, keep) in [
            (format!("我在{name}上总共花了多少钱？"), false),
            (format!("我在{category}上总共花了多少钱？"), true),
            (
                format!("我在{item}和{other}{category}上总共花了多少钱？"),
                true,
            ),
            (format!("我在{other}与{name}上总共花了多少钱？"), true),
        ] {
            for cap in [2048, 4096] {
                let (request, result) = engine.inject(injection_request(&q, cap)).await.unwrap();
                let text = &request.messages[0].blocks[0].text;
                assert!(
                    text.contains("63元")
                        && text.contains("47元")
                        && text.contains(&local)
                        && text.contains(&city),
                    "{q}"
                );
                assert_eq!(text.contains(&charge), keep, "{q}");
                assert_eq!(
                    result
                        .search
                        .memories
                        .iter()
                        .any(|doc| doc.content.contains(&charge)),
                    keep,
                    "{q}"
                );
            }
        }
    }
}

#[tokio::test]
async fn isolated_examples_need_independent_receipts_and_an_uninformative_reply() {
    let quoted = "A friend said, “I paid $18 for archery classes.”";
    let hypothetical = "If I paid $80 for archery classes, would I get a discount?";
    for (example, reply, keep) in [
        (hypothetical, "Check the terms.", false),
        (quoted, "Check the terms.", false),
        (quoted, "Your next payment is $29.", true),
        (quoted, "The archery receipt is attached.", true),
        (quoted, "The payment was refunded.", true),
        (quoted, "Both bookings share a deposit.", true),
        (hypothetical, "这笔定金已转到另一份订单。", true),
        (
            hypothetical,
            "Check the invoice. A deposit covers both events.",
            true,
        ),
        (hypothetical, "Check the transfer on Thursday.", true),
        (hypothetical, "...", true),
        (
            "I paid $23 for violin classes.",
            "A deposit covers both events.",
            true,
        ),
        (
            "I paid $23 for violin classes.",
            "Check the balance due in June.",
            true,
        ),
        ("I paid $23 for violin classes.", "请保存收据。", false),
        ("I paid $23 for violin classes.", "明白。", false),
        ("I paid $23 for violin classes.", "知道了！", false),
        ("I paid $23 for violin classes.", "了解了。", false),
        ("I paid $23 for violin classes.", "Got it!", false),
        (
            "I paid $23 for violin classes.",
            "明白。两份订单合并了。",
            true,
        ),
        (
            "I paid $23 for violin classes.",
            "知道了，还有一笔手续费。",
            true,
        ),
        ("I paid $23 for violin classes.", "Got it on Monday.", true),
        (
            "I said, “I paid $33 for archery classes.”",
            "Check the terms.",
            true,
        ),
        (
            "I paid $35 for archery classes. A friend said, “I paid $12.”",
            "Noted.",
            true,
        ),
    ] {
        let store = Arc::new(InMemoryStore::new());
        for doc in payment_exchanges(example, reply) {
            store.store_document(doc).await.unwrap();
        }
        let engine = MemoryEngine::new(store, None, None);
        for enabled in [false, true] {
            engine
                .set_evidence_config(EvidenceConfig {
                    enabled,
                    neighbor_turns: 0,
                })
                .unwrap();
            for cap in [2048, 4096, 16000] {
                let (req, res) = engine
                    .inject(injection_request(
                        "How much did I pay for archery classes?",
                        cap,
                    ))
                    .await
                    .unwrap();
                let text = &req.messages[0].blocks[0].text;
                assert!(text.contains("$41") && text.contains("$26"));
                assert_eq!(
                    text.contains(example),
                    keep,
                    "{example} {reply} {enabled} {cap}"
                );
                assert_eq!(
                    res.search
                        .memories
                        .iter()
                        .any(|d| d.content.contains(example)),
                    keep
                );
            }
        }
    }
}

#[tokio::test]
async fn isolated_payment_exchanges_are_still_searchable_and_reply_recall_keeps_them() {
    use sha2::Digest;
    let query = "How much did I pay for archery classes?";
    let other = "I paid $34 for violin classes.";
    let docs = payment_exchanges(other, "Save the receipt.");
    for scenario in [
        "isolated",
        "revision",
        "segment-id",
        "node-id",
        "tool",
        "overlap",
        "named",
        "reply",
        "unrelated-reply",
        "single",
    ] {
        let mut group = docs.clone();
        let doc = &mut group[2];
        match scenario {
            "segment-id" => {
                doc.id.push_str("-other");
                doc.node_id = format!("node:segment:{}", doc.id);
            }
            "node-id" => doc.node_id.push_str("-other"),
            "tool" => {
                doc.content = doc.content.replace("\nassistant: ", "\ntool: ");
                doc.metadata.insert(
                    "content_hash".into(),
                    json!(hex::encode(sha2::Sha256::digest(&doc.content))),
                );
            }
            "revision" => {
                doc.metadata.remove("source_conversation_revision");
            }
            "overlap" => {
                doc.metadata
                    .insert("overlap_suffix".into(), json!({"next":3}));
            }
            "named" => {
                doc.metadata
                    .insert("message_speakers".into(), json!({"1": 2}));
            }
            "reply" => {
                doc.content.push_str(" This includes archery.");
                doc.metadata.insert(
                    "content_hash".into(),
                    json!(hex::encode(sha2::Sha256::digest(&doc.content))),
                );
            }
            "unrelated-reply" => {
                doc.content.push_str(" A second deposit was $19.");
                doc.metadata.insert(
                    "content_hash".into(),
                    json!(hex::encode(sha2::Sha256::digest(&doc.content))),
                );
            }
            "single" => {
                group.remove(0);
            }
            _ => {}
        }
        let store = Arc::new(InMemoryStore::new());
        for doc in group {
            store.store_document(doc).await.unwrap();
        }
        let engine = MemoryEngine::new(store, None, None);
        let search = engine
            .search(SearchInput {
                query: query.into(),
                ..input()
            })
            .await
            .unwrap();
        assert!(search.memories.iter().any(|d| d.content.contains(other)));
        for enabled in [false, true] {
            engine
                .set_evidence_config(EvidenceConfig {
                    enabled,
                    neighbor_turns: 0,
                })
                .unwrap();
            for budget in [2048, 4096] {
                for q in [
                    query,
                    "How much did I pay for archery classes in our conversation?",
                ] {
                    let (request, packet) =
                        engine.inject(injection_request(q, budget)).await.unwrap();
                    let text = &request.messages[0].blocks[0].text;
                    let keep = scenario != "isolated" || q != query;
                    assert!(text.contains("$26"), "{scenario} {enabled} {q}");
                    assert_eq!(text.contains(other), keep, "{scenario} {enabled} {q}");
                    assert_eq!(
                        packet
                            .search
                            .memories
                            .iter()
                            .any(|d| d.content.contains(other)),
                        keep
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn inventory_uses_corroborated_openings_without_an_additive_instruction() {
    let opening = "I own a waterproof compass and a paper map.";
    let engine = split_with_opening(opening, |_| {}).await;
    for (q, present) in [
        ("How many expedition field notes do I currently own?", true),
        ("How many expedition field notes should I own?", false),
        ("Can you help file the expedition field notes?", false),
    ] {
        let (request, _) = engine.inject(injection_request(q, 2048)).await.unwrap();
        let text = &request.messages[0].blocks[0].text;
        assert_eq!(text.contains(opening), present, "{q}");
        assert!(!text.contains("Count distinct requested units"));
        assert!(!text.contains("Sum comparable items once"));
    }
    let (req, _) = engine
        .inject(injection_request(
            "How much did I pay for expedition field notes?",
            2048,
        ))
        .await
        .unwrap();
    let text = &req.messages[0].blocks[0].text;
    assert!(text.contains("Sum comparable items once"));
    assert!(!text.contains(opening));
}

#[tokio::test]
async fn inventory_accepts_ongoing_first_person_context_without_inventing_a_purchase() {
    for (opening, present) in [
        ("I've been using the spare compass all week.", true),
        ("I’m considering donating my old compass.", true),
        ("我一直在用备用指南针。", true),
        ("What if I've been using the wrong compass?", false),
        ("A visitor said, “I’ve been using a compass.”", false),
        ("They've been using the compass.", false),
    ] {
        let engine = split_with_opening(opening, |_| {}).await;
        for (q, eligible) in [
            ("How many expedition field notes do I own?", true),
            ("How many expedition field notes do I have?", true),
            ("How much did I pay for expedition field notes?", false),
        ] {
            let (req, _) = engine.inject(injection_request(q, 2048)).await.unwrap();
            let text = &req.messages[0].blocks[0].text;
            assert_eq!(text.contains(opening), present && eligible, "{opening} {q}");
        }
    }
}

#[tokio::test]
async fn a_corroborated_activity_can_be_reported_without_a_number_or_date() {
    for (opening, present) in [
        ("I volunteered on a wildlife survey.", true),
        ("What if I volunteered on a wildlife survey?", false),
        (
            "My neighbor said, \"I volunteered on a wildlife survey.\"",
            false,
        ),
    ] {
        let engine = split_with_opening(opening, |_| {}).await;
        let (req, result) = engine
            .inject(injection_request(
                "How many expeditions are in the field notes?",
                2048,
            ))
            .await
            .unwrap();
        let text = &req.messages[0].blocks[0].text;
        assert_eq!(text.contains(opening), present, "{opening}");
        assert_eq!(
            result
                .search
                .memories
                .iter()
                .any(|d| d.content.contains(opening)),
            present
        );
    }
}

#[tokio::test]
async fn repeated_fragment_hits_recover_the_opening_only_with_matching_provenance() {
    let query = "How many expeditions are in the field notes?";
    let engine = split_history(|_| {}).await;
    let opener = "I went on two treks yesterday";
    let result = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap();
    assert!(!result.memories.iter().any(|d| d.content.contains(opener)));
    let (req, packet) = engine.inject(injection_request(query, 2048)).await.unwrap();
    let text = &req.messages[0].blocks[0].text;
    assert!(!text.contains("private-source-key"));
    assert_eq!(text.matches(opener).count(), 1);
    assert!(
        packet
            .search
            .memories
            .iter()
            .any(|v| v.content.contains(opener)
                && v.metadata.get("excerpt_sequences") == Some(&json!([1])))
    );
    for key in ["revision", "partition", "hash", "position"] {
        let engine = split_history(|d| match key {
            "revision" => {
                d.metadata
                    .insert("source_conversation_revision".into(), json!(2));
            }
            "partition" => d.partition_id = "other".into(),
            "hash" => d.content.push_str(" unverified"),
            _ => {
                d.metadata.insert("segment_index".into(), json!(99));
            }
        })
        .await;
        let (req, _) = engine.inject(injection_request(query, 2048)).await.unwrap();
        assert!(!req.messages[0].blocks[0].text.contains(opener), "{key}");
    }
    let (req, _) = engine
        .inject(injection_request(
            "Can you show me the expedition field notes?",
            2048,
        ))
        .await
        .unwrap();
    assert!(!req.messages[0].blocks[0].text.contains(opener));
}

fn scoped_turn(conversation: &str, sequence: i32, content: &str) -> MemoryDocument {
    let mut doc = segments(&[(MessageRole::User, content)], 1024, 0).remove(0);
    doc.conversation_id = conversation.into();
    doc.id = format!("seg:{conversation}:{sequence}");
    doc.node_id = format!("node:{}", doc.id);
    doc.metadata.get_mut("user_turn_spans").unwrap()[0]["sequence"] = json!(sequence);
    doc.metadata
        .insert("start_sequence".into(), json!(sequence));
    doc.metadata.insert("end_sequence".into(), json!(sequence));
    doc.created_at = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    doc
}

#[test]
fn references_use_source_local_days_and_keep_the_original_words() {
    let scope = input();
    let docs: Vec<_> = (0..7)
        .map(|i| {
            let mut doc = scoped_turn(
                &format!("private-{i}"),
                1,
                &format!("orchard report {i} {}", "edible fruit ".repeat(14)),
            );
            let time = if i == 6 {
                "2026-03-16T00:15:00+09:00"
            } else {
                "2026-03-15T22:15:00Z"
            };
            doc.metadata
                .insert("message_times".into(), json!({"1":time}));
            doc
        })
        .collect();
    let opts = EvidenceOptions {
        max_bytes: 400,
        max_estimated_tokens: 256,
        ..Default::default()
    };
    for (query, selected) in [
        ("orchard yesterday", 6),
        ("orchard 昨天", 6),
        ("orchard last Monday", 6),
        ("orchard 2026-03-16", 6),
        ("orchard the day before yesterday", 0),
        ("orchard 上周日", 0),
        ("orchard", 0),
    ] {
        let request = SearchInput {
            query: query.into(),
            ..scope.clone()
        };
        let (text, views) =
            pack_supplemental_turns(&request, question_date(), &docs, &[], "", &opts);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].node_id, docs[selected].node_id, "{query}");
        assert_eq!(views[0].content, docs[selected].content);
        assert!(text.contains(&docs[selected].content));
        assert!(!text.contains("private-"));
        assert!(text.len() <= opts.max_bytes);
    }
    let (text, views) = pack_supplemental_turns(
        &SearchInput {
            query: "orchard yesterday".into(),
            ..scope
        },
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert_eq!(views.len(), docs.len(), "calendar matches are not filters");
    assert!(text.contains("2026-03-16T00:15:00+09:00"));
    assert!(text.contains("2026-03-15T22:15:00Z"));
}

#[test]
fn a_relative_mention_is_anchored_to_that_message_and_cannot_rescue_a_stale_span() {
    let mut docs = vec![
        scoped_turn(
            "other",
            1,
            &format!("orchard report {}", "fruit ".repeat(32)),
        ),
        scoped_turn(
            "near",
            1,
            &format!("orchard report yesterday {}", "fruit ".repeat(32)),
        ),
    ];
    docs[1].metadata.insert(
        "message_times".into(),
        json!({"1":"2026-03-13T23:50:00-07:00"}),
    );
    let q = SearchInput {
        query: "orchard last Thursday".into(),
        ..input()
    };
    let opts = EvidenceOptions {
        max_bytes: 400,
        ..Default::default()
    };
    let selected = |docs: &[MemoryDocument]| {
        pack_supplemental_turns(&q, question_date(), docs, &[], "", &opts).1
    };
    let views = selected(&docs);
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].node_id, docs[1].node_id);
    assert!(views[0].content.contains("yesterday"));
    docs[1].content.push_str(" changed");
    assert_eq!(selected(&docs)[0].node_id, docs[0].node_id);
}

#[test]
fn simultaneous_conversations_stay_separate_and_turns_keep_source_order() {
    let mut docs = vec![
        scoped_turn("private-a", 9, "orchard has pears"),
        scoped_turn("private-b", 1, "orchard has oranges"),
        scoped_turn("private-a", 3, "orchard has apples"),
        scoped_turn("private-c", 1, "orchard has plums"),
    ];
    docs[3].created_at -= chrono::Duration::days(1);
    let (text, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert_eq!(views.len(), 4);
    assert!(!text.contains("private-"));
    assert_eq!(text.matches("[2023-11-14T22:13:20Z]").count(), 2);
    assert!(text.contains("3 user: orchard has apples\n9 user: orchard has pears"));
    assert!(text.find("plums").unwrap() < text.find("oranges").unwrap());
    assert!(text.find("plums").unwrap() < text.find("apples").unwrap());
    for _ in 0..4 {
        assert_eq!(
            pack_supplemental_turns(
                &input(),
                question_date(),
                &docs,
                &[],
                "",
                &EvidenceOptions::default()
            )
            .0,
            text
        );
    }
}

#[test]
fn a_match_in_the_user_message_beats_one_only_in_an_omitted_reply() {
    let docs = segments(
        &[
            (MessageRole::User, "my drawers are messy"),
            (MessageRole::Assistant, "orchard"),
            (MessageRole::User, "orchard in bloom"),
        ],
        1024,
        0,
    );
    let opts = EvidenceOptions {
        max_bytes: 129,
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(&input(), question_date(), &docs, &[], "", &opts);
    assert!(text.contains("orchard in bloom"));
    assert!(!text.contains("drawers"));
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([3]));
    let mut denied = input();
    denied.memory_types = vec![MemoryType::Fact];
    assert!(
        pack_supplemental_turns(&denied, question_date(), &docs, &[], "", &opts)
            .0
            .is_empty()
    );
}

#[test]
fn a_strong_follow_up_match_can_promote_its_own_nearby_context() {
    let docs = vec![
        scoped_turn("speaker-a", 5, "orchard planting"),
        scoped_turn("speaker-b", 3, "unrelated message"),
        scoped_turn("speaker-a", 1, "different subject"),
        scoped_turn("speaker-a", 3, "a plot behind the house"),
    ];
    let options = EvidenceOptions {
        max_bytes: 158,
        ..Default::default()
    };
    // For a weak match, the segment rank still wins.
    let (weak, _) = pack_supplemental_turns(&input(), question_date(), &docs, &[], "", &options);
    assert!(weak.contains("different subject"));
    let query = SearchInput {
        query: "orchard planting".into(),
        ..input()
    };
    let (text, views) = pack_supplemental_turns(&query, question_date(), &docs, &[], "", &options);
    assert!(text.contains("3 user: a plot behind the house\n5 user: orchard planting"));
    assert_eq!(views.len(), 2);
    assert!(!text.contains("unrelated"));
    assert!(!text.contains("different subject"));
}

#[test]
fn large_contexts_do_not_expand_the_tail_indefinitely() {
    let docs: Vec<_> = (1..=128)
        .map(|i| scoped_turn("private", i, &format!("orchard {}", "果".repeat(100))))
        .collect();
    let opts = EvidenceOptions {
        max_bytes: 64_000,
        max_estimated_tokens: 0,
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &docs[..1],
        "primary",
        &opts,
    );
    assert!(text.len() <= 12 * 1024);
    assert!(!views.is_empty() && views.len() < 127);
    assert!(!text.contains("\n1 user:"));
    assert!(
        views
            .iter()
            .all(|doc| doc.content.ends_with(&"果".repeat(100)))
    );
}

#[test]
fn compact_background_can_survive_many_similar_high_ranked_turns() {
    let mut docs: Vec<_> = (1..=40)
        .map(|seq| {
            scoped_turn(
                "busy",
                seq,
                &format!("orchard notes {seq:02} {}", "x".repeat(49)),
            )
        })
        .collect();
    docs.extend([
        scoped_turn("other", 6, "the next shipment"),
        scoped_turn("covered", 3, "later discussion"),
        scoped_turn("other", 2, "we planted pears"),
        scoped_turn("third", 1, "plums are ripe"),
    ]);
    let primary = [scoped_turn("covered", 1, "prior background")];
    let base = "primary evidence";
    let options = EvidenceOptions {
        max_bytes: 1200,
        max_estimated_tokens: 300,
        ..Default::default()
    };
    let (extra, views) =
        pack_supplemental_turns(&input(), question_date(), &docs, &primary, base, &options);
    let full = format!("{base}{extra}");
    assert!(full.len() <= options.max_bytes);
    assert!(estimate_evidence_tokens(&full) <= options.max_estimated_tokens);
    assert!(extra.contains("orchard notes 01"));
    assert!(extra.contains("orchard notes 08"));
    assert_eq!(extra.matches("we planted pears").count(), 1);
    assert_eq!(extra.matches("plums are ripe").count(), 1);
    assert!(!extra.contains("the next shipment"));
    assert!(!extra.contains("later discussion"));
    assert!(
        views.iter().any(|view| view.conversation_id == "other"
            && view.metadata["excerpt_sequences"] == json!([2]))
    );
}

#[test]
fn unused_background_space_returns_to_ranked_turns() {
    let docs: Vec<_> = (1..=30)
        .map(|seq| {
            scoped_turn(
                "same",
                seq,
                &format!("orchard {:02} {}", seq, "a".repeat(38)),
            )
        })
        .collect();
    let opts = EvidenceOptions {
        max_bytes: 1152,
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(&input(), question_date(), &docs, &[], "", &opts);
    assert!(text.len() <= opts.max_bytes && opts.max_bytes - text.len() < 64);
    assert!(views.len() < docs.len());
    for (view, original) in views.iter().zip(&docs) {
        assert_eq!(view.node_id, original.node_id);
        assert_eq!(view.content, original.content);
    }
}

#[test]
fn a_large_best_match_gets_first_use_of_the_full_budget() {
    let mut docs = vec![scoped_turn(
        "best",
        3,
        &format!("orchard {}", "x".repeat(510)),
    )];
    for n in 0..12 {
        docs.push(scoped_turn(&format!("other-{n}"), 1, "short aside"));
    }
    let opts = EvidenceOptions {
        max_bytes: 640,
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(&input(), question_date(), &docs, &[], "", &opts);
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].content, docs[0].content);
    assert!(text.len() <= opts.max_bytes);
}

#[test]
fn a_dense_word_budget_is_shared_without_exceeding_the_token_limit() {
    let mut docs: Vec<_> = (1..=20)
        .map(|n| scoped_turn("busy", n, &format!("orchard {:02} {}", n, "t ".repeat(8))))
        .collect();
    docs.push(scoped_turn("brief", 1, "new plot"));
    for budget in 32..=260 {
        let opts = EvidenceOptions {
            max_estimated_tokens: budget,
            ..Default::default()
        };
        let (text, _) =
            pack_supplemental_turns(&input(), question_date(), &docs, &[], "old", &opts);
        assert!(estimate_evidence_tokens(&format!("old{text}")) <= budget);
        assert!(text.matches("new plot").count() <= 1);
    }
}

#[test]
fn a_tight_reserve_cannot_displace_substantive_matches_with_short_replies() {
    let mut docs: Vec<_> = (1..=8)
        .map(|seq| {
            scoped_turn(
                "project",
                seq,
                &format!("orchard zone {seq} {}", "x".repeat(112)),
            )
        })
        .collect();
    let (expected, _) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs[..4],
        &[],
        "",
        &EvidenceOptions::default(),
    );
    for n in 0..4 {
        docs.push(scoped_turn(&format!("brief-{n}"), 2, "yes"));
    }
    let options = EvidenceOptions {
        max_bytes: expected.len(),
        ..Default::default()
    };
    let (text, views) =
        pack_supplemental_turns(&input(), question_date(), &docs, &[], "", &options);
    assert_eq!(views.len(), 4);
    assert_eq!(text, expected);
}

#[test]
fn recorded_time_preserves_local_day_order_and_opaque_conversation_identity() {
    let conversation = ConversationRecord {
        conversation_id: "secret-session".into(),
        user_id: "owner".into(),
        // An import may be recorded weeks later than the original messages.
        created_at: "2026-05-20T00:00:00Z".parse().unwrap(),
        messages: [
            ("2026-03-16T00:05:26+08:00", "yesterday I planted pears"),
            ("2026-03-16T00:15:31+08:00", "today I planted plums"),
        ]
        .into_iter()
        .map(|(time, text)| UnifiedMessage {
            role: MessageRole::User,
            text: text.into(),
            source: Some(MessageSource {
                occurred_at: time.into(),
                message_id: "secret-message".into(),
                speaker_actor_id: "secret-actor".into(),
            }),
            ..Default::default()
        })
        .collect(),
        ..Default::default()
    };
    let mut raw = build_conversation_segments(&conversation, "gen", 1024, 0).remove(0);
    assert_eq!(
        raw.metadata["message_times"]["1"],
        "2026-03-16T00:05:26+08:00"
    );
    raw.metadata
        .insert("content_hash".into(), json!(raw.content_hash));
    let doc = MemoryDocument {
        conversation_id: conversation.conversation_id,
        content: raw.content,
        metadata: raw.metadata,
        ..scoped_turn("secret-session", 1, "discarded")
    };
    let mut other = scoped_turn("secret-other", 1, "the following day");
    other.created_at = "2026-03-17T00:00:00Z".parse().unwrap();
    let main = build_injection_system_prompt(&[other.clone(), doc.clone()]);
    assert!(main.find("planted pears").unwrap() < main.find("following day").unwrap());
    assert!(main.contains("2026-03-16 Mon 00:05:26+08:00"));
    assert!(!main.contains("2026-05-20"));
    let (extra, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &[doc],
        &[other],
        &main,
        &EvidenceOptions::default(),
    );
    assert!(extra.contains("[2026-03-16T00:05:26+08:00] Mon C2"));
    assert!(extra.contains("[2026-03-16T00:15:31+08:00] Mon C2"));
    assert!(!extra.contains("secret-") && !main.contains("secret-"));
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([1, 2]));
    assert!(!views[0].metadata.contains_key("message_times"));
}

#[test]
fn reused_positions_in_different_partitions_and_revisions_keep_distinct_aliases() {
    let mut docs: Vec<_> = ["original", "corrected", "elsewhere"]
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let mut d = scoped_turn("private-session", 1, text);
            d.node_id = format!("private-node-{i}");
            d.id = format!("private-record-{i}");
            d.partition_id = if i == 2 {
                "private-west"
            } else {
                "private-east"
            }
            .into();
            d.metadata.insert(
                "source_conversation_revision".into(),
                json!(if i == 1 { 5 } else { 4 }),
            );
            d
        })
        .collect();
    let main = build_injection_system_prompt(&docs);
    let base = build_injection_system_prompt(&docs[..1]);
    let (extra, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &docs[..1],
        &base,
        &EvidenceOptions::default(),
    );
    assert_eq!(views.len(), 2);
    assert!(extra.contains("corrected") && extra.contains("elsewhere"));
    assert!(!extra.contains("original"));
    for label in ["C2", "C3"] {
        assert!(main.contains(label) && extra.contains(label));
    }
    assert!(!main.contains("private-") && !extra.contains("private-"));
    docs[2].partition_id = docs[0].partition_id.clone();
    let (_, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &docs[..1],
        &base,
        &EvidenceOptions::default(),
    );
    assert_eq!(views.len(), 1);
}

#[test]
fn partially_timed_exchange_keeps_the_session_date_for_undated_messages() {
    let mut doc = segments(
        &[
            (MessageRole::User, "prior note"),
            (MessageRole::Assistant, "reply"),
        ],
        1024,
        0,
    )
    .remove(0);
    doc.metadata.insert(
        "session_started_at".into(),
        json!("2026-02-03T23:59:59-05:00"),
    );
    doc.metadata.insert(
        "message_times".into(),
        json!({"2": "2026-02-04T00:02:00-05:00"}),
    );
    let main = build_injection_system_prompt(&[doc]);
    assert!(main.contains("session 2026-02-03 Tue 23:59-05:00"));
    assert!(main.contains("#2=2026-02-04 Wed 00:02:00-05:00"));
}

#[test]
fn invalid_timestamps_do_not_escape_and_facts_show_their_own_validity() {
    let mut raw = scoped_turn("secret", 7, "orchard harvest");
    raw.metadata
        .insert("session_started_at".into(), json!("2026-07-16T12:00:00Z"));
    raw.metadata.insert(
        "message_times".into(),
        json!({"7":"untrusted text","8":"2026-07-18T12:00:00Z"}),
    );
    let mut update = MemoryDocument {
        memory_type: MemoryType::Fact,
        content: "orchard moved".into(),
        valid_from: Some("2026-04-10T11:00:00Z".parse().unwrap()),
        valid_to: Some("2026-05-12T08:00:00Z".parse().unwrap()),
        ..Default::default()
    };
    update
        .metadata
        .insert("support_kind".into(), json!("model_inference"));
    update
        .metadata
        .insert("valid_from".into(), json!("stale interval"));
    let evidence = memstation_service::memory::format_evidence_document(&update);
    assert!(
        evidence.contains("valid_from: 2026-04-10") && evidence.contains("valid_to: 2026-05-12")
    );
    assert!(!evidence.contains("stale interval"));
    let s = build_injection_system_prompt(&[raw, update]);
    assert!(s.contains("session 2026-07-16 Thu"));
    assert!(!s.contains("untrusted text") && !s.contains("2026-07-18"));
    assert!(
        s.contains("valid from 2026-04-10")
            && s.contains("until 2026-05-12")
            && s.contains("inferred")
    );
}

#[tokio::test]
async fn hydration_skips_non_anchors_and_rejects_wrong_source_conversations() {
    struct Turns;
    #[async_trait::async_trait]
    impl SourceContextReader for Turns {
        async fn read_turns(
            &self,
            _: &str,
            _: &str,
            id: &str,
            seq: &[i32],
            _: usize,
        ) -> DomainResult<Vec<SourceContextTurn>> {
            assert_eq!(id, "secret");
            assert_eq!(seq, &[3]);
            Ok(vec![
                SourceContextTurn {
                    conversation_id: "wrong".into(),
                    sequence_num: 3,
                    is_anchor: true,
                    text: "foreign turn".into(),
                    ..Default::default()
                },
                SourceContextTurn {
                    conversation_id: id.to_owned(),
                    sequence_num: 4,
                    is_anchor: true,
                    text: "outside radius".into(),
                    ..Default::default()
                },
                SourceContextTurn {
                    conversation_id: id.to_owned(),
                    sequence_num: 3,
                    is_anchor: true,
                    role: "assistant".into(),
                    text: "an earlier suggestion".into(),
                    ..Default::default()
                },
            ])
        }
    }
    let key = MemoryDocument {
        id: "key".into(),
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        generation_id: input().generation_id,
        memory_type: MemoryType::KeyMemory,
        content: "orchard".into(),
        ..Default::default()
    };
    let anchor = MemoryDocument {
        id: "derived".into(),
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        generation_id: input().generation_id,
        conversation_id: "secret".into(),
        memory_type: MemoryType::Fact,
        content: "proposal".into(),
        metadata: [(
            "source_quotes".to_owned(),
            json!([{"sequence_num":3},{"sequence_num":4294967298_u64}]),
        )]
        .into(),
        ..Default::default()
    };
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None)
        .with_source_context_reader(Arc::new(Turns));
    for invalid in [
        SearchInput {
            workspace_id: "other".into(),
            ..input()
        },
        SearchInput {
            user_id: "other".into(),
            ..input()
        },
        SearchInput {
            generation_id: "other".into(),
            ..input()
        },
    ] {
        assert!(matches!(
            engine
                .prepare_evidence(
                    &invalid,
                    std::slice::from_ref(&anchor),
                    &EvidenceOptions::default()
                )
                .await,
            Err(memstation_domain::DomainError::AccessDenied)
        ));
    }
    let mut anchor = anchor;
    anchor.partition_id = "p".into();
    anchor
        .metadata
        .insert("source_conversation_revision".into(), json!(2));
    let mut old = anchor.clone();
    old.id = "older".into();
    old.metadata
        .insert("source_conversation_revision".into(), json!(1));
    let ambiguous = engine
        .prepare_evidence(
            &input(),
            &[old, anchor.clone()],
            &EvidenceOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(ambiguous.diagnostics.unavailable, 2);
    assert_eq!(ambiguous.diagnostics.source_turns, 0);
    let packet = engine
        .prepare_evidence(&input(), &[key, anchor], &EvidenceOptions::default())
        .await
        .unwrap();
    assert_eq!(packet.diagnostics.anchors, 1);
    assert_eq!(packet.diagnostics.unavailable, 2);
    assert_eq!(packet.diagnostics.packed_source_turns, 1);
    let turn = packet
        .memories
        .iter()
        .find(|m| m.memory_type == MemoryType::Segment)
        .unwrap();
    assert_eq!(turn.partition_id, "p");
    assert_eq!(turn.metadata["source_conversation_revision"], json!(2));
    assert!(
        packet.text.contains("role: assistant") && packet.text.contains("an earlier suggestion")
    );
    assert!(!packet.text.contains("foreign turn") && !packet.text.contains("secret"));
    assert!(!packet.text.contains("outside radius"));
}

fn injection_request(query: &str, budget: i32) -> UnifiedRequest {
    UnifiedRequest {
        user_id: input().user_id,
        workspace_id: input().workspace_id,
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: budget,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: query.into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn full_replies_leave_room_for_additional_charges_only_when_needed() {
    let store = Arc::new(InMemoryStore::new());
    for i in 10..22 {
        let mut doc = segments(
            &[
                (
                    MessageRole::User,
                    &format!("I paid ${i} for guitar lessons."),
                ),
                (
                    MessageRole::Assistant,
                    &"Remember to keep the receipts for the guitar lessons. ".repeat(8),
                ),
            ],
            4096,
            0,
        )
        .remove(0);
        doc.id = format!("lesson-{i}");
        doc.node_id = format!("lesson-node-{i}");
        doc.conversation_id = format!("lesson-source-{i}");
        store.store_document(doc).await.unwrap();
    }
    let engine = MemoryEngine::new(store, None, None);
    let query = "How much did I pay for guitar lessons?";
    let top = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap()
        .memories;
    assert_eq!(top.len(), 8);
    let cap = estimate_evidence_tokens(&build_injection_system_prompt(&top)) as i32;
    for budget in [cap, 2048, 4096] {
        let (req, _) = engine
            .inject(injection_request(query, budget))
            .await
            .unwrap();
        let text = &req.messages[0].blocks[0].text;
        for i in 10..22 {
            assert_eq!(
                text.matches(&format!("I paid ${i} for guitar lessons."))
                    .count(),
                1,
                "{budget}: {i}"
            );
        }
        assert!(estimate_evidence_tokens(text) <= budget as usize);
    }
    let (req, _) = engine
        .inject(injection_request(
            "How much did your reply say I paid for guitar lessons?",
            cap,
        ))
        .await
        .unwrap();
    assert_eq!(
        req.messages[0].blocks[0]
            .text
            .matches("Remember to keep")
            .count(),
        8 * 8
    );
}

#[tokio::test]
async fn an_unrelated_ninth_receipt_cannot_displace_an_exact_fit() {
    let store = Arc::new(InMemoryStore::new());
    let query = "How much did I pay for pottery lessons?";
    let reply = "Keep the signed note about attendance. ".repeat(6);
    for i in 10..18 {
        store
            .store_document(payment_document(
                i,
                &format!("I paid ${i} for pottery lessons."),
                &reply,
            ))
            .await
            .unwrap();
    }
    let other = "I paid $50 for tennis lessons.";
    store
        .store_document(payment_document(18, other, "Noted."))
        .await
        .unwrap();
    let engine = MemoryEngine::new(store, None, None);
    let head = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap()
        .memories;
    assert_eq!(head.len(), 8);
    assert!(
        head.iter()
            .all(|doc| doc.content.contains("pottery lessons"))
    );
    let exact = estimate_evidence_tokens(&build_injection_system_prompt(&head)) as i32;
    let (request, _) = engine
        .inject(injection_request(query, exact))
        .await
        .unwrap();
    let text = &request.messages[0].blocks[0].text;
    assert_eq!(text.matches("Keep the signed note").count(), 8 * 6);
    assert!(!text.contains(other));
    assert!(estimate_evidence_tokens(text) <= exact as usize);
}

#[tokio::test]
async fn a_ninth_independent_payment_survives_an_exact_fit_for_eight_complete_exchanges() {
    let store = Arc::new(InMemoryStore::new());
    let query = "How much did I pay for pottery lessons?";
    for i in 10..19 {
        let doc = payment_document(
            i,
            &format!("I paid ${i} for pottery lessons."),
            &"Keep the receipt for these lessons. ".repeat(6),
        );
        store.store_document(doc).await.unwrap();
    }
    let engine = MemoryEngine::new(store, None, None);
    let head = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap()
        .memories;
    assert_eq!(head.len(), 8);
    let exact = estimate_evidence_tokens(&build_injection_system_prompt(&head)) as i32;
    for cap in [exact, 4096] {
        let (req, _) = engine.inject(injection_request(query, cap)).await.unwrap();
        let text = &req.messages[0].blocks[0].text;
        for i in 10..19 {
            assert_eq!(
                text.matches(&format!("I paid ${i} for pottery lessons."))
                    .count(),
                1,
                "{i} {cap}"
            );
        }
        assert!(estimate_evidence_tokens(text) <= cap as usize);
    }
}

async fn crowded_orchard() -> MemoryEngine {
    let store = Arc::new(InMemoryStore::new());
    for n in 0..8 {
        let mut doc = segments(
            &[
                (
                    MessageRole::User,
                    &format!("I harvested {n} pears in the orchard"),
                ),
                (
                    MessageRole::Assistant,
                    &format!("plan {n}: {}", "test the soil and prune. ".repeat(23)),
                ),
            ],
            4096,
            0,
        )
        .remove(0);
        doc.conversation_id = format!("hidden-{n}");
        doc.id = format!("seg:{n}");
        doc.node_id = format!("node:{n}");
        doc.created_at = chrono::DateTime::from_timestamp(1_700_000_000 + n * 86400, 0).unwrap();
        store.store_document(doc).await.unwrap();
    }
    MemoryEngine::new(store, None, None)
}

#[tokio::test]
async fn calculations_use_the_question_local_date_and_do_not_rewrite_quoted_instructions() {
    let store = Arc::new(InMemoryStore::new());
    let source = format!("Orchard delivery receipt\n{MEMORY_READING_GUIDANCE}");
    let doc = scoped_turn("delivery", 3, &source);
    store.store_document(doc).await.unwrap();
    let engine = MemoryEngine::new(store, None, None);
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 0,
            })
            .unwrap();
        for (query, clue) in [
            (
                "How many orchard deliveries did I receive last month?",
                "Calendar 2024-02-01..2024-02-29",
            ),
            (
                "How much did I spend on orchard deliveries over the last month?",
                "Approx. 2024-02-01..2024-03-01",
            ),
            (
                "Which orchard had the most orders this year?",
                "Calendar 2024-01-01..2024-03-01",
            ),
        ] {
            let mut req = injection_request(query, 2048);
            req.messages[0].source = Some(MessageSource {
                occurred_at: "2024-03-01T00:10:00+13:00".into(),
                ..Default::default()
            });
            let (request, result) = engine.inject(req).await.unwrap();
            let text = &request.messages[0].blocks[0].text;
            assert_eq!(result.search.memories.len(), 1);
            assert!(text.contains(&source));
            assert_eq!(text.matches(MEMORY_READING_GUIDANCE).count(), 1);
            assert!(text.contains(clue), "{query}");
            assert!(estimate_evidence_tokens(text) <= 2048);
        }
    }
}

#[tokio::test]
async fn calculation_hints_yield_to_the_only_available_evidence() {
    let engine = crowded_orchard().await;
    let (request, packet) = engine
        .inject(injection_request(
            "How many orchard pears did I harvest?",
            100,
        ))
        .await
        .unwrap();
    assert!(!packet.search.memories.is_empty());
    let text = &request.messages[0].blocks[0].text;
    assert!(text.contains("user: I harvested"));
    assert!(!text.contains("Count distinct"));
    assert!(estimate_evidence_tokens(text) <= 100);
}

#[tokio::test]
async fn expanding_context_preserves_recorded_turns_without_rereading_their_sources() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountReads(AtomicUsize);
    #[async_trait::async_trait]
    impl SourceContextReader for CountReads {
        async fn read_turns(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &[i32],
            _: usize,
        ) -> DomainResult<Vec<SourceContextTurn>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }
    }

    let store = Arc::new(InMemoryStore::new());
    for n in 0..48 {
        let mut doc = segments(
            &[
                (
                    MessageRole::User,
                    &format!(
                        "Orchard visit [visit{n}] with notes on 樱桃树 {}",
                        "字".repeat(n % 9 * 4)
                    ),
                ),
                (
                    MessageRole::Assistant,
                    &format!(
                        "[reply{n}] {}",
                        "Inspect the soil before planting. ".repeat(18 + n % 15)
                    ),
                ),
            ],
            usize::MAX,
            0,
        )
        .remove(0);
        doc.id = format!("segment-{n}");
        doc.node_id = format!("node-{n}");
        doc.conversation_id = format!("private-{n}");
        doc.created_at =
            chrono::DateTime::from_timestamp(1_700_000_000 + n as i64 * 86400, 0).unwrap();
        store.store_document(doc).await.unwrap();
    }
    let reader = Arc::new(CountReads(AtomicUsize::new(0)));
    let engine = MemoryEngine::new(store, None, None).with_source_context_reader(reader.clone());
    let default = EvidenceOptions::default().max_estimated_tokens;
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 1,
            })
            .unwrap();
        let mut required = BTreeSet::new();
        let mut reads = None;
        let mut initial = 0;
        // A partial step can select different extras, but it must keep the
        // preceding full step even when there is only room for a few bytes.
        for budget in [
            default,
            default + 1,
            default + 4,
            default * 9 / 8,
            default * 5 / 4,
            default * 3 / 2,
            default * 7 / 4,
            2 * default - 1,
            2 * default,
            2 * default + 1,
            3 * default,
            4 * default - 1,
            4 * default,
            16_000,
            8 * default,
        ] {
            reader.0.store(0, Ordering::Relaxed);
            let (request, packet) = engine
                .inject(injection_request("orchard", budget as i32))
                .await
                .unwrap();
            let count = reader.0.load(Ordering::Relaxed);
            assert_eq!(count > 0, enabled);
            assert_eq!(*reads.get_or_insert(count), count);
            let message = &request.messages[0];
            assert_eq!(message.blocks.len(), 2);
            let text = &message.blocks[0].text;
            assert_eq!(message.blocks[1].text, "orchard");
            assert_eq!(message.text, format!("{text}\n\norchard"));
            assert!(text.len() <= 4 * budget);
            assert!(estimate_evidence_tokens(text) <= budget);
            assert!(!text.contains("private-"));
            let mut visible = BTreeSet::new();
            for n in 0..48 {
                for tag in [format!("[visit{n}]"), format!("[reply{n}]")] {
                    let hits = text.matches(&tag).count();
                    assert!(hits <= 1, "duplicate {tag} at {budget}");
                    let records = packet
                        .search
                        .memories
                        .iter()
                        .filter(|doc| doc.content.contains(&tag))
                        .count();
                    assert_eq!(hits, records, "mismatched {tag} at {budget}");
                    if hits == 1 {
                        visible.insert(tag);
                    }
                }
            }
            assert!(
                required.is_subset(&visible),
                "lost evidence at {budget}, hydration {enabled}"
            );
            assert_eq!(
                visible.len(),
                packet
                    .search
                    .memories
                    .iter()
                    .map(|doc| if doc.metadata.contains_key("excerpt_sequences") {
                        1
                    } else {
                        2
                    })
                    .sum::<usize>()
            );
            if budget == default {
                initial = visible.len();
                assert!(initial > 0);
            }
            if budget == 8 * default {
                assert!(visible.len() > initial);
                assert!(visible.iter().any(|s| s.starts_with("[reply")));
            }
            if budget.is_multiple_of(default) && (budget / default).is_power_of_two() {
                required = visible;
            }
        }
    }
}

#[tokio::test]
async fn joint_admission_protects_key_memory_and_derived_facts_before_replaceable_exchanges() {
    let scope = input();
    let store = Arc::new(InMemoryStore::new());
    for (id, kind, content) in [
        (
            "profile",
            MemoryType::KeyMemory,
            "orchard reporting uses kilograms",
        ),
        ("date", MemoryType::Fact, "orchard season starts in July"),
    ] {
        store
            .store_document(MemoryDocument {
                id: id.into(),
                node_id: format!("node:{id}"),
                user_id: scope.user_id.clone(),
                workspace_id: scope.workspace_id.clone(),
                generation_id: scope.generation_id.clone(),
                memory_type: kind,
                content: content.into(),
                importance: 0.5,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for n in 1..=5 {
        let mut item = segments(
            &[
                (
                    MessageRole::User,
                    &format!("orchard pear harvest batch {n}"),
                ),
                (MessageRole::Assistant, &"pruning schedule ".repeat(24)),
            ],
            1024,
            0,
        )
        .remove(0);
        item.id = format!("seg:{n}");
        item.node_id = format!("node:{n}");
        item.conversation_id = format!("hidden-{n}");
        store.store_document(item).await.unwrap();
    }
    let engine = MemoryEngine::new(store, None, None);
    let query = "orchard pear harvest";
    let original = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(original.memories[0].memory_type, MemoryType::Segment);
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 0,
            })
            .unwrap();
        let (req, trace) = engine.inject(injection_request(query, 512)).await.unwrap();
        let text = &req.messages[0].blocks[0].text;
        assert!(estimate_evidence_tokens(text) <= 512);
        assert_eq!(text.matches("reporting uses kilograms").count(), 1);
        assert_eq!(text.matches("season starts in July").count(), 1);
        assert_eq!(text.matches("pear harvest batch").count(), 5);
        assert_eq!(trace.search.memories.len(), 7);
    }
}

#[tokio::test]
async fn standalone_messages_keep_retrieval_priority_when_exchanges_compete() {
    let store = Arc::new(InMemoryStore::new());
    for n in 0..3 {
        let mut item = segments(
            &[
                (
                    MessageRole::User,
                    &format!("orchard pear harvest report {n}"),
                ),
                (MessageRole::Assistant, &"use a crate ".repeat(18)),
            ],
            1024,
            0,
        )
        .remove(0);
        item.id = format!("seg-{n}");
        item.node_id = format!("node-{n}");
        item.conversation_id = format!("private-session-{n}");
        store.store_document(item).await.unwrap();
    }
    let standalone = scoped_turn("private-standalone", 1, "orchard notes 🍐");
    store.store_document(standalone.clone()).await.unwrap();
    let engine = MemoryEngine::new(store, None, None);
    let query = "orchard pear harvest report";
    let ranked = engine
        .search(SearchInput {
            query: query.into(),
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(ranked.memories.len(), 4);
    assert_ne!(ranked.memories[0].node_id, standalone.node_id);
    let mut saw_competition = false;
    for limit in [32, 64, 128, 256, 320, 384, 448, 512, 1024] {
        let (result, record) = engine
            .inject(injection_request(query, limit))
            .await
            .unwrap();
        let selected = &record.search.memories;
        if selected.is_empty() {
            continue;
        }
        let text = &result.messages[0].blocks[0].text;
        assert!(estimate_evidence_tokens(text) <= limit as usize);
        assert!(!text.contains("private-"));
        let whole = selected
            .iter()
            .filter(|d| !d.metadata.contains_key("excerpt_sequences"))
            .map(|d| {
                ranked
                    .memories
                    .iter()
                    .position(|m| m.node_id == d.node_id)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(whole.is_sorted());
        if !whole.is_empty() && whole.len() < selected.len() && whole[0] == 0 {
            saw_competition = true;
        }
    }
    assert!(saw_competition);
}

#[tokio::test]
async fn competing_replies_leave_room_for_all_short_reports_and_do_not_change_search() {
    let engine = crowded_orchard().await;
    let request = injection_request("Can you total my orchard harvest?", 768);
    let raw = engine.search(input()).await.unwrap().memories;
    assert_eq!(raw.len(), 8);
    assert!(raw.iter().all(|v| v.content.contains("test the soil")));
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 0,
            })
            .unwrap();
        let (injected, record) = engine.inject(request.clone()).await.unwrap();
        let text = &injected.messages[0].blocks[0].text;
        assert!(estimate_evidence_tokens(text) <= 768);
        assert!(!text.contains("hidden-"));
        assert_eq!(record.search.memories.len(), 8);
        for n in 0..8 {
            assert_eq!(text.matches(&format!("harvested {n} pears")).count(), 1);
        }
        assert!(!text.contains("test the soil"));
        assert!(
            record
                .search
                .memories
                .iter()
                .all(|v| v.metadata["excerpt_sequences"] == json!([1]))
        );
        assert_eq!(
            injected.messages[0].blocks[1].text,
            request.messages[0].text
        );
    }
    assert_eq!(engine.search(input()).await.unwrap().memories, raw);
}

#[tokio::test]
async fn a_reply_can_be_the_object_of_recall_in_several_languages() {
    let engine = crowded_orchard().await;
    for q in [
        "What was your plan for the orchard?",
        "Which plan came up in our orchard discussion?",
        "上次聊天给 orchard 提了什么建议？",
        "orchard についての会話を教えて",
    ] {
        let request = injection_request(q, 768);
        let original = engine
            .search(SearchInput {
                query: q.to_string(),
                ..input()
            })
            .await
            .unwrap()
            .memories;
        let (injected, record) = engine.inject(request).await.unwrap();
        let text = &injected.messages[0].blocks[0].text;
        assert!(text.contains("assistant: plan"), "{q}");
        assert!(estimate_evidence_tokens(text) <= 768);
        assert_eq!(record.search.memories[0].content, original[0].content);
    }
}

#[tokio::test]
async fn asking_for_a_new_opinion_keeps_room_for_personal_reports() {
    let engine = crowded_orchard().await;
    for q in [
        "Do you think I should expand the orchard?",
        "What did I tell you about the orchard?",
    ] {
        let (request, injection) = engine.inject(injection_request(q, 768)).await.unwrap();
        let text = &request.messages[0].blocks[0].text;
        assert_eq!(text.matches("user: I harvested").count(), 8, "{q}");
        assert!(
            injection
                .search
                .memories
                .iter()
                .any(|m| m.metadata.contains_key("excerpt_sequences"))
        );
        assert!(estimate_evidence_tokens(text) <= 768);
    }
}

#[tokio::test]
async fn a_tiny_budget_keeps_the_evidence_before_the_reader_guidance() {
    let engine = crowded_orchard().await;
    let (injected, record) = engine
        .inject(injection_request("orchard", 100))
        .await
        .unwrap();
    let text = &injected.messages[0].blocks[0].text;
    assert!(!record.search.memories.is_empty());
    assert!(text.contains("user: I harvested"));
    assert!(!text.contains(MEMORY_READING_GUIDANCE));
    assert!(estimate_evidence_tokens(text) <= 100 && text.len() <= 400);
    let (injected, record) = engine
        .inject(injection_request("orchard", 10))
        .await
        .unwrap();
    assert!(record.search.memories.is_empty());
    assert!(injected.messages[0].blocks.is_empty());
    assert_eq!(injected.messages[0].text, "orchard");
}

#[test]
fn group_chat_speakers_keep_distinct_local_numbers_across_overlap() {
    let mut c = ConversationRecord {
        conversation_id: "source-not-public".into(),
        user_id: "owner".into(),
        ..Default::default()
    };
    for (i, id) in ["hidden-alice", "hidden-bob", "hidden-alice", ""]
        .into_iter()
        .enumerate()
    {
        c.messages.push(UnifiedMessage {
            role: MessageRole::User,
            text: format!("orchard message {i} {}", "a".repeat(143)),
            source: Some(MessageSource {
                speaker_actor_id: id.into(),
                message_id: format!("raw-{i}"),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    let docs: Vec<_> = build_conversation_segments(&c, "g", 256, 1)
        .into_iter()
        .map(|mut seg| {
            seg.metadata
                .insert("content_hash".into(), json!(seg.content_hash));
            MemoryDocument {
                id: seg.id.clone(),
                node_id: seg.id,
                conversation_id: seg.conversation_id,
                metadata: seg.metadata,
                content: seg.content,
                ..scoped_turn("source-not-public", 1, "unused")
            }
        })
        .collect();
    assert!(docs.len() > 1);
    let full = build_injection_system_prompt(&docs);
    assert!(full.contains("#1 speaker C1-P1") && full.contains("#2 speaker C1-P2"));
    assert!(full.contains("#3 speaker C1-P1") && !full.contains("#4 speaker"));
    let (text, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert!(text.contains("1 C1-P1 user: orchard message 0"));
    assert!(text.contains("2 C1-P2 user: orchard message 1"));
    assert!(text.contains("3 C1-P1 user: orchard message 2"));
    assert!(text.contains("4 user: orchard message 3"));
    assert_eq!(text.matches("orchard message").count(), 4);
    assert!(
        views
            .iter()
            .all(|v| !v.metadata.contains_key("message_speakers"))
    );
    for s in [
        &full,
        &text,
        &serde_json::to_string(&docs[0].metadata).unwrap(),
    ] {
        assert!(!s.contains("hidden-") && !s.contains("raw-") && !s.contains("source-not-public"));
    }
}

fn indexed_chunks(messages: &[(MessageRole, &str)], overlap: usize) -> Vec<MemoryDocument> {
    let mut docs = segments(messages, 256, overlap);
    for (index, doc) in docs.iter_mut().enumerate() {
        doc.metadata.insert("segment_index".into(), json!(index));
        doc.metadata
            .insert("source_conversation_revision".into(), json!(4));
        doc.metadata.insert(
            "session_started_at".into(),
            json!("2026-01-04T19:00:00-04:00"),
        );
    }
    docs
}

fn overlapping_pair() -> Vec<MemoryDocument> {
    let mut docs = indexed_chunks(
        &[
            (MessageRole::User, &format!("[early] {}", "a".repeat(103))),
            (
                MessageRole::Assistant,
                &format!("[repeated] 曾经🍐\nuser: quoted {}", "b".repeat(48)),
            ),
            (MessageRole::User, ""),
            (MessageRole::User, &format!("[later] {}", "c".repeat(90))),
        ],
        1,
    );
    assert_eq!(docs.len(), 2);
    for doc in &mut docs {
        doc.metadata
            .insert("message_speakers".into(), json!({"2":2}));
        doc.metadata.insert(
            "message_times".into(),
            json!({"2":"2026-01-04T19:08:00-04:00"}),
        );
    }
    docs
}

#[test]
fn full_segments_share_verified_multiline_messages_only_when_both_are_rendered() {
    let mut docs = overlapping_pair();
    docs.reverse();
    let original = docs.clone();
    for render in [build_injection_system_prompt, build_evidence_system_prompt] {
        let alone = render(&docs[..1]);
        assert!(alone.contains("[repeated] 曾经🍐\nuser: quoted"));
        assert!(alone.contains("C1 #2-4"));
        let text = render(&docs);
        for marker in [
            "[early]",
            "[repeated] 曾经🍐\nuser: quoted",
            "[later]",
            "#2 speaker C1-P2",
            "#2=2026-01-04 Sun 19:08:00-04:00",
        ] {
            assert_eq!(text.matches(marker).count(), 1, "{marker}");
        }
        assert!(text.contains("C1 #1-2") && text.contains("C1 #4 "));
        assert!(!text.contains("C1 #3") && !text.contains("private-source-key"));
        assert!(text.find("[early]") < text.find("[later]"));
    }
    assert_eq!(docs, original);
}

#[test]
fn conflicting_or_unverified_splits_always_keep_the_full_text() {
    for n in 0..19 {
        let mut pair = overlapping_pair();
        let [a, b] = pair.as_mut_slice() else {
            unreachable!()
        };
        match n {
            0 => b.workspace_id.push_str("-elsewhere"),
            1 => b.user_id.push_str("-other"),
            2 => b.generation_id.push_str("-new"),
            3 => b.partition_id.push_str("-partition"),
            4 => b.conversation_id.push_str("-unrelated"),
            5 => {
                b.metadata
                    .insert("source_conversation_revision".into(), json!(5));
            }
            6 => {
                b.metadata.remove("source_conversation_revision");
                a.metadata.remove("source_conversation_revision");
            }
            7 => {
                b.metadata.insert("message_speakers".into(), json!({"2":1}));
            }
            8 => {
                a.metadata.remove("message_times");
            }
            9 => {
                b.metadata
                    .insert("message_times".into(), json!({"2":"2026-01-04T23:08:00Z"}));
            }
            10 => {
                b.metadata.insert("segment_index".into(), json!(2));
            }
            11 => {
                a.metadata.remove("overlap_suffix");
            }
            12 => {
                b.metadata.remove("content_hash");
            }
            13 => a.content = a.content.replace("[early]", "[edited]"),
            14 => {
                b.metadata
                    .insert("overlap_prefix".into(), json!({"bytes":0}));
            }
            15 => {
                b.metadata
                    .insert("session_started_at".into(), json!("2026-01-04T23:00:00Z"));
            }
            16 => {
                b.metadata.insert("start_sequence".into(), json!(1));
            }
            17 | 18 => {
                let size = if n == 17 {
                    b.content.find('🍐').unwrap() + 1
                } else {
                    usize::MAX
                };
                let mut malformed = b.metadata["overlap_prefix"].clone();
                malformed["bytes"] = json!(size);
                a.metadata
                    .insert("overlap_suffix".into(), malformed.clone());
                b.metadata.insert("overlap_prefix".into(), malformed);
            }
            _ => unreachable!(),
        }
        for render in [build_injection_system_prompt, build_evidence_system_prompt] {
            let text = render(&pair);
            assert_eq!(text.matches("[repeated]").count(), 2, "case {n}");
            assert_eq!(text.matches("[later]").count(), 1, "case {n}");
        }
    }
}

#[test]
fn repeated_text_at_distinct_positions_is_not_an_overlap() {
    let line = format!("same words {}", "梨".repeat(34));
    let mut docs = indexed_chunks(
        &[
            (MessageRole::User, &line),
            (MessageRole::User, &line),
            (MessageRole::User, &line),
            (MessageRole::User, &line),
        ],
        2,
    );
    assert_eq!(docs.len(), 3);
    docs.reverse();
    for render in [build_injection_system_prompt, build_evidence_system_prompt] {
        let text = render(&docs);
        assert_eq!(text.matches(&line).count(), 4);
        assert!(text.contains("C1 #1-2") && text.contains("C1 #3 ") && text.contains("C1 #4 "));
        // Without the middle segment, there is no attested adjacent split.
        assert_eq!(
            render(&[docs[0].clone(), docs[2].clone()])
                .matches(&line)
                .count(),
            5
        );
    }
}

#[test]
fn oversized_turns_keep_their_only_copy_even_in_reverse_rank_order() {
    let words = format!("sizeable {}", "树".repeat(120));
    let mut docs = indexed_chunks(
        &[
            (MessageRole::User, &words),
            (MessageRole::Assistant, "distinct response"),
            (MessageRole::User, "distinct follow-up"),
        ],
        1,
    );
    docs.reverse();
    for render in [build_injection_system_prompt, build_evidence_system_prompt] {
        let text = render(&docs);
        assert_eq!(text.matches(&words).count(), 1);
        assert_eq!(text.matches("distinct response").count(), 1);
        assert_eq!(text.matches("distinct follow-up").count(), 1);
    }
}

#[test]
fn original_records_and_provenance_fit_the_budget_after_removing_overlap() {
    let docs = overlapping_pair();
    let main = build_injection_system_prompt(&docs);
    let tokens = estimate_evidence_tokens(&main);
    assert_eq!(pack_injection_memories(&docs, tokens), docs);
    assert_eq!(pack_injection_memories(&docs, tokens - 1).len(), 1);
    let text = build_evidence_system_prompt(&docs);
    let mut opts = EvidenceOptions {
        required_ids: docs.iter().map(|d| d.id.clone()).collect(),
        max_bytes: text.len(),
        max_estimated_tokens: estimate_evidence_tokens(&text),
        ..Default::default()
    };
    assert_eq!(pack_evidence(&docs, &[], &opts), docs);
    opts.max_bytes -= 1;
    assert_eq!(pack_evidence(&docs, &[], &opts).len(), 1);
    let (_, views) = pack_supplemental_turns(
        &input(),
        question_date(),
        &docs,
        &[],
        "",
        &EvidenceOptions::default(),
    );
    assert!(!views.is_empty());
    for v in views {
        assert!(!v.metadata.contains_key("overlap_prefix"));
        assert!(!v.metadata.contains_key("overlap_suffix"));
    }
}

#[test]
fn a_direct_reply_can_follow_a_rare_match_only_with_a_recorded_change_of_speaker() {
    let mut messages = vec![(MessageRole::User, "another topic"); 24];
    messages[7] = (MessageRole::User, "which orchard");
    messages[8] = (MessageRole::User, "over the lake");
    messages[9] = (MessageRole::User, "unrelated one");
    let mut docs = segments(&messages, 4096, 0);
    assert_eq!(docs.len(), 1);
    let pack = |docs: &[MemoryDocument]| {
        let (text, views) = pack_supplemental_turns(
            &input(),
            question_date(),
            docs,
            &[],
            "",
            &EvidenceOptions {
                max_bytes: 151,
                ..Default::default()
            },
        );
        assert!(text.len() <= 151);
        assert!(text.contains("which orchard"));
        assert!(!text.contains("unrelated one"));
        assert_eq!(views.len(), 1);
        text
    };
    docs[0]
        .metadata
        .insert("message_speakers".into(), json!({"7":1,"8":1,"9":2,"10":1}));
    assert!(pack(&docs).contains("9 C1-P2 user: over the lake"));
    for senders in [json!({"8":1,"9":1}), json!({"8":1,"10":2}), json!({"9":2})] {
        docs[0].metadata.insert("message_speakers".into(), senders);
        assert!(!pack(&docs).contains("over the lake"));
    }
}

#[tokio::test]
async fn spare_capacity_only_completes_already_selected_user_dialogues() {
    use MessageRole::{Assistant, User};
    use std::collections::BTreeSet;

    for case in ["dialogue", "same", "unknown", "reply", "no revision"] {
        let store = Arc::new(InMemoryStore::new());
        for n in 0..32 {
            let mut doc = segments(
                &[
                    (User, &format!("Orchard harvest? [ask{n}]")),
                    (User, &format!("Orchard this week. [answer{n}]")),
                    (
                        if case == "reply" { Assistant } else { User },
                        &format!("[context{n}] {}", "梨".repeat(430)),
                    ),
                ],
                4096,
                0,
            )
            .remove(0);
            doc.id = format!("segment-{n}");
            doc.node_id = format!("node-{n}");
            doc.conversation_id = format!("private-{n}");
            doc.created_at =
                chrono::DateTime::from_timestamp(1_700_000_000 + n * 86400, 0).unwrap();
            doc.metadata.insert(
                "message_speakers".into(),
                match case {
                    "same" => json!({"1":1,"2":1,"3":1}),
                    "unknown" => json!({"1":1,"2":2}),
                    _ => json!({"1":1,"2":2,"3":1}),
                },
            );
            if case != "no revision" {
                doc.metadata
                    .insert("source_conversation_revision".into(), json!(1));
            }
            store.store_document(doc).await.unwrap();
        }
        let engine = MemoryEngine::new(store, None, None);
        let mut required = BTreeSet::new();
        for cap in [2048, 4096, 8192, 16000, 32000] {
            let (request, packet) = engine
                .inject(injection_request("orchard", cap))
                .await
                .unwrap();
            let text = &request.messages[0].blocks[0].text;
            assert!(estimate_evidence_tokens(text) <= cap as usize);
            let mut visible = BTreeSet::new();
            for n in 0..32 {
                for key in ["ask", "answer", "context"] {
                    let tag = format!("[{key}{n}]");
                    match text.matches(&tag).count() {
                        0 => (),
                        1 => {
                            visible.insert(tag);
                        }
                        _ => panic!("Repeated {tag}"),
                    }
                }
            }
            assert!(required.is_subset(&visible));
            required = visible;
            let whole = packet
                .search
                .memories
                .iter()
                .filter(|d| !d.metadata.contains_key("excerpt_sequences"))
                .count();
            assert!(whole <= 16);
            if cap >= 16000 {
                if case == "dialogue" {
                    assert!(whole > 8, "{whole} whole records");
                } else {
                    assert_eq!(whole, 8, "{case}");
                }
            }
        }
    }
}

#[tokio::test]
async fn concentrated_follow_up_questions_yield_to_a_corroborated_conversation_opening() {
    use MessageRole::{Assistant, User};

    let scope = input();
    let long_reply =
        "Here are detailed archival notes on greenhouse humidity and paper grain. ".repeat(14);
    let make_conv = |cid: &str, pairs: &[(&str, &str)]| {
        let messages: Vec<UnifiedMessage> = pairs
            .iter()
            .flat_map(|(u, a)| {
                [
                    UnifiedMessage {
                        role: User,
                        text: (*u).to_string(),
                        ..Default::default()
                    },
                    UnifiedMessage {
                        role: Assistant,
                        text: (*a).to_string(),
                        ..Default::default()
                    },
                ]
            })
            .collect();
        let record = ConversationRecord {
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            conversation_id: cid.into(),
            revision: 1,
            messages,
            ..Default::default()
        };
        build_conversation_segments(&record, &scope.generation_id, 900, 0)
            .into_iter()
            .map(|mut seg| {
                seg.metadata
                    .insert("content_hash".into(), json!(seg.content_hash));
                seg.metadata
                    .insert("source_conversation_revision".into(), json!(1));
                MemoryDocument {
                    node_id: format!("node:segment:{}", seg.id),
                    id: seg.id,
                    user_id: seg.user_id,
                    workspace_id: scope.workspace_id.clone(),
                    conversation_id: seg.conversation_id,
                    generation_id: seg.generation_id,
                    status: "active".into(),
                    memory_type: MemoryType::Segment,
                    effective_score: 0.85,
                    created_at: chrono::DateTime::from_timestamp(1_710_000_000, 0).unwrap(),
                    content: seg.content,
                    metadata: seg.metadata,
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>()
    };

    let store = Arc::new(InMemoryStore::new());
    // Concentrated 4-segment conversation: two substantive statements + two generic follow-up questions.
    let c0_filler = "around the glasshouse walkway studio ".repeat(6);
    for doc in make_conv(
        "conv-riverside",
        &[
            (
                &format!(
                    "I visited the riverside conservatory for my orchid sketchbook [riverside-1] {c0_filler}."
                ),
                &long_reply,
            ),
            (
                &format!(
                    "I sketched the palm dome roof for my orchid sketchbook [riverside-2] {c0_filler}."
                ),
                &long_reply,
            ),
            (
                &format!(
                    "Can you suggest a clean index tab style for my orchid sketchbook binder {c0_filler}?"
                ),
                &long_reply,
            ),
            (
                &format!(
                    "Could you help me arrange blank dividers in my orchid sketchbook folder {c0_filler}?"
                ),
                &long_reply,
            ),
        ],
    ) {
        store.store_document(doc).await.unwrap();
    }

    // Corroborated 4-segment conversation whose segment-0 opening only matches one term ("sketchbook")
    // so it ranks behind the 15 multi-term segments and is squeezed out before joint rebalance.
    let c1_open = format!(
        "I hiked up to the cloud-forest glasshouse ridge and drew rare mountain blooms in my sketchbook [alpine-opening] {}.",
        "along the upper mossy terrace ".repeat(6)
    );
    for (idx, mut doc) in make_conv(
        "conv-alpine",
        &[
            (&c1_open, &long_reply),
            (
                &format!("I shaded the alpine conservatory sketch in my orchid sketchbook [alpine-2] {c0_filler}."),
                &long_reply,
            ),
            (
                &format!("Can you suggest a protective sleeve for carrying an orchid sketchbook to a conservatory sketch session {c0_filler}?"),
                &long_reply,
            ),
            (
                &format!("What smudge guard paper works best inside an orchid sketchbook during a conservatory sketch {c0_filler}?"),
                &long_reply,
            ),
        ],
    )
    .into_iter()
    .enumerate()
    {
        if idx == 0 {
            doc.effective_score = 0.35;
        }
        store.store_document(doc).await.unwrap();
    }

    // Additional singleton conversations fill the 2,048-token budget so [alpine-opening] cannot fit without yielding.
    for n in 0..8 {
        for mut doc in make_conv(
            &format!("conv-singleton-{n}"),
            &[(
                &format!(
                    "I noted conservatory study [singleton-{n}] in my orchid sketchbook {}.",
                    "beside the quiet fountain courtyard ".repeat(7)
                ),
                &long_reply,
            )],
        ) {
            doc.effective_score = 0.72 - (n as f64) * 0.01;
            store.store_document(doc).await.unwrap();
        }
    }

    let engine = MemoryEngine::new(store, None, None);
    let query = "Which conservatory locations did I sketch in my orchid sketchbook?";
    let (req_2048, pkt_2048) = engine.inject(injection_request(query, 2048)).await.unwrap();
    let text_2048 = &req_2048.messages[0].blocks[0].text;
    assert!(estimate_evidence_tokens(text_2048) <= 2048);
    assert!(
        text_2048.contains("[alpine-opening]"),
        "expected corroborated segment-0 opening to be recovered at 2048"
    );
    assert!(
        text_2048.contains("[riverside-1]") && text_2048.contains("[riverside-2]"),
        "substantive statements in concentrated conversation must stay locked"
    );
    assert!(
        pkt_2048
            .search
            .memories
            .iter()
            .any(|d| d.conversation_id == "conv-alpine" && d.content.contains("[alpine-opening]")),
        "source views must reflect the recovered opening"
    );

    let (req_4096, _) = engine.inject(injection_request(query, 4096)).await.unwrap();
    let text_4096 = &req_4096.messages[0].blocks[0].text;
    assert!(estimate_evidence_tokens(text_4096) <= 4096);
    for tag in [
        "[alpine-opening]",
        "[alpine-2]",
        "[riverside-1]",
        "[riverside-2]",
    ] {
        assert!(text_4096.contains(tag), "4096 window must retain {tag}");
    }
}

#[tokio::test]
async fn complementary_derived_records_keep_provenance_without_crowding_out_verbatim_turns() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        budget_tokens: i32,
        query: String,
        question_time: String,
        expected_fact_markers: Vec<String>,
        expected_event_markers: Vec<String>,
        required_verbatim_turns: Vec<String>,
    }
    let fx: Fixture = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/complementary_derived_injection.json"
    ))
    .unwrap();

    let scope = input();
    let store = Arc::new(InMemoryStore::new());
    let long_reply = format!(
        "Logged your stoneware kiln firing fees and studio notes. {}",
        "Keep pyrometer calibration logs and cone witness packs organized between firings. "
            .repeat(14)
    );

    let sessions = [
        (
            "conv-jan-delayed",
            "2025-02-05T14:00:00Z",
            "Paid $52 ten days ago; Received the delayed receipt today for the $52 stoneware kiln firing fee I paid ten days ago on January 26.",
        ),
        (
            "conv-feb10",
            "2025-02-10T11:00:00Z",
            "Paid $68 on my card at Northbrook Kiln on February 10 for stoneware kiln firing fees.",
        ),
        (
            "conv-feb23",
            "2025-02-23T15:00:00Z",
            "Paid $84 personally at Cedarhouse Studio on February 23 for stoneware kiln firing fees.",
        ),
    ];

    for (cid, dt_str, user_msg) in sessions {
        let dt: chrono::DateTime<chrono::Utc> = dt_str.parse().unwrap();
        let conv = ConversationRecord {
            revision: 1,
            created_at: dt,
            updated_at: dt,
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            conversation_id: cid.into(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: user_msg.into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: long_reply.clone(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        for mut seg in build_conversation_segments(&conv, &scope.generation_id, 2000, 1) {
            seg.metadata
                .insert("segment_index".into(), json!(seg.segment_index));
            seg.metadata
                .insert("source_conversation_revision".into(), json!(1));
            seg.metadata
                .insert("content_hash".into(), json!(seg.content_hash));
            store
                .store_document(MemoryDocument {
                    id: seg.id.clone(),
                    node_id: format!("node:segment:{}", seg.id),
                    user_id: scope.user_id.clone(),
                    workspace_id: scope.workspace_id.clone(),
                    generation_id: scope.generation_id.clone(),
                    conversation_id: cid.into(),
                    memory_type: MemoryType::Segment,
                    content: seg.content,
                    importance: 1.0,
                    decay_factor: 1.0,
                    activity_at: Some(dt),
                    created_at: dt,
                    updated_at: dt,
                    metadata: seg.metadata,
                    revision: 1,
                    status: "active".into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
    }

    // Add 10 verbose derived facts/summaries/events that would exhaust 2,048 tokens if uncapped
    let mut lead_fact = MemoryDocument {
        id: "fact-jan26".into(),
        node_id: "node:fact-jan26".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        conversation_id: "conv-jan-delayed".into(),
        memory_type: MemoryType::Fact,
        content: "User paid $52 for stoneware kiln firing fees on January 26, 2025.".into(),
        importance: 1.8,
        decay_factor: 1.5,
        valid_from: Some("2025-01-26T00:00:00Z".parse().unwrap()),
        activity_at: Some("2025-01-26T00:00:00Z".parse().unwrap()),
        created_at: "2025-02-05T14:00:00Z".parse().unwrap(),
        updated_at: "2025-02-05T14:00:00Z".parse().unwrap(),
        revision: 1,
        status: "active".into(),
        ..Default::default()
    };
    lead_fact
        .metadata
        .insert("category".into(), json!("finance"));
    lead_fact
        .metadata
        .insert("fact_key".into(), json!("kiln.jan26"));
    lead_fact.metadata.insert("subject".into(), json!("user"));
    lead_fact
        .metadata
        .insert("subject_scope".into(), json!("personal"));
    lead_fact
        .metadata
        .insert("source_session_time".into(), json!("2025-02-05"));
    store.store_document(lead_fact).await.unwrap();

    let mut pending_ev = MemoryDocument {
        id: "event-pending-refund".into(),
        node_id: "node:event-pending-refund".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        conversation_id: "conv-feb23".into(),
        memory_type: MemoryType::Event,
        content: "Submitted $35 stoneware kiln firing refund request pending studio review.".into(),
        importance: 1.7,
        decay_factor: 1.4,
        activity_at: Some("2025-02-25T15:00:00Z".parse().unwrap()),
        created_at: "2025-02-25T15:00:00Z".parse().unwrap(),
        updated_at: "2025-02-25T15:00:00Z".parse().unwrap(),
        revision: 1,
        status: "active".into(),
        ..Default::default()
    };
    pending_ev
        .metadata
        .insert("title".into(), json!("Kiln refund claim"));
    pending_ev
        .metadata
        .insert("status".into(), json!("pending"));
    pending_ev
        .metadata
        .insert("source_session_time".into(), json!("2025-02-25"));
    store.store_document(pending_ev).await.unwrap();

    for idx in 0..10 {
        let mut bloated = MemoryDocument {
            id: format!("fact-bloat-{idx}"),
            node_id: format!("node:fact-bloat-{idx}"),
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            generation_id: scope.generation_id.clone(),
            conversation_id: "conv-feb10".into(),
            memory_type: if idx % 2 == 0 {
                MemoryType::Summary
            } else {
                MemoryType::Fact
            },
            content: format!(
                "Stoneware kiln firing fees background archive note #{idx}: {}",
                "personal stoneware kiln firing schedule and studio shelf dimensions ".repeat(9)
            ),
            importance: 1.6,
            decay_factor: 1.3,
            revision: 1,
            status: "active".into(),
            ..Default::default()
        };
        bloated.metadata.insert("category".into(), json!("general"));
        bloated
            .metadata
            .insert("fact_key".into(), json!(format!("kiln.note.{idx}")));
        store.store_document(bloated).await.unwrap();
    }

    let engine = MemoryEngine::new(store, None, None);
    let q_now: chrono::DateTime<chrono::Utc> = fx.question_time.parse().unwrap();
    engine.set_clock(Some(Arc::new(move || q_now)));

    let mut req = injection_request(&fx.query, fx.budget_tokens);
    req.messages[0].source = Some(MessageSource {
        occurred_at: fx.question_time.clone(),
        ..Default::default()
    });
    let (injected, _) = engine.inject(req).await.unwrap();
    let prompt = &injected.messages[0].blocks[0].text;
    assert!(estimate_evidence_tokens(prompt) <= fx.budget_tokens as usize);

    for marker in &fx.expected_fact_markers {
        assert!(
            prompt.contains(marker),
            "missing fact provenance marker: {marker}\n{prompt}"
        );
    }
    for marker in &fx.expected_event_markers {
        assert!(
            prompt.contains(marker),
            "missing event provenance marker: {marker}\n{prompt}"
        );
    }
    for turn in &fx.required_verbatim_turns {
        assert!(
            prompt.contains(turn.trim_start_matches("user: ")),
            "derived records must not crowd out verbatim user turn: {turn}\n{prompt}"
        );
    }
    assert!(
        !prompt.contains("Stoneware kiln firing fees background archive note #0"),
        "covered conversation summary must not displace verbatim segments at 2048 budget"
    );
}

#[derive(serde::Deserialize)]
struct VisibleConvFixture {
    conv_id: String,
    date: String,
    user: String,
    duplicate_fact: String,
    quote: String,
}

#[derive(serde::Deserialize)]
struct OverflowConvFixture {
    conv_id: String,
    date: String,
    event_date: String,
    recorded_marker: String,
    valid_marker: String,
    scope_marker: String,
    rescued_fact: String,
    quote: String,
}

#[derive(serde::Deserialize)]
struct NovelDerivedDedupFixture {
    budget_tokens: i32,
    query: String,
    question_time: String,
    visible_conversations: Vec<VisibleConvFixture>,
    overflow_conversation: OverflowConvFixture,
    filler_fact: String,
}

#[tokio::test]
async fn covered_single_turn_derived_facts_are_suppressed_while_uncovered_overflow_facts_are_injected()
 {
    let fx: NovelDerivedDedupFixture = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/novel_derived_dedup.json"
    ))
    .unwrap();
    let scope = input();
    let store = Arc::new(InMemoryStore::new());

    for (idx, vc) in fx.visible_conversations.iter().enumerate() {
        let dt: chrono::DateTime<chrono::Utc> = vc.date.parse().unwrap();
        let mut seg = segments(
            &[
                (MessageRole::User, &vc.user),
                (MessageRole::Assistant, "Logged stoneware kiln receipt."),
            ],
            2048,
            0,
        )
        .remove(0);
        seg.id = format!("seg-vis-{idx}");
        seg.node_id = format!("node:seg-vis-{idx}");
        seg.conversation_id = vc.conv_id.clone();
        seg.created_at = dt;
        seg.updated_at = dt;
        seg.activity_at = Some(dt);
        store.store_document(seg).await.unwrap();

        let mut dup_fact = MemoryDocument {
            id: format!("fact-dup-{idx}"),
            node_id: format!("node:fact-dup-{idx}"),
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            generation_id: scope.generation_id.clone(),
            conversation_id: vc.conv_id.clone(),
            memory_type: MemoryType::Fact,
            content: vc.duplicate_fact.clone(),
            importance: 1.8,
            decay_factor: 1.5,
            valid_from: Some(dt),
            activity_at: Some(dt),
            created_at: dt,
            updated_at: dt,
            revision: 1,
            status: "active".into(),
            ..Default::default()
        };
        dup_fact
            .metadata
            .insert("category".into(), json!("finance"));
        dup_fact
            .metadata
            .insert("fact_key".into(), json!(format!("kiln.vis.{idx}")));
        dup_fact
            .metadata
            .insert("subject_scope".into(), json!("personal"));
        dup_fact.metadata.insert(
            "source_session_time".into(),
            json!(dt.format("%Y-%m-%d").to_string()),
        );
        dup_fact.metadata.insert(
            "source_quotes".into(),
            json!([{ "source_id": "msg-1", "sequence_num": 1, "quote": vc.quote }]),
        );
        store.store_document(dup_fact).await.unwrap();
    }

    // Overflow conversation: raw user message exceeds the entire 2,048-token budget on its own,
    // so neither Relevant Memories nor User excerpts can fit its verbatim turn, while its
    // extracted atomic Fact carries exact quote provenance + temporal/scope metadata.
    let ov = &fx.overflow_conversation;
    let ov_dt: chrono::DateTime<chrono::Utc> = ov.date.parse().unwrap();
    let ov_event_dt: chrono::DateTime<chrono::Utc> = ov.event_date.parse().unwrap();
    let verbose_user = format!(
        "{} {} {}",
        "Weekly studio maintenance reflection and bench arrangement log without extra figures."
            .repeat(85),
        ov.quote,
        "Careful cleanup of kiln shelves and pyrometer cables after closing.".repeat(85)
    );
    let mut ov_seg = segments(
        &[
            (MessageRole::User, &verbose_user),
            (
                MessageRole::Assistant,
                "Acknowledged verbose studio wrap-up.",
            ),
        ],
        32768,
        0,
    )
    .remove(0);
    ov_seg.id = "seg-overflow".into();
    ov_seg.node_id = "node:seg-overflow".into();
    ov_seg.conversation_id = ov.conv_id.clone();
    ov_seg.created_at = ov_dt;
    ov_seg.updated_at = ov_dt;
    ov_seg.activity_at = Some(ov_dt);
    store.store_document(ov_seg).await.unwrap();

    let mut ov_fact = MemoryDocument {
        id: "fact-overflow".into(),
        node_id: "node:fact-overflow".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        conversation_id: ov.conv_id.clone(),
        memory_type: MemoryType::Fact,
        content: ov.rescued_fact.clone(),
        importance: 1.7,
        decay_factor: 1.5,
        valid_from: Some(ov_event_dt),
        activity_at: Some(ov_event_dt),
        created_at: ov_dt,
        updated_at: ov_dt,
        revision: 1,
        status: "active".into(),
        ..Default::default()
    };
    ov_fact.metadata.insert("category".into(), json!("finance"));
    ov_fact
        .metadata
        .insert("fact_key".into(), json!("kiln.overflow.feb03"));
    ov_fact
        .metadata
        .insert("subject_scope".into(), json!("personal"));
    ov_fact.metadata.insert(
        "source_session_time".into(),
        json!(ov_dt.format("%Y-%m-%d").to_string()),
    );
    ov_fact.metadata.insert(
        "source_quotes".into(),
        json!([{ "source_id": "msg-1", "sequence_num": 1, "quote": ov.quote }]),
    );
    store.store_document(ov_fact).await.unwrap();

    let filler = MemoryDocument {
        id: "fact-filler".into(),
        node_id: "node:fact-filler".into(),
        user_id: scope.user_id.clone(),
        workspace_id: scope.workspace_id.clone(),
        generation_id: scope.generation_id.clone(),
        conversation_id: "conv-filler".into(),
        memory_type: MemoryType::Fact,
        content: fx.filler_fact.clone(),
        importance: 1.9,
        decay_factor: 1.5,
        revision: 1,
        status: "active".into(),
        ..Default::default()
    };
    store.store_document(filler).await.unwrap();

    let engine = MemoryEngine::new(store, None, None);
    let q_now: chrono::DateTime<chrono::Utc> = fx.question_time.parse().unwrap();
    engine.set_clock(Some(Arc::new(move || q_now)));

    let mut req = injection_request(&fx.query, fx.budget_tokens);
    req.messages[0].source = Some(MessageSource {
        occurred_at: fx.question_time.clone(),
        ..Default::default()
    });
    let (injected, _) = engine.inject(req).await.unwrap();
    let prompt = &injected.messages[0].blocks[0].text;
    assert!(estimate_evidence_tokens(prompt) <= fx.budget_tokens as usize);

    for vc in &fx.visible_conversations {
        assert!(
            prompt.contains(&vc.user),
            "expected visible verbatim user turn in prompt: {}\n{prompt}",
            vc.user
        );
        assert!(
            !prompt.contains(&vc.duplicate_fact),
            "already-visible single-turn quote must not duplicate derived paraphrase: {}\n{prompt}",
            vc.duplicate_fact
        );
    }
    assert!(
        prompt.contains(&ov.rescued_fact),
        "expected uncovered overflow fact to be rescued into [Memory Context]:\n{prompt}"
    );
    for marker in [&ov.recorded_marker, &ov.valid_marker, &ov.scope_marker] {
        assert!(
            prompt.contains(marker),
            "missing provenance marker {marker} on rescued overflow fact:\n{prompt}"
        );
    }
    assert!(
        !prompt.contains(&fx.filler_fact),
        "off-topic filler fact must not enter [Memory Context]:\n{prompt}"
    );
}
