use chrono::{Duration, Utc};
use memstation_domain::{
    Agent, ConversationRecord, DomainError, MessageRole, MessageSource, OutboxEvent,
    UnifiedMessage, UnifiedResponse, UsageRecord, UserRecord, personal_workspace_id,
};
use memstation_domain::{CandidateInput, MemoryDocument, MemoryType, SourceRef};
use memstation_domain::{IngestBatch, Integration, SourceEvent, SourcePart};
use memstation_store::{
    ConversationFinalizeInput, ConversationRepository, IdentityRepository, InMemoryStore,
    OutboxRepository, PostgresStore, UserRepository, default_migrations_dir, run_migrations,
};
use memstation_store::{
    IngestionRepository, LifecycleRepository, MemoryGenerationRepository, MemoryRepository,
    MemorySourceSnapshot, PgVectorStore, VectorSearchInput, VectorStore, VectorUpsert,
};

async fn check_exchange(
    store: &(impl ConversationRepository + OutboxRepository + MemoryGenerationRepository),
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

    // Typed provenance must survive both insert and update. Arbitrary provider
    // metadata with a similar name is never a substitute for it.
    let origin = MessageSource {
        message_id: "opaque-message".into(),
        speaker_actor_id: "opaque-speaker".into(),
        occurred_at: "2026-11-30T23:58:02.123+08:00".into(),
    };
    conv.messages.push(UnifiedMessage {
        role: MessageRole::Assistant,
        text: "reply".into(),
        metadata: [("source".into(), serde_json::json!({"message_id":"forged"}))].into(),
        ..Default::default()
    });
    for revision in 0..=1 {
        conv.messages[0].source = (revision == 0).then(|| origin.clone());
        conv.messages[1].source = (revision == 1).then(|| origin.clone());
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
        let loaded = store.get_conversation(uid, &id).await.unwrap();
        store
            .put_source_snapshot(MemorySourceSnapshot {
                user_id: uid.into(),
                workspace_id: ws.clone(),
                conversation_id: id.clone(),
                snapshot_version: loaded.revision as i32,
                messages: conv.messages.clone(),
                message_count: conv.messages.len() as i32,
                content_status: "active".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let retained = store
            .get_latest_source_snapshot(uid, &ws, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retained.messages, conv.messages);
        assert_eq!(loaded.messages, conv.messages);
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
    let retired = check_sources(&store, &uid).await;
    let vectors = PgVectorStore::new(store.pool().clone());
    let vector_for = |doc: &MemoryDocument| VectorUpsert {
        user_id: uid.clone(),
        workspace_id: doc.workspace_id.clone(),
        partition_id: doc.partition_id.clone(),
        generation_id: doc.generation_id.clone(),
        node_id: doc.node_id.clone(),
        node_type: doc.memory_type.clone(),
        node_revision: doc.revision,
        vector: vec![1.0, 0.0, 0.0],
        ..Default::default()
    };
    // An edit outside the excerpt has retired its entire observed window.
    // A runner may have already finished embedding the old content.
    let late = vectors.upsert_embedding(vector_for(&retired)).await;
    assert!(
        matches!(late, Err(DomainError::MemoryTaskObsolete)),
        "{late:?}"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM memory_embeddings WHERE node_id = $1")
            .bind(&retired.node_id)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(count, 0);

    let mut active = MemoryDocument {
        user_id: uid.clone(),
        workspace_id: retired.workspace_id,
        generation_id: retired.generation_id,
        id: format!("rev-doc-{uid}"),
        node_id: format!("rev-node-{uid}"),
        memory_type: MemoryType::Impression,
        content: "Earlier version".into(),
        revision: 1,
        ..Default::default()
    };
    store.store_document(active.clone()).await.unwrap();
    let original = vector_for(&active);
    vectors.upsert_embedding(original.clone()).await.unwrap();
    let search = || {
        vectors.search_similar(VectorSearchInput {
            user_id: uid.clone(),
            workspace_id: active.workspace_id.clone(),
            generation_id: active.generation_id.clone(),
            query_vector: original.vector.clone(),
            top_k: 4,
            ..Default::default()
        })
    };
    assert_eq!(search().await.unwrap().len(), 1);
    active.content = "Updated version".into();
    store.store_document(active.clone()).await.unwrap();
    assert!(
        search().await.unwrap().is_empty(),
        "the old embedding must stop matching as soon as the text changes"
    );
    for stale in [
        original.clone(),
        VectorUpsert {
            node_revision: 2,
            partition_id: "other".into(),
            ..original.clone()
        },
        VectorUpsert {
            node_revision: 2,
            generation_id: "other".into(),
            ..original.clone()
        },
    ] {
        assert!(matches!(
            vectors.upsert_embedding(stale).await,
            Err(DomainError::MemoryTaskObsolete)
        ));
    }
    assert!(search().await.unwrap().is_empty());
    let fresh = VectorUpsert {
        node_revision: 2,
        vector: vec![0.0, 1.0, 0.0],
        ..original.clone()
    };
    vectors.upsert_embedding(fresh).await.unwrap();
    assert!(matches!(
        vectors.upsert_embedding(original.clone()).await,
        Err(DomainError::MemoryTaskObsolete)
    ));
    assert!(search().await.unwrap()[0].score.abs() < 1e-6);
}

async fn check_sources(
    store: &(
         impl IdentityRepository
         + IngestionRepository
         + MemoryRepository
         + LifecycleRepository
         + ConversationRepository
         + OutboxRepository
     ),
    uid: &str,
) -> MemoryDocument {
    let ws = personal_workspace_id(uid);
    store
        .ensure_personal_workspace(uid, "Reporter")
        .await
        .unwrap();
    let granted = store
        .create_agent(
            Agent {
                user_id: uid.to_owned(),
                name: "Observer".into(),
                ..Default::default()
            },
            vec!["events.write".into()],
        )
        .await
        .unwrap();
    let view = memstation_domain::AccessContext {
        user_id: uid.into(),
        workspace_id: ws.clone(),
        agent_id: granted.agent.id.clone(),
        capabilities: vec![memstation_domain::CAPABILITY_SOURCES_READ.into()],
        ..Default::default()
    };
    let scope = memstation_store::Observer {
        user_id: uid,
        agent_id: &granted.agent.id,
        window_bytes: 8192,
    };
    let integration = store
        .create_integration(Integration {
            user_id: uid.into(),
            workspace_id: ws.clone(),
            name: "Test".into(),
            kind: "chat".into(),
            external_space_id: "room".into(),
            agent_id: granted.agent.id.clone(),
            allowed_event_types: ["message.created", "message.edited", "message.deleted"]
                .map(String::from)
                .into(),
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
        store.ingest_batch(scope, "observer-a", batch(vec![create.clone()])),
        store.ingest_batch(scope, "observer-b", batch(vec![create.clone()])),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.accepted_sequence, 1);
    assert_eq!(a.events[0].sequence, b.events[0].sequence);
    assert_ne!(a.events[0].status, b.events[0].status);
    assert_eq!(a.events[0].message_id, b.events[0].message_id);
    let source_id = &a.events[0].message_id;
    let seen = store
        .get_conversation(uid, &a.events[0].conversation_id)
        .await
        .unwrap();
    assert_eq!(seen.messages.len(), 1);
    assert_eq!(
        seen.messages[0].source.as_ref().unwrap().message_id,
        *source_id
    );
    assert_eq!(seen.messages[0].text, "initial");
    assert!(matches!(
        store
            .ingest_batch(
                memstation_store::Observer {
                    agent_id: "ungranted",
                    ..scope
                },
                "denied",
                batch(vec![create.clone()])
            )
            .await,
        Err(DomainError::AccessDenied)
    ));
    let mut other = batch(vec![create]);
    other.partition_id = "different".into();
    assert!(matches!(
        store.ingest_batch(scope, "other", other).await,
        Err(DomainError::AccessDenied)
    ));
    let conflict = batch(vec![
        event("new", "n", 1, "rollback"),
        event("create", "m", 1, "changed"),
    ]);
    assert!(matches!(
        store.ingest_batch(scope, "conflict", conflict).await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(
        store.list_source_records(&view, 100).await.unwrap().len(),
        1
    );
    let after = store
        .get_conversation(uid, &seen.conversation_id)
        .await
        .unwrap();
    assert_eq!(after.messages, seen.messages);
    assert_eq!(after.revision, seen.revision);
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
    let finalize = ConversationFinalizeInput {
        user_id: uid.to_owned(),
        workspace_id: ws.clone(),
        conversation_id: seen.conversation_id.clone(),
        expected_revision: Some(seen.revision),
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
    let generated = MemoryDocument {
        conversation_id: seen.conversation_id.clone(),
        id: format!("automatic-{uid}"),
        node_id: format!("node-automatic-{uid}"),
        source_refs: vec![],
        ..linked(1)
    };
    store.store_document(generated.clone()).await.unwrap();
    assert_eq!(
        store
            .get_document(uid, &generated.id, MemoryType::Fact)
            .await
            .unwrap()
            .source_refs,
        linked(1).source_refs
    );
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
            .ingest_batch(scope, "edits", edit)
            .await
            .unwrap()
            .accepted_sequence,
        3
    );
    let marks = store.list_stream_watermarks(uid, &ws).await.unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].accepted, 3);
    assert_eq!(
        marks[0].indexed, 0,
        "edits and accepted-but-stale versions cannot skip pending work"
    );
    assert!(marks[0].generation_id.is_empty());
    let current = store
        .get_source_record(&view, source_id)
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
    assert!(
        store
            .get_document(uid, &generated.id, MemoryType::Fact)
            .await
            .is_err()
    );
    assert!(matches!(
        store.store_document(generated).await,
        Err(DomainError::AccessConflict)
    ));
    store.store_document(linked(3)).await.unwrap();
    let deletion = batch(vec![
        event("del", "m", 4, ""),
        event("del2", "missing", 2, ""),
    ]);
    store
        .ingest_batch(scope, "deletion", deletion)
        .await
        .unwrap();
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
    store.ingest_batch(scope, "late", late).await.unwrap();
    assert!(
        store
            .get_source_record(&view, source_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .list_source_records(&view, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let live = store
        .ingest_batch(
            scope,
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
    assert!(store.get_source_record(&view, id).await.unwrap().is_none());
    assert!(matches!(
        store
            .get_conversation(uid, &live.events[0].conversation_id)
            .await,
        Err(DomainError::ConversationNotFound)
    ));

    // Explicit API-budget pressure is measured with the real serialized
    // message including the structured source. Each of these fits alone.
    let bounded = memstation_store::Observer {
        window_bytes: 520,
        ..scope
    };
    let mut two = batch(vec![
        event("limit-a", "limit-a", 1, &"x".repeat(190)),
        event("limit-b", "limit-b", 1, &"y".repeat(190)),
    ]);
    two.thread_id = "byte-limit".into();
    let split = store
        .ingest_batch(bounded, "limit", two.clone())
        .await
        .unwrap();
    let first = &split.events[0].conversation_id;
    let second = &split.events[1].conversation_id;
    assert_ne!(first, second);
    assert_eq!(
        store
            .get_conversation(uid, first)
            .await
            .unwrap()
            .finalize_status,
        "ended"
    );
    let active = store.get_conversation(uid, second).await.unwrap();
    assert_eq!(active.finalize_status, "active");
    let deadlines = store
        .list_timed_out_conversations(Utc::now() + Duration::seconds(10), 100)
        .await
        .unwrap();
    assert!(
        !deadlines.iter().any(|c| c.conversation_id == *second),
        "event windows have a separate five minute deadline"
    );
    assert!(matches!(
        store.persist_exchange(active.clone()).await,
        Err(DomainError::AccessConflict)
    ));
    assert_eq!(
        store
            .ingest_batch(bounded, "limit", two.clone())
            .await
            .unwrap()
            .events,
        split.events
    );
    two.events = vec![
        event("extra", "extra", 1, "extra"),
        event("long", "long", 1, &"z".repeat(600)),
    ];
    assert!(matches!(
        store.ingest_batch(bounded, "overflow", two).await,
        Err(DomainError::Validation(_))
    ));
    assert_eq!(
        store.get_conversation(uid, second).await.unwrap().messages,
        active.messages
    );
    assert_eq!(
        store
            .pending(Utc::now() + Duration::seconds(1), 1000)
            .await
            .unwrap()
            .iter()
            .filter(|out| &out.aggregate_id == first)
            .count(),
        1
    );
    let mut hundred = batch(
        (0..100)
            .map(|index| {
                let name = format!("count-{index}");
                event(&name, &name, 1, "source")
            })
            .collect(),
    );
    hundred.thread_id = "count-limit".into();
    let counted = store
        .ingest_batch(
            memstation_store::Observer {
                window_bytes: 100000,
                ..scope
            },
            "count",
            hundred,
        )
        .await
        .unwrap();
    let window = &counted.events[0].conversation_id;
    assert!(counted.events.iter().all(|e| &e.conversation_id == window));
    let closed = store.get_conversation(uid, window).await.unwrap();
    assert_eq!(closed.messages.len(), 100);
    let segment_id = format!("part-{uid}");
    let part = memstation_domain::ConversationSegment {
        id: segment_id.clone(),
        user_id: uid.into(),
        conversation_id: window.clone(),
        generation_id: "gen".into(),
        segment_index: 1,
        start_sequence: 8,
        end_sequence: 11,
        message_count: 4,
        content: "user: source\nuser: source\nuser: source\nuser: source".into(),
        ..Default::default()
    };
    store
        .replace_segments(uid, window, "gen", vec![part.clone()])
        .await
        .unwrap();
    let doc = MemoryDocument {
        id: segment_id,
        node_id: format!("part-node-{uid}"),
        generation_id: "gen".into(),
        user_id: uid.into(),
        workspace_id: ws.clone(),
        conversation_id: window.clone(),
        memory_type: MemoryType::Segment,
        content: part.content.clone(),
        ..Default::default()
    };
    store.store_document(doc.clone()).await.unwrap();
    let saved = store
        .get_document_in_generation(uid, "gen", &doc.id, MemoryType::Segment)
        .await
        .unwrap();
    assert_eq!(
        saved
            .source_refs
            .iter()
            .map(|r| r.message_id.as_str())
            .collect::<Vec<_>>(),
        counted.events[7..11]
            .iter()
            .map(|e| e.message_id.as_str())
            .collect::<Vec<_>>()
    );
    let mut mismatched = doc.clone();
    mismatched.content.push_str(" altered");
    assert!(store.store_document(mismatched).await.is_err());
    let mut forged = doc.clone();
    forged.source_refs = vec![saved.source_refs[0].clone()];
    assert!(store.store_document(forged).await.is_err());
    let mut replacement = batch(vec![event(
        "change-away",
        "count-37",
        2,
        "edit outside excerpt",
    )]);
    replacement.thread_id = "count-limit".into();
    store
        .ingest_batch(
            memstation_store::Observer {
                window_bytes: 100000,
                ..scope
            },
            "outside",
            replacement,
        )
        .await
        .unwrap();
    assert!(
        store
            .get_document_in_generation(uid, "gen", &doc.id, MemoryType::Segment)
            .await
            .is_err()
    );
    let mut detached = doc.clone();
    detached.conversation_id.clear();
    assert!(store.store_document(detached).await.is_err());
    assert!(store.store_document(doc).await.is_err());
    assert_eq!(closed.finalize_status, "ended");
    assert_eq!(
        store
            .pending(Utc::now() + Duration::seconds(1), 1000)
            .await
            .unwrap()
            .iter()
            .filter(|out| &out.aggregate_id == window)
            .count(),
        1
    );
    saved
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
