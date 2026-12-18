use super::*;
use crate::IngestionStep;
use crate::ingestion::progress::Progress;
use sqlx::PgConnection;
use sqlx::types::Json;

/// The caller owns the stream row lock. Rows without a recorded processing
/// target (e.g. an interrupted import) cannot be mistaken for skipped work.
pub(super) async fn advance(
    conn: &mut PgConnection,
    stream: &str,
    generation: &str,
) -> DomainResult<()> {
    sqlx::query(
        "UPDATE memory_streams s SET
            generation_id=$2,
            indexed_sequence=COALESCE((
                SELECT e.sequence_num-1 FROM source_events e
                LEFT JOIN conversations c ON c.user_id=e.user_id AND c.workspace_id=e.workspace_id
                  AND c.id=e.processing_conversation_id AND c.ingestion_stream_id=e.stream_id
                WHERE e.stream_id=s.id AND e.sequence_num>
                  CASE WHEN s.generation_id=$2 THEN s.indexed_sequence ELSE 0 END
                  AND NOT e.processing_skipped AND (
                    c.finalize_status='invalidated' OR
                    c.ingestion_progress->>'generation' IS DISTINCT FROM $2 OR
                    c.ingestion_progress->>'complete' IS DISTINCT FROM 'true')
                ORDER BY e.sequence_num LIMIT 1
            ),s.accepted_sequence)
         WHERE s.id=$1",
    )
    .bind(stream)
    .bind(generation)
    .execute(conn)
    .await
    .map_err(|e| map_sqlx_err("advance contiguous ingestion prefix", e))?;
    Ok(())
}

pub(super) async fn record(store: &PostgresStore, step: IngestionStep<'_>) -> DomainResult<()> {
    let mut tx = store
        .pool
        .begin()
        .await
        .map_err(|e| map_sqlx_err("begin worker progress", e))?;
    let staging = matches!(step.outcome, crate::IngestionOutcome::Rebuilt(_));
    let absent = || {
        if staging {
            Err(DomainError::MemoryTaskObsolete)
        } else {
            Ok(())
        }
    };
    // Same lock order as observe: stream, then the actual conversation.
    let row = sqlx::query(
        "SELECT s.id,c.id AS window_id FROM conversations c
         JOIN memory_streams s ON s.id=c.ingestion_stream_id
            AND s.workspace_id=c.workspace_id AND s.user_id=c.user_id
         WHERE c.user_id=$1 AND c.workspace_id=$2 AND
             c.id=CASE WHEN $4='' THEN $3 ELSE (
                SELECT source_conversation_id FROM memory_nodes n
                WHERE n.user_id=$1 AND n.workspace_id=$2 AND n.id=$4 AND n.access_status='active'
                    AND n.generation_id=$5
             ) END
         FOR UPDATE OF s",
    )
    .bind(step.user_id)
    .bind(step.workspace_id)
    .bind(step.conversation_id)
    .bind(step.node_id)
    .bind(step.generation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| map_sqlx_err("lock processing stream", e))?;
    let Some(row) = row else { return absent() };
    let stream: String = get_col(&row, "id")?;
    let window: String = get_col(&row, "window_id")?;
    let active: Option<String> = sqlx::query_scalar(
        "SELECT generation_id FROM memory_generations
         WHERE user_id=$1 AND workspace_id=$2 AND
            CASE WHEN $3 THEN generation_id=$4 AND NOT is_active AND status='building' ELSE is_active END
         FOR SHARE",
    )
    .bind(step.user_id)
    .bind(step.workspace_id)
    .bind(staging)
    .bind(step.generation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| map_sqlx_err("check ingestion generation", e))?;
    let generation = active.as_deref().unwrap_or_default();
    if !step.generation_id.is_empty() && generation != step.generation_id {
        return absent();
    }
    let row = sqlx::query(
        "SELECT ingestion_progress,summary_status,analysis_status FROM conversations
         WHERE user_id=$1 AND workspace_id=$2 AND id=$3 AND ingestion_stream_id=$4
            AND finalize_status NOT IN ('active','invalidated') FOR UPDATE",
    )
    .bind(step.user_id)
    .bind(step.workspace_id)
    .bind(&window)
    .bind(&stream)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| map_sqlx_err("lock active observed progress", e))?;
    let Some(row) = row else { return absent() };
    let Json(mut progress): Json<Progress> = get_col(&row, "ingestion_progress")?;
    let nodes: Vec<(String, i64, bool)> = sqlx::query_as(
        "SELECT id,revision,node_type='segment' FROM memory_nodes
         WHERE user_id=$1 AND workspace_id=$2 AND source_conversation_id=$3
            AND generation_id=$4 AND access_status='active' ORDER BY id FOR SHARE",
    )
    .bind(step.user_id)
    .bind(step.workspace_id)
    .bind(&window)
    .bind(generation)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| map_sqlx_err("list window index requirements", e))?;
    progress.record(
        step,
        generation,
        &get_col::<String>(&row, "summary_status")?,
        &get_col::<String>(&row, "analysis_status")?,
        &nodes,
    )?;
    sqlx::query("UPDATE conversations SET ingestion_progress=$2 WHERE id=$1")
        .bind(&window)
        .bind(Json(&progress))
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("save ingestion progress", e))?;
    if !staging {
        advance(&mut tx, &stream, generation).await?;
    }
    tx.commit()
        .await
        .map_err(|e| map_sqlx_err("commit worker progress", e))
}

