use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    AICall, AIUsageQuery, Agent, AgentDetail, AuditEvent, CandidateInput, ConversationListItem,
    ConversationRecord, ConversationSegment, ConversationWindow, DomainResult, EntityAlias,
    FactLineage, ForgetSelector, IngestBatch, IngestionReceipt, Integration, KeyMemory,
    KeywordMatch, MemoryCandidate, MemoryControlOverview, MemoryDocument, MemoryEvidence,
    MemoryGeneration, MemoryJob, MemoryOperation, MemoryPublication, MemoryRelation, MemoryType,
    MessagePart, MessagePartArtifact, OutboxEvent, Partition, PublicationInput, RelationQuery,
    SearchInput, SearchResult, SourceRecord, StreamWatermark, TokenUsageStats, UserRecord,
    UserSetting, WindowInput, Workspace, WorkspaceActor, WorkspaceGrant, WorkspacePage,
    WorkspaceQuery,
};

use crate::models::{
    APIKeyRecord, ActorRecord, BlobObject, ConversationFinalizeInput, ConversationStateUpdate,
    DeletionEntry, DeletionIntent, DocumentBatch, EmbeddingIndexProfile, EntityNameMatch, FactHead,
    KeyMemoryQuery, LexicalSearchInput, LinkProjection, MemoryGenerationCarry,
    MemoryGenerationSource, MemoryKeywordRecord, MemorySourceSnapshot, MemoryTombstone,
    ProviderCredentialRecord, SystemSettingRecord, TokenUsageRecord, VectorSearchInput,
    VectorSearchResult, VectorUpsert, WorkspaceRead,
};

#[async_trait]
pub trait MemoryRepository: Send + Sync {
    async fn store_document(&self, doc: MemoryDocument) -> DomainResult<()>;

    async fn get_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument>;

    async fn get_document_in_generation(
        &self,
        user_id: &str,
        generation_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument>;

    async fn update_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
        content: &str,
    ) -> DomainResult<MemoryDocument>;

    async fn delete_document(&self, user_id: &str, id: &str, kind: MemoryType) -> DomainResult<()>;

    async fn delete_segments_by_conversation(
        &self,
        user_id: &str,
        generation_id: &str,
        conversation_id: &str,
        keep_ids: &[String],
    ) -> DomainResult<Vec<String>>;

