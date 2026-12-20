//! Comprehensive end-to-end integration tests for `memstation-worker`:
//!
//! - Full conversation finalization -> outbox -> summary -> embedding -> analysis (with fact
//!   supersession) -> key memory reconcile -> vector store recall pipeline
//! - Lightweight & hybrid `ProcessingPolicy` source indexing with in-process `MockSpanExtractor`
//! - Zero-downtime memory generation rebuild (`memory.generation.rebuild` ->
//!   `memory.rebuild.conversation` -> `memory.rebuild.activate`)
//! - Queue retry backoff, dead-letter archiving, `QueueInspector` stats & `run_task` requeue,
//!   and `WorkerRuntime` bounded concurrency + graceful shutdown
//! - `OutboxRelay` with `StoreTaskAuthority` obsolete-task skipping
//! - `memory.lifecycle.execute` & fail-closed HMAC `DeletionJournal` verification/replay

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_cache::JsonStore;
use memstation_config::ProcessingConfig;
use memstation_domain::{
    ConversationRecord, DomainError, DomainResult, EmbeddingInput, EmbeddingResult, ForgetSelector,
    KeyMemory, MEMORY_RELATION_DERIVED_FROM, MEMORY_RELATION_MENTIONS_ENTITY, MemoryDocument,
    MemoryType, MessageRole, OutboxEvent, TaskMessage, UnifiedMessage, metadata_bool,
    metadata_string, personal_workspace_id,
};
use memstation_extractor::{InProcessExtractor, MockSpanExtractor};
use memstation_service::{
    AnalysisService, ConversationService, CreateRebuildInput, Embedder, MemoryGenerationService,
    MemoryLlmGenerator, MemoryLlmRequest, ProcessingService, TaskPublisher,
};
use memstation_store::{
    AuditRepository, ConversationFinalizeInput, ConversationRepository, DeletionIntent,
    DeletionJournal, FileDeletionJournal, InMemoryStore, InMemoryVectorStore, LifecycleRepository,
    MemoryGenerationRepository, MemoryRepository, OutboxRepository, VectorSearchInput, VectorStore,
};
use memstation_worker::{
    DeletionRecoveryDeps, EVENT_CONVERSATION_FINALIZED, EmbeddingDeletePayload, InMemoryQueue,
    KeyMemoryGraphSyncPayload, LifecycleExecutePayload, OutboxRelay, QUEUE_CRITICAL, QUEUE_DEFAULT,
    QueueBackend, QueueConfig, QueueInspector, STATE_ARCHIVED, STATE_PENDING, STATE_RETRY,
    Scheduler, SchedulerConfig, StoreTaskAuthority, TYPE_EMBEDDING_DELETE,
    TYPE_KEY_MEMORY_GRAPH_SYNC, TYPE_LIFECYCLE_EXECUTE, WorkerConfig, WorkerRuntime,
    WorkerServices, payload_to_map, verify_and_replay_deletion_journal,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

#[path = "worker_integration/observed.rs"]
mod observed;

/// Deterministic mock LLM returning grounded JSON payloads for summary & analysis batches.
struct MockMemoryLlm {
    supersede_fact_id: Option<String>,
    summary_calls: AtomicUsize,
    analysis_calls: AtomicUsize,
}

impl MockMemoryLlm {
    fn new(supersede_fact_id: Option<String>) -> Self {
        Self {
            supersede_fact_id,
            summary_calls: AtomicUsize::new(0),
            analysis_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl MemoryLlmGenerator for MockMemoryLlm {
    async fn generate(&self, request: &MemoryLlmRequest) -> DomainResult<Value> {
        if request.task.starts_with("summary.") {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({
                "summary": "User relocated from Seattle to Tokyo and builds Rust storage engines.",
                "topic_label": "relocation_and_rust",
                "keywords": ["tokyo", "rust", "storage"],
                "importance": 1.5,
                "decay_factor": 1.2
            }));
        }

        if request.task.starts_with("analysis.") {
            self.analysis_calls.fetch_add(1, Ordering::SeqCst);
            let supersedes: Vec<String> = self.supersede_fact_id.iter().cloned().collect();
            return Ok(json!({
                "facts": [
                    {
                        "key": "user.city",
                        "category": "location",
                        "subject": "user",
                        "content": "I moved to Tokyo and now build Rust storage engines.",
                        "importance": 1.7,
                        "decay_factor": 1.5,
                        "confidence": 0.95,
                        "supersedes": supersedes,
                        "quotes": [
                            {
                                "source_id": "msg-1",
                                "text": "I moved to Tokyo and now build Rust storage engines."
                            }
                        ]
                    }
                ],
                "impression": {
                    "content": "User is enthusiastic about systems engineering in Tokyo.",
                    "importance": 1.2,
                    "decay_factor": 1.1,
                    "confidence": 0.9,
                    "quotes": [
                        {
                            "source_id": "msg-1",
                            "text": "I moved to Tokyo and now build Rust storage engines."
                        }
                    ]
                },
                "items": [
                    {
                        "key": "entity_tokyo",
                        "type": "entity",
                        "title": "Tokyo",
                        "status": "active",
                        "entity_kind": "location",
                        "canonical_name": "Tokyo",
                        "content": "Tokyo is the user's current city.",
                        "importance": 1.3,
                        "decay_factor": 1.4,
                        "confidence": 0.92,
                        "quotes": [
                            {
                                "source_id": "msg-1",
                                "text": "Tokyo"
                            }
                        ]
                    }
                ],
                "episodes": [
                    {
                        "key": "ep_relocation",
                        "title": "Relocation to Tokyo",
                        "time_anchor": "2026-12",
                        "content": "User announced moving to Tokyo to build Rust storage engines.",
                        "importance": 1.4,
                        "decay_factor": 1.3,
                        "confidence": 0.9,
                        "quotes": [
                            {
                                "source_id": "msg-1",
                                "text": "I moved to Tokyo"
                            }
                        ]
                    }
                ],
                "relations": [
                    {
                        "source_key": "user.city",
                        "target_key": "entity_tokyo",
                        "type": "mentions_entity",
                        "weight": 0.95
                    }
                ]
            }));
        }

        Err(DomainError::Validation(format!(
            "unexpected mock LLM task: {}",
            request.task
        )))
    }

    fn generation_policy_id(&self) -> String {
        "mock-llm-v1".into()
    }
}

/// Deterministic 4-dim bag-of-keywords mock embedder so cosine similarity works in tests.
struct MockEmbedder {
    calls: AtomicUsize,
    fail_first: AtomicUsize,
}

impl MockEmbedder {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_first: AtomicUsize::new(0),
        }
    }

    fn failing_first(n: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail_first: AtomicUsize::new(n),
        }
    }

    fn vector_for(text: &str) -> Vec<f32> {
        let lower = text.to_ascii_lowercase();
        let mut v = vec![
            if lower.contains("tokyo") { 1.0 } else { 0.1 },
            if lower.contains("rust") { 1.0 } else { 0.1 },
            if lower.contains("seattle") { 1.0 } else { 0.05 },
            if lower.contains("storage") { 1.0 } else { 0.1 },
        ];
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        v
    }
}

