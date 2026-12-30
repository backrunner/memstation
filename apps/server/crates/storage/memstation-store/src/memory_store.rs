use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod observed;
use crate::ingestion::{self, StoredEvent, should_update_source};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    AICall, AIUsageQuery, Agent, AgentDetail, AuditEvent, CandidateInput, ConversationListItem,
    ConversationRecord, ConversationSegment, ConversationWindow, DomainError, DomainResult,
    EntityAlias, EventAcceptance, FactLineage, ForgetSelector, IngestBatch, IngestionReceipt,
    Integration, KeyMemory, KeywordMatch, MemoryCandidate, MemoryControlOverview, MemoryDocument,
    MemoryEvidence, MemoryGeneration, MemoryJob, MemoryOperation, MemoryPublication,
    MemoryRelation, MemoryType, MessagePart, MessagePartArtifact, OutboxEvent, Partition,
    PublicationInput, RelationQuery, SearchInput, SearchResult, SourceRecord, SourceSummary,
    StreamWatermark, TokenUsageStats, UserRecord, UserSetting, WindowInput, Workspace,
    WorkspaceActor, WorkspaceGrant, WorkspacePage, WorkspaceQuery, access_id, classify_time_tier,
    derive_activity_at, extract_doc_category, extract_doc_topics, fact_valid_at, metadata_string,
    normalize_category_filter, normalize_topics, personal_capabilities, personal_workspace_id,
    relation_types_for_mode, stale_penalty, time_decay, validate_relation_mode,
};
use parking_lot::RwLock;
use uuid::Uuid;

use crate::graph_walk::walk_relations;
use crate::lexical::{
    BM25_B, BM25_K1, SearchIndexScope, bm25_lookup_terms, bm25_query_term_idf,
    build_key_memory_search_payload, build_search_index_payload, ensure_fact_lineage_metadata,
    extract_query_terms, normalize_bm25_score,
};
use crate::lineage::{FactRevision, lineage_for, workspace_heads};
use crate::models::{
    APIKeyRecord, ActorRecord, BlobObject, ConversationFinalizeInput, ConversationStateUpdate,
    DocumentBatch, EmbeddingIndexProfile, EntityNameMatch, FactHead, KeyMemoryQuery,
    LexicalSearchInput, LinkProjection, MemoryGenerationCarry, MemoryGenerationSource,
    MemoryKeywordRecord, MemorySourceSnapshot, MemoryTombstone, ProviderCredentialRecord,
    SystemSettingRecord, TokenUsageRecord, WorkspaceRead,
};
use crate::traits::{
    AICallRepository, APIKeyRepository, AuditRepository, ConversationRepository,
    IdentityRepository, IngestionRepository, LifecycleRepository, MediaRepository,
    MemoryGenerationRepository, MemoryRepository, OutboxRepository, ProviderConfigRepository,
    SettingsRepository, SystemConfigRepository, UserRepository,
};

#[derive(Debug, Clone)]
struct FactHistoryEntry {
    recorded_at: DateTime<Utc>,
    recorded_to: Option<DateTime<Utc>>,
    doc: MemoryDocument,
}

#[derive(Debug, Clone)]
struct StreamState {
    stream_id: String,
    integration_id: String,
    user_id: String,
    workspace_id: String,
    partition_id: String,
    accepted_sequence: i64,
    indexed_sequence: i64,
    current_conversation_id: String,
    generation_id: String,
}

#[derive(Debug)]
struct SourceProjection {
    stream_id: String,
    revision: i64,
    record: Option<SourceRecord>,
}

#[derive(Debug, Clone)]
struct ReceiptEntry {
    user_id: String,
    payload_hash: String,
    receipt: IngestionReceipt,
}

#[derive(Debug, Clone)]
struct StoredUser {
    record: UserRecord,
    _is_admin: bool,
}

#[derive(Debug, Clone)]
struct IndexedSearchDoc {
    user_id: String,
    workspace_id: String,
    partition_id: String,
    generation_id: String,
    node_id: String,
    node_type: MemoryType,
    category: String,
    topics: Vec<String>,
    doc_len: u32,
    search_text_lower: String,
    terms: Vec<String>,
}

type PostingKey = (String, String, String, String);
type PostingBucket = HashMap<String, (u32, f64)>;
type TermHit<'a> = (&'a str, u32, f64, u32);

/// True in-memory inverted BM25 index mirrored identically with PostgreSQL `memory_search_docs`
/// + `memory_search_postings`.
#[derive(Debug, Default)]
struct InMemorySearchIndex {
    docs: HashMap<(String, String), IndexedSearchDoc>, // (user_id, node_id) -> doc
    postings: HashMap<PostingKey, PostingBucket>, // (user, ws, gen, term) -> node_id -> (tf, field_boost)
}

impl InMemorySearchIndex {
    fn remove_node(&mut self, user_id: &str, node_id: &str) {
        if let Some(prev) = self
            .docs
            .remove(&(user_id.to_string(), node_id.to_string()))
        {
            for term in prev.terms {
                let pkey = (
                    prev.user_id.clone(),
                    prev.workspace_id.clone(),
                    prev.generation_id.clone(),
                    term,
                );
                let remove_empty = if let Some(bucket) = self.postings.get_mut(&pkey) {
                    bucket.remove(&prev.node_id);
                    bucket.is_empty()
                } else {
                    false
                };
                if remove_empty {
                    self.postings.remove(&pkey);
                }
            }
        }
    }

    fn upsert_payload(
        &mut self,
        scope: SearchIndexScope<'_>,
        node_id: &str,
        node_type: MemoryType,
        payload: crate::lexical::SearchIndexPayload,
    ) {
        let SearchIndexScope {
            user_id,
            workspace_id,
            partition_id,
            generation_id,
        } = scope;
        self.remove_node(user_id, node_id);
        let mut terms = Vec::with_capacity(payload.postings.len());
        for p in payload.postings {
            terms.push(p.term.clone());
            let pkey = (
                user_id.to_string(),
                workspace_id.to_string(),
                generation_id.to_string(),
                p.term,
            );
            self.postings
                .entry(pkey)
                .or_default()
                .insert(node_id.to_string(), (p.tf, p.field_boost));
        }
        self.docs.insert(
            (user_id.to_string(), node_id.to_string()),
            IndexedSearchDoc {
                user_id: user_id.to_string(),
                workspace_id: workspace_id.to_string(),
                partition_id: partition_id.to_string(),
                generation_id: generation_id.to_string(),
                node_id: node_id.to_string(),
                node_type,
                category: payload.category,
                topics: payload.topics,
                doc_len: payload.doc_len,
                search_text_lower: payload.search_text.to_lowercase(),
                terms,
            },
        );
    }

    fn upsert_document(&mut self, doc: &MemoryDocument, extra_keywords: &[String]) {
        if !doc.status.is_empty() && doc.status != "active" && doc.status != "current" {
            self.remove_node(&doc.user_id, &doc.node_id);
            return;
        }
        let ws = resolve_workspace(&doc.user_id, &doc.workspace_id);
        let payload = build_search_index_payload(doc, extra_keywords);
        self.upsert_payload(
            SearchIndexScope {
                user_id: &doc.user_id,
                workspace_id: &ws,
                partition_id: &doc.partition_id,
                generation_id: &doc.generation_id,
            },
            &doc.node_id,
            doc.memory_type.clone(),
            payload,
        );
    }

    fn upsert_key_memory(&mut self, km: &KeyMemory) {
        let ws = resolve_workspace(&km.user_id, &km.workspace_id);
        let node_id = if km.node_id.is_empty() {
            format!("node:key_memory:{}", km.id)
        } else {
            km.node_id.clone()
        };
        let payload = build_key_memory_search_payload(km);
        self.upsert_payload(
            SearchIndexScope {
                user_id: &km.user_id,
                workspace_id: &ws,
                partition_id: "",
                generation_id: "",
            },
            &node_id,
            MemoryType::KeyMemory,
            payload,
        );
    }

    fn matches_filters(
        doc: &IndexedSearchDoc,
        input: &LexicalSearchInput,
        ws: &str,
        categories: &[String],
        topics: &[String],
    ) -> bool {
        let LexicalSearchInput {
            user_id,
            partition_id,
            generation_id,
            allowed_types,
            ..
        } = input;
        if &doc.user_id != user_id || doc.workspace_id != ws {
            return false;
        }
        if !partition_id.trim().is_empty() {
            if !doc.partition_id.is_empty() && &doc.partition_id != partition_id {
                return false;
            }
        } else if !doc.partition_id.is_empty() {
            return false;
        }
        if !generation_id.trim().is_empty()
            && &doc.generation_id != generation_id
            && !(doc.generation_id.is_empty() && doc.node_type == MemoryType::KeyMemory)
        {
            return false;
        }
        if !allowed_types.is_empty() && !allowed_types.contains(&doc.node_type) {
            return false;
        }
        if !categories.is_empty() && !categories.contains(&doc.category) {
            return false;
        }
        if !topics.is_empty() && !doc.topics.iter().any(|t| topics.contains(t)) {
            return false;
        }
        true
    }

    fn search(&self, input: &LexicalSearchInput) -> Vec<KeywordMatch> {
        let qterms = bm25_lookup_terms(&input.query);
        if qterms.is_empty() {
            return Vec::new();
        }
        let limit = if input.limit == 0 { 20 } else { input.limit };
        let ws = resolve_workspace(&input.user_id, &input.workspace_id);
        let categories: Vec<String> = input
            .categories
            .iter()
            .map(|c| normalize_category_filter(c))
            .filter(|c| !c.is_empty())
            .collect();
        let topics = normalize_topics(input.topics.iter());

        // Corpus stats over matching scope.
        let mut total_docs = 0usize;
        let mut total_len = 0u64;
        let mut distinct_gens: HashSet<&str> = HashSet::new();
        for doc in self.docs.values() {
            if Self::matches_filters(doc, input, &ws, &categories, &topics) {
                total_docs += 1;
                total_len += u64::from(doc.doc_len.max(1));
                distinct_gens.insert(doc.generation_id.as_str());
            }
        }
        if total_docs == 0 {
            return Vec::new();
        }
        let avgdl = (total_len as f64 / total_docs as f64).max(1.0);

        let search_gens: Vec<String> = if input.generation_id.trim().is_empty() {
            distinct_gens.into_iter().map(ToString::to_string).collect()
        } else if input.allowed_types.is_empty()
            || input.allowed_types.contains(&MemoryType::KeyMemory)
        {
            vec![input.generation_id.clone(), String::new()]
        } else {
            vec![input.generation_id.clone()]
        };

        // Gather inverted postings per query term.
        let mut per_term_hits: Vec<(&str, f64, Vec<TermHit<'_>>)> =
            Vec::with_capacity(qterms.len());
        let mut query_idf_mass = 0.0_f64;

        for q in &qterms {
            let term = &q.text;
            let mut hits: Vec<TermHit<'_>> = Vec::new();
            let mut seen_nodes: HashSet<&str> = HashSet::new();
            for gen_id in &search_gens {
                let pkey = (
                    input.user_id.clone(),
                    ws.clone(),
                    gen_id.clone(),
                    term.clone(),
                );
                if let Some(bucket) = self.postings.get(&pkey) {
                    for (node_id, &(tf, field_boost)) in bucket {
                        if !seen_nodes.insert(node_id.as_str()) {
                            continue;
                        }
                        let Some(doc) = self.docs.get(&(input.user_id.clone(), node_id.clone()))
                        else {
                            continue;
                        };
                        if !Self::matches_filters(doc, input, &ws, &categories, &topics) {
                            continue;
                        }
                        hits.push((doc.node_id.as_str(), tf, field_boost, doc.doc_len.max(1)));
                    }
                }
            }
            let df = hits.len();
            if df == 0 && q.alternative {
                continue;
            }
            let idf = bm25_query_term_idf(total_docs, df) * q.weight;
            query_idf_mass += idf;
            per_term_hits.push((term.as_str(), idf, hits));
        }

        // Accumulate exact Okapi BM25 scores across candidate nodes.
        let mut accum: HashMap<&str, (f64, f64, usize)> = HashMap::new();
        for (_term, idf, hits) in &per_term_hits {
            for &(node_id, tf, field_boost, doc_len) in hits {
                let tf_f = tf as f64;
                let num = tf_f * (BM25_K1 + 1.0);
                let den = tf_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (doc_len as f64 / avgdl));
                let entry = accum.entry(node_id).or_insert((0.0, 0.0, 0));
                entry.0 += idf * (num / den) * field_boost;
                entry.1 += idf;
                entry.2 += 1;
            }
        }

        let mut matches: Vec<KeywordMatch> = accum
            .into_iter()
            .filter_map(|(node_id, (raw_bm25, matched_idf, matched_terms))| {
                let score = normalize_bm25_score(raw_bm25, matched_idf, query_idf_mass);
                if matched_terms > 0 && score > 0.0 {
                    Some(KeywordMatch {
                        node_id: node_id.to_string(),
                        score,
                        matched_terms,
                    })
                } else {
                    None
                }
            })
            .collect();

        // Substring fallback ONLY when tokenized inverted postings produced zero hits
        // (e.g. partial code identifier or unsegmented compound substring).
        if matches.is_empty() {
            let needle = input.query.trim().to_lowercase();
            if needle.chars().count() >= 2 {
                for doc in self.docs.values() {
                    if Self::matches_filters(doc, input, &ws, &categories, &topics)
                        && doc.search_text_lower.contains(&needle)
                    {
                        matches.push(KeywordMatch {
                            node_id: doc.node_id.clone(),
                            score: 0.45,
                            matched_terms: 1,
                        });
                    }
                }
            }
        }

        matches.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.matched_terms.cmp(&a.matched_terms))
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        matches.truncate(limit);
        matches
    }
}

#[derive(Debug, Default)]
struct State {
    // Users, API keys, settings, config
    users: HashMap<String, StoredUser>,
    api_keys: HashMap<String, APIKeyRecord>,
    user_settings: HashMap<String, UserSetting>,
    system_settings: HashMap<String, SystemSettingRecord>,
    provider_credentials: HashMap<(String, String), ProviderCredentialRecord>,
    audit_events: Vec<AuditEvent>,
    outbox_events: HashMap<String, OutboxEvent>,

    // Conversations & usage
    conversations: HashMap<(String, String), ConversationRecord>,
    segments: HashMap<(String, String, String), Vec<ConversationSegment>>,
    token_usages: Vec<TokenUsageRecord>,

    // Memory graph
    documents: HashMap<String, MemoryDocument>, // keyed by doc_key(user, gen, kind, id)
    fact_history: HashMap<(String, String), Vec<FactHistoryEntry>>, // (user_id, node_id)
    keywords: HashMap<(String, String), Vec<MemoryKeywordRecord>>, // (user_id, summary_id)
    key_memories: HashMap<(String, String, String), KeyMemory>, // (user_id, workspace_id, key)
    relations: HashMap<String, MemoryRelation>,
    evidences: HashMap<(String, String), Vec<MemoryEvidence>>, // (user_id, node_id)
    entity_aliases: HashMap<String, EntityAlias>,
    search_index: InMemorySearchIndex,