    async fn list_documents(
        &self,
        user_id: &str,
        generation_id: &str,
        memory_types: &[MemoryType],
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>>;

    /// Workspace-scoped scan for erasure and export. Includes invalidated
    /// documents so a cleanup can remove them. Exports must filter visibility.
    async fn lifecycle_document_page(
        &self,
        user_id: &str,
        workspace_id: &str,
        after_node_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>>;

    async fn list_documents_by_node_ids(
        &self,
        user_id: &str,
        generation_id: &str,
        node_ids: &[String],
    ) -> DomainResult<Vec<MemoryDocument>> {
        Ok(self
            .load_documents(user_id, generation_id, node_ids, None)
            .await?
            .documents)
    }

    /// With a link projection the entire read is workspace scoped. Only
    /// the indicated document type requests incident relation identities.
    async fn load_documents(
        &self,
        user_id: &str,
        generation_id: &str,
        node_ids: &[String],
        projection: Option<LinkProjection<'_>>,
    ) -> DomainResult<DocumentBatch>;

    async fn list_documents_by_conversation(
        &self,
        user_id: &str,
        generation_id: &str,
        conversation_id: &str,
        include_segments: bool,
    ) -> DomainResult<Vec<MemoryDocument>>;

    /// Load visible companions in one read, ordered by creation time and
    /// document ID within each conversation. Seed order belongs to the service.
    async fn load_workspace_conversations(
        &self,
        scope: WorkspaceRead<'_>,
        conversation_ids: &[&str],
        include_segments: bool,
    ) -> DomainResult<Vec<MemoryDocument>>;

    /// Load current, public original segments for authorized evidence expansion.
    /// Return None on overflow, never a truncated projection.
    async fn load_source_segments(
        &self,
        scope: WorkspaceRead<'_>,
        conversation_ids: &[&str],
        limit: usize,
    ) -> DomainResult<Option<Vec<MemoryDocument>>>;

    async fn search(&self, input: SearchInput) -> DomainResult<SearchResult>;

    async fn search_keyword_matches(
        &self,
        input: LexicalSearchInput,
    ) -> DomainResult<Vec<KeywordMatch>>;

    async fn search_facts_at(&self, input: SearchInput) -> DomainResult<Vec<MemoryDocument>>;

    async fn list_fact_lineage(
        &self,
        user_id: &str,
        generation_id: &str,
        fact_id: &str,
    ) -> DomainResult<FactLineage>;

    /// Resolve multi-version chains in one snapshot. A normalized index key
    /// may contain more than one chain. Only verified aliases may be remapped.
    async fn load_workspace_fact_heads(
        &self,
        scope: WorkspaceRead<'_>,
        lineage_group_ids: &[&str],
    ) -> DomainResult<Vec<FactHead>>;

    async fn match_entity_names(
        &self,
        user_id: &str,
        generation_id: &str,
        scope: &str,
        names: &[String],
    ) -> DomainResult<Vec<EntityNameMatch>>;

    async fn list_entity_aliases(
        &self,
        user_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<EntityAlias>>;

    async fn put_entity_alias(&self, alias: EntityAlias) -> DomainResult<EntityAlias>;

    async fn replace_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
        keywords: Vec<MemoryKeywordRecord>,
    ) -> DomainResult<()>;

    async fn list_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
    ) -> DomainResult<Vec<MemoryKeywordRecord>>;

    async fn get_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<Option<KeyMemory>>;

    async fn get_key_memory_by_id(
        &self,
        user_id: &str,
        id: &str,
    ) -> DomainResult<Option<KeyMemory>>;

    async fn count_key_memories(&self, user_id: &str, workspace_id: &str) -> DomainResult<usize>;

    async fn list_key_memories(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<KeyMemory>>;

    async fn search_key_memories(&self, query: KeyMemoryQuery) -> DomainResult<Vec<KeyMemory>>;

    async fn upsert_key_memory(&self, km: KeyMemory) -> DomainResult<()>;

    async fn delete_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<()>;

    async fn link_documents(&self, relation: MemoryRelation) -> DomainResult<()>;

    async fn delete_relations_by_target(
        &self,
        user_id: &str,
        target_node_id: &str,
        relation_type: &str,
    ) -> DomainResult<()>;

    async fn list_relations(
        &self,
        user_id: &str,
        generation_id: &str,
        node_ids: &[String],
        depth: usize,
    ) -> DomainResult<Vec<MemoryRelation>>;

    /// Return a complete traversal or `DomainError::RelationTimeout` when the
    /// graph budget expires. Permission and storage errors remain distinct.
    async fn recall_relations(&self, query: RelationQuery) -> DomainResult<Vec<MemoryRelation>>;

    async fn replace_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()>;

    async fn merge_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()>;

    async fn list_evidences(
        &self,
        user_id: &str,
        node_id: &str,
    ) -> DomainResult<Vec<MemoryEvidence>>;

    async fn list_evidences_by_node_ids(
        &self,
        user_id: &str,
        node_ids: &[String],
    ) -> DomainResult<Vec<MemoryEvidence>>;
}

#[async_trait]
pub trait ConversationRepository: Send + Sync {
    /// Commit the conversation, messages and any response usage together.
    async fn persist_exchange(&self, conversation: ConversationRecord) -> DomainResult<()>;

    async fn get_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> DomainResult<ConversationRecord>;

    async fn get_conversation_in_generation(
        &self,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
    ) -> DomainResult<ConversationRecord>;

    async fn list_conversations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<ConversationListItem>>;

    /// Keyset page over closed, current conversations. Excludes live windows
    /// and superseded sources. Never apply the UI's recent-history limit.
    async fn rebuild_conversation_page(
        &self,
        user_id: &str,
        workspace_id: &str,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<String>>;

    async fn list_timed_out_conversations(
        &self,
        before: DateTime<Utc>,
        limit: usize,
    ) -> DomainResult<Vec<ConversationFinalizeInput>>;

    async fn replace_segments(
        &self,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
        segments: Vec<ConversationSegment>,
    ) -> DomainResult<()>;

    async fn finalize_conversation(&self, input: ConversationFinalizeInput) -> DomainResult<()>;

    async fn request_finalization(
        &self,
        input: ConversationFinalizeInput,
        event: OutboxEvent,
    ) -> DomainResult<bool>;

    async fn update_conversation_state(&self, input: ConversationStateUpdate) -> DomainResult<()>;

    async fn record_token_usage(&self, usage: TokenUsageRecord) -> DomainResult<()>;

    async fn get_token_usage_stats(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<TokenUsageStats>;

    async fn list_token_usages(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<TokenUsageRecord>>;
}

#[async_trait]
pub trait VectorStore: Send + Sync {
    async fn upsert_embedding(&self, input: VectorUpsert) -> DomainResult<()>;

    async fn upsert_embeddings_batch(&self, inputs: Vec<VectorUpsert>) -> DomainResult<()> {
        for item in inputs {
            self.upsert_embedding(item).await?;
        }
        Ok(())
    }

    async fn delete_embedding(
        &self,
        user_id: &str,
        workspace_id: &str,
        node_id: &str,
    ) -> DomainResult<()>;

    async fn delete_by_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<u64>;

    async fn search_similar(
        &self,
        input: VectorSearchInput,
    ) -> DomainResult<Vec<VectorSearchResult>>;

    async fn health(&self) -> DomainResult<()>;
}

#[async_trait]
pub trait APIKeyRepository: Send + Sync {
    async fn create_api_key(&self, record: APIKeyRecord) -> DomainResult<APIKeyRecord>;

    async fn get_api_key_by_id(&self, id: &str) -> DomainResult<Option<APIKeyRecord>>;

    async fn find_api_key_by_hash(
        &self,
        prefix: &str,
        hash: &str,
    ) -> DomainResult<Option<APIKeyRecord>>;

    async fn list_api_keys(&self, user_id: &str) -> DomainResult<Vec<APIKeyRecord>>;

    async fn touch_api_key(&self, id: &str, used_at: DateTime<Utc>) -> DomainResult<()>;

    async fn revoke_api_key(
        &self,
        user_id: &str,
        id: &str,
        revoked_at: DateTime<Utc>,
    ) -> DomainResult<()>;

    async fn delete_api_key(
        &self,
        user_id: &str,
        id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()>;
}

#[async_trait]
pub trait UserRepository: Send + Sync {
    async fn upsert_user(&self, user: UserRecord, is_admin: bool) -> DomainResult<UserRecord>;

    async fn get_user(&self, user_id: &str) -> DomainResult<Option<UserRecord>>;

    async fn list_users(&self, limit: usize) -> DomainResult<Vec<UserRecord>>;

    async fn delete_user(&self, user_id: &str) -> DomainResult<()>;
}

#[async_trait]
pub trait SettingsRepository: Send + Sync {
    async fn get_user_setting(&self, user_id: &str) -> DomainResult<Option<UserSetting>>;

    async fn upsert_user_setting(&self, setting: UserSetting) -> DomainResult<UserSetting>;
}

#[async_trait]
pub trait AuditRepository: Send + Sync {
    async fn append_audit_event(&self, event: AuditEvent) -> DomainResult<()>;

    async fn list_audit_events(
        &self,
        actor_id: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<AuditEvent>>;
}

#[async_trait]
pub trait OutboxRepository: Send + Sync {
    async fn enqueue(&self, event: OutboxEvent) -> DomainResult<()>;

    async fn pending(&self, now: DateTime<Utc>, limit: usize) -> DomainResult<Vec<OutboxEvent>>;

    async fn mark_processed(&self, id: &str, processed_at: DateTime<Utc>) -> DomainResult<()>;

    async fn mark_failed(&self, id: &str, next_available_at: DateTime<Utc>) -> DomainResult<()>;
}

#[async_trait]
pub trait IngestionRepository: Send + Sync {
    async fn record_step(&self, step: crate::IngestionStep<'_>) -> DomainResult<()>;

    async fn ingest_batch(
        &self,
        observer: crate::Observer<'_>,
        idempotency_key: &str,
        batch: IngestBatch,
    ) -> DomainResult<IngestionReceipt>;

    async fn get_receipt(
        &self,
        access: &memstation_domain::AccessContext,
        receipt_id: &str,
    ) -> DomainResult<Option<IngestionReceipt>>;

    async fn list_receipts(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<IngestionReceipt>>;

    async fn open_or_get_window(
        &self,
        observer: crate::Observer<'_>,
        input: WindowInput,
    ) -> DomainResult<ConversationWindow>;

    async fn observed_window(
        &self,
        observer: crate::Observer<'_>,
        workspace_id: &str,
        window_id: &str,
    ) -> DomainResult<ConversationWindow>;

    async fn get_source_record(
        &self,
        access: &memstation_domain::AccessContext,
        source_id: &str,
    ) -> DomainResult<Option<SourceRecord>>;

    async fn list_source_records(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<SourceRecord>>;

    async fn list_stream_watermarks(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<StreamWatermark>>;

    async fn upsert_memory_job(&self, job: MemoryJob) -> DomainResult<MemoryJob>;

    async fn list_memory_jobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryJob>>;
}

#[async_trait]
pub trait LifecycleRepository: Send + Sync {
    async fn create_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
        origin: &str,
        input: CandidateInput,
    ) -> DomainResult<MemoryCandidate>;

    async fn get_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
    ) -> DomainResult<Option<MemoryCandidate>>;

    async fn list_candidates(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryCandidate>>;

    /// Atomically decide a pending candidate and persist its document on approval.
    async fn decide_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
        expected_revision: i64,
        approve: bool,
    ) -> DomainResult<MemoryCandidate>;

    async fn create_operation(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        agent_id: &str,
        kind: &str,
        selector: ForgetSelector,
    ) -> DomainResult<MemoryOperation>;

    async fn get_operation(
        &self,
        user_id: &str,
        workspace_id: &str,
        operation_id: &str,
    ) -> DomainResult<Option<MemoryOperation>>;

    async fn list_operations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryOperation>>;

    async fn update_operation(
        &self,
        user_id: &str,
        op: MemoryOperation,
    ) -> DomainResult<MemoryOperation>;

    async fn create_publication(
        &self,
        user_id: &str,
        source_workspace_id: &str,
        target_node_id: &str,
        input: PublicationInput,
    ) -> DomainResult<MemoryPublication>;

    async fn get_publication(
        &self,
        user_id: &str,
        publication_id: &str,
    ) -> DomainResult<Option<MemoryPublication>>;

    async fn list_publications(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryPublication>>;

    async fn retract_publication(
        &self,
        user_id: &str,
        publication_id: &str,
        operation_id: &str,
    ) -> DomainResult<MemoryPublication>;

    async fn put_tombstone(&self, tombstone: MemoryTombstone) -> DomainResult<()>;

    async fn list_tombstones(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<MemoryTombstone>>;

    async fn control_overview(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<MemoryControlOverview>;
}

#[async_trait]
pub trait IdentityRepository: Send + Sync {
    async fn ensure_personal_workspace(
        &self,
        user_id: &str,
        user_name: &str,
    ) -> DomainResult<Workspace>;

    async fn create_workspace(&self, workspace: Workspace) -> DomainResult<Workspace>;

    async fn get_workspace(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Option<Workspace>>;

    async fn list_workspaces(&self, query: WorkspaceQuery) -> DomainResult<WorkspacePage>;

    async fn update_workspace(
        &self,
        workspace: Workspace,
        expected_policy_version: i64,
    ) -> DomainResult<Workspace>;

    async fn upsert_actor(&self, actor: ActorRecord) -> DomainResult<ActorRecord>;

    async fn list_workspace_actors(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<WorkspaceActor>>;

    async fn create_agent(
        &self,
        agent: Agent,
        capabilities: Vec<String>,
    ) -> DomainResult<AgentDetail>;

    async fn get_agent(&self, user_id: &str, agent_id: &str) -> DomainResult<Option<AgentDetail>>;

    async fn list_agents(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> DomainResult<Vec<AgentDetail>>;

    async fn upsert_workspace_grant(&self, grant: WorkspaceGrant) -> DomainResult<WorkspaceGrant>;

    async fn get_workspace_grant(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
    ) -> DomainResult<Option<WorkspaceGrant>>;

    async fn create_integration(&self, integration: Integration) -> DomainResult<Integration>;

    async fn list_integrations(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Integration>>;

    async fn create_partition(&self, partition: Partition) -> DomainResult<Partition>;

    async fn get_partition(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
    ) -> DomainResult<Option<Partition>>;

    async fn list_partitions(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Partition>>;

    async fn update_partition_audience(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        expected_revision: i64,
        audience_actor_ids: Vec<String>,
    ) -> DomainResult<Partition>;
}

#[async_trait]
pub trait MemoryGenerationRepository: Send + Sync {
    async fn ensure_active_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        default_embedding_model: &str,
    ) -> DomainResult<MemoryGeneration>;

    async fn create_generation(
        &self,
        generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration>;

    async fn get_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Option<MemoryGeneration>>;

    async fn list_generations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryGeneration>>;

    async fn activate_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration>;

    async fn update_generation(
        &self,
        generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration>;

    async fn put_source_snapshot(
        &self,
        snapshot: MemorySourceSnapshot,
    ) -> DomainResult<MemorySourceSnapshot>;

    async fn get_latest_source_snapshot(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Option<MemorySourceSnapshot>>;

    async fn put_generation_source(
        &self,
        source: MemoryGenerationSource,
    ) -> DomainResult<MemoryGenerationSource>;

    async fn list_generation_sources(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationSource>>;

    async fn put_generation_carry(
        &self,
        carry: MemoryGenerationCarry,
    ) -> DomainResult<MemoryGenerationCarry>;

    async fn list_generation_carries(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationCarry>>;
}

#[async_trait]
pub trait AICallRepository: Send + Sync {
    async fn start_ai_call(&self, call: AICall) -> DomainResult<()>;

    async fn finish_ai_call(&self, call: AICall) -> DomainResult<()>;

    async fn get_ai_call(
        &self,
        user_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> DomainResult<Option<AICall>>;

    async fn list_ai_calls(
        &self,
        user_id: &str,
        query: AIUsageQuery,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<AICall>>;

    async fn upsert_embedding_profile(
        &self,
        profile: EmbeddingIndexProfile,
    ) -> DomainResult<EmbeddingIndexProfile>;

    async fn get_embedding_profile(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
        embedding_version: i32,
    ) -> DomainResult<Option<EmbeddingIndexProfile>>;
}

#[async_trait]
pub trait MediaRepository: Send + Sync {
    async fn put_blob_meta(&self, blob: BlobObject) -> DomainResult<()>;

    async fn get_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<Option<BlobObject>>;

    async fn delete_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()>;

    async fn list_blobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<BlobObject>>;

    async fn replace_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        parts: Vec<MessagePart>,
    ) -> DomainResult<()>;

    async fn list_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePart>>;

    async fn replace_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        artifacts: Vec<MessagePartArtifact>,
    ) -> DomainResult<()>;

    async fn list_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePartArtifact>>;
}

#[async_trait]
pub trait SystemConfigRepository: Send + Sync {
    async fn get_system_setting(&self, id: &str) -> DomainResult<Option<SystemSettingRecord>>;

    async fn upsert_system_setting(
        &self,
        setting: SystemSettingRecord,
    ) -> DomainResult<SystemSettingRecord>;
}

#[async_trait]
pub trait ProviderConfigRepository: Send + Sync {
    async fn get_provider_credential(
        &self,
        scope: &str,
        provider: &str,
    ) -> DomainResult<Option<ProviderCredentialRecord>>;

    async fn list_provider_credentials(
        &self,
        scope: Option<&str>,
    ) -> DomainResult<Vec<ProviderCredentialRecord>>;

    async fn upsert_provider_credential(
        &self,
        record: ProviderCredentialRecord,
    ) -> DomainResult<ProviderCredentialRecord>;

    async fn delete_provider_credential(&self, scope: &str, provider: &str) -> DomainResult<()>;
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, blob: BlobObject, data: &[u8]) -> DomainResult<BlobObject>;

    async fn get(&self, blob: &BlobObject) -> DomainResult<Vec<u8>>;

    async fn delete(&self, blob: &BlobObject) -> DomainResult<()>;
}

#[async_trait]
pub trait DeletionJournal: Send + Sync {
    async fn initialize(&self, expected_deployment_id: Option<&str>) -> DomainResult<String>;

    async fn append(&self, intent: DeletionIntent) -> DomainResult<DeletionEntry>;

    async fn verify_chain(&self) -> DomainResult<String>;

    async fn list_entries(&self) -> DomainResult<Vec<DeletionEntry>>;
}
