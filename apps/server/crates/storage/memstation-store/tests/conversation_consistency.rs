use chrono::{Duration, Utc};
use memstation_domain::{
    Agent, ConversationRecord, DomainError, MessageRole, OutboxEvent, UnifiedMessage,
    UnifiedResponse, UsageRecord, UserRecord, personal_workspace_id,
};
use memstation_domain::{CandidateInput, MemoryDocument, MemoryType, SourceRef};
use memstation_domain::{IngestBatch, Integration, SourceEvent, SourcePart};
use memstation_store::{
    ConversationFinalizeInput, ConversationRepository, IdentityRepository, InMemoryStore,
    OutboxRepository, PostgresStore, UserRepository, default_migrations_dir, run_migrations,
};
use memstation_store::{IngestionRepository, LifecycleRepository, MemoryRepository};

async fn check_exchange(
    store: &(impl ConversationRepository + OutboxRepository),
    uid: &str,
    agent: &str,
) {
    let ws = personal_workspace_id(uid);
    let id = format!("conversation-{uid}");
    let mut conv = ConversationRecord {
        user_id: uid.into(),
        workspace_id: ws.clone(),
        agent_id: agent.into(),
        conversation_id: id.clone(),
        expected_revision: Some(0),
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "hello".into(),
            ..Default::default()
        }],
        response: Some(UnifiedResponse {
            usage: UsageRecord {
                total_tokens: 7,
                cache_creation_tokens: 2,
                ..Default::default()
            },
            ..Default::default()
        }),
        ..Default::default()
    };

    for revision in 0..=1 {
        conv.expected_revision = Some(revision);
        let (a, b) = tokio::join!(
            store.persist_exchange(conv.clone()),
            store.persist_exchange(conv.clone())
        );
        assert!(
            matches!(
                (&a, &b),
                (Ok(()), Err(DomainError::AccessConflict))
                    | (Err(DomainError::AccessConflict), Ok(()))
            ),
            "{a:?} {b:?}"
        );
    }
    let stored = store.get_conversation(uid, &id).await.unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.messages[0].text, "hello");
    let stats = store.get_token_usage_stats(uid, &ws).await.unwrap();
    assert_eq!(stats.total_tokens, 14);
    assert_eq!(stats.cache_creation_tokens, 4);

    conv.expected_revision = None;
    let wrong_agent = ConversationRecord {
        agent_id: "other".into(),
        ..conv.clone()
    };
    assert!(matches!(
        store.persist_exchange(wrong_agent).await,
        Err(DomainError::AccessConflict)
    ));
    let mut close = ConversationFinalizeInput {
        user_id: uid.into(),
        workspace_id: ws,
        conversation_id: id.clone(),
        idle_before: Some(stored.updated_at - Duration::seconds(1)),
        finalize_status: "timeout".into(),
        ..Default::default()
    };
    let event = OutboxEvent {
        user_id: uid.into(),
        aggregate_id: id.clone(),
        aggregate_type: "conversation".into(),
        event_type: "conversation.finalized".into(),
        ..Default::default()
    };
    assert!(
        !store
            .request_finalization(close.clone(), event.clone())
            .await
            .unwrap()
    );
    close.idle_before = None;
    close.expected_revision = Some(1);
    assert!(matches!(
        store
            .request_finalization(close.clone(), event.clone())
            .await,
        Err(DomainError::AccessConflict)
    ));
    close.expected_revision = Some(2);
    let (a, b) = tokio::join!(
        store.request_finalization(close.clone(), event.clone()),
        store.request_finalization(close, event)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(matches!(
        store.persist_exchange(conv).await,
        Err(DomainError::AccessConflict)
    ));
    assert_eq!(
        store
            .pending(Utc::now() + Duration::seconds(1), 1000)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.aggregate_id == id)
            .count(),
        1
    );
}

