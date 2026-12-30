//! MemStation storage layer: async repository traits, PostgreSQL (`sqlx`) implementation,
//! unified `VectorStore` (`pgvector`, Qdrant, Milvus, in-memory), zero-dependency `InMemoryStore`,
//! local filesystem `BlobStore`, HMAC-chained `DeletionJournal`, and versioned SQL migrator.

pub mod blob;
pub mod graph_walk;
mod ingestion;
pub mod journal;
pub mod lexical;
mod lineage;
pub mod memory_store;
pub mod migrate;
pub mod models;
pub mod postgres;
pub mod traits;
pub mod vector;

pub use blob::{LocalBlobStore, validate_relative_key};
pub use graph_walk::walk_relations;
pub use journal::FileDeletionJournal;
pub use memory_store::InMemoryStore;
pub use migrate::{MigrationFile, default_migrations_dir, discover_migrations, run_migrations};
pub use models::*;
pub use postgres::PostgresStore;
pub use traits::*;
pub use vector::{
    InMemoryVectorStore, MilvusVectorStore, PgVectorStore, QdrantVectorStore, cosine_similarity,
    format_pgvector, pgvector_ann_cast,
};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::{Duration, Utc};
    use memstation_domain::{
        AICall, AIUsageQuery, Agent, AuditEvent, CandidateInput, ConversationRecord,
        ConversationSegment, DomainError, EntityAlias, ForgetSelector, IngestBatch, Integration,
        KeyMemory, MEMORY_RELATION_DEPENDS_ON, MEMORY_RELATION_SUPPORTS, MemoryDocument,
        MemoryEvidence, MemoryGeneration, MemoryJob, MemoryRelation, MemoryType, MessagePart,
        MessagePartArtifact, MessageRole, Mode, OutboxEvent, Partition, Protocol, Provider,
        PublicationInput, RelationQuery, SearchInput, SourceEvent, SourcePart, UnifiedMessage,
        UsageRecord, UserRecord, UserSetting, WindowInput, Workspace, WorkspaceQuery,
        personal_workspace_id,
    };
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn in_memory_store_memory_keyword_search_and_fact_lineage() {
        let store = InMemoryStore::new();
        let now = Utc::now();
        let ws = personal_workspace_id("u1");

        // Store two fact revisions in the same lineage group + a summary with keywords.
        let mut fact_v1 = MemoryDocument {
            id: "fact-1".into(),
            node_id: "node:fact:1".into(),
            generation_id: "gen-1".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-1".into(),
            memory_type: MemoryType::Fact,
            content: "User lives in Seattle and works on distributed systems".into(),
            importance: 1.2,
            decay_factor: 1.0,
            valid_from: Some(now - Duration::days(30)),
            valid_to: Some(now - Duration::days(5)),
            created_at: now - Duration::days(30),
            updated_at: now - Duration::days(30),
            ..Default::default()
        };
        fact_v1
            .metadata
            .insert("fact_key".into(), Value::String("user.city".into()));
        fact_v1.metadata.insert("revision_seq".into(), json!(1));
        fact_v1
            .metadata
            .insert("is_superseded".into(), Value::Bool(true));
        fact_v1
            .metadata
            .insert("superseded_by_id".into(), Value::String("fact-2".into()));

        let mut fact_v2 = MemoryDocument {
            id: "fact-2".into(),
            node_id: "node:fact:2".into(),
            generation_id: "gen-1".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-2".into(),
            memory_type: MemoryType::Fact,
            content: "User relocated to Tokyo and builds Rust storage engines".into(),
            importance: 1.5,
            decay_factor: 1.0,
            valid_from: Some(now - Duration::days(5)),
            created_at: now - Duration::days(5),
            updated_at: now - Duration::days(5),
            ..Default::default()
        };
        fact_v2
            .metadata
            .insert("fact_key".into(), Value::String("user.city".into()));
        fact_v2.metadata.insert("revision_seq".into(), json!(2));

        let summary = MemoryDocument {
            id: "sum-1".into(),
            node_id: "node:summary:1".into(),
            generation_id: "gen-1".into(),
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            conversation_id: "conv-2".into(),
            memory_type: MemoryType::Summary,
            content: "Discussed Rust async repository architecture and PostgreSQL migrations"
                .into(),
            importance: 1.1,
            decay_factor: 1.0,
            created_at: now - Duration::days(1),
            updated_at: now - Duration::days(1),
            ..Default::default()
        };

        store.store_document(fact_v1).await.unwrap();
        store.store_document(fact_v2).await.unwrap();
        store.store_document(summary).await.unwrap();

        store
            .replace_keywords(
                "u1",
                "sum-1",
                vec![MemoryKeywordRecord {
                    keyword: "postgres".into(),
                    weight: 0.9,
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        assert_eq!(store.list_keywords("u1", "sum-1").await.unwrap().len(), 1);

        // Lexical keyword search finds Tokyo fact and Rust summary.
        let kw_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "gen-1".into(),
                query: "Tokyo Rust storage".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!kw_hits.is_empty());
        assert_eq!(kw_hits[0].node_id, "node:fact:2");

        // Fact lineage resolves full supersession path and current head.
        let lineage = store
            .list_fact_lineage("u1", "gen-1", "fact-1")
            .await
            .unwrap();
        assert_eq!(lineage.revision_depth, 2);
        assert_eq!(lineage.current_head_id, "fact-2");
        assert_eq!(lineage.lineage_path, vec!["fact-1", "fact-2"]);
        assert_eq!(lineage.superseded_alias_node_ids, vec!["node:fact:1"]);

        let request = SearchInput {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            generation_id: "gen-1".into(),
            ..Default::default()
        };
        let scope = WorkspaceRead::from_search(&request).unwrap();
        let heads = store
            .load_workspace_fact_heads(scope, &[&lineage.lineage_group_id])
            .await
            .unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].node_id, "node:fact:2");
        assert_eq!(heads[0].lineage, lineage);

        // Bi-temporal valid-at query: 10 days ago Seattle was valid; now Tokyo is valid.
        let past_facts = store
            .search_facts_at(SearchInput {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "gen-1".into(),
                as_of: Some(now - Duration::days(10)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(past_facts.len(), 1);
        assert_eq!(past_facts[0].id, "fact-1");

        let current_facts = store
            .search_facts_at(SearchInput {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "gen-1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(current_facts.len(), 1);
        assert_eq!(current_facts[0].id, "fact-2");

        // Document update increments revision.
        let updated = store
            .update_document(
                "u1",
                "sum-1",
                MemoryType::Summary,
                "Updated Rust repository architecture",
            )
            .await
            .unwrap();
        assert_eq!(updated.content, "Updated Rust repository architecture");
        assert_eq!(updated.revision, 2);
    }

    #[tokio::test]
    async fn in_memory_store_bounded_multi_hop_graph_and_entity_aliases() {
        let store = InMemoryStore::new();
        let ws = personal_workspace_id("u1");

        for (idx, name) in ["n1", "n2", "n3", "n4", "n5"].iter().enumerate() {
            let mut doc = MemoryDocument {
                id: format!("e-{idx}"),
                node_id: (*name).into(),
                generation_id: "g1".into(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Entity,
                content: format!("Entity {name}"),
                ..Default::default()
            };
            doc.metadata.insert(
                "canonical_name".into(),
                Value::String(format!("Project {name}")),
            );
            store.store_document(doc).await.unwrap();
        }

        // Chain: n1 -> n2 -> n3 -> n4 -> n5 (depends_on) + n1 -> n3 (supports).
        for (src, dst, rel_ty, weight) in [
            ("n1", "n2", MEMORY_RELATION_DEPENDS_ON, 0.9),
            ("n2", "n3", MEMORY_RELATION_DEPENDS_ON, 0.8),
            ("n3", "n4", MEMORY_RELATION_DEPENDS_ON, 0.7),
            ("n4", "n5", MEMORY_RELATION_DEPENDS_ON, 0.6),
            ("n1", "n3", MEMORY_RELATION_SUPPORTS, 0.95),
        ] {
            store
                .link_documents(MemoryRelation {
                    generation_id: "g1".into(),
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    src_node_id: src.into(),
                    dst_node_id: dst.into(),
                    relation_type: rel_ty.into(),
                    weight,
                    source: "analysis".into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }

        // 2-hop dependencies from n1 reaches n1->n2 and n2->n3 only.
        let deps_2 = store
            .recall_relations(RelationQuery {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "g1".into(),
                node_ids: vec!["n1".into()],
                max_hops: 2,
                mode: "dependencies".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(deps_2.len(), 2);

        // 4-hop dependencies reaches all 4 edges (n1->n2->n3->n4->n5).
        let deps_4 = store
            .recall_relations(RelationQuery {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "g1".into(),
                node_ids: vec!["n1".into()],
                max_hops: 4,
                mode: "dependencies".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(deps_4.len(), 4);

        // Dependents mode traverses backwards from n3 -> n2 -> n1.
        let rev = store
            .recall_relations(RelationQuery {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "g1".into(),
                node_ids: vec!["n3".into()],
                max_hops: 2,
                mode: "dependents".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rev.len(), 2);

        // Entity alias + entity name resolution.
        store
            .put_entity_alias(EntityAlias {
                user_id: "u1".into(),
                generation_id: "g1".into(),
                scope: String::new(),
                alias: "Alpha Codename".into(),
                target_node_id: "n1".into(),
                status: "confirmed".into(),
                reason: "explicit user alias".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let matched = store
            .match_entity_names(
                "u1",
                "g1",
                "",
                &["alpha codename".into(), "project n2".into()],
            )
            .await
            .unwrap();
        assert_eq!(matched.len(), 2);

        // Evidences replace & merge.
        store
            .replace_evidences(
                "u1",
                "n1",
                vec![MemoryEvidence {
                    id: "ev-1".into(),
                    generation_id: "g1".into(),
                    conversation_id: "c1".into(),
                    sequence_num: 1,
                    evidence_kind: "quote".into(),
                    excerpt_text: "hello".into(),
                    weight: 1.0,
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        store
            .merge_evidences(
                "u1",
                "n1",
                vec![MemoryEvidence {
                    id: "ev-2".into(),
                    generation_id: "g1".into(),
                    conversation_id: "c1".into(),
                    sequence_num: 2,
                    evidence_kind: "quote".into(),
                    excerpt_text: "world".into(),
                    weight: 1.0,
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        assert_eq!(store.list_evidences("u1", "n1").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn in_memory_store_conversations_outbox_audit_keys_and_settings() {
        let store = InMemoryStore::new();
        let ws = personal_workspace_id("u1");

        // User, settings, system settings, provider credentials.
        store
            .upsert_user(
                UserRecord {
                    id: "u1".into(),
                    name: "Alice".into(),
                    email: "alice@example.com".into(),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        assert_eq!(store.list_users(10).await.unwrap().len(), 1);

        let setting = store
            .upsert_user_setting(UserSetting {
                user_id: "u1".into(),
                chat_model: "gpt-4o".into(),
                tool_write_enabled: true,
                max_injection_tokens: 4096,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_user_setting("u1")
                .await
                .unwrap()
                .unwrap()
                .chat_model,
            setting.chat_model
        );

        store
            .upsert_system_setting(SystemSettingRecord {
                id: "default".into(),
                default_provider: Some("openai_compatible".into()),
                max_injection_tokens: Some(2048),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_system_setting("default")
                .await
                .unwrap()
                .unwrap()
                .max_injection_tokens,
            Some(2048)
        );

        store
            .upsert_provider_credential(ProviderCredentialRecord {
                scope: "gateway".into(),
                provider: "openai_compatible".into(),
                encrypted_api_key: "enc-key".into(),
                base_url: "https://api.openai.com/v1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .list_provider_credentials(Some("gateway"))
                .await
                .unwrap()
                .len(),
            1
        );

        // API key lifecycle.
        let key = store
            .create_api_key(APIKeyRecord {
                user_id: "u1".into(),
                agent_id: "agent-1".into(),
                default_workspace_id: ws.clone(),
                name: "Primary".into(),
                prefix: "ms_live_".into(),
                hash: "deadbeef".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            store
                .find_api_key_by_hash("ms_live_", "deadbeef")
                .await
                .unwrap()
                .is_some()
        );
        store
            .revoke_api_key("u1", &key.id, Utc::now())
            .await
            .unwrap();
        assert!(
            store
                .find_api_key_by_hash("ms_live_", "deadbeef")
                .await
                .unwrap()
                .is_none()
        );

        // Key memory CRUD.
        store
            .upsert_key_memory(KeyMemory {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                key: "preferences".into(),
                value: "Prefers Rust over Go".into(),
                category: "profile".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(store.count_key_memories("u1", &ws).await.unwrap(), 1);

        // Conversation persistence, segments, finalization + outbox deduplication, usage stats.
        store
            .persist_exchange(ConversationRecord {
                conversation_id: "c1".into(),
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                agent_id: "agent-1".into(),
                request_format: Protocol::OpenAIChat,
                provider: Provider::OpenAICompatible,
                mode: Mode::Inject,
                messages: vec![UnifiedMessage {
                    role: MessageRole::User,
                    text: "Hi there".into(),
                    ..Default::default()
                }],
                usage: UsageRecord {
                    input_tokens: 10,
                    output_tokens: 20,
                    total_tokens: 30,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();

        store
            .replace_segments(
                "u1",
                "c1",
                "g1",
                vec![ConversationSegment {
                    id: "seg-1".into(),
                    segment_index: 0,
                    start_sequence: 1,
                    end_sequence: 1,
                    message_count: 1,
                    content: "Hi there".into(),
                    content_hash: "h1".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();

        let first = store
            .request_finalization(
                ConversationFinalizeInput {
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    conversation_id: "c1".into(),
                    finalize_status: "ended".into(),
                    reason: "explicit".into(),
                    ..Default::default()
                },
                OutboxEvent {
                    user_id: "u1".into(),
                    event_type: "conversation.finalized".into(),
                    aggregate_type: "conversation".into(),
                    aggregate_id: "c1".into(),
                    payload: HashMap::new(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(first);

        // Second finalization request is idempotently deduplicated.
        let second = store
            .request_finalization(
                ConversationFinalizeInput {
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    conversation_id: "c1".into(),
                    finalize_status: "ended".into(),
                    reason: "timeout".into(),
                    ..Default::default()
                },
                OutboxEvent::default(),
            )
            .await
            .unwrap();
        assert!(!second);

        let pending = store
            .pending(Utc::now() + Duration::seconds(5), 10)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        store
            .mark_processed(&pending[0].id, Utc::now())
            .await
            .unwrap();
        assert!(
            store
                .pending(Utc::now() + Duration::seconds(5), 10)
                .await
                .unwrap()
                .is_empty()
        );

        store
            .record_token_usage(TokenUsageRecord {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                conversation_id: "c1".into(),
                provider: "openai_compatible".into(),
                model: "gpt-4o".into(),
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                cached_input_tokens: 80,
                cache_creation_tokens: 20,
                cost: 0.002,
                ..Default::default()
            })
            .await
            .unwrap();
        let stats = store.get_token_usage_stats("u1", &ws).await.unwrap();
        assert_eq!(stats.total_tokens, 150);
        assert_eq!(stats.cached_input_tokens, 80);
        assert_eq!(stats.cache_creation_tokens, 20);

        store
            .append_audit_event(AuditEvent {
                actor_type: "admin".into(),
                actor_id: "admin-1".into(),
                action: "update_settings".into(),
                target_type: "system".into(),
                target_id: "default".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .list_audit_events(Some("admin-1"), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn in_memory_store_identity_ingestion_lifecycle_generations_aicalls_media() {
        let store = InMemoryStore::new();

        // Identity: personal workspace, project workspace, agent, partition, integration.
        let personal = store
            .ensure_personal_workspace("u1", "Alice")
            .await
            .unwrap();
        assert_eq!(personal.kind, "personal");

        let project = store
            .create_workspace(Workspace {
                user_id: "u1".into(),
                name: "Research".into(),
                kind: "project".into(),
                capabilities: vec!["memory.read".into(), "memory.edit".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        let page = store
            .list_workspaces(WorkspaceQuery {
                user_id: "u1".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.items.len(), 2);

        let agent_detail = store
            .create_agent(
                Agent {
                    user_id: "u1".into(),
                    name: "Coder".into(),
                    default_workspace_id: project.id.clone(),
                    ..Default::default()
                },
                vec!["memory.read".into()],
            )
            .await
            .unwrap();
        assert_eq!(agent_detail.effective_capabilities, vec!["memory.read"]);

        let part = store
            .create_partition(Partition {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                agent_id: agent_detail.agent.id.clone(),
                audience_actor_ids: vec![agent_detail.agent.actor_id.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        let updated_part = store
            .update_partition_audience("u1", &project.id, &part.id, part.revision, vec![])
            .await
            .unwrap();
        assert_eq!(updated_part.revision, 2);

        let integ = store
            .create_integration(Integration {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                name: "Slack".into(),
                kind: "slack".into(),
                external_space_id: "C123".into(),
                agent_id: agent_detail.agent.id.clone(),
                allowed_event_types: vec!["message.created".into()],
                ..Default::default()
            })
            .await
            .unwrap();

        // Ingestion: batch with idempotency key + watermark + jobs.
        let batch = IngestBatch {
            workspace_id: project.id.clone(),
            integration_id: integ.id.clone(),
            external_space_id: "C123".into(),
            events: vec![SourceEvent {
                event_id: "ev-1".into(),
                event_type: "message.created".into(),
                source_message_id: "msg-1".into(),
                source_revision: 1,
                parts: vec![SourcePart {
                    part_type: "text".into(),
                    text: "Kickoff meeting".into(),
                    ..Default::default()
                }],
                occurred_at: Utc::now().to_rfc3339(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let observer = crate::Observer {
            user_id: "u1",
            agent_id: &agent_detail.agent.id,
            window_bytes: 8192,
        };
        let r1 = store
            .ingest_batch(observer, "idem-1", batch.clone())
            .await
            .unwrap();
        let r2 = store.ingest_batch(observer, "idem-1", batch).await.unwrap();
        assert_eq!(r1.id, r2.id);
        assert_eq!(r1.accepted_sequence, 1);

        let win = store
            .open_or_get_window(
                observer,
                WindowInput {
                    workspace_id: project.id.clone(),
                    integration_id: integ.id.clone(),
                    external_space_id: "C123".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(win.stream_id, r1.stream_id);

        let watermarks = store
            .list_stream_watermarks("u1", &project.id)
            .await
            .unwrap();
        assert_eq!(watermarks[0].accepted, 1);
        assert_eq!(watermarks[0].indexed, 0);

        store
            .upsert_memory_job(MemoryJob {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                task_type: "summary.generate".into(),
                status: "queued".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Lifecycle: candidate, operation, publication, tombstone, control overview.
        let cand = store
            .create_candidate(
                "u1",
                &project.id,
                &agent_detail.agent.id,
                "agent",
                CandidateInput {
                    kind: "fact".into(),
                    content: "Uses Cargo workspaces".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let accepted = store
            .decide_candidate("u1", &project.id, &cand.id, cand.revision, true)
            .await
            .unwrap();
        assert_eq!(accepted.status, "approved");
        assert!(matches!(
            store
                .decide_candidate("u1", &project.id, &cand.id, 1, false)
                .await,
            Err(DomainError::AccessConflict)
        ));

        let op = store
            .create_operation(
                "u1",
                &project.id,
                "",
                &agent_detail.agent.id,
                "forget",
                ForgetSelector {
                    node_ids: vec!["node-99".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .put_tombstone(MemoryTombstone {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                operation_id: op.id.clone(),
                target_type: "node".into(),
                target_id: "node-99".into(),
                cutoff: Utc::now(),
                ..Default::default()
            })
            .await
            .unwrap();

        let pub_rec = store
            .create_publication(
                "u1",
                &project.id,
                "node-target",
                PublicationInput {
                    source_node_id: "node-99".into(),
                    source_revision: 1,
                    target_workspace_id: personal.id.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let retracted = store
            .retract_publication("u1", &pub_rec.id, &op.id)
            .await
            .unwrap();
        assert_eq!(retracted.status, "retracted");

        let overview = store
            .control_overview(
                &memstation_domain::AccessContext {
                    user_id: "u1".into(),
                    workspace_id: project.id.clone(),
                    is_admin: true,
                    ..Default::default()
                },
                20,
            )
            .await
            .unwrap();
        assert_eq!(overview.receipts.len(), 1);
        assert_eq!(overview.operations.len(), 1);
        assert_eq!(overview.jobs.len(), 1);

        // Generations & snapshots.
        let active = store
            .ensure_active_generation("u1", &project.id, "text-embedding-3-small")
            .await
            .unwrap();
        assert!(active.is_active);
        let next_gen = store
            .create_generation(MemoryGeneration {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                embedding_model: "text-embedding-3-large".into(),
                embedding_version: 2,
                status: "completed".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let activated = store
            .activate_generation("u1", &project.id, &next_gen.generation_id)
            .await
            .unwrap();
        assert!(activated.is_active);
        assert!(
            !store
                .get_generation("u1", &project.id, &active.generation_id)
                .await
                .unwrap()
                .unwrap()
                .is_active
        );

        // AI Calls & embedding profile.
        store
            .start_ai_call(AICall {
                id: "call-1".into(),
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                role: "analysis".into(),
                model_alias: "memory.analysis".into(),
                stage: "extract".into(),
                strategy: "generative".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .finish_ai_call(AICall {
                id: "call-1".into(),
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                status: "completed".into(),
                input_tokens: 120,
                output_tokens: 45,
                duration_ms: 210,
                usage_known: true,
                stage: "extract".into(),
                strategy: "generative".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let calls = store
            .list_ai_calls(
                "u1",
                AIUsageQuery {
                    workspace_id: project.id.clone(),
                    stage: "extract".into(),
                    ..Default::default()
                },
                "",
                10,
            )
            .await
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].input_tokens, 120);

        store
            .upsert_embedding_profile(EmbeddingIndexProfile {
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                generation_id: activated.generation_id.clone(),
                embedding_version: 2,
                model_version: "text-embedding-3-large".into(),
                dimensions: 3072,
                fingerprint: "fp-1".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_embedding_profile("u1", &project.id, &activated.generation_id, 2)
                .await
                .unwrap()
                .unwrap()
                .dimensions,
            3072
        );

        // Media blobs, parts, artifacts.
        store
            .put_blob_meta(BlobObject {
                blob_id: "blob-1".into(),
                user_id: "u1".into(),
                workspace_id: project.id.clone(),
                mime_type: "image/png".into(),
                size_bytes: 1234,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            store.list_blobs("u1", &project.id, 10).await.unwrap().len(),
            1
        );
        store
            .replace_message_parts(
                "u1",
                &project.id,
                "c1",
                vec![MessagePart {
                    part_id: "p1".into(),
                    user_id: "u1".into(),
                    conversation_id: "c1".into(),
                    sequence_num: 1,
                    part_index: 0,
                    role: MessageRole::User,
                    block_type: "image".into(),
                    blob_id: "blob-1".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        store
            .replace_part_artifacts(
                "u1",
                &project.id,
                "c1",
                vec![MessagePartArtifact {
                    id: "a1".into(),
                    part_id: "p1".into(),
                    user_id: "u1".into(),
                    conversation_id: "c1".into(),
                    artifact_kind: "caption".into(),
                    content: "Architecture diagram".into(),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .list_message_parts("u1", &project.id, "c1")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_part_artifacts("u1", &project.id, "c1")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn in_memory_store_workspace_isolation_bitemporal_known_at_and_outbox_retries() {
        let store = InMemoryStore::new();
        let ws_a = "ws-alpha";
        let ws_b = "ws-beta";

        // Store initial fact in ws_a, capture t1, update it, verify known_at returns old content.
        store
            .store_document(MemoryDocument {
                id: "f1".into(),
                node_id: "node:f1".into(),
                generation_id: "g1".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                memory_type: MemoryType::Fact,
                content: "Favorite language is Go".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let t_between = Utc::now() + Duration::milliseconds(1);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        store
            .update_document("u1", "f1", MemoryType::Fact, "Favorite language is Rust")
            .await
            .unwrap();

        let historical = store
            .search_facts_at(SearchInput {
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                generation_id: "g1".into(),
                known_at: Some(t_between),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(historical.len(), 1);
        assert_eq!(historical[0].content, "Favorite language is Go");

        // Workspace B must not see Workspace A's facts in search.
        let ws_b_hits = store
            .search(SearchInput {
                user_id: "u1".into(),
                workspace_id: ws_b.into(),
                generation_id: "g1".into(),
                query: "Favorite language Rust".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(ws_b_hits.memories.is_empty());

        // CJK lexical search works cleanly.
        store
            .store_document(MemoryDocument {
                id: "cjk-1".into(),
                node_id: "node:cjk:1".into(),
                generation_id: "g1".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                memory_type: MemoryType::Summary,
                content: "用户喜欢在东京开发高性能存储引擎".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let cjk_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                generation_id: "g1".into(),
                query: "东京存储引擎".into(),
                limit: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].node_id, "node:cjk:1");

        // Inverted BM25: exact IDF separation + multi-label topics soft filter + open cross-topic recall.
        let mut allergy_meta = HashMap::new();
        allergy_meta.insert("category".into(), json!("health"));
        allergy_meta.insert("topics".into(), json!(["food", "allergy", "kyoto"]));
        allergy_meta.insert("subject".into(), json!("Alice"));
        allergy_meta.insert("fact_key".into(), json!("peanut_allergy"));
        store
            .store_document(MemoryDocument {
                id: "fact-allergy".into(),
                node_id: "node:fact:allergy".into(),
                generation_id: "g1".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                memory_type: MemoryType::Fact,
                content: "Had a severe peanut reaction at a Kyoto ramen shop.".into(),
                metadata: allergy_meta,
                ..Default::default()
            })
            .await
            .unwrap();

        let mut work_meta = HashMap::new();
        work_meta.insert("category".into(), json!("work"));
        work_meta.insert("topics".into(), json!(["project", "kyoto"]));
        work_meta.insert("subject".into(), json!("Alice"));
        work_meta.insert("fact_key".into(), json!("kyoto_trip"));
        store
            .store_document(MemoryDocument {
                id: "fact-trip".into(),
                node_id: "node:fact:trip".into(),
                generation_id: "g1".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                memory_type: MemoryType::Fact,
                content: "Project rollout was delayed during the trip.".into(),
                metadata: work_meta,
                ..Default::default()
            })
            .await
            .unwrap();

        // Open query without topic filter recalls BOTH cross-topic facts mentioning Kyoto!
        let open_kyoto = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                generation_id: "g1".into(),
                query: "Alice Kyoto".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        let open_ids: Vec<&str> = open_kyoto.iter().map(|h| h.node_id.as_str()).collect();
        assert!(open_ids.contains(&"node:fact:allergy"));
        assert!(open_ids.contains(&"node:fact:trip"));

        // Explicit category soft filter narrows to health only when caller requests it.
        let health_only = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                generation_id: "g1".into(),
                query: "Alice Kyoto".into(),
                limit: 10,
                categories: vec!["health".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(health_only.len(), 1);
        assert_eq!(health_only[0].node_id, "node:fact:allergy");

        // Explicit multi-label topic filter recalls via cross-cutting topic tag (`food`).
        let food_only = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                generation_id: "g1".into(),
                query: "peanuts".into(),
                limit: 10,
                topics: vec!["food".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(food_only.len(), 1);
        assert_eq!(food_only[0].node_id, "node:fact:allergy");

        // Outbox retry backoff defers event until next_available_at.
        let now = Utc::now();
        store
            .enqueue(OutboxEvent {
                id: "ev-retry".into(),
                user_id: "u1".into(),
                event_type: "summary.generate".into(),
                aggregate_type: "conversation".into(),
                aggregate_id: "c9".into(),
                available_at: now - Duration::seconds(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(store.pending(now, 10).await.unwrap().len(), 1);
        store
            .mark_failed("ev-retry", now + Duration::seconds(60))
            .await
            .unwrap();
        assert!(store.pending(now, 10).await.unwrap().is_empty());
        let later = store
            .pending(now + Duration::seconds(61), 10)
            .await
            .unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].retry_count, 1);

        // Conversation optimistic revision conflict & timeout detection.
        store
            .persist_exchange(ConversationRecord {
                conversation_id: "c-rev".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                expected_revision: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        let conflict = store
            .persist_exchange(ConversationRecord {
                conversation_id: "c-rev".into(),
                user_id: "u1".into(),
                workspace_id: ws_a.into(),
                expected_revision: Some(0),
                ..Default::default()
            })
            .await;
        assert!(matches!(conflict, Err(DomainError::AccessConflict)));

        let timed_out = store
            .list_timed_out_conversations(Utc::now() + Duration::seconds(10), 10)
            .await
            .unwrap();
        assert!(timed_out.iter().any(|c| c.conversation_id == "c-rev"));
    }

    #[tokio::test]
    async fn graph_traversal_handles_cycles_and_edge_caps() {
        let store = InMemoryStore::new();
        let ws = personal_workspace_id("u1");
        for nid in ["a", "b", "c"] {
            store
                .store_document(MemoryDocument {
                    id: format!("id-{nid}"),
                    node_id: nid.into(),
                    generation_id: "g1".into(),
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    memory_type: MemoryType::Fact,
                    content: format!("fact {nid}"),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        // Cycle a <-> b <-> c <-> a
        for (s, d, w) in [("a", "b", 0.9), ("b", "c", 0.8), ("c", "a", 0.7)] {
            store
                .link_documents(MemoryRelation {
                    generation_id: "g1".into(),
                    user_id: "u1".into(),
                    workspace_id: ws.clone(),
                    src_node_id: s.into(),
                    dst_node_id: d.into(),
                    relation_type: "related_to".into(),
                    weight: w,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let all = store
            .recall_relations(RelationQuery {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "g1".into(),
                node_ids: vec!["a".into()],
                max_hops: 4,
                mode: "neighborhood".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(all.len(), 3);

        // Edge cap truncates cleanly.
        let capped = store
            .recall_relations(RelationQuery {
                user_id: "u1".into(),
                workspace_id: ws.clone(),
                generation_id: "g1".into(),
                node_ids: vec!["a".into()],
                max_hops: 4,
                max_edges: 2,
                mode: "neighborhood".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(capped.len(), 2);

        // Invalid relation mode is rejected.
        assert!(matches!(
            store
                .recall_relations(RelationQuery {
                    user_id: "u1".into(),
                    workspace_id: ws,
                    generation_id: "g1".into(),
                    node_ids: vec!["a".into()],
                    mode: "bogus".into(),
                    ..Default::default()
                })
                .await,
            Err(DomainError::Validation(_))
        ));
    }

    #[test]
    fn all_18_traits_are_object_safe_and_implemented() {
        fn assert_all_db_traits<T>()
        where
            T: MemoryRepository
                + ConversationRepository
                + APIKeyRepository
                + UserRepository
                + SettingsRepository
                + AuditRepository
                + OutboxRepository
                + IngestionRepository
                + LifecycleRepository
                + IdentityRepository
                + MemoryGenerationRepository
                + AICallRepository
                + MediaRepository
                + SystemConfigRepository
                + ProviderConfigRepository
                + Send
                + Sync,
        {
        }
        fn assert_vector<T: VectorStore + Send + Sync>() {}
        fn assert_blob<T: BlobStore + Send + Sync>() {}
        fn assert_journal<T: DeletionJournal + Send + Sync>() {}

        assert_all_db_traits::<PostgresStore>();
        assert_all_db_traits::<InMemoryStore>();
        assert_vector::<PgVectorStore>();
        assert_vector::<QdrantVectorStore>();
        assert_vector::<MilvusVectorStore>();
        assert_vector::<InMemoryVectorStore>();
        assert_blob::<LocalBlobStore>();
        assert_journal::<FileDeletionJournal>();

        // Verify trait-object (dyn) usability for every trait.
        let mem: std::sync::Arc<dyn MemoryRepository> = std::sync::Arc::new(InMemoryStore::new());
        let vec_store: std::sync::Arc<dyn VectorStore> =
            std::sync::Arc::new(InMemoryVectorStore::new());
        let _ = (mem, vec_store);
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL via MEMSTATION_TEST_DATABASE_URL"]
    async fn postgres_unified_fact_bm25_and_halfvec_2560_hnsw_contract() {
        let db_url = std::env::var("MEMSTATION_TEST_DATABASE_URL")
            .expect("MEMSTATION_TEST_DATABASE_URL must be set to run live PG contract test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&db_url)
            .await
            .expect("connect to PostgreSQL");

        const EXPECTED_MIGRATIONS: usize = 40;
        let report = run_migrations(&pool, &default_migrations_dir())
            .await
            .expect("apply all migrations");
        assert!(
            matches!(
                (report.applied.len(), report.skipped.len()),
                (EXPECTED_MIGRATIONS, 0) | (0, EXPECTED_MIGRATIONS)
            ),
            "expected {EXPECTED_MIGRATIONS} new or previously applied migrations, got applied={} skipped={}",
            report.applied.len(),
            report.skipped.len()
        );

        let store = PostgresStore::new(pool.clone());
        let vectors = PgVectorStore::new(pool.clone());

        let uid = format!("pgtest-{}", uuid::Uuid::new_v4().simple());
        let ws = personal_workspace_id(&uid);
        let gen_id = "gen-pg-1";

        store
            .upsert_user(
                UserRecord {
                    id: uid.clone(),
                    name: "PG Tester".into(),
                    email: format!("{uid}@example.test"),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        store
            .ensure_personal_workspace(&uid, "PG Tester")
            .await
            .unwrap();

        let mut allergy_meta = HashMap::new();
        allergy_meta.insert("category".into(), json!("health"));
        allergy_meta.insert("topics".into(), json!(["food", "allergy", "kyoto"]));
        allergy_meta.insert("subject".into(), json!("Alice"));
        allergy_meta.insert("fact_key".into(), json!("peanut_allergy"));
        store
            .store_document(MemoryDocument {
                id: format!("{uid}-fact-allergy"),
                node_id: format!("node:fact:{uid}-allergy"),
                generation_id: gen_id.into(),
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Fact,
                content: "Had a severe peanut reaction at a Kyoto ramen shop.".into(),
                importance: 1.3,
                metadata: allergy_meta,
                ..Default::default()
            })
            .await
            .unwrap();

        let mut work_meta = HashMap::new();
        work_meta.insert("category".into(), json!("work"));
        work_meta.insert("topics".into(), json!(["project", "kyoto"]));
        work_meta.insert("subject".into(), json!("Alice"));
        work_meta.insert("fact_key".into(), json!("kyoto_trip"));
        store
            .store_document(MemoryDocument {
                id: format!("{uid}-fact-trip"),
                node_id: format!("node:fact:{uid}-trip"),
                generation_id: gen_id.into(),
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Fact,
                content: "Project rollout was delayed during the trip.".into(),
                importance: 1.1,
                metadata: work_meta,
                ..Default::default()
            })
            .await
            .unwrap();

        let mut cjk_meta = HashMap::new();
        cjk_meta.insert("category".into(), json!("work"));
        cjk_meta.insert("topics".into(), json!(["storage", "rust"]));
        cjk_meta.insert("subject".into(), json!("User"));
        store
            .store_document(MemoryDocument {
                id: format!("{uid}-fact-cjk"),
                node_id: format!("node:fact:{uid}-cjk"),
                generation_id: gen_id.into(),
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Fact,
                content: "用户决定在东京使用半精度向量索引重构记忆检索引擎".into(),
                importance: 1.2,
                metadata: cjk_meta,
                ..Default::default()
            })
            .await
            .unwrap();

        let sum_id = format!("{uid}-sum-1");
        let sum_node = format!("node:summary:{uid}-sum-1");
        store
            .store_document(MemoryDocument {
                id: sum_id.clone(),
                node_id: sum_node.clone(),
                generation_id: gen_id.into(),
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                memory_type: MemoryType::Summary,
                content: "Weekly sync discussing distributed PostgreSQL indexing.".into(),
                importance: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .replace_keywords(
                &uid,
                &sum_id,
                vec![
                    MemoryKeywordRecord {
                        keyword: "pgvector".into(),
                        weight: 0.95,
                        ..Default::default()
                    },
                    MemoryKeywordRecord {
                        keyword: "hnsw".into(),
                        weight: 0.9,
                        ..Default::default()
                    },
                ],
            )
            .await
            .unwrap();

        store
            .upsert_key_memory(KeyMemory {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                key: "dietary_restriction".into(),
                value: "Strict peanut avoidance".into(),
                category: "health".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let allergy_node = format!("node:fact:{uid}-allergy");
        let trip_node = format!("node:fact:{uid}-trip");
        let cjk_node = format!("node:fact:{uid}-cjk");

        // 1. Open cross-topic recall finds both Alice/Kyoto facts across health & work.
        let open_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "Alice Kyoto".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        let open_ids: Vec<&str> = open_hits.iter().map(|h| h.node_id.as_str()).collect();
        assert!(
            open_ids.contains(&allergy_node.as_str()) && open_ids.contains(&trip_node.as_str()),
            "expected both cross-topic Kyoto facts, got {open_ids:?}"
        );

        // 2. Category soft filter narrows to health only.
        let health_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "Alice Kyoto".into(),
                limit: 10,
                categories: vec!["health".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(health_hits.len(), 1);
        assert_eq!(health_hits[0].node_id, allergy_node);

        // 3. Multi-label topic filter + English inflection (`peanuts` -> `peanut`).
        let food_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "peanuts".into(),
                limit: 10,
                topics: vec!["food".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(food_hits.len(), 1);
        assert_eq!(food_hits[0].node_id, allergy_node);

        // 4. Keyword replacement sync surfaces summary via added keywords.
        let kw_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "pgvector hnsw".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!kw_hits.is_empty() && kw_hits[0].node_id == sum_node);

        // 5. CJK inverted BM25 lookup.
        let cjk_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "半精度向量索引".into(),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!cjk_hits.is_empty() && cjk_hits[0].node_id == cjk_node);

        // 6. Typo fallback hits pg_trgm GIN index when postings return 0 hits.
        let typo_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "peanutt ramenn".into(),
                limit: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            typo_hits.iter().any(|h| h.node_id == allergy_node),
            "expected pg_trgm fallback to recall allergy fact, got {typo_hits:?}"
        );

        // 7. update_document re-indexes postings atomically.
        store
            .update_document(
                &uid,
                &sum_id,
                MemoryType::Summary,
                "Weekly sync migrated to Qwen3 halfvec indexing.",
            )
            .await
            .unwrap();
        let updated_hits = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                query: "Qwen3 halfvec".into(),
                limit: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(updated_hits.iter().any(|h| h.node_id == sum_node));

        // 8. delete_key_memory removes key_memory from postings.
        store
            .delete_key_memory(&uid, &ws, "dietary_restriction")
            .await
            .unwrap();
        let after_km_del = store
            .search_keyword_matches(LexicalSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: String::new(),
                query: "dietary_restriction".into(),
                limit: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(after_km_del.is_empty());

        // 9. PgVectorStore 2560-dim halfvec HNSW + iterative_scan + category/topic filtering.
        let mut vec_allergy = vec![0.0_f32; 2560];
        vec_allergy[0] = 1.0;
        let mut vec_trip = vec![0.0_f32; 2560];
        vec_trip[0] = 0.8;
        vec_trip[1] = 0.6;

        vectors
            .upsert_embedding(VectorUpsert {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                node_revision: 1,
                node_id: allergy_node.clone(),
                node_type: MemoryType::Fact,
                category: "health".into(),
                topics: vec!["food".into(), "allergy".into(), "kyoto".into()],
                embedding_version: 1,
                embedding_model: "qwen3-embedding:4b-q8_0".into(),
                vector: vec_allergy.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        vectors
            .upsert_embedding(VectorUpsert {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                node_revision: 1,
                node_id: trip_node.clone(),
                node_type: MemoryType::Fact,
                category: "work".into(),
                topics: vec!["project".into(), "kyoto".into()],
                embedding_version: 1,
                embedding_model: "qwen3-embedding:4b-q8_0".into(),
                vector: vec_trip,
                ..Default::default()
            })
            .await
            .unwrap();

        let vec_open = vectors
            .search_similar(VectorSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                embedding_version: 1,
                query_vector: vec_allergy.clone(),
                top_k: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(vec_open.len(), 2);
        assert_eq!(vec_open[0].node_id, allergy_node);

        let vec_work_only = vectors
            .search_similar(VectorSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                embedding_version: 1,
                query_vector: vec_allergy.clone(),
                top_k: 5,
                categories: vec!["work".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(vec_work_only.len(), 1);
        assert_eq!(vec_work_only[0].node_id, trip_node);

        let vec_food_only = vectors
            .search_similar(VectorSearchInput {
                user_id: uid.clone(),
                workspace_id: ws.clone(),
                generation_id: gen_id.into(),
                embedding_version: 1,
                query_vector: vec_allergy.clone(),
                top_k: 5,
                topics: vec!["food".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(vec_food_only.len(), 1);
        assert_eq!(vec_food_only[0].node_id, allergy_node);

        // 10. Verify EXPLAIN uses idx_memory_embeddings_hnsw_cosine_2560 for 2560d halfvec ANN.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('enable_seqscan', 'off', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        let qvec = format_pgvector(&vec_allergy);
        let plan_rows: Vec<(String,)> = sqlx::query_as(
            r#"
            EXPLAIN (FORMAT TEXT)
            SELECT node_id
            FROM memory_embeddings
            WHERE user_id = $1 AND workspace_id = $2 AND generation_id = $3
              AND embedding_version = 1 AND vector_dims(vector) = 2560
            ORDER BY (vector::halfvec(2560)) <=> ($4::halfvec(2560)) ASC
            LIMIT 5
            "#,
        )
        .bind(&uid)
        .bind(&ws)
        .bind(gen_id)
        .bind(&qvec)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.ok();
        let plan_text = plan_rows
            .into_iter()
            .map(|(line,)| line)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan_text.contains("idx_memory_embeddings_hnsw_cosine_2560"),
            "expected EXPLAIN to use idx_memory_embeddings_hnsw_cosine_2560, got:\n{plan_text}"
        );

        vector::scope_tests::check_scoped_search(&db_url, &pool, &uid, &ws).await;
        check_segment_dates(&store, &uid, &ws, gen_id).await;
        let before_import: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(store.pool())
            .await
            .unwrap();
        check_derived_dates(&store, &uid, &ws, gen_id).await;
        let captures: Vec<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT recorded_at FROM memory_fact_history WHERE user_id = $1 AND node_id = $2 ORDER BY recorded_at",
        )
        .bind(&uid)
        .bind(format!("derived-fact-{uid}"))
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(captures.len(), 2);
        assert!(captures[0] >= before_import);
        assert!(captures[1] >= captures[0]);
    }

    #[tokio::test]
    async fn in_memory_derived_dates() {
        check_derived_dates(
            &InMemoryStore::new(),
            "archivist",
            &personal_workspace_id("archivist"),
            "gen",
        )
        .await;
    }

    async fn check_derived_dates(
        store: &dyn MemoryRepository,
        uid: &str,
        ws: &str,
        generation: &str,
    ) {
        let case: Value = serde_json::from_str(include_str!(
            "../../../../tests/eval/testdata/segment_dates.json"
        ))
        .unwrap();
        let recorded = case["recorded"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let activity = case["activity"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        for kind in case["derived"].as_array().unwrap() {
            let name = kind.as_str().unwrap();
            let mut doc = MemoryDocument {
                id: format!("derived-{name}-{uid}"),
                node_id: format!("derived-{name}-{uid}"),
                user_id: uid.into(),
                workspace_id: ws.into(),
                conversation_id: format!("archive-{uid}"),
                generation_id: generation.into(),
                memory_type: MemoryType::parse(name).unwrap(),
                content: case["text"].as_str().unwrap().into(),
                activity_at: Some(activity),
                created_at: recorded,
                ..Default::default()
            };
            for day in [0, 1] {
                doc.created_at = recorded + Duration::days(day);
                doc.content.push('!');
                store.store_document(doc.clone()).await.unwrap();
                let saved = store
                    .get_document_in_generation(uid, generation, &doc.id, doc.memory_type.clone())
                    .await
                    .unwrap();
                assert_eq!(saved.activity_at, Some(activity), "{name} write {day}");
                assert_eq!(saved.created_at, recorded, "{name} write {day}");
                assert_eq!(saved.content, doc.content);
                assert!(saved.updated_at > recorded);
            }
        }
    }

    async fn check_segment_dates(store: &PostgresStore, uid: &str, ws: &str, generation: &str) {
        let case: Value = serde_json::from_str(include_str!(
            "../../../../tests/eval/testdata/segment_dates.json"
        ))
        .unwrap();
        let recorded = case["recorded"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let doc = MemoryDocument {
            id: format!("import-{uid}"),
            user_id: uid.into(),
            node_id: format!("source-{uid}"),
            workspace_id: ws.into(),
            conversation_id: format!("archive-{uid}"),
            generation_id: generation.into(),
            memory_type: MemoryType::Segment,
            content: case["text"].as_str().unwrap().into(),
            created_at: recorded,
            ..Default::default()
        };
        let read =
            || store.get_document_in_generation(uid, generation, &doc.id, MemoryType::Segment);
        for _ in 0..2 {
            store.store_document(doc.clone()).await.unwrap();
            let current = read().await.unwrap();
            assert_eq!(json!(current.created_at), case["expected_record_utc"]);
            assert!(current.updated_at > current.created_at);
        }
        let segment = ConversationSegment {
            id: doc.id.clone(),
            created_at: recorded,
            content: doc.content.clone(),
            metadata: HashMap::from([(
                "session_started_at".into(),
                case["session_started_at"].clone(),
            )]),
            ..Default::default()
        };
        store
            .replace_segments(uid, &doc.conversation_id, generation, vec![segment])
            .await
            .unwrap();
        let fresh = PostgresStore::new(store.pool().clone());
        let restored = fresh
            .get_document_in_generation(uid, generation, &doc.id, MemoryType::Segment)
            .await
            .unwrap();
        assert_eq!(json!(restored.created_at), case["expected_record_utc"]);
        assert_eq!(
            restored.metadata["session_started_at"],
            case["session_started_at"]
        );
        assert!(restored.updated_at > restored.created_at);
    }
}
