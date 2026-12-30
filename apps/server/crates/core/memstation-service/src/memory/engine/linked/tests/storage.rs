//! Exercise source invalidation and the read boundary using both repositories.

use super::*;
use crate::build_conversation_segments;
use crate::memorygen::MemoryGenerationService;
use memstation_domain::{
    Agent, IngestBatch, Integration, SourceEvent, SourcePart, UserRecord, personal_workspace_id,
};
use memstation_store::{
    ConversationFinalizeInput, ConversationRepository, IdentityRepository, InMemoryStore,
    IngestionRepository, MemoryRepository, Observer, PostgresStore, UserRepository, WorkspaceRead,
    default_migrations_dir, run_migrations,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct CountReads(AtomicUsize);

#[async_trait::async_trait]
impl crate::ports::SourceContextReader for CountReads {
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

#[tokio::test]
async fn unavailable_source_filters_skip_the_current_turn_reader() {
    let (input, mut derived, raw, _) = sample();
    derived
        .metadata
        .insert("source_quotes".into(), json!([{"sequence_num": 1}]));
    let reader = Arc::new(CountReads::default());
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None)
        .with_source_context_reader(reader.clone());
    let fixture = fixture_case("workspace_packet");
    let docs = std::slice::from_ref(&derived);
    let options = crate::EvidenceOptions::default();
    for spec in fixture["restricted_projections"].as_array().unwrap() {
        let mut blocked: SearchInput = serde_json::from_value(spec.clone()).unwrap();
        blocked.user_id.clone_from(&input.user_id);
        blocked.workspace_id.clone_from(&input.workspace_id);
        blocked.generation_id.clone_from(&input.generation_id);
        let packet = engine
            .prepare_evidence(&blocked, docs, &options)
            .await
            .unwrap();
        assert_eq!(
            json!(reader.0.load(Ordering::Relaxed)),
            fixture["unauthorized_reads"],
            "{spec}"
        );
        assert!(packet.diagnostics.sources_disabled);
    }
    let mut inactive = input.clone();
    inactive.include_segments = false;
    assert!(matches!(
        engine.prepare_evidence(&inactive, &[raw], &options).await,
        Err(DomainError::AccessDenied)
    ));
    let mut unknown = input.clone();
    unknown.generation_id.clear();
    assert!(matches!(
        engine.prepare_evidence(&unknown, docs, &options).await,
        Err(DomainError::AccessDenied)
    ));
    let good = engine
        .prepare_evidence(&input, docs, &options)
        .await
        .unwrap();
    assert!(!good.diagnostics.sources_disabled);
    assert_eq!(
        json!(reader.0.load(Ordering::Relaxed)),
        fixture["authorized_reads"]
    );
}

#[tokio::test]
async fn both_packing_passes_reject_candidates_from_another_generation() {
    let (input, _, raw, _) = sample();
    let engine = MemoryEngine::new(Arc::new(InMemoryStore::new()), None, None);
    engine
        .set_evidence_config(crate::EvidenceConfig {
            enabled: true,
            neighbor_turns: 1,
        })
        .unwrap();
    let when = engine.now().date_naive();
    let mut old = raw.clone();
    old.id = "obsolete".into();
    old.node_id = "old-origin".into();
    old.generation_id = "obsolete".into();
    for (pool, head) in [(vec![], vec![old.clone()]), (vec![old], vec![raw.clone()])] {
        assert!(matches!(
            engine
                .pack_injection(&input, when, pool, head, 2048, true)
                .await,
            Err(DomainError::AccessDenied)
        ));
    }
    let key = MemoryDocument {
        id: "profile".into(),
        generation_id: String::new(),
        memory_type: MemoryType::KeyMemory,
        content: "Prefers short lists.".into(),
        source_refs: vec![],
        ..raw
    };
    let (items, _) = engine
        .pack_injection(&input, when, vec![], vec![key], 2048, true)
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "profile");
}

#[tokio::test]
async fn in_memory_source_revisions() {
    for speakers in [true, false] {
        check(Arc::new(InMemoryStore::new()), speakers).await;
    }
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn postgres_source_revisions() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = Arc::new(PostgresStore::connect(&url, 3).await.unwrap());
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
    for speakers in [true, false] {
        check(store.clone(), speakers).await;
    }
}

