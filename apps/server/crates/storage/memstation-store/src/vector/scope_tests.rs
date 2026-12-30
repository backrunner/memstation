use super::*;
use crate::{IdentityRepository, PostgresStore};
use memstation_domain::{Agent, Partition};

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/vector_scope.json"
    ))
    .unwrap()
}

#[test]
fn vector_literals_preserve_six_decimal_rounding() {
    let mut values = vec![0.0, -0.0, 0.0000005, -0.9999995, f32::MAX, f32::MIN];
    values.extend((1..=3072).map(|i| (i as f32).cos()));
    let parts: Vec<_> = values.iter().map(|x| format!("{x:.6}")).collect();
    assert_eq!(format_pgvector(&values), format!("[{}]", parts.join(",")));
    assert_eq!(format_pgvector(&[]), "[]");
}

#[tokio::test]
async fn unindexed_dimensions_are_isolated() {
    let data = fixture();
    let store = InMemoryVectorStore::new();
    store
        .upsert_embedding(VectorUpsert {
            user_id: "owner".into(),
            node_id: "first".into(),
            vector: serde_json::from_value(data["request"].clone()).unwrap(),
            ..Default::default()
        })
        .await
        .unwrap();
    let hits = store
        .search_similar(VectorSearchInput {
            user_id: "owner".into(),
            query_vector: serde_json::from_value(data["other_dimension"].clone()).unwrap(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(json!(hits.len()), data["expected"]["different_dimension"]);
}

pub(crate) async fn check_scoped_search(url: &str, pool: &PgPool, user: &str, ws: &str) {
    let data = fixture();
    let private = data["near_private"].as_i64().unwrap() as i32;
    let public = data["far_public"].as_i64().unwrap() as i32;
    let expected = &data["expected"];
    let actors = PostgresStore::new(pool.clone());
    let agent = actors
        .create_agent(
            Agent {
                user_id: user.into(),
                name: "Archive".into(),
                ..Default::default()
            },
            vec!["memory.read".into()],
        )
        .await
        .unwrap()
        .agent;
    let partition = actors
        .create_partition(Partition {
            user_id: user.into(),
            workspace_id: ws.into(),
            agent_id: agent.id,
            audience_actor_ids: vec![agent.actor_id],
            ..Default::default()
        })
        .await
        .unwrap();
    // All close neighbours are private. Use distinct vectors so this tests
    // traversal and filtering independently of duplicate-vector handling.
    sqlx::query(
        "WITH inputs AS (
             SELECT $1 || '-sample-' || i AS id, i FROM generate_series(1, $3 + $4) i
         ), inserted AS (
             INSERT INTO memory_nodes (id, user_id, workspace_id, node_type, entity_id,
                 generation_id, partition_id, embedding_status, embedding_revision)
             SELECT id, $1, $2, 'segment', id, 'sample',
                    CASE WHEN i <= $3 THEN $5 ELSE '' END, 'ready', 1
             FROM inputs RETURNING id
         )
         INSERT INTO memory_embeddings (embedding_id, user_id, workspace_id, node_id,
             node_type, generation_id, embedding_model, content_hash, vector)
         SELECT id, $1, $2, id, 'segment', 'sample', 'test', id,
                ARRAY[1.0, i::real / $3, 0.0]::vector
         FROM inputs JOIN inserted USING (id)",
    )
    .bind(user)
    .bind(ws)
    .bind(private)
    .bind(public)
    .bind(&partition.id)
    .execute(pool)
    .await
    .unwrap();
    // Force the approximate index on this test connection and constrain the
    // iterative scan so that its candidate list alone cannot fill the request.
    let fresh = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('enable_seqscan', 'off', false),
                                  set_config('enable_sort', 'off', false),
                                  set_config('hnsw.max_scan_tuples', '1', false)",
                )
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .unwrap();
    let store = PgVectorStore::new(fresh);
    let request = VectorSearchInput {
        user_id: user.to_owned(),
        workspace_id: ws.to_owned(),
        generation_id: "sample".into(),
        embedding_model: "test".into(),
        allowed_types: vec![MemoryType::Segment],
        top_k: public as usize,
        query_vector: serde_json::from_value(data["request"].clone()).unwrap(),
        ..Default::default()
    };
    let hits = store.search_similar(request.clone()).await.unwrap();
    check_query_conversion(&store, &request, expected).await;
    assert_eq!(json!(hits.len()), expected["all_public"]);
    let id = |n| format!("{user}-sample-{n}");
    assert_eq!(
        json!(
            hits.iter()
                .filter(|x| (1..=private).any(|i| id(i) == x.node_id))
                .count()
        ),
        expected["private_in_public"]
    );
    for (i, hit) in hits.iter().enumerate() {
        assert_eq!(hit.node_id, id(private + i as i32 + 1));
    }
    // The distance of every public row to the orthogonal axis is identical.
    // A post-LIMIT sort cannot recover ties excluded at the cutoff.
    let offsets: Vec<i32> =
        serde_json::from_value(expected["tied_public_offsets"].clone()).unwrap();
    let tied = store
        .search_similar(VectorSearchInput {
            query_vector: serde_json::from_value(data["orthogonal"].clone()).unwrap(),
            top_k: offsets.len(),
            ..request.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        tied.iter().map(|x| x.node_id.clone()).collect::<Vec<_>>(),
        offsets.iter().map(|i| id(private + i)).collect::<Vec<_>>()
    );
    let allowed = store
        .search_similar(VectorSearchInput {
            partition_id: partition.id.clone(),
            ..request.clone()
        })
        .await
        .unwrap();
    assert_eq!(allowed.len(), public as usize);
    assert!(
        allowed
            .iter()
            .all(|x| (1..=private).any(|i| id(i) == x.node_id))
    );
    assert!(
        allowed
            .windows(2)
            .all(|pair| pair[0].score >= pair[1].score)
    );

    // The scope is now larger than the scan policy's bound, but the
    // unembedded documents must never appear in the results.
    sqlx::query(
        "INSERT INTO memory_nodes (id, user_id, workspace_id, node_type, entity_id, generation_id)
         SELECT $1 || '-pending-' || i, $1, $2, 'segment', $1 || '-pending-' || i, 'sample'
         FROM generate_series(1, $3::int) i",
    )
    .bind(user)
    .bind(ws)
    .bind(data["additional_public_nodes"].as_i64().unwrap() as i32)
    .execute(pool)
    .await
    .unwrap();
    let expanded = store.search_similar(request.clone()).await.unwrap();
    assert_eq!(
        expanded.iter().map(|x| &x.node_id).collect::<Vec<_>>(),
        hits.iter().map(|x| &x.node_id).collect::<Vec<_>>()
    );
    check_type_scope(&store, &request, &partition.id, &data).await;
    check_search_planning(&store, &request, expected).await;
    check_metadata_scope(&store, &request, &partition.id, &data).await;
    let edited = id(private + 1);
    sqlx::query("UPDATE memory_nodes SET revision = revision + 1 WHERE id = $1")
        .bind(&edited)
        .execute(pool)
        .await
        .unwrap();
    let hits = store.search_similar(request.clone()).await.unwrap();
    assert_eq!(json!(hits.len()), expected["public_after_edit"]);
    assert_eq!(
        json!(hits.iter().filter(|x| x.node_id == edited).count()),
        expected["obsolete"]
    );
    let different = store
        .search_similar(VectorSearchInput {
            query_vector: serde_json::from_value(data["other_dimension"].clone()).unwrap(),
            ..request
        })
        .await
        .unwrap();
    assert_eq!(json!(different.len()), expected["different_dimension"]);
}

async fn check_type_scope(
    store: &PgVectorStore,
    base: &VectorSearchInput,
    private: &str,
    data: &Value,
) {
    let expected = &data["expected"];
    let count = data["rare_public_nodes"].as_i64().unwrap();
    let mut request = VectorSearchInput {
        top_k: 3,
        allowed_types: vec![MemoryType::Artifact, MemoryType::Event],
        ..base.clone()
    };
    // No rows of either type exist. A later write must invalidate this
    // observation even if the next query runs on the same connection.
    let empty = store.search_similar(request.clone()).await.unwrap();
    assert_eq!(json!(empty.len()), expected["before_rare_type_write"]);
    let mut tx = store.pool().begin().await.unwrap();
    assert_eq!(
        probe_vector_scope(
            &mut tx,
            &PgVectorScope::new(&request, &request.workspace_id)
        )
        .await
        .unwrap(),
        0
    );
    tx.rollback().await.unwrap();
    sqlx::query(
        "WITH inputs AS (
            SELECT $1 || '-rare-' || i AS id, i,
                   CASE WHEN i % 2 = 0 THEN 'event' ELSE 'artifact' END AS kind
            FROM generate_series(0, $4::int) i
         ), inserted AS (
            INSERT INTO memory_nodes (id, user_id, workspace_id, node_type, entity_id,
                generation_id, partition_id, embedding_status, embedding_revision)
            SELECT id, $1, $2, kind, id, 'sample',
                   CASE WHEN i = 0 THEN $3 ELSE '' END, 'ready', 1
            FROM inputs RETURNING id
         )
         INSERT INTO memory_embeddings (embedding_id, user_id, workspace_id, node_id,
             node_type, generation_id, embedding_model, content_hash, vector)
         SELECT id, $1, $2, id, kind, 'sample', 'test', id, '[0,1,0]'::vector
         FROM inputs JOIN inserted USING (id)",
    )
    .bind(&base.user_id)
    .bind(&base.workspace_id)
    .bind(private)
    .bind(count as i32)
    .execute(store.pool())
    .await
    .unwrap();
    for (partition, visible, key) in [
        ("", count, "public_rare_ids"),
        (private, count + 1, "permitted_rare_ids"),
    ] {
        request.partition_id = partition.to_owned();
        let mut tx = store.pool().begin().await.unwrap();
        let size = probe_vector_scope(
            &mut tx,
            &PgVectorScope::new(&request, &request.workspace_id),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(size, visible);
        let hits = store.search_similar(request.clone()).await.unwrap();
        let ids = expected[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| format!("{}-rare-{i}", base.user_id))
            .collect::<Vec<_>>();
        assert_eq!(hits.into_iter().map(|h| h.node_id).collect::<Vec<_>>(), ids);
    }
    request.allowed_types.clear();
    let mut tx = store.pool().begin().await.unwrap();
    let size = probe_vector_scope(
        &mut tx,
        &PgVectorScope::new(&request, &request.workspace_id),
    )
    .await
    .unwrap();
    assert_eq!(json!(size), expected["probe_bound"]);
    tx.rollback().await.unwrap();
    let hits = store.search_similar(request).await.unwrap();
    assert_eq!(hits.len(), 3);
    assert!(hits.iter().all(|h| h.node_type == MemoryType::Segment));
}

// Reuse the same prepared statement across requests. Only the large search
// may opt out of the session's generic plan, and only inside its transaction.
async fn check_search_planning(
    store: &PgVectorStore,
    request: &VectorSearchInput,
    expected: &Value,
) {
    let pool = store.pool();
    let settings = "SELECT current_setting('plan_cache_mode'),
                           current_setting('hnsw.ef_search'),
                           current_setting('hnsw.iterative_scan')";
    let counters = "SELECT coalesce(sum(custom_plans), 0)::bigint,
                           coalesce(sum(generic_plans), 0)::bigint
                    FROM pg_prepared_statements
                    WHERE statement LIKE 'WITH eligible AS NOT MATERIALIZED%nearest AS MATERIALIZED%'";
    sqlx::query("SET plan_cache_mode = force_generic_plan")
        .execute(pool)
        .await
        .unwrap();
    let initial: (String, String, String) = sqlx::query_as(settings).fetch_one(pool).await.unwrap();
    assert_eq!(initial.0, "force_generic_plan");
    let before: (i64, i64) = sqlx::query_as(counters).fetch_one(pool).await.unwrap();
    let runs = expected["custom_searches"].as_i64().unwrap();
    for _ in 0..runs {
        let hits = store.search_similar(request.clone()).await.unwrap();
        assert_eq!(json!(hits.len()), expected["all_public"]);
    }
    let after: (i64, i64) = sqlx::query_as(counters).fetch_one(pool).await.unwrap();
    assert_eq!(
        after,
        (before.0 + runs, before.1),
        "large scope must plan for its parameters"
    );
    for (ty, mode) in [
        (MemoryType::Event, "force_generic_plan"),
        (MemoryType::Segment, "force_custom_plan"),
    ] {
        let query = VectorSearchInput {
            allowed_types: vec![ty],
            ..request.clone()
        };
        let mut tx = pool.begin().await.unwrap();
        probe_vector_scope(&mut tx, &PgVectorScope::new(&query, &query.workspace_id))
            .await
            .unwrap();
        let current: (String, String, String) =
            sqlx::query_as(settings).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(current.0, mode);
        tx.rollback().await.unwrap();
        let restored: (String, String, String) =
            sqlx::query_as(settings).fetch_one(pool).await.unwrap();
        assert_eq!(restored, initial);
    }
    sqlx::query("RESET plan_cache_mode")
        .execute(pool)
        .await
        .unwrap();
}

// Inspect the actual exact-search statement on the fixture's single connection.
// The same text parameter can otherwise be parsed inside a per-node sort key.
async fn check_query_conversion(
    store: &PgVectorStore,
    request: &VectorSearchInput,
    expected: &Value,
) {
    let mut tx = store.pool().begin().await.unwrap();
    sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    // The statement is owned by this connection. PostgreSQL quotes its name
    // as an identifier and each fixture argument as an SQL literal.
    let sql: String = sqlx::query_scalar(
        "SELECT format(
            'EXPLAIN (ANALYZE, FORMAT JSON, TIMING OFF, COSTS OFF)
             EXECUTE %I(%L, %L, %L, %L, %L, %L, %L, %L, %L)',
            name, $1::text, $2::text, $3::text, $4::int, $5::int,
            $6::text, $7::text, $8::text, $9::bigint)
         FROM pg_prepared_statements
         WHERE statement LIKE 'WITH eligible AS NOT MATERIALIZED%'
             AND statement NOT LIKE '%nearest AS MATERIALIZED%'",
    )
    .bind(format_pgvector(&request.query_vector))
    .bind(&request.user_id)
    .bind(&request.workspace_id)
    .bind(request.embedding_version.max(1))
    .bind(request.query_vector.len() as i32)
    .bind(&request.generation_id)
    .bind(&request.embedding_model)
    .bind(request.allowed_types[0].as_str())
    .bind(request.top_k as i64)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let explained: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let root = &explained[0]["Plan"];
    assert_eq!(root["Actual Rows"], expected["all_public"]);
    fn count_conversions(plan: &Value, limit: &Value) -> usize {
        let mut count = 0;
        if plan["Parent Relationship"] == "InitPlan" && plan["Node Type"] == "Result" {
            assert_eq!(plan["Actual Loops"], *limit);
            count += 1;
        }
        if let Some(children) = plan["Plans"].as_array() {
            count += children
                .iter()
                .map(|c| count_conversions(c, limit))
                .sum::<usize>();
        }
        count
    }
    assert_eq!(
        json!(count_conversions(root, &expected["conversion_loops"])),
        expected["conversion_count"],
        "the distance sort must have one independent conversion"
    );
}

// Match the metadata predicates before deciding whether a scope is large.
// Pending nodes and the same labels in another partition must not inflate it.
async fn check_metadata_scope(
    store: &PgVectorStore,
    base: &VectorSearchInput,
    partition: &str,
    data: &Value,
) {
    let start = data["near_private"].as_i64().unwrap();
    let node = |offset: i64| format!("{}-sample-{}", base.user_id, start + offset);
    let ids = (0..=4).map(node).collect::<Vec<_>>();
    sqlx::query(
        "UPDATE memory_embeddings e
         SET category = CASE WHEN ord <= 3 THEN 'Science' ELSE 'Maps' END,
             topics = CASE WHEN ord IN (1,3,4) THEN ARRAY['field']
                           ELSE ARRAY['reference'] END
         FROM unnest($1::text[]) WITH ORDINALITY AS sample(id, ord)
         WHERE e.user_id = $2 AND e.workspace_id = $3 AND e.node_id = sample.id",
    )
    .bind(ids)
    .bind(&base.user_id)
    .bind(&base.workspace_id)
    .execute(store.pool())
    .await
    .unwrap();
    let expected = &data["expected"]["metadata"];
    for (key, categories, topics) in [
        ("category", vec![" SCIENCE ", "science"], vec![]),
        ("topic", vec![], vec![" Field "]),
        ("either", vec![], vec!["field", "Reference"]),
        ("both", vec!["Science"], vec!["Field"]),
        ("permitted", vec!["SCIENCE"], vec!["field"]),
        ("missing", vec!["Music"], vec!["field"]),
        ("version", vec!["Science"], vec![]),
        ("type", vec!["Maps"], vec![]),
    ] {
        let mut request = VectorSearchInput {
            categories: categories.into_iter().map(str::to_owned).collect(),
            topics: topics.into_iter().map(str::to_owned).collect(),
            ..base.clone()
        };
        match key {
            "permitted" => request.partition_id = partition.into(),
            "version" => request.embedding_version = 2,
            "type" => request.allowed_types = vec![MemoryType::Fact],
            _ => {}
        }
        let offsets: Vec<i64> = serde_json::from_value(expected[key].clone()).unwrap();
        let want = offsets.into_iter().map(node).collect::<Vec<_>>();
        let mut tx = store.pool().begin().await.unwrap();
        let count = probe_vector_scope(
            &mut tx,
            &PgVectorScope::new(&request, &request.workspace_id),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(
            count,
            want.len() as i64,
            "metadata scope mismatch for {key}"
        );
        let hits = store.search_similar(request).await.unwrap();
        assert_eq!(
            hits.into_iter().map(|h| h.node_id).collect::<Vec<_>>(),
            want,
            "{key}"
        );
    }
}
