//! Thorough tests for scoring policy, rerank dedup/L1+L2 caching/atomic validation/cascade,
//! embedding dedup/Matryoshka, in-process processing, and MemoryEngine/MemoryService recall,
//! channel balancing, bi-temporal queries, live revalidation, and prompt/tool injection.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use memstation_cache::JsonStore;
use memstation_config::ProcessingConfig;
use memstation_domain::{
    DomainError, DomainResult, EmbeddingInput, EmbeddingResult, EntityAlias, KeyMemory,
    MEMORY_RELATION_DEPENDS_ON, MEMORY_RELATION_MENTIONS_ENTITY, MemoryDocument, MemoryRelation,
    MemoryType, MessageRole, Mode, Provider, RerankCascadeInput, RerankCascadeOutput,
    RerankDocument, RerankInput, RerankResult, SearchInput, StreamWatermark, UnifiedMessage,
    UnifiedRequest, personal_workspace_id,
};
use memstation_extractor::{InProcessExtractor, MockSpanExtractor};
use memstation_provider::{RuntimeConfig, StaticConfigResolver};
use memstation_service::memory::scoring::{
    ScoreComponents, SearchVariant, balance_seed_channels, score_document_at,
};
use memstation_service::memory::{
    MemoryEngine, MemoryService, RelationRecallConfig, RerankConfig, SearchCandidate,
    balance_rerank_channels, rerank_candidates,
};
use memstation_service::{
    Embedder, EmbeddingService, ProcessingService, QueryEntityExtractor, RecallWatermarkReader,
    RerankService, Reranker,
};
use memstation_store::{
    InMemoryStore, InMemoryVectorStore, MemoryRepository, VectorStore, VectorUpsert,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal deterministic in-process HTTP mock server for Rerank / Embedding tests
// ---------------------------------------------------------------------------

struct MockHttpServer {
    base_url: String,
    calls: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_mock_http_server<F>(handler: F) -> MockHttpServer
where
    F: Fn(&str, &Value) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    let handler = Arc::new(handler);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let calls_conn = Arc::clone(&calls_bg);
            let handler_conn = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(hend) = header_end
                        && buf.len() >= hend + content_len
                    {
                        break;
                    }
                }

                let hend = header_end.unwrap();
                let req_line = String::from_utf8_lossy(&buf[..hend])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let body_bytes = &buf[hend..hend + content_len];
                let json_body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

                calls_conn.fetch_add(1, Ordering::SeqCst);
                let (status, resp_body) = handler_conn(path, &json_body);
                let status_text = if status == 200 { "OK" } else { "ERROR" };
                let resp = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    MockHttpServer {
        base_url: format!("http://{addr}/v1"),
        calls,
        handle,
    }
}

// ---------------------------------------------------------------------------
// 1. Scoring contract tests
// ---------------------------------------------------------------------------

#[test]
fn scoring_contract_relevance_v1_vs_hybrid_v2_zero_stale_importance_time() {
    let now = Utc::now();
    let mut doc = MemoryDocument {
        id: "f1".into(),
        node_id: "node:fact:1".into(),
        memory_type: MemoryType::Fact,
        importance: 1.8, // clamped to 1.1 in scoring
        decay_factor: 1.0,
        activity_at: Some(now),
        ..Default::default()
    };

    // hybrid_v2: complementary dense+sparse direct signal (`0.7 + (1-0.7)*0.4*0.50 = 0.760`),
    // then max(direct, entity, relation) clamped to [0, 1]
    let c_hybrid: ScoreComponents = score_document_at(
        &doc,
        0.4,
        0.7,
        0.5,
        0.8,
        0.0,
        0.0,
        0.0,
        false,
        now,
        SearchVariant::Full,
    );
    assert_eq!(c_hybrid.score_policy, "hybrid_v2");
    assert!((c_hybrid.direct_score - 0.76).abs() < 1e-9);
    assert!((c_hybrid.semantic_score - 0.8).abs() < 1e-9);
    assert!((c_hybrid.importance_weight - 1.1).abs() < 1e-9);
    assert!((c_hybrid.time_decay - 1.0).abs() < 1e-9);
    assert!((c_hybrid.freshness_penalty - 1.0).abs() < 1e-9);
    assert!((c_hybrid.effective_score - (0.8 * 1.1)).abs() < 1e-9);

    // relevance_v1: rerank score overrides hybrid signal completely
    let c_rerank = score_document_at(
        &doc,
        0.9,
        0.9,
        0.9,
        0.9,
        0.0,
        0.0,
        0.25,
        true,
        now,
        SearchVariant::Full,
    );
    assert_eq!(c_rerank.score_policy, "relevance_v1");
    assert!((c_rerank.semantic_score - 0.25).abs() < 1e-9);
    assert!((c_rerank.effective_score - (0.25 * 1.1)).abs() < 1e-9);

    // True zero relevance MUST remain strictly zero!
    let c_zero = score_document_at(
        &doc,
        0.95,
        0.95,
        0.95,
        0.95,
        0.5,
        0.5,
        0.0,
        true,
        now,
        SearchVariant::Full,
    );
    assert_eq!(c_zero.effective_score, 0.0);

    let c_zero_hybrid = score_document_at(
        &doc,
        0.0,
        0.0,
        0.0,
        0.0,
        0.9,
        0.9,
        0.0,
        false,
        now,
        SearchVariant::Full,
    );
    assert_eq!(c_zero_hybrid.effective_score, 0.0);

    // Low importance clamps at 0.9, ancient segment time_decay floors at 0.15 => 0.9 + 0.1*0.15 = 0.915
    doc.importance = 0.5;
    doc.memory_type = MemoryType::Segment;
    doc.activity_at = Some(now - ChronoDuration::days(365));
    let c_old = score_document_at(
        &doc,
        0.6,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        false,
        now,
        SearchVariant::Full,
    );
    assert!((c_old.importance_weight - 0.9).abs() < 1e-9);
    assert!((c_old.time_decay - 0.915).abs() < 1e-9);

    // Superseded Fact gets stale penalty of 0.35
    doc.memory_type = MemoryType::Fact;
    doc.activity_at = Some(now);
    doc.importance = 1.0;
    doc.metadata
        .insert("is_superseded".into(), Value::Bool(true));
    let c_stale = score_document_at(
        &doc,
        0.8,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        false,
        now,
        SearchVariant::Full,
    );
    assert!((c_stale.freshness_penalty - 0.35).abs() < 1e-9);
    assert!((c_stale.effective_score - (0.8 * 0.35)).abs() < 1e-9);

    // SemanticOnly disables importance and time decay
    let c_sem_only = score_document_at(
        &doc,
        0.8,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        false,
        now,
        SearchVariant::SemanticOnly,
    );
    assert_eq!(c_sem_only.importance_weight, 1.0);
    assert_eq!(c_sem_only.time_decay, 1.0);
}