/// Activation runs under the stream and generation locks. Only a revision set
/// already acknowledged by the vector store can advance an indexed prefix.
pub(in crate::postgres) async fn activate(
    conn: &mut PgConnection,
    user: &str,
    ws: &str,
    generation: &str,
    streams: &[String],
) -> DomainResult<()> {
    if streams.is_empty() {
        return Ok(());
    }
    let windows: Vec<(String, Json<Progress>)> = sqlx::query_as(
        "SELECT id,ingestion_progress FROM conversations
         WHERE user_id=$1 AND workspace_id=$2 AND ingestion_stream_id=ANY($3)
           AND finalize_status NOT IN ('active','invalidated')
         ORDER BY id FOR UPDATE",
    )
    .bind(user)
    .bind(ws)
    .bind(streams)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| map_sqlx_err("lock observed windows for activation", e))?;
    if !windows.is_empty() {
        let ids = windows
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>();
        let records: Vec<(String, String, i64, bool)> = sqlx::query_as(
            "SELECT source_conversation_id,id,revision,node_type='segment' FROM memory_nodes
             WHERE user_id=$1 AND workspace_id=$2 AND generation_id=$3
               AND source_conversation_id=ANY($4) AND access_status='active'
             ORDER BY id FOR SHARE",
        )
        .bind(user)
        .bind(ws)
        .bind(generation)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("recheck window node revisions", e))?;
        let mut nodes = std::collections::HashMap::<String, Vec<_>>::new();
        for (window, id, rev, segment) in records {
            nodes.entry(window).or_default().push((id, rev, segment));
        }
        let mut updated = std::collections::BTreeMap::new();
        for (id, Json(mut progress)) in windows {
            progress.activate(generation, nodes.get(&id).map_or(&[], Vec::as_slice))?;
            updated.insert(id, progress);
        }
        sqlx::query(
            "UPDATE conversations c SET ingestion_progress=v.value
                     FROM jsonb_each($3) v WHERE c.id=v.key AND c.user_id=$1 AND c.workspace_id=$2",
        )
        .bind(user)
        .bind(ws)
        .bind(Json(&updated))
        .execute(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("activate verified window indexes", e))?;
    }
    for stream in streams {
        advance(conn, stream, generation).await?;
    }
    Ok(())
}

pub(super) fn receipt(row: &sqlx::postgres::PgRow) -> DomainResult<IngestionReceipt> {
    let mut r = IngestionReceipt {
        id: get_col(row, "id")?,
        workspace_id: get_col(row, "workspace_id")?,
        stream_id: get_col(row, "stream_id")?,
        partition_id: get_col(row, "partition_id")?,
        generation_id: get_col(row, "generation_id")?,
        accepted_sequence: get_col(row, "last_sequence")?,
        indexed_sequence: get_col(row, "indexed_sequence")?,
        events: get_col::<Json<Vec<EventAcceptance>>>(row, "events")?.0,
        status: "accepted".into(),
        stage: "ingested".into(),
        ..Default::default()
    };
    let progress: Option<Json<Progress>> = get_col(row, "ingestion_progress")?;
    progress.map(|Json(p)| p).unwrap_or_default().apply(&mut r);
    Ok(r)
}

pub(super) async fn lookup(
    conn: &mut PgConnection,
    user: &str,
    ws: &str,
    id: &str,
    partition: &str,
    agent: Option<&str>,
) -> DomainResult<Option<IngestionReceipt>> {
    let row = sqlx::query(RECEIPTS)
        .bind(user)
        .bind(ws)
        .bind(id)
        .bind(1_i64)
        .bind(partition)
        .bind(agent)
        .fetch_optional(conn)
        .await
        .map_err(|e| map_sqlx_err("get_receipt", e))?;
    row.as_ref().map(receipt).transpose()
}

pub(super) const RECEIPTS:&str=
    "SELECT r.id,r.workspace_id,r.stream_id,r.partition_id,r.last_sequence,r.events,
            s.indexed_sequence,s.generation_id,c.ingestion_progress
     FROM ingestion_receipts r
     JOIN memory_streams s ON s.id=r.stream_id AND s.user_id=r.user_id AND s.workspace_id=r.workspace_id
     LEFT JOIN source_events e ON e.stream_id=s.id AND e.sequence_num=s.indexed_sequence+1
     LEFT JOIN conversations c ON c.id=e.processing_conversation_id AND c.ingestion_stream_id=s.id
     WHERE r.user_id=$1 AND r.workspace_id=$2 AND ($3::text IS NULL OR r.id=$3)
        AND r.partition_id=$5 AND s.partition_id=$5
        AND ($6::text IS NULL OR EXISTS (
            SELECT 1 FROM integration_agent_grants g
            JOIN integrations i ON i.user_id=g.user_id AND i.id=g.integration_id
            JOIN agents a ON a.user_id=g.user_id AND a.id=g.agent_id
            WHERE g.user_id=s.user_id AND g.workspace_id=s.workspace_id AND g.integration_id=s.integration_id
                AND g.agent_id=$6 AND a.status='active' AND i.status='active' AND jsonb_array_length(g.allowed_event_types)>0
        ))
     ORDER BY r.created_at DESC LIMIT $4";
