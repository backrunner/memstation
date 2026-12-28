use async_trait::async_trait;
use memstation_domain::{AICall, AIUsageQuery, DomainError, DomainResult};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::EmbeddingIndexProfile;
use crate::postgres::{PostgresStore, decode_json, get_col, map_sqlx_err, resolve_workspace};
use crate::traits::AICallRepository;

fn decode_ai_call(r: &sqlx::postgres::PgRow, user_id: &str) -> DomainResult<AICall> {
    let part_ids: Value = get_col(r, "partition_ids")?;
    Ok(AICall {
        id: get_col(r, "id")?,
        user_id: user_id.to_string(),
        workspace_id: get_col(r, "workspace_id")?,
        partition_id: get_col(r, "partition_id")?,
        partition_ids: decode_json(part_ids),
        role: get_col(r, "role")?,
        model_alias: get_col(r, "model_alias")?,
        model_version: get_col(r, "model_version")?,
        trace_id: get_col(r, "trace_id")?,
        job_id: get_col(r, "job_id")?,
        attempt: get_col(r, "attempt")?,
        provider_request_id: get_col(r, "provider_request_id")?,
        broker_usage_id: get_col(r, "broker_usage_id")?,
        status: get_col(r, "status")?,
        input_tokens: get_col(r, "input_tokens")?,
        output_tokens: get_col(r, "output_tokens")?,
        cached_input_tokens: get_col(r, "cached_input_tokens")?,
        cache_creation_tokens: get_col(r, "cache_creation_tokens")?,
        reported_cost: get_col(r, "reported_cost")?,
        currency: get_col(r, "currency")?,
        usage_authority: get_col(r, "usage_authority")?,
        failure_code: get_col(r, "failure_code")?,
        stage: get_col(r, "stage")?,
        strategy: get_col(r, "strategy")?,
        duration_ms: get_col(r, "duration_ms")?,
        usage_known: get_col(r, "usage_known")?,
        created_at: get_col(r, "created_at")?,
        updated_at: get_col(r, "updated_at")?,
    })
}

