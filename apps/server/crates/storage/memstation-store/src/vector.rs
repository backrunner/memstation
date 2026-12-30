use std::{fmt::Write as _, sync::Arc, time::Duration};

use async_trait::async_trait;
use dashmap::DashMap;
use memstation_domain::{
    DomainError, DomainResult, MemoryType, normalize_category_filter, normalize_topics,
    personal_workspace_id,
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::models::{VectorSearchInput, VectorSearchResult, VectorUpsert};
use crate::traits::VectorStore;

/// Format a dense float32 vector into pgvector literal syntax `[v0,v1,...]`.
pub fn format_pgvector(vector: &[f32]) -> String {
    let mut out = String::with_capacity(vector.len() * 10 + 2);
    out.push('[');
    for (idx, v) in vector.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        write!(out, "{v:.6}").expect("writing to a String cannot fail");
    }
    out.push(']');
    out
}

/// Exact cosine similarity in `[-1.0, 1.0]`. Returns `0.0` on empty, mismatched, or zero-norm vectors.
pub fn cosine_similarity(left: &[f32], right: &[f32]) -> f64 {
    if left.is_empty() || left.len() != right.len() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut norm_l = 0.0_f64;
    let mut norm_r = 0.0_f64;
    for (a, b) in left.iter().zip(right.iter()) {
        let a = f64::from(*a);
        let b = f64::from(*b);
        dot += a * b;
        norm_l += a * a;
        norm_r += b * b;
    }
    let denom = norm_l.sqrt() * norm_r.sqrt();
    if denom <= 0.0 || !denom.is_finite() {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

fn validate_vector(vec: &[f32]) -> DomainResult<()> {
    if vec.is_empty() {
        return Err(DomainError::Validation(
            "embedding vector cannot be empty".into(),
        ));
    }
    if vec.iter().any(|v| !v.is_finite()) {
        return Err(DomainError::Validation(
            "embedding vector contains non-finite values".into(),
        ));
    }
    Ok(())
}

fn effective_workspace(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id)
    } else {
        String::new()
    }
}

fn matches_generation(requested: &str, actual: &str, node_type: &MemoryType) -> bool {
    let req = requested.trim();
    let act = actual.trim();
    if req.is_empty() || req == act {
        return true;
    }
    act.is_empty() && *node_type == MemoryType::KeyMemory
}

fn ann_vector_sql(dim: usize) -> (&'static str, &'static str, bool) {
    match dim {
        3 => ("e.vector::vector(3)", "::vector(3)", true),
        768 => ("e.vector::vector(768)", "::vector(768)", true),
        1024 => ("e.vector::vector(1024)", "::vector(1024)", true),
        1536 => ("e.vector::vector(1536)", "::vector(1536)", true),
        2048 => ("e.vector::halfvec(2048)", "::halfvec(2048)", true),
        2560 => ("e.vector::halfvec(2560)", "::halfvec(2560)", true),
        3072 => ("e.vector::halfvec(3072)", "::halfvec(3072)", true),
        _ => ("e.vector", "::vector", false),
    }
}

/// Public SQL expression helper so diagnostics (`EXPLAIN ANALYZE` in load tests) use the exact
/// same cast expression as [`PgVectorStore::search_similar`].
pub fn pgvector_ann_cast(dim: usize) -> (&'static str, &'static str, bool) {
    ann_vector_sql(dim)
}

fn normalized_categories(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for c in raw {
        let n = normalize_category_filter(c);
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

fn normalized_topics_filter(raw: &[String]) -> Vec<String> {
    normalize_topics(raw.iter())
}

fn vector_item_key(user_id: &str, workspace_id: &str, node_id: &str, version: i32) -> String {
    format!("{user_id}:{workspace_id}:{node_id}:{version}")
}

fn deterministic_point_uuid(key: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()).to_string()
}

// ============================================================================
// PgVectorStore
// ============================================================================

/// Production PostgreSQL `pgvector` store operating over `memory_embeddings`.
#[derive(Debug, Clone)]
pub struct PgVectorStore {
    pool: PgPool,
}

impl PgVectorStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn search_indexed(
        &self,
        query: &mut QueryBuilder<Postgres>,
        scope: &PgVectorScope<'_>,
        limit: i64,
    ) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let count = probe_vector_scope(&mut tx, scope).await?;
        let hits = if count == 0 {
            Vec::new()
        } else {
            finish_vector_search(query, limit, count > MAX_EF_SEARCH);
            query.build().fetch_all(&mut *tx).await?
        };
        tx.commit().await?;
        Ok(hits)
    }
}

const MAX_EF_SEARCH: i64 = 1000;

fn filter_vector_types(
    query: &mut QueryBuilder<Postgres>,
    column: &'static str,
    types: &[MemoryType],
) {
    if types.is_empty() {
        return;
    }
    query.push(" AND ").push(column).push(" IN (");
    let mut list = query.separated(", ");
    for ty in types {
        list.push_bind(ty.as_str());
    }
    list.push_unseparated(")");
}

// Normalize the embedding metadata once for the bounded probe and the
// actual distance query. Both apply OR within a field and AND across fields.
struct PgVectorScope<'a> {
    input: &'a VectorSearchInput,
    workspace: &'a str,
    categories: Vec<String>,
    topics: Vec<String>,
}

impl<'a> PgVectorScope<'a> {
    fn new(input: &'a VectorSearchInput, workspace: &'a str) -> Self {
        Self {
            input,
            workspace,
            categories: normalized_categories(&input.categories),
            topics: normalized_topics_filter(&input.topics),
        }
    }