#[async_trait]
impl Embedder for MockEmbedder {
    async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let fail_limit = self.fail_first.load(Ordering::SeqCst);
        if call < fail_limit {
            return Err(DomainError::Unavailable("transient embedder outage".into()));
        }
        Ok(EmbeddingResult {
            model: if input.model.is_empty() {
                "mock-embed-v1".into()
            } else {
                input.model
            },
            vector: Self::vector_for(&input.text),
            tokens: 12,
        })
    }
}

#[tokio::test]
async fn end_to_end_finalization_outbox_summary_analysis_supersession_keymemory_and_vectors() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let cache = JsonStore::in_memory(Duration::from_secs(60));
    let ws = personal_workspace_id("u1");

    let generations = Arc::new(MemoryGenerationService::new(
        Arc::clone(&store) as Arc<dyn MemoryGenerationRepository>,
        "mock-embed-v1",
        Some(Arc::clone(&queue) as Arc<dyn TaskPublisher>),
    ));
    let active_gen = generations.ensure_active("u1", &ws).await.unwrap();

    // Seed a prior fact `user.city` that the new conversation will supersede.
    let mut old_fact = MemoryDocument {
        id: "fact-old-seattle".into(),
        node_id: "node:fact:old-seattle".into(),
        generation_id: active_gen.generation_id.clone(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-0".into(),
        memory_type: MemoryType::Fact,
        content: "User lives in Seattle.".into(),
        importance: 1.2,
        decay_factor: 1.0,
        ..Default::default()
    };
    old_fact
        .metadata
        .insert("fact_key".into(), Value::String("user.city".into()));
    old_fact
        .metadata
        .insert("subject".into(), Value::String("user".into()));
    store.store_document(old_fact).await.unwrap();

    // Seed a human-confirmed manual key memory on a different key to ensure it's never overwritten.
    store
        .upsert_key_memory(KeyMemory {
            id: "km-manual-name".into(),
            node_id: "node:keymemory:manual-name".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            key: "user.name".into(),
            value: "Alice".into(),
            source: "manual".into(),
            review_status: "confirmed".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Persist an active conversation.
    let conv_svc = ConversationService::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        100,
        100_000,
    );
    store
        .persist_exchange(ConversationRecord {
            conversation_id: "conv-1".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            finalize_status: "active".into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "I moved to Tokyo and now build Rust storage engines.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: "That sounds exciting! Tokyo has a great Rust community.".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .await
        .unwrap();

    // Step 1: Request conversation finalization -> emits `conversation.finalized` outbox event.
    let newly_finalized = conv_svc
        .request_finalization(ConversationFinalizeInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-1".into(),
            finalize_status: "ended".into(),
            reason: "explicit".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(newly_finalized);

    // Also enqueue an obsolete outbox event for a nonexistent conversation to verify StoreTaskAuthority skips it.
    let now = Utc::now();
    store
        .enqueue(OutboxEvent {
            id: "ev-obsolete-conv".into(),
            user_id: "u1".into(),
            event_type: EVENT_CONVERSATION_FINALIZED.into(),
            aggregate_type: "conversation".into(),
            aggregate_id: "conv-does-not-exist".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u1")),
                ("workspace_id".into(), json!(ws)),
                ("conversation_id".into(), json!("conv-does-not-exist")),
            ]),
            status: "pending".into(),
            available_at: now,
            processed_at: None,
            retry_count: 0,
            created_at: now,
        })
        .await
        .unwrap();

    // Step 2: Flush outbox via OutboxRelay + StoreTaskAuthority.
    let authority = Arc::new(StoreTaskAuthority {
        conversations: Some(Arc::clone(&store) as Arc<dyn ConversationRepository>),
        memories: Some(Arc::clone(&store) as Arc<dyn MemoryRepository>),
        generations: Some(Arc::clone(&store) as Arc<dyn MemoryGenerationRepository>),
        lifecycle: Some(Arc::clone(&store) as Arc<dyn LifecycleRepository>),
    });
    let relay = OutboxRelay::new(
        Arc::clone(&store) as Arc<dyn OutboxRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    )
    .with_authority(authority);

    let flush_report = relay.flush().await.unwrap();
    assert_eq!(flush_report.published, 1);
    assert_eq!(flush_report.skipped_obsolete, 1);
    assert_eq!(flush_report.failed, 0);

    // Step 3: Drain entire background pipeline through WorkerRuntime!
    let mock_llm = Arc::new(MockMemoryLlm::new(Some("fact-old-seattle".into())));
    let analysis = Arc::new(AnalysisService::new(
        Arc::clone(&mock_llm) as Arc<dyn MemoryLlmGenerator>,
        true,
    ));
    let embedder = Arc::new(MockEmbedder::new());

    let mut worker_services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    worker_services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    worker_services.embedder = Some(Arc::clone(&embedder) as Arc<dyn Embedder>);
    worker_services.analysis = Some(analysis);
    worker_services.generations = Some(Arc::clone(&generations));
    worker_services.audit = Some(Arc::clone(&store) as Arc<dyn AuditRepository>);
    worker_services.cache = Some(cache);
    worker_services.embedding_model = "mock-embed-v1".into();
    worker_services.semantic_episodes_enabled = true;
    worker_services.allowed_key_memory_keys =
        HashSet::from(["user.city".into(), "user.name".into()]);

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        worker_services,
        WorkerConfig::default(),
    );

    let processed = runtime.drain(100).await.unwrap();
    // summary.generate + segment embed + summary embed + analysis.extract + (fact + impression +
    // entity + episode embeds) + keymemory.reconcile + keymemory embed => at least 9 jobs!
    assert!(
        processed >= 9,
        "expected >= 9 pipeline jobs, got {processed}"
    );

    // Verify conversation statuses are completed.
    let conv = store.get_conversation("u1", "conv-1").await.unwrap();
    assert_eq!(conv.summary_status, "completed");
    assert_eq!(conv.analysis_status, "completed");

    // Verify summary + keywords + segments persisted.
    let summaries = store
        .list_documents("u1", &active_gen.generation_id, &[MemoryType::Summary], 10)
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].content.contains("Tokyo"));
    let keywords = store.list_keywords("u1", &summaries[0].id).await.unwrap();
    assert_eq!(keywords.len(), 3);

    // Verify fact supersession: old fact marked superseded + SUPERSEDES edge created!
    let updated_old = store
        .get_document_in_generation(
            "u1",
            &active_gen.generation_id,
            "fact-old-seattle",
            MemoryType::Fact,
        )
        .await
        .unwrap();
    assert!(metadata_bool(&updated_old.metadata, "is_superseded"));
    let new_fact_id = metadata_string(&updated_old.metadata, "superseded_by_id");
    assert!(!new_fact_id.is_empty());

    let new_fact = store
        .get_document_in_generation(
            "u1",
            &active_gen.generation_id,
            &new_fact_id,
            MemoryType::Fact,
        )
        .await
        .unwrap();
    // Verify fact lineage traces from the superseded fact to the new current head!
    let lineage = store
        .list_fact_lineage("u1", &active_gen.generation_id, "fact-old-seattle")
        .await
        .unwrap();
    assert_eq!(lineage.current_head_id, new_fact.id);
    assert_eq!(lineage.revision_depth, 2);
    assert_eq!(
        lineage.superseded_alias_node_ids,
        vec![updated_old.node_id.clone()]
    );

    // Verify neighborhood relations link new_fact -> entity, summary, and promoted key memory.
    let rels = store
        .list_relations(
            "u1",
            &active_gen.generation_id,
            std::slice::from_ref(&new_fact.node_id),
            1,
        )
        .await
        .unwrap();
    assert!(
        rels.iter()
            .any(|r| r.relation_type == MEMORY_RELATION_MENTIONS_ENTITY)
    );
    assert!(
        rels.iter()
            .any(|r| r.relation_type == MEMORY_RELATION_DERIVED_FROM)
    );
    assert!(
        rels.iter()
            .any(|r| r.relation_type == "promoted_to_key_memory")
    );

    // Verify impression, entity, and semantic episode persisted.
    let impressions = store
        .list_documents(
            "u1",
            &active_gen.generation_id,
            &[MemoryType::Impression],
            10,
        )
        .await
        .unwrap();
    assert_eq!(impressions.len(), 1);
    let entities = store
        .list_documents("u1", &active_gen.generation_id, &[MemoryType::Entity], 10)
        .await
        .unwrap();
    assert_eq!(entities.len(), 1);
    let episodes = store
        .list_documents("u1", &active_gen.generation_id, &[MemoryType::Episode], 10)
        .await
        .unwrap();
    assert_eq!(episodes.len(), 1);

    // Verify keymemory.reconcile promoted high-confidence `user.city` + recorded audit event!
    let promoted_km = store
        .get_key_memory("u1", &ws, "user.city")
        .await
        .unwrap()
        .expect("user.city should be promoted to KeyMemory");
    assert_eq!(promoted_km.source, "auto");
    assert!(promoted_km.value.contains("Tokyo"));
    let audits = store.list_audit_events(Some("worker"), 20).await.unwrap();
    assert!(audits.iter().any(|a| a.action == "keymemory_reconcile"));

    // Verify vectors were upserted into VectorStore and are searchable!
    let hits = vectors
        .search_similar(VectorSearchInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: active_gen.generation_id.clone(),
            query_vector: MockEmbedder::vector_for("Tokyo Rust storage"),
            top_k: 20,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        hits.len() >= 6,
        "expected summary+segment+fact+impression+entity+episode+keymemory vectors, got {}",
        hits.len()
    );

    // Verify `embedding.delete` removes a node's vector cleanly.
    let victim_node = hits[0].node_id.clone();
    queue
        .publish(TaskMessage {
            task_type: TYPE_EMBEDDING_DELETE.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: format!("del:{victim_node}"),
            payload: payload_to_map(&EmbeddingDeletePayload {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                node_id: victim_node.clone(),
                embedding_revision: 1,
            })
            .unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.drain(10).await.unwrap(), 1);

    let hits_after = vectors
        .search_similar(VectorSearchInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: active_gen.generation_id.clone(),
            query_vector: MockEmbedder::vector_for("Tokyo Rust storage"),
            top_k: 20,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!hits_after.iter().any(|h| h.node_id == victim_node));

    // Verify `keymemory.graph.sync` updates graph node when key memory is edited manually.
    store
        .upsert_key_memory(KeyMemory {
            id: "km-manual-name".into(),
            node_id: "node:keymemory:manual-name".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            key: "user.name".into(),
            value: "Alice Tan".into(),
            source: "manual".into(),
            review_status: "confirmed".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    queue
        .publish(TaskMessage {
            task_type: TYPE_KEY_MEMORY_GRAPH_SYNC.into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "sync:user.name".into(),
            payload: payload_to_map(&KeyMemoryGraphSyncPayload {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                key: "user.name".into(),
                generation_id: active_gen.generation_id.clone(),
            })
            .unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.drain(10).await.unwrap(), 2); // graph sync + embedding.generate
    let synced_doc = store
        .get_document_in_generation(
            "u1",
            &active_gen.generation_id,
            "km-manual-name",
            MemoryType::KeyMemory,
        )
        .await
        .unwrap();
    assert_eq!(synced_doc.content, "user.name: Alice Tan");
}

#[tokio::test]
async fn lightweight_processing_policy_extracts_mentions_without_invoking_llm() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let ws = personal_workspace_id("u-light");

    let extractor = Arc::new(InProcessExtractor::with_defaults(Arc::new(
        MockSpanExtractor::new(
            "mock-gliner",
            "0123456789abcdef0123456789abcdef01234567",
            "char",
        )
        .with_entity("project", "Rust", 0.94)
        .with_entity("location", "Kyoto", 0.91)
        .with_needs_semantic(0.1),
    )));
    let processing = Arc::new(
        ProcessingService::with_in_process(
            ProcessingConfig {
                strategy: "lightweight".into(),
                ..Default::default()
            },
            extractor,
            None,
        )
        .unwrap(),
    );

    store
        .persist_exchange(ConversationRecord {
            conversation_id: "conv-light".into(),
            user_id: "u-light".into(),
            workspace_id: ws.clone(),
            finalize_status: "ended".into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Building Rust systems in Kyoto.".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();

    let mock_llm = Arc::new(MockMemoryLlm::new(None));
    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.analysis = Some(Arc::new(AnalysisService::new(
        Arc::clone(&mock_llm) as Arc<dyn MemoryLlmGenerator>,
        false,
    )));
    services.processing = Some(processing);
    services.embedding_model = "mock-embed-v1".into();

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    queue
        .publish(TaskMessage {
            task_type: "summary.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "summary:conv-light".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u-light")),
                ("workspace_id".into(), json!(ws)),
                ("conversation_id".into(), json!("conv-light")),
            ]),
        })
        .await
        .unwrap();

    runtime.drain(50).await.unwrap();

    // LLM must NOT have been called under lightweight strategy!
    assert_eq!(mock_llm.summary_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock_llm.analysis_calls.load(Ordering::SeqCst), 0);

    let conv = store
        .get_conversation("u-light", "conv-light")
        .await
        .unwrap();
    assert_eq!(conv.summary_status, "skipped");
    assert_eq!(conv.analysis_status, "skipped");

    // Segments and entity mentions must be stored and linked.
    let gen_id = MemoryGenerationService::current_generation_id(&ws);
    let entities = store
        .list_documents("u-light", &gen_id, &[MemoryType::Entity], 20)
        .await
        .unwrap();
    assert_eq!(entities.len(), 2);
    assert!(
        entities
            .iter()
            .all(|e| metadata_string(&e.metadata, "interpretation") == "source_mention")
    );
}

