use super::*;
use async_trait::async_trait;
use memstation_domain::{
    DomainError, DomainResult, EmbeddingInput, EmbeddingResult, RerankInput, RerankResult,
};
use memstation_service::{
    Embedder, QueryEntities, QueryEntityExtractor, Reranker, memory::RerankConfig,
};
use memstation_store::InMemoryVectorStore;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

#[derive(Default)]
struct Calls {
    embeddings: AtomicUsize,
    entities: AtomicUsize,
    warmups: AtomicUsize,
    denied: AtomicBool,
}

#[async_trait]
impl Embedder for Calls {
    async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult> {
        assert_eq!(input.input_type, "query");
        self.embeddings.fetch_add(1, SeqCst);
        tokio::task::yield_now().await;
        if self.denied.load(SeqCst) {
            return Err(DomainError::AccessDenied);
        }
        Ok(EmbeddingResult {
            model: "fixture".into(),
            vector: vec![1.0, 0.0],
            tokens: 17,
        })
    }
}

#[async_trait]
impl QueryEntityExtractor for Calls {
    async fn extract_query_entities(
        &self,
        user: &str,
        ws: &str,
        _: &str,
    ) -> DomainResult<QueryEntities> {
        assert_eq!(ws, personal_workspace_id(user));
        self.entities.fetch_add(1, SeqCst);
        tokio::task::yield_now().await;
        Ok(QueryEntities::default())
    }
}

#[async_trait]
impl Reranker for Calls {
    fn prepare_query(&self, _: &str, _: &[String]) {
        self.warmups.fetch_add(1, SeqCst);
    }
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        Ok(input
            .documents
            .into_iter()
            .enumerate()
            .map(|(index, doc)| RerankResult {
                document_id: doc.id,
                index,
                score: 0.9,
            })
            .collect())
    }
}

#[tokio::test]
async fn query_work_stays_within_one_injection() {
    let data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    let case = &data["query_work"];
    let query = case["query"].as_str().unwrap();
    let store = Arc::new(InMemoryStore::new());
    let calls = Arc::new(Calls::default());
    let engine = MemoryEngine::new(
        store.clone(),
        Some(Arc::new(InMemoryVectorStore::new())),
        Some(calls.clone()),
    )
    .with_entity_extractor(calls.clone(), Duration::from_secs(1))
    .with_reranker(calls.clone());
    engine.set_rerank_config(RerankConfig {
        model: "fixture".into(),
        ..Default::default()
    });
    let check = |n: usize| {
        let count = n * case["calls_per_request"].as_u64().unwrap() as usize;
        assert_eq!(
            [
                calls.embeddings.load(SeqCst),
                calls.entities.load(SeqCst),
                calls.warmups.load(SeqCst)
            ],
            [count; 3]
        );
    };
    engine.inject(injection_request(" ", 2048)).await.unwrap();
    check(case["calls_for_blank_query"].as_u64().unwrap() as usize);
    let primary = segments(
        &[(MessageRole::User, case["original"].as_str().unwrap())],
        2048,
        0,
    )
    .remove(0);
    store.store_document(primary).await.unwrap();
    let req = injection_request(query, 2048);
    let (_, packet) = engine.inject(req.clone()).await.unwrap();
    assert_eq!(
        json!(packet.search.query_embedding_tokens),
        case["embedding_tokens"]
    );
    check(1);
    let scope = input();
    store
        .store_document(MemoryDocument {
            id: "fact".into(),
            node_id: "node-fact".into(),
            memory_type: MemoryType::Fact,
            content: case["derived"].as_str().unwrap().into(),
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            generation_id: scope.generation_id.clone(),
            importance: 1.0,
            decay_factor: 1.0,
            ..Default::default()
        })
        .await
        .unwrap();
    let mut other = req.clone();
    other.user_id = "visitor".into();
    other.workspace_id = personal_workspace_id("visitor");
    let (a, b) = tokio::join!(engine.inject(req.clone()), engine.inject(other));
    assert!(!a.unwrap().1.search.memories.is_empty());
    assert!(b.unwrap().1.search.memories.is_empty());
    check(3);
    calls.denied.store(true, SeqCst);
    assert!(matches!(
        engine.inject(req.clone()).await,
        Err(DomainError::AccessDenied)
    ));
    check(4);
    calls.denied.store(false, SeqCst);
    engine.inject(req).await.unwrap();
    check(5);
    engine
        .search(SearchInput {
            query: query.into(),
            ..scope
        })
        .await
        .unwrap();
    check(6);
}