    fn filter_metadata(&self, query: &mut QueryBuilder<Postgres>) {
        if !self.categories.is_empty() {
            // The nonempty predicate is also required by the partial index.
            query.push(" AND e.category <> '' AND LOWER(e.category) = ANY(");
            query.push_bind(self.categories.clone()).push(")");
        }
        if !self.topics.is_empty() {
            query
                .push(" AND e.topics && ")
                .push_bind(self.topics.clone());
        }
    }
}

/// In the same round trip as transaction-local HNSW settings, probe the
/// required node side of the join. Only a zero count is conclusive in this
/// snapshot. Every positive result still requires live eligibility checks.
///
/// A generic plan does not know the dimension required by the partial HNSW
/// index, or how many rows the requested workspace and filters can match.
/// Ask PostgreSQL to plan large searches with their actual parameters. The
/// setting expires with this transaction, including on cancellation.
async fn probe_vector_scope(
    conn: &mut sqlx::PgConnection,
    scope: &PgVectorScope<'_>,
) -> Result<i64, sqlx::Error> {
    let input = scope.input;
    let mut query = QueryBuilder::new("SELECT count(*), set_config('hnsw.ef_search', ");
    // Once the scope exceeds the exact scan, use the full available
    // candidate width. A full K after filtering does not imply good recall.
    query.push_bind(MAX_EF_SEARCH.to_string());
    query.push(
        ", true), set_config('hnsw.iterative_scan', 'strict_order', true),
         CASE WHEN count(*) > ",
    );
    query.push_bind(MAX_EF_SEARCH);
    query.push(
        " THEN set_config('plan_cache_mode', 'force_custom_plan', true) END
         FROM (SELECT 1 FROM memory_nodes n WHERE n.user_id = ",
    );
    query.push_bind(&input.user_id);
    query
        .push(" AND n.workspace_id = ")
        .push_bind(scope.workspace);
    query.push(" AND (partition_id = ''");
    if !input.partition_id.trim().is_empty() {
        query
            .push(" OR partition_id = ")
            .push_bind(&input.partition_id);
    }
    query.push(") AND access_status IN ('active', 'current')");
    filter_vector_types(&mut query, "n.node_type", &input.allowed_types);
    if !scope.categories.is_empty() || !scope.topics.is_empty() {
        // A broad node type can have very few matching embeddings. Counting
        // those rows avoids an approximate scan for a narrow filtered search.
        query.push(
            " AND EXISTS (SELECT 1 FROM memory_embeddings e
                WHERE e.user_id = n.user_id AND e.workspace_id = n.workspace_id
                  AND e.node_id = n.id AND e.node_type = n.node_type
                  AND e.embedding_version = ",
        );
        query.push_bind(input.embedding_version.max(1));
        scope.filter_metadata(&mut query);
        query.push(")");
    }
    query.push(" LIMIT ").push_bind(MAX_EF_SEARCH + 1);
    query.push(") AS visible");
    query.build_query_scalar().fetch_one(conn).await
}

/// The approximate scan may stop before finding K *visible* rows. Use the
/// same statement snapshot and exactly the same eligibility predicate for
/// both branches. Adding zero prevents the exact sort from using HNSW.
/// Select the exact sort key once, then score the limited rows from it.
/// Otherwise the projection and sort can both fetch the stored vector,
/// convert the query and calculate the same distance.
fn finish_vector_search(qb: &mut QueryBuilder<Postgres>, limit: i64, use_ann: bool) {
    if use_ann {
        qb.push(
            "), nearest AS MATERIALIZED (
                     SELECT * FROM eligible ORDER BY distance LIMIT ",
        );
        qb.push_bind(limit);
        qb.push("), filled AS (SELECT count(*) = ");
        qb.push_bind(limit);
        qb.push(
            " AS enough FROM nearest)
                 SELECT node_id, node_type, 1.0 - distance AS score FROM (
                     SELECT * FROM nearest WHERE (SELECT enough FROM filled)
                     UNION ALL
                     (SELECT node_id, node_type, distance + 0 AS exact_distance
                      FROM eligible WHERE NOT (SELECT enough FROM filled)
                      ORDER BY exact_distance, node_id LIMIT ",
        );
        qb.push_bind(limit);
        qb.push(")) hits ORDER BY distance, node_id");
    } else {
        qb.push(
            ") SELECT node_id, node_type, 1.0 - exact_distance AS score FROM (
                     SELECT node_id, node_type, distance + 0 AS exact_distance
                     FROM eligible ORDER BY exact_distance, node_id LIMIT ",
        );
        qb.push_bind(limit);
        qb.push(") hits ORDER BY exact_distance, node_id");
    }
}

#[async_trait]
impl VectorStore for PgVectorStore {
    async fn upsert_embedding(&self, input: VectorUpsert) -> DomainResult<()> {
        if input.user_id.trim().is_empty() || input.node_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "user_id and node_id are required for vector upsert".into(),
            ));
        }
        validate_vector(&input.vector)?;
        let workspace_id = effective_workspace(&input.user_id, &input.workspace_id);
        let version = input.embedding_version.max(1);
        let embedding_id = if input.embedding_id.trim().is_empty() {
            format!(
                "emb:{}:{}:{}:{}",
                input.user_id, workspace_id, input.node_id, version
            )
        } else {
            input.embedding_id.clone()
        };
        let literal = format_pgvector(&input.vector);
        let category = normalize_category_filter(&input.category);
        let topics = normalize_topics(input.topics.iter());

        // Lock and recheck the live revision as part of this write. A source edit,
        // deletion or generation change can race the embedding provider.
        let written = sqlx::query(
            r#"
            WITH live AS (
                UPDATE memory_nodes
                SET embedding_status = 'ready', embedding_revision = revision, updated_at = NOW()
                WHERE user_id = $2 AND workspace_id = $3 AND id = $4 AND node_type = $5
                  AND (generation_id = $6 OR (generation_id = '' AND node_type = 'key_memory'))
                  AND partition_id = $13 AND revision = $14
                  AND access_status IN ('active', 'current')
                RETURNING id
            )
            INSERT INTO memory_embeddings (
                embedding_id, user_id, workspace_id, node_id, node_type,
                generation_id, embedding_version, embedding_model, content_hash,
                category, topics, vector, created_at, updated_at
            )
            SELECT $1, $2, $3, id, $5, $6, $7, $8, $9, $10, $11, $12::vector, NOW(), NOW()
              FROM live
            ON CONFLICT (user_id, node_id, embedding_version) DO UPDATE SET
                workspace_id = EXCLUDED.workspace_id,
                node_type = EXCLUDED.node_type,
                generation_id = EXCLUDED.generation_id,
                embedding_model = EXCLUDED.embedding_model,
                content_hash = EXCLUDED.content_hash,
                category = EXCLUDED.category,
                topics = EXCLUDED.topics,
                vector = EXCLUDED.vector,
                updated_at = NOW()
            "#,
        )
        .bind(&embedding_id)
        .bind(&input.user_id)
        .bind(&workspace_id)
        .bind(&input.node_id)
        .bind(input.node_type.as_str())
        .bind(&input.generation_id)
        .bind(version)
        .bind(&input.embedding_model)
        .bind(&input.content_hash)
        .bind(&category)
        .bind(&topics)
        .bind(&literal)
        .bind(&input.partition_id)
        .bind(input.node_revision)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(format!("pgvector upsert_embedding: {e}")))?;

        if written.rows_affected() != 1 {
            return Err(DomainError::MemoryTaskObsolete);
        }

        Ok(())
    }

    async fn delete_embedding(
        &self,
        user_id: &str,
        workspace_id: &str,
        node_id: &str,
    ) -> DomainResult<()> {
        let workspace = effective_workspace(user_id, workspace_id);
        sqlx::query(
            "DELETE FROM memory_embeddings WHERE user_id = $1 AND workspace_id = $2 AND node_id = $3",
        )
        .bind(user_id)
        .bind(&workspace)
        .bind(node_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(format!("pgvector delete_embedding: {e}")))?;
        Ok(())
    }

    async fn delete_by_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<u64> {
        let workspace = effective_workspace(user_id, workspace_id);
        let result = sqlx::query(
            "DELETE FROM memory_embeddings WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3",
        )
        .bind(user_id)
        .bind(&workspace)
        .bind(generation_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(format!("pgvector delete_by_generation: {e}")))?;
        Ok(result.rows_affected())
    }

    async fn search_similar(
        &self,
        input: VectorSearchInput,
    ) -> DomainResult<Vec<VectorSearchResult>> {
        validate_vector(&input.query_vector)?;
        let top_k = input.top_k.max(1);
        let version = input.embedding_version.max(1);
        let workspace = effective_workspace(&input.user_id, &input.workspace_id);
        let literal = format_pgvector(&input.query_vector);
        let dim = input.query_vector.len();

        let (vec_col, cast_expr, has_ann_index) = ann_vector_sql(dim);
        let scope = PgVectorScope::new(&input, &workspace);

        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("WITH eligible AS NOT MATERIALIZED (SELECT e.node_id, e.node_type, ");
        qb.push(vec_col);
        // An uncorrelated scalar subquery lets PostgreSQL parse the text
        // parameter outside the row loop, even with a generic plan. Keep
        // the indexed expression and the original distance precision.
        qb.push(" <=> (SELECT ");
        qb.push_bind(literal);
        qb.push(cast_expr);
        qb.push(") AS distance FROM memory_embeddings e ");
        qb.push(
            "JOIN memory_nodes n ON n.id = e.node_id AND n.user_id = e.user_id \
             AND n.workspace_id = e.workspace_id AND n.embedding_status = 'ready' \
             AND n.embedding_revision = n.revision AND n.node_type = e.node_type \
             AND (n.generation_id = e.generation_id OR (n.generation_id = '' AND n.node_type = 'key_memory')) \
             AND n.access_status IN ('active', 'current') ",
        );
        qb.push("WHERE e.user_id = ");
        qb.push_bind(input.user_id.clone());
        qb.push(" AND e.workspace_id = ");
        qb.push_bind(workspace.clone());
        qb.push(" AND e.embedding_version = ");
        qb.push_bind(version);

        qb.push(" AND vector_dims(e.vector) = ");
        qb.push_bind(dim as i32);

        if !input.partition_id.trim().is_empty() {
            qb.push(" AND (n.partition_id = ");
            qb.push_bind(input.partition_id.clone());
            qb.push(" OR n.partition_id = '')");
        } else {
            qb.push(" AND n.partition_id = ''");
        }

        if !input.generation_id.trim().is_empty() {
            qb.push(" AND (e.generation_id = ");
            qb.push_bind(input.generation_id.clone());
            qb.push(" OR (e.generation_id = '' AND e.node_type = 'key_memory'))");
        }

        if !input.embedding_model.trim().is_empty() {
            qb.push(" AND e.embedding_model = ");
            qb.push_bind(input.embedding_model.clone());
        }

        filter_vector_types(&mut qb, "e.node_type", &input.allowed_types);

        scope.filter_metadata(&mut qb);

        let limit = i64::try_from(top_k)
            .map_err(|_| DomainError::Validation("vector result limit is too large".into()))?;
        let rows = if has_ann_index {
            self.search_indexed(&mut qb, &scope, limit).await
        } else {
            finish_vector_search(&mut qb, limit, false);
            qb.build().fetch_all(&self.pool).await
        }
        .map_err(|e| DomainError::Internal(format!("pgvector search_similar: {e}")))?;

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            let node_id: String = row
                .try_get("node_id")
                .map_err(|e| DomainError::Internal(format!("decode node_id: {e}")))?;
            let node_type_raw: String = row
                .try_get("node_type")
                .map_err(|e| DomainError::Internal(format!("decode node_type: {e}")))?;
            let score: f64 = row
                .try_get("score")
                .map_err(|e| DomainError::Internal(format!("decode score: {e}")))?;
            let node_type = MemoryType::parse(&node_type_raw).unwrap_or(MemoryType::Fact);
            results.push(VectorSearchResult {
                node_id,
                node_type,
                user_id: input.user_id.clone(),
                workspace_id: workspace.clone(),
                score,
            });
        }

        Ok(results)
    }

    async fn health(&self) -> DomainResult<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Unavailable(format!("pgvector health check failed: {e}")))?;
        Ok(())
    }
}

