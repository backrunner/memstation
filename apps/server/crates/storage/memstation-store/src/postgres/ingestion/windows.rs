use super::*;
use crate::Observer;
use crate::ingestion::windows::{Entry, Link, Window, Windows};
use crate::postgres::conversation::decode_message;
use memstation_domain::SourceEvent;
use sqlx::PgConnection;

pub(super) async fn grant(
    conn: &mut PgConnection,
    observer: Observer<'_>,
    ws: &str,
    integration: &str,
    space: &str,
    partition: &str,
    events: &[SourceEvent],
) -> DomainResult<String> {
    let row=sqlx::query(
        "SELECT i.identity_namespace_id, g.allowed_event_types
         FROM workspace_sources s
         JOIN integrations i ON i.id=s.integration_id AND i.user_id=s.user_id
         JOIN integration_agent_grants g ON g.user_id=s.user_id AND g.workspace_id=s.workspace_id
             AND g.integration_id=s.integration_id
         JOIN agents a ON a.user_id=g.user_id AND a.id=g.agent_id
         WHERE s.user_id=$1 AND s.workspace_id=$2 AND s.integration_id=$3
             AND s.external_space_id=$4 AND g.agent_id=$5 AND a.status='active' AND i.status='active'
         FOR SHARE OF s, i, g, a"
    ).bind(observer.user_id).bind(ws).bind(integration).bind(space).bind(observer.agent_id)
        .fetch_optional(conn).await.map_err(|e|map_sqlx_err("lock observation grant",e))?
        .ok_or(DomainError::AccessDenied)?;
    let allowed: sqlx::types::Json<Vec<String>> = get_col(&row, "allowed_event_types")?;
    ingestion::authorize(observer, partition, &allowed, events)?;
    get_col(&row, "identity_namespace_id")
}

pub(super) async fn observe_actor(
    conn: &mut PgConnection,
    user: &str,
    ws: &str,
    namespace: &str,
    who: Option<&memstation_domain::SourceSpeaker>,
    known: &mut std::collections::HashMap<String, String>,
) -> DomainResult<String> {
    let Some(actor) = ingestion::actor(user, namespace, who)? else {
        return Ok(String::new());
    };
    if let Some(kind) = known.get(&actor.id) {
        return if *kind == actor.kind {
            Ok(actor.id)
        } else {
            Err(DomainError::AccessDenied)
        };
    }
    let external = &who.ok_or(DomainError::AccessDenied)?.external_id;
    let written=sqlx::query(
        "WITH matched AS (
             INSERT INTO actors(id,user_id,kind,display_name) VALUES ($1,$2,$3,$4)
             ON CONFLICT (id) DO UPDATE SET status=actors.status
             WHERE actors.user_id=EXCLUDED.user_id AND actors.kind=EXCLUDED.kind AND actors.status='active'
             RETURNING id,user_id
         ), identity_row AS (
             INSERT INTO actor_identities(id,user_id,identity_namespace_id,external_actor_id,actor_id)
             SELECT gen_random_uuid()::text,user_id,$5,$6,id FROM matched
             ON CONFLICT(user_id,identity_namespace_id,external_actor_id) DO UPDATE
             SET actor_id=actor_identities.actor_id WHERE actor_identities.actor_id=EXCLUDED.actor_id
             RETURNING actor_id,user_id
         )
         INSERT INTO workspace_members(id,user_id,workspace_id,actor_id,display_name)
         SELECT gen_random_uuid()::text,user_id,$7,actor_id,$4 FROM identity_row
         ON CONFLICT(user_id,workspace_id,actor_id) DO UPDATE SET status=workspace_members.status
         WHERE workspace_members.status='active'"
    ).bind(&actor.id).bind(user).bind(&actor.kind).bind(&actor.display_name)
        .bind(namespace).bind(external).bind(ws).execute(conn).await
        .map_err(|e|map_sqlx_err("observe external identity",e))?;
    if written.rows_affected() != 1 {
        return Err(DomainError::AccessDenied);
    }
    known.insert(actor.id.clone(), actor.kind);
    Ok(actor.id)
}