// ---------------------------------------------------------------------------
// 2. RerankService: dedup, L1+L2 caching, atomic invalid-batch rejection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rerank_service_dedup_l1_l2_cache_and_atomic_rejection() {
    let seen_doc_counts = Arc::new(parking_lot::Mutex::new(Vec::<usize>::new()));
    let counts_ref = Arc::clone(&seen_doc_counts);
    let server = start_mock_http_server(move |_path, body| {
        let docs = body["documents"].as_array().unwrap();
        counts_ref.lock().push(docs.len());
        let results: Vec<Value> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let s = if d.as_str().unwrap_or("").contains("Rust") {
                    0.92
                } else {
                    0.21
                };
                json!({ "index": i, "relevance_score": s })
            })
            .collect();
        (200, json!({ "results": results }).to_string())
    })
    .await;

    let resolver = Arc::new(StaticConfigResolver::single(
        Provider::RerankCompatible,
        RuntimeConfig::new(server.base_url.clone(), "test-key"),
    ));
    let l2 = JsonStore::in_memory(Duration::from_secs(300));
    let svc = RerankService::new(
        resolver,
        "rerank_compatible:bge-reranker",
        Duration::from_secs(5),
    )
    .with_l2_cache(l2.clone());

    // 3 documents where d1 and d3 have identical text -> upstream receives only 2 unique docs!
    let input = RerankInput {
        user_id: "u1".into(),
        query: "rust storage".into(),
        model: "rerank_compatible:bge-reranker".into(),
        top_n: 3,
        documents: vec![
            RerankDocument {
                id: "d1".into(),
                text: "Rust storage engine".into(),
            },
            RerankDocument {
                id: "d2".into(),
                text: "Banana bread recipe".into(),
            },
            RerankDocument {
                id: "d3".into(),
                text: "Rust storage engine".into(),
            },
        ],
    };

    let res1 = svc.rerank(input.clone()).await.unwrap();
    assert_eq!(res1.len(), 3);
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    assert_eq!(*seen_doc_counts.lock(), vec![2]);
    assert!((res1[0].score - 0.92).abs() < 1e-9);
    assert!((res1[1].score - 0.92).abs() < 1e-9);
    assert!((res1[2].score - 0.21).abs() < 1e-9);

    // 2nd call hits L1 cache -> 0 additional HTTP requests!
    let res2 = svc.rerank(input.clone()).await.unwrap();
    assert_eq!(res2, res1);
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);

    // Clear L1 cache -> 3rd call hits L2 JsonStore -> still 0 additional HTTP requests!
    svc.clear_cache();
    let res3 = svc.rerank(input).await.unwrap();
    assert_eq!(res3, res1);
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);

    // Atomic batch rejection: one score > 1.0 must reject the entire batch and write NOTHING to cache!
    let bad_server = start_mock_http_server(|_path, _body| {
        (
            200,
            json!({
                "results": [
                    {"index": 0, "relevance_score": 0.85},
                    {"index": 1, "relevance_score": 1.45}
                ]
            })
            .to_string(),
        )
    })
    .await;
    let bad_resolver = Arc::new(StaticConfigResolver::single(
        Provider::RerankCompatible,
        RuntimeConfig::new(bad_server.base_url.clone(), "test-key"),
    ));
    let bad_l2 = JsonStore::in_memory(Duration::from_secs(300));
    let bad_svc = RerankService::new(
        bad_resolver,
        "rerank_compatible:bad-ranker",
        Duration::from_secs(5),
    )
    .with_l2_cache(bad_l2);

    let bad_input = RerankInput {
        user_id: "u1".into(),
        query: "atomic test".into(),
        model: "rerank_compatible:bad-ranker".into(),
        top_n: 2,
        documents: vec![
            RerankDocument {
                id: "x0".into(),
                text: "doc zero".into(),
            },
            RerankDocument {
                id: "x1".into(),
                text: "doc one".into(),
            },
        ],
    };
    assert!(bad_svc.rerank(bad_input.clone()).await.is_err());
    // Re-running must call upstream again (proving doc zero was NOT partially cached!).
    assert!(bad_svc.rerank(bad_input).await.is_err());
    assert_eq!(bad_server.calls.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------------------
// 3. Cascade promotion & stage2_degraded fallback tests
// ---------------------------------------------------------------------------

struct MockCascadeReranker {
    fail_stage2: bool,
}

#[async_trait]
impl Reranker for MockCascadeReranker {
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        if input.model.contains("4B") {
            if self.fail_stage2 {
                return Err(DomainError::Unavailable("stage2 outage".into()));
            }
            // Stage 2 reverses preference among promoted candidates so we can assert Stage-2 wins!
            return Ok(input
                .documents
                .iter()
                .enumerate()
                .map(|(i, d)| RerankResult {
                    document_id: d.id.clone(),
                    index: i,
                    score: if d.id == "n2" { 0.99 } else { 0.40 },
                })
                .collect());
        }
        // Stage 1 gives descending scores n1 > n2 > n3 > n4
        Ok(input
            .documents
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let s = match d.id.as_str() {
                    "n1" => 0.90,
                    "n2" => 0.80,
                    "n3" => 0.70,
                    _ => 0.50,
                };
                RerankResult {
                    document_id: d.id.clone(),
                    index: i,
                    score: s,
                }
            })
            .collect())
    }

    async fn rerank_cascade(
        &self,
        _input: RerankCascadeInput,
    ) -> DomainResult<Option<RerankCascadeOutput>> {
        Ok(None)
    }
}