#[tokio::test]
async fn memory_generation_rebuild_replays_snapshots_and_activates_generation() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let ws = personal_workspace_id("u-rebuild");

    let generations = Arc::new(MemoryGenerationService::new(
        Arc::clone(&store) as Arc<dyn MemoryGenerationRepository>,
        "mock-embed-v1",
        Some(Arc::clone(&queue) as Arc<dyn TaskPublisher>),
    ));
    let initial_gen = generations.ensure_active("u-rebuild", &ws).await.unwrap();

    let conv = ConversationRecord {
        conversation_id: "conv-r1".into(),
        user_id: "u-rebuild".into(),
        workspace_id: ws.clone(),
        finalize_status: "ended".into(),
        summary_status: "completed".into(),
        analysis_status: "completed".into(),
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "I moved to Tokyo and now build Rust storage engines.".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    store.persist_exchange(conv.clone()).await.unwrap();
    let (_snap, created) = generations.capture_source_snapshot(&conv).await.unwrap();
    assert!(created);

    // Initiate a new generation rebuild targeting embedding v2.
    let (new_gen, _) = generations
        .create_rebuild(CreateRebuildInput {
            user_id: "u-rebuild".into(),
            workspace_id: ws.clone(),
            scope: "workspace".into(),
            embedding_model: "mock-embed-v2".into(),
            activate_on_success: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!new_gen.is_active);
    assert_eq!(new_gen.status, "building");

    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.analysis = Some(Arc::new(AnalysisService::new(
        Arc::new(MockMemoryLlm::new(None)),
        true,
    )));
    services.generations = Some(Arc::clone(&generations));
    services.embedding_model = "mock-embed-v2".into();

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    // Drains: memory.generation.rebuild -> memory.rebuild.conversation -> memory.rebuild.activate!
    let ran = runtime.drain(50).await.unwrap();
    assert_eq!(ran, 3);

    let final_gen = generations
        .get_generation("u-rebuild", &ws, &new_gen.generation_id)
        .await
        .unwrap();
    assert!(final_gen.is_active);
    assert_eq!(final_gen.status, "activated");
    assert_eq!(final_gen.source_count, 1);
    assert_eq!(final_gen.processed_count, 1);
    assert!(final_gen.embedding_count >= 5);

    let old_gen = generations
        .get_generation("u-rebuild", &ws, &initial_gen.generation_id)
        .await
        .unwrap();
    assert!(!old_gen.is_active);

    // Verify new generation has searchable embeddings!
    let hits = vectors
        .search_similar(VectorSearchInput {
            user_id: "u-rebuild".into(),
            workspace_id: ws,
            generation_id: new_gen.generation_id,
            embedding_version: final_gen.embedding_version,
            query_vector: MockEmbedder::vector_for("Tokyo Rust"),
            top_k: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!hits.is_empty());

    // Generated memories, mentions, relations and vectors also have to
    // coexist with the next materialization of the exact same input.
    let (another, _) = generations
        .create_rebuild(CreateRebuildInput {
            user_id: "u-rebuild".into(),
            workspace_id: conv.workspace_id.clone(),
            scope: "workspace".into(),
            embedding_model: "mock-embed-v3".into(),
            activate_on_success: true,
            ..Default::default()
        })
        .await
        .unwrap();
    runtime.drain(50).await.unwrap();
    let old = store
        .list_documents_by_conversation(
            "u-rebuild",
            &final_gen.generation_id,
            &conv.conversation_id,
            true,
        )
        .await
        .unwrap();
    let new = store
        .list_documents_by_conversation(
            "u-rebuild",
            &another.generation_id,
            &conv.conversation_id,
            true,
        )
        .await
        .unwrap();
    assert!(old.len() >= 5);
    assert_eq!(old.len(), new.len());
    assert!(
        new.iter()
            .all(|b| old.iter().all(|a| a.id != b.id && a.node_id != b.node_id))
    );
}

#[tokio::test]
async fn worker_runtime_retry_backoff_dead_letter_requeue_and_graceful_shutdown() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::with_config(QueueConfig {
        max_retry: 1,
        base_retry_delay: Duration::from_millis(20),
        max_retry_delay: Duration::from_millis(50),
        ..Default::default()
    }));
    let ws = personal_workspace_id("u-retry");

    store
        .store_document(MemoryDocument {
            id: "doc-retry".into(),
            node_id: "node:fact:retry".into(),
            generation_id: "gen-r".into(),
            user_id: "u-retry".into(),
            workspace_id: ws.clone(),
            memory_type: MemoryType::Fact,
            content: "Rust storage in Tokyo".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Embedder fails first 2 calls -> job retries once (max_retry=1) then archives to dead-letter!
    let embedder = Arc::new(MockEmbedder::failing_first(2));
    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::clone(&embedder) as Arc<dyn Embedder>);
    services.embedding_model = "mock-embed-v1".into();

    let runtime = Arc::new(WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig {
            concurrency: 2,
            poll_interval: Duration::from_millis(10),
            ..Default::default()
        },
    ));

    let job = queue
        .enqueue(TaskMessage {
            task_type: "embedding.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "emb:retry-test".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u-retry")),
                ("workspace_id".into(), json!(ws)),
                ("generation_id".into(), json!("gen-r")),
                ("node_id".into(), json!("node:fact:retry")),
                ("node_type".into(), json!("fact")),
                ("embedding_version".into(), json!(1)),
            ]),
        })
        .await
        .unwrap()
        .unwrap();

    // Attempt 1 -> fails transiently -> moves to `retry`.
    assert!(runtime.process_one().await.unwrap());
    let info1 = queue
        .get_task(QUEUE_DEFAULT, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info1.state, STATE_RETRY);
    assert_eq!(info1.retried, 1);

    // Wait past backoff and move due retries -> attempt 2 fails -> archived (dead-letter)!
    assert_eq!(
        queue
            .move_due_retries(Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap(),
        1
    );
    assert!(runtime.process_one().await.unwrap());
    let info2 = queue
        .get_task(QUEUE_DEFAULT, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info2.state, STATE_ARCHIVED);

    // Operator manually requeues via QueueInspector::run_task -> attempt 3 succeeds!
    assert!(queue.run_task(QUEUE_DEFAULT, &job.id).await.unwrap());
    let info3 = queue
        .get_task(QUEUE_DEFAULT, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info3.state, STATE_PENDING);

    // Run live concurrent WorkerRuntime::run loop + graceful shutdown!
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let rt_handle = {
        let rt = Arc::clone(&runtime);
        tokio::spawn(async move { rt.run(shutdown_rx).await })
    };

    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = shutdown_tx.send(true);
    rt_handle.await.unwrap().unwrap();

    let final_stats = queue.queue_info(QUEUE_DEFAULT).await.unwrap();
    assert_eq!(final_stats.size, 0);
    let hits = vectors
        .search_similar(VectorSearchInput {
            user_id: "u-retry".into(),
            workspace_id: ws,
            generation_id: "gen-r".into(),
            query_vector: MockEmbedder::vector_for("Tokyo Rust"),
            top_k: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].node_id, "node:fact:retry");
}