// ============================================================================
// QdrantVectorStore
// ============================================================================

fn vector_http_client() -> DomainResult<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| DomainError::Unavailable(format!("initialize vector client: {err}")))
}

/// Qdrant HTTP JSON vector store client.
#[derive(Debug, Clone)]
pub struct QdrantVectorStore {
    client: Client,
    base_url: String,
    collection: String,
    api_key: Option<String>,
}

impl QdrantVectorStore {
    pub fn new(
        base_url: impl Into<String>,
        collection: impl Into<String>,
        api_key: Option<String>,
    ) -> DomainResult<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(DomainError::Validation(
                "qdrant base_url is required".into(),
            ));
        }
        let collection = collection.into();
        let collection = if collection.trim().is_empty() {
            "memstation_memories".to_string()
        } else {
            collection.trim().to_string()
        };
        Ok(Self {
            client: vector_http_client()?,
            base_url,
            collection,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
        })
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(key) = &self.api_key {
            req.header("api-key", key)
        } else {
            req
        }
    }

    fn point_json(input: &VectorUpsert) -> Value {
        let workspace_id = effective_workspace(&input.user_id, &input.workspace_id);
        let version = input.embedding_version.max(1);
        let key = vector_item_key(&input.user_id, &workspace_id, &input.node_id, version);
        let id = deterministic_point_uuid(&key);
        let category = normalize_category_filter(&input.category);
        let topics = normalize_topics(input.topics.iter());
        json!({
            "id": id,
            "vector": input.vector,
            "payload": {
                "user_id": input.user_id,
                "workspace_id": workspace_id,
                "partition_id": input.partition_id,
                "generation_id": input.generation_id,
                "node_id": input.node_id,
                "node_type": input.node_type.as_str(),
                "category": category,
                "topics": topics,
                "embedding_version": version,
                "embedding_model": input.embedding_model,
                "content_hash": input.content_hash,
            }
        })
    }
}

