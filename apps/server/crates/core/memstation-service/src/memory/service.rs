//! Public `MemoryService` facade providing live-revalidated search with `RecallTrace` watermarks,
//! key memory CRUD with `JsonStore` L1+L2 caching & invalidation, document CRUD,
//! entity alias management, and graph relation linking.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use memstation_cache::JsonStore;
use memstation_domain::{
    DomainError, DomainResult, EntityAlias, KeyMemory, MemoryDocument, MemoryRelation, MemoryType,
    RecallTrace, RelatedMemory, SearchInput, SearchResult, access_id, personal_workspace_id,
};
use memstation_store::{KeyMemoryQuery, MemoryRepository, VectorStore};
use uuid::Uuid;

use crate::memorygen::MemoryGenerationService;
use crate::ports::RecallWatermarkReader;

use super::engine::{DebugSearchResult, MemoryEngine, in_workspace_scope, summary};
use super::scoring::SearchVariant;
use super::visibility::SourceAccess;

const KEY_MEMORY_CACHE_PREFIX: &str = "keymem:";

#[cfg(test)]
mod tests;

/// High-level memory service coordinating [`MemoryEngine`], [`MemoryRepository`],
/// L1+L2 key memory caching, live revalidation, and recall watermarks.
pub struct MemoryService {
    engine: Arc<MemoryEngine>,
    repo: Arc<dyn MemoryRepository>,
    vectors: Option<Arc<dyn VectorStore>>,
    cache: Option<JsonStore>,
    generations: Option<Arc<MemoryGenerationService>>,
    watermarks: Option<Arc<dyn RecallWatermarkReader>>,
}

impl MemoryService {
    pub fn new(engine: Arc<MemoryEngine>, repo: Arc<dyn MemoryRepository>) -> Self {
        Self {
            engine,
            repo,
            vectors: None,
            cache: None,
            generations: None,
            watermarks: None,
        }
    }

    pub fn with_cache(mut self, cache: JsonStore) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn with_vectors(mut self, vectors: Arc<dyn VectorStore>) -> Self {
        self.vectors = Some(vectors);
        self
    }

    pub fn with_generations(mut self, generations: Arc<MemoryGenerationService>) -> Self {
        self.generations = Some(generations);
        self
    }

    pub fn with_watermarks(mut self, watermarks: Arc<dyn RecallWatermarkReader>) -> Self {
        self.watermarks = Some(watermarks);
        self
    }

    pub fn engine(&self) -> &Arc<MemoryEngine> {
        &self.engine
    }

    /// Executes hybrid search, revalidates every returned node live against the repository
    /// (preventing deleted or concurrently mutated nodes from leaking out of caches/rerankers),
    /// and attaches `RecallTrace` with current ingestion stream watermarks.
    pub async fn search(&self, input: SearchInput) -> DomainResult<SearchResult> {
        self.search_scoped(input, SourceAccess::Granted).await
    }

    /// All public data-plane searches must carry the authenticated principal.
    pub async fn search_authorized(
        &self,
        access: &memstation_domain::AccessContext,
        input: SearchInput,
    ) -> DomainResult<SearchResult> {
        let visibility = SourceAccess::for_search(access, &input.user_id, &input.workspace_id)?;
        self.search_scoped(input, visibility).await
    }

    async fn search_scoped(
        &self,
        mut input: SearchInput,
        visibility: SourceAccess,
    ) -> DomainResult<SearchResult> {
        let started = Instant::now();
        if input.subject_actor_ids.len() > 64 || input.query_id.len() > 256 {
            return Err(DomainError::AccessDenied);
        }
        if input.workspace_id.trim().is_empty() && !input.user_id.trim().is_empty() {
            input.workspace_id = personal_workspace_id(&input.user_id);
        }

        let wm_fut = async {
            if let Some(reader) = &self.watermarks {
                reader.watermarks(&input.user_id, &input.workspace_id).await
            } else {
                Ok((Vec::new(), false))
            }
        };

        let (search_res, wm_res) = tokio::join!(
            self.engine
                .search_scoped(input.clone(), SearchVariant::Full, visibility),
            wm_fut
        );
        let mut result = search_res?.result;
        let returned_count = result.memories.len() as i32;
        self.filter_live_search(&input, &mut result).await?;
        visibility.filter(&mut result.memories);
        result.total = result.memories.len();

        let query_id = if !input.query_id.trim().is_empty() {
            input.query_id.clone()
        } else {
            access_id(
                "query",
                &format!(
                    "{}:{}",
                    input.user_id,
                    Utc::now().timestamp_nanos_opt().unwrap_or(0)
                ),
            )
        };

        let mut failure_code = String::new();
        if let Some(ref er) = result.entity_recall
            && matches!(
                er.status.as_str(),
                "unavailable" | "timed_out" | "budget_exceeded"
            )
        {
            failure_code = format!("entity_recall_{}", er.status);
        }

        let (watermarks, watermarks_partial) = match wm_res {
            Ok((wms, partial)) => (wms, partial),
            Err(_) => {
                if failure_code.is_empty() {
                    failure_code = "watermarks_unavailable".into();
                }
                (Vec::new(), true)
            }
        };

        result.recall_trace = Some(RecallTrace {
            watermarks,
            watermarks_partial,
            provider_calls: Vec::new(),
            query_id,
            provider_request_id: String::new(),
            latency_ms: started.elapsed().as_millis() as i64,
            returned_count,
            eligible_count: result.memories.len() as i32,
            score_definition: "provider semantic score retained in metadata; effective score combines semantic, keyword and entity relevance, importance, time decay and configured relation/reranking adjustments; not factual confidence".into(),
            degraded: !failure_code.is_empty(),
            failure_code,
        });

        Ok(result)
    }