#[async_trait]
impl AICallRepository for PostgresStore {
    async fn start_ai_call(&self, mut call: AICall) -> DomainResult<()> {
        if call.id.is_empty() {
            call.id = Uuid::new_v4().to_string();
        }
        let ws = resolve_workspace(&call.user_id, &call.workspace_id);
        // Filters and report windows use the service clock. Preserve the
        // original start even when PostgreSQL runs in another VM.
        let created_at = if call.created_at.timestamp() == 0 {
            chrono::Utc::now()
        } else {
            call.created_at
        };
        let part_ids = if call.partition_ids.is_empty() {
            json!([call.partition_id])
        } else {
            serde_json::to_value(&call.partition_ids).unwrap_or_else(|_| json!([""]))
        };
        let authority = if call.usage_authority.is_empty() {
            "broker"
        } else {
            &call.usage_authority
        };

        sqlx::query(
            r#"
            INSERT INTO memory_ai_calls (
                id, user_id, workspace_id, partition_id, partition_ids, role,
                model_alias, trace_id, job_id, attempt, usage_authority,
                stage, strategy, status, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'started', $14, $14)
            "#,
        )
        .bind(&call.id)
        .bind(&call.user_id)
        .bind(&ws)
        .bind(&call.partition_id)
        .bind(&part_ids)
        .bind(&call.role)
        .bind(&call.model_alias)
        .bind(&call.trace_id)
        .bind(&call.job_id)
        .bind(call.attempt)
        .bind(authority)
        .bind(&call.stage)
        .bind(&call.strategy)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("start_ai_call", e))?;
        Ok(())
    }

    async fn finish_ai_call(&self, call: AICall) -> DomainResult<()> {
        let ws = resolve_workspace(&call.user_id, &call.workspace_id);
        let res = sqlx::query(
            r#"
            UPDATE memory_ai_calls
            SET model_version = $5,
                provider_request_id = $6,
                broker_usage_id = $7,
                status = $8,
                input_tokens = $9,
                output_tokens = $10,
                cached_input_tokens = $11,
                cache_creation_tokens = $12,
                reported_cost = $13,
                currency = $14,
                failure_code = $15,
                duration_ms = $16,
                usage_known = $17,
                updated_at = GREATEST(updated_at, $18)
            WHERE id = $1 AND user_id = $2 AND workspace_id = $3 AND partition_id = $4
              AND status IN ('started', 'unknown')
            "#,
        )
        .bind(&call.id)
        .bind(&call.user_id)
        .bind(&ws)
        .bind(&call.partition_id)
        .bind(&call.model_version)
        .bind(&call.provider_request_id)
        .bind(&call.broker_usage_id)
        .bind(&call.status)
        .bind(call.input_tokens)
        .bind(call.output_tokens)
        .bind(call.cached_input_tokens)
        .bind(call.cache_creation_tokens)
        .bind(&call.reported_cost)
        .bind(&call.currency)
        .bind(&call.failure_code)
        .bind(call.duration_ms.max(0))
        .bind(call.usage_known)
        .bind(chrono::Utc::now())
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("finish_ai_call", e))?;

        if res.rows_affected() == 1 {
            return Ok(());
        }

        let same: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1 FROM memory_ai_calls
                WHERE id = $1 AND user_id = $2 AND workspace_id = $3 AND partition_id = $4
                  AND status = $5 AND broker_usage_id = $6 AND provider_request_id = $7
                  AND model_version = $8 AND input_tokens = $9 AND output_tokens = $10
                  AND cached_input_tokens = $11 AND cache_creation_tokens = $12
            )
            "#,
        )
        .bind(&call.id)
        .bind(&call.user_id)
        .bind(&ws)
        .bind(&call.partition_id)
        .bind(&call.status)
        .bind(&call.broker_usage_id)
        .bind(&call.provider_request_id)
        .bind(&call.model_version)
        .bind(call.input_tokens)
        .bind(call.output_tokens)
        .bind(call.cached_input_tokens)
        .bind(call.cache_creation_tokens)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("finish_ai_call verify idempotent", e))?;

        if same {
            Ok(())
        } else {
            Err(DomainError::AccessConflict)
        }
    }

    async fn get_ai_call(
        &self,
        user_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> DomainResult<Option<AICall>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, partition_ids, role, model_alias,
                   model_version, trace_id, job_id, attempt, provider_request_id,
                   broker_usage_id, status, input_tokens, output_tokens,
                   cached_input_tokens, cache_creation_tokens, reported_cost,
                   currency, usage_authority, failure_code, stage, strategy,
                   duration_ms, usage_known, created_at, updated_at
            FROM memory_ai_calls
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_ai_call", e))?;

        row.as_ref().map(|r| decode_ai_call(r, user_id)).transpose()
    }

    async fn list_ai_calls(
        &self,
        user_id: &str,
        query: AIUsageQuery,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<AICall>> {
        let ws = resolve_workspace(user_id, &query.workspace_id);
        let limit = if limit == 0 || limit > 100 {
            50
        } else {
            limit as i64
        };

        let rows = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, partition_ids, role, model_alias,
                   model_version, trace_id, job_id, attempt, provider_request_id,
                   broker_usage_id,
                   CASE WHEN status = 'started' THEN 'unknown' ELSE status END AS status,
                   input_tokens, output_tokens, cached_input_tokens, cache_creation_tokens,
                   reported_cost, currency, usage_authority,
                   failure_code, stage, strategy, duration_ms, usage_known,
                   created_at, updated_at
            FROM memory_ai_calls
            WHERE user_id = $1
              AND workspace_id = $2
              AND partition_id = $11
              AND partition_ids <@ jsonb_build_array($11::text)
              AND ($3 = '' OR id > $3)
              AND ($4::TIMESTAMPTZ IS NULL OR created_at >= $4)
              AND ($5::TIMESTAMPTZ IS NULL OR created_at < $5)
              AND ($6 = '' OR stage = $6)
              AND ($7 = '' OR strategy = $7)
              AND ($8 = '' OR (CASE WHEN status = 'started' THEN 'unknown' ELSE status END) = $8)
              AND ($9 = '' OR model_alias = $9 OR model_version = $9)
            ORDER BY id ASC
            LIMIT $10
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(after)
        .bind(query.since)
        .bind(query.until)
        .bind(&query.stage)
        .bind(&query.strategy)
        .bind(&query.status)
        .bind(&query.model)
        .bind(limit)
        .bind(&query.partition_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_ai_calls", e))?;

        rows.iter().map(|r| decode_ai_call(r, user_id)).collect()
    }

    async fn upsert_embedding_profile(
        &self,
        mut profile: EmbeddingIndexProfile,
    ) -> DomainResult<EmbeddingIndexProfile> {
        if profile.dimensions <= 0 {
            return Err(DomainError::Validation(
                "embedding profile dimensions must be > 0".into(),
            ));
        }
        profile.workspace_id = resolve_workspace(&profile.user_id, &profile.workspace_id);
        if profile.id.is_empty() {
            profile.id = Uuid::new_v4().to_string();
        }
        let row = sqlx::query(
            r#"
            INSERT INTO embedding_index_profiles (
                id, user_id, workspace_id, generation_id, embedding_version,
                model_version, dimensions, fingerprint, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW(), NOW())
            ON CONFLICT (user_id, workspace_id, generation_id, embedding_version) DO UPDATE SET
                updated_at = NOW()
            WHERE embedding_index_profiles.model_version = EXCLUDED.model_version
              AND embedding_index_profiles.dimensions = EXCLUDED.dimensions
              AND embedding_index_profiles.fingerprint = EXCLUDED.fingerprint
            RETURNING id, created_at, updated_at
            "#,
        )
        .bind(&profile.id)
        .bind(&profile.user_id)
        .bind(&profile.workspace_id)
        .bind(&profile.generation_id)
        .bind(profile.embedding_version)
        .bind(&profile.model_version)
        .bind(profile.dimensions)
        .bind(&profile.fingerprint)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_embedding_profile", e))?
        .ok_or(DomainError::AccessConflict)?;

        profile.id = get_col(&row, "id")?;
        profile.created_at = get_col(&row, "created_at")?;
        profile.updated_at = get_col(&row, "updated_at")?;
        Ok(profile)
    }

    async fn get_embedding_profile(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
        embedding_version: i32,
    ) -> DomainResult<Option<EmbeddingIndexProfile>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, generation_id, embedding_version,
                   model_version, dimensions, fingerprint, created_at, updated_at
            FROM embedding_index_profiles
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3 AND embedding_version = $4
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .bind(embedding_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_embedding_profile", e))?;

        match row {
            Some(r) => Ok(Some(EmbeddingIndexProfile {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                generation_id: get_col(&r, "generation_id")?,
                embedding_version: get_col(&r, "embedding_version")?,
                model_version: get_col(&r, "model_version")?,
                dimensions: get_col(&r, "dimensions")?,
                fingerprint: get_col(&r, "fingerprint")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            })),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdentityRepository, UserRepository, default_migrations_dir, run_migrations};
    use chrono::{Duration, Utc};
    use memstation_domain::{UserRecord, personal_workspace_id};

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MEMSTATION_TEST_DATABASE_URL"]
    async fn postgres_usage_matches_service_clock_and_scope() {
        let url = std::env::var("MEMSTATION_TEST_DATABASE_URL").unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(3)
            .connect(&url)
            .await
            .unwrap();
        run_migrations(&pool, &default_migrations_dir())
            .await
            .unwrap();
        let store = PostgresStore::new(pool);
        let owner = format!("usage-{}", Uuid::new_v4().simple());
        let ws = personal_workspace_id(&owner);
        store
            .upsert_user(
                UserRecord {
                    id: owner.clone(),
                    name: "Usage test".into(),
                    email: format!("{owner}@example.test"),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        store
            .ensure_personal_workspace(&owner, "Usage test")
            .await
            .unwrap();
        // Reporting cutoffs use the service clock. A delayed write or a
        // different database clock must not move the call across the cutoff.
        let at = Utc::now() - Duration::minutes(2);
        for (index, part, parts) in [
            (0, "private", vec!["private"]),
            (1, "", vec!["", "private"]),
            (2, "", vec![""]),
        ] {
            let call = AICall {
                id: format!("{owner}-{index}"),
                user_id: owner.clone(),
                workspace_id: ws.clone(),
                partition_id: part.into(),
                partition_ids: parts.into_iter().map(String::from).collect(),
                usage_authority: "broker".into(),
                model_alias: "memory.summary".into(),
                role: "summary".into(),
                status: "complete".into(),
                stage: "summary.chunk".into(),
                input_tokens: 10,
                cached_input_tokens: 4,
                cache_creation_tokens: 1,
                usage_known: true,
                created_at: at,
                ..Default::default()
            };
            store.start_ai_call(call.clone()).await.unwrap();
            store.finish_ai_call(call).await.unwrap();
        }
        let query = AIUsageQuery {
            workspace_id: ws,
            since: Some(at - Duration::seconds(1)),
            until: Some(at + Duration::seconds(1)),
            ..Default::default()
        };
        let list = store
            .list_ai_calls(&owner, query.clone(), "", 1)
            .await
            .unwrap();
        assert_eq!(list.len(), 1, "service time must be preserved");
        assert_eq!(list[0].id, format!("{owner}-2"));
        assert_eq!(list[0].created_at.timestamp_micros(), at.timestamp_micros());
        assert_eq!(list[0].cache_creation_tokens, 1);
        assert!(
            store
                .list_ai_calls(&owner, query, &list[0].id, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