/// Hold the stream lock before the affected conversations. No historical
/// stream scan or reconstruction from provider metadata is necessary.
pub(super) async fn load(
    conn: &mut PgConnection,
    user: &str,
    workspace: &str,
    stream: &str,
    current: String,
    source_ids: &[String],
) -> DomainResult<Windows> {
    let mut plan = Windows::new(current);
    let rows = sqlx::query(
        "SELECT c.id,c.agent_id,c.write_revision,c.finalize_status
         FROM conversations c
         WHERE c.user_id=$1 AND c.workspace_id=$2 AND c.ingestion_stream_id=$3
             AND c.finalize_status <> 'invalidated'
             AND (c.id=$4 OR c.id IN (
                 SELECT conversation_id FROM ingestion_window_sources
                 WHERE user_id=$1 AND workspace_id=$2 AND source_message_id=ANY($5)))
         ORDER BY c.id FOR UPDATE OF c",
    )
    .bind(user)
    .bind(workspace)
    .bind(stream)
    .bind(&plan.current)
    .bind(source_ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| map_sqlx_err("lock observed windows", e))?;
    if rows.is_empty() {
        return Ok(plan);
    }
    for row in rows {
        let id: String = get_col(&row, "id")?;
        let status: String = get_col(&row, "finalize_status")?;
        let win = Window::loaded(
            id.clone(),
            get_col(&row, "agent_id")?,
            get_col(&row, "write_revision")?,
            status == "active",
        );
        plan.rows.insert(id, win);
    }
    let ids: Vec<_> = plan.rows.keys().collect();
    let rows = sqlx::query(
        "SELECT l.conversation_id,l.sequence_num,l.source_message_id,l.source_revision,
            s.speaker_actor_id, jsonb_array_length(s.parts) AS part_count,
            m.role,m.content_blocks,COALESCE(m.text_content,'') AS text_content,
            m.tool_calls,m.tool_result,m.provider_payload,m.message_source
         FROM ingestion_window_sources l
         JOIN source_messages s ON s.user_id=l.user_id AND s.workspace_id=l.workspace_id
            AND s.id=l.source_message_id AND s.stream_id=$3
         JOIN messages m ON m.user_id=l.user_id AND m.workspace_id=l.workspace_id
            AND m.conversation_id=l.conversation_id AND m.sequence_num=l.sequence_num
         WHERE l.user_id=$1 AND l.workspace_id=$2 AND l.conversation_id=ANY($4)
         ORDER BY l.conversation_id,l.sequence_num",
    )
    .bind(user)
    .bind(workspace)
    .bind(stream)
    .bind(&ids)
    .fetch_all(conn)
    .await
    .map_err(|e| map_sqlx_err("load observed messages", e))?;
    for row in rows {
        let id: String = get_col(&row, "conversation_id")?;
        let win = plan.rows.get_mut(&id).ok_or(DomainError::AccessConflict)?;
        let item = Entry {
            link: Link {
                message_id: get_col(&row, "source_message_id")?,
                revision: get_col(&row, "source_revision")?,
                parts: get_col(&row, "part_count")?,
                speaker: get_col(&row, "speaker_actor_id")?,
            },
            message: decode_message(&row)?,
        };
        if get_col::<i32>(&row, "sequence_num")? != win.entries.len() as i32 + 1
            || item
                .message
                .source
                .as_ref()
                .is_none_or(|s| s.message_id != item.link.message_id)
        {
            return Err(DomainError::AccessConflict);
        }
        win.restore(item)?;
    }
    Ok(plan)
}