#[derive(Debug, Deserialize)]
struct QdrantSearchResponse {
    #[serde(default)]
    result: Vec<QdrantScoredPoint>,
}

#[derive(Debug, Deserialize)]
struct QdrantScoredPoint {
    score: f64,
    #[serde(default)]
    payload: Value,
}

#[async_trait]
impl VectorStore for QdrantVectorStore {
    async fn upsert_embedding(&self, input: VectorUpsert) -> DomainResult<()> {
        self.upsert_embeddings_batch(vec![input]).await
    }

    async fn upsert_embeddings_batch(&self, inputs: Vec<VectorUpsert>) -> DomainResult<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        for item in &inputs {
            validate_vector(&item.vector)?;
        }
        let points: Vec<Value> = inputs.iter().map(Self::point_json).collect();
        let url = format!(
            "{}/collections/{}/points?wait=true",
            self.base_url, self.collection
        );
        let resp = self
            .apply_auth(self.client.put(&url).json(&json!({ "points": points })))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("qdrant upsert request failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(DomainError::Internal(format!(
                "qdrant upsert failed ({status}): {body}"
            )));
        }
        Ok(())
    }

    async fn delete_embedding(
        &self,
        user_id: &str,
        workspace_id: &str,
        node_id: &str,
    ) -> DomainResult<()> {
        let workspace = effective_workspace(user_id, workspace_id);
        let url = format!(
            "{}/collections/{}/points/delete?wait=true",
            self.base_url, self.collection
        );
        let body = json!({
            "filter": {
                "must": [
                    { "key": "user_id", "match": { "value": user_id } },
                    { "key": "workspace_id", "match": { "value": workspace } },
                    { "key": "node_id", "match": { "value": node_id } },
                ]
            }
        });
        let resp = self
            .apply_auth(self.client.post(&url).json(&body))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("qdrant delete request failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(DomainError::Unavailable(format!(
                "qdrant delete failed ({status})"
            )));
        }
        Ok(())
    }

    async fn delete_by_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<u64> {
        let workspace = effective_workspace(user_id, workspace_id);
        let url = format!(
            "{}/collections/{}/points/delete?wait=true",
            self.base_url, self.collection
        );
        let body = json!({
            "filter": {
                "must": [
                    { "key": "user_id", "match": { "value": user_id } },
                    { "key": "workspace_id", "match": { "value": workspace } },
                    { "key": "generation_id", "match": { "value": generation_id } },
                ]
            }
        });
        let resp = self
            .apply_auth(self.client.post(&url).json(&body))
            .send()
            .await
            .map_err(|e| {
                DomainError::Unavailable(format!("qdrant delete_by_generation failed: {e}"))
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(DomainError::Unavailable(format!(
                "qdrant delete_by_generation failed ({status})"
            )));
        }
        Ok(0)
    }

    async fn search_similar(
        &self,
        input: VectorSearchInput,
    ) -> DomainResult<Vec<VectorSearchResult>> {
        validate_vector(&input.query_vector)?;
        let workspace = effective_workspace(&input.user_id, &input.workspace_id);
        let version = input.embedding_version.max(1);
        let top_k = input.top_k.max(1);

        let mut must = vec![
            json!({ "key": "user_id", "match": { "value": input.user_id } }),
            json!({ "key": "workspace_id", "match": { "value": workspace } }),
            json!({ "key": "embedding_version", "match": { "value": version } }),
        ];

        if !input.generation_id.trim().is_empty() {
            must.push(json!({
                "should": [
                    { "key": "generation_id", "match": { "value": input.generation_id } },
                    {
                        "must": [
                            { "key": "generation_id", "match": { "value": "" } },
                            { "key": "node_type", "match": { "value": "key_memory" } },
                        ]
                    }
                ]
            }));
        }

        if !input.embedding_model.trim().is_empty() {
            must.push(
                json!({ "key": "embedding_model", "match": { "value": input.embedding_model } }),
            );
        }

        if !input.allowed_types.is_empty() {
            let vals: Vec<&str> = input.allowed_types.iter().map(MemoryType::as_str).collect();
            must.push(json!({ "key": "node_type", "match": { "any": vals } }));
        }
        let categories = normalized_categories(&input.categories);
        if !categories.is_empty() {
            must.push(json!({ "key": "category", "match": { "any": categories } }));
        }
        let topics = normalized_topics_filter(&input.topics);
        if !topics.is_empty() {
            must.push(json!({ "key": "topics", "match": { "any": topics } }));
        }

        let url = format!(
            "{}/collections/{}/points/search",
            self.base_url, self.collection
        );
        let body = json!({
            "vector": input.query_vector,
            "limit": top_k,
            "with_payload": true,
            "filter": { "must": must },
        });

        let resp = self
            .apply_auth(self.client.post(&url).json(&body))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("qdrant search request failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(DomainError::Unavailable(format!(
                "qdrant search failed ({status})"
            )));
        }

        let parsed: QdrantSearchResponse = resp
            .json()
            .await
            .map_err(|e| DomainError::Internal(format!("decode qdrant response: {e}")))?;

        let mut out = Vec::with_capacity(parsed.result.len());
        for pt in parsed.result {
            let node_id = pt
                .payload
                .get("node_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if node_id.is_empty() {
                continue;
            }
            let node_type = pt
                .payload
                .get("node_type")
                .and_then(Value::as_str)
                .and_then(MemoryType::parse)
                .unwrap_or(MemoryType::Fact);
            out.push(VectorSearchResult {
                node_id,
                node_type,
                user_id: input.user_id.clone(),
                workspace_id: workspace.clone(),
                score: pt.score,
            });
        }
        Ok(out)
    }

    async fn health(&self) -> DomainResult<()> {
        let url = format!("{}/healthz", self.base_url);
        let resp = self
            .apply_auth(self.client.get(&url))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("qdrant health check failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(DomainError::Unavailable(format!(
                "qdrant health check returned {}",
                resp.status()
            )));
        }
        Ok(())
    }
}

