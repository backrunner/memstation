use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    ConversationListItem, ConversationRecord, ConversationSegment, DomainError, DomainResult,
    MessageRole, MessageSource, Mode, OutboxEvent, Protocol, Provider, TokenUsageStats,
    UnifiedMessage, UsageRecord, decode_stored_tool_result, stored_tool_result_payload,
};
use serde_json::{Value, json};
use sqlx::types::Json;
use uuid::Uuid;

use crate::models::{ConversationFinalizeInput, ConversationStateUpdate, TokenUsageRecord};
use crate::postgres::{
    PostgresStore, decode_json, decode_json_map, get_col, map_sqlx_err, resolve_workspace,
};
use crate::traits::ConversationRepository;

pub(super) fn decode_message(row: &sqlx::postgres::PgRow) -> DomainResult<UnifiedMessage> {
    let source: Option<Json<MessageSource>> = get_col(row, "message_source")?;
    let role: String = get_col(row, "role")?;
    let result = get_col(row, "tool_result")?;
    Ok(UnifiedMessage {
        source: source.map(|Json(value)| value),
        role: MessageRole::parse(&role),
        text: get_col(row, "text_content")?,
        blocks: decode_json(get_col(row, "content_blocks")?),
        tool_calls: decode_json(get_col(row, "tool_calls")?),
        tool_results: decode_stored_tool_result(&result).into_iter().collect(),
        metadata: decode_json_map(get_col(row, "provider_payload")?),
    })
}

