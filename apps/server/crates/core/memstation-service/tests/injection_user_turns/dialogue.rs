use super::*;
use memstation_domain::{Agent, Partition, UserRecord};
use memstation_store::{
    IdentityRepository, PostgresStore, UserRepository, default_migrations_dir, run_migrations,
};

#[derive(serde::Deserialize)]
struct FollowUp {
    scenario: String,
    include: bool,
}

fn follow_ups() -> Vec<FollowUp> {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/eval/testdata/choice_successor.json"
    )))
    .unwrap()
}

#[tokio::test]
async fn scoped_follow_up_requires_verified_speakers_and_both_overlap_edges() {
    for case in follow_ups() {
        check_follow_up(Arc::new(InMemoryStore::new()), &case, "owner", "private").await;
    }
}

#[tokio::test]
#[ignore = "requires a dedicated empty PostgreSQL test database with pgvector"]
async fn postgres_scoped_follow_up() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = Arc::new(PostgresStore::connect(&url, 3).await.unwrap());
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
    let mut ran = 0;
    for case in follow_ups() {
        if !matches!(
            case.scenario.as_str(),
            "current"
                | "rebuilt"
                | "private"
                | "invalidated"
                | "wrong_revision"
                | "hash"
                | "no_room"
                | "edge"
                | "wrong_generation"
        ) {
            continue;
        }
        let user = uuid::Uuid::new_v4().to_string();
        store
            .upsert_user(
                UserRecord {
                    id: user.clone(),
                    name: "Owner".into(),
                    email: format!("{user}@example.test"),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        store
            .ensure_personal_workspace(&user, "Owner")
            .await
            .unwrap();
        let mut private = String::new();
        if case.scenario == "private" {
            let agent = store
                .create_agent(
                    Agent {
                        user_id: user.clone(),
                        name: "Assistant".into(),
                        ..Default::default()
                    },
                    vec!["memory.read".into()],
                )
                .await
                .unwrap()
                .agent;
            private = store
                .create_partition(Partition {
                    user_id: user.clone(),
                    workspace_id: personal_workspace_id(&user),
                    agent_id: agent.id,
                    audience_actor_ids: vec![agent.actor_id],
                    ..Default::default()
                })
                .await
                .unwrap()
                .id;
        }
        check_follow_up(store.clone(), &case, &user, &private).await;
        ran += 1;
    }
    assert_eq!(ran, 9);
}

/// Only the preceding subject has lexical support. A user clarification in
/// the next segment must remain scoped to that exact source and audience.
async fn check_follow_up<
    S: MemoryRepository + memstation_store::MemoryGenerationRepository + 'static,
>(
    store: Arc<S>,
    case: &FollowUp,
    user: &str,
    private: &str,
) {
    let id = case.scenario.as_str();
    let expected = case.include;
    let ask = match id {
        "recalled" => "What was your advice on the bicycle saddle?",
        "not_advice" => "Where is my bicycle saddle?",
        _ => "Can you recommend a bicycle saddle?",
    };
    let choice = match id {
        "conditional" => "If I decided to upgrade, I usually choose soft leather.",
        "hypothetical" => "I usually choose soft leather?",
        "ordinary" => "My luggage is stowed below.",
        _ => "I usually choose soft leather.",
    };
    let workspace = personal_workspace_id(user);
    let generation = if id == "rebuilt" {
        store
            .create_generation(memstation_domain::MemoryGeneration {
                generation_id: format!("gen-{}", uuid::Uuid::new_v4()),
                user_id: user.into(),
                workspace_id: workspace.clone(),
                status: "activated".into(),
                scope: "workspace".into(),
                is_active: true,
                embedding_version: 2,
                structure_version: 1,
                ..Default::default()
            })
            .await
            .unwrap()
            .generation_id
    } else {
        MemoryGenerationService::current_generation_id(&workspace)
    };
    let mut context = "I am replacing an old bicycle saddle.".to_string();
    if id == "unshown_scope" {
        context.push_str(&" The full workshop specifications are in the manual.".repeat(400));
    }
    let scope = context.as_str();
    let middle = "Start by looking at the instructions on the back page. ".repeat(50);
    for n in 0..=usize::from(id == "ambiguous") {
        let mut docs = segments(
            &[
                (MessageRole::User, scope),
                (MessageRole::Assistant, &middle),
                (
                    if id == "tool_not_user" {
                        MessageRole::Tool
                    } else {
                        MessageRole::User
                    },
                    choice,
                ),
            ],
            2000,
            usize::from(id != "no_overlap"),
        );
        assert_eq!(docs.len(), 3);
        for (i, d) in docs.iter_mut().enumerate() {
            d.user_id = user.into();
            d.workspace_id = workspace.clone();
            d.generation_id = generation.clone();
            d.status = "active".into();
            // Conversation creation time is common to every segment.
            // Individual insertion times cannot establish this identity.
            d.created_at = chrono::DateTime::from_timestamp(1_773_000_000 + i as i64, 0).unwrap();
            if id != "missing_session" {
                d.metadata.insert(
                    "session_started_at".into(),
                    json!("2026-03-01T06:12:04-04:00"),
                );
            }
            d.revision = 1;
            d.conversation_id = format!("topic-{n}-{user}");
            d.id = memstation_service::conversation::segment_id(
                &generation,
                &d.conversation_id,
                i as i32,
            );
            d.node_id = format!("node:segment:{}", d.id);
            d.metadata.insert("segment_index".into(), json!(i));
            d.metadata
                .insert("source_conversation_revision".into(), json!(4));
            if i == 2 {
                match id {
                    "wrong_generation" => d.generation_id = "prior".into(),
                    "wrong_workspace" => d.workspace_id = "other".into(),
                    "wrong_owner" => d.user_id = "other".into(),
                    "private" => d.partition_id = private.into(),
                    "invalidated" => d.status = "source_invalidated".into(),
                    "inactive" => d.status = "archived".into(),
                    "hash" => d.content.push('!'),
                    "identity" => d.id = "different".into(),
                    "no_followup" => continue,
                    "time" => {
                        d.metadata
                            .insert("message_times".into(), json!({"2":"2026-03-01T16:00:00Z"}));
                    }
                    "wrong_revision" => {
                        d.metadata
                            .insert("source_conversation_revision".into(), json!(5));
                    }
                    "recorded_speaker" => {
                        d.metadata.insert("message_speakers".into(), json!({"3":1}));
                    }
                    "role_boundary" => {
                        d.metadata.remove("assistant_turn_spans");
                    }
                    "edge" => {
                        d.metadata.remove("overlap_prefix");
                    }
                    _ => {}
                }
            }
            store.store_document(d.clone()).await.unwrap();
        }
    }
    let mut engine = MemoryEngine::new(store.clone(), None, None);
    if id == "rebuilt" {
        engine = engine.with_generations(Arc::new(MemoryGenerationService::new(
            store, "fixture", None,
        )));
    }
    if id == "no_room" {
        let mut cfg = engine.relation_recall_config();
        cfg.max_nodes = 2;
        engine.set_relation_recall_config(cfg);
    }
    let direct = engine
        .search(SearchInput {
            query: ask.into(),
            user_id: user.into(),
            workspace_id: workspace.clone(),
            generation_id: generation,
            ..input()
        })
        .await
        .unwrap();
    assert!(
        direct.memories.iter().any(|d| d.content.contains(scope)),
        "{id}"
    );
    assert!(
        !direct.memories.iter().any(|d| d.content.contains(choice)),
        "{id}"
    );
    for enabled in [false, true] {
        engine
            .set_evidence_config(EvidenceConfig {
                enabled,
                neighbor_turns: 0,
            })
            .unwrap();
        for cap in [2048, 4096] {
            let mut request = injection_request(ask, cap);
            request.user_id = user.into();
            request.workspace_id = workspace.clone();
            let (request, out) = engine.inject(request).await.unwrap();
            if id == "unshown_scope" {
                assert!(!expected);
                assert!(out.search.memories.is_empty());
                assert_eq!(request.messages.len(), 1);
                assert_eq!(request.messages[0].role, MessageRole::User);
                assert_eq!(request.messages[0].text, ask);
                assert!(request.messages[0].blocks.is_empty());
                continue;
            }
            let text = &request.messages[0].blocks[0].text;
            let found = text.contains(choice);
            assert_eq!(found, expected, "{id} enabled={enabled} budget={cap}");
            if found {
                assert!(text.contains(scope));
                assert_eq!(text.matches(choice).count(), 1);
            }
            assert_eq!(
                found,
                out.search
                    .memories
                    .iter()
                    .any(|d| d.content.contains(choice))
            );
            assert!(estimate_evidence_tokens(text) <= cap as usize);
            assert!(!text.contains("topic-0"));
        }
    }
}

#[tokio::test]
async fn official_reply_survives_injection_without_converting_advice_into_user_history() {
    let query = "Which shutter speed was written down for the cliff camera?";
    let lead = "Our cliff camera needs a different setup.";
    let answer = "Use a shutter speed of 1/500.";
    for (role, line, expect) in [
        (MessageRole::Assistant, answer, true),
        (MessageRole::Assistant, "It is on the shelf.", false),
        (MessageRole::Tool, answer, false),
        (MessageRole::System, answer, false),
    ] {
        let store = Arc::new(InMemoryStore::new());
        for i in 0..10 {
            let ask = if i == 0 {
                lead
            } else {
                "I will return that cliff camera tomorrow."
            };
            let reply = if i == 0 {
                line
            } else {
                "The office opens at noon."
            };
            let mut doc = segments(
                &[
                    (MessageRole::User, &format!("{ask} Case-{i}.")),
                    (
                        if i == 0 {
                            role.clone()
                        } else {
                            MessageRole::Assistant
                        },
                        &format!("{reply} {}", "detail ".repeat(129)),
                    ),
                ],
                2000,
                1,
            )
            .remove(0);
            doc.conversation_id = format!("trip-{i}");
            doc.id = format!("seg:trip-{i}:0");
            doc.node_id = format!("node:segment:{}", doc.id);
            doc.revision = 1;
            doc.status = "active".into();
            doc.metadata.insert("segment_index".into(), json!(0));
            doc.metadata
                .insert("source_conversation_revision".into(), json!(3));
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
            let mut shown = false;
            for cap in [1024, 2048, 4096] {
                let (out, packet) = engine.inject(injection_request(query, cap)).await.unwrap();
                let text = &out.messages[0].blocks[0].text;
                if cap < 4096 {
                    assert_eq!(text.contains(answer), expect, "{role:?} {enabled} {cap}");
                    for i in 0..10 {
                        assert_eq!(text.matches(&format!("Case-{i}.")).count(), 1);
                    }
                    assert!(!text.contains("The office opens at noon."));
                }
                assert!(!shown || text.contains(answer));
                shown = text.contains(answer);
                assert_eq!(text.matches(lead).count(), 1);
                assert!(estimate_evidence_tokens(text) <= cap as usize);
                assert_eq!(
                    shown,
                    packet
                        .search
                        .memories
                        .iter()
                        .any(|m| m.content.contains(answer))
                );
                for doc in packet
                    .search
                    .memories
                    .iter()
                    .filter(|m| m.metadata.contains_key("excerpt_sequences"))
                {
                    assert!(!doc.metadata.contains_key("assistant_turn_spans"));
                    assert!(!doc.content.contains(answer));
                }
            }
        }
    }
}