#[tokio::test]
async fn empty_recall_accounts_for_work_without_caching_the_miss() {
    use memstation_service::memory::scoring::SearchVariant;
    let case = receipt_case();
    let query = case["query"].as_str().unwrap();
    let store = Arc::new(InMemoryStore::new());
    let calls = Arc::new(Calls::default());
    let engine = MemoryEngine::new(
        store.clone(),
        Some(Arc::new(InMemoryVectorStore::new())),
        Some(calls.clone()),
    )
    .with_reranker(calls.clone());
    engine.set_rerank_config(RerankConfig {
        model: "fixture".into(),
        ..Default::default()
    });
    let req = injection_request(query, 2048);
    let (_, packet) = engine.inject(req.clone()).await.unwrap();
    assert_eq!(json!(packet.search.total), case["before_write"]);
    assert_eq!(calls.embeddings.load(SeqCst), 1);
    assert_eq!(
        json!(packet.search.query_embedding_tokens),
        case["charged_tokens"]
    );

    let miss = engine
        .search_with_variant(
            SearchInput {
                query: query.into(),
                include_conversation: true,
                ..input()
            },
            SearchVariant::Full,
        )
        .await
        .unwrap();
    assert!(miss.result.memories.is_empty() && miss.candidates.is_empty());
    assert!(miss.result.entity_recall.is_some());
    assert_eq!(
        json!(miss.result.query_embedding_tokens),
        case["charged_tokens"]
    );
    assert_eq!(json!(miss.rerank.reason), case["rerank_reason"]);
    assert_eq!(miss.result.rerank.unwrap()["reason"], case["rerank_reason"]);
    assert_eq!(calls.embeddings.load(SeqCst), 2);

    store
        .store_document(segments(&[(MessageRole::User, query)], 2048, 0).remove(0))
        .await
        .unwrap();
    let (_, visible) = engine.inject(req).await.unwrap();
    assert_eq!(json!(visible.search.total), case["after_write"]);
    assert_eq!(calls.embeddings.load(SeqCst), 3);
    let browse = engine
        .search(SearchInput {
            query: "   ".into(),
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(json!(browse.total), case["after_write"]);
    assert_eq!(calls.embeddings.load(SeqCst), 3);
}

fn receipt_case() -> serde_json::Value {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    fixture["unseeded"].clone()
}

#[tokio::test]
async fn lexical_hits_do_not_imply_embedding_use() {
    let case = receipt_case();
    let query = case["query"].as_str().unwrap();
    let store = Arc::new(InMemoryStore::new());
    store
        .store_document(segments(&[(MessageRole::User, query)], 2048, 0).remove(0))
        .await
        .unwrap();
    let engine = MemoryEngine::new(store, None, None);
    let (_, packet) = engine.inject(injection_request(query, 2048)).await.unwrap();
    assert_eq!(json!(packet.search.total), case["after_write"]);
    assert_eq!(
        json!(packet.search.query_embedding_tokens),
        case["no_receipt"]
    );
}

#[tokio::test]
async fn embedding_receipt_survives_vector_lookup_errors() {
    struct Stub(Option<EmbeddingResult>);

    #[async_trait]
    impl Embedder for Stub {
        async fn embed(&self, _: EmbeddingInput) -> DomainResult<EmbeddingResult> {
            self.0
                .clone()
                .ok_or_else(|| DomainError::Internal("unavailable".into()))
        }
    }

    let case = receipt_case();
    let query = case["query"].as_str().unwrap();
    let store = Arc::new(InMemoryStore::new());
    store
        .store_document(segments(&[(MessageRole::User, query)], 2048, 0).remove(0))
        .await
        .unwrap();
    let receipt = |vector, tokens| {
        Some(EmbeddingResult {
            model: "fixture".into(),
            vector,
            tokens,
        })
    };
    let mut results = Vec::new();
    for embedding in [
        None,
        receipt(vec![1.0, 0.0], 0),
        receipt(vec![], 17),
        // The vector store rejects non-finite values *after* embedding.
        receipt(vec![f32::NAN], 17),
    ] {
        let engine = MemoryEngine::new(
            store.clone(),
            Some(Arc::new(InMemoryVectorStore::new())),
            Some(Arc::new(Stub(embedding))),
        );
        let hit = engine
            .search(SearchInput {
                query: query.into(),
                ..input()
            })
            .await
            .unwrap();
        assert_eq!(json!(hit.total), case["after_write"]);
        results.push(hit.query_embedding_tokens);
    }
    assert_eq!(json!(results), case["embedding_outcomes"]);
}

#[tokio::test]
async fn historical_receipts_follow_actual_lookups_and_propagate_denial() {
    let case = receipt_case();
    let calls = Arc::new(Calls::default());
    let engine = MemoryEngine::new(
        Arc::new(InMemoryStore::new()),
        Some(Arc::new(InMemoryVectorStore::new())),
        Some(calls.clone()),
    );
    let request = SearchInput {
        query: case["query"].as_str().unwrap().into(),
        as_of: Some(chrono::DateTime::UNIX_EPOCH),
        ..input()
    };
    let known = engine
        .search(SearchInput {
            known_at: request.as_of,
            ..request.clone()
        })
        .await
        .unwrap();
    assert_eq!(calls.embeddings.load(SeqCst), 0);
    assert_eq!(json!(known.query_embedding_tokens), case["no_receipt"]);
    let valid = engine.search(request.clone()).await.unwrap();
    assert_eq!(calls.embeddings.load(SeqCst), 1);
    calls.denied.store(true, SeqCst);
    let denied = engine.search(request).await;
    assert_eq!(calls.embeddings.load(SeqCst), 2);
    assert!(matches!(denied, Err(DomainError::AccessDenied)));
    assert_eq!(json!(valid.query_embedding_tokens), case["charged_tokens"]);
}