#[tokio::test]
async fn in_memory_exchange_consistency() {
    check_exchange(&InMemoryStore::new(), "exchange-user", "agent").await;
    check_sources(&InMemoryStore::new(), "source-user").await;
    check_decision(&InMemoryStore::new(), "candidate-user", "agent").await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database with pgvector"]
async fn postgres_exchange_consistency() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = PostgresStore::connect(&url, 5).await.unwrap();
    let dir = default_migrations_dir();
    let (a, b) = tokio::join!(
        run_migrations(store.pool(), &dir),
        run_migrations(store.pool(), &dir)
    );
    assert!(a.unwrap().applied.is_empty() || b.as_ref().unwrap().applied.is_empty());
    b.unwrap();
    let uid = uuid::Uuid::new_v4().to_string();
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
    store.ensure_personal_workspace(&uid, "Test").await.unwrap();
    let detail = store
        .create_agent(
            Agent {
                user_id: uid.clone(),
                name: "Test".into(),
                ..Default::default()
            },
            vec!["memory.read".into()],
        )
        .await
        .unwrap();
    check_exchange(&store, &uid, &detail.agent.id).await;
    check_decision(&store, &uid, &detail.agent.id).await;
    // PostgreSQL rejects a NUL byte in the usage model after the conversation
    // write. The whole exchange must roll back rather than lose accounting.
    let failed_id = format!("failed-{uid}");
    let result = store
        .persist_exchange(ConversationRecord {
            user_id: uid.clone(),
            workspace_id: personal_workspace_id(&uid),
            agent_id: detail.agent.id,
            conversation_id: failed_id.clone(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "one".into(),
                ..Default::default()
            }],
            response: Some(UnifiedResponse {
                model: "model\0".into(),
                usage: UsageRecord {
                    cache_creation_tokens: 1,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
    assert!(result.is_err());
    assert!(matches!(
        store.get_conversation(&uid, &failed_id).await,
        Err(DomainError::ConversationNotFound)
    ));
    check_sources(&store, &uid).await;
}

async fn check_sources(
    store: &(impl IdentityRepository + IngestionRepository + MemoryRepository + LifecycleRepository),
    uid: &str,
) {
    let ws = personal_workspace_id(uid);
    let integration = store
        .create_integration(Integration {
            user_id: uid.into(),
            workspace_id: ws.clone(),
            name: "Test".into(),
            kind: "chat".into(),
            external_space_id: "room".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let event = |id: &str, msg: &str, revision, value: &str| SourceEvent {
        event_id: id.into(),
        source_message_id: msg.into(),
        source_revision: revision,
        event_type: if value.is_empty() {
            "message.deleted"
        } else if revision == 1 {
            "message.created"
        } else {
            "message.edited"
        }
        .into(),
        parts: if value.is_empty() {
            vec![]
        } else {
            vec![SourcePart {
                part_type: "text".into(),
                text: value.into(),
                ..Default::default()
            }]
        },
        occurred_at: "2026-01-02T00:00:00Z".into(),
        ..Default::default()
    };
    let batch = |events| IngestBatch {
        integration_id: integration.id.clone(),
        workspace_id: ws.clone(),
        external_space_id: "room".into(),
        events,
        ..Default::default()
    };
    let create = event("create", "m", 1, "initial");
    let (a, b) = tokio::join!(
        store.ingest_batch(uid, "observer-a", batch(vec![create.clone()])),
        store.ingest_batch(uid, "observer-b", batch(vec![create.clone()])),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.accepted_sequence, 1);
    assert_eq!(a.events[0].sequence, b.events[0].sequence);
    assert_ne!(a.events[0].status, b.events[0].status);
    assert_eq!(a.events[0].message_id, b.events[0].message_id);
    let source_id = &a.events[0].message_id;
    let mut other = batch(vec![create]);
    other.partition_id = "different".into();
    assert!(matches!(
        store.ingest_batch(uid, "other", other).await,
        Err(DomainError::Conflict(_))
    ));
    let conflict = batch(vec![
        event("new", "n", 1, "rollback"),
        event("create", "m", 1, "changed"),
    ]);
    assert!(matches!(
        store.ingest_batch(uid, "conflict", conflict).await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(
        store
            .list_source_records(uid, &ws, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    let linked = |revision| MemoryDocument {
        id: format!("derived-{uid}-{revision}"),
        node_id: format!("node-derived-{uid}-{revision}"),
        user_id: uid.into(),
        workspace_id: ws.clone(),
        content: "linked content".into(),
        memory_type: MemoryType::Fact,
        source_refs: vec![SourceRef {
            workspace_id: ws.clone(),
            message_id: source_id.clone(),
            revision,
            ..Default::default()
        }],
        ..Default::default()
    };
    store.store_document(linked(1)).await.unwrap();
    store
        .get_document(uid, &linked(1).id, MemoryType::Fact)
        .await
        .unwrap();
    let edit = batch(vec![
        event("edit", "m", 3, "current"),
        event("older", "m", 2, "stale"),
    ]);
    assert_eq!(
        store
            .ingest_batch(uid, "edits", edit)
            .await
            .unwrap()
            .accepted_sequence,
        3
    );
    store
        .advance_stream_indexed(uid, &ws, &a.stream_id, 3, "current")
        .await
        .unwrap();
    store
        .advance_stream_indexed(uid, &ws, &a.stream_id, 2, "stale")
        .await
        .unwrap();
    assert!(
        store
            .advance_stream_indexed(uid, &ws, &a.stream_id, 4, "future")
            .await
            .is_err()
    );
    let marks = store.list_stream_watermarks(uid, &ws).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].generation_id, "current");
    assert_eq!(marks[0].indexed, 3);
    let current = store
        .get_source_record(uid, &ws, source_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.revision, 3);
    assert_eq!(current.parts[0].text, "current");
    assert!(matches!(
        store
            .get_document(uid, &linked(1).id, MemoryType::Fact)
            .await,
        Err(DomainError::NotFound(_))
    ));
    assert!(matches!(
        store.store_document(linked(1)).await,
        Err(DomainError::AccessConflict)
    ));
    store.store_document(linked(3)).await.unwrap();
    let deletion = batch(vec![
        event("del", "m", 4, ""),
        event("del2", "missing", 2, ""),
    ]);
    store.ingest_batch(uid, "deletion", deletion).await.unwrap();
    assert!(matches!(
        store
            .get_document(uid, &linked(3).id, MemoryType::Fact)
            .await,
        Err(DomainError::NotFound(_))
    ));
    assert!(matches!(
        store.store_document(linked(3)).await,
        Err(DomainError::AccessConflict)
    ));
    let page = store
        .lifecycle_document_page(uid, &ws, "", 1)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert!(
        !store
            .lifecycle_document_page(uid, &ws, &page[0].node_id, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let late = batch(vec![
        event("late", "missing", 1, "late"),
        event("later", "m", 5, "late edit"),
    ]);
    store.ingest_batch(uid, "late", late).await.unwrap();
    assert!(
        store
            .get_source_record(uid, &ws, source_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .list_source_records(uid, &ws, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let live = store
        .ingest_batch(
            uid,
            "retractable",
            batch(vec![event("fresh", "fresh", 1, "fresh")]),
        )
        .await
        .unwrap();
    let id = &live.events[0].message_id;
    let operation = store
        .create_operation(uid, &ws, "", "agent", "forget", Default::default())
        .await
        .unwrap();
    store
        .put_tombstone(memstation_store::MemoryTombstone {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: uid.into(),
            workspace_id: ws.clone(),
            partition_id: String::new(),
            target_id: id.clone(),
            target_type: "source".into(),
            operation_id: operation.id,
            cutoff: Utc::now(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
    assert!(
        store
            .get_source_record(uid, &ws, id)
            .await
            .unwrap()
            .is_none()
    );
}

async fn check_decision(
    store: &(impl LifecycleRepository + MemoryRepository),
    uid: &str,
    agent: &str,
) {
    let ws = personal_workspace_id(uid);
    let candidate = store
        .create_candidate(
            uid,
            &ws,
            agent,
            "agent",
            CandidateInput {
                kind: "fact".into(),
                content: "Uses Cargo".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let approve = || store.decide_candidate(uid, &ws, &candidate.id, candidate.revision, true);
    let (a, b) = tokio::join!(approve(), approve());
    let accepted = match (a, b) {
        (Ok(c), Err(DomainError::AccessConflict)) | (Err(DomainError::AccessConflict), Ok(c)) => c,
        other => panic!("unexpected approval results {other:?}"),
    };
    assert_eq!(accepted.status, "approved");
    assert!(matches!(
        store
            .decide_candidate(uid, &ws, &candidate.id, accepted.revision, false)
            .await,
        Err(DomainError::AccessConflict)
    ));
    let docs = store
        .list_documents(uid, "", &[MemoryType::Fact], 10)
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].node_id, accepted.result_node_id);
}
