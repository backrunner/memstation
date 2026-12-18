mod common;

use memstation_domain::{
    DomainError, KeyMemory, MEMORY_RELATION_DERIVED_FROM, MemoryDocument, MemoryRelation,
    MemoryType, RelationQuery,
};
use memstation_store::{
    IdentityRepository, InMemoryStore, LinkProjection, MemoryRepository, PostgresStore,
    UserRepository, default_migrations_dir, run_migrations,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Weights {
    visible_weight: f64,
    restricted_weight: f64,
    below_traversal_weight: f64,
}

async fn check_graph_scope(
    store: &(impl MemoryRepository + IdentityRepository + UserRepository),
) -> RelationQuery {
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
    // Incidence is projected with the documents, separate from graph traversal.
    // Neither a hidden neighbor nor a wrong generation can veto a visible link.
    let mut summary = fact("overview", "field", "");
    summary.memory_type = MemoryType::Summary;
    summary.conversation_id = format!("{user}-recap");
    summary.node_id = format!("node:summary:{user}-overview");
    store.store_document(summary.clone()).await.unwrap();
    let projection = LinkProjection {
        workspace_id: &ws,
        memory_type: MemoryType::Summary,
        relation_types: &[MEMORY_RELATION_DERIVED_FROM, "contradicts"],
    };
    let requested = [summary.node_id.clone(), seed.node_id.clone()];
    for (src, dst, kind, count) in [
        (&private.node_id, &summary.node_id, "contradicts", 0),
        (&summary.node_id, &revoked.node_id, "contradicts", 0),
        (&summary.node_id, &other.node_id, "contradicts", 0),
        (&summary.node_id, &public.node_id, "mentions_entity", 0),
        (
            &summary.node_id,
            &seed.node_id,
            MEMORY_RELATION_DERIVED_FROM,
            1,
        ),
        (&public.node_id, &summary.node_id, "contradicts", 2),
        (
            &summary.node_id,
            &shared.node_id,
            MEMORY_RELATION_DERIVED_FROM,
            2,
        ),
    ] {
        store
            .link_documents(MemoryRelation {
                user_id: user.clone(),
                workspace_id: ws.clone(),
                generation_id: "field".into(),
                src_node_id: src.clone(),
                dst_node_id: dst.clone(),
                relation_type: kind.into(),
                weight: weights.below_traversal_weight,
                metadata: [
                    ("confidence".into(), serde_json::json!(0.6)),
                    ("body".into(), serde_json::json!("omit")),
                ]
                .into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let batch = store
            .load_documents(&user, "field", &requested, Some(projection.clone()))
            .await
            .unwrap();
        assert_eq!(batch.documents.len(), 2);
        assert_eq!(batch.links.len(), 1);
        let links = &batch.links[&summary.node_id];
        assert_eq!(links.len(), count, "{src} -> {dst}");
        for edge in links {
            assert_eq!(edge.confidence(), 0.6);
            assert!(!edge.metadata.contains_key("body"));
            assert!(!edge.id.is_empty());
            assert_eq!(edge.weight, weights.below_traversal_weight);
        }
        if count == 1 {
            assert_eq!(links[0].dst_node_id, seed.node_id);
        }
    }
    let outside = store
        .load_documents(
            &user,
            "field",
            &requested,
            Some(LinkProjection {
                workspace_id: "wrong",
                ..projection
            }),
        )
        .await
        .unwrap();
    assert!(outside.documents.is_empty() && outside.links.is_empty());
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
            ..query.clone()
        },
    ] {
        assert!(store.recall_relations(input).await.unwrap().is_empty());
    }
    query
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
    let query = check_graph_scope(&store).await;
    let expected = store.recall_relations(query.clone()).await.unwrap();
    assert_eq!(expected.len(), 1);

    // Hold the only connection in a separate pool. A missed deadline must
    // remain distinguishable from a valid empty or permission-filtered read.
    let limited = PostgresStore::connect(&url, 1).await.unwrap();
    let held = limited.pool().acquire().await.unwrap();
    let result = limited
        .recall_relations(RelationQuery {
            timeout_ms: 10,
            ..query.clone()
        })
        .await;
    assert_eq!(result.unwrap_err(), DomainError::RelationTimeout);
    drop(held);
    let recovered = limited.recall_relations(query).await.unwrap();
    assert_eq!(recovered, expected);
}