/// Append payloads and their immutable revisions in the same transaction as
/// source acceptance. Only the work pointer moves during repairs.
pub(super) async fn persist(
    conn: &mut PgConnection,
    user: &str,
    workspace: &str,
    stream: &str,
    plan: &Windows,
) -> DomainResult<()> {
    let mut retired = Vec::new();
    for win in plan.rows.values().filter(|w| w.changed()) {
        let row = win.record(user, workspace, stream);
        let meta = serde_json::to_value(&row.metadata).map_err(|_| DomainError::AccessConflict)?;
        let written = sqlx::query(
            "INSERT INTO conversations(id,user_id,workspace_id,agent_id,context_mode,
                ingestion_stream_id,write_revision,finalize_status,request_format,metadata)
             VALUES($1,$2,$3,$4,'observed',$5,$6,$7,$8,$9)
             ON CONFLICT (id) DO UPDATE SET
                write_revision=EXCLUDED.write_revision,finalize_status=EXCLUDED.finalize_status,
                updated_at=NOW()
             WHERE NOT $10 AND conversations.user_id=$2 AND conversations.workspace_id=$3
                AND conversations.ingestion_stream_id=$5 AND conversations.agent_id=$4",
        )
        .bind(&win.id)
        .bind(user)
        .bind(workspace)
        .bind(&win.agent)
        .bind(stream)
        .bind(win.revision)
        .bind(&row.finalize_status)
        .bind(row.request_format.as_str())
        .bind(&meta)
        .bind(win.new)
        .execute(&mut *conn)
        .await
        .map_err(|e| map_sqlx_err("write observed conversation", e))?;
        if written.rows_affected() != 1 {
            return Err(DomainError::AccessConflict);
        }
        if win.retired {
            retired.push(win.id.clone());
        }
        for (index, item) in win.entries.iter().enumerate().skip(win.start) {
            let seq = index as i32 + 1;
            PostgresStore::write_message(conn, &row, workspace, seq, &item.message).await?;
            sqlx::query(
                "INSERT INTO ingestion_window_sources(id,user_id,workspace_id,conversation_id,
                    source_message_id,source_revision,sequence_num)
                 VALUES(gen_random_uuid()::text,$1,$2,$3,$4,$5,$6)",
            )
            .bind(user)
            .bind(workspace)
            .bind(&win.id)
            .bind(&item.link.message_id)
            .bind(item.link.revision)
            .bind(seq)
            .execute(&mut *conn)
            .await
            .map_err(|e| map_sqlx_err("link observed source", e))?;
        }
        if let Some(event) = win.outbox(user, workspace) {
            PostgresStore::write_finalization(conn, event).await?;
        }
    }
    if !retired.is_empty() {
        sqlx::query(
            "UPDATE memory_nodes SET access_status='source_invalidated',revision=revision+1,updated_at=NOW()
             WHERE user_id=$1 AND workspace_id=$2 AND source_conversation_id=ANY($3)
                AND access_status<>'source_invalidated'"
        ).bind(user).bind(workspace).bind(&retired).execute(&mut *conn).await
            .map_err(|e| map_sqlx_err("retire observed documents", e))?;
        sqlx::query(
            "UPDATE memory_source_snapshots SET content_status='source_invalidated',updated_at=NOW()
            WHERE user_id=$1 AND workspace_id=$2 AND conversation_id=ANY($3) AND content_status='active'"
        ).bind(user).bind(workspace).bind(&retired).execute(&mut *conn).await
            .map_err(|e|map_sqlx_err("retire observed snapshot",e))?;
        let (sources, windows): (Vec<_>, Vec<_>) = plan
            .rows
            .values()
            .filter(|w| !w.retired)
            .flat_map(|w| {
                w.entries
                    .iter()
                    .map(move |item| (item.link.message_id.as_str(), w.id.as_str()))
            })
            .unzip();
        sqlx::query(
            "WITH affected AS (
                SELECT e.id,w.replacement
                FROM source_events e LEFT JOIN unnest($5::text[],$6::text[]) AS w(message_id,replacement)
                    ON w.message_id=e.source_message_id
                WHERE e.user_id=$1 AND e.workspace_id=$2 AND e.stream_id=$3
                    AND e.processing_conversation_id=ANY($4)
             )
             UPDATE source_events e SET processing_conversation_id=COALESCE(a.replacement,''),
                processing_skipped=a.replacement IS NULL,updated_at=NOW()
             FROM affected a WHERE e.id=a.id"
        ).bind(user).bind(workspace).bind(stream).bind(&retired).bind(&sources).bind(&windows)
            .execute(&mut *conn).await.map_err(|e|map_sqlx_err("retarget invalidated event work",e))?;
    }
    Ok(())
}