    /// Executes search returning full score breakdowns, seed admission, timings, and rerank diagnostics.
    pub async fn debug_search(
        &self,
        input: SearchInput,
        variant: SearchVariant,
    ) -> DomainResult<DebugSearchResult> {
        let mut debug = self
            .engine
            .search_with_variant(input.clone(), variant)
            .await?;
        self.filter_live_search(&input, &mut debug.result).await?;
        Ok(debug)
    }

    async fn filter_live_search(
        &self,
        input: &SearchInput,
        result: &mut SearchResult,
    ) -> DomainResult<()> {
        if result.memories.is_empty() {
            return Ok(());
        }

        let historical = input.as_of.is_some() || input.known_at.is_some();
        let workspace = effective_ws(&input.user_id, &input.workspace_id);
        let mut ids_by_gen: HashMap<String, HashSet<String>> = HashMap::new();
        for doc in &result.memories {
            let ids = ids_by_gen.entry(doc.generation_id.clone()).or_default();
            if !doc.node_id.is_empty() {
                ids.insert(doc.node_id.clone());
            }
            ids.extend(
                doc.related
                    .iter()
                    .map(|r| &r.node_id)
                    .filter(|id| !id.is_empty())
                    .cloned(),
            );
            // A two-hop result can depend on sources absent from the final top-k.
            ids.extend(recall_path_nodes(doc).map(str::to_owned));
        }

        let mut live: HashMap<String, MemoryDocument> = HashMap::new();
        let supported = result
            .memories
            .iter()
            .any(|d| d.metadata.contains_key("summary_support"));
        let mut links = HashMap::new();
        for (gen_id, id_set) in ids_by_gen {
            let ids: Vec<String> = id_set.into_iter().collect();
            let projection = supported.then(|| summary::projection(&workspace));
            let fetched = self
                .repo
                .load_documents(&input.user_id, &gen_id, &ids, projection)
                .await?;
            links.extend(fetched.links);
            for doc in fetched.documents {
                if in_workspace_scope(&doc, &input.user_id, &workspace) {
                    live.insert(doc.node_id.clone(), doc);
                }
            }
        }

        let mut kept = Vec::with_capacity(result.memories.len());
        for mut doc in std::mem::take(&mut result.memories) {
            let Some(current) = live.get(&doc.node_id) else {
                continue;
            };
            if recall_path_nodes(&doc).any(|id| !live.contains_key(id)) {
                continue;
            }
            // Current reads reject nodes whose body or revision mutated while reranking ran.
            if !historical && (doc.content != current.content || doc.revision != current.revision) {
                continue;
            }
            let hydrated_related: Vec<RelatedMemory> = doc
                .related
                .into_iter()
                .filter_map(|mut edge| {
                    let target = live.get(&edge.node_id)?;
                    if edge.document_id.is_empty() {
                        edge.document_id = target.id.clone();
                    }
                    if edge.document_type.is_empty() {
                        edge.document_type = target.memory_type.as_str().to_string();
                    }
                    Some(edge)
                })
                .collect();
            doc.related = hydrated_related;
            kept.push(doc);
        }
        if supported {
            summary::retain_supported(&mut kept, &links);
        }
        result.total = kept.len();
        result.memories = kept;
        Ok(())
    }

