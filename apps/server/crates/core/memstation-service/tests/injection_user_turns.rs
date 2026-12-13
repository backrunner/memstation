use std::sync::Arc;

use memstation_domain::{
    ConversationRecord, MemoryDocument, MemoryType, MessageRole, Mode, SearchInput, UnifiedMessage,
    UnifiedRequest, personal_workspace_id,
};
use memstation_service::{
    EvidenceConfig, EvidenceOptions, MemoryEngine, MemoryGenerationService,
    build_conversation_segments,
    memory::{
        build_injection_system_prompt, estimate_evidence_tokens, evidence::MEMORY_READING_GUIDANCE,
        pack_supplemental_turns,
    },
};
use memstation_store::{InMemoryStore, MemoryRepository};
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
    for change in 0..9 {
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
            _ => {
                candidate.metadata.remove("content_hash");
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
fn simultaneous_conversations_stay_separate_and_turns_keep_source_order() {
    let mut docs = vec![
        scoped_turn("private-a", 9, "orchard has pears"),
        scoped_turn("private-b", 1, "orchard has oranges"),
        scoped_turn("private-a", 3, "orchard has apples"),
        scoped_turn("private-c", 1, "orchard has plums"),
    ];
    docs[3].created_at -= chrono::Duration::days(1);
    let (text, views) =
        pack_supplemental_turns(&input(), &docs, &[], "", &EvidenceOptions::default());
    assert_eq!(views.len(), 4);
    assert!(!text.contains("private-"));
    assert_eq!(text.matches("[2023-11-14T22:13:20Z]").count(), 2);
    assert!(text.contains("3 user: orchard has apples\n9 user: orchard has pears"));
    assert!(text.find("plums").unwrap() < text.find("oranges").unwrap());
    assert!(text.find("plums").unwrap() < text.find("apples").unwrap());
    for _ in 0..4 {
        assert_eq!(
            pack_supplemental_turns(&input(), &docs, &[], "", &EvidenceOptions::default()).0,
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
    let (text, views) = pack_supplemental_turns(&input(), &docs, &[], "", &opts);
    assert!(text.contains("orchard in bloom"));
    assert!(!text.contains("drawers"));
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].metadata["excerpt_sequences"], json!([3]));
    let mut denied = input();
    denied.memory_types = vec![MemoryType::Fact];
    assert!(
        pack_supplemental_turns(&denied, &docs, &[], "", &opts)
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
    let (weak, _) = pack_supplemental_turns(&input(), &docs, &[], "", &options);
    assert!(weak.contains("different subject"));
    let query = SearchInput {
        query: "orchard planting".into(),
        ..input()
    };
    let (text, views) = pack_supplemental_turns(&query, &docs, &[], "", &options);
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
    let (text, views) = pack_supplemental_turns(&input(), &docs, &docs[..1], "primary", &opts);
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
    let (extra, views) = pack_supplemental_turns(&input(), &docs, &primary, base, &options);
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
    let (text, views) = pack_supplemental_turns(&input(), &docs, &[], "", &opts);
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
    let (text, views) = pack_supplemental_turns(&input(), &docs, &[], "", &opts);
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
        let (text, _) = pack_supplemental_turns(&input(), &docs, &[], "old", &opts);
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
    let (expected, _) =
        pack_supplemental_turns(&input(), &docs[..4], &[], "", &EvidenceOptions::default());
    for n in 0..4 {
        docs.push(scoped_turn(&format!("brief-{n}"), 2, "yes"));
    }
    let options = EvidenceOptions {
        max_bytes: expected.len(),
        ..Default::default()
    };
    let (text, views) = pack_supplemental_turns(&input(), &docs, &[], "", &options);
    assert_eq!(views.len(), 4);
    assert_eq!(text, expected);
}
