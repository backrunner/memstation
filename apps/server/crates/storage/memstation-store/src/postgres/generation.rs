use async_trait::async_trait;
use memstation_domain::{
    DomainError, DomainResult, MemoryGeneration, Mode, Protocol, Provider,
    stored_tool_result_payload,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::{MemoryGenerationCarry, MemoryGenerationSource, MemorySourceSnapshot};
use crate::postgres::{
    PostgresStore, decode_json, decode_json_map, get_col, map_sqlx_err, resolve_workspace,
};
use crate::traits::MemoryGenerationRepository;

fn decode_generation(r: &sqlx::postgres::PgRow) -> DomainResult<MemoryGeneration> {
    let meta: Value = get_col(r, "metadata")?;
    Ok(MemoryGeneration {
        generation_id: get_col(r, "generation_id")?,
        user_id: get_col(r, "user_id")?,
        workspace_id: get_col(r, "workspace_id")?,
        status: get_col(r, "status")?,
        scope: get_col(r, "scope")?,
        conversation_id: get_col(r, "conversation_id")?,
        is_active: get_col(r, "is_active")?,
        structure_version: get_col(r, "structure_version")?,
        embedding_version: get_col(r, "embedding_version")?,
        embedding_model: get_col(r, "embedding_model")?,
        activate_on_success: get_col(r, "activate_on_success")?,
        source_count: get_col(r, "source_count")?,
        processed_count: get_col(r, "processed_count")?,
        embedding_count: get_col(r, "embedding_count")?,
        failure_count: get_col(r, "failure_count")?,
        last_error: get_col(r, "last_error")?,
        metadata: decode_json_map(meta),
        created_at: get_col(r, "created_at")?,
        updated_at: get_col(r, "updated_at")?,
        activated_at: get_col(r, "activated_at")?,
    })
}

#[async_trait]
impl MemoryGenerationRepository for PostgresStore {
    async fn ensure_active_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        default_embedding_model: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = resolve_workspace(user_id, workspace_id);
        if let Some(row) = sqlx::query(
            r#"
            SELECT generation_id, user_id, workspace_id, status, scope,
                   COALESCE(conversation_id, '') AS conversation_id,
                   is_active, structure_version, embedding_version, embedding_model,
                   activate_on_success, source_count, processed_count, embedding_count,
                   failure_count, last_error, metadata, created_at, updated_at, activated_at
            FROM memory_generations
            WHERE user_id = $1 AND workspace_id = $2 AND is_active = TRUE
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("ensure_active_generation select", e))?
        {
            return decode_generation(&row);
        }

        let gen_id = MemoryGeneration::initial_id(&ws);
        let row = sqlx::query(
            r#"
            INSERT INTO memory_generations (
                generation_id, user_id, workspace_id, status, scope, conversation_id,
                is_active, structure_version, embedding_version, embedding_model,
                activate_on_success, source_count, processed_count, embedding_count,
                failure_count, last_error, metadata, created_at, updated_at, activated_at
            )
            VALUES ($1, $2, $3, 'activated', 'current', '', TRUE, 1, 1, $4, TRUE, 0, 0, 0, 0, '', '{}'::jsonb, NOW(), NOW(), NOW())
            ON CONFLICT (generation_id) DO UPDATE SET updated_at = memory_generations.updated_at
            RETURNING generation_id, user_id, workspace_id, status, scope,
                      COALESCE(conversation_id, '') AS conversation_id,
                      is_active, structure_version, embedding_version, embedding_model,
                      activate_on_success, source_count, processed_count, embedding_count,
                      failure_count, last_error, metadata, created_at, updated_at, activated_at
            "#,
        )
        .bind(&gen_id)
        .bind(user_id)
        .bind(&ws)
        .bind(default_embedding_model.trim())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("ensure_active_generation insert", e))?;

        decode_generation(&row)
    }

    async fn create_generation(
        &self,
        mut generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration> {
        generation.workspace_id = resolve_workspace(&generation.user_id, &generation.workspace_id);
        if generation.generation_id.is_empty() {
            generation.generation_id = format!("gen:{}", Uuid::new_v4());
        }
        if generation.status.is_empty() {
            generation.status = "queued".into();
        }
        if generation.scope.is_empty() {
            generation.scope = "user".into();
        }
        let meta = serde_json::to_value(&generation.metadata).unwrap_or_else(|_| json!({}));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("create_generation begin", e))?;

        if generation.is_active {
            sqlx::query(
                "UPDATE memory_generations SET is_active = FALSE, updated_at = NOW() WHERE user_id = $1 AND workspace_id = $2 AND is_active = TRUE",
            )
            .bind(&generation.user_id)
            .bind(&generation.workspace_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("create_generation deactivate old", e))?;
        }

        let row = sqlx::query(
            r#"
            INSERT INTO memory_generations (
                generation_id, user_id, workspace_id, status, scope, conversation_id,
                is_active, structure_version, embedding_version, embedding_model,
                activate_on_success, source_count, processed_count, embedding_count,
                failure_count, last_error, metadata, created_at, updated_at, activated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, GREATEST($8, 1), GREATEST($9, 1), $10, $11, $12, $13, $14, $15, $16, $17, NOW(), NOW(), $18)
            RETURNING generation_id, user_id, workspace_id, status, scope,
                      COALESCE(conversation_id, '') AS conversation_id,
                      is_active, structure_version, embedding_version, embedding_model,
                      activate_on_success, source_count, processed_count, embedding_count,
                      failure_count, last_error, metadata, created_at, updated_at, activated_at
            "#,
        )
        .bind(&generation.generation_id)
        .bind(&generation.user_id)
        .bind(&generation.workspace_id)
        .bind(&generation.status)
        .bind(&generation.scope)
        .bind(&generation.conversation_id)
        .bind(generation.is_active)
        .bind(generation.structure_version)
        .bind(generation.embedding_version)
        .bind(&generation.embedding_model)
        .bind(generation.activate_on_success)
        .bind(generation.source_count)
        .bind(generation.processed_count)
        .bind(generation.embedding_count)
        .bind(generation.failure_count)
        .bind(&generation.last_error)
        .bind(&meta)
        .bind(generation.activated_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_generation insert", e))?;

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("create_generation commit", e))?;
        decode_generation(&row)
    }

    async fn get_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Option<MemoryGeneration>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT generation_id, user_id, workspace_id, status, scope,
                   COALESCE(conversation_id, '') AS conversation_id,
                   is_active, structure_version, embedding_version, embedding_model,
                   activate_on_success, source_count, processed_count, embedding_count,
                   failure_count, last_error, metadata, created_at, updated_at, activated_at
            FROM memory_generations
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_generation", e))?;

        row.as_ref().map(decode_generation).transpose()
    }

    async fn list_generations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryGeneration>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT generation_id, user_id, workspace_id, status, scope,
                   COALESCE(conversation_id, '') AS conversation_id,
                   is_active, structure_version, embedding_version, embedding_model,
                   activate_on_success, source_count, processed_count, embedding_count,
                   failure_count, last_error, metadata, created_at, updated_at, activated_at
            FROM memory_generations
            WHERE user_id = $1 AND workspace_id = $2
            ORDER BY created_at DESC
            LIMIT $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_generations", e))?;

        rows.iter().map(decode_generation).collect()
    }

    async fn activate_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("activate_generation begin", e))?;

        // Match the delivery lock order. The checks and the switch must observe
        // the same generation and the same finalized windows.
        let streams:Vec<String>=sqlx::query_scalar(
            "SELECT id FROM memory_streams WHERE user_id=$1 AND workspace_id=$2 ORDER BY id FOR UPDATE")
            .bind(user_id).bind(&ws).fetch_all(&mut *tx).await
            .map_err(|e|map_sqlx_err("lock streams for generation activation",e))?;
        let row = sqlx::query(
            "SELECT * FROM memory_generations WHERE user_id=$1 AND workspace_id=$2 AND generation_id=$3 FOR UPDATE")
            .bind(user_id).bind(&ws).bind(generation_id).fetch_optional(&mut *tx).await
            .map_err(|e|map_sqlx_err("lock generation for activation",e))?
            .ok_or_else(||DomainError::NotFound(format!("generation {generation_id} not found")))?;
        let target = decode_generation(&row)?;
        if target.is_active {
            return Ok(target);
        }
        if !target.can_activate() {
            return Err(DomainError::Conflict(
                "generation is incomplete or has failed sources".into(),
            ));
        }
        super::ingestion::progress::activate(&mut tx, user_id, &ws, generation_id, &streams)
            .await?;
        sqlx::query(
            "UPDATE memory_generations SET is_active = FALSE, updated_at = NOW() WHERE user_id = $1 AND workspace_id = $2 AND is_active = TRUE AND generation_id <> $3",
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("activate_generation deactivate", e))?;

        let row = sqlx::query(
            r#"
            UPDATE memory_generations
            SET is_active = TRUE, status = 'activated', activated_at = NOW(), updated_at = NOW()
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3
            RETURNING generation_id, user_id, workspace_id, status, scope,
                      COALESCE(conversation_id, '') AS conversation_id,
                      is_active, structure_version, embedding_version, embedding_model,
                      activate_on_success, source_count, processed_count, embedding_count,
                      failure_count, last_error, metadata, created_at, updated_at, activated_at
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("activate_generation activate", e))?
        .ok_or_else(|| DomainError::NotFound(format!("generation {generation_id} not found")))?;

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("activate_generation commit", e))?;
        decode_generation(&row)
    }

    async fn update_generation(
        &self,
        generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration> {
        let meta = serde_json::to_value(&generation.metadata).unwrap_or_else(|_| json!({}));
        let row = sqlx::query(
            r#"
            UPDATE memory_generations
            SET status = $3,
                source_count = $4,
                processed_count = $5,
                embedding_count = $6,
                failure_count = $7,
                last_error = $8,
                metadata = $9,
                updated_at = NOW()
            WHERE user_id = $1 AND generation_id = $2
            RETURNING generation_id, user_id, workspace_id, status, scope,
                      COALESCE(conversation_id, '') AS conversation_id,
                      is_active, structure_version, embedding_version, embedding_model,
                      activate_on_success, source_count, processed_count, embedding_count,
                      failure_count, last_error, metadata, created_at, updated_at, activated_at
            "#,
        )
        .bind(&generation.user_id)
        .bind(&generation.generation_id)
        .bind(&generation.status)
        .bind(generation.source_count)
        .bind(generation.processed_count)
        .bind(generation.embedding_count)
        .bind(generation.failure_count)
        .bind(&generation.last_error)
        .bind(&meta)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("update_generation", e))?
        .ok_or_else(|| {
            DomainError::NotFound(format!("generation {} not found", generation.generation_id))
        })?;

        decode_generation(&row)
    }

    async fn put_source_snapshot(
        &self,
        mut snapshot: MemorySourceSnapshot,
    ) -> DomainResult<MemorySourceSnapshot> {
        snapshot.workspace_id = resolve_workspace(&snapshot.user_id, &snapshot.workspace_id);
        if snapshot.snapshot_id.is_empty() {
            snapshot.snapshot_id = Uuid::new_v4().to_string();
        }
        let meta = serde_json::to_value(&snapshot.metadata).unwrap_or_else(|_| json!({}));
        let usage = serde_json::to_value(&snapshot.usage).unwrap_or_else(|_| json!({}));
        let parts = serde_json::to_value(&snapshot.message_parts).unwrap_or_else(|_| json!([]));
        let artifacts =
            serde_json::to_value(&snapshot.part_artifacts).unwrap_or_else(|_| json!([]));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("put_source_snapshot begin", e))?;
        let status: Option<String> = sqlx::query_scalar(
            "SELECT finalize_status FROM conversations
             WHERE id=$1 AND user_id=$2 AND workspace_id=$3 AND ingestion_stream_id IS NOT NULL
             FOR SHARE",
        )
        .bind(&snapshot.conversation_id)
        .bind(&snapshot.user_id)
        .bind(&snapshot.workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("check observed snapshot", e))?;
        if matches!(status.as_deref(), Some("active" | "invalidated")) {
            return Err(DomainError::MemoryTaskObsolete);
        }

        let row = sqlx::query(
            r#"
            INSERT INTO memory_source_snapshots (
                snapshot_id, user_id, workspace_id, partition_id, conversation_id,
                snapshot_version, source_hash, request_format, upstream_provider, mode,
                finalize_status, content_status, metadata, usage, message_count,
                message_parts, part_artifacts, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, NOW(), NOW())
            ON CONFLICT (snapshot_id) DO UPDATE SET
                source_hash = EXCLUDED.source_hash,
                finalize_status = EXCLUDED.finalize_status,
                content_status = EXCLUDED.content_status,
                metadata = EXCLUDED.metadata,
                usage = EXCLUDED.usage,
                message_count = EXCLUDED.message_count,
                message_parts = EXCLUDED.message_parts,
                part_artifacts = EXCLUDED.part_artifacts,
                updated_at = NOW()
            RETURNING created_at, updated_at
            "#,
        )
        .bind(&snapshot.snapshot_id)
        .bind(&snapshot.user_id)
        .bind(&snapshot.workspace_id)
        .bind(&snapshot.partition_id)
        .bind(&snapshot.conversation_id)
        .bind(snapshot.snapshot_version)
        .bind(&snapshot.source_hash)
        .bind(snapshot.request_format.as_str())
        .bind(snapshot.upstream_provider.as_str())
        .bind(snapshot.mode.as_str())
        .bind(&snapshot.finalize_status)
        .bind(&snapshot.content_status)
        .bind(&meta)
        .bind(&usage)
        .bind(snapshot.message_count)
        .bind(&parts)
        .bind(&artifacts)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("put_source_snapshot insert", e))?;

        for (idx, msg) in snapshot.messages.iter().enumerate() {
            let seq = (idx as i32) + 1;
            let blocks = serde_json::to_value(&msg.blocks).unwrap_or_else(|_| json!([]));
            let calls = serde_json::to_value(&msg.tool_calls).unwrap_or_else(|_| json!([]));
            let result = stored_tool_result_payload(&msg.tool_results);
            let payload = serde_json::to_value(&msg.metadata).unwrap_or_else(|_| json!({}));

            sqlx::query(
                r#"
                INSERT INTO memory_source_messages (
                    id, snapshot_id, user_id, workspace_id, partition_id, conversation_id,
                    snapshot_version, sequence_num, role, content_blocks, text_content,
                    tool_calls, tool_result, provider_payload, message_source, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, NOW(), NOW())
                ON CONFLICT (snapshot_id, sequence_num) DO UPDATE SET
                    text_content = EXCLUDED.text_content,
                    content_blocks = EXCLUDED.content_blocks,
                    message_source = EXCLUDED.message_source,
                    updated_at = NOW()
                "#,
            )
            .bind(format!("{}:{}", snapshot.snapshot_id, seq))
            .bind(&snapshot.snapshot_id)
            .bind(&snapshot.user_id)
            .bind(&snapshot.workspace_id)
            .bind(&snapshot.partition_id)
            .bind(&snapshot.conversation_id)
            .bind(snapshot.snapshot_version)
            .bind(seq)
            .bind(msg.role.as_str())
            .bind(&blocks)
            .bind(&msg.text)
            .bind(&calls)
            .bind(&result)
            .bind(&payload)
            .bind(msg.source.as_ref().map(sqlx::types::Json))
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("put_source_snapshot message", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("put_source_snapshot commit", e))?;

        snapshot.created_at = get_col(&row, "created_at")?;
        snapshot.updated_at = get_col(&row, "updated_at")?;
        Ok(snapshot)
    }

    async fn get_latest_source_snapshot(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Option<MemorySourceSnapshot>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT snapshot_id, user_id, workspace_id, partition_id, conversation_id,
                   snapshot_version, source_hash, request_format,
                   COALESCE(upstream_provider, '') AS upstream_provider,
                   mode, finalize_status, content_status, metadata, usage,
                   message_count, message_parts, part_artifacts, created_at, updated_at
            FROM memory_source_snapshots
            WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3 AND content_status <> 'source_invalidated'
            ORDER BY snapshot_version DESC
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_latest_source_snapshot", e))?;

        let Some(r) = row else {
            return Ok(None);
        };
        let snapshot_id: String = get_col(&r, "snapshot_id")?;
        let msg_rows = sqlx::query(
            r#"
            SELECT role, content_blocks, COALESCE(text_content, '') AS text_content,
                   tool_calls, tool_result, provider_payload, message_source
            FROM memory_source_messages
            WHERE snapshot_id = $1 AND user_id = $2 AND workspace_id = $3 AND conversation_id = $4
            ORDER BY sequence_num ASC
            "#,
        )
        .bind(&snapshot_id)
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_latest_source_snapshot messages", e))?;

        let messages = msg_rows
            .iter()
            .map(super::conversation::decode_message)
            .collect::<DomainResult<Vec<_>>>()?;

        let fmt: String = get_col(&r, "request_format")?;
        let prov: String = get_col(&r, "upstream_provider")?;
        let mode: String = get_col(&r, "mode")?;
        let meta: Value = get_col(&r, "metadata")?;
        let usage: Value = get_col(&r, "usage")?;
        let parts: Value = get_col(&r, "message_parts")?;
        let artifacts: Value = get_col(&r, "part_artifacts")?;

        Ok(Some(MemorySourceSnapshot {
            snapshot_id,
            user_id: get_col(&r, "user_id")?,
            workspace_id: get_col(&r, "workspace_id")?,
            partition_id: get_col(&r, "partition_id")?,
            conversation_id: get_col(&r, "conversation_id")?,
            snapshot_version: get_col(&r, "snapshot_version")?,
            source_hash: get_col(&r, "source_hash")?,
            request_format: Protocol::parse(&fmt).unwrap_or_default(),
            upstream_provider: Provider::parse(&prov).unwrap_or_default(),
            mode: Mode::parse(&mode),
            finalize_status: get_col(&r, "finalize_status")?,
            content_status: get_col(&r, "content_status")?,
            metadata: decode_json_map(meta),
            usage: decode_json(usage),
            message_count: get_col(&r, "message_count")?,
            message_parts: decode_json(parts),
            part_artifacts: decode_json(artifacts),
            messages,
            created_at: get_col(&r, "created_at")?,
            updated_at: get_col(&r, "updated_at")?,
        }))
    }

    async fn put_generation_source(
        &self,
        mut source: MemoryGenerationSource,
    ) -> DomainResult<MemoryGenerationSource> {
        source.workspace_id = resolve_workspace(&source.user_id, &source.workspace_id);
        if source.id.is_empty() {
            source.id = Uuid::new_v4().to_string();
        }
        let row = sqlx::query(
            r#"
            INSERT INTO memory_generation_sources (
                id, generation_id, user_id, workspace_id, partition_id, snapshot_id,
                conversation_id, source_hash, status, last_error, created_at, updated_at, processed_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW(), $11)
            ON CONFLICT (generation_id, snapshot_id) DO UPDATE SET
                status = EXCLUDED.status,
                last_error = EXCLUDED.last_error,
                processed_at = EXCLUDED.processed_at,
                updated_at = NOW()
            RETURNING id, created_at, updated_at
            "#,
        )
        .bind(&source.id)
        .bind(&source.generation_id)
        .bind(&source.user_id)
        .bind(&source.workspace_id)
        .bind(&source.partition_id)
        .bind(&source.snapshot_id)
        .bind(&source.conversation_id)
        .bind(&source.source_hash)
        .bind(&source.status)
        .bind(&source.last_error)
        .bind(source.processed_at)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("put_generation_source", e))?;

        source.id = get_col(&row, "id")?;
        source.created_at = get_col(&row, "created_at")?;
        source.updated_at = get_col(&row, "updated_at")?;
        Ok(source)
    }

    async fn list_generation_sources(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationSource>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT id, generation_id, user_id, workspace_id, partition_id, snapshot_id,
                   conversation_id, source_hash, status, last_error,
                   created_at, updated_at, processed_at
            FROM memory_generation_sources
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3
            ORDER BY created_at ASC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_generation_sources", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(MemoryGenerationSource {
                id: get_col(&r, "id")?,
                generation_id: get_col(&r, "generation_id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                partition_id: get_col(&r, "partition_id")?,
                snapshot_id: get_col(&r, "snapshot_id")?,
                conversation_id: get_col(&r, "conversation_id")?,
                source_hash: get_col(&r, "source_hash")?,
                status: get_col(&r, "status")?,
                last_error: get_col(&r, "last_error")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
                processed_at: get_col(&r, "processed_at")?,
            });
        }
        Ok(out)
    }

    async fn put_generation_carry(
        &self,
        mut carry: MemoryGenerationCarry,
    ) -> DomainResult<MemoryGenerationCarry> {
        carry.workspace_id = resolve_workspace(&carry.user_id, &carry.workspace_id);
        if carry.id.is_empty() {
            carry.id = Uuid::new_v4().to_string();
        }
        let row = sqlx::query(
            r#"
            INSERT INTO memory_generation_carries (
                id, user_id, workspace_id, partition_id, generation_id, node_id,
                source_generation_id, source_revision, embedding_revision, status,
                last_error, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
            ON CONFLICT (generation_id, node_id) DO UPDATE SET
                status = EXCLUDED.status,
                last_error = EXCLUDED.last_error,
                embedding_revision = EXCLUDED.embedding_revision,
                updated_at = NOW()
            RETURNING id, created_at, updated_at
            "#,
        )
        .bind(&carry.id)
        .bind(&carry.user_id)
        .bind(&carry.workspace_id)
        .bind(&carry.partition_id)
        .bind(&carry.generation_id)
        .bind(&carry.node_id)
        .bind(&carry.source_generation_id)
        .bind(carry.source_revision)
        .bind(carry.embedding_revision)
        .bind(&carry.status)
        .bind(&carry.last_error)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("put_generation_carry", e))?;

        carry.id = get_col(&row, "id")?;
        carry.created_at = get_col(&row, "created_at")?;
        carry.updated_at = get_col(&row, "updated_at")?;
        Ok(carry)
    }

    async fn list_generation_carries(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationCarry>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, partition_id, generation_id, node_id,
                   source_generation_id, source_revision, embedding_revision, status,
                   last_error, created_at, updated_at
            FROM memory_generation_carries
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3
            ORDER BY created_at ASC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(generation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_generation_carries", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(MemoryGenerationCarry {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                partition_id: get_col(&r, "partition_id")?,
                generation_id: get_col(&r, "generation_id")?,
                node_id: get_col(&r, "node_id")?,
                source_generation_id: get_col(&r, "source_generation_id")?,
                source_revision: get_col(&r, "source_revision")?,
                embedding_revision: get_col(&r, "embedding_revision")?,
                status: get_col(&r, "status")?,
                last_error: get_col(&r, "last_error")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }
}
