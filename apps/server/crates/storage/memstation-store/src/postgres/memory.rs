use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    DomainError, DomainResult, EntityAlias, FactLineage, KeyMemory, KeywordMatch, MemoryDocument,
    MemoryEvidence, MemoryRelation, MemoryType, RelationQuery, SearchInput, SearchResult, TimeTier,
    classify_time_tier, derive_activity_at, extract_doc_category, extract_doc_topics,
    fact_valid_at, metadata_bool, metadata_string, normalize_category_filter, normalize_topics,
    relation_types_for_mode, stale_penalty, time_decay, validate_relation_mode,
};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::graph_walk::walk_relations;
use crate::lexical::{
    BM25_B, BM25_K1, SearchIndexPayload, SearchIndexScope, bm25_lookup_terms,
    build_key_memory_search_payload, build_search_index_payload, ensure_fact_lineage_metadata,
    extract_query_terms, revision_seq_from_metadata,
};
use crate::lineage::{FactRevision, lineage_for, workspace_heads};
use crate::models::{
    DocumentBatch, EntityNameMatch, FactHead, KeyMemoryQuery, LexicalSearchInput, LinkProjection,
    MemoryKeywordRecord, WorkspaceRead,
};
use crate::postgres::{
    PostgresStore, decode_json, decode_json_map, get_col, map_sqlx_err, resolve_workspace,
};
use crate::traits::MemoryRepository;

impl PostgresStore {
    async fn attach_observed_sources(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        doc: &mut MemoryDocument,
    ) -> DomainResult<()> {
        if doc.conversation_id.is_empty() {
            return Ok(());
        }
        let rows=sqlx::query(
            "SELECT c.user_id,c.workspace_id,c.partition_id,c.finalize_status,l.source_message_id,
                l.source_revision,s.speaker_actor_id,jsonb_array_length(s.parts) AS parts,cs.start_sequence,cs.end_sequence
             FROM conversations c
             LEFT JOIN conversation_segments cs ON cs.id=$2 AND cs.user_id=c.user_id AND cs.conversation_id=c.id
                AND cs.generation_id=$3 AND cs.content=$4
             LEFT JOIN ingestion_window_sources l ON l.user_id=c.user_id AND l.workspace_id=c.workspace_id
                AND l.conversation_id=c.id
             LEFT JOIN source_messages s ON s.user_id=l.user_id AND s.workspace_id=l.workspace_id
                AND s.id=l.source_message_id AND s.revision=l.source_revision
                AND s.stream_id=c.ingestion_stream_id AND s.content_status='active' AND NOT s.tombstoned
             WHERE c.id=$1 AND c.ingestion_stream_id IS NOT NULL
             ORDER BY l.sequence_num FOR SHARE OF c"
        ).bind(&doc.conversation_id).bind(&doc.id).bind(&doc.generation_id).bind(&doc.content).fetch_all(&mut **tx).await
            .map_err(|e|map_sqlx_err("lock observed document window",e))?;
        let segment = match rows.first() {
            Some(r) if doc.memory_type == MemoryType::Segment => {
                get_col::<Option<i32>>(r, "start_sequence")?
                    .zip(get_col::<Option<i32>>(r, "end_sequence")?)
            }
            _ => None,
        };
        let mut links = Vec::with_capacity(rows.len());
        for r in rows {
            if get_col::<String>(&r, "user_id")? != doc.user_id
                || get_col::<String>(&r, "workspace_id")? != doc.workspace_id
                || get_col::<String>(&r, "partition_id")? != doc.partition_id
                || matches!(
                    get_col::<String>(&r, "finalize_status")?.as_str(),
                    "active" | "invalidated"
                )
            {
                return Err(DomainError::AccessConflict);
            }
            let parts = get_col::<Option<i32>>(&r, "parts")?
                .filter(|n| *n > 0)
                .ok_or(DomainError::AccessConflict)?;
            links.push(crate::ingestion::windows::Link {
                message_id: get_col(&r, "source_message_id")?,
                revision: get_col(&r, "source_revision")?,
                speaker: get_col(&r, "speaker_actor_id")?,
                parts,
            });
        }
        if !links.is_empty() {
            crate::ingestion::windows::attach_links(doc, &links, segment)?;
        }
        Ok(())
    }

    async fn upsert_memory_node_tx(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        doc: &MemoryDocument,
        workspace_id: &str,
        activity_at: DateTime<Utc>,
        time_tier: TimeTier,
    ) -> DomainResult<()> {
        let subjects = serde_json::to_value(&doc.subject_actor_ids).unwrap_or_else(|_| json!([]));
        let sources = serde_json::to_value(&doc.source_refs).unwrap_or_else(|_| json!([]));
        let access_status = if doc.status.is_empty() {
            "active"
        } else {
            &doc.status
        };

        let affected = sqlx::query(
            r#"
            INSERT INTO memory_nodes (
                id, user_id, workspace_id, partition_id, generation_id, node_type, entity_id,
                importance, decay_factor, activity_at, time_tier, embedding_status,
                access_status, subject_actor_ids, source_refs, source_conversation_id,
                revision, created_at, updated_at
            )
            VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'pending',
                $12, $13, $14, $15, GREATEST($16, 1), NOW(), NOW()
            )
            ON CONFLICT (id) DO UPDATE SET
                generation_id = EXCLUDED.generation_id,
                importance = EXCLUDED.importance,
                decay_factor = EXCLUDED.decay_factor,
                activity_at = EXCLUDED.activity_at,
                time_tier = EXCLUDED.time_tier,
                access_status = EXCLUDED.access_status,
                subject_actor_ids = EXCLUDED.subject_actor_ids,
                source_refs = EXCLUDED.source_refs,
                source_conversation_id = EXCLUDED.source_conversation_id,
                embedding_status = 'pending',
                revision = memory_nodes.revision + 1,
                updated_at = NOW()
            WHERE memory_nodes.user_id = EXCLUDED.user_id AND memory_nodes.workspace_id = EXCLUDED.workspace_id
                AND memory_nodes.partition_id = EXCLUDED.partition_id AND memory_nodes.node_type = EXCLUDED.node_type
                AND memory_nodes.entity_id = EXCLUDED.entity_id
                AND (memory_nodes.source_conversation_id = EXCLUDED.source_conversation_id OR NOT EXISTS (
                    SELECT 1 FROM conversations c WHERE c.id = memory_nodes.source_conversation_id
                      AND c.ingestion_stream_id IS NOT NULL))
            "#,
        )
        .bind(&doc.node_id)
        .bind(&doc.user_id)
        .bind(workspace_id)
        .bind(&doc.partition_id)
        .bind(&doc.generation_id)
        .bind(doc.memory_type.as_str())
        .bind(&doc.id)
        .bind(doc.importance)
        .bind(doc.decay_factor)
        .bind(activity_at)
        .bind(time_tier.as_str())
        .bind(access_status)
        .bind(&subjects)
        .bind(&sources)
        .bind(&doc.conversation_id)
        .bind(doc.revision)
        .execute(&mut **tx)
        .await
        .map_err(|e| map_sqlx_err("upsert memory_nodes", e))?;
        if affected.rows_affected() != 1 {
            return Err(DomainError::AccessConflict);
        }
        Ok(())
    }

    async fn upsert_search_index_tx(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        scope: SearchIndexScope<'_>,
        node_id: &str,
        node_type: &MemoryType,
        payload: &SearchIndexPayload,
    ) -> DomainResult<()> {
        let SearchIndexScope {
            user_id,
            workspace_id,
            partition_id,
            generation_id,
        } = scope;
        sqlx::query(
            r#"
            INSERT INTO memory_search_docs (
                user_id, node_id, workspace_id, partition_id, generation_id, node_type,
                category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW())
            ON CONFLICT (user_id, node_id) DO UPDATE SET
                workspace_id = EXCLUDED.workspace_id,
                partition_id = EXCLUDED.partition_id,
                generation_id = EXCLUDED.generation_id,
                node_type = EXCLUDED.node_type,
                category = EXCLUDED.category,
                topics = EXCLUDED.topics,
                subject = EXCLUDED.subject,
                fact_key = EXCLUDED.fact_key,
                is_superseded = EXCLUDED.is_superseded,
                doc_len = EXCLUDED.doc_len,
                search_text = EXCLUDED.search_text,
                updated_at = NOW()
            "#,
        )
        .bind(user_id)
        .bind(node_id)
        .bind(workspace_id)
        .bind(partition_id)
        .bind(generation_id)
        .bind(node_type.as_str())
        .bind(&payload.category)
        .bind(&payload.topics)
        .bind(&payload.subject)
        .bind(&payload.fact_key)
        .bind(payload.is_superseded)
        .bind(payload.doc_len as i32)
        .bind(&payload.search_text)
        .execute(&mut **tx)
        .await
        .map_err(|e| map_sqlx_err("upsert memory_search_docs", e))?;

        sqlx::query("DELETE FROM memory_search_postings WHERE user_id = $1 AND node_id = $2")
            .bind(user_id)
            .bind(node_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| map_sqlx_err("delete stale memory_search_postings", e))?;

        if !payload.postings.is_empty() {
            let terms: Vec<String> = payload.postings.iter().map(|p| p.term.clone()).collect();
            let tfs: Vec<i32> = payload.postings.iter().map(|p| p.tf as i32).collect();
            let boosts: Vec<f64> = payload.postings.iter().map(|p| p.field_boost).collect();
            sqlx::query(
                r#"
                INSERT INTO memory_search_postings (
                    user_id, workspace_id, generation_id, node_type, term, node_id, tf, field_boost
                )
                SELECT $1, $2, $3, $4, u.term, $5, u.tf, u.field_boost
                FROM UNNEST($6::TEXT[], $7::INTEGER[], $8::DOUBLE PRECISION[]) AS u(term, tf, field_boost)
                ON CONFLICT (user_id, workspace_id, generation_id, term, node_id) DO UPDATE SET
                    node_type = EXCLUDED.node_type,
                    tf = EXCLUDED.tf,
                    field_boost = EXCLUDED.field_boost
                "#,
            )
            .bind(user_id)
            .bind(workspace_id)
            .bind(generation_id)
            .bind(node_type.as_str())
            .bind(node_id)
            .bind(&terms)
            .bind(&tfs)
            .bind(&boosts)
            .execute(&mut **tx)
            .await
            .map_err(|e| map_sqlx_err("insert memory_search_postings", e))?;
        }
        Ok(())
    }

    async fn delete_search_index_tx(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        user_id: &str,
        node_id: &str,
    ) -> DomainResult<()> {
        sqlx::query("DELETE FROM memory_search_docs WHERE user_id = $1 AND node_id = $2")
            .bind(user_id)
            .bind(node_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| map_sqlx_err("delete memory_search_docs", e))?;
        Ok(())
    }

    fn decode_unified_doc_row(row: &sqlx::postgres::PgRow) -> DomainResult<MemoryDocument> {
        let ty_str: String = get_col(row, "node_type")?;
        let tier_str: String = get_col(row, "time_tier")?;
        let meta_val: Value = get_col(row, "metadata")?;
        let subjects_val: Value = get_col(row, "subject_actor_ids")?;
        let sources_val: Value = get_col(row, "source_refs")?;
        let activity_at: Option<DateTime<Utc>> = get_col(row, "activity_at")?;
        let created_at: DateTime<Utc> = get_col(row, "created_at")?;
        let updated_at: DateTime<Utc> = get_col(row, "updated_at")?;
        let time_tier = TimeTier::parse(&tier_str)
            .unwrap_or_else(|| classify_time_tier(activity_at.or(Some(updated_at)), Utc::now()));

        Ok(MemoryDocument {
            id: get_col(row, "id")?,
            node_id: get_col(row, "node_id")?,
            generation_id: get_col(row, "generation_id")?,
            user_id: get_col(row, "user_id")?,
            workspace_id: get_col(row, "workspace_id")?,
            partition_id: get_col(row, "partition_id")?,
            conversation_id: get_col(row, "conversation_id")?,
            memory_type: MemoryType::parse(&ty_str).unwrap_or(MemoryType::Fact),
            kind: ty_str,
            visibility: String::new(),
            content: get_col(row, "content")?,
            score: 0.0,
            effective_score: 0.0,
            importance: get_col(row, "importance")?,
            decay_factor: get_col(row, "decay_factor")?,
            activity_at,
            time_tier,
            valid_from: get_col(row, "valid_from")?,
            valid_to: get_col(row, "valid_to")?,
            metadata: decode_json_map(meta_val),
            related: Vec::new(),
            lineage: None,
            subject_actor_ids: decode_json(subjects_val),
            source_refs: decode_json(sources_val),
            evidences: Vec::new(),
            revision: get_col(row, "revision")?,
            status: get_col(row, "status")?,
            created_at,
            updated_at,
        })
    }

    const UNIFIED_DOCS_CTE: &'static str = r#"
        WITH stored_docs AS (
            SELECT s.id, s.node_id, s.generation_id, s.user_id, n.workspace_id, n.partition_id,
                   s.conversation_id, 'summary'::TEXT AS node_type, s.summary AS content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   NULL::TIMESTAMPTZ AS valid_from, NULL::TIMESTAMPTZ AS valid_to,
                   s.metadata, n.subject_actor_ids, n.source_refs, n.revision,
                   n.access_status AS status, s.created_at, s.updated_at
            FROM memory_summaries s
            JOIN memory_nodes n ON n.user_id = s.user_id AND n.id = s.node_id
            UNION ALL
            SELECT i.id, i.node_id, i.generation_id, i.user_id, n.workspace_id, n.partition_id,
                   i.conversation_id, 'impression'::TEXT AS node_type, i.description AS content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   NULL::TIMESTAMPTZ AS valid_from, NULL::TIMESTAMPTZ AS valid_to,
                   i.metadata, n.subject_actor_ids, n.source_refs, n.revision,
                   n.access_status AS status, i.created_at, i.updated_at
            FROM impressions i
            JOIN memory_nodes n ON n.user_id = i.user_id AND n.id = i.node_id
            UNION ALL
            SELECT f.id, f.node_id, f.generation_id, f.user_id, n.workspace_id, n.partition_id,
                   f.conversation_id, 'fact'::TEXT AS node_type, f.content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   f.valid_from, f.valid_to,
                   f.metadata || jsonb_build_object(
                       'category', COALESCE(f.category, ''),
                       'subject', COALESCE(f.subject, ''),
                       'topics', to_jsonb(f.topics),
                       'fact_key', COALESCE(f.fact_key, ''),
                       'lineage_group_id', COALESCE(f.lineage_group_id, ''),
                       'revision_seq', f.revision_seq,
                       'is_superseded', f.is_superseded,
                       'superseded_by_id', COALESCE(f.superseded_by_id, ''),
                       'confidence', f.confidence
                   ) AS metadata,
                   n.subject_actor_ids, n.source_refs, n.revision,
                   n.access_status AS status, f.created_at, f.updated_at
            FROM facts f
            JOIN memory_nodes n ON n.user_id = f.user_id AND n.id = f.node_id
            UNION ALL
            SELECT mi.id, mi.node_id, mi.generation_id, mi.user_id, n.workspace_id, n.partition_id,
                   mi.conversation_id, mi.item_type AS node_type, mi.content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   mi.valid_from, mi.valid_to,
                   mi.metadata, n.subject_actor_ids, n.source_refs, n.revision,
                   CASE WHEN n.access_status = 'source_invalidated' THEN n.access_status ELSE mi.status END,
                   mi.created_at, mi.updated_at
            FROM memory_items mi
            JOIN memory_nodes n ON n.user_id = mi.user_id AND n.id = mi.node_id
            WHERE mi.deleted_at IS NULL
            UNION ALL
            SELECT cs.id, n.id AS node_id, cs.generation_id, cs.user_id, n.workspace_id, n.partition_id,
                   cs.conversation_id, 'segment'::TEXT AS node_type, cs.content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   NULL::TIMESTAMPTZ AS valid_from, NULL::TIMESTAMPTZ AS valid_to,
                   cs.metadata, n.subject_actor_ids, n.source_refs, n.revision,
                   n.access_status AS status, cs.created_at, cs.updated_at
            FROM conversation_segments cs
            JOIN memory_nodes n ON n.user_id = cs.user_id AND n.entity_id = cs.id
                AND n.node_type = 'segment' AND n.generation_id = cs.generation_id
            UNION ALL
            SELECT k.id, k.node_id, ''::TEXT AS generation_id, k.user_id, k.workspace_id, k.partition_id,
                   ''::TEXT AS conversation_id, 'key_memory'::TEXT AS node_type,
                   CONCAT(k.key, ': ', k.value) AS content,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   NULL::TIMESTAMPTZ AS valid_from, NULL::TIMESTAMPTZ AS valid_to,
                   jsonb_build_object('key', k.key, 'value', k.value, 'category', COALESCE(k.category, '')) AS metadata,
                   n.subject_actor_ids, n.source_refs, n.revision,
                   n.access_status AS status, k.created_at, k.updated_at
            FROM key_memories k
            JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
            WHERE k.deleted_at IS NULL
        ), all_docs AS (
            SELECT * FROM stored_docs WHERE status <> 'source_invalidated'
        )
    "#;
}