impl PostgresStore {
    pub(super) async fn write_message(
        conn: &mut sqlx::PgConnection,
        conversation: &ConversationRecord,
        workspace_id: &str,
        seq: i32,
        msg: &UnifiedMessage,
    ) -> DomainResult<()> {
        let msg_id = format!("{}:{}", conversation.conversation_id, seq);
        let blocks = serde_json::to_value(&msg.blocks).unwrap_or_else(|_| json!([]));
        let calls = serde_json::to_value(&msg.tool_calls).unwrap_or_else(|_| json!([]));
        let result = stored_tool_result_payload(&msg.tool_results);
        let payload = serde_json::to_value(&msg.metadata).unwrap_or_else(|_| json!({}));

        sqlx::query(
            r#"
                INSERT INTO messages (
                    id, user_id, workspace_id, partition_id, conversation_id, role,
                    content_blocks, text_content, tool_calls, tool_result,
                    provider_payload, sequence_num, message_source, created_at, updated_at
                )
                VALUES ($1, $2, $3, '', $4, $5, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
                ON CONFLICT (user_id, conversation_id, sequence_num) DO UPDATE SET
                    role = EXCLUDED.role,
                    content_blocks = EXCLUDED.content_blocks,
                    text_content = EXCLUDED.text_content,
                    tool_calls = EXCLUDED.tool_calls,
                    tool_result = EXCLUDED.tool_result,
                    provider_payload = EXCLUDED.provider_payload,
                    message_source = EXCLUDED.message_source,
                    updated_at = NOW()
                "#,
        )
        .bind(&msg_id)
        .bind(&conversation.user_id)
        .bind(workspace_id)
        .bind(&conversation.conversation_id)
        .bind(msg.role.as_str())
        .bind(&blocks)
        .bind(&msg.text)
        .bind(&calls)
        .bind(&result)
        .bind(&payload)
        .bind(seq)
        .bind(msg.source.as_ref().map(Json))
        .execute(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("persist_exchange upsert message", e))?;
        Ok(())
    }

    pub(super) async fn write_finalization(
        conn: &mut sqlx::PgConnection,
        mut event: OutboxEvent,
    ) -> DomainResult<()> {
        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.status.is_empty() {
            event.status = "pending".into();
        }
        let available = if event.available_at.timestamp() == 0 {
            Utc::now()
        } else {
            event.available_at
        };
        let payload = serde_json::to_value(&event.payload).unwrap_or_else(|_| json!({}));

        sqlx::query(
            r#"
            INSERT INTO outbox_events (
                id, user_id, event_type, aggregate_type, aggregate_id, payload,
                status, available_at, retry_count, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), NOW())
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(&event.id)
        .bind(&event.user_id)
        .bind(&event.event_type)
        .bind(&event.aggregate_type)
        .bind(&event.aggregate_id)
        .bind(&payload)
        .bind(&event.status)
        .bind(available)
        .bind(event.retry_count)
        .execute(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("request_finalization enqueue outbox", e))?;
        Ok(())
    }

    async fn insert_usage(
        conn: &mut sqlx::PgConnection,
        mut usage: TokenUsageRecord,
    ) -> DomainResult<()> {
        if usage.id.is_empty() {
            usage.id = Uuid::new_v4().to_string();
        }
        usage.workspace_id = resolve_workspace(&usage.user_id, &usage.workspace_id);
        sqlx::query(
            r#"
            INSERT INTO token_usages (
                id, user_id, workspace_id, conversation_id, provider, model,
                input_tokens, output_tokens, total_tokens,
                cached_input_tokens, cache_creation_tokens, cost, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
            "#,
        )
        .bind(&usage.id)
        .bind(&usage.user_id)
        .bind(&usage.workspace_id)
        .bind(&usage.conversation_id)
        .bind(&usage.provider)
        .bind(&usage.model)
        .bind(usage.input_tokens)
        .bind(usage.output_tokens)
        .bind(usage.total_tokens)
        .bind(usage.cached_input_tokens)
        .bind(usage.cache_creation_tokens)
        .bind(usage.cost)
        .execute(conn)
        .await
        .map_err(|e| map_sqlx_err("record_token_usage", e))?;
        Ok(())
    }

    async fn load_conversation_messages(
        conn: &mut sqlx::PgConnection,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<UnifiedMessage>> {
        let rows = sqlx::query(
            r#"
            SELECT role, content_blocks, COALESCE(text_content, '') AS text_content,
                   tool_calls, tool_result, provider_payload, message_source
            FROM messages
            WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3
            ORDER BY sequence_num ASC, created_at ASC
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(conversation_id)
        .fetch_all(conn)
        .await
        .map_err(|e| map_sqlx_err("load_conversation_messages", e))?;

        rows.iter().map(decode_message).collect()
    }

    async fn load_conversation_segments(
        conn: &mut sqlx::PgConnection,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<ConversationSegment>> {
        let rows = sqlx::query(
            r#"
            SELECT id, generation_id, user_id, conversation_id, segment_index,
                   start_sequence, end_sequence, message_count,
                   overlap_from_sequence, overlap_message_count,
                   content, content_hash, metadata, created_at, updated_at
            FROM conversation_segments
            WHERE user_id = $1 AND conversation_id = $2 AND generation_id = $3
            ORDER BY segment_index ASC
            "#,
        )
        .bind(user_id)
        .bind(conversation_id)
        .bind(generation_id)
        .fetch_all(conn)
        .await
        .map_err(|e| map_sqlx_err("load_conversation_segments", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let meta: Value = get_col(&r, "metadata")?;
            out.push(ConversationSegment {
                id: get_col(&r, "id")?,
                generation_id: get_col(&r, "generation_id")?,
                user_id: get_col(&r, "user_id")?,
                conversation_id: get_col(&r, "conversation_id")?,
                segment_index: get_col(&r, "segment_index")?,
                start_sequence: get_col(&r, "start_sequence")?,
                end_sequence: get_col(&r, "end_sequence")?,
                message_count: get_col(&r, "message_count")?,
                overlap_from_sequence: get_col(&r, "overlap_from_sequence")?,
                overlap_message_count: get_col(&r, "overlap_message_count")?,
                content: get_col(&r, "content")?,
                content_hash: get_col(&r, "content_hash")?,
                metadata: decode_json_map(meta),
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl ConversationRepository for PostgresStore {
    async fn persist_exchange(&self, conversation: ConversationRecord) -> DomainResult<()> {
        let workspace_id = resolve_workspace(&conversation.user_id, &conversation.workspace_id);
        let finalize_status = if conversation.finalize_status.is_empty() {
            "active"
        } else {
            &conversation.finalize_status
        };
        let summary_status = if conversation.summary_status.is_empty() {
            "pending"
        } else {
            &conversation.summary_status
        };
        let analysis_status = if conversation.analysis_status.is_empty() {
            "pending"
        } else {
            &conversation.analysis_status
        };
        let meta = serde_json::to_value(&conversation.metadata).unwrap_or_else(|_| json!({}));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("persist_exchange begin", e))?;

        // Positive revisions require an existing row. Hold it through the upsert so a
        // concurrent deletion cannot turn a conditional update into an insert.
        if let Some(expected) = conversation.expected_revision
            && expected != 0
        {
            let current: Option<i64> = sqlx::query_scalar(
                "SELECT write_revision FROM conversations WHERE id = $1 AND user_id = $2 AND workspace_id = $3 AND agent_id = $4 FOR UPDATE",
            )
            .bind(&conversation.conversation_id)
            .bind(&conversation.user_id)
            .bind(&workspace_id)
            .bind(&conversation.agent_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("persist_exchange check rev", e))?;
            if current != Some(expected) {
                return Err(DomainError::AccessConflict);
            }
        }

        // A concurrent first write can race even when no row was found above.
        let written = sqlx::query(
            r#"
            INSERT INTO conversations (
                id, user_id, workspace_id, agent_id, partition_id, context_mode,
                write_revision, request_format, upstream_provider, mode,
                finalize_status, summary_status, analysis_status, metadata,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, '', 'client_history', 1, $6, $7, $8, $9, $10, $11, $12, NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                write_revision = conversations.write_revision + 1,
                request_format = EXCLUDED.request_format,
                upstream_provider = EXCLUDED.upstream_provider,
                mode = EXCLUDED.mode,
                finalize_status = EXCLUDED.finalize_status,
                summary_status = EXCLUDED.summary_status,
                analysis_status = EXCLUDED.analysis_status,
                metadata = EXCLUDED.metadata,
                updated_at = NOW()
            WHERE conversations.user_id = EXCLUDED.user_id
              AND conversations.workspace_id = EXCLUDED.workspace_id
              AND conversations.agent_id = EXCLUDED.agent_id
              AND conversations.ingestion_stream_id IS NULL
              AND conversations.finalize_status = 'active'
              AND ($5::bigint IS NULL OR conversations.write_revision = $5)
            "#,
        )
        .bind(&conversation.conversation_id)
        .bind(&conversation.user_id)
        .bind(&workspace_id)
        .bind(&conversation.agent_id)
        .bind(conversation.expected_revision)
        .bind(conversation.request_format.as_str())
        .bind(conversation.provider.as_str())
        .bind(conversation.mode.as_str())
        .bind(finalize_status)
        .bind(summary_status)
        .bind(analysis_status)
        .bind(&meta)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("persist_exchange upsert conversation", e))?;

        if written.rows_affected() == 0 {
            return Err(DomainError::AccessConflict);
        }

        for (idx, msg) in conversation.messages.iter().enumerate() {
            Self::write_message(&mut tx, &conversation, &workspace_id, idx as i32 + 1, msg).await?;
        }

        if let Some(usage) = TokenUsageRecord::for_exchange(&conversation) {
            Self::insert_usage(&mut tx, usage).await?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("persist_exchange commit", e))?;
        Ok(())
    }

    async fn get_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> DomainResult<ConversationRecord> {
        self.get_conversation_in_generation(user_id, conversation_id, "")
            .await
    }

    async fn get_conversation_in_generation(
        &self,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
    ) -> DomainResult<ConversationRecord> {
        // The header, message projection, segments and usage must describe one revision.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("get_conversation begin", e))?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("get_conversation snapshot", e))?;
        let row = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, agent_id, write_revision,
                   request_format, COALESCE(upstream_provider, '') AS upstream_provider,
                   mode, finalize_status, summary_status, analysis_status,
                   metadata, created_at, updated_at
            FROM conversations
            WHERE user_id = $1 AND id = $2 AND finalize_status <> 'invalidated'
            "#,
        )
        .bind(user_id)
        .bind(conversation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("get_conversation", e))?
        .ok_or(DomainError::ConversationNotFound)?;

        let workspace_id: String = get_col(&row, "workspace_id")?;
        let req_fmt: String = get_col(&row, "request_format")?;
        let prov_str: String = get_col(&row, "upstream_provider")?;
        let mode_str: String = get_col(&row, "mode")?;
        let meta: Value = get_col(&row, "metadata")?;

        let messages =
            Self::load_conversation_messages(&mut tx, user_id, &workspace_id, conversation_id)
                .await?;
        let segments =
            Self::load_conversation_segments(&mut tx, user_id, conversation_id, generation_id)
                .await?;

        let usage_row = sqlx::query(
            r#"
            SELECT COALESCE(SUM(input_tokens), 0)::INT AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::INT AS output_tokens,
                   COALESCE(SUM(total_tokens), 0)::INT AS total_tokens,
                   COALESCE(SUM(cached_input_tokens), 0)::INT AS cached_input_tokens,
                   COALESCE(SUM(cache_creation_tokens), 0)::INT AS cache_creation_tokens
            FROM token_usages
            WHERE user_id = $1 AND workspace_id = $2 AND conversation_id = $3
            "#,
        )
        .bind(user_id)
        .bind(&workspace_id)
        .bind(conversation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("get_conversation usage", e))?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("get_conversation commit", e))?;

        Ok(ConversationRecord {
            conversation_id: get_col(&row, "id")?,
            user_id: get_col(&row, "user_id")?,
            workspace_id,
            agent_id: get_col(&row, "agent_id")?,
            expected_revision: None,
            revision: get_col(&row, "write_revision")?,
            request_format: Protocol::parse(&req_fmt).unwrap_or_default(),
            provider: Provider::parse(&prov_str).unwrap_or_default(),
            mode: Mode::parse(&mode_str),
            finalize_status: get_col(&row, "finalize_status")?,
            summary_status: get_col(&row, "summary_status")?,
            analysis_status: get_col(&row, "analysis_status")?,
            messages,
            segments,
            response: None,
            usage: UsageRecord {
                input_tokens: get_col(&usage_row, "input_tokens")?,
                output_tokens: get_col(&usage_row, "output_tokens")?,
                total_tokens: get_col(&usage_row, "total_tokens")?,
                cached_input_tokens: get_col(&usage_row, "cached_input_tokens")?,
                cache_creation_tokens: get_col(&usage_row, "cache_creation_tokens")?,
            },
            metadata: decode_json_map(meta),
            created_at: get_col(&row, "created_at")?,
            updated_at: get_col(&row, "updated_at")?,
        })
    }

    async fn list_conversations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<ConversationListItem>> {
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.user_id, c.request_format,
                   COALESCE(c.upstream_provider, '') AS upstream_provider,
                   c.mode, c.finalize_status, c.summary_status, c.analysis_status,
                   c.metadata, c.updated_at,
                   (SELECT COUNT(*)::INT FROM messages m
                    WHERE m.user_id = c.user_id AND m.workspace_id = c.workspace_id AND m.conversation_id = c.id) AS message_count,
                   (SELECT COALESCE(SUM(u.total_tokens), 0)::INT FROM token_usages u
                    WHERE u.user_id = c.user_id AND u.workspace_id = c.workspace_id AND u.conversation_id = c.id) AS total_tokens
            FROM conversations c
            WHERE c.user_id = $1 AND c.workspace_id = $2 AND c.finalize_status <> 'invalidated'
            ORDER BY c.updated_at DESC
            LIMIT $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_conversations", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let fmt: String = get_col(&r, "request_format")?;
            let prov: String = get_col(&r, "upstream_provider")?;
            let mode: String = get_col(&r, "mode")?;
            let meta: Value = get_col(&r, "metadata")?;
            out.push(ConversationListItem {
                conversation_id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                provider: Provider::parse(&prov).unwrap_or_default(),
                protocol: Protocol::parse(&fmt).unwrap_or_default(),
                mode: Mode::parse(&mode),
                finalize_status: get_col(&r, "finalize_status")?,
                summary_status: get_col(&r, "summary_status")?,
                analysis_status: get_col(&r, "analysis_status")?,
                message_count: get_col(&r, "message_count")?,
                total_tokens: get_col(&r, "total_tokens")?,
                updated_at: get_col(&r, "updated_at")?,
                metadata: decode_json_map(meta),
            });
        }
        Ok(out)
    }

    /// Keyset page over closed, current conversations. Excludes live windows
    /// and superseded sources. Never apply the UI's recent-history limit.
    async fn rebuild_conversation_page(
        &self,
        user_id: &str,
        workspace_id: &str,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<String>> {
        sqlx::query_scalar(
            "SELECT id FROM conversations
             WHERE user_id=$1 AND workspace_id=$2 AND id COLLATE \"C\" > $3
               AND finalize_status NOT IN ('active','invalidated')
             ORDER BY id COLLATE \"C\" LIMIT $4",
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(after)
        .bind(limit.min(1000) as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list closed source windows for rebuild", e))
    }

    async fn list_timed_out_conversations(
        &self,
        before: DateTime<Utc>,
        limit: usize,
    ) -> DomainResult<Vec<ConversationFinalizeInput>> {
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            "SELECT id, user_id, workspace_id,
                CASE WHEN ingestion_stream_id IS NULL THEN $1::timestamptz ELSE $3::timestamptz END AS cutoff
             FROM conversations
             WHERE finalize_status='active' AND updated_at <=
                CASE WHEN ingestion_stream_id IS NULL THEN $1 ELSE $3 END
             ORDER BY updated_at ASC LIMIT $2"
        ).bind(before).bind(limit).bind(crate::observed_idle_before()).fetch_all(&self.pool)
            .await.map_err(|e|map_sqlx_err("list_timed_out_conversations",e))?;
        rows.iter()
            .map(|r| {
                Ok(ConversationFinalizeInput {
                    user_id: get_col(r, "user_id")?,
                    workspace_id: get_col(r, "workspace_id")?,
                    conversation_id: get_col(r, "id")?,
                    idle_before: Some(get_col(r, "cutoff")?),
                    ..Default::default()
                })
            })
            .collect()
    }

    async fn replace_segments(
        &self,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
        segments: Vec<ConversationSegment>,
    ) -> DomainResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("replace_segments begin", e))?;

        sqlx::query(
            "DELETE FROM conversation_segments WHERE user_id = $1 AND conversation_id = $2 AND generation_id = $3",
        )
        .bind(user_id)
        .bind(conversation_id)
        .bind(generation_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("replace_segments delete", e))?;

        for seg in segments {
            let seg_id = if seg.id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                seg.id
            };
            let meta = serde_json::to_value(&seg.metadata).unwrap_or_else(|_| json!({}));
            sqlx::query(
                r#"
                INSERT INTO conversation_segments (
                    id, generation_id, user_id, conversation_id, segment_index,
                    start_sequence, end_sequence, message_count,
                    overlap_from_sequence, overlap_message_count,
                    content, content_hash, metadata, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, COALESCE($14, NOW()), NOW())
                "#,
            )
            .bind(&seg_id)
            .bind(generation_id)
            .bind(user_id)
            .bind(conversation_id)
            .bind(seg.segment_index)
            .bind(seg.start_sequence)
            .bind(seg.end_sequence)
            .bind(seg.message_count)
            .bind(seg.overlap_from_sequence)
            .bind(seg.overlap_message_count)
            .bind(&seg.content)
            .bind(&seg.content_hash)
            .bind(&meta)
            .bind((seg.created_at.timestamp() != 0).then_some(seg.created_at))
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_segments insert", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("replace_segments commit", e))?;
        Ok(())
    }

    async fn finalize_conversation(&self, input: ConversationFinalizeInput) -> DomainResult<()> {
        let status = if input.finalize_status.trim().is_empty() {
            "ended"
        } else {
            &input.finalize_status
        };
        let res = sqlx::query(
            "UPDATE conversations SET finalize_status = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2 AND workspace_id = $4",
        )
        .bind(&input.user_id)
        .bind(&input.conversation_id)
        .bind(status)
        .bind(&input.workspace_id)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("finalize_conversation", e))?;
        if res.rows_affected() == 0 {
            return Err(DomainError::ConversationNotFound);
        }
        Ok(())
    }

    async fn request_finalization(
        &self,
        input: ConversationFinalizeInput,
        event: OutboxEvent,
    ) -> DomainResult<bool> {
        let status = if input.finalize_status.trim().is_empty() {
            "ended"
        } else {
            &input.finalize_status
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("request_finalization begin", e))?;

        let updated = sqlx::query(
            r#"
            UPDATE conversations
            SET finalize_status = $3, updated_at = NOW()
            WHERE user_id = $1 AND id = $2 AND workspace_id = $4 AND finalize_status = 'active'
              AND ($5::timestamptz IS NULL OR updated_at <= $5)
              AND ($6::bigint IS NULL OR write_revision = $6)
            "#,
        )
        .bind(&input.user_id)
        .bind(&input.conversation_id)
        .bind(status)
        .bind(&input.workspace_id)
        .bind(input.idle_before)
        .bind(input.expected_revision)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("request_finalization update", e))?;

        if updated.rows_affected() == 0 {
            let revision: Option<i64> = sqlx::query_scalar(
                "SELECT write_revision FROM conversations WHERE user_id = $1 AND id = $2 AND workspace_id = $3",
            ).bind(&input.user_id).bind(&input.conversation_id).bind(&input.workspace_id)
             .fetch_optional(&mut *tx).await.map_err(|e| map_sqlx_err("request_finalization check revision", e))?;
            let revision = revision.ok_or(DomainError::ConversationNotFound)?;
            if input.expected_revision.is_some_and(|r| r != revision) {
                return Err(DomainError::AccessConflict);
            }
            return Ok(false);
        }

        Self::write_finalization(&mut tx, event).await?;

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("request_finalization commit", e))?;
        Ok(true)
    }

    async fn update_conversation_state(&self, input: ConversationStateUpdate) -> DomainResult<()> {
        let res = sqlx::query(
            r#"
            UPDATE conversations
            SET finalize_status = COALESCE($3, finalize_status),
                summary_status = COALESCE($4, summary_status),
                analysis_status = COALESCE($5, analysis_status),
                updated_at = NOW()
            WHERE user_id = $1 AND id = $2 AND workspace_id = $6 AND finalize_status <> 'invalidated'
            "#,
        )
        .bind(&input.user_id)
        .bind(&input.conversation_id)
        .bind(&input.finalize_status)
        .bind(&input.summary_status)
        .bind(&input.analysis_status)
        .bind(&input.workspace_id)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("update_conversation_state", e))?;
        if res.rows_affected() == 0 {
            return Err(DomainError::ConversationNotFound);
        }
        Ok(())
    }

    async fn record_token_usage(&self, usage: TokenUsageRecord) -> DomainResult<()> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| map_sqlx_err("record_token_usage acquire", e))?;
        Self::insert_usage(&mut conn, usage).await
    }

    async fn get_token_usage_stats(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<TokenUsageStats> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT COALESCE(SUM(input_tokens), 0)::BIGINT AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::BIGINT AS output_tokens,
                   COALESCE(SUM(total_tokens), 0)::BIGINT AS total_tokens,
                   COALESCE(SUM(cached_input_tokens), 0)::BIGINT AS cached_input_tokens,
                   COALESCE(SUM(cache_creation_tokens), 0)::BIGINT AS cache_creation_tokens
            FROM token_usages
            WHERE user_id = $1 AND workspace_id = $2
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_token_usage_stats", e))?;

        Ok(TokenUsageStats {
            input_tokens: get_col(&row, "input_tokens")?,
            output_tokens: get_col(&row, "output_tokens")?,
            total_tokens: get_col(&row, "total_tokens")?,
            cached_input_tokens: get_col(&row, "cached_input_tokens")?,
            cache_creation_tokens: get_col(&row, "cache_creation_tokens")?,
        })
    }

    async fn list_token_usages(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<TokenUsageRecord>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 100 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, conversation_id,
                   COALESCE(provider, '') AS provider,
                   COALESCE(model, '') AS model,
                   input_tokens, output_tokens, total_tokens,
                   cached_input_tokens, cache_creation_tokens, cost,
                   created_at, updated_at
            FROM token_usages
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
        .map_err(|e| map_sqlx_err("list_token_usages", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(TokenUsageRecord {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                conversation_id: get_col(&r, "conversation_id")?,
                provider: get_col(&r, "provider")?,
                model: get_col(&r, "model")?,
                input_tokens: get_col(&r, "input_tokens")?,
                output_tokens: get_col(&r, "output_tokens")?,
                total_tokens: get_col(&r, "total_tokens")?,
                cached_input_tokens: get_col(&r, "cached_input_tokens")?,
                cache_creation_tokens: get_col(&r, "cache_creation_tokens")?,
                cost: get_col(&r, "cost")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }
}
