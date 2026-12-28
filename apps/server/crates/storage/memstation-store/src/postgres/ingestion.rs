pub(super) mod progress;
mod windows;
use crate::ingestion::{self, StoredEvent, should_update_source};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    ConversationWindow, DomainError, DomainResult, EventAcceptance, IngestBatch, IngestionReceipt,
    MemoryJob, SourceRecord, StreamWatermark, WindowInput,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::postgres::{PostgresStore, decode_json, get_col, map_sqlx_err, resolve_workspace};
use crate::traits::IngestionRepository;

/// Lock in the same order as batch observation. Retained messages from
/// other sources are projected again before releasing the stream lock.
pub(super) async fn retract_window(
    conn: &mut sqlx::PgConnection,
    target: &crate::MemoryTombstone,
) -> DomainResult<()> {
    let stream = sqlx::query(
        "SELECT s.id,s.current_conversation_id,s.generation_id
         FROM memory_streams s JOIN source_messages m ON m.stream_id=s.id
            AND m.workspace_id=s.workspace_id AND m.user_id=s.user_id
         WHERE m.user_id=$1 AND m.workspace_id=$2 AND m.partition_id=$3 AND m.id=$4
            AND NOT m.tombstoned FOR UPDATE OF s",
    )
    .bind(&target.user_id)
    .bind(&target.workspace_id)
    .bind(&target.partition_id)
    .bind(&target.target_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| map_sqlx_err("lock retracted stream", e))?;
    let Some(row) = stream else { return Ok(()) };
    let id: String = get_col(&row, "id")?;
    let generation: String = get_col(&row, "generation_id")?;
    let mut plan = windows::load(
        conn,
        &target.user_id,
        &target.workspace_id,
        &id,
        get_col(&row, "current_conversation_id")?,
        std::slice::from_ref(&target.target_id),
    )
    .await?;
    sqlx::query("SELECT id FROM source_messages WHERE user_id=$1 AND workspace_id=$2 AND partition_id=$3 AND stream_id=$4 AND id=$5 FOR UPDATE")
        .bind(&target.user_id).bind(&target.workspace_id).bind(&target.partition_id).bind(&id).bind(&target.target_id)
        .fetch_one(&mut *conn).await.map_err(|e|map_sqlx_err("lock retracted source",e))?;
    plan.retract(&target.user_id, &target.target_id)?;
    windows::persist(conn, &target.user_id, &target.workspace_id, &id, &plan).await?;
    sqlx::query("UPDATE memory_streams SET current_conversation_id=$2 WHERE id=$1")
        .bind(&id)
        .bind(&plan.current)
        .execute(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("refresh current window after withdrawal", e))?;
    progress::advance(conn, &id, &generation).await
}