impl PostgresStore {
    pub(super) async fn store_document_tx(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        mut doc: MemoryDocument,
    ) -> DomainResult<()> {
        if doc.user_id.trim().is_empty() || doc.id.trim().is_empty() {
            return Err(DomainError::Validation(
                "memory document requires user_id and id".into(),
            ));
        }
        let now = Utc::now();
        let workspace_id = resolve_workspace(&doc.user_id, &doc.workspace_id);
        doc.workspace_id = workspace_id.clone();
        if doc.node_id.trim().is_empty() {
            doc.node_id = format!("node:{}:{}", doc.memory_type.as_str(), doc.id);
        }
        if doc.memory_type == MemoryType::Fact {
            doc = ensure_fact_lineage_metadata(doc);
        }
        let activity =
            derive_activity_at(doc.activity_at, Some(doc.updated_at), Some(doc.created_at));
        let time_tier = classify_time_tier(Some(activity), now);
        // An import may predate both ingestion and the first fact history entry.
        // Keep the recording time independent of activity and write clocks.
        let recorded = (doc.created_at.timestamp() != 0).then_some(doc.created_at);
        let meta = serde_json::to_value(&doc.metadata).unwrap_or_else(|_| json!({}));

        // Serialize document creation against source edits. Both paths lock the
        // source before its dependent nodes, so a stale worker cannot restore it.
        Self::attach_observed_sources(tx, &mut doc).await?;
        let refs = serde_json::to_value(&doc.source_refs)
            .map_err(|_| DomainError::Validation("invalid source references".into()))?;
        if !doc.source_refs.is_empty() {
            let locked = sqlx::query(
                r#"
                SELECT s.id
                FROM jsonb_to_recordset($4) AS r(workspace_id text, message_id text, revision bigint, part_index int)
                JOIN source_messages s ON s.id = r.message_id AND s.revision = r.revision
                WHERE s.user_id = $1 AND s.workspace_id = $2 AND r.workspace_id = $2
                  AND s.partition_id = $3 AND NOT s.tombstoned AND s.content_status = 'active'
                  AND r.part_index >= 0 AND r.part_index < jsonb_array_length(s.parts)
                ORDER BY s.id FOR SHARE OF s
                "#,
            )
            .bind(&doc.user_id)
            .bind(&workspace_id)
            .bind(&doc.partition_id)
            .bind(&refs)
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| map_sqlx_err("lock document sources", e))?;
            if locked.len() != doc.source_refs.len() {
                return Err(DomainError::AccessConflict);
            }
        }
        Self::upsert_memory_node_tx(tx, &doc, &workspace_id, activity, time_tier).await?;
        if !doc.source_refs.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO memory_source_dependencies
                    (id, user_id, workspace_id, node_id, source_message_id, source_revision)
                SELECT gen_random_uuid()::text, $1, $2, $3, r.message_id, r.revision
                FROM jsonb_to_recordset($4) AS r(message_id text, revision bigint)
                ON CONFLICT (node_id, source_message_id, source_revision) DO NOTHING
                "#,
            )
            .bind(&doc.user_id)
            .bind(&workspace_id)
            .bind(&doc.node_id)
            .bind(&refs)
            .execute(&mut **tx)
            .await
            .map_err(|e| map_sqlx_err("link document sources", e))?;
        }

        match doc.memory_type {
            MemoryType::Summary => {
                let topic = metadata_string(&doc.metadata, "topic_label");
                let summary_version = doc
                    .metadata
                    .get("summary_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(1) as i32;
                let chunk_index = doc
                    .metadata
                    .get("chunk_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let chunk_total = doc
                    .metadata
                    .get("chunk_total")
                    .and_then(Value::as_i64)
                    .unwrap_or(1) as i32;

                sqlx::query(
                    r#"
                    INSERT INTO memory_summaries (
                        id, generation_id, user_id, conversation_id, node_id, summary,
                        topic_label, summary_version, chunk_index, chunk_total, metadata,
                        created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, COALESCE($12, NOW()), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        summary = EXCLUDED.summary,
                        topic_label = EXCLUDED.topic_label,
                        summary_version = EXCLUDED.summary_version,
                        metadata = EXCLUDED.metadata,
                        updated_at = NOW()
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.generation_id)
                .bind(&doc.user_id)
                .bind(&doc.conversation_id)
                .bind(&doc.node_id)
                .bind(&doc.content)
                .bind(&topic)
                .bind(summary_version)
                .bind(chunk_index)
                .bind(chunk_total)
                .bind(&meta)
                .bind(recorded)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert memory_summaries", e))?;
            }
            MemoryType::Impression => {
                let subject = metadata_string(&doc.metadata, "subject");
                let subject_type = metadata_string(&doc.metadata, "subject_type");
                let evaluation = metadata_string(&doc.metadata, "evaluation");
                let sentiment = metadata_string(&doc.metadata, "sentiment");
                let familiarity = metadata_string(&doc.metadata, "familiarity");

                sqlx::query(
                    r#"
                    INSERT INTO impressions (
                        id, generation_id, user_id, conversation_id, node_id,
                        subject, subject_type, evaluation, sentiment, familiarity,
                        description, metadata, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, COALESCE($13, NOW()), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        subject = EXCLUDED.subject,
                        subject_type = EXCLUDED.subject_type,
                        evaluation = EXCLUDED.evaluation,
                        sentiment = EXCLUDED.sentiment,
                        familiarity = EXCLUDED.familiarity,
                        description = EXCLUDED.description,
                        metadata = EXCLUDED.metadata,
                        updated_at = NOW()
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.generation_id)
                .bind(&doc.user_id)
                .bind(&doc.conversation_id)
                .bind(&doc.node_id)
                .bind(&subject)
                .bind(&subject_type)
                .bind(&evaluation)
                .bind(&sentiment)
                .bind(&familiarity)
                .bind(&doc.content)
                .bind(&meta)
                .bind(recorded)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert impressions", e))?;
            }
            MemoryType::Fact => {
                let category = extract_doc_category(&doc.metadata);
                let topics = extract_doc_topics(&doc.metadata);
                let subject = metadata_string(&doc.metadata, "subject");
                let fact_key = metadata_string(&doc.metadata, "fact_key");
                let lineage_group_id = metadata_string(&doc.metadata, "lineage_group_id");
                let revision_seq = revision_seq_from_metadata(&doc.metadata);
                let confidence = doc
                    .metadata
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.8);
                let is_superseded = metadata_bool(&doc.metadata, "is_superseded");
                let superseded_by = {
                    let s = metadata_string(&doc.metadata, "superseded_by_id");
                    if s.is_empty() { None } else { Some(s) }
                };

                sqlx::query(
                    r#"
                    INSERT INTO facts (
                        id, generation_id, user_id, conversation_id, node_id,
                        category, topics, subject, fact_key, lineage_group_id, revision_seq,
                        content, confidence, is_superseded, superseded_by_id,
                        valid_from, valid_to, metadata, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, COALESCE($19, NOW()), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        category = EXCLUDED.category,
                        topics = EXCLUDED.topics,
                        subject = EXCLUDED.subject,
                        fact_key = EXCLUDED.fact_key,
                        lineage_group_id = EXCLUDED.lineage_group_id,
                        revision_seq = EXCLUDED.revision_seq,
                        content = EXCLUDED.content,
                        confidence = EXCLUDED.confidence,
                        is_superseded = EXCLUDED.is_superseded,
                        superseded_by_id = EXCLUDED.superseded_by_id,
                        valid_from = EXCLUDED.valid_from,
                        valid_to = EXCLUDED.valid_to,
                        metadata = EXCLUDED.metadata,
                        updated_at = NOW()
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.generation_id)
                .bind(&doc.user_id)
                .bind(&doc.conversation_id)
                .bind(&doc.node_id)
                .bind(&category)
                .bind(&topics)
                .bind(&subject)
                .bind(&fact_key)
                .bind(&lineage_group_id)
                .bind(revision_seq)
                .bind(&doc.content)
                .bind(confidence)
                .bind(is_superseded)
                .bind(&superseded_by)
                .bind(doc.valid_from)
                .bind(doc.valid_to)
                .bind(&meta)
                .bind(recorded)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert facts", e))?;
            }
            MemoryType::Segment => {
                let segment_index = doc
                    .metadata
                    .get("segment_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let start_seq = doc
                    .metadata
                    .get("start_sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let end_seq = doc
                    .metadata
                    .get("end_sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let msg_count = doc
                    .metadata
                    .get("message_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let content_hash = metadata_string(&doc.metadata, "content_hash");

                let written = sqlx::query(
                    r#"
                    INSERT INTO conversation_segments (
                        id, generation_id, user_id, conversation_id, segment_index,
                        start_sequence, end_sequence, message_count,
                        overlap_from_sequence, overlap_message_count,
                        content, content_hash, metadata, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0, 0, $9, $10, $11, COALESCE($12, NOW()), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        content = EXCLUDED.content,
                        content_hash = EXCLUDED.content_hash,
                        metadata = EXCLUDED.metadata,
                        updated_at = NOW()
                    WHERE conversation_segments.user_id=EXCLUDED.user_id
                        AND conversation_segments.conversation_id=EXCLUDED.conversation_id
                        AND conversation_segments.generation_id=EXCLUDED.generation_id
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.generation_id)
                .bind(&doc.user_id)
                .bind(&doc.conversation_id)
                .bind(segment_index)
                .bind(start_seq)
                .bind(end_seq)
                .bind(msg_count)
                .bind(&doc.content)
                .bind(&content_hash)
                .bind(&meta)
                .bind(recorded)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert conversation_segments", e))?;
                if written.rows_affected() != 1 {
                    return Err(DomainError::AccessConflict);
                }
            }
            MemoryType::KeyMemory => {
                let key = {
                    let k = metadata_string(&doc.metadata, "key");
                    if k.is_empty() { doc.id.clone() } else { k }
                };
                let value = {
                    let v = metadata_string(&doc.metadata, "value");
                    if v.is_empty() { doc.content.clone() } else { v }
                };
                let category = metadata_string(&doc.metadata, "category");
                sqlx::query(
                    r#"
                    INSERT INTO key_memories (
                        id, user_id, workspace_id, partition_id, node_id, key, value,
                        category, source, review_status, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'system', 'pending', NOW(), NOW())
                    ON CONFLICT (user_id, workspace_id, partition_id, key) DO UPDATE SET
                        value = EXCLUDED.value,
                        category = EXCLUDED.category,
                        deleted_at = NULL,
                        updated_at = NOW()
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.user_id)
                .bind(&workspace_id)
                .bind(&doc.partition_id)
                .bind(&doc.node_id)
                .bind(&key)
                .bind(&value)
                .bind(&category)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert key_memories from doc", e))?;
            }
            ref generic if generic.is_generic() => {
                let title = metadata_string(&doc.metadata, "title");
                let status = if doc.status.is_empty() {
                    "current"
                } else {
                    &doc.status
                };
                let confidence = doc
                    .metadata
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.75);
                let review_status = {
                    let rs = metadata_string(&doc.metadata, "review_status");
                    if rs.is_empty() {
                        "auto".to_string()
                    } else {
                        rs
                    }
                };

                sqlx::query(
                    r#"
                    INSERT INTO memory_items (
                        id, generation_id, user_id, conversation_id, node_id,
                        item_type, title, content, status, confidence,
                        valid_from, valid_to, review_status, metadata,
                        created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, COALESCE($15, NOW()), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        title = EXCLUDED.title,
                        content = EXCLUDED.content,
                        status = EXCLUDED.status,
                        confidence = EXCLUDED.confidence,
                        valid_from = EXCLUDED.valid_from,
                        valid_to = EXCLUDED.valid_to,
                        review_status = EXCLUDED.review_status,
                        metadata = EXCLUDED.metadata,
                        deleted_at = NULL,
                        updated_at = NOW()
                    "#,
                )
                .bind(&doc.id)
                .bind(&doc.generation_id)
                .bind(&doc.user_id)
                .bind(&doc.conversation_id)
                .bind(&doc.node_id)
                .bind(generic.as_str())
                .bind(&title)
                .bind(&doc.content)
                .bind(status)
                .bind(confidence)
                .bind(doc.valid_from)
                .bind(doc.valid_to)
                .bind(&review_status)
                .bind(&meta)
                .bind(recorded)
                .execute(&mut **tx)
                .await
                .map_err(|e| map_sqlx_err("upsert memory_items", e))?;
            }
            _ => {}
        }

        // Maintain unified search projection + inverted BM25 postings atomically in the same transaction.
        let extra_kws: Vec<String> = if doc.memory_type == MemoryType::Summary {
            sqlx::query_scalar::<_, String>(
                "SELECT keyword FROM memory_keywords WHERE user_id = $1 AND summary_id = $2 ORDER BY weight DESC, keyword ASC",
            )
            .bind(&doc.user_id)
            .bind(&doc.id)
            .fetch_all(&mut **tx)
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        let search_payload = build_search_index_payload(&doc, &extra_kws);
        let index_gen = if doc.memory_type == MemoryType::KeyMemory {
            ""
        } else {
            doc.generation_id.as_str()
        };
        if doc.status.is_empty() || doc.status == "active" || doc.status == "current" {
            Self::upsert_search_index_tx(
                tx,
                SearchIndexScope {
                    user_id: &doc.user_id,
                    workspace_id: &workspace_id,
                    partition_id: &doc.partition_id,
                    generation_id: index_gen,
                },
                &doc.node_id,
                &doc.memory_type,
                &search_payload,
            )
            .await?;
        } else {
            Self::delete_search_index_tx(tx, &doc.user_id, &doc.node_id).await?;
        }

        Ok(())
    }
}

#[async_trait]
impl MemoryRepository for PostgresStore {
    async fn store_document(&self, doc: MemoryDocument) -> DomainResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("store_document begin", e))?;

        Self::store_document_tx(&mut tx, doc).await?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("store_document commit", e))?;
        Ok(())
    }

    async fn get_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ");
        qb.push_bind(user_id);
        qb.push(" AND id = ");
        qb.push_bind(id);
        qb.push(" AND node_type = ");
        qb.push_bind(kind.as_str());
        qb.push(" ORDER BY updated_at DESC LIMIT 1");
        let row = qb
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("get_document", e))?
            .ok_or_else(|| DomainError::NotFound(format!("memory document {id} not found")))?;
        Self::decode_unified_doc_row(&row)
    }

    async fn get_document_in_generation(
        &self,
        user_id: &str,
        generation_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ");
        qb.push_bind(user_id);
        qb.push(" AND id = ");
        qb.push_bind(id);
        qb.push(" AND node_type = ");
        qb.push_bind(kind.as_str());
        qb.push(" AND (generation_id = ");
        qb.push_bind(generation_id);
        qb.push(" OR (");
        qb.push_bind(kind.as_str());
        qb.push(" = 'key_memory' AND generation_id = '')) LIMIT 1");
        let row = qb
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("get_document_in_generation", e))?
            .ok_or_else(|| DomainError::NotFound(format!("memory document {id} not found")))?;
        Self::decode_unified_doc_row(&row)
    }

    async fn update_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
        content: &str,
    ) -> DomainResult<MemoryDocument> {
        let rows_affected = match kind {
            MemoryType::Summary => sqlx::query(
                "UPDATE memory_summaries SET summary = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update summary", e))?
            .rows_affected(),
            MemoryType::Impression => sqlx::query(
                "UPDATE impressions SET description = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update impression", e))?
            .rows_affected(),
            MemoryType::Fact => sqlx::query(
                "UPDATE facts SET content = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update fact", e))?
            .rows_affected(),
            MemoryType::Segment => sqlx::query(
                "UPDATE conversation_segments SET content = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update segment", e))?
            .rows_affected(),
            MemoryType::KeyMemory => sqlx::query(
                "UPDATE key_memories SET value = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2 AND deleted_at IS NULL",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update key_memory", e))?
            .rows_affected(),
            _ => sqlx::query(
                "UPDATE memory_items SET content = $3, updated_at = NOW() WHERE user_id = $1 AND id = $2 AND deleted_at IS NULL",
            )
            .bind(user_id)
            .bind(id)
            .bind(content)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("update memory_item", e))?
            .rows_affected(),
        };

        if rows_affected == 0 {
            return Err(DomainError::NotFound(format!(
                "memory document {id} not found"
            )));
        }
        let updated = self.get_document(user_id, id, kind).await?;
        let ws = resolve_workspace(&updated.user_id, &updated.workspace_id);
        let extra_kws = if updated.memory_type == MemoryType::Summary {
            self.list_keywords(user_id, &updated.id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.keyword)
                .collect()
        } else {
            Vec::new()
        };
        let payload = build_search_index_payload(&updated, &extra_kws);
        let index_gen = if updated.memory_type == MemoryType::KeyMemory {
            ""
        } else {
            updated.generation_id.as_str()
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("update_document reindex begin", e))?;
        Self::upsert_search_index_tx(
            &mut tx,
            SearchIndexScope {
                user_id: &updated.user_id,
                workspace_id: &ws,
                partition_id: &updated.partition_id,
                generation_id: index_gen,
            },
            &updated.node_id,
            &updated.memory_type,
            &payload,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("update_document reindex commit", e))?;
        Ok(updated)
    }

    async fn delete_document(&self, user_id: &str, id: &str, kind: MemoryType) -> DomainResult<()> {
        sqlx::query(
            "DELETE FROM memory_nodes WHERE user_id = $1 AND node_type = $2 AND entity_id = $3",
        )
        .bind(user_id)
        .bind(kind.as_str())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("delete_document node", e))?;

        if kind == MemoryType::Segment {
            sqlx::query("DELETE FROM conversation_segments WHERE user_id = $1 AND id = $2")
                .bind(user_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("delete_document segment", e))?;
        }
        Ok(())
    }

    async fn delete_segments_by_conversation(
        &self,
        user_id: &str,
        generation_id: &str,
        conversation_id: &str,
        keep_ids: &[String],
    ) -> DomainResult<Vec<String>> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT n.id AS node_id, cs.id AS seg_id FROM conversation_segments cs \
             LEFT JOIN memory_nodes n ON n.user_id = cs.user_id AND n.node_type = 'segment' \
             AND n.entity_id = cs.id AND n.generation_id = cs.generation_id \
             WHERE cs.user_id = ",
        );
        qb.push_bind(user_id);
        qb.push(" AND cs.conversation_id = ");
        qb.push_bind(conversation_id);
        if !generation_id.is_empty() {
            qb.push(" AND cs.generation_id = ");
            qb.push_bind(generation_id);
        }
        if !keep_ids.is_empty() {
            qb.push(" AND cs.id NOT IN (");
            let mut sep = qb.separated(", ");
            for id in keep_ids {
                sep.push_bind(id);
            }
            sep.push_unseparated(")");
        }

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("delete_segments_by_conversation select", e))?;

        let mut deleted_nodes = Vec::new();
        for r in rows {
            let seg_id: String = get_col(&r, "seg_id")?;
            let node_id: Option<String> = get_col(&r, "node_id")?;
            if let Some(nid) = node_id {
                sqlx::query("DELETE FROM memory_nodes WHERE user_id = $1 AND id = $2")
                    .bind(user_id)
                    .bind(&nid)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| map_sqlx_err("delete_segment node", e))?;
                deleted_nodes.push(nid);
            }
            sqlx::query("DELETE FROM conversation_segments WHERE user_id = $1 AND id = $2")
                .bind(user_id)
                .bind(&seg_id)
                .execute(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("delete_segment row", e))?;
        }
        Ok(deleted_nodes)
    }

    async fn list_documents(
        &self,
        user_id: &str,
        generation_id: &str,
        memory_types: &[MemoryType],
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ");
        qb.push_bind(user_id);
        if !generation_id.trim().is_empty() {
            qb.push(" AND (generation_id = ");
            qb.push_bind(generation_id);
            qb.push(" OR (generation_id = '' AND node_type = 'key_memory'))");
        }
        if !memory_types.is_empty() {
            qb.push(" AND node_type IN (");
            let mut sep = qb.separated(", ");
            for ty in memory_types {
                sep.push_bind(ty.as_str());
            }
            sep.push_unseparated(")");
        }
        qb.push(" ORDER BY updated_at DESC, id ASC");
        if limit > 0 {
            qb.push(" LIMIT ");
            qb.push_bind(limit as i64);
        }

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_documents", e))?;
        rows.iter().map(Self::decode_unified_doc_row).collect()
    }

    async fn lifecycle_document_page(
        &self,
        user_id: &str,
        workspace_id: &str,
        after_node_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM stored_docs WHERE user_id = ")
            .push_bind(user_id);
        qb.push(" AND workspace_id = ").push_bind(workspace_id);
        qb.push(" AND node_id > ").push_bind(after_node_id);
        qb.push(" ORDER BY node_id LIMIT ").push_bind(limit as i64);
        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("lifecycle_document_page", e))?;
        rows.iter().map(Self::decode_unified_doc_row).collect()
    }

    async fn load_documents(
        &self,
        user_id: &str,
        generation_id: &str,
        node_ids: &[String],
        projection: Option<LinkProjection<'_>>,
    ) -> DomainResult<DocumentBatch> {
        if node_ids.is_empty() {
            return Ok(DocumentBatch::default());
        }
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT d.*");
        if let Some(p) = &projection {
            // The traversal mode and weight cutoff must not hide another
            // direct link. Stop once uniqueness is disproven. The correlated
            // lookup runs only on requested nodes of the projected type.
            qb.push(", CASE WHEN d.node_type = ")
                .push_bind(p.memory_type.as_str());
            qb.push(r#" THEN to_jsonb(ARRAY(
                SELECT jsonb_build_object(
                    'id', r.id, 'user_id', r.user_id, 'workspace_id', d.workspace_id,
                    'generation_id', r.generation_id, 'relation_type', r.relation_type,
                    'src_node_id', r.src_node_id, 'dst_node_id', r.dst_node_id,
                    'weight', r.weight, 'created_at', r.created_at,
                    'metadata', CASE WHEN r.metadata ? 'confidence'
                        THEN jsonb_build_object('confidence',r.metadata->'confidence')
                        ELSE '{}'::jsonb END
                )
                FROM memory_relations r
                JOIN memory_nodes peer ON peer.user_id = r.user_id
                  AND peer.id = CASE WHEN r.src_node_id = d.node_id THEN r.dst_node_id ELSE r.src_node_id END
                WHERE r.user_id = d.user_id AND r.generation_id = d.generation_id
                  AND (r.src_node_id = d.node_id OR r.dst_node_id = d.node_id)
                  AND peer.workspace_id = d.workspace_id AND peer.partition_id = ''
                  AND peer.access_status IN ('active','current')
                  AND (peer.generation_id = r.generation_id OR
                       (peer.generation_id = '' AND peer.node_type = 'key_memory'))
                  AND r.relation_type = ANY("#);
            qb.push_bind(p.relation_types);
            qb.push(") LIMIT 2)) END AS incident_links");
        }
        qb.push(" FROM all_docs d WHERE user_id = ");
        qb.push_bind(user_id);
        if !generation_id.trim().is_empty() {
            qb.push(" AND (generation_id = ");
            qb.push_bind(generation_id);
            qb.push(" OR (generation_id = '' AND node_type = 'key_memory'))");
        }
        if let Some(p) = &projection {
            qb.push(" AND d.workspace_id = ").push_bind(p.workspace_id);
            qb.push(" AND d.partition_id = '' AND d.status IN ('active','current')");
        }
        qb.push(" AND node_id IN (");
        let mut sep = qb.separated(", ");
        for nid in node_ids {
            sep.push_bind(nid);
        }
        sep.push_unseparated(") ORDER BY node_id ASC");

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("load_documents", e))?;
        let mut batch = DocumentBatch::default();
        for row in &rows {
            let doc = Self::decode_unified_doc_row(row)?;
            if projection
                .as_ref()
                .is_some_and(|p| p.memory_type == doc.memory_type)
            {
                let links: sqlx::types::Json<Vec<MemoryRelation>> = get_col(row, "incident_links")?;
                batch.links.insert(doc.node_id.clone(), links.0);
            }
            batch.documents.push(doc);
        }
        Ok(batch)
    }

    async fn list_documents_by_conversation(
        &self,
        user_id: &str,
        generation_id: &str,
        conversation_id: &str,
        include_segments: bool,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ");
        qb.push_bind(user_id);
        qb.push(" AND conversation_id = ");
        qb.push_bind(conversation_id);
        if !generation_id.trim().is_empty() {
            qb.push(" AND generation_id = ");
            qb.push_bind(generation_id);
        }
        if !include_segments {
            qb.push(" AND node_type <> 'segment'");
        }
        qb.push(" ORDER BY created_at ASC, id ASC");

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_documents_by_conversation", e))?;
        rows.iter().map(Self::decode_unified_doc_row).collect()
    }

    async fn load_workspace_conversations(
        &self,
        scope: WorkspaceRead<'_>,
        conversation_ids: &[&str],
        include_segments: bool,
    ) -> DomainResult<Vec<MemoryDocument>> {
        if conversation_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ")
            .push_bind(scope.user_id)
            .push(" AND workspace_id = ")
            .push_bind(scope.workspace_id)
            .push(" AND generation_id = ")
            .push_bind(scope.generation_id)
            .push(" AND partition_id = '' AND status IN ('', 'active', 'current')")
            .push(" AND conversation_id = ANY(")
            .push_bind(conversation_ids)
            .push(")");
        if !include_segments {
            qb.push(" AND node_type <> 'segment'");
        }
        qb.push(" ORDER BY conversation_id, created_at, id");
        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("load_workspace_conversations", e))?;
        rows.iter().map(Self::decode_unified_doc_row).collect()
    }

    async fn load_source_segments(
        &self,
        scope: WorkspaceRead<'_>,
        conversation_ids: &[&str],
        limit: usize,
    ) -> DomainResult<Option<Vec<MemoryDocument>>> {
        if conversation_ids.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE node_type = 'segment' AND user_id = ")
            .push_bind(scope.user_id)
            .push(" AND workspace_id = ")
            .push_bind(scope.workspace_id)
            .push(" AND generation_id = ")
            .push_bind(scope.generation_id)
            .push(" AND partition_id = '' AND status IN ('active', 'current')")
            .push(" AND conversation_id = ANY(")
            .push_bind(conversation_ids)
            .push(") LIMIT ")
            .push_bind(i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX));
        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("load_source_segments", e))?;
        if rows.len() > limit {
            return Ok(None);
        }
        let mut docs = rows
            .iter()
            .map(Self::decode_unified_doc_row)
            .collect::<DomainResult<Vec<_>>>()?;
        docs.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(Some(docs))
    }

    async fn load_workspace_fact_heads(
        &self,
        scope: WorkspaceRead<'_>,
        lineage_group_ids: &[&str],
    ) -> DomainResult<Vec<FactHead>> {
        if lineage_group_ids.is_empty() {
            return Ok(Vec::new());
        }
        let revisions = sqlx::query_as::<_, FactRevision>(
            r#"
            SELECT f.id, f.node_id, f.generation_id, COALESCE(f.fact_key, '') AS fact_key,
                   f.lineage_group_id, n.subject_actor_ids,
                   COALESCE(f.metadata->'applicability', 'null'::jsonb) AS applicability,
                   f.revision_seq, f.created_at,
                   (f.is_superseded OR COALESCE(f.superseded_by_id, '') <> '') AS superseded
            FROM facts f
            JOIN memory_nodes n ON n.user_id = f.user_id AND n.id = f.node_id
                AND n.generation_id = f.generation_id AND n.node_type = 'fact'
            WHERE f.user_id = $1 AND n.workspace_id = $2 AND f.generation_id = $3
                AND n.partition_id = '' AND n.access_status IN ('', 'active', 'current')
                AND f.lineage_group_id = ANY($4)
            "#,
        )
        .bind(scope.user_id)
        .bind(scope.workspace_id)
        .bind(scope.generation_id)
        .bind(lineage_group_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("load_workspace_fact_heads", e))?;
        Ok(workspace_heads(revisions))
    }

    async fn search(&self, input: SearchInput) -> DomainResult<SearchResult> {
        let top_n = if input.top_n == 0 { 10 } else { input.top_n };
        let allowed_types = if input.memory_types.is_empty() {
            MemoryType::default_search_types(input.include_segments)
        } else {
            input.memory_types.clone()
        };
        let now = Utc::now();

        let (docs, score_by_node) = if input.query.trim().is_empty() {
            let docs = self
                .list_documents(
                    &input.user_id,
                    &input.generation_id,
                    &allowed_types,
                    top_n * 4,
                )
                .await?;
            (docs, HashMap::new())
        } else {
            let hits = self
                .search_keyword_matches(LexicalSearchInput {
                    user_id: input.user_id.clone(),
                    workspace_id: input.workspace_id.clone(),
                    partition_id: String::new(),
                    generation_id: input.generation_id.clone(),
                    query: input.query.clone(),
                    limit: top_n * 4,
                    allowed_types: allowed_types.clone(),
                    categories: input.categories.clone(),
                    topics: input.topics.clone(),
                })
                .await?;
            let node_ids: Vec<String> = hits.iter().map(|h| h.node_id.clone()).collect();
            let scores: HashMap<String, f64> =
                hits.into_iter().map(|h| (h.node_id, h.score)).collect();
            let docs = self
                .list_documents_by_node_ids(&input.user_id, &input.generation_id, &node_ids)
                .await?;
            (docs, scores)
        };

        let norm_cats: Vec<String> = input
            .categories
            .iter()
            .map(|c| normalize_category_filter(c))
            .filter(|c| !c.is_empty())
            .collect();
        let norm_topics = normalize_topics(input.topics.iter());

        let mut ranked = Vec::new();
        for mut doc in docs {
            if !input.workspace_id.trim().is_empty() && doc.workspace_id != input.workspace_id {
                continue;
            }
            if !norm_cats.is_empty() {
                let doc_cat = extract_doc_category(&doc.metadata);
                if !norm_cats.contains(&doc_cat) {
                    continue;
                }
            }
            if !norm_topics.is_empty() {
                let doc_topics = extract_doc_topics(&doc.metadata);
                if !doc_topics.iter().any(|t| norm_topics.contains(t)) {
                    continue;
                }
            }
            if !input.time_tiers.is_empty() && !input.time_tiers.contains(&doc.time_tier) {
                continue;
            }
            let activity =
                derive_activity_at(doc.activity_at, Some(doc.updated_at), Some(doc.created_at));
            if let Some(from) = input.date_from
                && activity < from
            {
                continue;
            }
            if let Some(to) = input.date_to
                && activity > to
            {
                continue;
            }
            if doc.memory_type == MemoryType::Fact
                && input.as_of.is_some()
                && !fact_valid_at(&doc, input.as_of, now)
            {
                continue;
            }
            let base = if input.query.trim().is_empty() {
                1.0
            } else {
                score_by_node.get(&doc.node_id).copied().unwrap_or(0.0)
            };
            let decay = time_decay(
                &doc.memory_type,
                Some(activity),
                doc.decay_factor,
                doc.importance,
                now,
            );
            let effective = base * doc.importance * decay * stale_penalty(&doc, now);
            if effective < input.min_score {
                continue;
            }
            doc.score = base;
            doc.effective_score = effective;
            ranked.push(doc);
        }

        ranked.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        let total = ranked.len();
        ranked.truncate(top_n);
        Ok(SearchResult {
            memories: ranked,
            total,
            ..Default::default()
        })
    }

    async fn search_keyword_matches(
        &self,
        input: LexicalSearchInput,
    ) -> DomainResult<Vec<KeywordMatch>> {
        let qterms = bm25_lookup_terms(&input.query);
        if qterms.is_empty() {
            return Ok(Vec::new());
        }
        let limit = if input.limit == 0 {
            20
        } else {
            input.limit as i64
        };
        let ws = resolve_workspace(&input.user_id, &input.workspace_id);
        let categories: Vec<String> = input
            .categories
            .iter()
            .map(|c| normalize_category_filter(c))
            .filter(|c| !c.is_empty())
            .collect();
        let topics = normalize_topics(input.topics.iter());
        let allowed_type_strs: Vec<String> = input
            .allowed_types
            .iter()
            .map(|t| t.as_str().to_string())
            .collect();

        // Use the same active, authorized documents for corpus statistics,
        // term frequencies and ranking. Restricting only the final hits
        // lets a hidden posting change IDF or displace a visible result.
        let restrict_docs = |qb: &mut QueryBuilder<Postgres>| {
            qb.push(
                " JOIN memory_nodes n ON n.user_id = d.user_id AND n.id = d.node_id \
                   AND n.workspace_id = d.workspace_id AND n.partition_id = d.partition_id \
                 WHERE n.access_status = 'active' AND d.user_id = ",
            );
            qb.push_bind(&input.user_id);
            qb.push(" AND d.workspace_id = ");
            qb.push_bind(&ws);
            if !input.partition_id.trim().is_empty() {
                qb.push(" AND (d.partition_id = ");
                qb.push_bind(&input.partition_id);
                qb.push(" OR d.partition_id = '')");
            } else {
                qb.push(" AND d.partition_id = ''");
            }
            if !input.generation_id.trim().is_empty() {
                qb.push(" AND (d.generation_id = ");
                qb.push_bind(&input.generation_id);
                qb.push(" OR (d.generation_id = '' AND d.node_type = 'key_memory'))");
            }
            if !allowed_type_strs.is_empty() {
                qb.push(" AND d.node_type = ANY(");
                qb.push_bind(&allowed_type_strs);
                qb.push(")");
            }
            if !categories.is_empty() {
                qb.push(" AND LOWER(d.category) = ANY(");
                qb.push_bind(&categories);
                qb.push(")");
            }
            if !topics.is_empty() {
                qb.push(" AND d.topics && ");
                qb.push_bind(&topics);
            }
        };

        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("WITH qterms(term, qweight, alternative) AS (VALUES ");
        {
            let mut sep = qb.separated(", ");
            for q in &qterms {
                sep.push("(");
                sep.push_bind_unseparated(q.text.clone());
                sep.push_unseparated("::TEXT, ");
                sep.push_bind_unseparated(q.weight);
                sep.push_unseparated(if q.alternative {
                    "::DOUBLE PRECISION, TRUE)"
                } else {
                    "::DOUBLE PRECISION, FALSE)"
                });
            }
        }

        qb.push(
            "), visible_docs AS MATERIALIZED ( \
             SELECT d.node_id, d.doc_len \
             FROM memory_search_docs d",
        );
        restrict_docs(&mut qb);

        qb.push(
            "), corpus AS ( \
             SELECT GREATEST(COUNT(*), 1)::DOUBLE PRECISION AS total_docs, \
                    GREATEST(COALESCE(AVG(doc_len), 1.0), 1.0)::DOUBLE PRECISION AS avg_dl \
             FROM visible_docs \
             ), matched_postings AS MATERIALIZED ( \
             SELECT p.term, p.node_id, p.tf, p.field_boost, d.doc_len \
             FROM memory_search_postings p \
             JOIN visible_docs d ON d.node_id = p.node_id \
             WHERE p.user_id = ",
        );
        // Expose the full lookup key to the planner. qterms is deduplicated
        // and still accounts for unmatched literals when computing IDF.
        qb.push_bind(&input.user_id);
        qb.push(" AND p.workspace_id = ").push_bind(&ws);
        if !input.generation_id.trim().is_empty() {
            // Only Key Memory may span generations via the empty key.
            qb.push(" AND p.generation_id IN (");
            qb.push_bind(&input.generation_id);
            qb.push(", '') AND (p.generation_id <> '' OR p.node_type = 'key_memory')");
        }
        let terms: Vec<_> = qterms.iter().map(|q| q.text.as_str()).collect();
        qb.push(" AND p.term = ANY(").push_bind(&terms).push(")");
        if !allowed_type_strs.is_empty() {
            qb.push(" AND p.node_type = ANY(");
            qb.push_bind(&allowed_type_strs);
            qb.push(")");
        }

        // Sum in a fixed order so identical features reach the node-ID
        // tiebreaker regardless of the order in which postings arrived.
        qb.push(
            "), term_df AS ( \
             SELECT qt.term, qt.qweight, COUNT(DISTINCT mp.node_id)::DOUBLE PRECISION AS df \
             FROM qterms qt \
             LEFT JOIN matched_postings mp ON mp.term = qt.term \
             GROUP BY qt.term, qt.qweight, qt.alternative \
             HAVING NOT qt.alternative OR COUNT(mp.node_id) > 0 \
             ), term_idf AS MATERIALIZED ( \
             SELECT td.term, \
                    CASE WHEN td.df <= 0 THEN \
                      0.5 * GREATEST(0.05, LN(((GREATEST(c.total_docs, 1.0) - 0.5) / 1.5) + 1.0)) * td.qweight \
                    ELSE \
                      GREATEST(0.05, LN(((c.total_docs - td.df + 0.5) / (td.df + 0.5)) + 1.0)) * td.qweight \
                    END AS idf \
             FROM term_df td CROSS JOIN corpus c \
             ), query_mass AS MATERIALIZED ( \
             SELECT GREATEST(COALESCE(SUM(idf ORDER BY term), 1.0), 0.05) AS total_idf FROM term_idf \
             ), scored AS MATERIALIZED ( \
             SELECT mp.node_id, \
                    COUNT(DISTINCT mp.term)::BIGINT AS matched_terms, \
                    SUM( \
                      ti.idf * ((mp.tf::DOUBLE PRECISION * (",
        );
        qb.push_bind(BM25_K1 + 1.0);
        qb.push(")) / (mp.tf::DOUBLE PRECISION + ");
        qb.push_bind(BM25_K1);
        qb.push(" * (");
        qb.push_bind(1.0 - BM25_B);
        qb.push(" + ");
        qb.push_bind(BM25_B);
        qb.push(
            " * (mp.doc_len::DOUBLE PRECISION / c.avg_dl)))) * mp.field_boost \
                      ORDER BY mp.term) AS raw_bm25, \
                    SUM(ti.idf ORDER BY mp.term) AS matched_idf \
             FROM matched_postings mp \
             JOIN term_idf ti ON ti.term = mp.term \
             CROSS JOIN corpus c \
             GROUP BY mp.node_id \
             ) SELECT s.node_id, \
                      LEAST(0.99, GREATEST(0.0, \
                        0.80 * (s.raw_bm25 / (s.raw_bm25 + GREATEST(2.8 * SQRT(qm.total_idf), 8.0))) \
                        + 0.20 * LEAST(1.0, s.matched_idf / GREATEST(qm.total_idf, 8.0)) \
                      )) AS score, \
                      s.matched_terms \
               FROM scored s CROSS JOIN query_mass qm \
               WHERE s.matched_terms > 0 \
               ORDER BY score DESC, s.matched_terms DESC, s.node_id ASC LIMIT ",
        );
        qb.push_bind(limit);

        let mut rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("search_keyword_matches bm25", e))?;

        // Indexed pg_trgm word-similarity fallback ONLY when exact tokenized postings produced
        // zero hits (e.g., partial code token or typo tolerance). Uses `<%` which leverages the
        // `gin_trgm_ops` index on `LOWER(memory_search_docs.search_text)` and handles short
        // queries against longer structured documents without whole-document Jaccard dilution.
        let needle = input.query.trim().to_lowercase();
        if rows.is_empty() && needle.chars().nth(2).is_some() {
            let mut fuzzy_tokens: Vec<String> = needle
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|t| t.chars().count() >= 3)
                .map(|t| t.to_string())
                .collect();
            fuzzy_tokens.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            fuzzy_tokens.dedup();
            fuzzy_tokens.truncate(6);
            if fuzzy_tokens.is_empty() {
                fuzzy_tokens.push(needle.clone());
            }

            let mut fqb: QueryBuilder<Postgres> = QueryBuilder::new("WITH fterms(tok) AS (VALUES ");
            {
                let mut sep = fqb.separated(", ");
                for tok in &fuzzy_tokens {
                    sep.push("(");
                    sep.push_bind_unseparated(tok.clone());
                    sep.push_unseparated("::TEXT)");
                }
            }
            fqb.push(
                ") SELECT d.node_id, \
                         LEAST(0.75, GREATEST(0.25, \
                           AVG(word_similarity(ft.tok, LOWER(d.search_text)))::DOUBLE PRECISION \
                           * LEAST(1.0, 0.70 + 0.15 * COUNT(DISTINCT ft.tok)::DOUBLE PRECISION) \
                         )) AS score, \
                         COUNT(DISTINCT ft.tok)::BIGINT AS matched_terms \
                  FROM fterms ft \
                  JOIN memory_search_docs d ON ft.tok <% LOWER(d.search_text)",
            );
            restrict_docs(&mut fqb);
            fqb.push(
                " GROUP BY d.node_id ORDER BY score DESC, matched_terms DESC, d.node_id ASC LIMIT ",
            );
            fqb.push_bind(limit);

            rows = fqb
                .build()
                .fetch_all(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("search_keyword_matches pg_trgm", e))?;
        }

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let matched: i64 = get_col(&r, "matched_terms")?;
            out.push(KeywordMatch {
                node_id: get_col(&r, "node_id")?,
                score: get_col(&r, "score")?,
                matched_terms: matched.max(0) as usize,
            });
        }

        Ok(out)
    }

    async fn search_facts_at(&self, input: SearchInput) -> DomainResult<Vec<MemoryDocument>> {
        let now = Utc::now();
        let top_n = if input.top_n == 0 { 20 } else { input.top_n };

        let docs: Vec<MemoryDocument> = if let Some(known_at) = input.known_at {
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT h.document, n.workspace_id, n.partition_id \
                 FROM memory_fact_history h \
                 JOIN memory_nodes n ON n.user_id = h.user_id AND n.id = h.node_id AND n.access_status <> 'source_invalidated' \
                 WHERE h.user_id = ",
            );
            qb.push_bind(&input.user_id);
            if !input.workspace_id.trim().is_empty() {
                qb.push(" AND n.workspace_id = ");
                qb.push_bind(&input.workspace_id);
            }
            if !input.generation_id.trim().is_empty() {
                qb.push(" AND h.generation_id = ");
                qb.push_bind(&input.generation_id);
            }
            qb.push(" AND h.recorded_at <= ");
            qb.push_bind(known_at);
            qb.push(" AND (h.recorded_to IS NULL OR h.recorded_to > ");
            qb.push_bind(known_at);
            qb.push(")");

            let rows = qb
                .build()
                .fetch_all(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("search_facts_at history", e))?;

            let mut items = Vec::with_capacity(rows.len());
            for r in rows {
                let raw_doc: Value = get_col(&r, "document")?;
                let mut doc: MemoryDocument = serde_json::from_value(raw_doc)
                    .map_err(|e| DomainError::Internal(format!("decode fact snapshot: {e}")))?;
                doc.workspace_id = get_col(&r, "workspace_id")?;
                doc.partition_id = get_col(&r, "partition_id")?;
                items.push(doc);
            }
            items
        } else {
            self.list_documents(
                &input.user_id,
                &input.generation_id,
                &[MemoryType::Fact],
                top_n * 4,
            )
            .await?
        };

        let terms = extract_query_terms(&input.query);
        let mut out: Vec<MemoryDocument> = docs
            .into_iter()
            .filter(|d| {
                (input.workspace_id.trim().is_empty() || d.workspace_id == input.workspace_id)
                    && fact_valid_at(d, input.as_of, now)
                    && (terms.is_empty()
                        || terms
                            .iter()
                            .any(|t| d.content.to_lowercase().contains(t.as_str())))
            })
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        out.truncate(top_n);
        Ok(out)
    }

    async fn list_fact_lineage(
        &self,
        user_id: &str,
        generation_id: &str,
        fact_id: &str,
    ) -> DomainResult<FactLineage> {
        let target = self
            .get_document_in_generation(user_id, generation_id, fact_id, MemoryType::Fact)
            .await?;
        let group_id = metadata_string(&target.metadata, "lineage_group_id");
        if group_id.is_empty() {
            return Ok(lineage_for(&target, [&target]));
        }

        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(Self::UNIFIED_DOCS_CTE);
        qb.push(" SELECT * FROM all_docs WHERE user_id = ");
        qb.push_bind(user_id);
        qb.push(" AND node_type = 'fact' AND (");
        qb.push_bind(generation_id);
        qb.push(" = '' OR generation_id = ");
        qb.push_bind(generation_id);
        qb.push(") AND metadata->>'lineage_group_id' = ");
        qb.push_bind(&group_id);
        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_fact_lineage", e))?;
        let docs: Vec<MemoryDocument> = rows
            .iter()
            .map(Self::decode_unified_doc_row)
            .collect::<DomainResult<_>>()?;
        Ok(lineage_for(&target, &docs))
    }

    async fn match_entity_names(
        &self,
        user_id: &str,
        generation_id: &str,
        scope: &str,
        names: &[String],
    ) -> DomainResult<Vec<EntityNameMatch>> {
        let normalized: Vec<String> = names
            .iter()
            .map(|n| EntityAlias::normalize(n))
            .filter(|n| !n.is_empty())
            .collect();
        if normalized.is_empty() {
            return Ok(Vec::new());
        }

        let mut out: HashMap<String, EntityNameMatch> = HashMap::new();

        // Uses `memory_items_entity_name_lookup` index from migration 202610270002.
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT mi.node_id, mi.id AS entity_id, \
             COALESCE(NULLIF(BTRIM(mi.metadata->>'canonical_name'), ''), mi.title) AS canonical_name \
             FROM memory_items mi WHERE mi.user_id = ",
        );
        qb.push_bind(user_id);
        if !generation_id.trim().is_empty() {
            qb.push(" AND mi.generation_id = ");
            qb.push_bind(generation_id);
        }
        qb.push(
            " AND mi.item_type = 'entity' AND mi.deleted_at IS NULL \
             AND LOWER(BTRIM(mi.metadata->>'canonical_name')) IN (",
        );
        {
            let mut sep = qb.separated(", ");
            for n in &normalized {
                sep.push_bind(n);
            }
        }
        qb.push(")");

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("match_entity_names direct", e))?;
        for r in rows {
            let node_id: String = get_col(&r, "node_id")?;
            let entity_id: String = get_col(&r, "entity_id")?;
            let canonical_name: String = get_col(&r, "canonical_name")?;
            out.insert(
                node_id.clone(),
                EntityNameMatch {
                    node_id,
                    entity_id,
                    canonical_name: canonical_name.clone(),
                    matched_name: canonical_name,
                    score: 1.0,
                },
            );
        }

        // Confirmed entity aliases.
        let mut aqb: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT target_node_id, alias FROM entity_aliases WHERE user_id = ");
        aqb.push_bind(user_id);
        if !generation_id.trim().is_empty() {
            aqb.push(" AND generation_id = ");
            aqb.push_bind(generation_id);
        }
        if !scope.trim().is_empty() {
            aqb.push(" AND (scope = '' OR scope = ");
            aqb.push_bind(scope);
            aqb.push(")");
        }
        aqb.push(" AND status = 'confirmed' AND alias IN (");
        {
            let mut sep = aqb.separated(", ");
            for n in &normalized {
                sep.push_bind(n);
            }
        }
        aqb.push(")");

        let arows = aqb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("match_entity_names alias", e))?;
        for r in arows {
            let node_id: String = get_col(&r, "target_node_id")?;
            let alias: String = get_col(&r, "alias")?;
            out.entry(node_id.clone())
                .or_insert_with(|| EntityNameMatch {
                    node_id: node_id.clone(),
                    entity_id: node_id,
                    canonical_name: alias.clone(),
                    matched_name: alias,
                    score: 0.95,
                });
        }

        let mut list: Vec<EntityNameMatch> = out.into_values().collect();
        list.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        Ok(list)
    }

    async fn list_entity_aliases(
        &self,
        user_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<EntityAlias>> {
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, generation_id, scope, alias,
                   COALESCE(source_node_id, '') AS source_node_id,
                   target_node_id, status, reason, created_at, updated_at
            FROM entity_aliases
            WHERE user_id = $1 AND ($2 = '' OR generation_id = $2)
            ORDER BY alias ASC, id ASC
            "#,
        )
        .bind(user_id)
        .bind(generation_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_entity_aliases", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(EntityAlias {
                workspace_id: String::new(),
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                generation_id: get_col(&r, "generation_id")?,
                scope: get_col(&r, "scope")?,
                alias: get_col(&r, "alias")?,
                source_node_id: get_col(&r, "source_node_id")?,
                target_node_id: get_col(&r, "target_node_id")?,
                status: get_col(&r, "status")?,
                reason: get_col(&r, "reason")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }

    async fn put_entity_alias(&self, mut alias: EntityAlias) -> DomainResult<EntityAlias> {
        alias.validate()?;
        if alias.id.is_empty() {
            alias.id = Uuid::new_v4().to_string();
        }
        alias.alias = EntityAlias::normalize(&alias.alias);
        let source_node = if alias.source_node_id.trim().is_empty() {
            None
        } else {
            Some(alias.source_node_id.clone())
        };

        let row = sqlx::query(
            r#"
            INSERT INTO entity_aliases (
                id, user_id, generation_id, scope, alias, source_node_id,
                target_node_id, status, reason, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), NOW())
            ON CONFLICT (user_id, generation_id, scope, alias, target_node_id) DO UPDATE SET
                source_node_id = EXCLUDED.source_node_id,
                status = EXCLUDED.status,
                reason = EXCLUDED.reason,
                updated_at = NOW()
            RETURNING id, created_at, updated_at
            "#,
        )
        .bind(&alias.id)
        .bind(&alias.user_id)
        .bind(&alias.generation_id)
        .bind(&alias.scope)
        .bind(&alias.alias)
        .bind(&source_node)
        .bind(&alias.target_node_id)
        .bind(&alias.status)
        .bind(&alias.reason)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("put_entity_alias", e))?;

        alias.id = get_col(&row, "id")?;
        alias.created_at = get_col(&row, "created_at")?;
        alias.updated_at = get_col(&row, "updated_at")?;
        Ok(alias)
    }

    async fn replace_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
        keywords: Vec<MemoryKeywordRecord>,
    ) -> DomainResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("replace_keywords begin", e))?;
        sqlx::query("DELETE FROM memory_keywords WHERE user_id = $1 AND summary_id = $2")
            .bind(user_id)
            .bind(summary_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_keywords delete", e))?;

        let mut kw_texts = Vec::with_capacity(keywords.len());
        for kw in keywords {
            let id = if kw.id.is_empty() {
                Uuid::new_v4().to_string()
            } else {
                kw.id
            };
            kw_texts.push(kw.keyword.clone());
            sqlx::query(
                r#"
                INSERT INTO memory_keywords (id, user_id, summary_id, keyword, weight, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                "#,
            )
            .bind(&id)
            .bind(user_id)
            .bind(summary_id)
            .bind(&kw.keyword)
            .bind(kw.weight)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_keywords insert", e))?;
        }
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("replace_keywords commit", e))?;

        // Re-index the owning summary node with its refreshed keywords.
        if let Ok(summary_doc) = self
            .get_document(user_id, summary_id, MemoryType::Summary)
            .await
        {
            let ws = resolve_workspace(&summary_doc.user_id, &summary_doc.workspace_id);
            let payload = build_search_index_payload(&summary_doc, &kw_texts);
            let mut rtx = self
                .pool
                .begin()
                .await
                .map_err(|e| map_sqlx_err("replace_keywords reindex begin", e))?;
            Self::upsert_search_index_tx(
                &mut rtx,
                SearchIndexScope {
                    user_id: &summary_doc.user_id,
                    workspace_id: &ws,
                    partition_id: &summary_doc.partition_id,
                    generation_id: &summary_doc.generation_id,
                },
                &summary_doc.node_id,
                &MemoryType::Summary,
                &payload,
            )
            .await?;
            rtx.commit()
                .await
                .map_err(|e| map_sqlx_err("replace_keywords reindex commit", e))?;
        }
        Ok(())
    }

    async fn list_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
    ) -> DomainResult<Vec<MemoryKeywordRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, summary_id, keyword, weight, created_at, updated_at
            FROM memory_keywords
            WHERE user_id = $1 AND summary_id = $2
            ORDER BY weight DESC, keyword ASC
            "#,
        )
        .bind(user_id)
        .bind(summary_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_keywords", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(MemoryKeywordRecord {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                summary_id: get_col(&r, "summary_id")?,
                keyword: get_col(&r, "keyword")?,
                weight: get_col(&r, "weight")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }

    async fn get_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<Option<KeyMemory>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let row = sqlx::query(
            r#"
            SELECT k.id, k.node_id, k.user_id, k.workspace_id, k.key, k.value,
                   COALESCE(k.category, '') AS category, COALESCE(k.source, '') AS source,
                   k.review_status, k.last_confirmed_at,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   k.created_at, k.updated_at
            FROM key_memories k
            JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
            WHERE k.user_id = $1 AND k.workspace_id = $2 AND k.key = $3 AND k.deleted_at IS NULL
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_key_memory", e))?;

        row.as_ref().map(decode_key_memory_row).transpose()
    }

    async fn get_key_memory_by_id(
        &self,
        user_id: &str,
        id: &str,
    ) -> DomainResult<Option<KeyMemory>> {
        let row = sqlx::query(
            r#"
            SELECT k.id, k.node_id, k.user_id, k.workspace_id, k.key, k.value,
                   COALESCE(k.category, '') AS category, COALESCE(k.source, '') AS source,
                   k.review_status, k.last_confirmed_at,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   k.created_at, k.updated_at
            FROM key_memories k
            JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
            WHERE k.user_id = $1 AND k.id = $2 AND k.deleted_at IS NULL
            LIMIT 1
            "#,
        )
        .bind(user_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_key_memory_by_id", e))?;

        row.as_ref().map(decode_key_memory_row).transpose()
    }

    async fn count_key_memories(&self, user_id: &str, workspace_id: &str) -> DomainResult<usize> {
        let ws = resolve_workspace(user_id, workspace_id);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM key_memories WHERE user_id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
        )
        .bind(user_id)
        .bind(&ws)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("count_key_memories", e))?;
        Ok(count.max(0) as usize)
    }

    async fn list_key_memories(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<KeyMemory>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let limit = if limit == 0 { 100 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT k.id, k.node_id, k.user_id, k.workspace_id, k.key, k.value,
                   COALESCE(k.category, '') AS category, COALESCE(k.source, '') AS source,
                   k.review_status, k.last_confirmed_at,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   k.created_at, k.updated_at
            FROM key_memories k
            JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
            WHERE k.user_id = $1 AND k.workspace_id = $2 AND k.deleted_at IS NULL
            ORDER BY k.updated_at DESC, k.key ASC
            LIMIT $3
            "#,
        )
        .bind(user_id)
        .bind(&ws)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_key_memories", e))?;

        rows.iter().map(decode_key_memory_row).collect()
    }

    async fn search_key_memories(&self, query: KeyMemoryQuery) -> DomainResult<Vec<KeyMemory>> {
        let ws = resolve_workspace(&query.user_id, &query.workspace_id);
        let limit = if query.limit == 0 {
            50
        } else {
            query.limit as i64
        };
        let pattern = format!("%{}%", query.query.trim().to_lowercase());

        let rows = sqlx::query(
            r#"
            SELECT k.id, k.node_id, k.user_id, k.workspace_id, k.key, k.value,
                   COALESCE(k.category, '') AS category, COALESCE(k.source, '') AS source,
                   k.review_status, k.last_confirmed_at,
                   n.importance, n.decay_factor, n.activity_at, n.time_tier,
                   k.created_at, k.updated_at
            FROM key_memories k
            JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
            WHERE k.user_id = $1 AND k.workspace_id = $2 AND k.deleted_at IS NULL
              AND ($3 = '' OR COALESCE(k.category, '') = $3)
              AND ($4 = '%%' OR LOWER(k.key) LIKE $4 OR LOWER(k.value) LIKE $4)
            ORDER BY k.updated_at DESC, k.key ASC
            LIMIT $5
            "#,
        )
        .bind(&query.user_id)
        .bind(&ws)
        .bind(&query.category)
        .bind(&pattern)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("search_key_memories", e))?;

        rows.iter().map(decode_key_memory_row).collect()
    }

    async fn upsert_key_memory(&self, mut km: KeyMemory) -> DomainResult<()> {
        let now = Utc::now();
        km.workspace_id = resolve_workspace(&km.user_id, &km.workspace_id);
        if km.id.is_empty() {
            km.id = Uuid::new_v4().to_string();
        }
        if km.node_id.is_empty() {
            km.node_id = format!("node:key_memory:{}", km.id);
        }
        if km.review_status.is_empty() {
            km.review_status = "pending".into();
        }
        let activity = derive_activity_at(km.activity_at, Some(km.updated_at), Some(km.created_at));
        let tier = classify_time_tier(Some(activity), now);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("upsert_key_memory begin", e))?;

        sqlx::query(
            r#"
            INSERT INTO memory_nodes (
                id, user_id, workspace_id, partition_id, generation_id, node_type, entity_id,
                importance, decay_factor, activity_at, time_tier, embedding_status,
                access_status, created_at, updated_at
            )
            VALUES ($1, $2, $3, '', '', 'key_memory', $4, $5, $6, $7, $8, 'pending', 'active', NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                importance = EXCLUDED.importance,
                decay_factor = EXCLUDED.decay_factor,
                activity_at = EXCLUDED.activity_at,
                time_tier = EXCLUDED.time_tier,
                embedding_status = 'pending',
                revision = memory_nodes.revision + 1,
                updated_at = NOW()
            "#,
        )
        .bind(&km.node_id)
        .bind(&km.user_id)
        .bind(&km.workspace_id)
        .bind(&km.id)
        .bind(km.importance)
        .bind(km.decay_factor)
        .bind(activity)
        .bind(tier.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("upsert_key_memory node", e))?;

        sqlx::query(
            r#"
            INSERT INTO key_memories (
                id, user_id, workspace_id, partition_id, node_id, key, value,
                category, source, review_status, last_confirmed_at, deleted_at,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, '', $4, $5, $6, $7, $8, $9, $10, NULL, NOW(), NOW())
            ON CONFLICT (user_id, workspace_id, partition_id, key) DO UPDATE SET
                value = EXCLUDED.value,
                category = EXCLUDED.category,
                source = EXCLUDED.source,
                review_status = EXCLUDED.review_status,
                last_confirmed_at = EXCLUDED.last_confirmed_at,
                deleted_at = NULL,
                updated_at = NOW()
            "#,
        )
        .bind(&km.id)
        .bind(&km.user_id)
        .bind(&km.workspace_id)
        .bind(&km.node_id)
        .bind(&km.key)
        .bind(&km.value)
        .bind(&km.category)
        .bind(&km.source)
        .bind(&km.review_status)
        .bind(km.last_confirmed_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("upsert_key_memory row", e))?;

        let km_payload = build_key_memory_search_payload(&km);
        Self::upsert_search_index_tx(
            &mut tx,
            SearchIndexScope {
                user_id: &km.user_id,
                workspace_id: &km.workspace_id,
                partition_id: "",
                generation_id: "",
            },
            &km.node_id,
            &MemoryType::KeyMemory,
            &km_payload,
        )
        .await?;

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("upsert_key_memory commit", e))?;
        Ok(())
    }

    async fn delete_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("delete_key_memory begin", e))?;
        let node_ids: Vec<String> = sqlx::query_scalar(
            "UPDATE key_memories SET deleted_at = NOW(), updated_at = NOW() \
             WHERE user_id = $1 AND workspace_id = $2 AND key = $3 AND deleted_at IS NULL \
             RETURNING node_id",
        )
        .bind(user_id)
        .bind(&ws)
        .bind(key)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("delete_key_memory", e))?;
        for node_id in node_ids {
            Self::delete_search_index_tx(&mut tx, user_id, &node_id).await?;
        }
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("delete_key_memory commit", e))?;
        Ok(())
    }

    async fn link_documents(&self, mut relation: MemoryRelation) -> DomainResult<()> {
        if relation.id.is_empty() {
            relation.id = Uuid::new_v4().to_string();
        }
        let source = if relation.source.is_empty() {
            "analysis"
        } else {
            &relation.source
        };
        let meta = serde_json::to_value(&relation.metadata).unwrap_or_else(|_| json!({}));

        sqlx::query(
            r#"
            INSERT INTO memory_relations (
                id, generation_id, user_id, src_node_id, dst_node_id,
                relation_type, weight, source, metadata, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), NOW())
            ON CONFLICT (user_id, src_node_id, dst_node_id, relation_type) DO UPDATE SET
                generation_id = EXCLUDED.generation_id,
                weight = EXCLUDED.weight,
                source = EXCLUDED.source,
                metadata = EXCLUDED.metadata,
                updated_at = NOW()
            "#,
        )
        .bind(&relation.id)
        .bind(&relation.generation_id)
        .bind(&relation.user_id)
        .bind(&relation.src_node_id)
        .bind(&relation.dst_node_id)
        .bind(&relation.relation_type)
        .bind(relation.weight)
        .bind(source)
        .bind(&meta)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("link_documents", e))?;
        Ok(())
    }

    async fn delete_relations_by_target(
        &self,
        user_id: &str,
        target_node_id: &str,
        relation_type: &str,
    ) -> DomainResult<()> {
        sqlx::query(
            "DELETE FROM memory_relations WHERE user_id = $1 AND dst_node_id = $2 AND ($3 = '' OR relation_type = $3)",
        )
        .bind(user_id)
        .bind(target_node_id)
        .bind(relation_type)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("delete_relations_by_target", e))?;
        Ok(())
    }

    async fn list_relations(
        &self,
        user_id: &str,
        generation_id: &str,
        node_ids: &[String],
        depth: usize,
    ) -> DomainResult<Vec<MemoryRelation>> {
        self.recall_relations(RelationQuery {
            user_id: user_id.to_string(),
            generation_id: generation_id.to_string(),
            node_ids: node_ids.to_vec(),
            max_hops: depth.clamp(1, 4),
            ..Default::default()
        })
        .await
    }

    async fn recall_relations(&self, query: RelationQuery) -> DomainResult<Vec<MemoryRelation>> {
        validate_relation_mode(&query.mode)?;
        let q = query.normalized();
        let pool = self.pool.clone();
        let user_id = q.user_id.clone();
        let workspace_id = resolve_workspace(&q.user_id, &q.workspace_id);
        let generation_id = q.generation_id.clone();
        let min_weight = q.min_weight;
        let max_edges_per_node = q.max_edges_per_node as i64;
        let mode = q.mode.clone();

        walk_relations(q, move |frontier| {
            let pool = pool.clone();
            let user_id = user_id.clone();
            let workspace_id = workspace_id.clone();
            let generation_id = generation_id.clone();
            let mode = mode.clone();
            async move {
                if frontier.is_empty() {
                    return Ok(Vec::new());
                }
                let allowed_types = relation_types_for_mode(&mode);
                let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
                    "SELECT e.id, e.generation_id, e.user_id, e.src_node_id, e.dst_node_id, \
                     e.relation_type, e.weight, e.source, e.metadata, e.created_at \
                     FROM memory_relations e \
                     JOIN memory_nodes src ON src.user_id = e.user_id AND src.id = e.src_node_id \
                     JOIN memory_nodes dst ON dst.user_id = e.user_id AND dst.id = e.dst_node_id \
                     WHERE src.partition_id = '' AND dst.partition_id = '' \
                       AND src.access_status IN ('active', 'current') \
                       AND dst.access_status IN ('active', 'current') \
                       AND src.workspace_id = dst.workspace_id AND src.workspace_id = ",
                );
                qb.push_bind(&workspace_id);
                qb.push(" AND e.user_id = ");
                qb.push_bind(&user_id);
                if !generation_id.trim().is_empty() {
                    qb.push(" AND e.generation_id = ");
                    qb.push_bind(&generation_id);
                    qb.push(
                        " AND (src.generation_id = e.generation_id OR \
                              (src.generation_id = '' AND src.node_type = 'key_memory')) \
                          AND (dst.generation_id = e.generation_id OR \
                              (dst.generation_id = '' AND dst.node_type = 'key_memory'))",
                    );
                }
                qb.push(" AND e.weight >= ");
                qb.push_bind(min_weight);
                qb.push(" AND e.relation_type IN (");
                {
                    let mut sep = qb.separated(", ");
                    for ty in &allowed_types {
                        sep.push_bind(*ty);
                    }
                }
                qb.push(") AND (");
                if mode == "dependencies" {
                    qb.push("e.src_node_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in &frontier {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                } else if mode == "dependents" {
                    qb.push("e.dst_node_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in &frontier {
                        sep.push_bind(id);
                    }
                    sep.push_unseparated(")");
                } else {
                    qb.push("e.src_node_id IN (");
                    {
                        let mut sep = qb.separated(", ");
                        for id in &frontier {
                            sep.push_bind(id);
                        }
                    }
                    qb.push(") OR e.dst_node_id IN (");
                    {
                        let mut sep = qb.separated(", ");
                        for id in &frontier {
                            sep.push_bind(id);
                        }
                    }
                    qb.push(")");
                }
                qb.push(") ORDER BY e.weight DESC, e.id ASC LIMIT ");
                qb.push_bind(max_edges_per_node * (frontier.len() as i64));

                let rows = qb
                    .build()
                    .fetch_all(&pool)
                    .await
                    .map_err(|e| map_sqlx_err("recall_relations", e))?;

                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    let meta: Value = get_col(&r, "metadata")?;
                    out.push(MemoryRelation {
                        id: get_col(&r, "id")?,
                        generation_id: get_col(&r, "generation_id")?,
                        user_id: get_col(&r, "user_id")?,
                        workspace_id: workspace_id.clone(),
                        src_node_id: get_col(&r, "src_node_id")?,
                        dst_node_id: get_col(&r, "dst_node_id")?,
                        relation_type: get_col(&r, "relation_type")?,
                        weight: get_col(&r, "weight")?,
                        source: get_col(&r, "source")?,
                        metadata: decode_json_map(meta),
                        created_at: get_col(&r, "created_at")?,
                    });
                }
                Ok(out)
            }
        })
        .await
    }

    async fn replace_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("replace_evidences begin", e))?;
        sqlx::query("DELETE FROM memory_evidences WHERE user_id = $1 AND node_id = $2")
            .bind(user_id)
            .bind(node_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("replace_evidences delete", e))?;

        for ev in evidences {
            insert_evidence_tx(&mut tx, user_id, node_id, ev).await?;
        }
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("replace_evidences commit", e))?;
        Ok(())
    }

    async fn merge_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("merge_evidences begin", e))?;
        for ev in evidences {
            insert_evidence_tx(&mut tx, user_id, node_id, ev).await?;
        }
        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("merge_evidences commit", e))?;
        Ok(())
    }

    async fn list_evidences(
        &self,
        user_id: &str,
        node_id: &str,
    ) -> DomainResult<Vec<MemoryEvidence>> {
        let rows = sqlx::query(
            r#"
            SELECT id, generation_id, user_id, node_id, conversation_id, sequence_num,
                   COALESCE(part_id, '') AS part_id, COALESCE(artifact_id, '') AS artifact_id,
                   page_index, start_ms, end_ms, evidence_kind,
                   COALESCE(excerpt_text, '') AS excerpt_text, weight, metadata, created_at
            FROM memory_evidences
            WHERE user_id = $1 AND node_id = $2
            ORDER BY sequence_num ASC, start_ms ASC
            "#,
        )
        .bind(user_id)
        .bind(node_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_evidences", e))?;

        rows.iter().map(decode_evidence_row).collect()
    }

    async fn list_evidences_by_node_ids(
        &self,
        user_id: &str,
        node_ids: &[String],
    ) -> DomainResult<Vec<MemoryEvidence>> {
        if node_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT id, generation_id, user_id, node_id, conversation_id, sequence_num, \
             COALESCE(part_id, '') AS part_id, COALESCE(artifact_id, '') AS artifact_id, \
             page_index, start_ms, end_ms, evidence_kind, \
             COALESCE(excerpt_text, '') AS excerpt_text, weight, metadata, created_at \
             FROM memory_evidences WHERE user_id = ",
        );
        qb.push_bind(user_id);
        qb.push(" AND node_id IN (");
        let mut sep = qb.separated(", ");
        for id in node_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(") ORDER BY node_id ASC, sequence_num ASC, start_ms ASC");

        let rows = qb
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_evidences_by_node_ids", e))?;
        rows.iter().map(decode_evidence_row).collect()
    }
}

