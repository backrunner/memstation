use std::sync::Arc;

use memstation_domain::{
    ConversationRecord, MemoryDocument, MemoryType, MessageRole, MessageSource, Mode, SearchInput,
    UnifiedMessage, UnifiedRequest, personal_workspace_id,
};
use memstation_service::{
    EvidenceConfig, EvidenceOptions, MemoryEngine, MemoryGenerationService,
    build_conversation_segments,
    memory::{
        build_injection_system_prompt, estimate_evidence_tokens, evidence::MEMORY_READING_GUIDANCE,
        pack_supplemental_turns,
    },
};
use memstation_store::{InMemoryStore, MemoryRepository, PostgresStore};
use serde_json::json;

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

fn injection_request(query: &str, max_tokens: i32) -> UnifiedRequest {
    let scope = input();
    UnifiedRequest {
        user_id: scope.user_id,
        workspace_id: scope.workspace_id,
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: max_tokens,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: query.into(),
            ..Default::default()
        }],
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
    let (text, views) =
        pack_supplemental_turns(&input(), &docs, &[], "", &EvidenceOptions::default());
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
    let (text, views) =
        pack_supplemental_turns(&input(), &docs, &docs[..1], "", &EvidenceOptions::default());
    assert!(!text.contains("orchard is small"));
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].content, "user: but there is more space nearby");
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([3]));
    let (text, _) = pack_supplemental_turns(&input(), &docs, &[], "", &EvidenceOptions::default());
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
    let (text, views) = pack_supplemental_turns(&input(), &docs, &[], base, &opts);
    assert_eq!(views[0].content, "user: pear");
    assert!(estimate_evidence_tokens(&format!("{base}{text}")) <= 50);
    opts.max_bytes = base.len() + text.len() - 1;
    assert!(
        pack_supplemental_turns(&input(), &docs, &[], base, &opts)
            .0
            .is_empty()
    );
    opts.max_bytes += 1;
    assert_eq!(
        pack_supplemental_turns(&input(), &docs, &[], base, &opts).0,
        text
    );
    opts.max_bytes = 4096;
    opts.max_estimated_tokens = 200;
    assert_eq!(
        pack_supplemental_turns(&input(), &docs, &[], base, &opts).1[0].content,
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
    let req = injection_request("orchard", 512);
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
    let (injected, record) = engine
        .inject(injection_request("orchard", 2048))
        .await
        .unwrap();
    let prompt = &injected.messages[0].blocks[0].text;
    assert!(!prompt.contains("private-source-"));
    assert_eq!(record.search.memories.len(), 12);
    for doc in &primary {
        assert!(prompt.contains(&doc.content));
    }
    for view in &record.search.memories[8..] {
        assert!(view.metadata.contains_key("excerpt_sequences"));
        assert!(!view.content.contains("reply for plot"));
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

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL test database"]
async fn postgres_scoped_injection_isolation() {
    use memstation_domain::{Agent, Partition, UserRecord};
    use memstation_store::{
        IdentityRepository, UserRepository, default_migrations_dir, run_migrations,
    };

    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").expect("MEMSTATION_TEST_DATABASE_URL");
    let store = Arc::new(PostgresStore::connect(&url, 3).await.unwrap());
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();

    let suffix = uuid::Uuid::new_v4().to_string();
    let owner = format!("inj-owner-{suffix}");
    let other = format!("other-{suffix}");
    for uid in [&owner, &other] {
        store
            .upsert_user(
                UserRecord {
                    id: uid.clone(),
                    name: "Test".into(),
                    email: format!("{uid}@example.test"),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        store.ensure_personal_workspace(uid, "Test").await.unwrap();
    }
    let ws = personal_workspace_id(&owner);
    let agent = store
        .create_agent(
            Agent {
                user_id: owner.clone(),
                name: "Private notes".into(),
                ..Default::default()
            },
            vec!["memory.read".into()],
        )
        .await
        .unwrap()
        .agent;
    let private = store
        .create_partition(Partition {
            user_id: owner.clone(),
            workspace_id: ws.clone(),
            agent_id: agent.id,
            audience_actor_ids: vec![agent.actor_id],
            ..Default::default()
        })
        .await
        .unwrap();

    let make_seg = |cid: &str, uid: &str, wsid: &str, part: &str, text: &str| {
        let generation = MemoryGenerationService::current_generation_id(wsid);
        let conv = ConversationRecord {
            user_id: uid.to_string(),
            workspace_id: wsid.to_string(),
            conversation_id: cid.to_string(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: text.to_string(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: "recorded.".repeat(220),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut seg = build_conversation_segments(&conv, &generation, 8192, 0).remove(0);
        seg.metadata
            .insert("content_hash".into(), json!(seg.content_hash));
        seg.metadata
            .insert("source_conversation_revision".into(), json!(1));
        MemoryDocument {
            id: format!("seg:{cid}:{suffix}"),
            node_id: format!("node:seg:{cid}:{suffix}"),
            user_id: uid.to_string(),
            workspace_id: wsid.to_string(),
            partition_id: part.to_string(),
            generation_id: generation.clone(),
            conversation_id: cid.to_string(),
            memory_type: MemoryType::Segment,
            content: seg.content,
            metadata: seg.metadata,
            revision: 1,
            status: "active".into(),
            ..Default::default()
        }
    };

    store
        .store_document(make_seg(
            "visible-conv",
            &owner,
            &ws,
            "",
            "orchard trellis repair completed on north row",
        ))
        .await
        .unwrap();
    store
        .store_document(make_seg(
            "private-conv",
            &owner,
            &ws,
            &private.id,
            "orchard trellis secret private partition note",
        ))
        .await
        .unwrap();
    store
        .store_document(make_seg(
            "foreign-conv",
            &format!("other-{suffix}"),
            &personal_workspace_id(&format!("other-{suffix}")),
            "",
            "orchard trellis foreign user note",
        ))
        .await
        .unwrap();

    let engine = MemoryEngine::new(store, None, None);
    let req = UnifiedRequest {
        user_id: owner,
        workspace_id: ws,
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: 512,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "orchard trellis".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (injected, _) = engine.inject(req).await.unwrap();
    let prompt = &injected.messages[0].blocks[0].text;
    assert!(prompt.contains("orchard trellis repair completed on north row"));
    assert!(!prompt.contains("secret private partition note"));
    assert!(!prompt.contains("foreign user note"));
    assert!(!prompt.contains("visible-conv"));
}
