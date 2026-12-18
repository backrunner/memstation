use super::*;
use memstation_domain::{
    AccessContext, Agent, CAPABILITY_EVENTS_WRITE, IngestBatch, Integration, SourceEvent,
    SourcePart, SourceSpeaker, UserRecord,
};
use memstation_service::IngestionService;
use memstation_store::{
    IdentityRepository, IngestionRepository, PgVectorStore, PostgresStore, UserRepository,
    default_migrations_dir, run_migrations,
};

// Other storage contracts deliberately leave their own outbox events in the
// shared disposable database. Do not dispatch or acknowledge another user's work.
struct FixtureOutbox {
    owner: String,
    inner: Arc<dyn OutboxRepository>,
}
#[async_trait]
impl OutboxRepository for FixtureOutbox {
    async fn enqueue(&self, event: OutboxEvent) -> DomainResult<()> {
        self.inner.enqueue(event).await
    }
    async fn pending(
        &self,
        now: chrono::DateTime<Utc>,
        limit: usize,
    ) -> DomainResult<Vec<OutboxEvent>> {
        Ok(self
            .inner
            .pending(now, 1000)
            .await?
            .into_iter()
            .filter(|event| event.user_id == self.owner)
            .take(limit)
            .collect())
    }
    async fn mark_processed(&self, id: &str, at: chrono::DateTime<Utc>) -> DomainResult<()> {
        self.inner.mark_processed(id, at).await
    }
    async fn mark_failed(&self, id: &str, at: chrono::DateTime<Utc>) -> DomainResult<()> {
        self.inner.mark_failed(id, at).await
    }
}