#[tokio::test]
async fn lifecycle_execute_and_scheduler_deletion_journal_recovery_fail_closed() {
    let dir = std::env::temp_dir().join(format!("memstation-worker-lc-{}", Uuid::new_v4()));
    let journal_path = dir.join("deletion.jsonl");
    let journal = Arc::new(FileDeletionJournal::new(&journal_path, "top-secret-key").unwrap());
    let dep_id = journal.initialize(None).await.unwrap();

    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let ws = personal_workspace_id("u-lc");
    let now = Utc::now();

    // Seed a document + key memory that belong to the forgotten workspace.
    store
        .store_document(MemoryDocument {
            id: "fact-erase-me".into(),
            node_id: "node:fact:erase-me".into(),
            generation_id: "gen-1".into(),
            user_id: "u-lc".into(),
            workspace_id: ws.clone(),
            memory_type: MemoryType::Fact,
            content: "Private medical note".into(),
            created_at: now - chrono::Duration::minutes(2),
            updated_at: now - chrono::Duration::minutes(2),
            ..Default::default()
        })
        .await
        .unwrap();
    store
        .upsert_key_memory(KeyMemory {
            id: "km-erase-me".into(),
            node_id: "node:km:erase-me".into(),
            user_id: "u-lc".into(),
            workspace_id: ws.clone(),
            key: "medical.note".into(),
            value: "Private".into(),
            created_at: now - chrono::Duration::minutes(2),
            updated_at: now - chrono::Duration::minutes(2),
            ..Default::default()
        })
        .await
        .unwrap();

    let op = store
        .create_operation(
            "u-lc",
            &ws,
            "",
            "agent-1",
            "forget",
            ForgetSelector {
                workspace: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    journal
        .append(DeletionIntent {
            request_hash: "req-ws-forget".into(),
            operation_id: op.id.clone(),
            user_id: "u-lc".into(),
            workspace_id: ws.clone(),
            selector: ForgetSelector {
                workspace: true,
                ..Default::default()
            },
            cutoff: now,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.lifecycle = Some(Arc::clone(&store) as Arc<dyn LifecycleRepository>);
    services.deletion_journal = Some(Arc::clone(&journal) as Arc<dyn DeletionJournal>);
    services.expected_deployment_id = Some(dep_id.clone());

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    queue
        .publish(TaskMessage {
            task_type: TYPE_LIFECYCLE_EXECUTE.into(),
            queue: QUEUE_CRITICAL.into(),
            unique_key: format!("lc:{}", op.id),
            payload: payload_to_map(&LifecycleExecutePayload {
                user_id: "u-lc".into(),
                workspace_id: ws.clone(),
                operation_id: op.id.clone(),
                kind: "forget".into(),
            })
            .unwrap(),
        })
        .await
        .unwrap();

    assert_eq!(runtime.drain(10).await.unwrap(), 1);

    assert!(
        store
            .list_documents("u-lc", "gen-1", &[], 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .list_key_memories("u-lc", &ws, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Verify Scheduler::tick_journal_recovery succeeds cleanly and reports verified chain.
    let recovery_deps = DeletionRecoveryDeps {
        journal: Arc::clone(&journal) as Arc<dyn DeletionJournal>,
        expected_deployment_id: Some(dep_id),
        memories: Arc::clone(&store) as Arc<dyn MemoryRepository>,
        vectors: Some(Arc::clone(&vectors) as Arc<dyn VectorStore>),
        lifecycle: Some(Arc::clone(&store) as Arc<dyn LifecycleRepository>),
        media: None,
        blobs: None,
    };
    let scheduler =
        Scheduler::new(SchedulerConfig::default()).with_deletion_recovery(recovery_deps.clone());
    let report = scheduler.tick_journal_recovery().await.unwrap().unwrap();
    assert_eq!(report.entries_verified, 1);

    // Wrong expected_deployment_id must fail closed with Conflict!
    let mut bad_deps = recovery_deps;
    bad_deps.expected_deployment_id = Some("other-deployment".into());
    assert!(matches!(
        verify_and_replay_deletion_journal(&bad_deps).await,
        Err(DomainError::Conflict(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hybrid_processing_policy_defers_low_signal_and_promotes_high_signal() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let ws = personal_workspace_id("u-hybrid");

    store
        .persist_exchange(ConversationRecord {
            conversation_id: "conv-defer".into(),
            user_id: "u-hybrid".into(),
            workspace_id: ws.clone(),
            finalize_status: "ended".into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Quick mention of Kyoto.".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();

    // Low semantic signal (< threshold 0.75) with audit_rate=0.0 -> deferred!
    let low_extractor = Arc::new(InProcessExtractor::with_defaults(Arc::new(
        MockSpanExtractor::new(
            "mock-gliner",
            "0123456789abcdef0123456789abcdef01234567",
            "char",
        )
        .with_entity("location", "Kyoto", 0.9)
        .with_needs_semantic(0.2),
    )));
    let low_processing = Arc::new(
        ProcessingService::with_in_process(
            ProcessingConfig {
                strategy: "hybrid".into(),
                threshold: 0.75,
                audit_rate: 0.0,
                ..Default::default()
            },
            low_extractor,
            None,
        )
        .unwrap(),
    );
    let mock_llm = Arc::new(MockMemoryLlm::new(None));
    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.analysis = Some(Arc::new(AnalysisService::new(
        Arc::clone(&mock_llm) as Arc<dyn MemoryLlmGenerator>,
        true,
    )));
    services.processing = Some(low_processing);
    services.embedding_model = "mock-embed-v1".into();

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    queue
        .publish(TaskMessage {
            task_type: "summary.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "hybrid:defer".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u-hybrid")),
                ("workspace_id".into(), json!(ws)),
                ("conversation_id".into(), json!("conv-defer")),
            ]),
        })
        .await
        .unwrap();
    runtime.drain(20).await.unwrap();
    assert_eq!(mock_llm.summary_calls.load(Ordering::SeqCst), 0);
    let deferred = store
        .get_conversation("u-hybrid", "conv-defer")
        .await
        .unwrap();
    assert_eq!(deferred.summary_status, "deferred");
    assert_eq!(deferred.analysis_status, "deferred");

    // High semantic signal (>= 0.75) -> promoted to full LLM summary + analysis!
    store
        .persist_exchange(ConversationRecord {
            conversation_id: "conv-promote".into(),
            user_id: "u-hybrid".into(),
            workspace_id: ws.clone(),
            finalize_status: "ended".into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "I moved to Tokyo and now build Rust storage engines.".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();

    let high_extractor = Arc::new(InProcessExtractor::with_defaults(Arc::new(
        MockSpanExtractor::new(
            "mock-gliner",
            "0123456789abcdef0123456789abcdef01234567",
            "char",
        )
        .with_entity("location", "Tokyo", 0.95)
        .with_needs_semantic(0.95),
    )));
    let high_processing = Arc::new(
        ProcessingService::with_in_process(
            ProcessingConfig {
                strategy: "hybrid".into(),
                threshold: 0.75,
                audit_rate: 0.0,
                ..Default::default()
            },
            high_extractor,
            None,
        )
        .unwrap(),
    );
    let mut high_services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    high_services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    high_services.embedder = Some(Arc::new(MockEmbedder::new()));
    high_services.analysis = Some(Arc::new(AnalysisService::new(
        Arc::clone(&mock_llm) as Arc<dyn MemoryLlmGenerator>,
        true,
    )));
    high_services.processing = Some(high_processing);
    high_services.embedding_model = "mock-embed-v1".into();

    let high_runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        high_services,
        WorkerConfig::default(),
    );
    queue
        .publish(TaskMessage {
            task_type: "summary.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "hybrid:promote".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u-hybrid")),
                ("workspace_id".into(), json!(ws)),
                ("conversation_id".into(), json!("conv-promote")),
            ]),
        })
        .await
        .unwrap();
    high_runtime.drain(50).await.unwrap();
    assert_eq!(mock_llm.summary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock_llm.analysis_calls.load(Ordering::SeqCst), 1);
    let promoted = store
        .get_conversation("u-hybrid", "conv-promote")
        .await
        .unwrap();
    assert_eq!(promoted.summary_status, "completed");
    assert_eq!(promoted.analysis_status, "completed");
}

#[tokio::test]
async fn embedding_generate_skips_deleted_document_without_zombie_vector() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::new());
    let ws = personal_workspace_id("u-ghost");

    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.embedding_model = "mock-embed-v1".into();

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    // Enqueue embedding for a node that was deleted before the worker ran.
    queue
        .publish(TaskMessage {
            task_type: "embedding.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "emb:deleted-node".into(),
            payload: HashMap::from([
                ("user_id".into(), json!("u-ghost")),
                ("workspace_id".into(), json!(ws)),
                ("generation_id".into(), json!("gen-1")),
                ("node_id".into(), json!("node:fact:already-deleted")),
                ("node_type".into(), json!("fact")),
                ("content".into(), json!("Deleted secret text")),
                ("embedding_version".into(), json!(1)),
            ]),
        })
        .await
        .unwrap();

    assert_eq!(runtime.drain(10).await.unwrap(), 1);
    let hits = vectors
        .search_similar(VectorSearchInput {
            user_id: "u-ghost".into(),
            workspace_id: ws,
            generation_id: "gen-1".into(),
            query_vector: MockEmbedder::vector_for("Deleted secret text"),
            top_k: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        hits.is_empty(),
        "deleted node must never receive a zombie vector"
    );
}

#[tokio::test]
async fn worker_retries_transient_llm_validation_exhaustion_without_immediate_dead_letter() {
    struct FlakyQuoteLlm {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl MemoryLlmGenerator for FlakyQuoteLlm {
        async fn generate(&self, _request: &MemoryLlmRequest) -> DomainResult<Value> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            // Calls 0 & 1 (task attempt 1: initial + 1 in-call retry) return ungrounded quotes ->
            // `generate_validated` exhausts and returns `DomainError::Validation("memory LLM validation correction failed: ...")`.
            // Call 2 (task retry attempt 2!) returns a grounded quote and succeeds!
            if n < 2 {
                Ok(json!({
                    "facts": [{
                        "key": "studio.schedule",
                        "category": "schedule",
                        "content": "Pottery studio opens at 9am.",
                        "importance": 1.2,
                        "decay_factor": 1.0,
                        "confidence": 0.9,
                        "quotes": [{ "source_id": "msg-1", "text": "NON_VERBATIM_QUOTE" }]
                    }],
                    "impression": null,
                    "items": [],
                    "episodes": [],
                    "relations": []
                }))
            } else {
                Ok(json!({
                    "facts": [{
                        "key": "studio.schedule",
                        "category": "schedule",
                        "content": "Pottery studio opens at 9am.",
                        "importance": 1.2,
                        "decay_factor": 1.0,
                        "confidence": 0.9,
                        "quotes": [{ "source_id": "msg-1", "text": "The pottery studio opens at 9am" }]
                    }],
                    "impression": null,
                    "items": [],
                    "episodes": [],
                    "relations": []
                }))
            }
        }

        fn generation_policy_id(&self) -> String {
            "flaky-quote-v1".into()
        }
    }

    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::with_config(QueueConfig {
        max_retry: 2,
        base_retry_delay: Duration::from_millis(5),
        max_retry_delay: Duration::from_millis(20),
        ..Default::default()
    }));
    let user = "u-llm-retry";
    let ws = personal_workspace_id(user);
    let conv_id = "conv-llm-retry";

    store
        .persist_exchange(ConversationRecord {
            conversation_id: conv_id.into(),
            user_id: user.into(),
            workspace_id: ws.clone(),
            finalize_status: "ended".into(),
            summary_status: "completed".into(),
            analysis_status: "pending".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "The pottery studio opens at 9am every Saturday.".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();

    let llm = Arc::new(FlakyQuoteLlm {
        calls: AtomicUsize::new(0),
    });
    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.embedding_model = "mock-embed-v1".into();
    services.analysis = Some(Arc::new(AnalysisService::new(llm.clone(), false)));

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    let job = queue
        .enqueue(TaskMessage {
            task_type: "analysis.extract".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "analysis:conv-llm-retry".into(),
            payload: HashMap::from([
                ("user_id".into(), json!(user)),
                ("workspace_id".into(), json!(ws)),
                ("generation_id".into(), json!("gen-1")),
                ("conversation_id".into(), json!(conv_id)),
                ("embedding_version".into(), json!(1)),
                ("embedding_model".into(), json!("mock-embed-v1")),
            ]),
        })
        .await
        .unwrap()
        .unwrap();

    // Task attempt 1 fails after 2 LLM attempts -> moves to `retry` (NOT archived dead-letter!)
    assert!(runtime.process_one().await.unwrap());
    let after_first = queue
        .get_task(QUEUE_DEFAULT, &job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_first.state, STATE_RETRY,
        "LLM output validation failure must enter task retry rather than skip_retry dead-letter"
    );
    assert_eq!(after_first.retried, 1);

    // Promote due retry and run task attempt 2 -> succeeds and persists extracted fact!
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(queue.move_due_retries(Utc::now()).await.unwrap(), 1);
    assert!(runtime.drain(10).await.unwrap() >= 1);

    let conv = store.get_conversation(user, conv_id).await.unwrap();
    assert_eq!(conv.analysis_status, "completed");
    let docs = store
        .list_documents_by_conversation(user, "gen-1", conv_id, false)
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].content, "Pottery studio opens at 9am.");

    // Permanent payload validation error (missing user_id) still skips retry and archives immediately!
    let bad_job = queue
        .enqueue(TaskMessage {
            task_type: "analysis.extract".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "analysis:bad-payload".into(),
            payload: HashMap::from([("conversation_id".into(), json!(conv_id))]),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(runtime.process_one().await.unwrap());
    let bad_after = queue
        .get_task(QUEUE_DEFAULT, &bad_job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bad_after.state, STATE_ARCHIVED);
    assert_eq!(bad_after.retried, 0);
}

#[tokio::test]
async fn summary_generation_stamps_observed_source_session_time_preserving_summary_activity_at() {
    use memstation_domain::MessageSource;

    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let queue = Arc::new(InMemoryQueue::with_config(QueueConfig::default()));
    let user = "u-sum-date";
    let ws = personal_workspace_id(user);
    let conv_id = "conv-sum-2023";
    let wall_now = Utc::now();

    store
        .persist_exchange(ConversationRecord {
            conversation_id: conv_id.into(),
            user_id: user.into(),
            workspace_id: ws.clone(),
            finalize_status: "ended".into(),
            summary_status: "pending".into(),
            analysis_status: "pending".into(),
            revision: 1,
            created_at: wall_now,
            updated_at: wall_now,
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "We went hiking in Sweden last Friday.".into(),
                source: Some(MessageSource {
                    occurred_at: "2023-06-27T10:37:00Z".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();

    struct SummaryLlm;
    #[async_trait]
    impl MemoryLlmGenerator for SummaryLlm {
        async fn generate(&self, _req: &MemoryLlmRequest) -> DomainResult<Value> {
            Ok(json!({
                "summary": "User went hiking in Sweden on Friday before 2023-06-27.",
                "topic_label": "Sweden hiking",
                "keywords": ["Sweden", "hiking"],
                "importance": 1.2,
                "decay_factor": 1.1
            }))
        }

        fn generation_policy_id(&self) -> String {
            "summary-date-test-v1".into()
        }
    }

    let mut services = WorkerServices::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Arc::clone(&queue) as Arc<dyn TaskPublisher>,
    );
    services.vectors = Some(Arc::clone(&vectors) as Arc<dyn VectorStore>);
    services.embedder = Some(Arc::new(MockEmbedder::new()));
    services.embedding_model = "mock-embed-v1".into();
    services.analysis = Some(Arc::new(AnalysisService::new(Arc::new(SummaryLlm), false)));

    let runtime = WorkerRuntime::new(
        Arc::clone(&queue) as Arc<dyn QueueBackend>,
        services,
        WorkerConfig::default(),
    );

    queue
        .enqueue(TaskMessage {
            task_type: "summary.generate".into(),
            queue: QUEUE_DEFAULT.into(),
            unique_key: "summary:conv-sum-2023:1".into(),
            payload: HashMap::from([
                ("user_id".into(), json!(user)),
                ("workspace_id".into(), json!(ws)),
                ("generation_id".into(), json!("gen-1")),
                ("conversation_id".into(), json!(conv_id)),
                ("summary_version".into(), json!(1)),
                ("finalize_reason".into(), json!("explicit_close")),
            ]),
        })
        .await
        .unwrap()
        .unwrap();

    assert!(runtime.process_one().await.unwrap());

    let summaries = store
        .list_documents_by_conversation(user, "gen-1", conv_id, false)
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].memory_type, MemoryType::Summary);
    assert_eq!(
        summaries[0].metadata.get("source_session_time"),
        Some(&json!("2023-06-27"))
    );
    assert!(summaries[0].activity_at.unwrap() >= wall_now);
}