#[async_trait]
impl IngestionRepository for PostgresStore {
    async fn record_step(&self, step: crate::IngestionStep<'_>) -> DomainResult<()> {
        progress::record(self, step).await
    }
    async fn ingest_batch(
        &self,
        observer: crate::Observer<'_>,
        idempotency_key: &str,
        batch: IngestBatch,
    ) -> DomainResult<IngestionReceipt> {
        let user_id = observer.user_id;
        let workspace_id = batch.workspace_id.clone();
        let stream_id = ingestion::stream_id(
            user_id,
            &workspace_id,
            &batch.integration_id,
            &batch.external_space_id,
            &batch.thread_id,
            &batch.partition_id,
        );
        let payload_hash = ingestion::payload_hash(&batch)?;
        let idem_key = if idempotency_key.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            idempotency_key.trim().to_string()
        };

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("ingest_batch begin", e))?;

        // Ensure stream exists and lock it for monotonic sequence allocation.
        let namespace = windows::grant(
            &mut tx,
            observer,
            &workspace_id,
            &batch.integration_id,
            &batch.external_space_id,
            &batch.partition_id,
            &batch.events,
        )
        .await?;
        sqlx::query(
            r#"
            INSERT INTO memory_streams (
                id, user_id, workspace_id, integration_id, external_space_id,
                thread_id, partition_id, accepted_sequence, indexed_sequence,
                current_conversation_id, generation_id, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, 0, 0, '', '', NOW(), NOW())
            -- Concurrent first writers can hit the primary key or either unique
            -- index. Resolve the exact scope under the row lock below.
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(&stream_id)
        .bind(user_id)
        .bind(&workspace_id)
        .bind(&batch.integration_id)
        .bind(&batch.external_space_id)
        .bind(&batch.thread_id)
        .bind(&batch.partition_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("ingest_batch ensure stream", e))?;

        let stream_row = sqlx::query(
            r#"
            SELECT id, accepted_sequence, indexed_sequence, current_conversation_id, generation_id
            FROM memory_streams
            WHERE user_id = $1 AND workspace_id = $2
              AND integration_id = $3 AND external_space_id = $4
              AND thread_id = $5 AND partition_id = $6
            FOR UPDATE
            "#,
        )
        .bind(user_id)
        .bind(&workspace_id)
        .bind(&batch.integration_id)
        .bind(&batch.external_space_id)
        .bind(&batch.thread_id)
        .bind(&batch.partition_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("ingest_batch lock stream", e))?;

        let actual_stream_id: String = get_col(&stream_row, "id")?;
        let mut accepted_seq: i64 = get_col(&stream_row, "accepted_sequence")?;
        let current_conv_id: String = get_col(&stream_row, "current_conversation_id")?;
        let generation_id: String = get_col(&stream_row, "generation_id")?;

        // Check idempotency receipt.
        let existing_receipt = sqlx::query(
            r#"
            SELECT id, payload_hash, last_sequence, events
            FROM ingestion_receipts
            WHERE user_id = $1 AND workspace_id = $2 AND stream_id = $3 AND idempotency_key = $4
            "#,
        )
        .bind(user_id)
        .bind(&workspace_id)
        .bind(&actual_stream_id)
        .bind(&idem_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("ingest_batch check idempotency", e))?;

        if let Some(row) = existing_receipt {
            let existing_hash: String = get_col(&row, "payload_hash")?;
            if existing_hash != payload_hash {
                return Err(DomainError::Conflict(
                    "idempotency key reused with different payload".into(),
                ));
            }
            let receipt_id: String = get_col(&row, "id")?;
            let receipt = progress::lookup(
                &mut tx,
                user_id,
                &workspace_id,
                &receipt_id,
                &batch.partition_id,
                Some(observer.agent_id),
            )
            .await?
            .ok_or(DomainError::AccessConflict)?;
            tx.commit()
                .await
                .map_err(|e| map_sqlx_err("ingest_batch replay", e))?;
            return Ok(receipt);
        }

        let ids: Vec<_> = batch
            .events
            .iter()
            .map(|ev| {
                ingestion::source_id(
                    user_id,
                    &workspace_id,
                    &batch.integration_id,
                    &ev.source_message_id,
                )
            })
            .collect();
        let mut plan = windows::load(
            &mut tx,
            user_id,
            &workspace_id,
            &actual_stream_id,
            current_conv_id,
            &ids,
        )
        .await?;
        let mut actors = std::collections::HashMap::new();
        let mut changed_sources = Vec::new();
        let mut first_seq = accepted_seq + 1;
        let mut acceptances = Vec::with_capacity(batch.events.len());

        for ev in &batch.events {
            let ev_hash = ingestion::payload_hash(ev)?;
            let existing = sqlx::query(
                "SELECT stream_id, payload_hash, source_message_id, sequence_num, conversation_id
                 FROM source_events
                 WHERE user_id = $1 AND workspace_id = $2 AND integration_id = $3
                   AND external_event_id = $4",
            )
            .bind(user_id)
            .bind(&workspace_id)
            .bind(&batch.integration_id)
            .bind(&ev.event_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("ingest_batch lookup event", e))?;
            if let Some(row) = existing {
                let previous = StoredEvent {
                    stream_id: get_col(&row, "stream_id")?,
                    hash: get_col(&row, "payload_hash")?,
                    acceptance: EventAcceptance {
                        event_id: ev.event_id.clone(),
                        message_id: get_col(&row, "source_message_id")?,
                        sequence: get_col(&row, "sequence_num")?,
                        conversation_id: get_col(&row, "conversation_id")?,
                        ..Default::default()
                    },
                };
                acceptances.push(previous.replay(&actual_stream_id, &ev_hash)?);
                continue;
            }
            accepted_seq += 1;
            let seq = accepted_seq;
            let previous = sqlx::query(
                "SELECT id, stream_id, tombstoned, revision
                 FROM source_messages
                 WHERE user_id = $1 AND workspace_id = $2 AND integration_id = $3
                   AND external_message_id = $4 FOR UPDATE",
            )
            .bind(user_id)
            .bind(&workspace_id)
            .bind(&batch.integration_id)
            .bind(&ev.source_message_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("ingest_batch lookup source", e))?;
            let was_present = previous.is_some();
            let (msg_row_id, update) = match previous {
                Some(row) => (
                    get_col(&row, "id")?,
                    should_update_source(
                        &get_col::<String>(&row, "stream_id")?,
                        &actual_stream_id,
                        get_col(&row, "tombstoned")?,
                        get_col(&row, "revision")?,
                        ev.source_revision,
                    )?,
                ),
                None => (
                    ingestion::source_id(
                        user_id,
                        &workspace_id,
                        &batch.integration_id,
                        &ev.source_message_id,
                    ),
                    true,
                ),
            };
            let ev_payload = serde_json::to_value(ev)
                .map_err(|_| DomainError::Validation("invalid source event".into()))?;
            let mut conversation_id = String::new();
            if update {
                if was_present {
                    changed_sources.push(msg_row_id.clone());
                }
                let occurred_at = DateTime::parse_from_rfc3339(ev.occurred_at.trim())
                    .map_err(|_| DomainError::Validation("invalid event timestamp".into()))?
                    .with_timezone(&Utc);
                let speaker_actor = windows::observe_actor(
                    &mut tx,
                    user_id,
                    &workspace_id,
                    &namespace,
                    ev.speaker.as_ref(),
                    &mut actors,
                )
                .await?;
                let entry = (ev.event_type != "message.deleted")
                    .then(|| ingestion::windows::Entry::decode(ev, &msg_row_id, &speaker_actor))
                    .transpose()?;
                conversation_id = plan.observe(observer, &msg_row_id, entry)?;
                let mut parts = ev.parts.clone();
                for part in parts.iter_mut().filter(|p| p.part_type == "mention") {
                    if let Some(who) = &part.author {
                        let id = windows::observe_actor(
                            &mut tx,
                            user_id,
                            &workspace_id,
                            &namespace,
                            Some(who),
                            &mut actors,
                        )
                        .await?;
                        ingestion::set_mention(part, id)?;
                    } else if !actors.contains_key(&part.actor_id) {
                        let active = sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS (SELECT 1 FROM actor_identities ai
                            JOIN actors a ON a.user_id=ai.user_id AND a.id=ai.actor_id AND a.status='active'
                            JOIN workspace_members m ON m.user_id=a.user_id AND m.actor_id=a.id AND m.status='active'
                            WHERE ai.user_id=$1 AND ai.identity_namespace_id=$2 AND m.workspace_id=$3 AND ai.actor_id=$4)"
                        ).bind(user_id).bind(&namespace).bind(&workspace_id).bind(&part.actor_id)
                            .fetch_one(&mut *tx).await.map_err(|e| map_sqlx_err("check external mention", e))?;
                        if !active {
                            return Err(DomainError::AccessDenied);
                        }
                    }
                }
                let parts_json = serde_json::to_value(&parts)
                    .map_err(|_| DomainError::Validation("invalid source parts".into()))?;
                let reply_json = ev
                    .reply_to
                    .as_ref()
                    .and_then(|r| serde_json::to_value(r).ok());
                let deleted = ev.event_type == "message.deleted";

                let written = sqlx::query(
                    r#"
                    INSERT INTO source_messages (
                        id, user_id, workspace_id, integration_id, external_message_id,
                        partition_id, stream_id, revision, speaker_actor_id, parts,
                        reply_to, occurred_at, tombstoned, payload_hash, content_status,
                        created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $14, $13, $15, NOW(), NOW())
                    ON CONFLICT (user_id, workspace_id, integration_id, external_message_id) DO UPDATE SET
                        revision = EXCLUDED.revision,
                        speaker_actor_id = EXCLUDED.speaker_actor_id,
                        occurred_at = EXCLUDED.occurred_at,
                        tombstoned = EXCLUDED.tombstoned,
                        content_status = EXCLUDED.content_status,
                        parts = EXCLUDED.parts,
                        reply_to = EXCLUDED.reply_to,
                        payload_hash = EXCLUDED.payload_hash,
                        updated_at = NOW()
                    WHERE source_messages.stream_id = EXCLUDED.stream_id
                      AND NOT source_messages.tombstoned AND source_messages.revision < EXCLUDED.revision
                    "#,
                )
                .bind(&msg_row_id)
                .bind(user_id)
                .bind(&workspace_id)
                .bind(&batch.integration_id)
                .bind(&ev.source_message_id)
                .bind(&batch.partition_id)
                .bind(&actual_stream_id)
                .bind(ev.source_revision)
                .bind(speaker_actor)
                .bind(&parts_json)
                .bind(&reply_json)
                .bind(occurred_at)
                .bind(&ev_hash)
                .bind(deleted)
                .bind(if deleted { "deleted" } else { "active" })
                .execute(&mut *tx)
                .await
                .map_err(|e| map_sqlx_err("ingest_batch upsert source_messages", e))?;

                if written.rows_affected() != 1 {
                    return Err(DomainError::Conflict(
                        "source message changed during ingestion".into(),
                    ));
                }
            }

            sqlx::query(
                r#"
                INSERT INTO source_events (
                    id, user_id, workspace_id, integration_id, external_event_id,
                    source_message_id, source_revision, stream_id, sequence_num,
                    event_type, payload_hash, payload, conversation_id,
                    processing_conversation_id, processing_skipped, operation_id, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13, $13='', '', NOW(), NOW())
                "#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(user_id)
            .bind(&workspace_id)
            .bind(&batch.integration_id)
            .bind(&ev.event_id)
            .bind(&msg_row_id)
            .bind(ev.source_revision)
            .bind(&actual_stream_id)
            .bind(seq)
            .bind(&ev.event_type)
            .bind(&ev_hash)
            .bind(&ev_payload)
            .bind(&conversation_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("ingest_batch insert source_events", e))?;

            acceptances.push(EventAcceptance {
                conversation_id,
                event_id: ev.event_id.clone(),
                message_id: msg_row_id,
                status: "accepted".into(),
                sequence: seq,
            });
        }

        windows::persist(&mut tx, user_id, &workspace_id, &actual_stream_id, &plan).await?;
        if !changed_sources.is_empty() {
            // Keep the documents and history for audit while blocking online
            // retrieval in this same transaction. Ignore superseded links.
            sqlx::query(
                r#"
                UPDATE memory_nodes n
                SET access_status = 'source_invalidated', revision = n.revision + 1, updated_at = NOW()
                FROM memory_source_dependencies d
                WHERE d.user_id = $1 AND d.workspace_id = $2 AND d.source_message_id = ANY($3)
                  AND n.user_id = d.user_id AND n.workspace_id = d.workspace_id AND n.id = d.node_id
                  AND n.access_status <> 'source_invalidated'
                  AND n.source_refs @> jsonb_build_array(jsonb_build_object(
                      'message_id', d.source_message_id, 'revision', d.source_revision))
                "#,
            )
            .bind(user_id)
            .bind(&workspace_id)
            .bind(&changed_sources)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("invalidate source dependents", e))?;
        }

        sqlx::query(
            "UPDATE memory_streams SET accepted_sequence = $2, current_conversation_id=$3, updated_at = NOW() WHERE id = $1",
        )
        .bind(&actual_stream_id)
        .bind(accepted_seq)
        .bind(&plan.current)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("ingest_batch update stream sequence", e))?;

        first_seq = first_seq.min(accepted_seq);
        let receipt_id = Uuid::new_v4().to_string();
        let events_json = serde_json::to_value(&acceptances).unwrap_or_else(|_| json!([]));
        sqlx::query(
            r#"
            INSERT INTO ingestion_receipts (
                id, user_id, workspace_id, partition_id, stream_id, idempotency_key,
                payload_hash, first_sequence, last_sequence, events, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW())
            "#,
        )
        .bind(&receipt_id)
        .bind(user_id)
        .bind(&workspace_id)
        .bind(&batch.partition_id)
        .bind(&actual_stream_id)
        .bind(&idem_key)
        .bind(&payload_hash)
        .bind(first_seq)
        .bind(accepted_seq)
        .bind(&events_json)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("ingest_batch insert receipt", e))?;

        progress::advance(&mut tx, &actual_stream_id, &generation_id).await?;
        let receipt = progress::lookup(
            &mut tx,
            user_id,
            &workspace_id,
            &receipt_id,
            &batch.partition_id,
            Some(observer.agent_id),
        )
        .await?
        .ok_or(DomainError::AccessConflict)?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("ingest_batch commit", e))?;
        Ok(receipt)
    }

    async fn get_receipt(
        &self,
        access: &memstation_domain::AccessContext,
        receipt_id: &str,
    ) -> DomainResult<Option<IngestionReceipt>> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| map_sqlx_err("get_receipt acquire", e))?;
        progress::lookup(
            &mut conn,
            &access.user_id,
            &access.workspace_id,
            receipt_id,
            &access.partition_id,
            (!access.is_admin).then_some(access.agent_id.as_str()),
        )
        .await
    }

    async fn list_receipts(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<IngestionReceipt>> {
        let rows = sqlx::query(progress::RECEIPTS)
            .bind(&access.user_id)
            .bind(&access.workspace_id)
            .bind(None::<&str>)
            .bind(if limit == 0 { 50 } else { limit as i64 })
            .bind(&access.partition_id)
            .bind((!access.is_admin).then_some(access.agent_id.as_str()))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_receipts", e))?;
        rows.iter().map(progress::receipt).collect()
    }

    async fn open_or_get_window(
        &self,
        observer: crate::Observer<'_>,
        input: WindowInput,
    ) -> DomainResult<ConversationWindow> {
        let user_id = observer.user_id;
        let workspace_id = &input.workspace_id;
        let stream_id = ingestion::stream_id(
            user_id,
            workspace_id,
            &input.integration_id,
            &input.external_space_id,
            &input.thread_id,
            &input.partition_id,
        );
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("begin observed window", e))?;
        windows::grant(
            &mut tx,
            observer,
            workspace_id,
            &input.integration_id,
            &input.external_space_id,
            &input.partition_id,
            &[],
        )
        .await?;
        let row=sqlx::query(
            "INSERT INTO memory_streams(id,user_id,workspace_id,integration_id,external_space_id,thread_id,partition_id)
            VALUES ($1,$2,$3,$4,$5,$6,$7)
            ON CONFLICT(user_id,workspace_id,integration_id,external_space_id,thread_id,partition_id)
            DO UPDATE SET updated_at=memory_streams.updated_at
            RETURNING id,current_conversation_id"
        ).bind(&stream_id).bind(user_id).bind(workspace_id).bind(&input.integration_id)
            .bind(&input.external_space_id).bind(&input.thread_id).bind(&input.partition_id)
            .fetch_one(&mut *tx).await.map_err(|e|map_sqlx_err("open observed stream",e))?;
        let stream: String = get_col(&row, "id")?;
        let mut plan = windows::load(
            &mut tx,
            user_id,
            workspace_id,
            &stream,
            get_col(&row, "current_conversation_id")?,
            &[],
        )
        .await?;
        let view = plan.open(observer).view(workspace_id, &stream);
        windows::persist(&mut tx, user_id, workspace_id, &stream, &plan).await?;
        sqlx::query("UPDATE memory_streams SET current_conversation_id=$2 WHERE id=$1")
            .bind(&stream)
            .bind(&view.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("set current observed window", e))?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("commit observed window", e))?;
        Ok(view)
    }

    async fn observed_window(
        &self,
        observer: crate::Observer<'_>,
        workspace_id: &str,
        window_id: &str,
    ) -> DomainResult<ConversationWindow> {
        let row=sqlx::query(
            "SELECT c.write_revision,c.finalize_status,c.partition_id,c.ingestion_stream_id
             FROM conversations c JOIN memory_streams s
                ON c.ingestion_stream_id=s.id AND c.user_id=s.user_id AND c.workspace_id=s.workspace_id
             JOIN integration_agent_grants g
                ON g.integration_id=s.integration_id AND g.user_id=s.user_id AND g.workspace_id=s.workspace_id
             JOIN integrations i ON i.user_id=s.user_id AND i.id=s.integration_id
             WHERE c.user_id=$1 AND c.workspace_id=$2 AND c.id=$3 AND g.agent_id=$4
                AND i.status='active' AND jsonb_array_length(g.allowed_event_types)>0"
        ).bind(observer.user_id).bind(workspace_id).bind(window_id).bind(observer.agent_id)
            .fetch_optional(&self.pool).await.map_err(|e|map_sqlx_err("get observed window",e))?
            .ok_or(DomainError::AccessNotFound)?;
        Ok(ConversationWindow {
            id: window_id.into(),
            workspace_id: workspace_id.into(),
            stream_id: get_col(&row, "ingestion_stream_id")?,
            partition_id: get_col(&row, "partition_id")?,
            revision: get_col(&row, "write_revision")?,
            status: get_col(&row, "finalize_status")?,
        })
    }

    async fn get_source_record(
        &self,
        access: &memstation_domain::AccessContext,
        source_id: &str,
    ) -> DomainResult<Option<SourceRecord>> {
        let row = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, integration_id, revision,
                   speaker_actor_id, parts, reply_to, occurred_at
            FROM source_messages
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3 AND partition_id=$4 AND tombstoned = FALSE AND content_status = 'active'
            "#,
        )
        .bind(&access.user_id)
        .bind(&access.workspace_id)
        .bind(source_id).bind(&access.partition_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_source_record", e))?;

        match row {
            Some(r) => {
                let parts_val: Value = get_col(&r, "parts")?;
                let reply_val: Option<Value> = get_col(&r, "reply_to")?;
                Ok(Some(SourceRecord {
                    id: get_col(&r, "id")?,
                    workspace_id: get_col(&r, "workspace_id")?,
                    partition_id: get_col(&r, "partition_id")?,
                    integration_id: get_col(&r, "integration_id")?,
                    revision: get_col(&r, "revision")?,
                    speaker_actor_id: get_col(&r, "speaker_actor_id")?,
                    parts: decode_json(parts_val),
                    reply_to: reply_val.and_then(|v| serde_json::from_value(v).ok()),
                    occurred_at: get_col(&r, "occurred_at")?,
                }))
            }
            None => Ok(None),
        }
    }

    async fn list_source_records(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<SourceRecord>> {
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, integration_id, revision,
                   speaker_actor_id, parts, reply_to, occurred_at
            FROM source_messages
            WHERE user_id = $1 AND workspace_id = $2 AND partition_id=$4 AND tombstoned = FALSE AND content_status = 'active'
            ORDER BY occurred_at DESC
            LIMIT $3
            "#,
        )
        .bind(&access.user_id)
        .bind(&access.workspace_id)
        .bind(limit).bind(&access.partition_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_source_records", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let parts_val: Value = get_col(&r, "parts")?;
            let reply_val: Option<Value> = get_col(&r, "reply_to")?;
            out.push(SourceRecord {
                id: get_col(&r, "id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                partition_id: get_col(&r, "partition_id")?,
                integration_id: get_col(&r, "integration_id")?,
                revision: get_col(&r, "revision")?,
                speaker_actor_id: get_col(&r, "speaker_actor_id")?,
                parts: decode_json(parts_val),
                reply_to: reply_val.and_then(|v| serde_json::from_value(v).ok()),
                occurred_at: get_col(&r, "occurred_at")?,
            });
        }
        Ok(out)
    }

    async fn list_stream_watermarks(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<StreamWatermark>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT id, partition_id, generation_id, accepted_sequence, indexed_sequence
            FROM memory_streams
            WHERE user_id = $1 AND workspace_id = $2
            ORDER BY id ASC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_stream_watermarks", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(StreamWatermark {
                stream_id: get_col(&r, "id")?,
                partition_id: get_col(&r, "partition_id")?,
                generation_id: get_col(&r, "generation_id")?,
                accepted: get_col(&r, "accepted_sequence")?,
                indexed: get_col(&r, "indexed_sequence")?,
            });
        }
        Ok(out)
    }

    async fn upsert_memory_job(&self, mut job: MemoryJob) -> DomainResult<MemoryJob> {
        if job.id.is_empty() {
            job.id = Uuid::new_v4().to_string();
        }
        if job.queue.is_empty() {
            job.queue = "default".into();
        }
        job.workspace_id = resolve_workspace(&job.user_id, &job.workspace_id);

        sqlx::query(
            r#"
            INSERT INTO memory_jobs (
                id, user_id, workspace_id, partition_id, conversation_id, generation_id,
                queue, operation_id, task_type, status, attempt, failure_code,
                next_retry_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                status = EXCLUDED.status,
                attempt = EXCLUDED.attempt,
                failure_code = EXCLUDED.failure_code,
                next_retry_at = EXCLUDED.next_retry_at,
                generation_id = EXCLUDED.generation_id,
                queue = EXCLUDED.queue,
                operation_id = EXCLUDED.operation_id,
                updated_at = NOW()
            "#,
        )
        .bind(&job.id)
        .bind(&job.user_id)
        .bind(&job.workspace_id)
        .bind(&job.partition_id)
        .bind(&job.conversation_id)
        .bind(&job.generation_id)
        .bind(&job.queue)
        .bind(&job.operation_id)
        .bind(&job.task_type)
        .bind(&job.status)
        .bind(job.attempt)
        .bind(&job.failure_code)
        .bind(job.next_retry_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_memory_job", e))?;

        Ok(job)
    }

    async fn list_memory_jobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryJob>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let status_filter = status.unwrap_or_default();

        let rows = sqlx::query(
            r#"
            SELECT id, queue, operation_id, user_id, workspace_id, partition_id,
                   conversation_id, generation_id, task_type, status, attempt,
                   failure_code, next_retry_at
            FROM memory_jobs
            WHERE user_id = $1 AND workspace_id = $2
              AND ($3 = '' OR status = $3)
            ORDER BY updated_at DESC, id ASC
            LIMIT $4
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(status_filter)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_memory_jobs", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(MemoryJob {
                id: get_col(&r, "id")?,
                queue: get_col(&r, "queue")?,
                operation_id: get_col(&r, "operation_id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                partition_id: get_col(&r, "partition_id")?,
                conversation_id: get_col(&r, "conversation_id")?,
                task_type: get_col(&r, "task_type")?,
                status: get_col(&r, "status")?,
                attempt: get_col(&r, "attempt")?,
                failure_code: get_col(&r, "failure_code")?,
                next_retry_at: get_col(&r, "next_retry_at")?,
                generation_id: get_col(&r, "generation_id")?,
            });
        }
        Ok(out)
    }
}