// ============================================================================
// MilvusVectorStore
// ============================================================================

/// Milvus v2 REST API HTTP JSON vector store client.
#[derive(Debug, Clone)]
pub struct MilvusVectorStore {
    client: Client,
    base_url: String,
    collection: String,
    token: Option<String>,
}

impl MilvusVectorStore {
    pub fn new(
        base_url: impl Into<String>,
        collection: impl Into<String>,
        token: Option<String>,
    ) -> DomainResult<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return Err(DomainError::Validation(
                "milvus base_url is required".into(),
            ));
        }
        let collection = collection.into();
        let collection = if collection.trim().is_empty() {
            "memstation_memories".to_string()
        } else {
            collection.trim().to_string()
        };
        Ok(Self {
            client: vector_http_client()?,
            base_url,
            collection,
            token: token.filter(|t| !t.trim().is_empty()),
        })
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(tok) = &self.token {
            req.bearer_auth(tok)
        } else {
            req
        }
    }

    fn escape_expr_str(value: &str) -> String {
        value.replace('\\', "\\\\").replace('"', "\\\"")
    }
}

#[derive(Debug, Deserialize)]
struct MilvusResponse {
    code: i32,
    #[serde(default)]
    data: Value,
}

// Milvus can report a rejected operation in a successful HTTP response.
async fn milvus_data(response: reqwest::Response, operation: &str) -> DomainResult<Value> {
    if !response.status().is_success() {
        return Err(DomainError::Unavailable(format!(
            "milvus {operation} returned {}",
            response.status()
        )));
    }
    let reply: MilvusResponse = response
        .json()
        .await
        .map_err(|e| DomainError::Unavailable(format!("decode milvus {operation}: {e}")))?;
    if reply.code != 0 {
        return Err(DomainError::Unavailable(format!(
            "milvus {operation} failed with code {}",
            reply.code
        )));
    }
    Ok(reply.data)
}

#[derive(Debug, Deserialize)]
struct MilvusHit {
    #[serde(default)]
    distance: f64,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    node_type: String,
}

#[async_trait]
impl VectorStore for MilvusVectorStore {
    async fn upsert_embedding(&self, input: VectorUpsert) -> DomainResult<()> {
        self.upsert_embeddings_batch(vec![input]).await
    }

