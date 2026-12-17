use memstation_domain::{
    Agent, KeyMemory, KeywordMatch, MemoryDocument, MemoryType, Partition, UserRecord,
    personal_workspace_id,
};
use memstation_store::{
    IdentityRepository, InMemoryStore, LexicalSearchInput, MemoryRepository, PostgresStore,
    UserRepository, default_migrations_dir, run_migrations,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct ScopeCase {
    visible: String,
    other: String,
    restricted: String,
    queries: Vec<String>,
    restricted_copies: usize,
}

async fn check_measurements(
    store: &(impl MemoryRepository + IdentityRepository + UserRepository),
) -> Vec<(LexicalSearchInput, Vec<KeywordMatch>)> {
    let user = uuid::Uuid::new_v4().to_string();
    let ws = personal_workspace_id(&user);
    store
        .upsert_user(
            UserRecord {
                id: user.clone(),
                name: "Walker".into(),
                email: format!("{user}@example.test"),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    store
        .ensure_personal_workspace(&user, "Walker")
        .await
        .unwrap();
    let agent = store
        .create_agent(
            Agent {
                user_id: user.clone(),
                name: "Trail".into(),
                ..Default::default()
            },
            vec!["memory.read".into()],
        )
        .await
        .unwrap()
        .agent;
    let partition = store
        .create_partition(Partition {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            agent_id: agent.id,
            audience_actor_ids: vec![agent.actor_id],
            ..Default::default()
        })
        .await
        .unwrap();
    let distance = |key: &str, text: &str, partition: &str, category: &str| MemoryDocument {
        id: format!("{user}-{key}"),
        node_id: format!("node:fact:{user}-{key}"),
        workspace_id: ws.clone(),
        user_id: user.clone(),
        partition_id: partition.into(),
        generation_id: "measurements".into(),
        content: text.into(),
        memory_type: MemoryType::Fact,
        metadata: [
            ("category".into(), json!(category)),
            ("fact_key".into(), json!(key)),
        ]
        .into(),
        importance: 1.0,
        ..Default::default()
    };
    let query = LexicalSearchInput {
        user_id: user.clone(),
        workspace_id: ws.clone(),
        generation_id: "measurements".into(),
        query: "How many kilometers?".into(),
        allowed_types: vec![MemoryType::Fact],
        limit: 8,
        ..Default::default()
    };
    let exact = distance("stretch", "4 kilometers", "", "walking");
    let private = distance("trek", "5 km", &partition.id, "walking");
    let british = distance("cycle", "6 kilometres", "", "cycling");
    let chinese = distance("stroll", "7 公里", "", "walking");
    let fetch = |q| store.search_keyword_matches(q);
    store.store_document(exact.clone()).await.unwrap();
    let original = fetch(query.clone()).await.unwrap();
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].node_id, exact.node_id);
    store.store_document(private.clone()).await.unwrap();
    assert_eq!(fetch(query.clone()).await.unwrap(), original);
    let mut allowed = query.clone();
    allowed.partition_id = partition.id.clone();
    let hits = fetch(allowed).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].node_id, exact.node_id);
    assert_eq!(hits[1].node_id, private.node_id);
    assert!(hits[0].score > hits[1].score && hits[1].score > 0.0);
    for doc in [
        british.clone(),
        chinese.clone(),
        distance("unit", "5 miles", "", "walking"),
    ] {
        store.store_document(doc).await.unwrap();
    }
    let hits = fetch(query.clone()).await.unwrap();
    assert_eq!(hits.len(), 3);
    for doc in [exact.clone(), british, chinese.clone()] {
        assert!(hits.iter().any(|v| v.node_id == doc.node_id));
    }
    let mut scoped = query.clone();
    scoped.categories = vec!["walking".into()];
    let hits = fetch(scoped).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].node_id, exact.node_id);
    assert_eq!(hits[1].node_id, chinese.node_id);
    // A repeated term cannot multiply postings or change document frequency.
    let repeated = LexicalSearchInput {
        query: "How many kilometers? Kilometers?".into(),
        ..query.clone()
    };
    assert_eq!(
        fetch(repeated).await.unwrap(),
        fetch(query.clone()).await.unwrap()
    );
    // A generation-scoped search can still find cross-generation Key
    // Memory. An ordinary fact with an empty generation must stay out.
    let mut unversioned = distance("excluded", "8 km", "", "walking");
    unversioned.generation_id.clear();
    store.store_document(unversioned).await.unwrap();
    let shared = KeyMemory {
        id: format!("{user}-preference"),
        node_id: format!("node:key_memory:{user}-preference"),
        user_id: user.clone(),
        workspace_id: ws.clone(),
        key: "distance".into(),
        value: "9 km".into(),
        review_status: "approved".into(),
        ..Default::default()
    };
    store.upsert_key_memory(shared.clone()).await.unwrap();
    for text in ["How many kilometers?", "km"] {
        let hits = fetch(LexicalSearchInput {
            generation_id: "another".into(),
            allowed_types: vec![MemoryType::KeyMemory, MemoryType::Fact],
            query: text.into(),
            ..query.clone()
        })
        .await
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].node_id, shared.node_id);
    }
    // Equal features must reach the node-ID tiebreaker even if the
    // documents arrive in reverse order and the requested limit cuts a tie.
    let mut tied = Vec::new();
    for i in (0..32).rev() {
        let place = if i < 12 { "summit" } else { "valley" };
        let mut doc = distance(
            &format!("trail{i:02}"),
            &format!("field report trail {place} 17 km"),
            "",
            "walking",
        );
        doc.generation_id = "trails".into();
        if i < 12 {
            tied.push(doc.node_id.clone());
        }
        store.store_document(doc).await.unwrap();
    }
    tied.sort();
    for text in [
        "summit trail field report",
        "How many kilometers? Summit trail field report",
    ] {
        let hits = fetch(LexicalSearchInput {
            generation_id: "trails".into(),
            query: text.into(),
            ..query.clone()
        })
        .await
        .unwrap();
        assert_eq!(hits.len(), query.limit);
        for (hit, expected) in hits.iter().zip(&tied) {
            assert_eq!(&hit.node_id, expected);
            assert_eq!(hit.score, hits[0].score);
        }
    }
    // A private posting must neither change IDF nor displace a visible
    // match before the requested limit is applied.
    let scope: ScopeCase = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/lexical_scope.json"
    ))
    .unwrap();
    let scoped_doc = |key: &str, text: &str, partition: &str| {
        let mut doc = distance(key, text, partition, "walking");
        doc.generation_id = "isolation".into();
        doc
    };
    let visible = scoped_doc("ridge", &scope.visible, "");
    store.store_document(visible.clone()).await.unwrap();
    store
        .store_document(scoped_doc("plain", &scope.other, ""))
        .await
        .unwrap();
    let mut controls = Vec::new();
    for text in scope.queries {
        let input = LexicalSearchInput {
            generation_id: "isolation".into(),
            query: text,
            limit: 1,
            ..query.clone()
        };
        let hits = fetch(input.clone()).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].node_id, visible.node_id);
        controls.push((input, hits));
    }
    for i in 0..scope.restricted_copies {
        let doc = scoped_doc(&format!("hidden{i}"), &scope.restricted, &partition.id);
        store.store_document(doc).await.unwrap();
        if i == 0 || i + 1 == scope.restricted_copies {
            for (input, expected) in &controls {
                assert_eq!(
                    &fetch(input.clone()).await.unwrap(),
                    expected,
                    "{}",
                    input.query
                );
            }
        }
    }
    for (input, _) in &mut controls {
        input.partition_id = partition.id.clone();
        input.limit = 2;
        assert_eq!(fetch(input.clone()).await.unwrap().len(), 2);
    }
    for query in [
        LexicalSearchInput {
            generation_id: "another".into(),
            ..query.clone()
        },
        LexicalSearchInput {
            allowed_types: vec![MemoryType::Impression],
            ..query.clone()
        },
        LexicalSearchInput {
            workspace_id: "different".into(),
            ..query.clone()
        },
        LexicalSearchInput {
            user_id: "different".into(),
            ..query
        },
    ] {
        assert!(fetch(query).await.unwrap().is_empty());
    }
    controls
}

#[tokio::test]
async fn measurement_matches_respect_scope_and_exact_weight() {
    check_measurements(&InMemoryStore::new()).await;
}

#[tokio::test]
#[ignore = "requires live PostgreSQL via MEMSTATION_TEST_DATABASE_URL"]
async fn postgres_measurement_matches_respect_scope_and_exact_weight() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = PostgresStore::connect(&url, 5).await.unwrap();
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
    let controls = check_measurements(&store).await;
    // Source retraction invalidates nodes before the projections are
    // rebuilt. Even a reader with partition access must get the original
    // scores back, including corpus length and document frequency.
    let (scope, _) = &controls[0];
    let changed = sqlx::query(
        "UPDATE memory_nodes SET access_status = 'source_invalidated'
         WHERE user_id = $1 AND workspace_id = $2 AND partition_id = $3 AND generation_id = $4",
    )
    .bind(&scope.user_id)
    .bind(&scope.workspace_id)
    .bind(&scope.partition_id)
    .bind(&scope.generation_id)
    .execute(store.pool())
    .await
    .unwrap();
    assert!(changed.rows_affected() > 0);
    for (query, expected) in controls {
        assert_eq!(store.search_keyword_matches(query).await.unwrap(), expected);
    }
}