async fn insert_evidence_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    user_id: &str,
    node_id: &str,
    ev: MemoryEvidence,
) -> DomainResult<()> {
    let id = if ev.id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        ev.id
    };
    let part_id = if ev.part_id.is_empty() {
        None
    } else {
        Some(ev.part_id)
    };
    let artifact_id = if ev.artifact_id.is_empty() {
        None
    } else {
        Some(ev.artifact_id)
    };
    let meta = serde_json::to_value(&ev.metadata).unwrap_or_else(|_| json!({}));

    sqlx::query(
        r#"
        INSERT INTO memory_evidences (
            id, generation_id, user_id, node_id, conversation_id, sequence_num,
            part_id, artifact_id, page_index, start_ms, end_ms, evidence_kind,
            excerpt_text, weight, metadata, created_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, NOW())
        ON CONFLICT (id) DO NOTHING
        "#,
    )
    .bind(&id)
    .bind(&ev.generation_id)
    .bind(user_id)
    .bind(node_id)
    .bind(&ev.conversation_id)
    .bind(ev.sequence_num)
    .bind(&part_id)
    .bind(&artifact_id)
    .bind(ev.page_index)
    .bind(ev.start_ms)
    .bind(ev.end_ms)
    .bind(&ev.evidence_kind)
    .bind(&ev.excerpt_text)
    .bind(ev.weight)
    .bind(&meta)
    .execute(&mut **tx)
    .await
    .map_err(|e| map_sqlx_err("insert memory_evidences", e))?;
    Ok(())
}

