use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{DomainResult, MessagePart, MessagePartArtifact, MessageRole};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::BlobObject;
use crate::postgres::{PostgresStore, decode_json_map, get_col, map_sqlx_err, resolve_workspace};
use crate::traits::MediaRepository;

fn decode_blob(r: &sqlx::postgres::PgRow) -> DomainResult<BlobObject> {
    let meta: Value = get_col(r, "metadata")?;
    Ok(BlobObject {
        blob_id: get_col(r, "blob_id")?,
        user_id: get_col(r, "user_id")?,
        workspace_id: get_col(r, "workspace_id")?,
        partition_id: get_col(r, "partition_id")?,
        source_kind: get_col(r, "source_kind")?,
        storage_backend: get_col(r, "storage_backend")?,
        storage_key: get_col(r, "storage_key")?,
        mime_type: get_col(r, "mime_type")?,
        sha256: get_col(r, "sha256")?,
        size_bytes: get_col(r, "size_bytes")?,
        original_filename: get_col(r, "original_filename")?,
        metadata: decode_json_map(meta),
        deleted_at: get_col(r, "deleted_at")?,
        created_at: get_col(r, "created_at")?,
        updated_at: get_col(r, "updated_at")?,
    })
}

#[async_trait]
impl MediaRepository for PostgresStore {
    async fn put_blob_meta(&self, mut blob: BlobObject) -> DomainResult<()> {
        blob.workspace_id = resolve_workspace(&blob.user_id, &blob.workspace_id);
        let source_kind = if blob.source_kind.is_empty() {
            "upload"
        } else {
            &blob.source_kind
        };
        let storage_backend = if blob.storage_backend.is_empty() {
            "local"
        } else {
            &blob.storage_backend
        };
        let meta = serde_json::to_value(&blob.metadata).unwrap_or_else(|_| json!({}));

        sqlx::query(
            r#"
            INSERT INTO blob_objects (
                blob_id, user_id, workspace_id, partition_id, source_kind,
                storage_backend, storage_key, mime_type, sha256, size_bytes,
                original_filename, metadata, deleted_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW(), NOW())
            ON CONFLICT (blob_id) DO UPDATE SET
                storage_key = EXCLUDED.storage_key,
                mime_type = EXCLUDED.mime_type,
                sha256 = EXCLUDED.sha256,
                size_bytes = EXCLUDED.size_bytes,
                original_filename = EXCLUDED.original_filename,
                metadata = EXCLUDED.metadata,
                deleted_at = EXCLUDED.deleted_at,
                updated_at = NOW()
            "#,
        )
        .bind(&blob.blob_id)
        .bind(&blob.user_id)
        .bind(&blob.workspace_id)
        .bind(&blob.partition_id)
        .bind(source_kind)
        .bind(storage_backend)
        .bind(&blob.storage_key)
        .bind(&blob.mime_type)
        .bind(&blob.sha256)
        .bind(blob.size_bytes)
        .bind(&blob.original_filename)
        .bind(&meta)
        .bind(blob.deleted_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("put_blob_meta", e))?;
        Ok(())
    }

    async fn get_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<Option<BlobObject>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT blob_id, user_id, workspace_id, partition_id, source_kind,
                   storage_backend, storage_key, COALESCE(mime_type, '') AS mime_type,
                   COALESCE(sha256, '') AS sha256, size_bytes,
                   COALESCE(original_filename, '') AS original_filename,
                   metadata, deleted_at, created_at, updated_at
            FROM blob_objects
            WHERE user_id = $1 AND workspace_id = $2 AND blob_id = $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(blob_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_blob_meta", e))?;

        row.as_ref().map(decode_blob).transpose()
    }