    async fn upsert_embeddings_batch(&self, inputs: Vec<VectorUpsert>) -> DomainResult<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let mut entities = Vec::with_capacity(inputs.len());
        for item in inputs {
            validate_vector(&item.vector)?;
            let workspace_id = effective_workspace(&item.user_id, &item.workspace_id);
            let version = item.embedding_version.max(1);
            let id = if item.embedding_id.trim().is_empty() {
                vector_item_key(&item.user_id, &workspace_id, &item.node_id, version)
            } else {
                item.embedding_id
            };
            let category = normalize_category_filter(&item.category);
            let topics = normalize_topics(item.topics.iter());
            entities.push(json!({
                "embedding_id": id,
                "user_id": item.user_id,
                "workspace_id": workspace_id,
                "partition_id": item.partition_id,
                "generation_id": item.generation_id,
                "node_id": item.node_id,
                "node_type": item.node_type.as_str(),
                "category": category,
                "topics": topics,
                "embedding_version": version,
                "embedding_model": item.embedding_model,
                "content_hash": item.content_hash,
                "vector": item.vector,
            }));
        }

        let url = format!("{}/v2/vectordb/entities/upsert", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url).json(&json!({
                "collectionName": self.collection,
                "data": entities,
            })))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("milvus upsert request failed: {e}")))?;

        milvus_data(resp, "upsert").await?;
        Ok(())
    }

    async fn delete_embedding(
        &self,
        user_id: &str,
        workspace_id: &str,
        node_id: &str,
    ) -> DomainResult<()> {
        let workspace = effective_workspace(user_id, workspace_id);
        let filter = format!(
            "user_id == \"{}\" && workspace_id == \"{}\" && node_id == \"{}\"",
            Self::escape_expr_str(user_id),
            Self::escape_expr_str(&workspace),
            Self::escape_expr_str(node_id),
        );
        let url = format!("{}/v2/vectordb/entities/delete", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url).json(&json!({
                "collectionName": self.collection,
                "filter": filter,
            })))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("milvus delete request failed: {e}")))?;
        milvus_data(resp, "delete").await?;
        Ok(())
    }

    async fn delete_by_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<u64> {
        let workspace = effective_workspace(user_id, workspace_id);
        let filter = format!(
            "user_id == \"{}\" && workspace_id == \"{}\" && generation_id == \"{}\"",
            Self::escape_expr_str(user_id),
            Self::escape_expr_str(&workspace),
            Self::escape_expr_str(generation_id),
        );
        let url = format!("{}/v2/vectordb/entities/delete", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url).json(&json!({
                "collectionName": self.collection,
                "filter": filter,
            })))
            .send()
            .await
            .map_err(|e| {
                DomainError::Unavailable(format!("milvus delete_by_generation failed: {e}"))
            })?;
        milvus_data(resp, "delete_by_generation").await?;
        Ok(0)
    }

    async fn search_similar(
        &self,
        input: VectorSearchInput,
    ) -> DomainResult<Vec<VectorSearchResult>> {
        validate_vector(&input.query_vector)?;
        let workspace = effective_workspace(&input.user_id, &input.workspace_id);
        let version = input.embedding_version.max(1);
        let top_k = input.top_k.max(1);

        let mut filters = vec![
            format!("user_id == \"{}\"", Self::escape_expr_str(&input.user_id)),
            format!("workspace_id == \"{}\"", Self::escape_expr_str(&workspace)),
            format!("embedding_version == {version}"),
        ];
        if !input.generation_id.trim().is_empty() {
            filters.push(format!(
                "(generation_id == \"{}\" || (generation_id == \"\" && node_type == \"key_memory\"))",
                Self::escape_expr_str(&input.generation_id)
            ));
        }
        if !input.embedding_model.trim().is_empty() {
            filters.push(format!(
                "embedding_model == \"{}\"",
                Self::escape_expr_str(&input.embedding_model)
            ));
        }
        if !input.allowed_types.is_empty() {
            let list: Vec<String> = input
                .allowed_types
                .iter()
                .map(|t| format!("\"{}\"", Self::escape_expr_str(t.as_str())))
                .collect();
            filters.push(format!("node_type in [{}]", list.join(", ")));
        }
        let categories = normalized_categories(&input.categories);
        if !categories.is_empty() {
            let list: Vec<String> = categories
                .iter()
                .map(|c| format!("\"{}\"", Self::escape_expr_str(c)))
                .collect();
            filters.push(format!("category in [{}]", list.join(", ")));
        }
        let topics = normalized_topics_filter(&input.topics);
        if !topics.is_empty() {
            let list: Vec<String> = topics
                .iter()
                .map(|t| format!("\"{}\"", Self::escape_expr_str(t)))
                .collect();
            filters.push(format!("array_contains_any(topics, [{}])", list.join(", ")));
        }

        let url = format!("{}/v2/vectordb/entities/search", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url).json(&json!({
                "collectionName": self.collection,
                "annsField": "vector",
                "data": [input.query_vector],
                "limit": top_k,
                "filter": filters.join(" && "),
                "outputFields": ["node_id", "node_type"],
            })))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("milvus search request failed: {e}")))?;

        let data = milvus_data(resp, "search").await?;
        let hits: Vec<MilvusHit> = serde_json::from_value(data)
            .map_err(|e| DomainError::Unavailable(format!("decode milvus hits: {e}")))?;
        Ok(hits
            .into_iter()
            .filter(|h| !h.node_id.is_empty())
            .map(|h| VectorSearchResult {
                node_id: h.node_id,
                node_type: MemoryType::parse(&h.node_type).unwrap_or(MemoryType::Fact),
                user_id: input.user_id.clone(),
                workspace_id: workspace.clone(),
                score: h.distance,
            })
            .collect())
    }

    async fn health(&self) -> DomainResult<()> {
        let url = format!("{}/v2/vectordb/collections/list", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url).json(&json!({})))
            .send()
            .await
            .map_err(|e| DomainError::Unavailable(format!("milvus health check failed: {e}")))?;
        milvus_data(resp, "health").await?;
        Ok(())
    }
}