fn decode_evidence_row(row: &sqlx::postgres::PgRow) -> DomainResult<MemoryEvidence> {
    let meta: Value = get_col(row, "metadata")?;
    Ok(MemoryEvidence {
        id: get_col(row, "id")?,
        generation_id: get_col(row, "generation_id")?,
        user_id: get_col(row, "user_id")?,
        node_id: get_col(row, "node_id")?,
        conversation_id: get_col(row, "conversation_id")?,
        sequence_num: get_col(row, "sequence_num")?,
        part_id: get_col(row, "part_id")?,
        artifact_id: get_col(row, "artifact_id")?,
        page_index: get_col(row, "page_index")?,
        start_ms: get_col(row, "start_ms")?,
        end_ms: get_col(row, "end_ms")?,
        evidence_kind: get_col(row, "evidence_kind")?,
        excerpt_text: get_col(row, "excerpt_text")?,
        weight: get_col(row, "weight")?,
        metadata: decode_json_map(meta),
        created_at: get_col(row, "created_at")?,
    })
}

fn decode_key_memory_row(row: &sqlx::postgres::PgRow) -> DomainResult<KeyMemory> {
    let tier_str: String = get_col(row, "time_tier")?;
    let activity_at: Option<DateTime<Utc>> = get_col(row, "activity_at")?;
    let updated_at: DateTime<Utc> = get_col(row, "updated_at")?;
    Ok(KeyMemory {
        id: get_col(row, "id")?,
        node_id: get_col(row, "node_id")?,
        user_id: get_col(row, "user_id")?,
        workspace_id: get_col(row, "workspace_id")?,
        key: get_col(row, "key")?,
        value: get_col(row, "value")?,
        category: get_col(row, "category")?,
        source: get_col(row, "source")?,
        review_status: get_col(row, "review_status")?,
        last_confirmed_at: get_col(row, "last_confirmed_at")?,
        importance: get_col(row, "importance")?,
        decay_factor: get_col(row, "decay_factor")?,
        activity_at,
        time_tier: TimeTier::parse(&tier_str)
            .unwrap_or_else(|| classify_time_tier(activity_at.or(Some(updated_at)), Utc::now())),
        effective_score: 0.0,
        metadata: HashMap::new(),
        created_at: get_col(row, "created_at")?,
        updated_at,
    })
}