async fn check<T>(store: Arc<T>, speakers: bool)
where
    T: UserRepository
        + IdentityRepository
        + IngestionRepository
        + ConversationRepository
        + MemoryRepository
        + 'static,
{
    let (mut input, mut derived, _, case) = sample();
    let owner = format!("links-{}", uuid::Uuid::new_v4());
    let ws = personal_workspace_id(&owner);
    store
        .upsert_user(
            UserRecord {
                id: owner.clone(),
                name: "Contact".into(),
                email: format!("{owner}@example.test"),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    store
        .ensure_personal_workspace(&owner, "Contact")
        .await
        .unwrap();
    let agent = store
        .create_agent(
            Agent {
                user_id: owner.clone(),
                name: "Writer".into(),
                ..Default::default()
            },
            vec!["events.write".into()],
        )
        .await
        .unwrap()
        .agent;
    let integration = store
        .create_integration(Integration {
            user_id: owner.clone(),
            workspace_id: ws.clone(),
            name: "Observations".into(),
            kind: "chat".into(),
            external_space_id: "local".into(),
            agent_id: agent.id.clone(),
            allowed_event_types: vec!["message.created".into(), "message.edited".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    let observer = Observer {
        user_id: &owner,
        agent_id: &agent.id,
        window_bytes: 8192,
    };
    let event = |i: usize, text: &str, revision| SourceEvent {
        event_id: format!("event-{i}-{revision}"),
        event_type: if revision == 1 {
            "message.created"
        } else {
            "message.edited"
        }
        .into(),
        source_message_id: format!("item-{i}"),
        source_revision: revision,
        speaker: speakers.then(|| memstation_domain::SourceSpeaker {
            external_id: format!("volunteer-{}", i % 2),
            kind: "human".into(),
            ..Default::default()
        }),
        parts: vec![SourcePart {
            part_type: "text".into(),
            text: text.into(),
            ..Default::default()
        }],
        occurred_at: "2026-01-02T00:00:00Z".into(),
        ..Default::default()
    };
    let batch = |events| IngestBatch {
        integration_id: integration.id.clone(),
        workspace_id: ws.clone(),
        external_space_id: "local".into(),
        events,
        ..Default::default()
    };
    let events = case["turns"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, pair)| event(i, pair[1].as_str().unwrap(), 1))
        .collect();
    let receipt = store
        .ingest_batch(observer, "arrive", batch(events))
        .await
        .unwrap();
    let id = &receipt.events[0].conversation_id;
    let conversation = store.get_conversation(&owner, id).await.unwrap();
    let finalize = ConversationFinalizeInput {
        user_id: owner.clone(),
        workspace_id: ws.clone(),
        conversation_id: id.clone(),
        expected_revision: Some(conversation.revision),
        finalize_status: "ended".into(),
        reason: "explicit".into(),
        ..Default::default()
    };
    assert!(
        store
            .request_finalization(finalize.clone(), finalize.event())
            .await
            .unwrap()
    );
    input.user_id = owner.clone();
    input.workspace_id = ws.clone();
    input.generation_id = MemoryGenerationService::current_generation_id(&ws);
    let scope = WorkspaceRead::from_search(&input).unwrap();
    let mut segments = build_conversation_segments(&conversation, &input.generation_id, 8192, 0);
    assert_eq!(segments.len(), 1);
    store
        .replace_segments(&owner, id, &input.generation_id, segments.clone())
        .await
        .unwrap();
    let segment = segments.remove(0);
    derived.user_id = owner.clone();
    derived.workspace_id = ws.clone();
    derived.conversation_id = id.clone();
    derived.id = format!("summary-{owner}");
    derived.node_id = format!("node-{}", derived.id);
    derived.generation_id = input.generation_id.clone();
    derived.source_refs.clear();
    derived.content = derived.content.repeat(50);
    derived.metadata.insert(
        "source_conversation_revision".into(),
        json!(conversation.revision),
    );
    let mut raw = MemoryDocument {
        id: segment.id.clone(),
        node_id: format!("node-{}", segment.id),
        memory_type: MemoryType::Segment,
        content: segment.content,
        metadata: segment.metadata,
        ..derived.clone()
    };
    raw.metadata
        .insert("content_hash".into(), json!(segment.content_hash));
    raw.metadata.insert(
        "source_conversation_revision".into(),
        json!(conversation.revision),
    );
    store.store_document(raw.clone()).await.unwrap();
    store.store_document(derived.clone()).await.unwrap();
    let anchor = store
        .get_document(&owner, &derived.id, MemoryType::Summary)
        .await
        .unwrap();
    assert_eq!(anchor.source_refs.len(), receipt.events.len());
    assert!(
        store
            .load_source_segments(scope, &[id], 0)
            .await
            .unwrap()
            .is_none()
    );
    let visible = store
        .load_source_segments(scope, &[id, id], 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].node_id, raw.node_id);
    assert_eq!(visible[0].source_refs, anchor.source_refs);
    let engine = MemoryEngine::new(store.clone(), None, None);
    let pack = |request: SearchInput, inject| {
        let engine = &engine;
        let records = vec![anchor.clone()];
        async move {
            engine
                .pack_injection(
                    &request,
                    chrono::NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
                    records.clone(),
                    records,
                    2048,
                    inject,
                )
                .await
                .unwrap()
        }
    };
    let (selected, text) = pack(input.clone(), true).await;
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[1].node_id, raw.node_id);
    assert_eq!(selected[1].source_refs, anchor.source_refs);
    for pair in case["turns"].as_array().unwrap() {
        assert!(text.contains(pair[1].as_str().unwrap()));
    }
    let expected = case["turns"][0][1].as_str().unwrap();
    assert!(text.contains(expected));
    let mut denied = input.clone();
    denied.include_segments = false;
    for (request, inject) in [(denied, true), (input.clone(), false)] {
        let (records, prompt) = pack(request, inject).await;
        assert_eq!(records.len(), 1);
        assert!(!prompt.contains(expected));
    }
    store
        .ingest_batch(observer, "revise", batch(vec![event(0, "Changed", 2)]))
        .await
        .unwrap();
    assert!(
        store
            .load_source_segments(scope, &[id], 1)
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    // A prior result could have been invalidated after selection.
    let mut records = vec![anchor.clone()];
    let mut prompt = initial();
    engine
        .extend_linked_injection(&input, &mut records, &mut prompt, 2048, &visible)
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(prompt, initial());
}