    // Identity
    workspaces: HashMap<String, Workspace>,
    actors: HashMap<(String, String), ActorRecord>, // (user_id, actor_id)
    agents: HashMap<(String, String), Agent>,       // (user_id, agent_id)
    workspace_grants: HashMap<(String, String, String), WorkspaceGrant>, // (user, ws, agent)
    integrations: HashMap<String, Integration>,
    partitions: HashMap<String, Partition>,

    // Ingestion
    observed: HashMap<String, observed::Observed>,
    processing: HashMap<String, std::collections::BTreeMap<i64, (String, String)>>,
    progress: HashMap<String, ingestion::progress::Progress>,
    external_members: HashMap<(String, String), HashSet<String>>,
    external_namespaces: HashMap<(String, String), String>,
    streams: HashMap<String, StreamState>,
    receipts: HashMap<String, ReceiptEntry>,
    receipt_by_idem: HashMap<(String, String, String, String), String>, // (user, ws, stream, idem) -> receipt_id
    events: HashMap<(String, String, String, String), StoredEvent>,
    sources: HashMap<(String, String, String), SourceProjection>, // (user, ws, source_id)
    memory_jobs: HashMap<String, MemoryJob>,

    // Lifecycle
    candidates: HashMap<(String, String), MemoryCandidate>,
    operations: HashMap<String, MemoryOperation>,
    publications: HashMap<String, MemoryPublication>,
    tombstones: HashMap<TombstoneKey, MemoryTombstone>,

    // Generations
    generations: HashMap<String, MemoryGeneration>,
    snapshots: HashMap<String, MemorySourceSnapshot>,
    generation_sources: HashMap<String, MemoryGenerationSource>,
    generation_carries: HashMap<String, MemoryGenerationCarry>,

    // AI calls & embedding profiles
    ai_calls: HashMap<String, AICall>,
    embedding_profiles: HashMap<(String, String, String, i32), EmbeddingIndexProfile>,

    // Media
    blobs: HashMap<(String, String, String), BlobObject>, // (user, ws, blob_id)
    message_parts: HashMap<(String, String, String), Vec<MessagePart>>, // (user, ws, conv)
    part_artifacts: HashMap<(String, String, String), Vec<MessagePartArtifact>>, // (user, ws, conv)
}

/// Complete, zero-dependency thread-safe in-memory store implementing all MemStation repository traits.
#[derive(Debug, Default, Clone)]
pub struct InMemoryStore {
    state: Arc<RwLock<State>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(State::default())),
        }
    }
}

fn doc_key(user_id: &str, generation_id: &str, kind: &MemoryType, id: &str) -> String {
    format!("{user_id}\x1f{generation_id}\x1f{}\x1f{id}", kind.as_str())
}

fn resolve_workspace(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id)
    } else {
        String::new()
    }
}

fn matches_doc_generation(requested: &str, doc: &MemoryDocument) -> bool {
    let req = requested.trim();
    if req.is_empty() || doc.generation_id == req {
        return true;
    }
    doc.generation_id.is_empty() && doc.memory_type == MemoryType::KeyMemory
}

fn matches_workspace_filter(requested_ws: &str, user_id: &str, actual_ws: &str) -> bool {
    let req = requested_ws.trim();
    if req.is_empty() {
        return true;
    }
    let actual = if actual_ws.trim().is_empty() {
        personal_workspace_id(user_id)
    } else {
        actual_ws.trim().to_string()
    };
    actual == req
}

// ============================================================================
// MemoryRepository
// ============================================================================

type TombstoneKey = (String, String, String, String, String);

impl State {
    fn invalidate_sources(
        &mut self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        changed: &HashSet<&str>,
    ) {
        if !changed.is_empty() {
            let mut invalidated = Vec::new();
            for doc in self.documents.values_mut() {
                if doc.user_id == user_id
                    && doc.workspace_id == workspace_id
                    && doc.partition_id == partition_id
                    && doc.status != "source_invalidated"
                    && (self
                        .observed
                        .get(&doc.conversation_id)
                        .is_some_and(|w| w.retired)
                        || doc
                            .source_refs
                            .iter()
                            .any(|r| changed.contains(r.message_id.as_str())))
                {
                    doc.status = "source_invalidated".into();
                    doc.revision += 1;
                    doc.updated_at = Utc::now();
                    invalidated.push(doc.node_id.clone());
                }
            }
            for node in invalidated {
                self.search_index.remove_node(user_id, &node);
            }
        }
    }

    fn public_nodes(&self, user_id: &str, workspace: &str, generation_id: &str) -> HashSet<&str> {
        let mut nodes: HashSet<&str> = self
            .visible_documents()
            .filter(|d| {
                d.user_id == user_id
                    && matches_workspace_filter(workspace, user_id, &d.workspace_id)
                    && d.partition_id.is_empty()
                    && matches!(d.status.as_str(), "active" | "current")
                    && matches_doc_generation(generation_id, d)
            })
            .map(|d| d.node_id.as_str())
            .collect();
        for km in self.key_memories.values() {
            if km.user_id == user_id && km.workspace_id == workspace {
                nodes.insert(&km.node_id);
            }
        }
        nodes
    }

    fn visible_documents(&self) -> impl Iterator<Item = &MemoryDocument> {
        self.documents
            .values()
            .filter(|d| d.status != "source_invalidated")
    }

    fn sources_current(&self, doc: &MemoryDocument) -> bool {
        doc.source_refs.iter().all(|r| {
            self.sources
                .get(&(
                    doc.user_id.clone(),
                    doc.workspace_id.clone(),
                    r.message_id.clone(),
                ))
                .and_then(|source| source.record.as_ref())
                .is_some_and(|source| {
                    r.workspace_id == doc.workspace_id
                        && source.partition_id == doc.partition_id
                        && source.revision == r.revision
                        && (r.part_index as usize) < source.parts.len()
                })
        })
    }

    fn store_document(&mut self, mut doc: MemoryDocument) -> DomainResult<()> {
        if doc.user_id.trim().is_empty() || doc.id.trim().is_empty() {
            return Err(DomainError::Validation(
                "memory document requires user_id and id".into(),
            ));
        }
        let now = Utc::now();
        if doc.node_id.trim().is_empty() {
            doc.node_id = format!("node:{}:{}", doc.memory_type.as_str(), doc.id);
        }
        if doc.workspace_id.trim().is_empty() {
            doc.workspace_id = personal_workspace_id(&doc.user_id);
        }
        if let Some(observed) = self.observed.get(&doc.conversation_id) {
            let stream = self
                .streams
                .get(&observed.stream_id)
                .ok_or(DomainError::AccessConflict)?;
            if observed.retired
                || self
                    .conversations
                    .get(&(doc.user_id.clone(), doc.conversation_id.clone()))
                    .is_none_or(|c| c.finalize_status == "active")
                || stream.user_id != doc.user_id
                || stream.workspace_id != doc.workspace_id
                || stream.partition_id != doc.partition_id
            {
                return Err(DomainError::AccessConflict);
            }
            let segment = self
                .segments
                .get(&(
                    doc.user_id.clone(),
                    doc.conversation_id.clone(),
                    doc.generation_id.clone(),
                ))
                .and_then(|segments| {
                    segments
                        .iter()
                        .find(|s| s.id == doc.id && s.content == doc.content)
                })
                .map(|s| (s.start_sequence, s.end_sequence));
            ingestion::windows::attach_links(&mut doc, &observed.links, segment)?;
        }
        if !self.sources_current(&doc) {
            return Err(DomainError::AccessConflict);
        }
        if doc.status.trim().is_empty() {
            doc.status = "active".into();
        }
        if doc.created_at.timestamp() == 0 {
            doc.created_at = now;
        }
        doc.updated_at = now;
        let activity =
            derive_activity_at(doc.activity_at, Some(doc.updated_at), Some(doc.created_at));
        doc.activity_at = Some(activity);
        doc.time_tier = classify_time_tier(Some(activity), now);

        if doc.memory_type == MemoryType::Fact {
            doc = ensure_fact_lineage_metadata(doc);
        }

        let key = doc_key(&doc.user_id, &doc.generation_id, &doc.memory_type, &doc.id);
        if let Some(existing) = self.documents.get(&key) {
            if existing.workspace_id != doc.workspace_id
                || existing.partition_id != doc.partition_id
                || (existing.conversation_id != doc.conversation_id
                    && self.observed.contains_key(&existing.conversation_id))
            {
                return Err(DomainError::AccessConflict);
            }
            doc.created_at = existing.created_at;
            doc.revision = existing.revision.max(doc.revision) + 1;
        } else {
            doc.revision = doc.revision.max(1);
        }

        if doc.memory_type == MemoryType::Fact {
            let hist_key = (doc.user_id.clone(), doc.node_id.clone());
            let entries = self.fact_history.entry(hist_key).or_default();
            if let Some(last) = entries.last_mut()
                && last.recorded_to.is_none()
            {
                last.recorded_to = Some(now);
            }
            entries.push(FactHistoryEntry {
                recorded_at: now,
                recorded_to: None,
                doc: doc.clone(),
            });
        }

        let extra_kws: Vec<String> = self
            .keywords
            .get(&(doc.user_id.clone(), doc.id.clone()))
            .map(|list| list.iter().map(|k| k.keyword.clone()).collect())
            .unwrap_or_default();
        self.search_index.upsert_document(&doc, &extra_kws);
        self.documents.insert(key, doc);
        Ok(())
    }
}

#[async_trait]
impl MemoryRepository for InMemoryStore {
    async fn store_document(&self, doc: MemoryDocument) -> DomainResult<()> {
        self.state.write().store_document(doc)
    }

