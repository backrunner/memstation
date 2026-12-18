use async_trait::async_trait;
use memstation_domain::{
    CandidateInput, DomainError, DomainResult, ForgetSelector, MemoryCandidate,
    MemoryControlOverview, MemoryOperation, MemoryPublication, PublicationInput, SourceSummary,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::MemoryTombstone;
use crate::postgres::{PostgresStore, decode_json, get_col, map_sqlx_err, resolve_workspace};
use crate::traits::{IdentityRepository, IngestionRepository, LifecycleRepository};

fn decode_candidate(r: &sqlx::postgres::PgRow) -> DomainResult<MemoryCandidate> {
    let subjects: Value = get_col(r, "subject_actor_ids")?;
    let refs: Value = get_col(r, "source_refs")?;
    Ok(MemoryCandidate {
        id: get_col(r, "id")?,
        workspace_id: get_col(r, "workspace_id")?,
        partition_id: get_col(r, "partition_id")?,
        agent_id: get_col(r, "agent_id")?,
        kind: get_col(r, "kind")?,
        content: get_col(r, "content")?,
        subject_actor_ids: decode_json(subjects),
        source_refs: decode_json(refs),
        origin: get_col(r, "origin")?,
        status: get_col(r, "status")?,
        revision: get_col(r, "revision")?,
        target_node_id: get_col(r, "target_node_id")?,
        target_revision: get_col(r, "target_revision")?,
        result_node_id: get_col(r, "result_node_id")?,
        created_at: get_col(r, "created_at")?,
        updated_at: get_col(r, "updated_at")?,
    })
}

fn decode_operation(r: &sqlx::postgres::PgRow) -> DomainResult<MemoryOperation> {
    let result_val: Value = get_col(r, "result")?;
    let result = match result_val {
        Value::Object(ref m) if m.is_empty() => None,
        Value::Null => None,
        other => Some(other),
    };
    Ok(MemoryOperation {
        id: get_col(r, "id")?,
        workspace_id: get_col(r, "workspace_id")?,
        partition_id: get_col(r, "partition_id")?,
        kind: get_col(r, "kind")?,
        status: get_col(r, "status")?,
        revision: get_col(r, "revision")?,
        read_blocked: get_col(r, "read_blocked")?,
        online_cleaned: get_col(r, "online_cleaned")?,
        journal_persisted: get_col(r, "journal_persisted")?,
        backup_status: get_col(r, "backup_status")?,
        failure_code: get_col(r, "failure_code")?,
        result,
        expires_at: get_col(r, "expires_at")?,
        created_at: get_col(r, "created_at")?,
        updated_at: get_col(r, "updated_at")?,
    })
}

fn decode_publication(r: &sqlx::postgres::PgRow) -> DomainResult<MemoryPublication> {
    Ok(MemoryPublication {
        id: get_col(r, "id")?,
        source_workspace_id: get_col(r, "source_workspace_id")?,
        source_node_id: get_col(r, "source_node_id")?,
        source_revision: get_col(r, "source_revision")?,
        target_workspace_id: get_col(r, "target_workspace_id")?,
        target_partition_id: get_col(r, "target_partition_id")?,
        target_node_id: get_col(r, "target_node_id")?,
        status: get_col(r, "status")?,
        revision: get_col(r, "revision")?,
        operation_id: get_col(r, "retraction_operation_id")?,
    })
}

#[async_trait]
impl LifecycleRepository for PostgresStore {
    async fn create_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
        origin: &str,
        input: CandidateInput,
    ) -> DomainResult<MemoryCandidate> {
        let ws = resolve_workspace(user_id, workspace_id);
        let id = Uuid::new_v4().to_string();
        let subjects = serde_json::to_value(&input.subject_actor_ids).unwrap_or_else(|_| json!([]));
        let refs = serde_json::to_value(&input.source_refs).unwrap_or_else(|_| json!([]));

        let row = sqlx::query(
            r#"
            INSERT INTO memory_candidates (
                id, user_id, workspace_id, partition_id, agent_id, kind, content,
                subject_actor_ids, source_refs, origin, status, revision,
                target_node_id, target_revision, result_node_id, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', 1, $11, $12, '', NOW(), NOW())
            RETURNING id, workspace_id, partition_id, agent_id, kind, content,
                      subject_actor_ids, source_refs, origin, status, revision,
                      target_node_id, target_revision, result_node_id, created_at, updated_at
            "#,
        )
        .bind(&id)
        .bind(user_id)
        .bind(&ws)
        .bind(&input.partition_id)
        .bind(agent_id)
        .bind(&input.kind)
        .bind(&input.content)
        .bind(&subjects)
        .bind(&refs)
        .bind(origin)
        .bind(&input.target_node_id)
        .bind(input.target_revision)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_candidate", e))?;

        decode_candidate(&row)
    }

    async fn get_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
    ) -> DomainResult<Option<MemoryCandidate>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, agent_id, kind, content,
                   subject_actor_ids, source_refs, origin, status, revision,
                   target_node_id, target_revision, result_node_id, created_at, updated_at
            FROM memory_candidates
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(candidate_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_candidate", e))?;

        row.as_ref().map(decode_candidate).transpose()
    }

    async fn list_candidates(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryCandidate>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let st = status.unwrap_or_default();

        let rows = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, agent_id, kind, content,
                   subject_actor_ids, source_refs, origin, status, revision,
                   target_node_id, target_revision, result_node_id, created_at, updated_at
            FROM memory_candidates
            WHERE user_id = $1 AND workspace_id = $2 AND ($3 = '' OR status = $3)
            ORDER BY created_at DESC
            LIMIT $4
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(st)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_candidates", e))?;

        rows.iter().map(decode_candidate).collect()
    }

    async fn decide_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
        expected_revision: i64,
        approve: bool,
    ) -> DomainResult<MemoryCandidate> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("decide_candidate begin", e))?;
        let row = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, agent_id, kind, content,
                   subject_actor_ids, source_refs, origin, status, revision,
                   target_node_id, target_revision, result_node_id, created_at, updated_at
            FROM memory_candidates
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3 FOR UPDATE
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(candidate_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("decide_candidate lock", e))?
        .ok_or(DomainError::AccessNotFound)?;

        let candidate = decode_candidate(&row)?;
        if candidate.status != "pending" || candidate.revision != expected_revision {
            return Err(DomainError::AccessConflict);
        }

        let result_node_id = if approve {
            let doc = candidate.approved_document(
                user_id,
                Uuid::new_v4().to_string(),
                chrono::Utc::now(),
            );
            let node = doc.node_id.clone();
            Self::store_document_tx(&mut tx, doc).await?;
            node
        } else {
            String::new()
        };
        let row = sqlx::query(
            r#"
            UPDATE memory_candidates
            SET status = $4, result_node_id = $5, revision = revision + 1, updated_at = NOW()
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
            RETURNING id, workspace_id, partition_id, agent_id, kind, content,
                      subject_actor_ids, source_refs, origin, status, revision,
                      target_node_id, target_revision, result_node_id, created_at, updated_at
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(candidate_id)
        .bind(if approve { "approved" } else { "rejected" })
        .bind(result_node_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("decide_candidate", e))?;
        let result = decode_candidate(&row)?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("decide_candidate commit", e))?;
        Ok(result)
    }

    async fn create_operation(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        agent_id: &str,
        kind: &str,
        selector: ForgetSelector,
    ) -> DomainResult<MemoryOperation> {
        let ws = resolve_workspace(user_id, workspace_id);
        let id = Uuid::new_v4().to_string();
        let selector_json = serde_json::to_value(&selector).unwrap_or_else(|_| json!({}));

        let row = sqlx::query(
            r#"
            INSERT INTO memory_operations (
                id, user_id, workspace_id, partition_id, agent_id, kind, status, revision,
                selector, read_blocked, online_cleaned, journal_persisted,
                backup_status, failure_code, result, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, 'pending', 1, $7, FALSE, FALSE, FALSE, 'retained_until_expiry', '', '{}'::jsonb, NOW(), NOW())
            RETURNING id, workspace_id, partition_id, kind, status, revision,
                      read_blocked, online_cleaned, journal_persisted, backup_status,
                      failure_code, result, expires_at, created_at, updated_at
            "#,
        )
        .bind(&id)
        .bind(user_id)
        .bind(&ws)
        .bind(partition_id)
        .bind(agent_id)
        .bind(kind)
        .bind(&selector_json)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_operation", e))?;

        decode_operation(&row)
    }

    async fn get_operation(
        &self,
        user_id: &str,
        workspace_id: &str,
        operation_id: &str,
    ) -> DomainResult<Option<MemoryOperation>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, kind, status, revision,
                   read_blocked, online_cleaned, journal_persisted, backup_status,
                   failure_code, result, expires_at, created_at, updated_at
            FROM memory_operations
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(operation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_operation", e))?;

        row.as_ref().map(decode_operation).transpose()
    }

    async fn list_operations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryOperation>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT id, workspace_id, partition_id, kind, status, revision,
                   read_blocked, online_cleaned, journal_persisted, backup_status,
                   failure_code, result, expires_at, created_at, updated_at
            FROM memory_operations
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
        .map_err(|e| map_sqlx_err("list_operations", e))?;

        rows.iter().map(decode_operation).collect()
    }

    async fn update_operation(
        &self,
        user_id: &str,
        op: MemoryOperation,
    ) -> DomainResult<MemoryOperation> {
        let result_json = op.result.clone().unwrap_or_else(|| json!({}));
        let row = sqlx::query(
            r#"
            UPDATE memory_operations
            SET status = $3,
                read_blocked = $4,
                online_cleaned = $5,
                journal_persisted = $6,
                backup_status = $7,
                failure_code = $8,
                result = $9,
                expires_at = $10,
                revision = revision + 1,
                updated_at = NOW()
            WHERE user_id = $1 AND id = $2
            RETURNING id, workspace_id, partition_id, kind, status, revision,
                      read_blocked, online_cleaned, journal_persisted, backup_status,
                      failure_code, result, expires_at, created_at, updated_at
            "#,
        )
        .bind(user_id)
        .bind(&op.id)
        .bind(&op.status)
        .bind(op.read_blocked)
        .bind(op.online_cleaned)
        .bind(op.journal_persisted)
        .bind(&op.backup_status)
        .bind(&op.failure_code)
        .bind(&result_json)
        .bind(op.expires_at)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("update_operation", e))?
        .ok_or_else(|| DomainError::NotFound(format!("operation {} not found", op.id)))?;

        decode_operation(&row)
    }

    async fn create_publication(
        &self,
        user_id: &str,
        source_workspace_id: &str,
        target_node_id: &str,
        input: PublicationInput,
    ) -> DomainResult<MemoryPublication> {
        let id = Uuid::new_v4().to_string();
        let mapping = serde_json::to_value(&input.actor_mapping).unwrap_or_else(|_| json!({}));

        let row = sqlx::query(
            r#"
            INSERT INTO memory_publications (
                id, user_id, source_workspace_id, source_node_id, source_revision,
                target_workspace_id, target_partition_id, target_node_id,
                actor_mapping, status, revision, retraction_operation_id,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'active', 1, '', NOW(), NOW())
            RETURNING id, source_workspace_id, source_node_id, source_revision,
                      target_workspace_id, target_partition_id, target_node_id,
                      status, revision, retraction_operation_id
            "#,
        )
        .bind(&id)
        .bind(user_id)
        .bind(source_workspace_id)
        .bind(&input.source_node_id)
        .bind(input.source_revision)
        .bind(&input.target_workspace_id)
        .bind(&input.target_partition_id)
        .bind(target_node_id)
        .bind(&mapping)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_publication", e))?;

        decode_publication(&row)
    }

    async fn get_publication(
        &self,
        user_id: &str,
        publication_id: &str,
    ) -> DomainResult<Option<MemoryPublication>> {
        let row = sqlx::query(
            r#"
            SELECT id, source_workspace_id, source_node_id, source_revision,
                   target_workspace_id, target_partition_id, target_node_id,
                   status, revision, retraction_operation_id
            FROM memory_publications
            WHERE user_id = $1 AND id = $2
            "#,
        )
        .bind(user_id)
        .bind(publication_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_publication", e))?;

        row.as_ref().map(decode_publication).transpose()
    }

    async fn list_publications(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryPublication>> {
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT id, source_workspace_id, source_node_id, source_revision,
                   target_workspace_id, target_partition_id, target_node_id,
                   status, revision, retraction_operation_id
            FROM memory_publications
            WHERE user_id = $1
              AND ($2 = '' OR source_workspace_id = $2 OR target_workspace_id = $2)
            ORDER BY created_at DESC
            LIMIT $3
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_publications", e))?;

        rows.iter().map(decode_publication).collect()
    }

    async fn retract_publication(
        &self,
        user_id: &str,
        publication_id: &str,
        operation_id: &str,
    ) -> DomainResult<MemoryPublication> {
        let row = sqlx::query(
            r#"
            UPDATE memory_publications
            SET status = 'retracted', retraction_operation_id = $3,
                revision = revision + 1, updated_at = NOW()
            WHERE user_id = $1 AND id = $2
            RETURNING id, source_workspace_id, source_node_id, source_revision,
                      target_workspace_id, target_partition_id, target_node_id,
                      status, revision, retraction_operation_id
            "#,
        )
        .bind(user_id)
        .bind(publication_id)
        .bind(operation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("retract_publication", e))?
        .ok_or_else(|| DomainError::NotFound(format!("publication {publication_id} not found")))?;

        decode_publication(&row)
    }

    async fn put_tombstone(&self, mut tombstone: MemoryTombstone) -> DomainResult<()> {
        if tombstone.id.is_empty() {
            tombstone.id = Uuid::new_v4().to_string();
        }
        tombstone.workspace_id = resolve_workspace(&tombstone.user_id, &tombstone.workspace_id);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("put_tombstone begin", e))?;
        if tombstone.target_type == "source" {
            super::ingestion::retract_window(&mut tx, &tombstone).await?;
            sqlx::query(
                "UPDATE source_messages SET tombstoned = TRUE, content_status = 'deleted',
                    parts = '[]'::jsonb, reply_to = NULL, updated_at = NOW()
                 WHERE user_id = $1 AND workspace_id = $2 AND partition_id = $3 AND id = $4",
            )
            .bind(&tombstone.user_id)
            .bind(&tombstone.workspace_id)
            .bind(&tombstone.partition_id)
            .bind(&tombstone.target_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("retract source", e))?;
            sqlx::query(
                "UPDATE memory_nodes n SET access_status = 'source_invalidated', revision = n.revision + 1, updated_at = NOW()
                 FROM memory_source_dependencies d
                 WHERE d.user_id = $1 AND d.workspace_id = $2 AND d.source_message_id = $4
                   AND n.user_id = d.user_id AND n.workspace_id = d.workspace_id AND n.id = d.node_id
                   AND n.partition_id = $3 AND n.access_status <> 'source_invalidated'
                   AND n.source_refs @> jsonb_build_array(jsonb_build_object('message_id', d.source_message_id))",
            ).bind(&tombstone.user_id).bind(&tombstone.workspace_id)
            .bind(&tombstone.partition_id).bind(&tombstone.target_id)
            .execute(&mut *tx).await.map_err(|e| map_sqlx_err("retract documents",e))?;
        }
        sqlx::query(
            r#"
            INSERT INTO memory_tombstones (
                id, user_id, workspace_id, partition_id, operation_id,
                target_type, target_id, cutoff, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW(), NOW())
            ON CONFLICT (user_id, workspace_id, partition_id, target_type, target_id) DO UPDATE SET
                operation_id = EXCLUDED.operation_id,
                cutoff = EXCLUDED.cutoff,
                updated_at = NOW()
            "#,
        )
        .bind(&tombstone.id)
        .bind(&tombstone.user_id)
        .bind(&tombstone.workspace_id)
        .bind(&tombstone.partition_id)
        .bind(&tombstone.operation_id)
        .bind(&tombstone.target_type)
        .bind(&tombstone.target_id)
        .bind(tombstone.cutoff)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("put_tombstone", e))?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("put_tombstone commit", e))?;
        Ok(())
    }

    async fn list_tombstones(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<MemoryTombstone>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, partition_id, operation_id,
                   target_type, target_id, cutoff, created_at, updated_at
            FROM memory_tombstones
            WHERE user_id = $1 AND workspace_id = $2
            ORDER BY created_at DESC
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_tombstones", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(MemoryTombstone {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                partition_id: get_col(&r, "partition_id")?,
                operation_id: get_col(&r, "operation_id")?,
                target_type: get_col(&r, "target_type")?,
                target_id: get_col(&r, "target_id")?,
                cutoff: get_col(&r, "cutoff")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }

    async fn control_overview(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<MemoryControlOverview> {
        let limit = if limit == 0 { 50 } else { limit };
        if !access.is_admin || access.user_id.is_empty() || access.workspace_id.is_empty() {
            return Err(DomainError::AccessDenied);
        }
        let user_id = &access.user_id;
        let ws = access.workspace_id.clone();
        let actors = self.list_workspace_actors(user_id, &ws).await?;
        let raw_sources = self.list_source_records(access, limit).await?;
        let sources = raw_sources
            .into_iter()
            .map(|s| SourceSummary {
                id: s.id,
                revision: s.revision,
                speaker_actor_id: s.speaker_actor_id,
                status: "active".into(),
            })
            .collect();
        let receipts = self.list_receipts(access, limit).await?;
        let jobs = self.list_memory_jobs(user_id, &ws, None, limit).await?;
        let operations = self.list_operations(user_id, &ws, limit).await?;
        let jobs = jobs
            .into_iter()
            .filter(|j| j.partition_id == access.partition_id)
            .collect();
        let operations = operations
            .into_iter()
            .filter(|op| op.partition_id == access.partition_id)
            .collect();
        Ok(MemoryControlOverview {
            actors,
            sources,
            receipts,
            jobs,
            operations,
            limit: limit as i32,
            next_cursor: String::new(),
        })
    }
}