#[tokio::test]
async fn rerank_cascade_promotion_and_stage2_degraded_fallback() {
    let candidates: Vec<SearchCandidate> = ["n1", "n2", "n3", "n4"]
        .into_iter()
        .map(|id| SearchCandidate {
            document: MemoryDocument {
                id: id.into(),
                node_id: id.into(),
                memory_type: MemoryType::Fact,
                content: format!("Content for {id}"),
                ..Default::default()
            },
            preliminary_score: 0.5,
            base_semantic_score: 0.5,
            keyword_score: 0.0,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        })
        .collect();

    let cfg = RerankConfig {
        model: "mlx:Qwen3-Reranker-0.6B".into(),
        stage2_model: "mlx:Qwen3-Reranker-4B".into(),
        cascade_top_k: 2,
        candidate_selection: "balanced".into(),
        candidate_multiplier: 6,
        min_candidates: 20,
        max_candidates: 50,
    };
    let input = SearchInput {
        user_id: "u1".into(),
        query: "test query".into(),
        top_n: 2,
        ..Default::default()
    };

    // Happy path: Stage 2 reranks top-2 (n1, n2) and elevates n2 above n1; tail (n3, n4) capped <= 0.01!
    let ok_reranker = MockCascadeReranker { fail_stage2: false };
    let (scores, ranks, diag) =
        rerank_candidates(Some(&ok_reranker), &cfg, &input, &candidates).await;
    assert_eq!(diag.status, "applied");
    assert_eq!(diag.score_policy, "relevance_v1");
    assert_eq!(diag.reason, "");
    assert_eq!(diag.stage2_candidates, 2);
    assert_eq!(ranks["n2"], 1);
    assert_eq!(ranks["n1"], 2);
    assert!((scores["n2"] - 0.99).abs() < 1e-9);
    assert!((scores["n1"] - 0.40).abs() < 1e-9);
    assert!(scores["n3"] <= 0.01);
    assert!(scores["n4"] < scores["n3"]);

    // Stage-2 outage: gracefully degrades to Stage-1 ordering with reason = "stage2_degraded"!
    let deg_reranker = MockCascadeReranker { fail_stage2: true };
    let (scores_d, ranks_d, diag_d) =
        rerank_candidates(Some(&deg_reranker), &cfg, &input, &candidates).await;
    assert_eq!(diag_d.status, "applied");
    assert_eq!(diag_d.reason, "stage2_degraded");
    assert_eq!(diag_d.score_policy, "relevance_v1");
    assert_eq!(ranks_d["n1"], 1);
    assert_eq!(ranks_d["n2"], 2);
    assert!((scores_d["n1"] - 0.90).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// 4. EmbeddingService: dedup, L1+L2 caching, Matryoshka truncation + L2 norm
// ---------------------------------------------------------------------------

#[tokio::test]
async fn embedding_service_dedup_cache_and_matryoshka_truncation() {
    let server = start_mock_http_server(|_path, body| {
        let inputs = body["input"].as_array().unwrap();
        let data: Vec<Value> = inputs
            .iter()
            .enumerate()
            .map(|(i, _)| {
                // Return 4D vector; caller requests 2D Matryoshka -> must truncate & L2 renormalize!
                json!({ "index": i, "embedding": [3.0, 4.0, 10.0, 20.0] })
            })
            .collect();
        (
            200,
            json!({
                "model": "text-embed-test",
                "data": data,
                "usage": { "prompt_tokens": 12 }
            })
            .to_string(),
        )
    })
    .await;

    let resolver = Arc::new(StaticConfigResolver::single(
        Provider::OpenAICompatible,
        RuntimeConfig::new(server.base_url.clone(), "emb-secret"),
    ));
    let l2 = JsonStore::in_memory(Duration::from_secs(300));
    let svc = EmbeddingService::new(resolver, "text-embed-test", Duration::from_secs(5))
        .with_default_dimensions(2)
        .with_l2_cache(l2);

    let batch = svc
        .embed_batch(vec![
            EmbeddingInput {
                user_id: "u1".into(),
                text: "hello world".into(),
                input_type: "document".into(),
                ..Default::default()
            },
            EmbeddingInput {
                user_id: "u1".into(),
                text: "hello world".into(),
                input_type: "document".into(),
                ..Default::default()
            },
        ])
        .await
        .unwrap();

    assert_eq!(batch.len(), 2);
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    assert_eq!(batch[0].vector.len(), 2);
    assert!((batch[0].vector[0] - 0.6).abs() < 1e-5);
    assert!((batch[0].vector[1] - 0.8).abs() < 1e-5);
    assert_eq!(batch[0].tokens, 12);
    assert_eq!(batch[1].tokens, 0);

    // Clear L1 -> hits L2 with 0 HTTP calls and tokens == 0.
    svc.clear_cache();
    let hit = svc
        .embed(EmbeddingInput {
            user_id: "u1".into(),
            text: "hello world".into(),
            input_type: "document".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    assert_eq!(hit.tokens, 0);
    assert_eq!(hit.vector.len(), 2);
}

// ---------------------------------------------------------------------------
// 5. ProcessingService: in-process ONNX/Mock extractor + hybrid promotion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn processing_service_in_process_extraction_and_hybrid_promotion() {
    let mock = MockSpanExtractor::new("gliner-small", "rev1234", "char")
        .with_needs_semantic(0.4)
        .with_entity("person", "Alice", 0.95)
        .with_entity("project", "MemStation", 0.91);
    let in_proc = Arc::new(InProcessExtractor::with_defaults(Arc::new(mock)));

    let cfg = ProcessingConfig {
        strategy: "hybrid".into(),
        threshold: 0.75,
        audit_rate: 0.0,
        ..Default::default()
    };
    let svc = ProcessingService::with_in_process(cfg, in_proc, None).unwrap();

    let policy = svc.policy();
    assert!(policy.identity.starts_with("processing-v3:"));

    let q1 = svc
        .extract_query_entities("u1", "ws1", "What is Alice building for MemStation?")
        .await
        .unwrap();
    assert!(!q1.cache_hit);
    assert_eq!(q1.names, vec!["alice", "memstation"]);

    let q2 = svc
        .extract_query_entities("u1", "ws1", "What is Alice building for MemStation?")
        .await
        .unwrap();
    assert!(q2.cache_hit);
    assert_eq!(q2.names, q1.names);

    // Hybrid promotion: needs_semantic 0.4 < 0.75 & audit_rate 0.0 -> deferred!
    let obs = svc
        .extract(
            "u1",
            "ws1",
            &["Alice works on MemStation".into()],
            memstation_extractor::ExtractionPurpose::Source,
        )
        .await
        .unwrap();
    assert_eq!(svc.promote("conv-1", &obs), (false, "deferred"));

    // Model signal >= threshold -> promotes!
    let mut high = obs.clone();
    high[0].needs_semantic = 0.85;
    assert_eq!(svc.promote("conv-1", &high), (true, "model_signal"));
}

// ---------------------------------------------------------------------------
// 6. MemoryEngine & MemoryService: hybrid search, channel balance, bi-temporal,
//    live revalidation, watermarks, key-memory cache, and inject()
// ---------------------------------------------------------------------------

#[path = "scoring_rerank_memory_tests/summary.rs"]
mod summary;

struct StaticTestEmbedder;

#[async_trait]
impl Embedder for StaticTestEmbedder {
    async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult> {
        let vec = if input.text.to_lowercase().contains("tokyo") {
            vec![1.0, 0.0]
        } else {
            vec![0.0, 1.0]
        };
        Ok(EmbeddingResult {
            model: "test-embed".into(),
            vector: vec,
            tokens: 4,
        })
    }
}

#[tokio::test]
async fn graph_evidence_keeps_direct_hits_independent_of_the_entity_deadline() {
    struct PendingEntities;

    #[async_trait]
    impl QueryEntityExtractor for PendingEntities {
        async fn extract_query_entities(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> DomainResult<memstation_service::QueryEntities> {
            std::future::pending().await
        }
    }

    let store = Arc::new(InMemoryStore::new());
    let input = SearchInput {
        user_id: "observer".into(),
        workspace_id: personal_workspace_id("observer"),
        generation_id: "field".into(),
        ..Default::default()
    };
    store
        .store_document(MemoryDocument {
            id: "north".into(),
            node_id: "north".into(),
            workspace_id: input.workspace_id.clone(),
            user_id: input.user_id.clone(),
            generation_id: input.generation_id.clone(),
            memory_type: MemoryType::Fact,
            content: "Reported azimuth".into(),
            metadata: [
                ("graph_timeout".into(), json!(true)),
                ("recall_path".into(), json!("stale")),
            ]
            .into(),
            importance: 1.0,
            ..Default::default()
        })
        .await
        .unwrap();
    let engine = MemoryEngine::new(store.clone(), None, None)
        .with_entity_extractor(Arc::new(PendingEntities), Duration::from_millis(3));
    let service = MemoryService::new(Arc::new(engine), store);
    let listing = service.search(input.clone()).await.unwrap();
    let hit = service
        .search(SearchInput {
            query: "azimuth".into(),
            ..input
        })
        .await
        .unwrap();
    for response in [&listing, &hit] {
        assert_eq!(response.memories.len(), 1);
        let doc = &response.memories[0];
        assert_eq!(doc.id, "north");
        assert!(!doc.metadata.contains_key("graph_timeout"));
        assert!(!doc.metadata.contains_key("recall_path"));
    }
    let diagnostics = hit.entity_recall.unwrap();
    assert_eq!(diagnostics.status, "timed_out");
    assert_eq!(diagnostics.matched_nodes, 0);
    let trace = hit.recall_trace.unwrap();
    assert!(trace.degraded);
    assert_eq!(trace.failure_code, "entity_recall_timed_out");
}

#[tokio::test]
async fn graph_evidence_preserves_the_stronger_signal_when_a_neighbor_is_also_a_seed() {
    #[derive(serde::Deserialize)]
    struct Case {
        visible_weight: f64,
        expected_contribution: f64,
        stale_neighbor: String,
        direct_scores: Vec<f32>,
    }
    let case: Case = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/graph_evidence.json"
    ))
    .unwrap();
    let workspace = personal_workspace_id("observer");
    let input = SearchInput {
        workspace_id: workspace.clone(),
        user_id: "observer".into(),
        generation_id: "field".into(),
        query: "azimuth".into(),
        top_n: 5,
        ..Default::default()
    };
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let engine = MemoryEngine::new(
        store.clone(),
        Some(vectors.clone()),
        Some(Arc::new(StaticTestEmbedder)),
    );
    for id in ["north", "south"] {
        store
            .store_document(MemoryDocument {
                id: id.into(),
                node_id: id.into(),
                workspace_id: workspace.clone(),
                user_id: input.user_id.clone(),
                generation_id: input.generation_id.clone(),
                memory_type: MemoryType::Fact,
                content: format!("Report from {id}"),
                metadata: [("graph_timeout".into(), json!(true))].into(),
                related: vec![memstation_domain::RelatedMemory {
                    node_id: case.stale_neighbor.clone(),
                    ..Default::default()
                }],
                importance: 1.0,
                decay_factor: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    store
        .link_documents(MemoryRelation {
            id: "field-report".into(),
            user_id: input.user_id.clone(),
            workspace_id: workspace.clone(),
            generation_id: input.generation_id.clone(),
            src_node_id: "north".into(),
            dst_node_id: "south".into(),
            relation_type: "derived_from".into(),
            weight: case.visible_weight,
            ..Default::default()
        })
        .await
        .unwrap();
    // The embedder returns [0, 1]. Vary only the cosine of the second document.
    for direct in case.direct_scores {
        for (id, cosine) in [("north", 1.0), ("south", direct)] {
            vectors
                .upsert_embedding(VectorUpsert {
                    embedding_id: format!("vector-{id}"),
                    workspace_id: workspace.clone(),
                    user_id: input.user_id.clone(),
                    generation_id: input.generation_id.clone(),
                    node_id: id.into(),
                    node_type: MemoryType::Fact,
                    embedding_model: "test-embed".into(),
                    embedding_version: 1,
                    vector: vec![(1.0 - cosine * cosine).sqrt(), cosine],
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let direct = f64::from(direct);
        let control = engine
            .search_with_variant(input.clone(), SearchVariant::FullNoRelations)
            .await
            .unwrap();
        let control_score = control
            .components
            .get("south")
            .map_or(0.0, |c| c.semantic_score);
        assert!(
            (control_score - direct).abs() < 1e-6,
            "{control_score} != {direct}"
        );
        let full = engine
            .search_with_variant(input.clone(), SearchVariant::Full)
            .await
            .unwrap();
        for response in [&control, &full] {
            assert!(!response.result.memories.is_empty());
            for doc in &response.result.memories {
                assert!(!doc.metadata.contains_key("graph_timeout"));
                assert!(doc.related.iter().all(|r| r.node_id != case.stale_neighbor));
            }
        }
        assert!(
            control
                .result
                .memories
                .iter()
                .all(|doc| doc.related.is_empty())
        );
        assert!(
            full.result
                .memories
                .iter()
                .any(|doc| doc.id == "north" && doc.related.iter().any(|r| r.node_id == "south"))
        );
        let c = &full.components["south"];
        let expected = case.expected_contribution.max(direct);
        assert!(
            (c.semantic_score - expected).abs() < 1e-6,
            "{direct}: {c:?}"
        );
        let doc = full
            .result
            .memories
            .iter()
            .find(|doc| doc.id == "south")
            .unwrap();
        if direct < case.expected_contribution {
            assert!((c.relation_expansion - case.expected_contribution).abs() < 1e-6);
            let path = &doc.metadata["recall_path"];
            assert_eq!(path["node_ids"], json!(["north", "south"]));
            assert_eq!(path["contribution"], json!(c.relation_expansion));
        } else {
            assert_eq!(c.relation_expansion, 0.0);
            assert!(!doc.metadata.contains_key("recall_path"));
        }
    }
}

#[test]
fn graph_evidence_uses_the_exact_path_and_score_from_each_hop() {
    use memstation_service::memory::expand_relation_paths;
    let base = HashMap::from([("a".into(), 1.0), ("b".into(), 0.1)]);
    let edges = [("a", "b"), ("b", "c")].map(|(src, dst)| MemoryRelation {
        id: format!("{src}-{dst}"),
        src_node_id: src.into(),
        dst_node_id: dst.into(),
        relation_type: "derived_from".into(),
        weight: 1.0,
        ..Default::default()
    });
    let mut cfg = RelationRecallConfig {
        max_hops: 1,
        ..Default::default()
    };
    let one = expand_relation_paths(&base, &edges, &cfg);
    assert_eq!(one.paths["c"].node_ids, ["b", "c"]);
    assert_eq!(one.paths["c"].relation_ids, ["b-c"]);
    assert!((one.scores["c"] - 0.035).abs() < 1e-9);
    assert_eq!(one.paths["b"].node_ids, ["a", "b"]);
    assert!(!one.paths.contains_key("a"));

    cfg.max_hops = 2;
    let two = expand_relation_paths(&base, &edges, &cfg);
    let path = &two.paths["c"];
    assert_eq!(path.node_ids, ["a", "b", "c"]);
    assert_eq!(path.relation_ids, ["a-b", "b-c"]);
    assert!((path.contribution - 0.35 * 0.35 * cfg.hop_penalty(1)).abs() < 1e-9);
    assert_eq!(two.scores["c"], path.contribution);
    assert!(!two.paths.contains_key("a"));
}

#[tokio::test]
async fn graph_evidence_rechecks_the_whole_path_after_reranking() {
    struct RestrictSeed {
        store: Arc<InMemoryStore>,
        seed: MemoryDocument,
    }

    #[async_trait]
    impl Reranker for RestrictSeed {
        async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
            let ids = input
                .documents
                .iter()
                .map(|d| d.id.as_str())
                .collect::<HashSet<_>>();
            assert_eq!(ids, HashSet::from(["seed", "bridge", "leaf", "stable"]));
            let mut seed = self.seed.clone();
            seed.partition_id = "restricted".into();
            assert!(matches!(
                self.store.store_document(seed).await,
                Err(DomainError::AccessConflict)
            ));
            // An ordinary write cannot move a node to another partition.
            // Retire the seed without removing any edge during reranking.
            let mut invalidated = self.seed.clone();
            invalidated.status = "source_invalidated".into();
            self.store.store_document(invalidated).await?;
            Ok(input
                .documents
                .iter()
                .enumerate()
                .map(|(index, d)| RerankResult {
                    document_id: d.id.clone(),
                    index,
                    score: 0.9,
                })
                .collect())
        }
    }

    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("walker");
    let fact = |id: &str, content: &str| MemoryDocument {
        id: id.into(),
        node_id: id.into(),
        workspace_id: ws.clone(),
        user_id: "walker".into(),
        generation_id: "field".into(),
        memory_type: MemoryType::Fact,
        content: content.into(),
        ..Default::default()
    };
    let mut seed = fact("seed", "azimuth");
    seed.conversation_id = "survey".into();
    let mut hidden = fact("hidden", "private notes");
    hidden.conversation_id = "survey".into();
    hidden.partition_id = "restricted".into();
    let mut stable = fact("stable", "azimuth");
    // Persisted metadata cannot assert a new path for a direct match.
    stable
        .metadata
        .insert("recall_path".into(), json!({"node_ids":["hidden"]}));
    for doc in [
        seed.clone(),
        hidden,
        stable,
        fact("bridge", "map"),
        fact("leaf", "ridge"),
    ] {
        store.store_document(doc).await.unwrap();
    }
    for (src, dst) in [("seed", "stable"), ("seed", "bridge"), ("bridge", "leaf")] {
        store
            .link_documents(MemoryRelation {
                user_id: "walker".into(),
                workspace_id: ws.clone(),
                generation_id: "field".into(),
                src_node_id: src.into(),
                dst_node_id: dst.into(),
                relation_type: "derived_from".into(),
                weight: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let engine = Arc::new(
        MemoryEngine::new(store.clone(), None, None).with_reranker(Arc::new(RestrictSeed {
            store: store.clone(),
            seed,
        })),
    );
    engine.set_rerank_config(RerankConfig {
        model: "mlx:test-reranker".into(),
        ..Default::default()
    });
    let result = MemoryService::new(engine, store)
        .search(SearchInput {
            user_id: "walker".into(),
            workspace_id: ws,
            generation_id: "field".into(),
            query: "azimuth".into(),
            include_conversation: true,
            top_n: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        result
            .memories
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        ["stable"]
    );
    assert!(result.memories[0].related.is_empty());
    assert!(!result.memories[0].metadata.contains_key("recall_path"));
}

struct StaticWatermarkReader;

#[async_trait]
impl RecallWatermarkReader for StaticWatermarkReader {
    async fn watermarks(
        &self,
        _user_id: &str,
        _workspace_id: &str,
    ) -> DomainResult<(Vec<StreamWatermark>, bool)> {
        Ok((
            vec![StreamWatermark {
                stream_id: "s1".into(),
                partition_id: String::new(),
                generation_id: "gen-1".into(),
                accepted: 10,
                indexed: 10,
            }],
            false,
        ))
    }
}

#[tokio::test]
async fn memory_engine_hybrid_search_bi_temporal_live_revalidation_and_inject() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(StaticTestEmbedder);
    let now = Utc::now();
    let ws = personal_workspace_id("u1");
    let gen_id = "gen-1";

    // Past superseded fact (Seattle) + current fact (Tokyo) + related entity (Alice) + key memory.
    let mut fact_old = MemoryDocument {
        id: "fact-old".into(),
        node_id: "node:fact:old".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Fact,
        content: "User lived in Seattle previously".into(),
        importance: 1.2,
        decay_factor: 1.0,
        valid_from: Some(now - ChronoDuration::days(60)),
        valid_to: Some(now - ChronoDuration::days(10)),
        activity_at: Some(now - ChronoDuration::days(60)),
        revision: 1,
        created_at: now - ChronoDuration::days(60),
        updated_at: now - ChronoDuration::days(60),
        ..Default::default()
    };
    fact_old
        .metadata
        .insert("fact_key".into(), Value::String("user.city".into()));
    fact_old
        .metadata
        .insert("is_superseded".into(), Value::Bool(true));
    fact_old
        .metadata
        .insert("superseded_by_id".into(), Value::String("fact-new".into()));
    fact_old.metadata.insert("revision_seq".into(), json!(1));

    let mut fact_new = MemoryDocument {
        id: "fact-new".into(),
        node_id: "node:fact:new".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Fact,
        content: "User now lives in Tokyo and writes Rust".into(),
        importance: 1.4,
        decay_factor: 1.0,
        valid_from: Some(now - ChronoDuration::days(10)),
        activity_at: Some(now - ChronoDuration::days(1)),
        revision: 1,
        created_at: now - ChronoDuration::days(10),
        updated_at: now - ChronoDuration::days(1),
        ..Default::default()
    };
    fact_new
        .metadata
        .insert("fact_key".into(), Value::String("user.city".into()));
    fact_new.metadata.insert("revision_seq".into(), json!(2));

    let related_proc = MemoryDocument {
        id: "proc-1".into(),
        node_id: "node:proc:1".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Procedure,
        content: "Always run cargo clippy with -D warnings".into(),
        importance: 1.1,
        decay_factor: 1.0,
        activity_at: Some(now),
        revision: 1,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };

    let mut entity_doc = MemoryDocument {
        id: "ent-alice".into(),
        node_id: "node:entity:alice".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Entity,
        content: "Alice is the distributed systems lead".into(),
        importance: 1.0,
        decay_factor: 1.0,
        activity_at: Some(now),
        revision: 1,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };
    entity_doc
        .metadata
        .insert("canonical_name".into(), Value::String("Alice".into()));

    store.store_document(fact_old).await.unwrap();
    store.store_document(fact_new).await.unwrap();
    store.store_document(related_proc).await.unwrap();
    store.store_document(entity_doc).await.unwrap();

    // Link fact_new -> related_proc and entity_alice -> fact_new.
    store
        .link_documents(MemoryRelation {
            generation_id: gen_id.into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            src_node_id: "node:fact:new".into(),
            dst_node_id: "node:proc:1".into(),
            relation_type: MEMORY_RELATION_DEPENDS_ON.into(),
            weight: 0.9,
            source: "analysis".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    store
        .link_documents(MemoryRelation {
            generation_id: gen_id.into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            src_node_id: "node:fact:new".into(),
            dst_node_id: "node:entity:alice".into(),
            relation_type: MEMORY_RELATION_MENTIONS_ENTITY.into(),
            weight: 0.85,
            source: "analysis".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Confirmed alias "Project Alpha" -> node:entity:alice
    store
        .put_entity_alias(EntityAlias {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: gen_id.into(),
            scope: String::new(),
            alias: "project alpha".into(),
            target_node_id: "node:entity:alice".into(),
            status: "confirmed".into(),
            reason: "confirmed alias".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Upsert vector for fact_new.
    vectors
        .upsert_embedding(VectorUpsert {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: gen_id.into(),
            node_id: "node:fact:new".into(),
            node_type: MemoryType::Fact,
            embedding_version: 1,
            embedding_model: "test-embed".into(),
            vector: vec![1.0, 0.0],
            ..Default::default()
        })
        .await
        .unwrap();

    let mock_ext =
        MockSpanExtractor::new("gliner-small", "rev1", "char").with_entity("person", "Alice", 0.95);
    let proc_svc = Arc::new(
        ProcessingService::with_in_process(
            ProcessingConfig::default(),
            Arc::new(InProcessExtractor::with_defaults(Arc::new(mock_ext))),
            None,
        )
        .unwrap(),
    );

    let engine = Arc::new(
        MemoryEngine::new(
            Arc::clone(&store) as Arc<dyn MemoryRepository>,
            Some(Arc::clone(&vectors) as Arc<dyn VectorStore>),
            Some(embedder),
        )
        .with_entity_extractor(proc_svc, Duration::from_millis(500)),
    );
    engine.set_relation_recall_config(RelationRecallConfig {
        max_hops: 2,
        ..Default::default()
    });

    let km_cache = JsonStore::in_memory(Duration::from_secs(60));
    let mem_service = MemoryService::new(
        Arc::clone(&engine),
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
    )
    .with_cache(km_cache)
    .with_vectors(Arc::clone(&vectors) as Arc<dyn VectorStore>)
    .with_watermarks(Arc::new(StaticWatermarkReader));

    // Hybrid search finds Tokyo fact + 1-hop related procedure + attaches RecallTrace watermarks!
    let res = mem_service
        .search(SearchInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: gen_id.into(),
            query: "Where does Alice live in Tokyo?".into(),
            top_n: 5,
            include_segments: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!res.memories.is_empty());
    assert_eq!(res.memories[0].id, "fact-new");
    assert!(res.memories.iter().any(|m| m.id == "proc-1"));
    let trace = res.recall_trace.expect("expected recall trace");
    assert_eq!(trace.watermarks.len(), 1);
    assert_eq!(trace.watermarks[0].indexed, 10);
    assert_eq!(res.entity_recall.unwrap().status, "complete");

    // Bi-temporal historical search 30 days ago returns Seattle (without stale penalty!).
    let past = mem_service
        .search(SearchInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: gen_id.into(),
            query: "Seattle".into(),
            as_of: Some(now - ChronoDuration::days(30)),
            top_n: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(past.memories.len(), 1);
    assert_eq!(past.memories[0].id, "fact-old");
    assert_eq!(
        past.memories[0].metadata.get("historical_snapshot"),
        Some(&Value::Bool(true))
    );

    // Key memory CRUD + caching + invalidation
    let saved_km = mem_service
        .upsert_key_memory(KeyMemory {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            key: "preferences".into(),
            value: "Prefers Rust".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(saved_km.key, "preferences");
    assert_eq!(
        mem_service
            .list_key_memories("u1", &ws, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    mem_service
        .delete_key_memory("u1", &ws, "preferences")
        .await
        .unwrap();
    assert!(
        mem_service
            .get_key_memory("u1", &ws, "preferences")
            .await
            .unwrap()
            .is_none()
    );

    // Engine::inject prepends [Memory Context] system prompt and appends memory tools!
    let req = UnifiedRequest {
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        mode: Mode::Inject,
        inject_context: true,
        inject_tools: true,
        tool_write_enabled: true,
        max_injection_tokens: 1024,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Tokyo Rust".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (injected, inj_res) = engine.inject(req).await.unwrap();
    assert_eq!(inj_res.query, "Tokyo Rust");
    assert_eq!(injected.tools.len(), 3);
    assert!(injected.tools.iter().any(|t| t.name == "recall_memory"));
    assert!(injected.tools.iter().any(|t| t.name == "get_key_memory"));
    assert!(injected.tools.iter().any(|t| t.name == "write_key_memory"));
}

#[test]
fn balanced_seed_and_rerank_channel_admission_exclude_source_mentions() {
    let ordered: Vec<String> = (0..6).map(|i| format!("n{i}")).collect();
    let vec_ch = HashMap::from([("n0".into(), 0.9), ("n1".into(), 0.8), ("n2".into(), 0.7)]);
    let kw_ch = HashMap::from([("n3".into(), 0.95), ("n4".into(), 0.85)]);
    let ent_ch = HashMap::from([("n5".into(), 0.65)]);

    let balanced = balance_seed_channels(&ordered, 3, &[&vec_ch, &kw_ch, &ent_ch]);
    // Quota = 3 / 3 = 1 per channel -> top 3 MUST contain n0 (vec), n3 (kw), and n5 (ent)!
    let top3: HashSet<&str> = balanced[..3].iter().map(String::as_str).collect();
    assert!(top3.contains("n0"));
    assert!(top3.contains("n3"));
    assert!(top3.contains("n5"));

    // Rerank channel balancing: literal source_mention entity must NOT consume entity quota.
    let mut mention_doc = MemoryDocument {
        id: "m1".into(),
        node_id: "m1".into(),
        memory_type: MemoryType::Entity,
        content: "Alice".into(),
        ..Default::default()
    };
    mention_doc.metadata.insert(
        "interpretation".into(),
        Value::String("source_mention".into()),
    );

    let cands = vec![
        SearchCandidate {
            document: MemoryDocument {
                id: "v1".into(),
                node_id: "v1".into(),
                memory_type: MemoryType::Fact,
                content: "vec hit 1".into(),
                ..Default::default()
            },
            preliminary_score: 0.9,
            base_semantic_score: 0.9,
            keyword_score: 0.0,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        },
        SearchCandidate {
            document: MemoryDocument {
                id: "k1".into(),
                node_id: "k1".into(),
                memory_type: MemoryType::Fact,
                content: "kw hit 1".into(),
                ..Default::default()
            },
            preliminary_score: 0.85,
            base_semantic_score: 0.0,
            keyword_score: 0.85,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        },
        SearchCandidate {
            document: mention_doc,
            preliminary_score: 0.80,
            base_semantic_score: 0.0,
            keyword_score: 0.0,
            entity_score: 0.99, // high entity score, but source_mention!
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        },
        SearchCandidate {
            document: MemoryDocument {
                id: "e1".into(),
                node_id: "e1".into(),
                memory_type: MemoryType::Fact,
                content: "real entity-linked evidence".into(),
                ..Default::default()
            },
            preliminary_score: 0.40,
            base_semantic_score: 0.0,
            keyword_score: 0.0,
            entity_score: 0.60,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        },
    ];

    let reordered = balance_rerank_channels(&cands, 3);
    let top3_ids: Vec<&str> = reordered[..3]
        .iter()
        .map(|c| c.document.node_id.as_str())
        .collect();
    assert!(top3_ids.contains(&"v1"));
    assert!(top3_ids.contains(&"k1"));
    assert!(top3_ids.contains(&"e1"));
    assert!(!top3_ids.contains(&"m1"));
}

#[tokio::test]
async fn memory_service_live_revalidation_filters_mutated_nodes() {
    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("u1");
    let gen_id = "gen-live";

    store
        .store_document(MemoryDocument {
            id: "doc-live".into(),
            node_id: "node:fact:live".into(),
            generation_id: gen_id.into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            memory_type: MemoryType::Fact,
            content: "Original secret note".into(),
            revision: 1,
            ..Default::default()
        })
        .await
        .unwrap();

    // Reranker mutates the stored document concurrently while reranking is in flight!
    struct MutatingReranker {
        store: Arc<InMemoryStore>,
    }
    #[async_trait]
    impl Reranker for MutatingReranker {
        async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
            let _ = self
                .store
                .update_document("u1", "doc-live", MemoryType::Fact, "Redacted note")
                .await;
            Ok(input
                .documents
                .iter()
                .enumerate()
                .map(|(i, d)| RerankResult {
                    document_id: d.id.clone(),
                    index: i,
                    score: 0.9,
                })
                .collect())
        }
    }

    store
        .store_document(MemoryDocument {
            id: "doc-stable".into(),
            node_id: "node:fact:stable".into(),
            generation_id: gen_id.into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            memory_type: MemoryType::Fact,
            content: "Stable secret note".into(),
            revision: 1,
            ..Default::default()
        })
        .await
        .unwrap();

    let engine = Arc::new(
        MemoryEngine::new(Arc::clone(&store) as Arc<dyn MemoryRepository>, None, None)
            .with_reranker(Arc::new(MutatingReranker {
                store: Arc::clone(&store),
            })),
    );
    engine.set_rerank_config(RerankConfig {
        model: "mlx:test-reranker".into(),
        ..Default::default()
    });
    let svc = MemoryService::new(engine, store);

    let res = svc
        .search(SearchInput {
            user_id: "u1".into(),
            workspace_id: ws,
            generation_id: gen_id.into(),
            query: "secret note".into(),
            top_n: 5,
            ..Default::default()
        })
        .await
        .unwrap();

    // `doc-live` mutated from rev 1 -> rev 2 during reranking, so live revalidation MUST drop it!
    assert_eq!(res.memories.len(), 1);
    assert_eq!(res.memories[0].id, "doc-stable");
}

#[tokio::test]
async fn memory_engine_supersession_canonicalization_conversation_expansion_and_prepare_evidence() {
    use memstation_service::{EvidenceOptions, SourceContextReader, SourceContextTurn};

    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("u1");
    let gen_id = "gen-sup";
    let now = Utc::now();

    // Old fact mentions "Seattle" and is superseded by new fact mentioning "Tokyo".
    let mut old_fact = MemoryDocument {
        id: "f-v1".into(),
        node_id: "node:fact:v1".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-reloc".into(),
        memory_type: MemoryType::Fact,
        content: "User lived in Seattle waterfront".into(),
        importance: 1.0,
        decay_factor: 1.0,
        activity_at: Some(now - ChronoDuration::days(30)),
        revision: 1,
        created_at: now - ChronoDuration::days(30),
        updated_at: now - ChronoDuration::days(30),
        ..Default::default()
    };
    old_fact
        .metadata
        .insert("fact_key".into(), Value::String("user.city".into()));
    old_fact
        .metadata
        .insert("is_superseded".into(), Value::Bool(true));
    old_fact
        .metadata
        .insert("superseded_by_id".into(), Value::String("f-v2".into()));
    old_fact.metadata.insert("revision_seq".into(), json!(1));

    let mut new_fact = MemoryDocument {
        id: "f-v2".into(),
        node_id: "node:fact:v2".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-reloc".into(),
        memory_type: MemoryType::Fact,
        content: "User relocated to Tokyo Shibuya".into(),
        importance: 1.3,
        decay_factor: 1.0,
        activity_at: Some(now),
        revision: 1,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };
    new_fact
        .metadata
        .insert("fact_key".into(), Value::String("user.city".into()));
    new_fact.metadata.insert("revision_seq".into(), json!(2));
    new_fact
        .metadata
        .insert("source_conversation_revision".into(), json!(3));
    new_fact
        .metadata
        .insert("source_quotes".into(), json!([{ "sequence_num": 2 }]));

    let companion_summary = MemoryDocument {
        id: "sum-reloc".into(),
        node_id: "node:summary:reloc".into(),
        generation_id: gen_id.into(),
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-reloc".into(),
        memory_type: MemoryType::Summary,
        content: "Moving checklist for international relocation".into(),
        importance: 1.1,
        decay_factor: 1.0,
        activity_at: Some(now),
        revision: 1,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };

    store.store_document(old_fact).await.unwrap();
    store.store_document(new_fact.clone()).await.unwrap();
    store.store_document(companion_summary).await.unwrap();

    struct FakeSourceReader;
    #[async_trait]
    impl SourceContextReader for FakeSourceReader {
        async fn read_turns(
            &self,
            _user_id: &str,
            workspace_id: &str,
            conversation_id: &str,
            _sequences: &[i32],
            _radius: usize,
        ) -> DomainResult<Vec<SourceContextTurn>> {
            let refs = |message: &str| {
                vec![memstation_domain::SourceRef {
                    workspace_id: workspace_id.into(),
                    message_id: message.into(),
                    revision: 1,
                    ..Default::default()
                }]
            };
            let metadata = HashMap::from([("source_conversation_revision".into(), json!(3))]);
            Ok(vec![
                SourceContextTurn {
                    conversation_id: conversation_id.to_string(),
                    sequence_num: 1,
                    role: "user".into(),
                    speaker: "Alice".into(),
                    text: "user: Neighbor context turn before anchor".into(),
                    is_anchor: false,
                    refs: refs("previous"),
                    metadata: metadata.clone(),
                },
                SourceContextTurn {
                    conversation_id: conversation_id.to_string(),
                    sequence_num: 2,
                    role: "user".into(),
                    speaker: "Alice".into(),
                    text: "user: I just moved to Tokyo Shibuya yesterday!".into(),
                    is_anchor: true,
                    refs: refs("current"),
                    metadata,
                },
            ])
        }
    }

    let engine = MemoryEngine::new(Arc::clone(&store) as Arc<dyn MemoryRepository>, None, None)
        .with_source_context_reader(Arc::new(FakeSourceReader));

    // Query matches the old Seattle fact lexically; canonicalization promotes f-v2 (Tokyo)
    // and include_conversation pulls in the companion summary!
    let debug = engine
        .search_with_variant(
            SearchInput {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "Seattle waterfront".into(),
                top_n: 5,
                include_conversation: true,
                ..Default::default()
            },
            SearchVariant::Full,
        )
        .await
        .unwrap();

    assert!(debug.result.memories.iter().any(|m| m.id == "f-v2"));
    assert!(!debug.result.memories.iter().any(|m| m.id == "f-v1"));
    assert!(debug.result.memories.iter().any(|m| m.id == "sum-reloc"));
    let promoted = debug
        .result
        .memories
        .iter()
        .find(|m| m.id == "f-v2")
        .unwrap();
    assert_eq!(
        promoted.metadata.get("supersession_canonicalized"),
        Some(&Value::Bool(true))
    );

    // PrepareEvidence hydrates anchor + neighbor turns and renders [Memory Context]
    let packet = engine
        .prepare_evidence(
            &SearchInput {
                user_id: "u1".into(),
                workspace_id: ws,
                generation_id: gen_id.into(),
                include_segments: true,
                ..Default::default()
            },
            &[new_fact],
            &EvidenceOptions {
                required_ids: vec!["f-v2".into()],
                max_bytes: 4096,
                max_estimated_tokens: 1024,
                neighbor_turns: 1,
                max_anchors: 8,
            },
        )
        .await
        .unwrap();

    assert_eq!(packet.diagnostics.anchors, 1);
    assert_eq!(packet.diagnostics.source_turns, 2);
    assert_eq!(packet.diagnostics.packed_anchor_turns, 1);
    assert_eq!(packet.diagnostics.core.unwrap().packed, 1);
    assert!(packet.text.contains("[Memory Context]"));
    assert!(packet.text.contains("Tokyo Shibuya"));
    assert!(packet.text.contains("speaker: Alice"));
}

#[tokio::test]
async fn rerank_service_local_metal_unloaded_returns_clean_error_and_prepare_query_is_safe() {
    use memstation_metal::{LocalRuntimeConfig, LocalRuntimeManager};

    let mgr = Arc::new(LocalRuntimeManager::new(LocalRuntimeConfig::default()));
    let resolver = Arc::new(StaticConfigResolver::default());
    let svc = RerankService::new(
        resolver,
        "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8",
        Duration::from_secs(5),
    )
    .with_local_runtime(mgr);

    // Non-blocking prewarm must be safe even when no models are loaded or cloud models are mixed in.
    svc.prepare_query(
        "what is memstation",
        &[
            "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8".into(),
            "cohere:rerank-v3.5".into(),
        ],
    );

    // Reranking against an unstarted local Metal manager returns clean Unavailable error (no HTTP!).
    let res = svc
        .rerank(RerankInput {
            user_id: "u1".into(),
            query: "test".into(),
            model: "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8".into(),
            top_n: 2,
            documents: vec![
                RerankDocument {
                    id: "d1".into(),
                    text: "alpha".into(),
                },
                RerankDocument {
                    id: "d2".into(),
                    text: "beta".into(),
                },
            ],
        })
        .await;
    assert!(matches!(res, Err(DomainError::Unavailable(_))));
}

#[test]
fn rrf_fusion_consensus_and_structured_fact_rerank_text() {
    use memstation_service::memory::{
        combine_direct_signal, fuse_channel_ranks_rrf, rerank_document_text,
    };

    // Single-channel scores stay untouched; dual-channel consensus strictly rewards agreement.
    assert!((combine_direct_signal(0.8, 0.0) - 0.8).abs() < 1e-9);
    assert!((combine_direct_signal(0.0, 0.7) - 0.7).abs() < 1e-9);
    let agreed = combine_direct_signal(0.75, 0.75);
    assert!(agreed > 0.75 && agreed <= 1.0);

    let mut dense = HashMap::new();
    dense.insert("distractor".into(), 0.82);
    dense.insert("consensus".into(), 0.76);
    let mut bm25 = HashMap::new();
    bm25.insert("consensus".into(), 0.88);
    bm25.insert("other".into(), 0.70);
    let rrf = fuse_channel_ranks_rrf(&[&dense, &bm25], 60.0);
    assert!(rrf["consensus"] > rrf["distractor"]);
    assert!(rrf["consensus"] > rrf["other"]);

    let mut meta = HashMap::new();
    meta.insert("category".into(), json!("health"));
    meta.insert("topics".into(), json!(["food", "allergy"]));
    meta.insert("subject".into(), json!("Alice"));
    meta.insert("fact_key".into(), json!("peanut_allergy"));
    let doc = MemoryDocument {
        memory_type: MemoryType::Fact,
        content: "Allergic to peanuts.".into(),
        metadata: meta,
        ..Default::default()
    };
    let rendered = rerank_document_text(&doc);
    assert!(rendered.contains("category: health"));
    assert!(rendered.contains("topics: food, allergy"));
    assert!(rendered.contains("subject: Alice"));
    assert!(rendered.contains("key: peanut_allergy"));
    assert!(rendered.ends_with("Allergic to peanuts."));
}

#[tokio::test]
async fn strata_session_diversified_rerank_admission_coactivation_and_sufficiency_top_n() {
    use memstation_service::memory::format_attributed_evidence_line;

    // 1. Verify compact attributed bi-temporal rendering keeps deterministic `recorded`,
    // suppresses unverified point `valid_from` when `recorded` is present, and preserves
    // bounded historical intervals (`valid_from..valid_to`) + gateway guidance budget.
    assert_eq!(
        memstation_service::memory::evidence::MEMORY_READING_GUIDANCE.len(),
        406
    );
    assert_eq!(
        memstation_service::memory::evidence::MEMORY_READING_GUIDANCE
            .split_whitespace()
            .count(),
        54
    );
    let fact_doc = MemoryDocument {
        id: "f-attr".into(),
        node_id: "node:f-attr".into(),
        memory_type: MemoryType::Fact,
        content: "Visited the mountain cabin last Friday.".into(),
        valid_from: Some("2023-06-23T00:00:00Z".parse().unwrap()),
        metadata: HashMap::from([
            ("source_session_time".into(), json!("2023-06-27")),
            ("subject".into(), json!("Caroline")),
        ]),
        ..Default::default()
    };
    let line = format_attributed_evidence_line(&fact_doc);
    assert_eq!(
        line,
        "[recorded 2023-06-27 | subject: Caroline] Visited the mountain cabin last Friday."
    );
    let interval_doc = MemoryDocument {
        id: "f-interval".into(),
        node_id: "node:f-interval".into(),
        memory_type: MemoryType::Fact,
        content: "Lived in Seattle.".into(),
        valid_from: Some("2021-03-01T00:00:00Z".parse().unwrap()),
        valid_to: Some("2023-06-01T00:00:00Z".parse().unwrap()),
        metadata: HashMap::from([
            ("source_session_time".into(), json!("2023-06-27")),
            ("subject".into(), json!("Caroline")),
        ]),
        ..Default::default()
    };
    assert_eq!(
        format_attributed_evidence_line(&interval_doc),
        "[recorded 2023-06-27 | valid_from 2021-03-01 | valid_to 2023-06-01 | subject: Caroline] Lived in Seattle."
    );
    let seg_doc = MemoryDocument {
        id: "s-attr".into(),
        memory_type: MemoryType::Segment,
        content: "user: [Conversation date: 27 June, 2023] verbatim".into(),
        ..Default::default()
    };
    assert_eq!(
        format_attributed_evidence_line(&seg_doc),
        "user: [Conversation date: 27 June, 2023] verbatim"
    );

    // 2. Verify mixed-strata `balance_rerank_channels` (limit = 15 -> >=2 segment floor + <=4 derived/conv)
    // and clean `[summary]` Cross-Encoder rendering without extra tag noise.
    let sum_doc = MemoryDocument {
        id: "sum-clean".into(),
        memory_type: MemoryType::Summary,
        content: "Thematic cross-session summary of restoring an old car.".into(),
        metadata: HashMap::from([
            ("topic_label".into(), json!("Auto restoration")),
            ("source_session_time".into(), json!("2023-06-27")),
        ]),
        ..Default::default()
    };
    assert_eq!(
        memstation_service::memory::rerank_document_text(&sum_doc),
        "[summary] Thematic cross-session summary of restoring an old car."
    );
    assert_eq!(
        format_attributed_evidence_line(&sum_doc),
        "[recorded 2023-06-27] Thematic cross-session summary of restoring an old car."
    );
    let mut cands = Vec::new();
    for i in 0..12 {
        cands.push(SearchCandidate {
            document: MemoryDocument {
                id: format!("crowded-f{i}"),
                node_id: format!("crowded-f{i}"),
                conversation_id: "conv-crowded".into(),
                memory_type: MemoryType::Fact,
                content: format!("Verbose fact {i} from one single session"),
                ..Default::default()
            },
            preliminary_score: 0.90 - (i as f64) * 0.01,
            base_semantic_score: 0.90 - (i as f64) * 0.01,
            keyword_score: 0.80 - (i as f64) * 0.01,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        });
    }
    for s in 0..5 {
        cands.push(SearchCandidate {
            document: MemoryDocument {
                id: format!("seg-{s}"),
                node_id: format!("seg-{s}"),
                conversation_id: format!("conv-seg-{s}"),
                memory_type: MemoryType::Segment,
                content: format!("Verbatim multi-turn dialogue passage {s}"),
                ..Default::default()
            },
            preliminary_score: 0.55 - (s as f64) * 0.02,
            base_semantic_score: 0.55 - (s as f64) * 0.02,
            keyword_score: 0.50 - (s as f64) * 0.02,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        });
    }
    for h in 0..4 {
        cands.push(SearchCandidate {
            document: MemoryDocument {
                id: format!("hop-f{h}"),
                node_id: format!("hop-f{h}"),
                conversation_id: format!("conv-hop-{h}"),
                memory_type: MemoryType::Fact,
                content: format!("Complementary multi-hop fact {h}"),
                ..Default::default()
            },
            preliminary_score: 0.62 - (h as f64) * 0.01,
            base_semantic_score: 0.62 - (h as f64) * 0.01,
            keyword_score: 0.60 - (h as f64) * 0.01,
            entity_score: 0.0,
            relation_expansion: 0.0,
            supersession_boost: 0.0,
            conversation_boost: 0.0,
        });
    }

    let admitted = balance_rerank_channels(&cands, 15);
    let top15 = &admitted[..15];
    let seg_count = top15
        .iter()
        .filter(|c| c.document.memory_type == MemoryType::Segment)
        .count();
    assert!(
        seg_count >= 2,
        "expected >= 2 segments in 15-slot mixed rerank pool, got {seg_count}"
    );
    let hop_count = top15
        .iter()
        .filter(|c| c.document.conversation_id.starts_with("conv-hop-"))
        .count();
    assert_eq!(
        hop_count, 4,
        "all 4 distinct multi-hop sessions must survive crowded-session anti-monopoly"
    );

    // 3. Verify Passage <-> Derived co-activation & Sufficiency-Guided Top-N (`top_n = 10`)
    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("u-div");
    let gen_id = "gen-div";

    // Conv-A has a strong seed fact citing sequence_num 2, a grounding segment [1..4],
    // an ungrounded sibling fact at sequence_num 12, plus 4 redundant facts in Conv-A.
    store
        .store_document(MemoryDocument {
            id: "a-seed-fact".into(),
            node_id: "node:a-seed-fact".into(),
            generation_id: gen_id.into(),
            user_id: "u-div".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-a".into(),
            memory_type: MemoryType::Fact,
            content: "Melanie went camping in Yosemite mountains.".into(),
            importance: 1.0,
            decay_factor: 1.0,
            metadata: HashMap::from([(
                "source_quotes".into(),
                json!([{"source_id": "msg-2", "sequence_num": 2, "quote": "camping in Yosemite"}]),
            )]),
            ..Default::default()
        })
        .await
        .unwrap();
    store
        .store_document(MemoryDocument {
            id: "a-grounding-seg".into(),
            node_id: "node:a-grounding-seg".into(),
            generation_id: gen_id.into(),
            user_id: "u-div".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-a".into(),
            memory_type: MemoryType::Segment,
            content: "user: I took the kids camping in Yosemite mountains.".into(),
            importance: 1.0,
            decay_factor: 1.0,
            metadata: HashMap::from([
                ("start_sequence".into(), json!(1)),
                ("end_sequence".into(), json!(4)),
            ]),
            ..Default::default()
        })
        .await
        .unwrap();
    store
        .store_document(MemoryDocument {
            id: "a-ungrounded-fact".into(),
            node_id: "node:a-ungrounded-fact".into(),
            generation_id: gen_id.into(),
            user_id: "u-div".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-a".into(),
            memory_type: MemoryType::Fact,
            content: "Bought groceries downtown.".into(),
            importance: 1.0,
            decay_factor: 1.0,
            metadata: HashMap::from([(
                "source_quotes".into(),
                json!([{"source_id": "msg-12", "sequence_num": 12, "quote": "groceries"}]),
            )]),
            ..Default::default()
        })
        .await
        .unwrap();
    for k in 0..5 {
        store
            .store_document(MemoryDocument {
                id: format!("a-dup-{k}"),
                node_id: format!("node:a-dup-{k}"),
                generation_id: gen_id.into(),
                user_id: "u-div".into(),
                workspace_id: ws.clone(),
                conversation_id: "conv-a".into(),
                memory_type: MemoryType::Fact,
                content: format!("Melanie camping trip detail {k} in Yosemite"),
                importance: 1.0,
                decay_factor: 1.0,
                metadata: HashMap::from([(
                    "source_quotes".into(),
                    json!([{"source_id": "msg-2", "sequence_num": 2, "quote": "camping"}]),
                )]),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for b in 0..5 {
        store
            .store_document(MemoryDocument {
                id: format!("other-conv-{b}"),
                node_id: format!("node:other-conv-{b}"),
                generation_id: gen_id.into(),
                user_id: "u-div".into(),
                workspace_id: ws.clone(),
                conversation_id: format!("conv-b-{b}"),
                memory_type: MemoryType::Fact,
                content: format!("Melanie pottery workshop in Seattle session {b}"),
                importance: 1.0,
                decay_factor: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }

    // First verify raw preliminary co-activation without reranker: grounding segment outranks ungrounded sibling fact!
    let engine_no_rr =
        MemoryEngine::new(Arc::clone(&store) as Arc<dyn MemoryRepository>, None, None);
    let res_no_rr = engine_no_rr
        .search(SearchInput {
            user_id: "u-div".into(),
            workspace_id: ws.clone(),
            generation_id: gen_id.into(),
            query: "Yosemite".into(),
            top_n: 10,
            include_segments: true,
            include_conversation: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let seg_score = res_no_rr
        .memories
        .iter()
        .find(|m| m.id == "a-grounding-seg")
        .unwrap()
        .effective_score;
    let ungrounded_score = res_no_rr
        .memories
        .iter()
        .find(|m| m.id == "a-ungrounded-fact")
        .unwrap()
        .effective_score;
    assert!(
        seg_score > ungrounded_score,
        "grounding segment ({seg_score}) must outrank ungrounded sibling fact ({ungrounded_score})"
    );

    // Next verify sufficiency-guided Top-10 under reranker promotes uncovered pottery sessions over 5th Conv-A duplicate!
    struct FixedReranker;
    #[async_trait]
    impl Reranker for FixedReranker {
        async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
            Ok(input
                .documents
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let score = if d.id == "node:a-seed-fact" {
                        0.96
                    } else if d.id == "node:a-grounding-seg" {
                        0.91
                    } else if d.id.starts_with("node:a-dup-") {
                        0.68
                    } else if d.id.starts_with("node:other-conv-") {
                        0.60
                    } else {
                        0.10
                    };
                    RerankResult {
                        document_id: d.id.clone(),
                        index: i,
                        score,
                    }
                })
                .collect())
        }
    }

    let engine_rr = Arc::new(
        MemoryEngine::new(Arc::clone(&store) as Arc<dyn MemoryRepository>, None, None)
            .with_reranker(Arc::new(FixedReranker)),
    );
    engine_rr.set_rerank_config(RerankConfig {
        model: "mlx:test-reranker".into(),
        ..Default::default()
    });
    let res = engine_rr
        .search(SearchInput {
            user_id: "u-div".into(),
            workspace_id: ws,
            generation_id: gen_id.into(),
            query: "Melanie camping Yosemite and pottery Seattle".into(),
            top_n: 10,
            include_segments: true,
            include_conversation: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res.memories[0].id, "a-seed-fact");
    assert_eq!(res.memories[1].id, "a-grounding-seg");
    let uncovered_pottery_admitted = res
        .memories
        .iter()
        .filter(|m| m.conversation_id.starts_with("conv-b-"))
        .count();
    assert_eq!(
        uncovered_pottery_admitted, 5,
        "all 5 uncovered pottery sessions must enter top-10 ahead of redundant same-quote Conv-A duplicates"
    );

    // Finally verify zero side-effect guarantee: thematic Summaries and distinct-turn facts
    // from the same multi-fact session are never penalized below lower-scored candidates!
    let store_multi = Arc::new(InMemoryStore::new());
    let ws_multi = personal_workspace_id("u-multi");
    store_multi
        .store_document(MemoryDocument {
            id: "m-seg".into(),
            node_id: "node:m-seg".into(),
            generation_id: gen_id.into(),
            user_id: "u-multi".into(),
            workspace_id: ws_multi.clone(),
            conversation_id: "conv-m".into(),
            memory_type: MemoryType::Segment,
            content: "user: Jon and Gina shared music preferences.".into(),
            importance: 1.0,
            decay_factor: 1.0,
            metadata: HashMap::from([
                ("start_sequence".into(), json!(1)),
                ("end_sequence".into(), json!(2)),
            ]),
            ..Default::default()
        })
        .await
        .unwrap();
    store_multi
        .store_document(MemoryDocument {
            id: "m-sum".into(),
            node_id: "node:m-sum".into(),
            generation_id: gen_id.into(),
            user_id: "u-multi".into(),
            workspace_id: ws_multi.clone(),
            conversation_id: "conv-m".into(),
            memory_type: MemoryType::Summary,
            content: "Jon and Gina discussed hip-hop, pop, and Japanese music.".into(),
            importance: 1.0,
            decay_factor: 1.0,
            ..Default::default()
        })
        .await
        .unwrap();
    for t in 0..8 {
        store_multi
            .store_document(MemoryDocument {
                id: format!("m-fact-{t}"),
                node_id: format!("node:m-fact-{t}"),
                generation_id: gen_id.into(),
                user_id: "u-multi".into(),
                workspace_id: ws_multi.clone(),
                conversation_id: "conv-m".into(),
                memory_type: MemoryType::Fact,
                content: format!("Distinct music fact {t} from turn {}", t + 3),
                importance: 1.0,
                decay_factor: 1.0,
                metadata: HashMap::from([(
                    "source_quotes".into(),
                    json!([{"source_id": format!("msg-{}", t + 3), "sequence_num": t + 3, "quote": "music"}]),
                )]),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for n in 0..4 {
        store_multi
            .store_document(MemoryDocument {
                id: format!("noise-{n}"),
                node_id: format!("node:noise-{n}"),
                generation_id: gen_id.into(),
                user_id: "u-multi".into(),
                workspace_id: ws_multi.clone(),
                conversation_id: format!("conv-noise-{n}"),
                memory_type: MemoryType::Fact,
                content: format!("Unrelated music mention {n}"),
                importance: 1.0,
                decay_factor: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }

    struct MultiFactReranker;
    #[async_trait]
    impl Reranker for MultiFactReranker {
        async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
            Ok(input
                .documents
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let score = if d.id == "node:m-seg" {
                        0.92
                    } else if d.id == "node:m-sum" {
                        0.85
                    } else if d.id.starts_with("node:m-fact-") {
                        0.72
                    } else {
                        0.55
                    };
                    RerankResult {
                        document_id: d.id.clone(),
                        index: i,
                        score,
                    }
                })
                .collect())
        }
    }

    let engine_multi = Arc::new(
        MemoryEngine::new(
            Arc::clone(&store_multi) as Arc<dyn MemoryRepository>,
            None,
            None,
        )
        .with_reranker(Arc::new(MultiFactReranker)),
    );
    engine_multi.set_rerank_config(RerankConfig {
        model: "mlx:test-reranker".into(),
        ..Default::default()
    });
    let multi_res = engine_multi
        .search(SearchInput {
            user_id: "u-multi".into(),
            workspace_id: ws_multi,
            generation_id: gen_id.into(),
            query: "music preferences".into(),
            top_n: 10,
            include_segments: true,
            include_conversation: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        multi_res.memories.iter().any(|m| m.id == "m-sum"),
        "thematic summary must not be penalized out of top-10"
    );
    let multi_facts = multi_res
        .memories
        .iter()
        .filter(|m| m.id.starts_with("m-fact-"))
        .count();
    assert_eq!(
        multi_facts, 8,
        "all 8 distinct-turn facts from the same session must survive without penalty ahead of lower-scored noise"
    );
}