    async fn get_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        let guard = self.state.read();
        let mut matches: Vec<&MemoryDocument> = guard
            .visible_documents()
            .filter(|d| d.user_id == user_id && d.id == id && d.memory_type == kind)
            .collect();
        matches.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        matches
            .first()
            .map(|d| (*d).clone())
            .ok_or_else(|| DomainError::NotFound(format!("memory document {id} not found")))
    }

    async fn get_document_in_generation(
        &self,
        user_id: &str,
        generation_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        let guard = self.state.read();
        let key = doc_key(user_id, generation_id, &kind, id);
        if let Some(doc) = guard
            .documents
            .get(&key)
            .filter(|d| d.status != "source_invalidated")
        {
            return Ok(doc.clone());
        }
        if kind == MemoryType::KeyMemory {
            let fallback_key = doc_key(user_id, "", &kind, id);
            if let Some(doc) = guard
                .documents
                .get(&fallback_key)
                .filter(|d| d.status != "source_invalidated")
            {
                return Ok(doc.clone());
            }
        }
        Err(DomainError::NotFound(format!(
            "memory document {id} not found in generation {generation_id}"
        )))
    }

    async fn update_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
        content: &str,
    ) -> DomainResult<MemoryDocument> {
        let now = Utc::now();
        let mut guard = self.state.write();
        let target_key = guard
            .documents
            .iter()
            .find(|(_, d)| {
                d.status != "source_invalidated"
                    && d.user_id == user_id
                    && d.id == id
                    && d.memory_type == kind
            })
            .map(|(k, _)| k.clone())
            .ok_or_else(|| DomainError::NotFound(format!("memory document {id} not found")))?;

        let updated = {
            let doc = guard
                .documents
                .get_mut(&target_key)
                .expect("key verified above");
            doc.content = content.to_string();
            doc.updated_at = now;
            doc.revision += 1;
            doc.clone()
        };

        if updated.memory_type == MemoryType::Fact {
            let hist_key = (updated.user_id.clone(), updated.node_id.clone());
            let entries = guard.fact_history.entry(hist_key).or_default();
            if let Some(last) = entries.last_mut()
                && last.recorded_to.is_none()
            {
                last.recorded_to = Some(now);
            }
            entries.push(FactHistoryEntry {
                recorded_at: now,
                recorded_to: None,
                doc: updated.clone(),
            });
        }
        let extra_kws: Vec<String> = guard
            .keywords
            .get(&(updated.user_id.clone(), updated.id.clone()))
            .map(|list| list.iter().map(|k| k.keyword.clone()).collect())
            .unwrap_or_default();
        guard.search_index.upsert_document(&updated, &extra_kws);
        Ok(updated)
    }

    async fn delete_document(&self, user_id: &str, id: &str, kind: MemoryType) -> DomainResult<()> {
        let mut guard = self.state.write();
        let removed_nodes: Vec<String> = guard
            .documents
            .values()
            .filter(|d| d.user_id == user_id && d.id == id && d.memory_type == kind)
            .map(|d| d.node_id.clone())
            .collect();
        guard
            .documents
            .retain(|_, d| !(d.user_id == user_id && d.id == id && d.memory_type == kind));
        for node_id in &removed_nodes {
            guard.relations.retain(|_, r| {
                !(r.user_id == user_id && (r.src_node_id == *node_id || r.dst_node_id == *node_id))
            });
            guard
                .evidences
                .remove(&(user_id.to_string(), node_id.clone()));
            guard
                .fact_history
                .remove(&(user_id.to_string(), node_id.clone()));
            guard.search_index.remove_node(user_id, node_id);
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
        let keep: HashSet<&str> = keep_ids.iter().map(String::as_str).collect();
        let mut guard = self.state.write();
        let mut deleted_nodes = Vec::new();
        guard.documents.retain(|_, d| {
            let matches = d.user_id == user_id
                && d.memory_type == MemoryType::Segment
                && d.conversation_id == conversation_id
                && (generation_id.is_empty() || d.generation_id == generation_id)
                && !keep.contains(d.id.as_str());
            if matches {
                deleted_nodes.push(d.node_id.clone());
                false
            } else {
                true
            }
        });
        for node_id in &deleted_nodes {
            guard.search_index.remove_node(user_id, node_id);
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
        let guard = self.state.read();
        let mut docs: Vec<MemoryDocument> = guard
            .visible_documents()
            .filter(|d| {
                d.user_id == user_id
                    && matches_doc_generation(generation_id, d)
                    && (memory_types.is_empty() || memory_types.contains(&d.memory_type))
            })
            .cloned()
            .collect();
        docs.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        if limit > 0 && docs.len() > limit {
            docs.truncate(limit);
        }
        Ok(docs)
    }

    async fn lifecycle_document_page(
        &self,
        user_id: &str,
        workspace_id: &str,
        after_node_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let guard = self.state.read();
        let mut page: Vec<_> = guard
            .documents
            .values()
            .filter(|doc| {
                doc.user_id == user_id
                    && doc.workspace_id == workspace_id
                    && doc.node_id.as_str() > after_node_id
            })
            .collect();
        let keys: Vec<_> = guard
            .key_memories
            .values()
            .filter(|km| {
                km.user_id == user_id
                    && km.workspace_id == workspace_id
                    && km.node_id.as_str() > after_node_id
            })
            .map(|km| MemoryDocument {
                user_id: km.user_id.clone(),
                workspace_id: km.workspace_id.clone(),
                node_id: km.node_id.clone(),
                id: km.id.clone(),
                memory_type: MemoryType::KeyMemory,
                metadata: HashMap::from([(
                    "key".into(),
                    serde_json::Value::String(km.key.clone()),
                )]),
                created_at: km.created_at,
                ..Default::default()
            })
            .collect();
        page.extend(&keys);
        page.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        Ok(page.into_iter().take(limit).cloned().collect())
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
        let wanted: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        let guard = self.state.read();
        let mut docs: Vec<MemoryDocument> = guard
            .visible_documents()
            .filter(|d| {
                d.user_id == user_id
                    && matches_doc_generation(generation_id, d)
                    && wanted.contains(d.node_id.as_str())
                    && projection.as_ref().is_none_or(|p| {
                        d.workspace_id == p.workspace_id
                            && d.partition_id.is_empty()
                            && matches!(d.status.as_str(), "active" | "current")
                    })
            })
            .cloned()
            .collect();
        docs.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        let mut batch = DocumentBatch {
            documents: docs,
            ..Default::default()
        };
        let Some(p) = projection else {
            return Ok(batch);
        };
        for doc in &batch.documents {
            if doc.memory_type == p.memory_type {
                batch.links.insert(doc.node_id.clone(), Vec::new());
            }
        }
        if batch.links.is_empty() {
            return Ok(batch);
        }
        let allowed = guard.public_nodes(user_id, p.workspace_id, generation_id);
        for edge in guard.relations.values() {
            if edge.user_id != user_id
                || edge.generation_id != generation_id
                || (!edge.workspace_id.is_empty() && edge.workspace_id != p.workspace_id)
                || !p.relation_types.contains(&edge.relation_type.as_str())
                || !allowed.contains(edge.src_node_id.as_str())
                || !allowed.contains(edge.dst_node_id.as_str())
            {
                continue;
            }
            for id in [&edge.src_node_id, &edge.dst_node_id] {
                if let Some(links) = batch.links.get_mut(id)
                    && links.len() < 2
                {
                    let mut link = edge.clone();
                    link.workspace_id = p.workspace_id.to_owned();
                    link.metadata.retain(|k, _| k == "confidence");
                    link.source.clear();
                    links.push(link);
                }
            }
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
        let guard = self.state.read();
        let mut docs: Vec<MemoryDocument> = guard
            .visible_documents()
            .filter(|d| {
                d.user_id == user_id
                    && d.conversation_id == conversation_id
                    && matches_doc_generation(generation_id, d)
                    && (include_segments || d.memory_type != MemoryType::Segment)
            })
            .cloned()
            .collect();
        docs.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(docs)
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
        let requested: HashSet<_> = conversation_ids.iter().copied().collect();
        let mut docs: Vec<_> = self
            .state
            .read()
            .visible_documents()
            .filter(|d| {
                scope.allows(d)
                    && requested.contains(d.conversation_id.as_str())
                    && (include_segments || d.memory_type != MemoryType::Segment)
            })
            .cloned()
            .collect();
        docs.sort_unstable_by(|a, b| {
            a.conversation_id
                .cmp(&b.conversation_id)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(docs)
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
        let requested: HashSet<_> = conversation_ids.iter().copied().collect();
        let mut docs: Vec<_> = self
            .state
            .read()
            .visible_documents()
            .filter(|doc| {
                doc.memory_type == MemoryType::Segment
                    && scope.allows(doc)
                    && matches!(doc.status.as_str(), "active" | "current")
                    && requested.contains(doc.conversation_id.as_str())
            })
            .take(limit.saturating_add(1))
            .cloned()
            .collect();
        if docs.len() > limit {
            return Ok(None);
        }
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
        let requested: HashSet<_> = lineage_group_ids.iter().copied().collect();
        let revisions: Vec<_> = self
            .state
            .read()
            .visible_documents()
            .filter(|d| {
                d.memory_type == MemoryType::Fact
                    && scope.allows(d)
                    && d.metadata
                        .get("lineage_group_id")
                        .and_then(|g| g.as_str())
                        .is_some_and(|id| requested.contains(id))
            })
            .map(FactRevision::from)
            .collect();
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

        let kw_hits = self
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

        let score_by_node: HashMap<String, f64> =
            kw_hits.into_iter().map(|m| (m.node_id, m.score)).collect();

        let norm_cats: Vec<String> = input
            .categories
            .iter()
            .map(|c| normalize_category_filter(c))
            .filter(|c| !c.is_empty())
            .collect();
        let norm_topics = normalize_topics(input.topics.iter());

        let guard = self.state.read();
        let mut results = Vec::new();
        for doc in guard.visible_documents() {
            if doc.user_id != input.user_id
                || !matches_workspace_filter(&input.workspace_id, &input.user_id, &doc.workspace_id)
                || !matches_doc_generation(&input.generation_id, doc)
                || !allowed_types.contains(&doc.memory_type)
            {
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
            if !input.subject_actor_ids.is_empty()
                && !input
                    .subject_actor_ids
                    .iter()
                    .any(|a| doc.subject_actor_ids.contains(a))
            {
                continue;
            }
            if doc.memory_type == MemoryType::Fact
                && input.as_of.is_some()
                && !fact_valid_at(doc, input.as_of, now)
            {
                continue;
            }

            let base = if input.query.trim().is_empty() {
                1.0
            } else if let Some(&s) = score_by_node.get(&doc.node_id) {
                s
            } else {
                continue;
            };

            let decay = time_decay(
                &doc.memory_type,
                Some(activity),
                doc.decay_factor,
                doc.importance,
                now,
            );
            let penalty = stale_penalty(doc, now);
            let effective = base * doc.importance * decay * penalty;
            if effective < input.min_score {
                continue;
            }
            let mut out_doc = doc.clone();
            out_doc.score = base;
            out_doc.effective_score = effective;
            results.push(out_doc);
        }

        results.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        let total = results.len();
        results.truncate(top_n);
        Ok(SearchResult {
            memories: results,
            total,
            ..Default::default()
        })
    }

    async fn search_keyword_matches(
        &self,
        input: LexicalSearchInput,
    ) -> DomainResult<Vec<KeywordMatch>> {
        let guard = self.state.read();
        Ok(guard.search_index.search(&input))
    }

    async fn search_facts_at(&self, input: SearchInput) -> DomainResult<Vec<MemoryDocument>> {
        let now = Utc::now();
        let guard = self.state.read();
        let mut results = Vec::new();

        if let Some(known_at) = input.known_at {
            for ((uid, _node_id), versions) in &guard.fact_history {
                if uid != &input.user_id {
                    continue;
                }
                let snapshot = versions.iter().rev().find(|v| {
                    v.recorded_at <= known_at
                        && v.recorded_to.map(|end| known_at < end).unwrap_or(true)
                });
                let Some(entry) = snapshot else {
                    continue;
                };
                let doc = &entry.doc;
                if !guard.sources_current(doc)
                    || !matches_doc_generation(&input.generation_id, doc)
                    || !matches_workspace_filter(
                        &input.workspace_id,
                        &input.user_id,
                        &doc.workspace_id,
                    )
                {
                    continue;
                }
                if fact_valid_at(doc, input.as_of, now) {
                    results.push(doc.clone());
                }
            }
        } else {
            for doc in guard.visible_documents() {
                if doc.user_id != input.user_id
                    || doc.memory_type != MemoryType::Fact
                    || !matches_doc_generation(&input.generation_id, doc)
                    || !matches_workspace_filter(
                        &input.workspace_id,
                        &input.user_id,
                        &doc.workspace_id,
                    )
                {
                    continue;
                }
                if fact_valid_at(doc, input.as_of, now) {
                    results.push(doc.clone());
                }
            }
        }

        if !input.query.trim().is_empty() {
            let terms = extract_query_terms(&input.query);
            results.retain(|d| {
                let lowered = d.content.to_lowercase();
                terms.iter().any(|t| lowered.contains(t.as_str()))
            });
        }

        results.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let top_n = if input.top_n == 0 { 20 } else { input.top_n };
        results.truncate(top_n);
        Ok(results)
    }

    async fn list_fact_lineage(
        &self,
        user_id: &str,
        generation_id: &str,
        fact_id: &str,
    ) -> DomainResult<FactLineage> {
        let guard = self.state.read();
        let target = guard
            .visible_documents()
            .find(|d| {
                d.user_id == user_id
                    && d.memory_type == MemoryType::Fact
                    && d.id == fact_id
                    && matches_doc_generation(generation_id, d)
            })
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("fact {fact_id} not found")))?;

        let group_id = metadata_string(&target.metadata, "lineage_group_id");
        if group_id.is_empty() {
            return Ok(lineage_for(&target, [&target]));
        }
        let siblings = guard.visible_documents().filter(|d| {
            d.user_id == user_id
                && d.memory_type == MemoryType::Fact
                && matches_doc_generation(generation_id, d)
                && metadata_string(&d.metadata, "lineage_group_id") == group_id
        });
        Ok(lineage_for(&target, siblings))
    }

    async fn match_entity_names(
        &self,
        user_id: &str,
        generation_id: &str,
        scope: &str,
        names: &[String],
    ) -> DomainResult<Vec<EntityNameMatch>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let normalized_names: HashSet<String> = names
            .iter()
            .map(|n| EntityAlias::normalize(n))
            .filter(|n| !n.is_empty())
            .collect();
        if normalized_names.is_empty() {
            return Ok(Vec::new());
        }

        let guard = self.state.read();
        let mut out: HashMap<String, EntityNameMatch> = HashMap::new();

        // Direct entity matches on canonical_name or title.
        for doc in guard.visible_documents() {
            if doc.user_id != user_id
                || doc.memory_type != MemoryType::Entity
                || !matches_doc_generation(generation_id, doc)
            {
                continue;
            }
            let canonical = {
                let c = metadata_string(&doc.metadata, "canonical_name");
                if !c.is_empty() {
                    c
                } else {
                    metadata_string(&doc.metadata, "title")
                }
            };
            let norm = EntityAlias::normalize(&canonical);
            if normalized_names.contains(&norm) {
                out.insert(
                    doc.node_id.clone(),
                    EntityNameMatch {
                        node_id: doc.node_id.clone(),
                        entity_id: doc.id.clone(),
                        canonical_name: canonical.clone(),
                        matched_name: canonical,
                        score: 1.0,
                    },
                );
            }
        }

        // Confirmed alias matches.
        for alias in guard.entity_aliases.values() {
            if alias.user_id != user_id
                || alias.status != "confirmed"
                || (!generation_id.is_empty() && alias.generation_id != generation_id)
                || (!scope.is_empty() && !alias.scope.is_empty() && alias.scope != scope)
            {
                continue;
            }
            let norm_alias = EntityAlias::normalize(&alias.alias);
            if normalized_names.contains(&norm_alias) {
                out.entry(alias.target_node_id.clone()).or_insert_with(|| {
                    let entity_id = guard
                        .visible_documents()
                        .find(|d| d.user_id == user_id && d.node_id == alias.target_node_id)
                        .map(|d| d.id.clone())
                        .unwrap_or_else(|| alias.target_node_id.clone());
                    EntityNameMatch {
                        node_id: alias.target_node_id.clone(),
                        entity_id,
                        canonical_name: alias.alias.clone(),
                        matched_name: alias.alias.clone(),
                        score: 0.95,
                    }
                });
            }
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
        let guard = self.state.read();
        let mut out: Vec<EntityAlias> = guard
            .entity_aliases
            .values()
            .filter(|a| {
                a.user_id == user_id
                    && (generation_id.is_empty() || a.generation_id == generation_id)
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.alias.cmp(&b.alias).then_with(|| a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn put_entity_alias(&self, mut alias: EntityAlias) -> DomainResult<EntityAlias> {
        alias.validate()?;
        let now = Utc::now();
        if alias.id.trim().is_empty() {
            alias.id = Uuid::new_v4().to_string();
        }
        alias.alias = EntityAlias::normalize(&alias.alias);
        if alias.created_at.timestamp() == 0 {
            alias.created_at = now;
        }
        alias.updated_at = now;

        let mut guard = self.state.write();
        if alias.status == "confirmed" {
            let conflict = guard.entity_aliases.values().any(|existing| {
                existing.id != alias.id
                    && existing.user_id == alias.user_id
                    && existing.generation_id == alias.generation_id
                    && existing.scope == alias.scope
                    && existing.status == "confirmed"
                    && (existing.alias == alias.alias
                        || (!alias.source_node_id.is_empty()
                            && existing.source_node_id == alias.source_node_id))
            });
            if conflict {
                return Err(DomainError::Conflict(
                    "confirmed entity alias conflict".into(),
                ));
            }
        }
        guard.entity_aliases.insert(alias.id.clone(), alias.clone());
        Ok(alias)
    }

    async fn replace_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
        mut keywords: Vec<MemoryKeywordRecord>,
    ) -> DomainResult<()> {
        let now = Utc::now();
        for kw in &mut keywords {
            if kw.id.is_empty() {
                kw.id = Uuid::new_v4().to_string();
            }
            kw.user_id = user_id.to_string();
            kw.summary_id = summary_id.to_string();
            if kw.created_at.timestamp() == 0 {
                kw.created_at = now;
            }
            kw.updated_at = now;
        }
        let mut guard = self.state.write();
        let extra_kws: Vec<String> = keywords.iter().map(|k| k.keyword.clone()).collect();
        guard
            .keywords
            .insert((user_id.to_string(), summary_id.to_string()), keywords);
        let matching_docs: Vec<MemoryDocument> = guard
            .visible_documents()
            .filter(|d| d.user_id == user_id && d.id == summary_id)
            .cloned()
            .collect();
        for doc in matching_docs {
            guard.search_index.upsert_document(&doc, &extra_kws);
        }
        Ok(())
    }

    async fn list_keywords(
        &self,
        user_id: &str,
        summary_id: &str,
    ) -> DomainResult<Vec<MemoryKeywordRecord>> {
        let guard = self.state.read();
        Ok(guard
            .keywords
            .get(&(user_id.to_string(), summary_id.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn get_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<Option<KeyMemory>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        Ok(guard
            .key_memories
            .get(&(user_id.to_string(), ws, key.to_string()))
            .cloned())
    }

    async fn get_key_memory_by_id(
        &self,
        user_id: &str,
        id: &str,
    ) -> DomainResult<Option<KeyMemory>> {
        let guard = self.state.read();
        Ok(guard
            .key_memories
            .values()
            .find(|km| km.user_id == user_id && km.id == id)
            .cloned())
    }

    async fn count_key_memories(&self, user_id: &str, workspace_id: &str) -> DomainResult<usize> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        Ok(guard
            .key_memories
            .values()
            .filter(|km| km.user_id == user_id && km.workspace_id == ws)
            .count())
    }

    async fn list_key_memories(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<KeyMemory>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<KeyMemory> = guard
            .key_memories
            .values()
            .filter(|km| km.user_id == user_id && km.workspace_id == ws)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.key.cmp(&b.key))
        });
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn search_key_memories(&self, query: KeyMemoryQuery) -> DomainResult<Vec<KeyMemory>> {
        let ws = resolve_workspace(&query.user_id, &query.workspace_id);
        let needle = query.query.trim().to_lowercase();
        let guard = self.state.read();
        let mut out: Vec<KeyMemory> = guard
            .key_memories
            .values()
            .filter(|km| {
                km.user_id == query.user_id
                    && km.workspace_id == ws
                    && (query.category.is_empty() || km.category == query.category)
                    && (needle.is_empty()
                        || km.key.to_lowercase().contains(&needle)
                        || km.value.to_lowercase().contains(&needle))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.key.cmp(&b.key))
        });
        if query.limit > 0 && out.len() > query.limit {
            out.truncate(query.limit);
        }
        Ok(out)
    }

    async fn upsert_key_memory(&self, mut km: KeyMemory) -> DomainResult<()> {
        if km.user_id.trim().is_empty() || km.key.trim().is_empty() {
            return Err(DomainError::Validation(
                "key memory requires user_id and key".into(),
            ));
        }
        let now = Utc::now();
        km.workspace_id = resolve_workspace(&km.user_id, &km.workspace_id);
        if km.id.trim().is_empty() {
            km.id = Uuid::new_v4().to_string();
        }
        if km.node_id.trim().is_empty() {
            km.node_id = format!("node:key_memory:{}", km.id);
        }
        if km.review_status.trim().is_empty() {
            km.review_status = "pending".into();
        }
        if km.created_at.timestamp() == 0 {
            km.created_at = now;
        }
        km.updated_at = now;
        let activity = derive_activity_at(km.activity_at, Some(km.updated_at), Some(km.created_at));
        km.activity_at = Some(activity);
        km.time_tier = classify_time_tier(Some(activity), now);

        let mut guard = self.state.write();
        guard.search_index.upsert_key_memory(&km);
        guard.key_memories.insert(
            (km.user_id.clone(), km.workspace_id.clone(), km.key.clone()),
            km,
        );
        Ok(())
    }

    async fn delete_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        let mut guard = self.state.write();
        if let Some(removed) =
            guard
                .key_memories
                .remove(&(user_id.to_string(), ws, key.to_string()))
        {
            let node_id = if removed.node_id.is_empty() {
                format!("node:key_memory:{}", removed.id)
            } else {
                removed.node_id
            };
            guard.search_index.remove_node(user_id, &node_id);
        }
        Ok(())
    }

    async fn link_documents(&self, mut relation: MemoryRelation) -> DomainResult<()> {
        if relation.user_id.trim().is_empty()
            || relation.src_node_id.trim().is_empty()
            || relation.dst_node_id.trim().is_empty()
            || relation.relation_type.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "relation requires user_id, src_node_id, dst_node_id, and relation_type".into(),
            ));
        }
        if relation.src_node_id == relation.dst_node_id {
            return Err(DomainError::Validation(
                "relation cannot link a node to itself".into(),
            ));
        }
        if !(0.0..=1.0).contains(&relation.weight) {
            return Err(DomainError::Validation(
                "relation weight must be within [0, 1]".into(),
            ));
        }
        if relation.id.trim().is_empty() {
            relation.id = format!(
                "{}:{}:{}:{}",
                relation.user_id,
                relation.src_node_id,
                relation.dst_node_id,
                relation.relation_type
            );
        }
        if relation.created_at.timestamp() == 0 {
            relation.created_at = Utc::now();
        }
        let mut guard = self.state.write();
        let dedup_key = format!(
            "{}\x1f{}\x1f{}\x1f{}",
            relation.user_id, relation.src_node_id, relation.dst_node_id, relation.relation_type
        );
        guard.relations.insert(dedup_key, relation);
        Ok(())
    }

    async fn delete_relations_by_target(
        &self,
        user_id: &str,
        target_node_id: &str,
        relation_type: &str,
    ) -> DomainResult<()> {
        let mut guard = self.state.write();
        guard.relations.retain(|_, r| {
            !(r.user_id == user_id
                && r.dst_node_id == target_node_id
                && (relation_type.is_empty() || r.relation_type == relation_type))
        });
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
        let workspace = resolve_workspace(&q.user_id, &q.workspace_id);
        let allowed_types = relation_types_for_mode(&q.mode);

        // Both endpoints must be readable before an edge can consume a traversal slot.
        // This query has no private partition grant.
        let candidate_edges: Vec<MemoryRelation> = {
            let guard = self.state.read();
            let nodes = guard.public_nodes(&q.user_id, &workspace, &q.generation_id);
            guard
                .relations
                .values()
                .filter(|r| {
                    r.user_id == q.user_id
                        && (r.workspace_id.is_empty() || r.workspace_id == workspace)
                        && (q.generation_id.is_empty() || r.generation_id == q.generation_id)
                        && r.weight >= q.min_weight
                        && allowed_types.contains(&r.relation_type.as_str())
                        && nodes.contains(r.src_node_id.as_str())
                        && nodes.contains(r.dst_node_id.as_str())
                })
                .cloned()
                .collect()
        };

        let mode = q.mode.clone();
        walk_relations(q, move |frontier| {
            let matched = candidate_edges
                .iter()
                .filter(|edge| {
                    frontier
                        .iter()
                        .any(|id| edge.destination(id, &mode).is_some())
                })
                .cloned()
                .map(|mut edge| {
                    if edge.workspace_id.is_empty() {
                        edge.workspace_id.clone_from(&workspace);
                    }
                    edge
                })
                .collect();
            std::future::ready(Ok(matched))
        })
        .await
    }

    async fn replace_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        mut evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()> {
        let now = Utc::now();
        for ev in &mut evidences {
            if ev.id.is_empty() {
                ev.id = Uuid::new_v4().to_string();
            }
            ev.user_id = user_id.to_string();
            ev.node_id = node_id.to_string();
            if ev.created_at.timestamp() == 0 {
                ev.created_at = now;
            }
        }
        let mut guard = self.state.write();
        guard
            .evidences
            .insert((user_id.to_string(), node_id.to_string()), evidences);
        Ok(())
    }

    async fn merge_evidences(
        &self,
        user_id: &str,
        node_id: &str,
        evidences: Vec<MemoryEvidence>,
    ) -> DomainResult<()> {
        let now = Utc::now();
        let mut guard = self.state.write();
        let slot = guard
            .evidences
            .entry((user_id.to_string(), node_id.to_string()))
            .or_default();
        for mut ev in evidences {
            if ev.id.is_empty() {
                ev.id = Uuid::new_v4().to_string();
            }
            ev.user_id = user_id.to_string();
            ev.node_id = node_id.to_string();
            if ev.created_at.timestamp() == 0 {
                ev.created_at = now;
            }
            if !slot.iter().any(|existing| existing.id == ev.id) {
                slot.push(ev);
            }
        }
        Ok(())
    }

    async fn list_evidences(
        &self,
        user_id: &str,
        node_id: &str,
    ) -> DomainResult<Vec<MemoryEvidence>> {
        let guard = self.state.read();
        let mut list = guard
            .evidences
            .get(&(user_id.to_string(), node_id.to_string()))
            .cloned()
            .unwrap_or_default();
        list.sort_by_key(|e| (e.sequence_num, e.start_ms));
        Ok(list)
    }

    async fn list_evidences_by_node_ids(
        &self,
        user_id: &str,
        node_ids: &[String],
    ) -> DomainResult<Vec<MemoryEvidence>> {
        let guard = self.state.read();
        let mut out = Vec::new();
        for node_id in node_ids {
            if let Some(items) = guard.evidences.get(&(user_id.to_string(), node_id.clone())) {
                out.extend(items.iter().cloned());
            }
        }
        out.sort_by(|a, b| {
            a.node_id
                .cmp(&b.node_id)
                .then_with(|| a.sequence_num.cmp(&b.sequence_num))
                .then_with(|| a.start_ms.cmp(&b.start_ms))
        });
        Ok(out)
    }
}

// ============================================================================
// ConversationRepository
// ============================================================================

#[async_trait]
impl ConversationRepository for InMemoryStore {
    async fn persist_exchange(&self, mut conversation: ConversationRecord) -> DomainResult<()> {
        if conversation.user_id.trim().is_empty() || conversation.conversation_id.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "conversation requires user_id and conversation_id".into(),
            ));
        }
        let now = Utc::now();
        conversation.workspace_id =
            resolve_workspace(&conversation.user_id, &conversation.workspace_id);
        if conversation.finalize_status.is_empty() {
            conversation.finalize_status = "active".into();
        }
        if conversation.summary_status.is_empty() {
            conversation.summary_status = "pending".into();
        }
        if conversation.analysis_status.is_empty() {
            conversation.analysis_status = "pending".into();
        }
        if conversation.created_at.timestamp() == 0 {
            conversation.created_at = now;
        }
        conversation.updated_at = now;

        let mut guard = self.state.write();
        let key = (
            conversation.user_id.clone(),
            conversation.conversation_id.clone(),
        );
        if let Some(existing) = guard.conversations.get(&key) {
            if guard.observed.contains_key(&conversation.conversation_id)
                || existing.workspace_id != conversation.workspace_id
                || existing.agent_id != conversation.agent_id
                || existing.finalize_status != "active"
                || conversation
                    .expected_revision
                    .is_some_and(|r| existing.revision != r)
            {
                return Err(DomainError::AccessConflict);
            }
            conversation.revision = existing.revision + 1;
            conversation.created_at = existing.created_at;
        } else {
            if let Some(expected) = conversation.expected_revision
                && expected != 0
            {
                return Err(DomainError::AccessConflict);
            }
            conversation.revision = 1;
        }
        conversation.expected_revision = None;

        if !conversation.segments.is_empty() {
            guard.segments.insert(
                (
                    conversation.user_id.clone(),
                    conversation.conversation_id.clone(),
                    String::new(),
                ),
                conversation.segments.clone(),
            );
        }
        if let Some(usage) = TokenUsageRecord::for_exchange(&conversation) {
            guard.token_usages.push(usage);
        }
        guard.conversations.insert(key, conversation);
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
        let guard = self.state.read();
        let mut record = guard
            .conversations
            .get(&(user_id.to_string(), conversation_id.to_string()))
            .filter(|c| c.finalize_status != "invalidated")
            .cloned()
            .ok_or(DomainError::ConversationNotFound)?;
        if let Some(segs) = guard.segments.get(&(
            user_id.to_string(),
            conversation_id.to_string(),
            generation_id.to_string(),
        )) {
            record.segments = segs.clone();
        }
        Ok(record)
    }

    async fn list_conversations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<ConversationListItem>> {
        let guard = self.state.read();
        let mut items: Vec<ConversationListItem> = guard
            .conversations
            .values()
            .filter(|c| {
                c.user_id == user_id
                    && c.finalize_status != "invalidated"
                    && matches_workspace_filter(workspace_id, user_id, &c.workspace_id)
            })
            .map(|c| ConversationListItem {
                conversation_id: c.conversation_id.clone(),
                user_id: c.user_id.clone(),
                provider: c.provider.clone(),
                protocol: c.request_format.clone(),
                mode: c.mode.clone(),
                finalize_status: c.finalize_status.clone(),
                summary_status: c.summary_status.clone(),
                analysis_status: c.analysis_status.clone(),
                message_count: c.messages.len() as i32,
                total_tokens: c.usage.total_tokens,
                updated_at: c.updated_at,
                metadata: c.metadata.clone(),
            })
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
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
        let guard = self.state.read();
        let mut ids: Vec<_> = guard
            .conversations
            .values()
            .filter(|c| {
                c.user_id == user_id
                    && c.workspace_id == workspace_id
                    && c.conversation_id.as_str() > after
                    && !matches!(c.finalize_status.as_str(), "active" | "invalidated")
            })
            .map(|c| c.conversation_id.clone())
            .collect();
        ids.sort_unstable();
        ids.truncate(limit.min(1000));
        Ok(ids)
    }

    async fn list_timed_out_conversations(
        &self,
        before: DateTime<Utc>,
        limit: usize,
    ) -> DomainResult<Vec<ConversationFinalizeInput>> {
        let guard = self.state.read();
        let observed = crate::observed_idle_before();
        let mut items: Vec<_> = guard
            .conversations
            .values()
            .filter_map(|c| {
                let cutoff = if guard.observed.contains_key(&c.conversation_id) {
                    observed
                } else {
                    before
                };
                (c.finalize_status == "active" && c.updated_at <= cutoff).then_some((c, cutoff))
            })
            .collect();
        items.sort_by_key(|(c, _)| c.updated_at);
        if limit > 0 {
            items.truncate(limit);
        }
        Ok(items
            .into_iter()
            .map(|(c, cutoff)| ConversationFinalizeInput {
                user_id: c.user_id.clone(),
                workspace_id: c.workspace_id.clone(),
                conversation_id: c.conversation_id.clone(),
                idle_before: Some(cutoff),
                ..Default::default()
            })
            .collect())
    }

    async fn replace_segments(
        &self,
        user_id: &str,
        conversation_id: &str,
        generation_id: &str,
        mut segments: Vec<ConversationSegment>,
    ) -> DomainResult<()> {
        let now = Utc::now();
        for seg in &mut segments {
            seg.user_id = user_id.to_string();
            seg.conversation_id = conversation_id.to_string();
            seg.generation_id = generation_id.to_string();
            if seg.created_at.timestamp() == 0 {
                seg.created_at = now;
            }
            seg.updated_at = now;
        }
        segments.sort_by_key(|s| s.segment_index);
        let mut guard = self.state.write();
        guard.segments.insert(
            (
                user_id.to_string(),
                conversation_id.to_string(),
                generation_id.to_string(),
            ),
            segments.clone(),
        );
        if let Some(conv) = guard
            .conversations
            .get_mut(&(user_id.to_string(), conversation_id.to_string()))
        {
            conv.segments = segments;
        }
        Ok(())
    }

    async fn finalize_conversation(&self, input: ConversationFinalizeInput) -> DomainResult<()> {
        let mut guard = self.state.write();
        let conv = guard
            .conversations
            .get_mut(&(input.user_id.clone(), input.conversation_id.clone()))
            .ok_or(DomainError::ConversationNotFound)?;
        if conv.workspace_id != input.workspace_id {
            return Err(DomainError::ConversationNotFound);
        }
        let status = if input.finalize_status.trim().is_empty() {
            "ended".to_string()
        } else {
            input.finalize_status
        };
        conv.finalize_status = status;
        conv.updated_at = Utc::now();
        Ok(())
    }

    async fn request_finalization(
        &self,
        input: ConversationFinalizeInput,
        mut event: OutboxEvent,
    ) -> DomainResult<bool> {
        let now = Utc::now();
        let mut guard = self.state.write();
        let conv = guard
            .conversations
            .get_mut(&(input.user_id.clone(), input.conversation_id.clone()))
            .ok_or(DomainError::ConversationNotFound)?;
        if conv.workspace_id != input.workspace_id {
            return Err(DomainError::ConversationNotFound);
        }
        if input.expected_revision.is_some_and(|r| r != conv.revision) {
            return Err(DomainError::AccessConflict);
        }
        if conv.finalize_status != "active"
            || input
                .idle_before
                .is_some_and(|cutoff| conv.updated_at > cutoff)
        {
            return Ok(false);
        }
        conv.finalize_status = if input.finalize_status.trim().is_empty() {
            "ended".into()
        } else {
            input.finalize_status
        };
        conv.updated_at = now;

        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.status.is_empty() {
            event.status = "pending".into();
        }
        if event.created_at.timestamp() == 0 {
            event.created_at = now;
        }
        if event.available_at.timestamp() == 0 {
            event.available_at = now;
        }
        guard.outbox_events.insert(event.id.clone(), event);
        Ok(true)
    }

    async fn update_conversation_state(&self, input: ConversationStateUpdate) -> DomainResult<()> {
        let mut guard = self.state.write();
        let conv = guard
            .conversations
            .get_mut(&(input.user_id, input.conversation_id))
            .ok_or(DomainError::ConversationNotFound)?;
        if conv.workspace_id != input.workspace_id {
            return Err(DomainError::ConversationNotFound);
        }
        if conv.finalize_status == "invalidated" {
            return Err(DomainError::AccessConflict);
        }
        if let Some(fs) = input.finalize_status {
            conv.finalize_status = fs;
        }
        if let Some(ss) = input.summary_status {
            conv.summary_status = ss;
        }
        if let Some(as_) = input.analysis_status {
            conv.analysis_status = as_;
        }
        conv.updated_at = Utc::now();
        Ok(())
    }

    async fn record_token_usage(&self, mut usage: TokenUsageRecord) -> DomainResult<()> {
        let now = Utc::now();
        if usage.id.is_empty() {
            usage.id = Uuid::new_v4().to_string();
        }
        usage.workspace_id = resolve_workspace(&usage.user_id, &usage.workspace_id);
        if usage.created_at.timestamp() == 0 {
            usage.created_at = now;
        }
        usage.updated_at = now;
        self.state.write().token_usages.push(usage);
        Ok(())
    }

    async fn get_token_usage_stats(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<TokenUsageStats> {
        let guard = self.state.read();
        let mut stats = TokenUsageStats::default();
        for u in &guard.token_usages {
            if u.user_id == user_id
                && matches_workspace_filter(workspace_id, user_id, &u.workspace_id)
            {
                stats.input_tokens += i64::from(u.input_tokens);
                stats.output_tokens += i64::from(u.output_tokens);
                stats.total_tokens += i64::from(u.total_tokens);
                stats.cached_input_tokens += i64::from(u.cached_input_tokens);
                stats.cache_creation_tokens += i64::from(u.cache_creation_tokens);
            }
        }
        Ok(stats)
    }

    async fn list_token_usages(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<TokenUsageRecord>> {
        let guard = self.state.read();
        let mut items: Vec<TokenUsageRecord> = guard
            .token_usages
            .iter()
            .filter(|u| {
                u.user_id == user_id
                    && matches_workspace_filter(workspace_id, user_id, &u.workspace_id)
            })
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }
}

// ============================================================================
// APIKeyRepository, UserRepository, SettingsRepository, AuditRepository, OutboxRepository
// ============================================================================

#[async_trait]
impl APIKeyRepository for InMemoryStore {
    async fn create_api_key(&self, mut record: APIKeyRecord) -> DomainResult<APIKeyRecord> {
        let now = Utc::now();
        if record.id.is_empty() {
            record.id = Uuid::new_v4().to_string();
        }
        if record.default_workspace_id.is_empty() {
            record.default_workspace_id = personal_workspace_id(&record.user_id);
        }
        if record.created_at.timestamp() == 0 {
            record.created_at = now;
        }
        record.updated_at = now;
        self.state
            .write()
            .api_keys
            .insert(record.id.clone(), record.clone());
        Ok(record)
    }

    async fn get_api_key_by_id(&self, id: &str) -> DomainResult<Option<APIKeyRecord>> {
        Ok(self.state.read().api_keys.get(id).cloned())
    }

    async fn find_api_key_by_hash(
        &self,
        prefix: &str,
        hash: &str,
    ) -> DomainResult<Option<APIKeyRecord>> {
        let guard = self.state.read();
        Ok(guard
            .api_keys
            .values()
            .find(|k| {
                k.prefix == prefix
                    && k.hash == hash
                    && k.revoked_at.is_none()
                    && k.deleted_at.is_none()
            })
            .cloned())
    }

    async fn list_api_keys(&self, user_id: &str) -> DomainResult<Vec<APIKeyRecord>> {
        let guard = self.state.read();
        let mut items: Vec<APIKeyRecord> = guard
            .api_keys
            .values()
            .filter(|k| k.user_id == user_id && k.deleted_at.is_none())
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(items)
    }

    async fn touch_api_key(&self, id: &str, used_at: DateTime<Utc>) -> DomainResult<()> {
        if let Some(k) = self.state.write().api_keys.get_mut(id) {
            k.last_used_at = Some(used_at);
            k.updated_at = used_at;
        }
        Ok(())
    }

    async fn revoke_api_key(
        &self,
        user_id: &str,
        id: &str,
        revoked_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let mut guard = self.state.write();
        let key = guard
            .api_keys
            .get_mut(id)
            .filter(|k| k.user_id == user_id)
            .ok_or_else(|| DomainError::NotFound(format!("api key {id} not found")))?;
        key.revoked_at = Some(revoked_at);
        key.updated_at = revoked_at;
        Ok(())
    }

    async fn delete_api_key(
        &self,
        user_id: &str,
        id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let mut guard = self.state.write();
        let key = guard
            .api_keys
            .get_mut(id)
            .filter(|k| k.user_id == user_id)
            .ok_or_else(|| DomainError::NotFound(format!("api key {id} not found")))?;
        key.deleted_at = Some(deleted_at);
        key.updated_at = deleted_at;
        Ok(())
    }
}

#[async_trait]
impl UserRepository for InMemoryStore {
    async fn upsert_user(&self, mut user: UserRecord, is_admin: bool) -> DomainResult<UserRecord> {
        if user.id.trim().is_empty() {
            return Err(DomainError::Validation("user id is required".into()));
        }
        let now = Utc::now();
        let mut guard = self.state.write();
        if let Some(existing) = guard.users.get(&user.id) {
            user.created_at = existing.record.created_at;
        } else if user.created_at.timestamp() == 0 {
            user.created_at = now;
        }
        user.updated_at = now;
        guard.users.insert(
            user.id.clone(),
            StoredUser {
                record: user.clone(),
                _is_admin: is_admin,
            },
        );
        Ok(user)
    }

    async fn get_user(&self, user_id: &str) -> DomainResult<Option<UserRecord>> {
        Ok(self
            .state
            .read()
            .users
            .get(user_id)
            .map(|u| u.record.clone()))
    }

    async fn list_users(&self, limit: usize) -> DomainResult<Vec<UserRecord>> {
        let guard = self.state.read();
        let mut items: Vec<UserRecord> = guard.users.values().map(|u| u.record.clone()).collect();
        items.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }

    async fn delete_user(&self, user_id: &str) -> DomainResult<()> {
        self.state.write().users.remove(user_id);
        Ok(())
    }
}

#[async_trait]
impl SettingsRepository for InMemoryStore {
    async fn get_user_setting(&self, user_id: &str) -> DomainResult<Option<UserSetting>> {
        Ok(self.state.read().user_settings.get(user_id).cloned())
    }

    async fn upsert_user_setting(&self, mut setting: UserSetting) -> DomainResult<UserSetting> {
        if setting.user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        setting.updated_at = Utc::now();
        self.state
            .write()
            .user_settings
            .insert(setting.user_id.clone(), setting.clone());
        Ok(setting)
    }
}

#[async_trait]
impl AuditRepository for InMemoryStore {
    async fn append_audit_event(&self, mut event: AuditEvent) -> DomainResult<()> {
        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.created_at.timestamp() == 0 {
            event.created_at = Utc::now();
        }
        self.state.write().audit_events.push(event);
        Ok(())
    }

    async fn list_audit_events(
        &self,
        actor_id: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<AuditEvent>> {
        let guard = self.state.read();
        let mut items: Vec<AuditEvent> = guard
            .audit_events
            .iter()
            .filter(|e| actor_id.map(|a| e.actor_id == a).unwrap_or(true))
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }
}

#[async_trait]
impl OutboxRepository for InMemoryStore {
    async fn enqueue(&self, mut event: OutboxEvent) -> DomainResult<()> {
        let now = Utc::now();
        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.status.is_empty() {
            event.status = "pending".into();
        }
        if event.created_at.timestamp() == 0 {
            event.created_at = now;
        }
        if event.available_at.timestamp() == 0 {
            event.available_at = now;
        }
        self.state
            .write()
            .outbox_events
            .insert(event.id.clone(), event);
        Ok(())
    }

    async fn pending(&self, now: DateTime<Utc>, limit: usize) -> DomainResult<Vec<OutboxEvent>> {
        let guard = self.state.read();
        let mut items: Vec<OutboxEvent> = guard
            .outbox_events
            .values()
            .filter(|e| e.status == "pending" && e.processed_at.is_none() && e.available_at <= now)
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            a.available_at
                .cmp(&b.available_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }

    async fn mark_processed(&self, id: &str, processed_at: DateTime<Utc>) -> DomainResult<()> {
        let mut guard = self.state.write();
        let ev = guard
            .outbox_events
            .get_mut(id)
            .ok_or_else(|| DomainError::NotFound(format!("outbox event {id} not found")))?;
        ev.status = "processed".into();
        ev.processed_at = Some(processed_at);
        Ok(())
    }

    async fn mark_failed(&self, id: &str, next_available_at: DateTime<Utc>) -> DomainResult<()> {
        let mut guard = self.state.write();
        let ev = guard
            .outbox_events
            .get_mut(id)
            .ok_or_else(|| DomainError::NotFound(format!("outbox event {id} not found")))?;
        ev.retry_count += 1;
        ev.available_at = next_available_at;
        Ok(())
    }
}

// ============================================================================
// SystemConfigRepository & ProviderConfigRepository
// ============================================================================

#[async_trait]
impl SystemConfigRepository for InMemoryStore {
    async fn get_system_setting(&self, id: &str) -> DomainResult<Option<SystemSettingRecord>> {
        let key = if id.trim().is_empty() { "default" } else { id };
        Ok(self.state.read().system_settings.get(key).cloned())
    }

    async fn upsert_system_setting(
        &self,
        mut setting: SystemSettingRecord,
    ) -> DomainResult<SystemSettingRecord> {
        if setting.id.trim().is_empty() {
            setting.id = "default".into();
        }
        setting.updated_at = Utc::now();
        self.state
            .write()
            .system_settings
            .insert(setting.id.clone(), setting.clone());
        Ok(setting)
    }
}

#[async_trait]
impl ProviderConfigRepository for InMemoryStore {
    async fn get_provider_credential(
        &self,
        scope: &str,
        provider: &str,
    ) -> DomainResult<Option<ProviderCredentialRecord>> {
        Ok(self
            .state
            .read()
            .provider_credentials
            .get(&(scope.to_string(), provider.to_string()))
            .cloned())
    }

    async fn list_provider_credentials(
        &self,
        scope: Option<&str>,
    ) -> DomainResult<Vec<ProviderCredentialRecord>> {
        let guard = self.state.read();
        let mut out: Vec<ProviderCredentialRecord> = guard
            .provider_credentials
            .values()
            .filter(|c| scope.map(|s| c.scope == s).unwrap_or(true))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.scope
                .cmp(&b.scope)
                .then_with(|| a.provider.cmp(&b.provider))
        });
        Ok(out)
    }

    async fn upsert_provider_credential(
        &self,
        mut record: ProviderCredentialRecord,
    ) -> DomainResult<ProviderCredentialRecord> {
        let now = Utc::now();
        if record.created_at.timestamp() == 0 {
            record.created_at = now;
        }
        record.updated_at = now;
        self.state.write().provider_credentials.insert(
            (record.scope.clone(), record.provider.clone()),
            record.clone(),
        );
        Ok(record)
    }

    async fn delete_provider_credential(&self, scope: &str, provider: &str) -> DomainResult<()> {
        self.state
            .write()
            .provider_credentials
            .remove(&(scope.to_string(), provider.to_string()));
        Ok(())
    }
}

// ============================================================================
// IdentityRepository
// ============================================================================

#[async_trait]
impl IdentityRepository for InMemoryStore {
    async fn ensure_personal_workspace(
        &self,
        user_id: &str,
        user_name: &str,
    ) -> DomainResult<Workspace> {
        if user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        let ws_id = personal_workspace_id(user_id);
        let now = Utc::now();
        let mut guard = self.state.write();
        if let Some(ws) = guard.workspaces.get(&ws_id) {
            return Ok(ws.clone());
        }
        let ws = Workspace {
            id: ws_id.clone(),
            user_id: user_id.to_string(),
            name: if user_name.trim().is_empty() {
                "Personal".into()
            } else {
                format!("{user_name} Personal")
            },
            kind: "personal".into(),
            status: "active".into(),
            policy_version: 1,
            capabilities: personal_capabilities(),
            created_at: now,
            updated_at: now,
        };
        guard.workspaces.insert(ws_id, ws.clone());
        Ok(ws)
    }

    async fn create_workspace(&self, mut workspace: Workspace) -> DomainResult<Workspace> {
        if workspace.user_id.trim().is_empty() || workspace.name.trim().is_empty() {
            return Err(DomainError::Validation(
                "workspace requires user_id and name".into(),
            ));
        }
        let now = Utc::now();
        if workspace.id.trim().is_empty() {
            workspace.id = Uuid::new_v4().to_string();
        }
        if workspace.kind.is_empty() {
            workspace.kind = "project".into();
        }
        if workspace.status.is_empty() {
            workspace.status = "active".into();
        }
        workspace.policy_version = workspace.policy_version.max(1);
        if workspace.created_at.timestamp() == 0 {
            workspace.created_at = now;
        }
        workspace.updated_at = now;

        let mut guard = self.state.write();
        if guard.workspaces.contains_key(&workspace.id) {
            return Err(DomainError::AccessConflict);
        }
        guard
            .workspaces
            .insert(workspace.id.clone(), workspace.clone());
        Ok(workspace)
    }

    async fn get_workspace(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Option<Workspace>> {
        let guard = self.state.read();
        Ok(guard
            .workspaces
            .get(workspace_id)
            .filter(|w| w.user_id == user_id)
            .cloned())
    }

    async fn list_workspaces(&self, query: WorkspaceQuery) -> DomainResult<WorkspacePage> {
        let limit = if query.limit <= 0 {
            50
        } else {
            query.limit as usize
        };
        let needle = query.query.trim().to_lowercase();
        let guard = self.state.read();
        let mut items: Vec<Workspace> = guard
            .workspaces
            .values()
            .filter(|w| {
                w.user_id == query.user_id
                    && (query.after.is_empty() || w.id > query.after)
                    && (needle.is_empty() || w.name.to_lowercase().contains(&needle))
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|w| w.id.clone()).unwrap_or_default()
        } else {
            String::new()
        };
        Ok(WorkspacePage {
            items,
            next_cursor,
            workspace_mode: "multi".into(),
        })
    }

    async fn update_workspace(
        &self,
        mut workspace: Workspace,
        expected_policy_version: i64,
    ) -> DomainResult<Workspace> {
        let mut guard = self.state.write();
        let existing = guard
            .workspaces
            .get_mut(&workspace.id)
            .filter(|w| w.user_id == workspace.user_id)
            .ok_or(DomainError::AccessNotFound)?;
        if expected_policy_version > 0 && existing.policy_version != expected_policy_version {
            return Err(DomainError::AccessConflict);
        }
        workspace.policy_version = existing.policy_version + 1;
        workspace.created_at = existing.created_at;
        workspace.updated_at = Utc::now();
        *existing = workspace.clone();
        Ok(workspace)
    }

    async fn upsert_actor(&self, mut actor: ActorRecord) -> DomainResult<ActorRecord> {
        let now = Utc::now();
        if actor.id.is_empty() {
            actor.id = Uuid::new_v4().to_string();
        }
        if actor.status.is_empty() {
            actor.status = "active".into();
        }
        actor.revision = actor.revision.max(1);
        if actor.created_at.timestamp() == 0 {
            actor.created_at = now;
        }
        actor.updated_at = now;
        self.state
            .write()
            .actors
            .insert((actor.user_id.clone(), actor.id.clone()), actor.clone());
        Ok(actor)
    }

    async fn list_workspace_actors(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<WorkspaceActor>> {
        let guard = self.state.read();
        let mut out: Vec<WorkspaceActor> = guard
            .actors
            .values()
            .filter(|a| {
                a.user_id == user_id
                    && a.status == "active"
                    && guard
                        .external_members
                        .get(&(a.user_id.clone(), a.id.clone()))
                        .is_none_or(|m| m.contains(workspace_id))
            })
            .map(|a| WorkspaceActor {
                actor_id: a.id.clone(),
                display_name: a.display_name.clone(),
                kind: a.kind.clone(),
                revision: a.revision,
            })
            .collect();
        out.sort_by(|a, b| a.actor_id.cmp(&b.actor_id));
        Ok(out)
    }

    async fn create_agent(
        &self,
        mut agent: Agent,
        capabilities: Vec<String>,
    ) -> DomainResult<AgentDetail> {
        let now = Utc::now();
        if agent.id.is_empty() {
            agent.id = Uuid::new_v4().to_string();
        }
        if agent.actor_id.is_empty() {
            agent.actor_id = access_id("actor", &format!("{}:{}", agent.user_id, agent.id));
        }
        if agent.default_workspace_id.is_empty() {
            agent.default_workspace_id = personal_workspace_id(&agent.user_id);
        }
        if agent.status.is_empty() {
            agent.status = "active".into();
        }
        agent.revision = agent.revision.max(1);
        if agent.created_at.timestamp() == 0 {
            agent.created_at = now;
        }
        agent.updated_at = now;

        let mut guard = self.state.write();
        let workspace = guard
            .workspaces
            .get(&agent.default_workspace_id)
            .filter(|w| w.user_id == agent.user_id)
            .cloned()
            .ok_or(DomainError::AccessNotFound)?;

        guard.actors.insert(
            (agent.user_id.clone(), agent.actor_id.clone()),
            ActorRecord {
                id: agent.actor_id.clone(),
                user_id: agent.user_id.clone(),
                kind: "agent".into(),
                display_name: agent.name.clone(),
                status: "active".into(),
                revision: 1,
                created_at: now,
                updated_at: now,
            },
        );
        guard
            .agents
            .insert((agent.user_id.clone(), agent.id.clone()), agent.clone());
        let grant = WorkspaceGrant {
            user_id: agent.user_id.clone(),
            workspace_id: workspace.id.clone(),
            agent_id: agent.id.clone(),
            capabilities: capabilities.clone(),
            revision: 1,
        };
        guard.workspace_grants.insert(
            (
                grant.user_id.clone(),
                grant.workspace_id.clone(),
                grant.agent_id.clone(),
            ),
            grant.clone(),
        );
        let effective: Vec<String> = capabilities
            .into_iter()
            .filter(|c| workspace.capabilities.is_empty() || workspace.capabilities.contains(c))
            .collect();
        Ok(AgentDetail {
            agent,
            grant,
            workspace,
            effective_capabilities: effective,
        })
    }

    async fn get_agent(&self, user_id: &str, agent_id: &str) -> DomainResult<Option<AgentDetail>> {
        let guard = self.state.read();
        let Some(agent) = guard
            .agents
            .get(&(user_id.to_string(), agent_id.to_string()))
            .cloned()
        else {
            return Ok(None);
        };
        let workspace = guard
            .workspaces
            .get(&agent.default_workspace_id)
            .cloned()
            .unwrap_or_default();
        let grant = guard
            .workspace_grants
            .get(&(
                user_id.to_string(),
                agent.default_workspace_id.clone(),
                agent.id.clone(),
            ))
            .cloned()
            .unwrap_or_default();
        let effective = grant
            .capabilities
            .iter()
            .filter(|c| workspace.capabilities.is_empty() || workspace.capabilities.contains(c))
            .cloned()
            .collect();
        Ok(Some(AgentDetail {
            agent,
            grant,
            workspace,
            effective_capabilities: effective,
        }))
    }

    async fn list_agents(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> DomainResult<Vec<AgentDetail>> {
        let guard = self.state.read();
        let mut out = Vec::new();
        for agent in guard.agents.values().filter(|a| a.user_id == user_id) {
            if let Some(ws_id) = workspace_id
                && agent.default_workspace_id != ws_id
            {
                continue;
            }
            let workspace = guard
                .workspaces
                .get(&agent.default_workspace_id)
                .cloned()
                .unwrap_or_default();
            let grant = guard
                .workspace_grants
                .get(&(
                    user_id.to_string(),
                    agent.default_workspace_id.clone(),
                    agent.id.clone(),
                ))
                .cloned()
                .unwrap_or_default();
            let effective = grant
                .capabilities
                .iter()
                .filter(|c| workspace.capabilities.is_empty() || workspace.capabilities.contains(c))
                .cloned()
                .collect();
            out.push(AgentDetail {
                agent: agent.clone(),
                grant,
                workspace,
                effective_capabilities: effective,
            });
        }
        out.sort_by(|a, b| a.agent.id.cmp(&b.agent.id));
        Ok(out)
    }

    async fn upsert_workspace_grant(
        &self,
        mut grant: WorkspaceGrant,
    ) -> DomainResult<WorkspaceGrant> {
        let mut guard = self.state.write();
        let key = (
            grant.user_id.clone(),
            grant.workspace_id.clone(),
            grant.agent_id.clone(),
        );
        let next_rev = guard
            .workspace_grants
            .get(&key)
            .map(|g| g.revision + 1)
            .unwrap_or(1);
        grant.revision = next_rev;
        guard.workspace_grants.insert(key, grant.clone());
        Ok(grant)
    }

    async fn get_workspace_grant(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
    ) -> DomainResult<Option<WorkspaceGrant>> {
        Ok(self
            .state
            .read()
            .workspace_grants
            .get(&(
                user_id.to_string(),
                workspace_id.to_string(),
                agent_id.to_string(),
            ))
            .cloned())
    }

    async fn create_integration(&self, mut integration: Integration) -> DomainResult<Integration> {
        if integration.id.is_empty() {
            integration.id = Uuid::new_v4().to_string();
        }
        integration.revision = integration.revision.max(1);
        self.state
            .write()
            .integrations
            .insert(integration.id.clone(), integration.clone());
        Ok(integration)
    }

    async fn list_integrations(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Integration>> {
        let guard = self.state.read();
        let mut out: Vec<Integration> = guard
            .integrations
            .values()
            .filter(|i| i.user_id == user_id && i.workspace_id == workspace_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    async fn create_partition(&self, mut partition: Partition) -> DomainResult<Partition> {
        if partition.audience_actor_ids.len() > 64 {
            return Err(DomainError::Validation(
                "partition audience_actor_ids exceeds limit of 64".into(),
            ));
        }
        if partition.id.is_empty() {
            partition.id = Uuid::new_v4().to_string();
        }
        partition.revision = partition.revision.max(1);
        self.state
            .write()
            .partitions
            .insert(partition.id.clone(), partition.clone());
        Ok(partition)
    }

    async fn get_partition(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
    ) -> DomainResult<Option<Partition>> {
        Ok(self
            .state
            .read()
            .partitions
            .get(partition_id)
            .filter(|p| p.user_id == user_id && p.workspace_id == workspace_id)
            .cloned())
    }

    async fn list_partitions(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Partition>> {
        let guard = self.state.read();
        let mut out: Vec<Partition> = guard
            .partitions
            .values()
            .filter(|p| p.user_id == user_id && p.workspace_id == workspace_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    async fn update_partition_audience(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        expected_revision: i64,
        audience_actor_ids: Vec<String>,
    ) -> DomainResult<Partition> {
        if audience_actor_ids.len() > 64 {
            return Err(DomainError::Validation(
                "partition audience_actor_ids exceeds limit of 64".into(),
            ));
        }
        let mut guard = self.state.write();
        let part = guard
            .partitions
            .get_mut(partition_id)
            .filter(|p| p.user_id == user_id && p.workspace_id == workspace_id)
            .ok_or(DomainError::AccessNotFound)?;
        if expected_revision > 0 && part.revision != expected_revision {
            return Err(DomainError::AccessConflict);
        }
        part.audience_actor_ids = audience_actor_ids;
        part.revision += 1;
        Ok(part.clone())
    }
}

// ============================================================================
// IngestionRepository
// ============================================================================

#[async_trait]
impl IngestionRepository for InMemoryStore {
    async fn record_step(&self, step: crate::IngestionStep<'_>) -> DomainResult<()> {
        self.state.write().observed_step(step)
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

        let mut guard = self.state.write();
        guard.authorize_observer(
            observer,
            &workspace_id,
            &batch.integration_id,
            &batch.external_space_id,
            &batch.partition_id,
            &batch.events,
        )?;
        if !idempotency_key.trim().is_empty() {
            let idem_key = (
                user_id.to_string(),
                workspace_id.clone(),
                stream_id.clone(),
                idempotency_key.trim().to_string(),
            );
            if let Some(existing_id) = guard.receipt_by_idem.get(&idem_key).cloned()
                && let Some(entry) = guard.receipts.get(&existing_id)
            {
                if entry.payload_hash != payload_hash {
                    return Err(DomainError::Conflict(
                        "idempotency key reused with different payload".into(),
                    ));
                }
                return Ok(guard.current_receipt(&entry.receipt));
            }
        }

        // Stage only this batch. Conflicts must leave no partial sources or sequence gaps.
        let mut stream = guard
            .streams
            .get(&stream_id)
            .cloned()
            .unwrap_or_else(|| StreamState {
                stream_id: stream_id.clone(),
                integration_id: batch.integration_id.clone(),
                user_id: user_id.to_string(),
                workspace_id: workspace_id.clone(),
                partition_id: batch.partition_id.clone(),
                accepted_sequence: 0,
                indexed_sequence: 0,
                current_conversation_id: String::new(),
                generation_id: String::new(),
            });
        let existing_ids = batch
            .events
            .iter()
            .map(|e| {
                ingestion::source_id(
                    user_id,
                    &workspace_id,
                    &batch.integration_id,
                    &e.source_message_id,
                )
            })
            .collect();
        let mut plan = guard.load_windows(&stream, &existing_ids)?;
        let namespace = ingestion::namespace(user_id, &batch.integration_id);
        let mut actors = HashMap::new();
        let mut acceptances = Vec::with_capacity(batch.events.len());
        let mut events = HashMap::new();
        let mut sources = HashMap::new();
        for ev in &batch.events {
            let event_key = (
                user_id.to_string(),
                workspace_id.clone(),
                batch.integration_id.clone(),
                ev.event_id.clone(),
            );
            let hash = ingestion::payload_hash(ev)?;
            if let Some(previous) = events
                .get(&event_key)
                .or_else(|| guard.events.get(&event_key))
            {
                acceptances.push(previous.replay(&stream_id, &hash)?);
                continue;
            }
            let source_id = ingestion::source_id(
                user_id,
                &workspace_id,
                &batch.integration_id,
                &ev.source_message_id,
            );
            let key = (user_id.to_string(), workspace_id.clone(), source_id.clone());
            let update = match sources.get(&key).or_else(|| guard.sources.get(&key)) {
                Some(prev) => should_update_source(
                    &prev.stream_id,
                    &stream_id,
                    prev.record.is_none(),
                    prev.revision,
                    ev.source_revision,
                )?,
                None => true,
            };
            let mut conversation_id = String::new();
            if update {
                let actor =
                    guard.observe_actor(user_id, &namespace, ev.speaker.as_ref(), &mut actors)?;
                let mut parts = ev.parts.clone();
                for part in parts.iter_mut().filter(|p| p.part_type == "mention") {
                    if let Some(who) = &part.author {
                        let id =
                            guard.observe_actor(user_id, &namespace, Some(who), &mut actors)?;
                        ingestion::set_mention(part, id)?;
                    } else {
                        let key = (user_id.to_owned(), part.actor_id.clone());
                        if !actors.contains_key(&key)
                            && (guard.external_namespaces.get(&key) != Some(&namespace)
                                || !guard
                                    .external_members
                                    .get(&key)
                                    .is_some_and(|ws| ws.contains(&workspace_id))
                                || !guard.actors.get(&key).is_some_and(|a| a.status == "active"))
                        {
                            return Err(DomainError::AccessDenied);
                        }
                    }
                }
                let entry = (ev.event_type != "message.deleted")
                    .then(|| ingestion::windows::Entry::decode(ev, &source_id, &actor))
                    .transpose()?;
                conversation_id = plan.observe(observer, &source_id, entry)?;
                let occurred_at = DateTime::parse_from_rfc3339(ev.occurred_at.trim())
                    .map_err(|_| DomainError::Validation("invalid event timestamp".into()))?
                    .with_timezone(&Utc);
                let record = (ev.event_type != "message.deleted").then(|| SourceRecord {
                    id: source_id.clone(),
                    workspace_id: workspace_id.clone(),
                    partition_id: batch.partition_id.clone(),
                    integration_id: batch.integration_id.clone(),
                    revision: ev.source_revision,
                    speaker_actor_id: actor,
                    parts,
                    reply_to: ev.reply_to.clone(),
                    occurred_at,
                });
                sources.insert(
                    key,
                    SourceProjection {
                        stream_id: stream_id.clone(),
                        revision: ev.source_revision,
                        record,
                    },
                );
            }
            stream.accepted_sequence += 1;
            let acceptance = EventAcceptance {
                conversation_id,
                event_id: ev.event_id.clone(),
                message_id: source_id,
                status: "accepted".into(),
                sequence: stream.accepted_sequence,
            };
            events.insert(
                event_key,
                StoredEvent {
                    stream_id: stream_id.clone(),
                    hash,
                    acceptance: acceptance.clone(),
                },
            );
            acceptances.push(acceptance);
        }
        let accepted_seq = stream.accepted_sequence;
        let indexed_seq = stream.indexed_sequence;
        let gen_id = stream.generation_id.clone();
        let targets = guard.processing.entry(stream_id.clone()).or_default();
        for item in &acceptances {
            if item.status == "accepted" {
                targets.insert(
                    item.sequence,
                    (item.message_id.clone(), item.conversation_id.clone()),
                );
            }
        }
        guard.apply_windows(&mut stream, plan);
        for (key, actor) in actors {
            guard
                .external_namespaces
                .insert(key.clone(), namespace.clone());
            guard
                .external_members
                .entry(key.clone())
                .or_default()
                .insert(workspace_id.clone());
            guard.actors.entry(key).or_insert(actor);
        }
        guard.streams.insert(stream_id.clone(), stream);
        let changed: HashSet<_> = sources
            .keys()
            .filter(|key| guard.sources.contains_key(*key))
            .map(|key| key.2.as_str())
            .collect();
        guard.invalidate_sources(user_id, &workspace_id, &batch.partition_id, &changed);
        guard.sources.extend(sources);
        guard.events.extend(events);

        let receipt = IngestionReceipt {
            id: Uuid::new_v4().to_string(),
            workspace_id: workspace_id.clone(),
            stream_id: stream_id.clone(),
            partition_id: batch.partition_id,
            generation_id: gen_id,
            accepted_sequence: accepted_seq,
            indexed_sequence: indexed_seq,
            status: "accepted".into(),
            stage: "ingested".into(),
            failure_code: String::new(),
            retry_count: 0,
            next_retry_at: None,
            dead_letter: false,
            events: acceptances,
        };
        guard.receipts.insert(
            receipt.id.clone(),
            ReceiptEntry {
                user_id: user_id.to_string(),
                payload_hash,
                receipt: receipt.clone(),
            },
        );
        if !idempotency_key.trim().is_empty() {
            guard.receipt_by_idem.insert(
                (
                    user_id.to_string(),
                    workspace_id,
                    stream_id,
                    idempotency_key.trim().to_string(),
                ),
                receipt.id.clone(),
            );
        }
        guard.advance_prefix(&receipt.stream_id);
        Ok(guard.current_receipt(&receipt))
    }

    async fn get_receipt(
        &self,
        access: &memstation_domain::AccessContext,
        receipt_id: &str,
    ) -> DomainResult<Option<IngestionReceipt>> {
        let guard = self.state.read();
        Ok(guard
            .receipts
            .get(receipt_id)
            .filter(|e| guard.can_read_receipt(access, e))
            .map(|e| guard.current_receipt(&e.receipt)))
    }

    async fn list_receipts(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<IngestionReceipt>> {
        let guard = self.state.read();
        let mut items: Vec<IngestionReceipt> = guard
            .receipts
            .values()
            .filter(|e| guard.can_read_receipt(access, e))
            .map(|e| guard.current_receipt(&e.receipt))
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.accepted_sequence));
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        Ok(items)
    }

    async fn open_or_get_window(
        &self,
        observer: crate::Observer<'_>,
        input: WindowInput,
    ) -> DomainResult<ConversationWindow> {
        let user_id = observer.user_id;
        let workspace_id = input.workspace_id.clone();
        let stream_id = ingestion::stream_id(
            user_id,
            &workspace_id,
            &input.integration_id,
            &input.external_space_id,
            &input.thread_id,
            &input.partition_id,
        );
        let mut guard = self.state.write();
        guard.authorize_observer(
            observer,
            &workspace_id,
            &input.integration_id,
            &input.external_space_id,
            &input.partition_id,
            &[],
        )?;
        let mut stream = guard
            .streams
            .get(&stream_id)
            .cloned()
            .unwrap_or_else(|| StreamState {
                stream_id: stream_id.clone(),
                integration_id: input.integration_id.clone(),
                user_id: user_id.to_string(),
                workspace_id: workspace_id.clone(),
                partition_id: input.partition_id.clone(),
                accepted_sequence: 0,
                indexed_sequence: 0,
                current_conversation_id: String::new(),
                generation_id: String::new(),
            });
        let mut plan = guard.load_windows(&stream, &HashSet::new())?;
        let view = plan.open(observer).view(&workspace_id, &stream_id);
        guard.apply_windows(&mut stream, plan);
        guard.streams.insert(stream_id, stream);
        Ok(view)
    }

    async fn observed_window(
        &self,
        observer: crate::Observer<'_>,
        workspace_id: &str,
        window_id: &str,
    ) -> DomainResult<ConversationWindow> {
        let state = self.state.read();
        let conv = state
            .conversations
            .get(&(observer.user_id.to_owned(), window_id.into()))
            .filter(|c| c.workspace_id == workspace_id)
            .ok_or(DomainError::AccessNotFound)?;
        let stream = state
            .observed
            .get(window_id)
            .and_then(|w| state.streams.get(&w.stream_id))
            .ok_or(DomainError::AccessNotFound)?;
        state
            .integrations
            .get(&stream.integration_id)
            .filter(|i| {
                i.user_id == observer.user_id
                    && i.workspace_id == workspace_id
                    && i.agent_id == observer.agent_id
                    && !i.allowed_event_types.is_empty()
            })
            .ok_or(DomainError::AccessNotFound)?;
        Ok(ConversationWindow {
            id: window_id.into(),
            workspace_id: workspace_id.into(),
            stream_id: stream.stream_id.clone(),
            partition_id: stream.partition_id.clone(),
            revision: conv.revision,
            status: conv.finalize_status.clone(),
        })
    }

    async fn get_source_record(
        &self,
        access: &memstation_domain::AccessContext,
        source_id: &str,
    ) -> DomainResult<Option<SourceRecord>> {
        let ws = access.workspace_id.clone();
        let user_id = &access.user_id;
        Ok(self
            .state
            .read()
            .sources
            .get(&(user_id.to_string(), ws, source_id.to_string()))
            .and_then(|s| s.record.as_ref())
            .filter(|s| s.partition_id == access.partition_id)
            .cloned())
    }

    async fn list_source_records(
        &self,
        access: &memstation_domain::AccessContext,
        limit: usize,
    ) -> DomainResult<Vec<SourceRecord>> {
        let ws = access.workspace_id.clone();
        let user_id = &access.user_id;
        let guard = self.state.read();
        let mut out: Vec<SourceRecord> = guard
            .sources
            .iter()
            .filter(|((u, w, _), _)| u == user_id && w == &ws)
            .filter_map(|(_, s)| s.record.as_ref())
            .filter(|s| s.partition_id == access.partition_id)
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.occurred_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn list_stream_watermarks(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<StreamWatermark>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<StreamWatermark> = guard
            .streams
            .values()
            .filter(|s| s.user_id == user_id && s.workspace_id == ws)
            .map(|s| StreamWatermark {
                stream_id: s.stream_id.clone(),
                partition_id: s.partition_id.clone(),
                generation_id: s.generation_id.clone(),
                accepted: s.accepted_sequence,
                indexed: s.indexed_sequence,
            })
            .collect();
        out.sort_by(|a, b| a.stream_id.cmp(&b.stream_id));
        Ok(out)
    }

    async fn upsert_memory_job(&self, mut job: MemoryJob) -> DomainResult<MemoryJob> {
        if job.id.is_empty() {
            job.id = Uuid::new_v4().to_string();
        }
        if job.queue.is_empty() {
            job.queue = "default".into();
        }
        self.state
            .write()
            .memory_jobs
            .insert(job.id.clone(), job.clone());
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
        let guard = self.state.read();
        let mut out: Vec<MemoryJob> = guard
            .memory_jobs
            .values()
            .filter(|j| {
                j.user_id == user_id
                    && j.workspace_id == ws
                    && status.map(|s| j.status == s).unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }
}

// ============================================================================
// LifecycleRepository
// ============================================================================

#[async_trait]
impl LifecycleRepository for InMemoryStore {
    async fn create_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
        origin: &str,
        input: CandidateInput,
    ) -> DomainResult<MemoryCandidate> {
        let now = Utc::now();
        let ws = resolve_workspace(user_id, workspace_id);
        let candidate = MemoryCandidate {
            id: Uuid::new_v4().to_string(),
            workspace_id: ws,
            partition_id: input.partition_id,
            agent_id: agent_id.to_string(),
            kind: input.kind,
            content: input.content,
            subject_actor_ids: input.subject_actor_ids,
            source_refs: input.source_refs,
            origin: origin.to_string(),
            status: "pending".into(),
            revision: 1,
            target_node_id: input.target_node_id,
            target_revision: input.target_revision,
            result_node_id: String::new(),
            created_at: now,
            updated_at: now,
        };
        self.state.write().candidates.insert(
            (user_id.to_string(), candidate.id.clone()),
            candidate.clone(),
        );
        Ok(candidate)
    }

    async fn get_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
    ) -> DomainResult<Option<MemoryCandidate>> {
        Ok(self
            .state
            .read()
            .candidates
            .get(&(user_id.to_string(), candidate_id.to_string()))
            .filter(|c| workspace_id.is_empty() || c.workspace_id == workspace_id)
            .cloned())
    }

    async fn list_candidates(
        &self,
        user_id: &str,
        workspace_id: &str,
        status: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<MemoryCandidate>> {
        let guard = self.state.read();
        let mut out: Vec<MemoryCandidate> = guard
            .candidates
            .iter()
            .filter_map(|((owner, _), c)| (owner == user_id).then_some(c))
            .filter(|c| {
                (workspace_id.is_empty() || c.workspace_id == workspace_id)
                    && status.map(|s| c.status == s).unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn decide_candidate(
        &self,
        user_id: &str,
        workspace_id: &str,
        candidate_id: &str,
        expected_revision: i64,
        approve: bool,
    ) -> DomainResult<MemoryCandidate> {
        let mut guard = self.state.write();
        let key = (user_id.to_string(), candidate_id.to_string());
        let ws = resolve_workspace(user_id, workspace_id);
        let mut candidate = guard
            .candidates
            .get(&key)
            .filter(|c| c.workspace_id == ws)
            .cloned()
            .ok_or(DomainError::AccessNotFound)?;
        if candidate.status != "pending" || candidate.revision != expected_revision {
            return Err(DomainError::AccessConflict);
        }
        if approve {
            let doc = candidate.approved_document(user_id, Uuid::new_v4().to_string(), Utc::now());
            candidate.result_node_id = doc.node_id.clone();
            guard.store_document(doc)?;
        }
        candidate.status = if approve { "approved" } else { "rejected" }.into();
        candidate.revision += 1;
        candidate.updated_at = Utc::now();
        guard.candidates.insert(key, candidate.clone());
        Ok(candidate)
    }

    async fn create_operation(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        _agent_id: &str,
        kind: &str,
        _selector: ForgetSelector,
    ) -> DomainResult<MemoryOperation> {
        let now = Utc::now();
        let op = MemoryOperation {
            id: Uuid::new_v4().to_string(),
            workspace_id: resolve_workspace(user_id, workspace_id),
            partition_id: partition_id.to_string(),
            kind: kind.to_string(),
            status: "pending".into(),
            revision: 1,
            read_blocked: false,
            online_cleaned: false,
            journal_persisted: false,
            backup_status: "retained_until_expiry".into(),
            failure_code: String::new(),
            result: None,
            expires_at: None,
            created_at: now,
            updated_at: now,
        };
        self.state
            .write()
            .operations
            .insert(op.id.clone(), op.clone());
        Ok(op)
    }

    async fn get_operation(
        &self,
        _user_id: &str,
        workspace_id: &str,
        operation_id: &str,
    ) -> DomainResult<Option<MemoryOperation>> {
        Ok(self
            .state
            .read()
            .operations
            .get(operation_id)
            .filter(|o| workspace_id.is_empty() || o.workspace_id == workspace_id)
            .cloned())
    }

    async fn list_operations(
        &self,
        _user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryOperation>> {
        let guard = self.state.read();
        let mut out: Vec<MemoryOperation> = guard
            .operations
            .values()
            .filter(|o| workspace_id.is_empty() || o.workspace_id == workspace_id)
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn update_operation(
        &self,
        _user_id: &str,
        mut op: MemoryOperation,
    ) -> DomainResult<MemoryOperation> {
        let mut guard = self.state.write();
        let existing = guard
            .operations
            .get_mut(&op.id)
            .ok_or_else(|| DomainError::NotFound(format!("operation {} not found", op.id)))?;
        op.revision = existing.revision + 1;
        op.created_at = existing.created_at;
        op.updated_at = Utc::now();
        *existing = op.clone();
        Ok(op)
    }

    async fn create_publication(
        &self,
        _user_id: &str,
        source_workspace_id: &str,
        target_node_id: &str,
        input: PublicationInput,
    ) -> DomainResult<MemoryPublication> {
        let pub_rec = MemoryPublication {
            id: Uuid::new_v4().to_string(),
            source_workspace_id: source_workspace_id.to_string(),
            source_node_id: input.source_node_id,
            source_revision: input.source_revision,
            target_workspace_id: input.target_workspace_id,
            target_partition_id: input.target_partition_id,
            target_node_id: target_node_id.to_string(),
            status: "active".into(),
            revision: 1,
            operation_id: String::new(),
        };
        self.state
            .write()
            .publications
            .insert(pub_rec.id.clone(), pub_rec.clone());
        Ok(pub_rec)
    }

    async fn get_publication(
        &self,
        _user_id: &str,
        publication_id: &str,
    ) -> DomainResult<Option<MemoryPublication>> {
        Ok(self.state.read().publications.get(publication_id).cloned())
    }

    async fn list_publications(
        &self,
        _user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryPublication>> {
        let guard = self.state.read();
        let mut out: Vec<MemoryPublication> = guard
            .publications
            .values()
            .filter(|p| {
                workspace_id.is_empty()
                    || p.source_workspace_id == workspace_id
                    || p.target_workspace_id == workspace_id
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn retract_publication(
        &self,
        _user_id: &str,
        publication_id: &str,
        operation_id: &str,
    ) -> DomainResult<MemoryPublication> {
        let mut guard = self.state.write();
        let p = guard.publications.get_mut(publication_id).ok_or_else(|| {
            DomainError::NotFound(format!("publication {publication_id} not found"))
        })?;
        p.status = "retracted".into();
        p.operation_id = operation_id.to_string();
        p.revision += 1;
        Ok(p.clone())
    }

    async fn put_tombstone(&self, mut tombstone: MemoryTombstone) -> DomainResult<()> {
        let now = Utc::now();
        if tombstone.id.is_empty() {
            tombstone.id = Uuid::new_v4().to_string();
        }
        tombstone.workspace_id = resolve_workspace(&tombstone.user_id, &tombstone.workspace_id);
        if tombstone.created_at.timestamp() == 0 {
            tombstone.created_at = now;
        }
        tombstone.updated_at = now;
        let key = (
            tombstone.user_id.clone(),
            tombstone.workspace_id.clone(),
            tombstone.partition_id.clone(),
            tombstone.target_type.clone(),
            tombstone.target_id.clone(),
        );
        let mut guard = self.state.write();
        if tombstone.target_type == "source" {
            let source = (
                tombstone.user_id.clone(),
                tombstone.workspace_id.clone(),
                tombstone.target_id.clone(),
            );
            if let Some(original) = guard.sources.get(&source)
                && original
                    .record
                    .as_ref()
                    .is_some_and(|r| r.partition_id == tombstone.partition_id)
                && let Some(mut stream) = guard.streams.get(&original.stream_id).cloned()
            {
                let mut plan =
                    guard.load_windows(&stream, &HashSet::from([tombstone.target_id.clone()]))?;
                plan.retract(&tombstone.user_id, &tombstone.target_id)?;
                let id = stream.stream_id.clone();
                guard.apply_windows(&mut stream, plan);
                guard.streams.insert(id.clone(), stream);
                guard.advance_prefix(&id);
            }
            if let Some(projection) = guard.sources.get_mut(&source)
                && projection
                    .record
                    .as_ref()
                    .is_some_and(|r| r.partition_id == tombstone.partition_id)
            {
                projection.record = None;
            }
            guard.invalidate_sources(
                &tombstone.user_id,
                &tombstone.workspace_id,
                &tombstone.partition_id,
                &HashSet::from([tombstone.target_id.as_str()]),
            );
        }
        guard.tombstones.insert(key, tombstone);
        Ok(())
    }

    async fn list_tombstones(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<MemoryTombstone>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<MemoryTombstone> = guard
            .tombstones
            .values()
            .filter(|t| t.user_id == user_id && t.workspace_id == ws)
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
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

// ============================================================================
// MemoryGenerationRepository
// ============================================================================

#[async_trait]
impl MemoryGenerationRepository for InMemoryStore {
    async fn ensure_active_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        default_embedding_model: &str,
    ) -> DomainResult<MemoryGeneration> {
        if user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        let ws = resolve_workspace(user_id, workspace_id);
        let mut guard = self.state.write();
        if let Some(active) = guard
            .generations
            .values()
            .find(|g| g.user_id == user_id && g.workspace_id == ws && g.is_active)
        {
            return Ok(active.clone());
        }
        let now = Utc::now();
        let gen_rec = MemoryGeneration {
            generation_id: MemoryGeneration::initial_id(&ws),
            user_id: user_id.to_string(),
            workspace_id: ws,
            status: "activated".into(),
            scope: "current".into(),
            conversation_id: String::new(),
            is_active: true,
            structure_version: 1,
            embedding_version: 1,
            embedding_model: default_embedding_model.trim().to_string(),
            activate_on_success: true,
            source_count: 0,
            processed_count: 0,
            embedding_count: 0,
            failure_count: 0,
            last_error: String::new(),
            metadata: HashMap::new(),
            created_at: now,
            updated_at: now,
            activated_at: Some(now),
        };
        guard
            .generations
            .insert(gen_rec.generation_id.clone(), gen_rec.clone());
        Ok(gen_rec)
    }

    async fn create_generation(
        &self,
        mut generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration> {
        let now = Utc::now();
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
        generation.structure_version = generation.structure_version.max(1);
        generation.embedding_version = generation.embedding_version.max(1);
        if generation.created_at.timestamp() == 0 {
            generation.created_at = now;
        }
        generation.updated_at = now;

        let mut guard = self.state.write();
        if generation.is_active {
            for existing in guard.generations.values_mut() {
                if existing.user_id == generation.user_id
                    && existing.workspace_id == generation.workspace_id
                {
                    existing.is_active = false;
                }
            }
            generation.activated_at = Some(now);
        }
        guard
            .generations
            .insert(generation.generation_id.clone(), generation.clone());
        Ok(generation)
    }

    async fn get_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Option<MemoryGeneration>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .generations
            .get(generation_id)
            .filter(|g| g.user_id == user_id && g.workspace_id == ws)
            .cloned())
    }

    async fn list_generations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<MemoryGeneration>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<MemoryGeneration> = guard
            .generations
            .values()
            .filter(|g| g.user_id == user_id && g.workspace_id == ws)
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn activate_generation(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<MemoryGeneration> {
        let ws = resolve_workspace(user_id, workspace_id);
        let now = Utc::now();
        let mut guard = self.state.write();
        if !guard
            .generations
            .get(generation_id)
            .is_some_and(|g| g.user_id == user_id && g.workspace_id == ws)
        {
            return Err(DomainError::NotFound(format!(
                "generation {generation_id} not found"
            )));
        }
        let target = &guard.generations[generation_id];
        if target.is_active {
            return Ok(target.clone());
        }
        if !target.can_activate() {
            return Err(DomainError::Conflict(
                "generation is incomplete or has failed sources".into(),
            ));
        }
        guard.activate_observed(user_id, &ws, generation_id)?;
        for existing in guard.generations.values_mut() {
            if existing.user_id == user_id && existing.workspace_id == ws {
                existing.is_active = existing.generation_id == generation_id;
                if existing.is_active {
                    existing.status = "activated".into();
                    existing.activated_at = Some(now);
                    existing.updated_at = now;
                }
            }
        }
        Ok(guard.generations.get(generation_id).unwrap().clone())
    }

    async fn update_generation(
        &self,
        mut generation: MemoryGeneration,
    ) -> DomainResult<MemoryGeneration> {
        let mut guard = self.state.write();
        let existing = guard
            .generations
            .get_mut(&generation.generation_id)
            .filter(|g| g.user_id == generation.user_id)
            .ok_or_else(|| {
                DomainError::NotFound(format!("generation {} not found", generation.generation_id))
            })?;
        generation.created_at = existing.created_at;
        generation.updated_at = Utc::now();
        *existing = generation.clone();
        Ok(generation)
    }

    async fn put_source_snapshot(
        &self,
        mut snapshot: MemorySourceSnapshot,
    ) -> DomainResult<MemorySourceSnapshot> {
        let now = Utc::now();
        snapshot.workspace_id = resolve_workspace(&snapshot.user_id, &snapshot.workspace_id);
        if snapshot.snapshot_id.is_empty() {
            snapshot.snapshot_id = Uuid::new_v4().to_string();
        }
        if snapshot.created_at.timestamp() == 0 {
            snapshot.created_at = now;
        }
        snapshot.updated_at = now;
        let mut state = self.state.write();
        if let Some(window) = state.observed.get(&snapshot.conversation_id)
            && (window.retired
                || state
                    .conversations
                    .get(&(snapshot.user_id.clone(), snapshot.conversation_id.clone()))
                    .is_none_or(|c| {
                        c.workspace_id != snapshot.workspace_id || c.finalize_status == "active"
                    }))
        {
            return Err(DomainError::MemoryTaskObsolete);
        }
        state
            .snapshots
            .insert(snapshot.snapshot_id.clone(), snapshot.clone());
        Ok(snapshot)
    }

    async fn get_latest_source_snapshot(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Option<MemorySourceSnapshot>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        Ok(guard
            .snapshots
            .values()
            .filter(|s| {
                s.user_id == user_id
                    && s.workspace_id == ws
                    && s.conversation_id == conversation_id
                    && s.content_status != "source_invalidated"
            })
            .max_by_key(|s| s.snapshot_version)
            .cloned())
    }

    async fn put_generation_source(
        &self,
        mut source: MemoryGenerationSource,
    ) -> DomainResult<MemoryGenerationSource> {
        let now = Utc::now();
        source.workspace_id = resolve_workspace(&source.user_id, &source.workspace_id);
        if source.id.is_empty() {
            source.id = Uuid::new_v4().to_string();
        }
        if source.created_at.timestamp() == 0 {
            source.created_at = now;
        }
        source.updated_at = now;
        self.state
            .write()
            .generation_sources
            .insert(source.id.clone(), source.clone());
        Ok(source)
    }

    async fn list_generation_sources(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationSource>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<MemoryGenerationSource> = guard
            .generation_sources
            .values()
            .filter(|s| {
                s.user_id == user_id && s.workspace_id == ws && s.generation_id == generation_id
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| a.created_at);
        Ok(out)
    }

    async fn put_generation_carry(
        &self,
        mut carry: MemoryGenerationCarry,
    ) -> DomainResult<MemoryGenerationCarry> {
        let now = Utc::now();
        carry.workspace_id = resolve_workspace(&carry.user_id, &carry.workspace_id);
        if carry.id.is_empty() {
            carry.id = Uuid::new_v4().to_string();
        }
        if carry.created_at.timestamp() == 0 {
            carry.created_at = now;
        }
        carry.updated_at = now;
        self.state
            .write()
            .generation_carries
            .insert(carry.id.clone(), carry.clone());
        Ok(carry)
    }

    async fn list_generation_carries(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<MemoryGenerationCarry>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<MemoryGenerationCarry> = guard
            .generation_carries
            .values()
            .filter(|c| {
                c.user_id == user_id && c.workspace_id == ws && c.generation_id == generation_id
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| a.created_at);
        Ok(out)
    }
}

// ============================================================================
// AICallRepository
// ============================================================================

#[async_trait]
impl AICallRepository for InMemoryStore {
    async fn start_ai_call(&self, mut call: AICall) -> DomainResult<()> {
        let now = Utc::now();
        if call.id.is_empty() {
            call.id = Uuid::new_v4().to_string();
        }
        call.workspace_id = resolve_workspace(&call.user_id, &call.workspace_id);
        call.status = "started".into();
        if call.created_at.timestamp() == 0 {
            call.created_at = now;
        }
        call.updated_at = now;
        let mut state = self.state.write();
        if state.ai_calls.contains_key(&call.id) {
            return Err(DomainError::AccessConflict);
        }
        state.ai_calls.insert(call.id.clone(), call);
        Ok(())
    }

    async fn finish_ai_call(&self, mut call: AICall) -> DomainResult<()> {
        let mut guard = self.state.write();
        let existing = guard
            .ai_calls
            .get_mut(&call.id)
            .filter(|c| {
                c.user_id == call.user_id
                    && c.workspace_id == resolve_workspace(&call.user_id, &call.workspace_id)
                    && c.partition_id == call.partition_id
            })
            .ok_or_else(|| DomainError::NotFound(format!("ai call {} not found", call.id)))?;

        if existing.status != "started" && existing.status != "unknown" {
            let same = existing.status == call.status
                && existing.input_tokens == call.input_tokens
                && existing.output_tokens == call.output_tokens
                && existing.cached_input_tokens == call.cached_input_tokens
                && existing.cache_creation_tokens == call.cache_creation_tokens
                && existing.broker_usage_id == call.broker_usage_id;
            if !same {
                return Err(DomainError::AccessConflict);
            }
            return Ok(());
        }

        call.created_at = existing.created_at;
        call.updated_at = Utc::now();
        call.workspace_id = existing.workspace_id.clone();
        call.partition_ids.clone_from(&existing.partition_ids);
        *existing = call;
        Ok(())
    }

    async fn get_ai_call(
        &self,
        user_id: &str,
        workspace_id: &str,
        id: &str,
    ) -> DomainResult<Option<AICall>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .ai_calls
            .get(id)
            .filter(|c| c.user_id == user_id && c.workspace_id == ws)
            .cloned())
    }

    async fn list_ai_calls(
        &self,
        user_id: &str,
        query: AIUsageQuery,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<AICall>> {
        let limit = if limit == 0 || limit > 100 { 50 } else { limit };
        let ws = resolve_workspace(user_id, &query.workspace_id);
        let guard = self.state.read();
        let mut out: Vec<AICall> = guard
            .ai_calls
            .values()
            .filter(|c| {
                c.user_id == user_id
                    && c.workspace_id == ws
                    && c.in_partition(&query.partition_id)
                    && (after.is_empty() || c.id.as_str() > after)
                    && query.since.map(|s| c.created_at >= s).unwrap_or(true)
                    && query.until.map(|u| c.created_at < u).unwrap_or(true)
                    && (query.stage.is_empty() || c.stage == query.stage)
                    && (query.strategy.is_empty() || c.strategy == query.strategy)
                    && (query.status.is_empty()
                        || (if c.status == "started" {
                            "unknown"
                        } else {
                            c.status.as_str()
                        }) == query.status)
                    && (query.model.is_empty()
                        || c.model_alias == query.model
                        || c.model_version == query.model)
            })
            .cloned()
            .map(|mut call| {
                if call.status == "started" {
                    call.status = "unknown".into();
                }
                call
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out.truncate(limit);
        Ok(out)
    }

    async fn upsert_embedding_profile(
        &self,
        mut profile: EmbeddingIndexProfile,
    ) -> DomainResult<EmbeddingIndexProfile> {
        let now = Utc::now();
        if profile.dimensions <= 0 {
            return Err(DomainError::Validation(
                "embedding profile dimensions must be > 0".into(),
            ));
        }
        profile.workspace_id = resolve_workspace(&profile.user_id, &profile.workspace_id);
        if profile.id.is_empty() {
            profile.id = Uuid::new_v4().to_string();
        }
        if profile.created_at.timestamp() == 0 {
            profile.created_at = now;
        }
        profile.updated_at = now;
        let key = (
            profile.user_id.clone(),
            profile.workspace_id.clone(),
            profile.generation_id.clone(),
            profile.embedding_version,
        );
        let mut guard = self.state.write();
        if let Some(existing) = guard.embedding_profiles.get(&key) {
            if existing.model_version != profile.model_version
                || existing.dimensions != profile.dimensions
                || existing.fingerprint != profile.fingerprint
            {
                return Err(DomainError::AccessConflict);
            }
            return Ok(existing.clone());
        }
        guard.embedding_profiles.insert(key, profile.clone());
        Ok(profile)
    }

    async fn get_embedding_profile(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
        embedding_version: i32,
    ) -> DomainResult<Option<EmbeddingIndexProfile>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .embedding_profiles
            .get(&(
                user_id.to_string(),
                ws,
                generation_id.to_string(),
                embedding_version,
            ))
            .cloned())
    }
}

// ============================================================================
// MediaRepository
// ============================================================================

#[async_trait]
impl MediaRepository for InMemoryStore {
    async fn put_blob_meta(&self, mut blob: BlobObject) -> DomainResult<()> {
        let now = Utc::now();
        blob.workspace_id = resolve_workspace(&blob.user_id, &blob.workspace_id);
        if blob.created_at.timestamp() == 0 {
            blob.created_at = now;
        }
        blob.updated_at = now;
        let key = (
            blob.user_id.clone(),
            blob.workspace_id.clone(),
            blob.blob_id.clone(),
        );
        self.state.write().blobs.insert(key, blob);
        Ok(())
    }

    async fn get_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<Option<BlobObject>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .blobs
            .get(&(user_id.to_string(), ws, blob_id.to_string()))
            .cloned())
    }

    async fn delete_blob_meta(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        if let Some(blob) =
            self.state
                .write()
                .blobs
                .get_mut(&(user_id.to_string(), ws, blob_id.to_string()))
        {
            blob.deleted_at = Some(deleted_at);
            blob.updated_at = deleted_at;
        }
        Ok(())
    }

    async fn list_blobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<BlobObject>> {
        let ws = resolve_workspace(user_id, workspace_id);
        let guard = self.state.read();
        let mut out: Vec<BlobObject> = guard
            .blobs
            .values()
            .filter(|b| b.user_id == user_id && b.workspace_id == ws && b.deleted_at.is_none())
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    async fn replace_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        mut parts: Vec<MessagePart>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        parts.sort_by_key(|p| (p.sequence_num, p.part_index));
        self.state.write().message_parts.insert(
            (user_id.to_string(), ws, conversation_id.to_string()),
            parts,
        );
        Ok(())
    }

    async fn list_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePart>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .message_parts
            .get(&(user_id.to_string(), ws, conversation_id.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn replace_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        mut artifacts: Vec<MessagePartArtifact>,
    ) -> DomainResult<()> {
        let ws = resolve_workspace(user_id, workspace_id);
        artifacts.sort_by(|a, b| {
            a.part_id
                .cmp(&b.part_id)
                .then_with(|| a.start_ms.cmp(&b.start_ms))
        });
        self.state.write().part_artifacts.insert(
            (user_id.to_string(), ws, conversation_id.to_string()),
            artifacts,
        );
        Ok(())
    }

    async fn list_part_artifacts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePartArtifact>> {
        let ws = resolve_workspace(user_id, workspace_id);
        Ok(self
            .state
            .read()
            .part_artifacts
            .get(&(user_id.to_string(), ws, conversation_id.to_string()))
            .cloned()
            .unwrap_or_default())
    }
}
