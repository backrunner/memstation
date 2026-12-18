use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
struct Fixture {
    query: String,
    anchor: String,
    detail: String,
    overlap: String,
    competitor: String,
    detail_similarity: f32,
    competitor_similarity: f32,
    expected_head: Vec<String>,
    cases: Vec<Case>,
    limits: Vec<Case>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Case {
    name: String,
    same: bool,
    expand: bool,
    overlap: bool,
    second: bool,
    rejected: bool,
    reverse: bool,
    expired: bool,
    tie: bool,
    ranked: bool,
    retired: bool,
    padding: usize,
    conflict: bool,
    weak: Option<String>,
    link: String,
    other: Option<String>,
    support: Option<String>,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/summary_support.json"
    ))
    .unwrap()
}

struct ZeroDetail;

#[async_trait]
impl Reranker for ZeroDetail {
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        Ok(input
            .documents
            .iter()
            .enumerate()
            .map(|(index, doc)| RerankResult {
                document_id: doc.id.clone(),
                index,
                score: if doc.id == "valve" { 0.0 } else { 1.0 },
            })
            .collect())
    }
}

async fn scenario(f: &Fixture, case: &Case) -> (MemoryEngine, SearchInput) {
    seed(Arc::new(InMemoryStore::new()), f, case, "gardener", "").await
}