    pub async fn list_key_memories(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<KeyMemory>> {
        let ws = effective_ws(user_id, workspace_id);
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        let cache_key = format!("{KEY_MEMORY_CACHE_PREFIX}{user_id}:{ws}:list:{limit}");

        if let Some(cache) = &self.cache
            && let Ok(Some(cached)) = cache.get_json::<Vec<KeyMemory>>(&cache_key).await
        {
            return Ok(cached);
        }

        let items = self.repo.list_key_memories(user_id, &ws, limit).await?;
        if let Some(cache) = &self.cache {
            let _ = cache.set_json(&cache_key, &items).await;
        }
        Ok(items)
    }

    pub async fn get_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<Option<KeyMemory>> {
        let ws = effective_ws(user_id, workspace_id);
        let key = key.trim();
        let cache_key = format!("{KEY_MEMORY_CACHE_PREFIX}{user_id}:{ws}:key:{key}");

        if let Some(cache) = &self.cache
            && let Ok(Some(cached)) = cache.get_json::<KeyMemory>(&cache_key).await
        {
            return Ok(Some(cached));
        }

        let item = self.repo.get_key_memory(user_id, &ws, key).await?;
        if let (Some(cache), Some(val)) = (&self.cache, &item) {
            let _ = cache.set_json(&cache_key, val).await;
        }
        Ok(item)
    }

    pub async fn search_key_memories(
        &self,
        mut query: KeyMemoryQuery,
    ) -> DomainResult<Vec<KeyMemory>> {
        if query.workspace_id.trim().is_empty() && !query.user_id.trim().is_empty() {
            query.workspace_id = personal_workspace_id(&query.user_id);
        }
        if query.limit == 0 {
            query.limit = 20;
        }
        self.repo.search_key_memories(query).await
    }

    pub async fn upsert_key_memory(&self, mut km: KeyMemory) -> DomainResult<KeyMemory> {
        km.key = km.key.trim().to_string();
        km.value = km.value.trim().to_string();
        if km.user_id.trim().is_empty() || km.key.is_empty() || km.value.is_empty() {
            return Err(DomainError::Validation(
                "key memory requires user_id, key, and value".into(),
            ));
        }
        km.workspace_id = effective_ws(&km.user_id, &km.workspace_id);
        let now = Utc::now();
        if km.id.trim().is_empty() {
            km.id = Uuid::new_v4().to_string();
        }
        if km.node_id.trim().is_empty() {
            km.node_id = format!("node:key_memory:{}", km.id);
        }
        if km.source.trim().is_empty() {
            km.source = "manual".into();
        }
        if km.review_status.trim().is_empty() {
            km.review_status = "confirmed".into();
        }
        km.updated_at = now;
        if km.created_at.timestamp() == 0 {
            km.created_at = now;
        }
        km.activity_at = Some(now);

        self.repo.upsert_key_memory(km.clone()).await?;
        self.invalidate_key_memory_cache(&km.user_id, &km.workspace_id)
            .await;

        let persisted = self
            .repo
            .get_key_memory(&km.user_id, &km.workspace_id, &km.key)
            .await?
            .unwrap_or(km);
        Ok(persisted)
    }

    pub async fn delete_key_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        key: &str,
    ) -> DomainResult<()> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo.delete_key_memory(user_id, &ws, key).await?;
        self.invalidate_key_memory_cache(user_id, &ws).await;
        Ok(())
    }

    async fn invalidate_key_memory_cache(&self, user_id: &str, workspace_id: &str) {
        if let Some(cache) = &self.cache {
            let prefix = format!("{KEY_MEMORY_CACHE_PREFIX}{user_id}:{workspace_id}:");
            let _ = cache.delete_prefix(&prefix).await;
        }
    }

    pub async fn list_documents(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
        memory_types: &[MemoryType],
        limit: usize,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let gen_id = self
            .resolve_generation_id(user_id, workspace_id, generation_id)
            .await?;
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.repo
            .list_documents(user_id, &gen_id, memory_types, limit)
            .await
    }

    /// Resolve an opaque node in the active generation, without a page-size
    /// limit or inferring a document kind from the format of an identifier.
    pub async fn inspect_node(
        &self,
        access: &memstation_domain::AccessContext,
        id: &str,
    ) -> DomainResult<Option<MemoryDocument>> {
        if !access.allows(memstation_domain::CAPABILITY_MEMORY_READ) {
            return Err(DomainError::AccessDenied);
        }
        let ws = access.effective_workspace();
        let generation = self.resolve_generation_id(&access.user_id, &ws, "").await?;
        let docs = self
            .repo
            .list_documents_by_node_ids(&access.user_id, &generation, &[id.to_owned()])
            .await?;
        for mut doc in docs {
            if doc.node_id == id
                && doc.workspace_id == ws
                && doc.partition_id == access.partition_id
                && SourceAccess::from_access(access).project(&mut doc)
            {
                return Ok(Some(doc));
            }
        }
        Ok(None)
    }

    pub async fn get_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<MemoryDocument> {
        self.repo.get_document(user_id, id, kind).await
    }

    pub async fn store_document(&self, mut doc: MemoryDocument) -> DomainResult<MemoryDocument> {
        if doc.user_id.trim().is_empty() || doc.content.trim().is_empty() {
            return Err(DomainError::Validation(
                "memory document requires user_id and content".into(),
            ));
        }
        doc.workspace_id = effective_ws(&doc.user_id, &doc.workspace_id);
        if doc.generation_id.trim().is_empty() {
            doc.generation_id = self
                .resolve_generation_id(&doc.user_id, &doc.workspace_id, "")
                .await?;
        }
        let now = Utc::now();
        if doc.id.trim().is_empty() {
            doc.id = Uuid::new_v4().to_string();
        }
        if doc.node_id.trim().is_empty() {
            doc.node_id = format!("node:{}:{}", doc.memory_type.as_str(), doc.id);
        }
        if doc.created_at.timestamp() == 0 {
            doc.created_at = now;
        }
        doc.updated_at = now;
        if doc.activity_at.is_none() {
            doc.activity_at = Some(now);
        }
        self.repo.store_document(doc.clone()).await?;
        Ok(doc)
    }

    pub async fn update_document(
        &self,
        user_id: &str,
        id: &str,
        kind: MemoryType,
        content: &str,
    ) -> DomainResult<MemoryDocument> {
        if content.trim().is_empty() {
            return Err(DomainError::Validation("content is required".into()));
        }
        self.repo.update_document(user_id, id, kind, content).await
    }

    pub async fn delete_document(
        &self,
        user_id: &str,
        workspace_id: &str,
        id: &str,
        kind: MemoryType,
    ) -> DomainResult<()> {
        let existing = self.repo.get_document(user_id, id, kind.clone()).await.ok();
        self.repo.delete_document(user_id, id, kind).await?;
        if let (Some(vectors), Some(doc)) = (&self.vectors, existing) {
            let ws = if !doc.workspace_id.is_empty() {
                doc.workspace_id
            } else {
                effective_ws(user_id, workspace_id)
            };
            let _ = vectors.delete_embedding(user_id, &ws, &doc.node_id).await;
        }
        Ok(())
    }

    pub async fn link_documents(&self, mut relation: MemoryRelation) -> DomainResult<()> {
        if relation.user_id.trim().is_empty()
            || relation.src_node_id.trim().is_empty()
            || relation.dst_node_id.trim().is_empty()
            || relation.relation_type.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "relation requires user_id, src_node_id, dst_node_id, and relation_type".into(),
            ));
        }
        relation.workspace_id = effective_ws(&relation.user_id, &relation.workspace_id);
        if relation.generation_id.trim().is_empty() {
            relation.generation_id = self
                .resolve_generation_id(&relation.user_id, &relation.workspace_id, "")
                .await?;
        }
        if relation.id.trim().is_empty() {
            relation.id = Uuid::new_v4().to_string();
        }
        if relation.created_at.timestamp() == 0 {
            relation.created_at = Utc::now();
        }
        self.repo.link_documents(relation).await
    }

    pub async fn list_entity_aliases(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<Vec<EntityAlias>> {
        let gen_id = self
            .resolve_generation_id(user_id, workspace_id, generation_id)
            .await?;
        self.repo.list_entity_aliases(user_id, &gen_id).await
    }

    pub async fn upsert_entity_alias(&self, mut alias: EntityAlias) -> DomainResult<EntityAlias> {
        alias.workspace_id = effective_ws(&alias.user_id, &alias.workspace_id);
        if alias.generation_id.trim().is_empty() {
            alias.generation_id = self
                .resolve_generation_id(&alias.user_id, &alias.workspace_id, "")
                .await?;
        }
        alias.scope = EntityAlias::normalize(&alias.scope);
        alias.alias = EntityAlias::normalize(&alias.alias);
        alias.validate()?;
        let now = Utc::now();
        if alias.id.trim().is_empty() {
            alias.id = Uuid::new_v4().to_string();
        }
        if alias.created_at.timestamp() == 0 {
            alias.created_at = now;
        }
        alias.updated_at = now;
        self.repo.put_entity_alias(alias).await
    }

    async fn resolve_generation_id(
        &self,
        user_id: &str,
        workspace_id: &str,
        generation_id: &str,
    ) -> DomainResult<String> {
        if !generation_id.trim().is_empty() {
            return Ok(generation_id.trim().to_string());
        }
        let ws = effective_ws(user_id, workspace_id);
        if let Some(gens) = &self.generations
            && !user_id.trim().is_empty()
        {
            let active = gens.ensure_active(user_id, &ws).await?;
            return Ok(active.generation_id);
        }
        Ok(MemoryGenerationService::current_generation_id(&ws))
    }
}

fn recall_path_nodes(doc: &MemoryDocument) -> impl Iterator<Item = &str> {
    doc.metadata
        .get("recall_path")
        .and_then(|path| path.get("node_ids"))
        .and_then(|ids| ids.as_array())
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str())
}

fn effective_ws(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id.trim())
    } else {
        String::new()
    }
}