    async fn delete_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        sqlx::query(
            "UPDATE blob_objects SET deleted_at = $4, updated_at = $4 WHERE user_id = $1 AND workspace_id = $2 AND blob_id = $3",
        )
        .bind(user_id)
        .bind(&ws)
        .bind(blob_id)
        .bind(deleted_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("delete_blob_meta", e))?;
        Ok(())
    }

    async fn list_blobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<BlobObject>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT blob_id, user_id, workspace_id, partition_id, source_kind,
                   storage_backend, storage_key, COALESCE(mime_type, '') AS mime_type,
                   COALESCE(sha256, '') AS sha256, size_bytes,
                   COALESCE(original_filename, '') AS original_filename,
                   metadata, deleted_at, created_at, updated_at
            FROM blob_objects
            WHERE user_id = $1 AND workspace_id = $2 AND deleted_at IS NULL
            ORDER BY created_at DESC
            LIMIT $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_blobs", e))?;

        rows.iter().map(decode_blob).collect()
    }

    async fn replace_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        parts: Vec<MessagePart>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("replace_message_parts begin", e))?;

        sqlx::query(
            "DELETE FROM message_parts WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3",
        )
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("replace_message_parts delete", e))?;

        for part in parts {
            let part_id = if part.part_id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                part.part_id
            };
            let blob_id = if part.blob_id.is_empty() {
                None
            } else {
                Some(part.blob_id)
            };
            let meta = serde_json::to_value(&part.metadata).unwrap_or_else(|_| json!({}));
            sqlx::query(
                r#"
                INSERT INTO message_parts (
                    part_id, user_id, workspace_id, partition_id, conversation_id,
                    sequence_num, part_index, role, part_type, mime_type, blob_id,
                    text_content, metadata, created_at, updated_at
                )
                VALUES ($1, $2, $3, '', $4, $5, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
                "#,
            )
            .bind(&part_id)
            .bind(user_id)
            .bind(&ws)
            .bind(conversation_id)
            .bind(part.sequence_num)
            .bind(part.part_index)
            .bind(part.role.as_str())
            .bind(&part.block_type)
            .bind(&part.mime_type)
            .bind(&blob_id)
            .bind(&part.text_content)
            .bind(&meta)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_message_parts insert", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("replace_message_parts commit", e))?;
        Ok(())
    }

    async fn list_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePart>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT part_id, user_id, conversation_id, sequence_num, part_index, role,
                   part_type, COALESCE(text_content, '') AS text_content,
                   COALESCE(mime_type, '') AS mime_type, COALESCE(blob_id, '') AS blob_id,
                   metadata, created_at
            FROM message_parts
            WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3
            ORDER BY sequence_num ASC, part_index ASC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_message_parts", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let role_s: String = get_col(&r, "role")?;
            let meta: Value = get_col(&r, "metadata")?;
            let seq: i32 = get_col(&r, "sequence_num")?;
            let conv_id: String = get_col(&r, "conversation_id")?;
            out.push(MessagePart {
                part_id: get_col(&r, "part_id")?,
                user_id: get_col(&r, "user_id")?,
                message_id: format!("{conv_id}:{seq}"),
                conversation_id: conv_id,
                sequence_num: seq,
                part_index: get_col(&r, "part_index")?,
                role: MessageRole::parse(&role_s),
                block_type: get_col(&r, "part_type")?,
                text_content: get_col(&r, "text_content")?,
                mime_type: get_col(&r, "mime_type")?,
                blob_id: get_col(&r, "blob_id")?,
                metadata: decode_json_map(meta),
                created_at: get_col(&r, "created_at")?,
            });
        }
        Ok(out)
    }

    async fn replace_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        artifacts: Vec<MessagePartArtifact>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("replace_part_artifacts begin", e))?;

        sqlx::query(
            "DELETE FROM message_part_artifacts WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3",
        )
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("replace_part_artifacts delete", e))?;

        for art in artifacts {
            let id = if art.id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                art.id
            };
            let meta = serde_json::to_value(&art.metadata).unwrap_or_else(|_| json!({}));
            sqlx::query(
                r#"
                INSERT INTO message_part_artifacts (
                    artifact_id, part_id, user_id, workspace_id, partition_id,
                    conversation_id, artifact_type, status, model_name, text_content,
                    page_index, start_ms, end_ms, confidence, metadata, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, '', $5, $6, 'ready', $7, $8, $9, $10, $11, 1.0, $12, NOW(), NOW())
                "#,
            )
            .bind(&id)
            .bind(&art.part_id)
            .bind(user_id)
            .bind(&ws)
            .bind(conversation_id)
            .bind(&art.artifact_kind)
            .bind(&art.model)
            .bind(&art.content)
            .bind(art.page_index)
            .bind(art.start_ms)
            .bind(art.end_ms)
            .bind(&meta)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_part_artifacts insert", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("replace_part_artifacts commit", e))?;
        Ok(())
    }

    async fn list_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePartArtifact>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT artifact_id, part_id, user_id, conversation_id, artifact_type,
                   COALESCE(text_content, '') AS text_content,
                   COALESCE(model_name, '') AS model_name,
                   page_index, start_ms, end_ms, metadata, created_at
            FROM message_part_artifacts
            WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3
            ORDER BY part_id ASC, start_ms ASC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(conversation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_part_artifacts", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let meta: Value = get_col(&r, "metadata")?;
            out.push(MessagePartArtifact {
                id: get_col(&r, "artifact_id")?,
                part_id: get_col(&r, "part_id")?,
                user_id: get_col(&r, "user_id")?,
                conversation_id: get_col(&r, "conversation_id")?,
                artifact_kind: get_col(&r, "artifact_type")?,
                content: get_col(&r, "text_content")?,
                model: get_col(&r, "model_name")?,
                page_index: get_col(&r, "page_index")?,
                start_ms: get_col(&r, "start_ms")?,
                end_ms: get_col(&r, "end_ms")?,
                metadata: decode_json_map(meta),
                created_at: get_col(&r, "created_at")?,
            });
        }
        Ok(out)
    }
}