// ============================================================================
// InMemoryVectorStore
// ============================================================================

/// Zero-dependency thread-safe vector store computing exact cosine similarity over `DashMap`.
#[derive(Debug, Default, Clone)]
pub struct InMemoryVectorStore {
    items: Arc<DashMap<String, VectorUpsert>>,
}

impl InMemoryVectorStore {
    pub fn new() -> Self {
        Self {
            items: Arc::new(DashMap::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    async fn upsert_embedding(&self, mut input: VectorUpsert) -> DomainResult<()> {
        if input.user_id.trim().is_empty() || input.node_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "user_id and node_id are required for vector upsert".into(),
            ));
        }
        validate_vector(&input.vector)?;
        input.workspace_id = effective_workspace(&input.user_id, &input.workspace_id);
        input.embedding_version = input.embedding_version.max(1);
        input.category = normalize_category_filter(&input.category);
        input.topics = normalize_topics(input.topics.iter());
        let key = vector_item_key(
            &input.user_id,
            &input.workspace_id,
            &input.node_id,
            input.embedding_version,
        );
        if input.embedding_id.is_empty() {
            input.embedding_id = format!("emb:{key}");
        }
        match self.items.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                let prior = entry.get();
                if prior.node_revision > input.node_revision
                    || prior.node_type != input.node_type
                    || prior.partition_id != input.partition_id
                {
                    return Err(DomainError::MemoryTaskObsolete);
                }
                entry.insert(input);
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(input);
            }
        }
        Ok(())
    }

    async fn delete_embedding(
        &self,
        user_id: &str,
        workspace_id: &str,
        node_id: &str,
    ) -> DomainResult<()> {
        let workspace = effective_workspace(user_id, workspace_id);
        self.items.retain(|_, v| {
            !(v.user_id == user_id && v.workspace_id == workspace && v.node_id == node_id)
        });
        Ok(())
    }

    async fn delete_by_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<u64> {
        let workspace = effective_workspace(user_id, workspace_id);
        let before = self.items.len();
        self.items.retain(|_, v| {
            !(v.user_id == user_id
                && v.workspace_id == workspace
                && v.generation_id == generation_id)
        });
        let after = self.items.len();
        Ok((before.saturating_sub(after)) as u64)
    }

    async fn search_similar(
        &self,
        input: VectorSearchInput,
    ) -> DomainResult<Vec<VectorSearchResult>> {
        validate_vector(&input.query_vector)?;
        let workspace = effective_workspace(&input.user_id, &input.workspace_id);
        let version = input.embedding_version.max(1);
        let top_k = input.top_k.max(1);

        let categories = normalized_categories(&input.categories);
        let topics = normalized_topics_filter(&input.topics);

        let mut results: Vec<VectorSearchResult> = Vec::new();
        for entry in self.items.iter() {
            let item = entry.value();
            if item.user_id != input.user_id
                || item.workspace_id != workspace
                || item.embedding_version != version
                || item.vector.len() != input.query_vector.len()
            {
                continue;
            }
            if !input.partition_id.trim().is_empty() {
                if !item.partition_id.is_empty() && item.partition_id != input.partition_id {
                    continue;
                }
            } else if !item.partition_id.is_empty() {
                continue;
            }
            if !matches_generation(&input.generation_id, &item.generation_id, &item.node_type) {
                continue;
            }
            if !input.embedding_model.trim().is_empty()
                && item.embedding_model != input.embedding_model
            {
                continue;
            }
            if !input.allowed_types.is_empty() && !input.allowed_types.contains(&item.node_type) {
                continue;
            }
            if !categories.is_empty() && !categories.contains(&item.category) {
                continue;
            }
            if !topics.is_empty() && !item.topics.iter().any(|t| topics.contains(t)) {
                continue;
            }
            let score = cosine_similarity(&input.query_vector, &item.vector);
            results.push(VectorSearchResult {
                node_id: item.node_id.clone(),
                node_type: item.node_type.clone(),
                user_id: item.user_id.clone(),
                workspace_id: item.workspace_id.clone(),
                score,
            });
        }

        results.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        results.truncate(top_k);
        Ok(results)
    }

    async fn health(&self) -> DomainResult<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod scope_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn milvus_checks_application_status_even_for_http_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = MilvusVectorStore::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "test",
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move {
            for body in [
                r#"{"code":42}"#,
                r#"{"code":42}"#,
                r#"{"code":42}"#,
                r#"{"code":42}"#,
                r#"{"code":42}"#,
                r#"{}"#,
                r#"{"code":0,"data":[]}"#,
            ] {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let _ = conn.read(&mut buf).await.unwrap();
                conn.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        assert!(store.health().await.is_err());
        assert!(
            store
                .upsert_embedding(VectorUpsert {
                    user_id: "u".into(),
                    node_id: "n".into(),
                    vector: vec![1.0],
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert!(store.delete_embedding("u", "ws", "n").await.is_err());
        assert!(store.delete_by_generation("u", "ws", "g").await.is_err());
        assert!(
            store
                .search_similar(VectorSearchInput {
                    user_id: "u".into(),
                    query_vector: vec![1.0],
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert!(store.health().await.is_err());
        store.health().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn formats_pgvector_literal_and_computes_exact_cosine() {
        assert_eq!(
            format_pgvector(&[1.0, -0.5, 0.25]),
            "[1.000000,-0.500000,0.250000]"
        );
        assert!((cosine_similarity(&[1.0, 0.0, 0.0], &[2.0, 0.0, 0.0]) - 1.0).abs() < 1e-9);
        assert!((cosine_similarity(&[1.0, 0.0], &[0.0, 1.0])).abs() < 1e-9);
        assert!((cosine_similarity(&[1.0, 0.0], &[-1.0, 0.0]) + 1.0).abs() < 1e-9);
        assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
    }

    #[tokio::test]
    async fn late_writes_do_not_overwrite_a_newer_vector() {
        let store = InMemoryVectorStore::new();
        let current = VectorUpsert {
            node_revision: 3,
            user_id: "u1".into(),
            workspace_id: "w".into(),
            generation_id: "g".into(),
            node_id: "n".into(),
            node_type: MemoryType::Segment,
            vector: vec![1.0, 0.0],
            ..Default::default()
        };
        store.upsert_embedding(current.clone()).await.unwrap();
        for node_revision in [0, 1, 2] {
            assert!(matches!(
                store
                    .upsert_embedding(VectorUpsert {
                        node_revision,
                        vector: vec![0.0, 1.0],
                        ..current.clone()
                    })
                    .await,
                Err(DomainError::MemoryTaskObsolete)
            ));
        }
        let items = store
            .search_similar(VectorSearchInput {
                user_id: "u1".into(),
                workspace_id: "w".into(),
                generation_id: "g".into(),
                query_vector: current.vector,
                top_k: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert!((items[0].score - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn in_memory_vector_store_scoping_and_ranking() {
        let store = InMemoryVectorStore::new();

        store
            .upsert_embeddings_batch(vec![
                VectorUpsert {
                    user_id: "u1".into(),
                    workspace_id: "ws1".into(),
                    generation_id: "g1".into(),
                    node_id: "n-fact".into(),
                    node_type: MemoryType::Fact,
                    embedding_version: 1,
                    embedding_model: "text-embedding-3-small".into(),
                    vector: vec![1.0, 0.0, 0.0],
                    ..Default::default()
                },
                VectorUpsert {
                    user_id: "u1".into(),
                    workspace_id: "ws1".into(),
                    generation_id: "g1".into(),
                    node_id: "n-summary".into(),
                    node_type: MemoryType::Summary,
                    embedding_version: 1,
                    embedding_model: "text-embedding-3-small".into(),
                    vector: vec![0.7, 0.7, 0.0],
                    ..Default::default()
                },
                VectorUpsert {
                    user_id: "u1".into(),
                    workspace_id: "ws1".into(),
                    generation_id: String::new(),
                    node_id: "n-key".into(),
                    node_type: MemoryType::KeyMemory,
                    embedding_version: 1,
                    embedding_model: "text-embedding-3-small".into(),
                    vector: vec![0.9, 0.1, 0.0],
                    ..Default::default()
                },
                VectorUpsert {
                    user_id: "u1".into(),
                    workspace_id: "ws1".into(),
                    generation_id: "g2".into(),
                    node_id: "n-other-gen".into(),
                    node_type: MemoryType::Fact,
                    embedding_version: 1,
                    embedding_model: "text-embedding-3-small".into(),
                    vector: vec![1.0, 0.0, 0.0],
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        let hits = store
            .search_similar(VectorSearchInput {
                user_id: "u1".into(),
                workspace_id: "ws1".into(),
                generation_id: "g1".into(),
                embedding_version: 1,
                embedding_model: "text-embedding-3-small".into(),
                query_vector: vec![1.0, 0.0, 0.0],
                top_k: 5,
                ..Default::default()
            })
            .await
            .unwrap();

        // Expect n-fact (1.0), n-key (~0.993), n-summary (~0.707); excludes g2.
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].node_id, "n-fact");
        assert_eq!(hits[1].node_id, "n-key");
        assert_eq!(hits[2].node_id, "n-summary");

        // Filter by allowed_types.
        let summary_only = store
            .search_similar(VectorSearchInput {
                user_id: "u1".into(),
                workspace_id: "ws1".into(),
                generation_id: "g1".into(),
                embedding_version: 1,
                allowed_types: vec![MemoryType::Summary],
                query_vector: vec![1.0, 0.0, 0.0],
                top_k: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(summary_only.len(), 1);
        assert_eq!(summary_only[0].node_id, "n-summary");

        // Delete by generation removes g1 facts/summaries, leaves key_memory ("") and g2.
        let removed = store.delete_by_generation("u1", "ws1", "g1").await.unwrap();
        assert_eq!(removed, 2);
        assert_eq!(store.len(), 2);

        store.delete_embedding("u1", "ws1", "n-key").await.unwrap();
        assert_eq!(store.len(), 1);

        // Non-finite and empty vectors are rejected.
        assert!(matches!(
            store
                .upsert_embedding(VectorUpsert {
                    user_id: "u1".into(),
                    node_id: "bad".into(),
                    vector: vec![f32::NAN, 1.0],
                    ..Default::default()
                })
                .await,
            Err(DomainError::Validation(_))
        ));
        assert!(matches!(
            store
                .upsert_embedding(VectorUpsert {
                    user_id: "u1".into(),
                    node_id: "empty".into(),
                    vector: vec![],
                    ..Default::default()
                })
                .await,
            Err(DomainError::Validation(_))
        ));

        // Qdrant and Milvus constructors validate base URLs.
        assert!(QdrantVectorStore::new("", "col", None).is_err());
        assert!(QdrantVectorStore::new("http://localhost:6333", "", None).is_ok());
        assert!(MilvusVectorStore::new("", "col", None).is_err());
        assert!(MilvusVectorStore::new("http://localhost:19530", "", None).is_ok());
    }
}