#[tokio::test]
async fn observed_stream_waits_for_indexed_prefix() {
    exercise(
        Arc::new(InMemoryStore::new()),
        Arc::new(InMemoryVectorStore::new()),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with pgvector"]
async fn postgres_observed_stream_waits_for_indexed_prefix() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = Arc::new(PostgresStore::connect(&url, 6).await.unwrap());
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
    let vectors = Arc::new(PgVectorStore::new(store.pool().clone()));
    exercise(store, vectors).await;
}

async fn exercise<S>(store: Arc<S>, vectors: Arc<dyn VectorStore>)
where
    S: 'static
        + IdentityRepository
        + IngestionRepository
        + ConversationRepository
        + OutboxRepository
        + MemoryRepository
        + MemoryGenerationRepository
        + UserRepository,
{
    let user = Uuid::new_v4().to_string();
    store
        .upsert_user(
            UserRecord {
                id: user.clone(),
                name: "Observer".into(),
                email: format!("{user}@example.test"),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    let ws = store
        .ensure_personal_workspace(&user, "Observer")
        .await
        .unwrap()
        .id;
    let agent = store
        .create_agent(
            Agent {
                user_id: user.clone(),
                name: "Reporter".into(),
                ..Default::default()
            },
            vec![CAPABILITY_EVENTS_WRITE.into()],
        )
        .await
        .unwrap()
        .agent;
    let integration = store
        .create_integration(Integration {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            agent_id: agent.id.clone(),
            name: "Observation".into(),
            kind: "chat".into(),
            external_space_id: "room".into(),
            allowed_event_types: vec![
                "message.created".into(),
                "message.edited".into(),
                "message.deleted".into(),
            ],
            ..Default::default()
        })
        .await
        .unwrap();
    let access = AccessContext {
        user_id: user.clone(),
        agent_id: agent.id.clone(),
        workspace_id: ws.clone(),
        capabilities: vec![CAPABILITY_EVENTS_WRITE.into()],
        ..Default::default()
    };
    let ingest = IngestionService::new(store.clone(), None, 8192);
    let conversation = ConversationService::new(store.clone(), 100, 8192);
    let queue = Arc::new(InMemoryQueue::new());
    let generations = Arc::new(MemoryGenerationService::new(
        store.clone(),
        "mock-embed-v1",
        Some(queue.clone()),
    ));
    let generation = generations.ensure_active(&user, &ws).await.unwrap();
    assert_eq!(
        generation.generation_id,
        MemoryGenerationService::current_generation_id(&ws)
    );
    let pending = Arc::new(FixtureOutbox {
        owner: user.clone(),
        inner: store.clone(),
    });
    let relay =
        OutboxRelay::new(pending, queue.clone()).with_authority(Arc::new(StoreTaskAuthority {
            conversations: Some(store.clone()),
            memories: Some(store.clone()),
            generations: Some(store.clone()),
            lifecycle: None,
        }));
    let mut services = WorkerServices::new(store.clone(), store.clone(), queue.clone());
    services.generations = Some(generations.clone());
    services.ingestion = Some(store.clone());
    services.vectors = Some(vectors.clone());
    services.embedding_model = "mock-embed-v1".into();
    services.embedder = Some(Arc::new(MockEmbedder::failing_first(1)));
    let extractor = Arc::new(InProcessExtractor::with_defaults(Arc::new(
        MockSpanExtractor::new(
            "mock-encoder",
            "0123456789abcdef0123456789abcdef01234567",
            "char",
        ),
    )));
    services.processing = Some(Arc::new(
        ProcessingService::with_in_process(
            ProcessingConfig {
                strategy: "lightweight".into(),
                ..Default::default()
            },
            extractor,
            None,
        )
        .unwrap(),
    ));
    let worker = WorkerRuntime::new(queue.clone(), services, WorkerConfig::default());
    let event = |name: &str, kind: &str, text: &str| SourceEvent {
        event_id: format!("created-{name}"),
        event_type: "message.created".into(),
        source_message_id: name.into(),
        source_revision: 1,
        occurred_at: "2026-12-01T01:30:00+08:00".into(),
        speaker: Some(SourceSpeaker {
            kind: kind.into(),
            external_id: format!("speaker-{kind}"),
            display_name: "Alex".into(),
            ..Default::default()
        }),
        delivery_status: if kind == "bot" {
            "confirmed".into()
        } else {
            String::new()
        },
        delivery_receipt: if kind == "bot" {
            format!("receipt-{name}")
        } else {
            String::new()
        },
        parts: vec![SourcePart {
            part_type: "text".into(),
            text: text.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let batch = |events| IngestBatch {
        integration_id: integration.id.clone(),
        workspace_id: ws.clone(),
        external_space_id: "room".into(),
        events,
        ..Default::default()
    };
    let mut receipts = Vec::new();
    for (key, events) in [
        (
            "first",
            vec![
                event("a", "human", "Where are the parts for the lathe?"),
                event("b", "bot", "In the Tokyo storage room."),
            ],
        ),
        ("next", vec![event("c", "human", "We chose the train.")]),
    ] {
        let input = batch(events);
        let receipt = ingest.observe(&access, key, input.clone()).await.unwrap();
        let id = &receipt.events[0].conversation_id;
        let win = ingest.get_window(&access, id).await.unwrap();
        let other = AccessContext {
            agent_id: Uuid::new_v4().to_string(),
            ..access.clone()
        };
        assert!(ingest.get_receipt(&other, &receipt.id).await.is_err());
        assert!(ingest.list_receipts(&other, 10).await.unwrap().is_empty());
        let admin = AccessContext {
            is_admin: true,
            ..access.clone()
        };
        assert_eq!(
            ingest.get_receipt(&admin, &receipt.id).await.unwrap().id,
            receipt.id
        );
        let private = AccessContext {
            partition_id: "separate".into(),
            ..admin
        };
        assert!(ingest.get_receipt(&private, &receipt.id).await.is_err());
        assert!(ingest.list_receipts(&private, 10).await.unwrap().is_empty());
        assert!(
            ingest
                .get_source(&private, &receipt.events[0].message_id)
                .await
                .is_err()
        );
        assert!(ingest.list_sources(&private, 10).await.unwrap().is_empty());
        let stored = store.get_conversation(&user, id).await.unwrap();
        assert_eq!(stored.messages.len(), input.events.len());
        for ((msg, ev), accepted) in stored
            .messages
            .iter()
            .zip(&input.events)
            .zip(&receipt.events)
        {
            let source = msg.source.as_ref().unwrap();
            assert_eq!(source.message_id, accepted.message_id);
            assert_eq!(source.occurred_at, ev.occurred_at);
            assert!(!source.speaker_actor_id.is_empty());
            assert_eq!(msg.text, ev.parts[0].text);
        }
        if key == "first" {
            assert_ne!(
                stored.messages[0].source.as_ref().unwrap().speaker_actor_id,
                stored.messages[1].source.as_ref().unwrap().speaker_actor_id
            );
            assert_eq!(stored.messages[1].role, MessageRole::Assistant);
        }
        assert!(
            conversation
                .request_finalization(ConversationFinalizeInput {
                    user_id: user.clone(),
                    workspace_id: ws.clone(),
                    conversation_id: id.clone(),
                    expected_revision: Some(win.revision),
                    finalize_status: "ended".into(),
                    reason: "explicit".into(),
                    ..Default::default()
                })
                .await
                .unwrap()
        );
        assert_eq!(relay.flush().await.unwrap().published, 1);
        worker.drain(15).await.unwrap();
        let snap = store
            .get_latest_source_snapshot(&user, &ws, id)
            .await
            .unwrap()
            .expect("finalization must retain typed sources before indexing");
        assert_eq!(snap.messages, stored.messages);
        let status = ingest.get_receipt(&access, &receipt.id).await.unwrap();
        assert_eq!(
            status.indexed_sequence, 0,
            "a failing vector must block all subsequent sequences"
        );
        assert_ne!(status.status, "complete");
        assert!(
            status.retry_count > 0 && status.next_retry_at.is_some(),
            "{status:?}"
        );
        receipts.push(receipt);
    }
    assert_ne!(
        receipts[0].events[0].conversation_id,
        receipts[1].events[0].conversation_id
    );
    assert_eq!(
        queue
            .move_due_retries(Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap(),
        1
    );
    worker.drain(15).await.unwrap();
    for receipt in &receipts {
        let done = ingest.get_receipt(&access, &receipt.id).await.unwrap();
        assert_eq!(done.status, "complete", "{done:?}");
        assert_eq!(done.generation_id, generation.generation_id);
        assert_eq!(done.indexed_sequence, 3);
    }
    store
        .record_step(memstation_store::IngestionStep {
            user_id: &user,
            workspace_id: &ws,
            conversation_id: &receipts[0].events[0].conversation_id,
            generation_id: "obsolete-generation",
            node_id: "",
            task_type: "summary.generate",
            outcome: memstation_store::IngestionOutcome::Failed {
                retries: 1,
                retry_at: None,
                dead_letter: true,
            },
        })
        .await
        .unwrap();
    let marks = store.list_stream_watermarks(&user, &ws).await.unwrap();
    assert_eq!(marks[0].generation_id, generation.generation_id);
    assert_eq!((marks[0].indexed, marks[0].accepted), (3, 3));
    let hits = vectors
        .search_similar(VectorSearchInput {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            generation_id: generation.generation_id.clone(),
            embedding_version: 1,
            embedding_model: "mock-embed-v1".into(),
            allowed_types: vec![MemoryType::Segment],
            query_vector: MockEmbedder::vector_for("Tokyo storage"),
            top_k: 4,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    let docs = store
        .list_documents_by_conversation(
            &user,
            &generation.generation_id,
            &receipts[0].events[0].conversation_id,
            true,
        )
        .await
        .unwrap();
    let doc = docs
        .iter()
        .find(|d| d.memory_type == MemoryType::Segment)
        .unwrap();
    assert_eq!(doc.node_id, hits[0].node_id);
    assert!(doc.content.contains("Tokyo storage"));
    assert_eq!(doc.source_refs.len(), 2);
    let repair = ingest
        .observe(
            &access,
            "withdraw",
            batch(vec![SourceEvent {
                event_id: "withdraw-b".into(),
                source_message_id: "b".into(),
                event_type: "message.deleted".into(),
                source_revision: 2,
                occurred_at: "2026-12-02T00:00:00Z".into(),
                ..Default::default()
            }]),
        )
        .await
        .unwrap();
    assert!(
        store
            .list_documents_by_node_ids(
                &user,
                &generation.generation_id,
                std::slice::from_ref(&doc.node_id)
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(relay.flush().await.unwrap().published, 1);
    worker.drain(15).await.unwrap();
    let refreshed = ingest.get_receipt(&access, &repair.id).await.unwrap();
    assert_eq!(refreshed.indexed_sequence, 4, "{refreshed:?}");
    assert!(
        store
            .get_latest_source_snapshot(&user, &ws, &receipts[0].events[0].conversation_id)
            .await
            .unwrap()
            .is_none()
    );
    let fixed = store
        .get_conversation(&user, &repair.events[0].conversation_id)
        .await
        .unwrap();
    assert_eq!(fixed.messages.len(), 1);
    assert!(fixed.messages[0].text.contains("lathe"));

    // Rebuilding a workspace with previously indexed windows must preserve
    // the old generation, including its sources, until activation succeeds.
    let (building, _) = generations
        .create_rebuild(CreateRebuildInput {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            scope: "workspace".into(),
            embedding_model: "mock-embed-v2".into(),
            activate_on_success: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(matches!(
        generations
            .activate_generation(&user, &ws, &building.generation_id)
            .await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(
        generations
            .ensure_active(&user, &ws)
            .await
            .unwrap()
            .generation_id,
        generation.generation_id
    );
    let mut expected = [
        fixed.conversation_id.clone(),
        receipts[1].events[0].conversation_id.clone(),
    ];
    expected.sort();
    for (after, want) in [
        ("", &expected[..1]),
        (expected[0].as_str(), &expected[1..]),
        (expected[1].as_str(), &expected[..0]),
    ] {
        assert_eq!(
            store
                .rebuild_conversation_page(&user, &ws, after, 1)
                .await
                .unwrap(),
            want
        );
    }
    // Simulate a crash after the first registration but before discovery
    // was committed. Resume from the closed windows, excluding the retired one.
    let first = store
        .get_latest_source_snapshot(&user, &ws, &fixed.conversation_id)
        .await
        .unwrap()
        .unwrap();
    store
        .put_generation_source(memstation_store::MemoryGenerationSource {
            snapshot_id: first.snapshot_id,
            generation_id: building.generation_id.clone(),
            user_id: user.clone(),
            workspace_id: ws.clone(),
            conversation_id: first.conversation_id,
            source_hash: first.source_hash,
            status: "pending".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    worker.drain(50).await.unwrap();
    let target = generations
        .get_generation(&user, &ws, &building.generation_id)
        .await
        .unwrap();
    assert!(target.is_active, "{target:?}");
    assert_eq!(target.processed_count, 2);
    for window in [
        &fixed.conversation_id,
        &receipts[1].events[0].conversation_id,
    ] {
        let previous = store
            .list_documents_by_conversation(&user, &generation.generation_id, window, true)
            .await
            .unwrap();
        let replay = store
            .list_documents_by_conversation(&user, &target.generation_id, window, true)
            .await
            .unwrap();
        let before = previous
            .iter()
            .find(|d| d.memory_type == MemoryType::Segment)
            .unwrap();
        let after = replay
            .iter()
            .find(|d| d.memory_type == MemoryType::Segment)
            .unwrap();
        let expected_revision = &before.metadata["source_conversation_revision"];
        assert!(expected_revision.as_i64().is_some_and(|rev| rev > 0));
        for doc in previous.iter().chain(&replay) {
            assert_eq!(
                doc.metadata.get("source_conversation_revision"),
                Some(expected_revision)
            );
        }
        assert_ne!(before.node_id, after.node_id);
        assert_eq!(before.content, after.content);
        assert_eq!(before.source_refs, after.source_refs);
        assert_eq!(before.source_refs.len(), 1);
        for key in [
            "session_started_at",
            "message_times",
            "message_speakers",
            "source_conversation_revision",
        ] {
            assert_eq!(before.metadata.get(key), after.metadata.get(key), "{key}");
        }
        let previous_nodes = previous
            .iter()
            .map(|d| &d.node_id)
            .collect::<std::collections::HashSet<_>>();
        assert!(
            replay
                .iter()
                .all(|doc| !previous_nodes.contains(&doc.node_id))
        );
        assert_eq!(previous.len(), replay.len());
    }
    let rebuilt_hits = vectors
        .search_similar(VectorSearchInput {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            generation_id: target.generation_id.clone(),
            embedding_version: target.embedding_version,
            embedding_model: target.embedding_model.clone(),
            allowed_types: vec![MemoryType::Segment],
            query_vector: MockEmbedder::vector_for("lathe"),
            top_k: 4,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rebuilt_hits.len(), 2);
    let current = ingest.get_receipt(&access, &repair.id).await.unwrap();
    assert_eq!(current.generation_id, target.generation_id);
    assert_eq!(current.indexed_sequence, 4);
    assert_eq!(current.status, "complete");
    let marks = store.list_stream_watermarks(&user, &ws).await.unwrap();
    assert_eq!(marks[0].generation_id, target.generation_id);
    assert_eq!((marks[0].indexed, marks[0].accepted), (4, 4));

    // Rollback is valid while the prior index still covers every live revision.
    generations
        .activate_generation(&user, &ws, &generation.generation_id)
        .await
        .unwrap();
    let old = ingest.get_receipt(&access, &repair.id).await.unwrap();
    assert_eq!(
        (old.generation_id.as_str(), old.indexed_sequence),
        (generation.generation_id.as_str(), 4)
    );
    // Revising a staged node after its vector succeeded must close the gate
    // again. Neither activation nor the receipt can change on this error.
    let staged = store
        .list_documents_by_conversation(&user, &target.generation_id, &fixed.conversation_id, true)
        .await
        .unwrap()
        .into_iter()
        .find(|doc| doc.memory_type == MemoryType::Segment)
        .unwrap();
    store.store_document(staged).await.unwrap();
    assert!(matches!(
        generations
            .activate_generation(&user, &ws, &target.generation_id)
            .await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(
        generations
            .ensure_active(&user, &ws)
            .await
            .unwrap()
            .generation_id,
        generation.generation_id
    );
    let kept = ingest.get_receipt(&access, &repair.id).await.unwrap();
    assert_eq!(kept.generation_id, generation.generation_id);
    assert_eq!(kept.indexed_sequence, 4);
}
