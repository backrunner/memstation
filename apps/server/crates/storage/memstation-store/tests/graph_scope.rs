mod common;

use memstation_domain::{
    KeyMemory, MEMORY_RELATION_DERIVED_FROM, MemoryDocument, MemoryRelation, MemoryType,
    RelationQuery,
};
use memstation_store::{
    IdentityRepository, InMemoryStore, MemoryRepository, PostgresStore, UserRepository,
    default_migrations_dir, run_migrations,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Weights {
    visible_weight: f64,
    restricted_weight: f64,
}

async fn check_graph_scope(store: &(impl MemoryRepository + IdentityRepository + UserRepository)) {
    let weights: Weights = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/graph_evidence.json"
    ))
    .unwrap();
    let (user, ws, partition) = common::create_scoped_user(store).await;
    let fact = |key: &str, generation: &str, partition: &str| MemoryDocument {
        id: format!("{user}-{key}"),
        node_id: format!("node:fact:{user}-{key}"),
        workspace_id: ws.clone(),
        user_id: user.clone(),
        partition_id: partition.into(),
        generation_id: generation.into(),
        content: format!("Field report {key}"),
        memory_type: MemoryType::Fact,
        metadata: [("fact_key".into(), serde_json::json!(key))].into(),
        importance: 1.0,
        ..Default::default()
    };
    let seed = fact("seed", "field", "");
    let public = fact("public", "field", "");
    let private = fact("private", "field", &partition.id);
    let other = fact("other", "previous", "");
    let mut revoked = fact("revoked", "field", "");
    revoked.status = "source_invalidated".into();
    let shared = KeyMemory {
        id: format!("{user}-format"),
        node_id: format!("node:key_memory:{user}-format"),
        user_id: user.clone(),
        workspace_id: ws.clone(),
        key: "format".into(),
        value: "concise".into(),
        review_status: "approved".into(),
        ..Default::default()
    };
    store.upsert_key_memory(shared.clone()).await.unwrap();
    for doc in [&seed, &public, &private, &other, &revoked] {
        store.store_document(doc.clone()).await.unwrap();
    }
    // Deliberately place a restricted endpoint on either side of the edge.
    for (src, dst, weight) in [
        (&seed.node_id, &public.node_id, weights.visible_weight),
        (&seed.node_id, &private.node_id, weights.restricted_weight),
        (&private.node_id, &public.node_id, weights.restricted_weight),
        (&revoked.node_id, &seed.node_id, weights.restricted_weight),
        (&other.node_id, &seed.node_id, weights.restricted_weight),
        (&public.node_id, &shared.node_id, weights.visible_weight),
    ] {
        store
            .link_documents(MemoryRelation {
                user_id: user.clone(),
                workspace_id: ws.clone(),
                generation_id: "field".into(),
                src_node_id: src.clone(),
                dst_node_id: dst.clone(),
                relation_type: MEMORY_RELATION_DERIVED_FROM.into(),
                weight,
                source: "analysis".into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let query = RelationQuery {
        user_id: user.clone(),
        workspace_id: ws.clone(),
        generation_id: "field".into(),
        node_ids: vec![seed.node_id.clone()],
        max_hops: 1,
        max_edges_per_node: 1,
        mode: "evidence".into(),
        ..Default::default()
    };
    let edges = store.recall_relations(query.clone()).await.unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].src_node_id, seed.node_id);
    assert_eq!(edges[0].dst_node_id, public.node_id);
    assert_eq!(edges[0].workspace_id, ws);

    let both = store
        .recall_relations(RelationQuery {
            max_hops: 2,
            max_edges_per_node: 10,
            ..query.clone()
        })
        .await
        .unwrap();
    assert_eq!(both.len(), 2);
    assert!(both.iter().any(|e| e.dst_node_id == shared.node_id));
    for input in [
        RelationQuery {
            workspace_id: "unrelated".into(),
            ..query.clone()
        },
        RelationQuery {
            user_id: "unrelated".into(),
            ..query.clone()
        },
        RelationQuery {
            node_ids: vec![private.node_id],
            ..query.clone()
        },
        RelationQuery {
            node_ids: vec![other.node_id],
            ..query.clone()
        },
        RelationQuery {
            node_ids: vec![revoked.node_id],
            ..query
        },
    ] {
        assert!(store.recall_relations(input).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn graph_excludes_hidden_endpoints_before_limits() {
    check_graph_scope(&InMemoryStore::new()).await;
}

#[tokio::test]
#[ignore = "requires live PostgreSQL via MEMSTATION_TEST_DATABASE_URL"]
async fn postgres_graph_excludes_hidden_endpoints_before_limits() {
    let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
    let store = PostgresStore::connect(&url, 5).await.unwrap();
    run_migrations(store.pool(), &default_migrations_dir())
        .await
        .unwrap();
    check_graph_scope(&store).await;
}