async fn seed(
    store: Arc<dyn MemoryRepository>,
    f: &Fixture,
    case: &Case,
    user: &str,
    prefix: &str,
) -> (MemoryEngine, SearchInput) {
    let key = |id: &str| format!("{prefix}{id}");
    let input = SearchInput {
        workspace_id: personal_workspace_id(user),
        user_id: user.into(),
        generation_id: "rotation".into(),
        query: f.query.clone(),
        top_n: 4,
        include_conversation: case.expand,
        ..Default::default()
    };
    let vectors = Arc::new(InMemoryVectorStore::new());
    let mut engine = MemoryEngine::new(
        store.clone(),
        Some(vectors.clone()),
        Some(Arc::new(StaticTestEmbedder)),
    );
    if case.ranked {
        engine = engine.with_reranker(Arc::new(ZeroDetail));
        engine.set_rerank_config(RerankConfig {
            model: "mlx:fixed".into(),
            ..Default::default()
        });
    }
    for (id, content, similarity, paired) in [
        ("overview", &f.anchor, 1.0, true),
        (
            "valve",
            if case.overlap { &f.overlap } else { &f.detail },
            f.detail_similarity,
            case.same,
        ),
        (
            "pipe",
            case.other.as_ref().unwrap_or(&f.competitor),
            f.competitor_similarity,
            case.second,
        ),
    ] {
        let summary = id == "overview" || (case.tie && id == "pipe");
        let kind = if summary {
            MemoryType::Summary
        } else {
            MemoryType::Fact
        };
        let mut doc = MemoryDocument {
            id: key(id),
            node_id: key(id),
            memory_type: kind.clone(),
            user_id: input.user_id.clone(),
            workspace_id: input.workspace_id.clone(),
            generation_id: input.generation_id.clone(),
            conversation_id: key(if paired { "nursery" } else { id }),
            content: if summary {
                f.anchor.clone()
            } else {
                content.clone()
            },
            importance: 1.0,
            decay_factor: 1.0,
            valid_to: (case.expired && id == "valve").then(|| Utc::now() - ChronoDuration::days(1)),
            metadata: [(
                "summary_support".into(),
                json!({"method":"forged","node_id":"other"}),
            )]
            .into(),
            ..Default::default()
        };
        if case.retired && summary {
            doc.metadata
                .insert("superseded_by_id".into(), json!("replacement"));
        }
        if case.padding > 0 && id == "valve" {
            doc.content.push(' ');
            doc.content.push_str(&"x".repeat(case.padding));
        }
        store.store_document(doc).await.unwrap();
        let cosine = if summary { 1.0 } else { similarity };
        vectors
            .upsert_embedding(VectorUpsert {
                embedding_id: format!("vec-{id}"),
                workspace_id: input.workspace_id.clone(),
                user_id: input.user_id.clone(),
                generation_id: input.generation_id.clone(),
                node_id: key(id),
                node_type: kind,
                embedding_model: "test-embed".into(),
                embedding_version: 1,
                vector: vec![(1.0 - cosine * cosine).sqrt(), cosine],
                ..Default::default()
            })
            .await
            .unwrap();
        if !case.link.is_empty() && (id == "valve" || (id == "pipe" && case.second)) {
            let (src, dst) = if case.reverse {
                (id, "overview")
            } else {
                ("overview", id)
            };
            store
                .link_documents(MemoryRelation {
                    id: format!("{prefix}edge-{id}"),
                    workspace_id: input.workspace_id.clone(),
                    user_id: input.user_id.clone(),
                    generation_id: input.generation_id.clone(),
                    src_node_id: key(src),
                    dst_node_id: key(dst),
                    relation_type: case.link.clone(),
                    weight: 0.9,
                    metadata: [(
                        "confidence".into(),
                        json!(if case.rejected { 0.0 } else { 0.9 }),
                    )]
                    .into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
    }
    if let Some(kind) = &case.weak {
        store
            .link_documents(MemoryRelation {
                id: key("weak"),
                workspace_id: input.workspace_id.clone(),
                user_id: input.user_id.clone(),
                generation_id: input.generation_id.clone(),
                src_node_id: key("overview"),
                dst_node_id: key("pipe"),
                relation_type: kind.clone(),
                weight: 0.01,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    if case.conflict {
        store
            .link_documents(MemoryRelation {
                id: key("inconsistent"),
                workspace_id: input.workspace_id.clone(),
                user_id: input.user_id.clone(),
                generation_id: input.generation_id.clone(),
                src_node_id: key("valve"),
                dst_node_id: key("overview"),
                relation_type: "contradicts".into(),
                weight: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    (engine, input)
}

#[tokio::test]
async fn do_not_reinforce_conflicting_retired_or_excessive_context() {
    let f = fixture();
    let mut violations = Vec::new();
    for case in &f.limits {
        let (engine, input) = scenario(&f, case).await;
        let debug = engine
            .search_with_variant(input, SearchVariant::Full)
            .await
            .unwrap();
        let detail = debug
            .result
            .memories
            .iter()
            .find(|d| d.id == "valve")
            .unwrap();
        if detail.metadata.contains_key("summary_support")
            || debug.components["valve"].summary_score != 0.0
        {
            violations.push(&case.name);
        }
    }
    assert!(violations.is_empty(), "{violations:?}");
}

#[tokio::test]
async fn bounded_summary_support_distinguishes_citation_conversation_and_coincidence() {
    let f = fixture();
    for case in &f.cases {
        let (engine, input) = scenario(&f, case).await;
        for variant in [SearchVariant::FullNoRelations, SearchVariant::Full] {
            let debug = engine
                .search_with_variant(input.clone(), variant)
                .await
                .unwrap();
            let docs = &debug.result.memories;
            let detail = docs.iter().find(|d| d.id == "valve").unwrap();
            let c = &debug.components["valve"];
            let expected = case
                .support
                .as_deref()
                .filter(|_| variant == SearchVariant::Full);
            assert_eq!(
                detail
                    .metadata
                    .get("summary_support")
                    .and_then(|v| v["method"].as_str()),
                expected,
                "{} {variant:?} {:?}",
                case.name,
                detail.metadata.get("summary_support"),
            );
            assert_eq!(
                docs.iter()
                    .filter(|d| d.metadata.contains_key("summary_support"))
                    .count(),
                usize::from(expected.is_some()),
                "{}",
                case.name
            );
            if case.ranked {
                assert!(c.rerank_applied);
                assert_eq!(detail.score, 0.0);
            } else if let Some(method) = expected {
                assert_eq!(
                    docs.iter()
                        .take(2)
                        .map(|d| d.id.clone())
                        .collect::<Vec<_>>(),
                    f.expected_head,
                    "{}",
                    case.name
                );
                let weight = if method == "derived_from" { 0.81 } else { 0.62 };
                let direct = c.direct_score;
                assert!(
                    (detail.score - (direct + direct * (1.0 - direct) * weight)).abs() < 1e-6,
                    "{} {c:?}",
                    case.name
                );
                assert_eq!(detail.metadata["summary_support"]["node_id"], "overview");
                assert!(detail.effective_score < docs[0].effective_score);
                assert_eq!(detail.score, c.semantic_score);
            } else {
                assert_eq!(detail.score, c.direct_score, "{}", case.name);
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires a dedicated empty PostgreSQL test database with pgvector"]
async fn postgres_summary_support() {
    use memstation_domain::UserRecord;
    use memstation_store::{
        IdentityRepository, PostgresStore, UserRepository, default_migrations_dir, run_migrations,
    };

    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = Arc::new(PostgresStore::connect(&url, 3).await.unwrap());
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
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
    let f = fixture();
    let case = Case {
        same: true,
        expand: true,
        overlap: true,
        ..Default::default()
    };
    let (engine, input) = seed(store.clone(), &f, &case, &user, &user).await;
    let service = MemoryService::new(Arc::new(engine), store.clone());
    let summary = format!("{user}overview");
    let valve = format!("{user}valve");
    // Run live revalidation against the same records before, during, and
    // after the citation becomes contested. Hold all direct scores fixed.
    for (link, expected) in [
        (None, Some("conversation")),
        (Some("derived_from"), Some("derived_from")),
        (Some("contradicts"), None),
    ] {
        if let Some(kind) = link {
            store
                .link_documents(MemoryRelation {
                    user_id: user.clone(),
                    workspace_id: input.workspace_id.clone(),
                    generation_id: input.generation_id.clone(),
                    src_node_id: summary.clone(),
                    dst_node_id: valve.clone(),
                    relation_type: kind.into(),
                    weight: 0.9,
                    metadata: [("confidence".into(), json!(0.9))].into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let debug = service
            .debug_search(input.clone(), SearchVariant::Full)
            .await
            .unwrap();
        let docs = &debug.result.memories;
        assert_eq!(docs[0].node_id, summary);
        let detail = docs.iter().find(|doc| doc.node_id == valve).unwrap();
        assert_eq!(
            detail
                .metadata
                .get("summary_support")
                .and_then(|v| v["method"].as_str()),
            expected,
            "{link:?}"
        );
        assert_eq!(
            debug.components[&valve].summary_score > 0.0,
            expected.is_some()
        );
    }
}
