//! Unified in-process local inference manager (`LocalRuntimeManager`) for MemStation.
//!
//! On macOS Apple Silicon (`macos/aarch64`), runs 100% pure-Rust `objc2-metal` GPU
//! inference in-process with zero HTTP overhead, hosting 0-2 co-resident rerankers
//! and 0-1 causal embedding model behind a 3-tier `PriorityGPUScheduler`.
//! On non-macOS hosts or for `.gguf` models, falls back to a managed `llama-server` subprocess.

use crate::cache::TokenIDCache;
use crate::config::{
    BackendKind, CascadeMeta, CascadeOutput, EmbedInputType, EmbedOutput, EmbeddingKvStats,
    LocalKvCacheStats, LocalRuntimeConfig, RerankOutput, RerankResult, RerankerKvStats,
    RuntimeHealth, clean_model_list, is_apple_silicon, resolve_backend,
};
use crate::engine::{EmbeddingEngine, RerankEngine};
use crate::error::{MetalError, Result};
use crate::llama::LlamaServerBackend;
use crate::model_loader::{discover_cached_embed_models, discover_cached_models};
use crate::scheduler::{Priority, PriorityGPUScheduler};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::{
    config::{EmbedEngineConfig, RerankEngineConfig},
    metal::MetalContext,
};

struct MetalHolder {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    ctx: Option<Arc<MetalContext>>,
    /// Insertion-ordered resident rerankers (0..=2).
    rerank_order: Vec<String>,
    rerank_engines: HashMap<String, Arc<RerankEngine>>,
    alias_map: HashMap<String, String>,
    shared_doc_caches: HashMap<(String, bool, usize), Arc<TokenIDCache>>,
    embed_engine: Option<Arc<EmbeddingEngine>>,
    device_name: String,
}

impl MetalHolder {
    fn new() -> Self {
        Self {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            ctx: None,
            rerank_order: Vec::new(),
            rerank_engines: HashMap::new(),
            alias_map: HashMap::new(),
            shared_doc_caches: HashMap::new(),
            embed_engine: None,
            device_name: if is_apple_silicon() {
                "apple-silicon".to_string()
            } else {
                "cpu".to_string()
            },
        }
    }

    fn primary(&self) -> Option<Arc<RerankEngine>> {
        self.rerank_order
            .first()
            .and_then(|id| self.rerank_engines.get(id))
            .cloned()
    }

    fn resolve_rerank(&self, requested: Option<&str>) -> Option<Arc<RerankEngine>> {
        let key = requested.unwrap_or("").trim();
        if !key.is_empty()
            && let Some(eng) = self.resolve_rerank_exact(key)
        {
            return Some(eng);
        }
        if self.rerank_engines.len() == 1 || key.is_empty() {
            return self.primary();
        }
        None
    }

    /// Resolve a specific rerank model by exact model ID or alias without falling back
    /// to the sole resident model (used by `rerank_cascade` so a missing Stage-2 model
    /// never silently re-runs Stage-1).
    fn resolve_rerank_exact(&self, requested: &str) -> Option<Arc<RerankEngine>> {
        let key = requested.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(eng) = self.rerank_engines.get(key) {
            return Some(eng.clone());
        }
        if let Some(mapped) = self.alias_map.get(key)
            && let Some(eng) = self.rerank_engines.get(mapped)
        {
            return Some(eng.clone());
        }
        None
    }

    fn resolve_embed(&self, _requested: Option<&str>) -> Option<Arc<EmbeddingEngine>> {
        self.embed_engine.clone()
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn reconcile_shared_doc_caches(&mut self, cache_dir: Option<&std::path::Path>) {
        let mut active_sigs = HashSet::new();
        for mid in &self.rerank_order {
            if let Some(eng) = self.rerank_engines.get(mid) {
                let sig = eng.doc_cache_signature();
                active_sigs.insert(sig.clone());
                if let Some(shared) = self.shared_doc_caches.get(&sig) {
                    eng.attach_shared_doc_tok_cache(shared.clone());
                } else {
                    let cache = eng.doc_tok_cache();
                    if let Some(dir) = cache_dir {
                        let path = token_cache_path(dir, "rerank", &sig.0, sig.1, sig.2);
                        let fp = format!("{}:{}:{}", sig.0, sig.1, sig.2);
                        if let Ok(loaded) = cache.load_from_file(&path, &fp)
                            && loaded > 0
                        {
                            tracing::info!(loaded, path = %path.display(), "restored persisted reranker TokenIDCache");
                        }
                    }
                    self.shared_doc_caches.insert(sig, cache);
                }
            }
        }
        self.shared_doc_caches.retain(|sig, cache| {
            if active_sigs.contains(sig) {
                true
            } else {
                if let Some(dir) = cache_dir {
                    let path = token_cache_path(dir, "rerank", &sig.0, sig.1, sig.2);
                    let fp = format!("{}:{}:{}", sig.0, sig.1, sig.2);
                    let _ = cache.save_to_file(&path, &fp);
                }
                cache.clear();
                false
            }
        });
    }

    fn flush_token_caches(&self, cache_dir: Option<&std::path::Path>) -> std::io::Result<usize> {
        let Some(dir) = cache_dir else {
            return Ok(0);
        };
        let mut files_written = 0usize;
        for (sig, cache) in &self.shared_doc_caches {
            if !cache.is_empty() {
                let path = token_cache_path(dir, "rerank", &sig.0, sig.1, sig.2);
                let fp = format!("{}:{}:{}", sig.0, sig.1, sig.2);
                cache.save_to_file(&path, &fp)?;
                files_written += 1;
            }
        }
        if let Some(ref emb) = self.embed_engine
            && !emb.tok_cache().is_empty()
        {
            let fp = format!("{}:{}", emb.tokenizer_fp(), emb.config().max_doc_tokens);
            let path = token_cache_path(
                dir,
                "embed",
                emb.tokenizer_fp(),
                false,
                emb.config().max_doc_tokens,
            );
            emb.tok_cache().save_to_file(&path, &fp)?;
            files_written += 1;
        }
        Ok(files_written)
    }
}

fn token_cache_path(
    dir: &std::path::Path,
    kind: &str,
    tok_fp: &str,
    leading_space: bool,
    max_tokens: usize,
) -> std::path::PathBuf {
    dir.join(format!(
        "tok_cache_{kind}_{tok_fp}_{}_{max_tokens}.mstk",
        if leading_space { "sp" } else { "raw" }
    ))
}

struct ManagerState {
    cfg: LocalRuntimeConfig,
    backend: Option<BackendKind>,
    holder: MetalHolder,
    llama: Option<Arc<LlamaServerBackend>>,
    started: bool,
    closed: bool,
    last_error: Option<String>,
}

/// Top-level in-process inference manager called directly by `memstation-service`.
pub struct LocalRuntimeManager {
    state: Arc<RwLock<ManagerState>>,
    op_mu: tokio::sync::Mutex<()>,
    scheduler: Arc<PriorityGPUScheduler>,
}

impl LocalRuntimeManager {
    pub fn new(cfg: LocalRuntimeConfig) -> Self {
        Self {
            state: Arc::new(RwLock::new(ManagerState {
                cfg: cfg.normalized(),
                backend: None,
                holder: MetalHolder::new(),
                llama: None,
                started: false,
                closed: false,
                last_error: None,
            })),
            op_mu: tokio::sync::Mutex::new(()),
            scheduler: Arc::new(PriorityGPUScheduler::new()),
        }
    }

    /// Start the configured local runtime (auto-selecting Metal vs `llama-server`).
    pub async fn start(&self) -> Result<RuntimeHealth> {
        let _guard = self.op_mu.lock().await;
        let cfg = {
            let st = self.state.read();
            if st.closed {
                return Err(MetalError::InvalidConfig(
                    "local runtime manager is closed".to_string(),
                ));
            }
            if st.started {
                return Ok(self.health());
            }
            st.cfg.clone()
        };

        if !cfg.enabled() {
            return Ok(self.health());
        }

        let resolved = resolve_backend(&cfg, is_apple_silicon())?;
        match resolved.backend {
            BackendKind::Metal => {
                let rerank_models = cfg.all_rerank_models();
                let embed_model = (!cfg.embed_model.is_empty()).then_some(cfg.embed_model.clone());
                self.sync_metal_locked(
                    Some(rerank_models),
                    embed_model.map(|m| (m, cfg.embed_dimensions)),
                    true,
                )
                .await?;
            }
            BackendKind::Llama => {
                let llama = LlamaServerBackend::start(&cfg).await?;
                let mut st = self.state.write();
                st.backend = Some(BackendKind::Llama);
                st.llama = Some(Arc::new(llama));
                st.started = true;
                st.last_error = None;
            }
        }
        Ok(self.health())
    }

    /// Atomically reconcile 0-2 resident Metal rerankers and 0-1 resident Metal embedding model.
    pub async fn ensure_models(
        &self,
        rerank_models: &[String],
        embed_model: Option<&str>,
        embed_dimensions: usize,
    ) -> Result<RuntimeHealth> {
        let clean_rerank = clean_model_list(rerank_models);
        if clean_rerank.len() > 2 {
            return Err(MetalError::InvalidConfig(format!(
                "at most 2 concurrent rerank models are supported, got {}",
                clean_rerank.len()
            )));
        }
        if embed_dimensions > 8192 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid embed_dimensions {embed_dimensions}"
            )));
        }
        let embed_spec = embed_model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|m| (m, embed_dimensions));

        let _guard = self.op_mu.lock().await;
        self.sync_metal_locked(Some(clean_rerank), embed_spec, true)
            .await?;
        Ok(self.health())
    }

    /// Ensure 1-2 resident Metal rerankers while preserving any resident embedding model.
    pub async fn ensure_rerank_models(&self, models: &[String]) -> Result<RuntimeHealth> {
        let clean = clean_model_list(models);
        if clean.is_empty() {
            return Err(MetalError::InvalidConfig(
                "at least one rerank model is required".to_string(),
            ));
        }
        if clean.len() > 2 {
            return Err(MetalError::InvalidConfig(format!(
                "at most 2 concurrent rerank models are supported, got {}",
                clean.len()
            )));
        }
        let _guard = self.op_mu.lock().await;
        self.sync_metal_locked(Some(clean), None, false).await?;
        Ok(self.health())
    }

    /// Ensure 1 resident Metal embedding model while preserving any resident rerankers.
    pub async fn ensure_embedding_model(
        &self,
        model: &str,
        dimensions: usize,
    ) -> Result<RuntimeHealth> {
        let trimmed = model.trim().to_string();
        if trimmed.is_empty() {
            return Err(MetalError::InvalidConfig(
                "embedding model name is required".to_string(),
            ));
        }
        if dimensions > 8192 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid embed_dimensions {dimensions}"
            )));
        }
        let _guard = self.op_mu.lock().await;
        self.sync_metal_locked(None, Some((trimmed, dimensions)), true)
            .await?;
        Ok(self.health())
    }

    /// Unload resident reranker models (preserving any resident embedding model).
    pub async fn release_rerank(&self) -> Result<RuntimeHealth> {
        let _guard = self.op_mu.lock().await;
        self.sync_metal_locked(Some(Vec::new()), None, false)
            .await?;
        Ok(self.health())
    }

    /// Unload the resident embedding model (preserving any resident rerankers).
    pub async fn release_embedding(&self) -> Result<RuntimeHealth> {
        let _guard = self.op_mu.lock().await;
        self.sync_metal_locked(None, None, true).await?;
        Ok(self.health())
    }

    /// Single-stage reranking (in-process on Metal GPU, or via `llama-server` fallback).
    pub async fn rerank(
        &self,
        model: Option<&str>,
        query: &str,
        documents: &[String],
        top_n: Option<usize>,
    ) -> Result<RerankOutput> {
        let (backend, engine_opt, llama_opt) = {
            let st = self.state.read();
            (
                st.backend,
                st.holder.resolve_rerank(model),
                st.llama.clone(),
            )
        };

        if backend == Some(BackendKind::Llama)
            && let Some(llama) = llama_opt
        {
            if !llama.supports_rerank() {
                return Err(MetalError::ModelNotLoaded(
                    "llama-server is running in embeddings mode and does not support reranking"
                        .to_string(),
                ));
            }
            return llama.rerank(query, documents, top_n).await;
        }

        let engine = engine_opt.ok_or_else(|| {
            MetalError::ModelNotLoaded(format!(
                "requested rerank model {:?} is not loaded",
                model.unwrap_or("")
            ))
        })?;

        if documents.is_empty() {
            return Ok(RerankOutput {
                model: engine.alias().to_string(),
                results: Vec::new(),
                meta: crate::config::RerankMeta {
                    kernel: engine.kernel_mode().to_string(),
                    coalesced_requests: 1,
                    ..Default::default()
                },
            });
        }

        let query_owned = query.trim().to_string();
        let docs_owned = documents.to_vec();
        let top = top_n
            .filter(|&n| n > 0 && n <= docs_owned.len())
            .unwrap_or(docs_owned.len());

        // Overlap cold query KV prefill on GPU with CPU document tokenization (Query-First only).
        if !query_owned.is_empty()
            && docs_owned.len() >= 4
            && !engine.profile().doc_first
            && engine.config().use_prefix_cache
            && !engine.has_cached_query_kv(&query_owned)
            && let Ok(q_tail) = engine.encode_query_tail(&query_owned)
        {
            let _ = self.scheduler.submit_prewarm(
                engine.clone(),
                query_owned.clone(),
                q_tail,
                Priority::Interactive,
            );
        }

        let eng_prep = engine.clone();
        let q_prep = query_owned.clone();
        let prepared = tokio::task::spawn_blocking(move || eng_prep.prepare(&q_prep, &docs_owned))
            .await
            .map_err(|e| MetalError::GpuExecution(format!("prepare task failed: {e}")))??;

        let rx = self
            .scheduler
            .submit_rerank(Priority::Interactive, engine.clone(), prepared);
        let (scores, meta) = rx.await.map_err(|_| MetalError::SchedulerShutdown)??;

        let mut ranked: Vec<usize> = (0..scores.len()).collect();
        ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));
        ranked.truncate(top);

        let results = ranked
            .into_iter()
            .map(|i| RerankResult {
                index: i,
                relevance_score: scores[i],
            })
            .collect();

        self.maybe_schedule_token_cache_flush();

        Ok(RerankOutput {
            model: engine.alias().to_string(),
            results,
            meta,
        })
    }

    /// Single-call native two-stage rerank cascade (`stage1` over all docs -> `stage2` over top `promote_k`).
    pub async fn rerank_cascade(
        &self,
        stage1_model: &str,
        stage2_model: Option<&str>,
        query: &str,
        documents: &[String],
        document_ids: Option<&[String]>,
        promote_k: usize,
    ) -> Result<CascadeOutput> {
        let (backend, eng1_opt, eng2_opt, missing_stage2, llama_opt) = {
            let st = self.state.read();
            let s1 = if stage1_model.trim().is_empty() {
                st.holder.primary()
            } else {
                st.holder.resolve_rerank_exact(stage1_model)
            };
            let s2_req = stage2_model.map(str::trim).filter(|m| !m.is_empty());
            let s2 = s2_req.and_then(|m| st.holder.resolve_rerank_exact(m));
            let missing_s2 = s2_req.is_some() && s2.is_none();
            (st.backend, s1, s2, missing_s2, st.llama.clone())
        };

        if backend == Some(BackendKind::Llama)
            && let Some(llama) = llama_opt
        {
            if !llama.supports_rerank() {
                return Err(MetalError::ModelNotLoaded(
                    "llama-server is running in embeddings mode and does not support reranking"
                        .to_string(),
                ));
            }
            let out = llama.rerank(query, documents, None).await?;
            return Ok(CascadeOutput {
                stage1_model: out.model,
                stage2_model: String::new(),
                stage1_results: out.results,
                stage2_results: Vec::new(),
                stage2_error: Some("two-stage cascade requires Metal backend".to_string()),
                meta: CascadeMeta {
                    stage1_ms: out.meta.gpu_ms,
                    stage1_batches: out.meta.batches,
                    ..Default::default()
                },
            });
        }

        let eng1 = eng1_opt.ok_or_else(|| {
            MetalError::ModelNotLoaded(format!(
                "requested stage1 rerank model {stage1_model:?} is not loaded"
            ))
        })?;

        let query_owned = query.trim().to_string();
        let docs_owned = documents.to_vec();
        let doc_ids_owned = document_ids
            .filter(|ids| ids.len() == docs_owned.len())
            .map(|ids| ids.to_vec());
        let k = if promote_k == 0 || promote_k > docs_owned.len() {
            docs_owned.len()
        } else {
            promote_k
        };

        if !query_owned.is_empty() && docs_owned.len() >= 4 {
            if !eng1.profile().doc_first
                && eng1.config().use_prefix_cache
                && !eng1.has_cached_query_kv(&query_owned)
                && let Ok(q_tail) = eng1.encode_query_tail(&query_owned)
            {
                let _ = self.scheduler.submit_prewarm(
                    eng1.clone(),
                    query_owned.clone(),
                    q_tail,
                    Priority::Interactive,
                );
            }
            // Overlap Stage-2 query-prefix delta KV prewarm (Query-First) or L2 NVMe Doc-KV
            // prefetch (Doc-First) alongside Stage-1 execution so Stage-2 runs hot from L1 RAM.
            if let Some(ref eng2) = eng2_opt {
                if eng2.profile().doc_first {
                    let eng2_pf = eng2.clone();
                    let docs_pf = docs_owned.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = eng2_pf.prefetch_doc_kv(&docs_pf);
                    });
                } else if eng2.config().use_prefix_cache
                    && !eng2.has_cached_query_kv(&query_owned)
                    && let Ok(q_tail2) = eng2.encode_query_tail(&query_owned)
                {
                    let _ = self.scheduler.submit_prewarm(
                        eng2.clone(),
                        query_owned.clone(),
                        q_tail2,
                        Priority::Prewarm,
                    );
                }
            }
        }

        let eng1_prep = eng1.clone();
        let q_prep = query_owned.clone();
        let docs_prep = docs_owned.clone();
        let prep1 = tokio::task::spawn_blocking(move || eng1_prep.prepare(&q_prep, &docs_prep))
            .await
            .map_err(|e| MetalError::GpuExecution(format!("cascade prepare failed: {e}")))??;

        let rx = self
            .scheduler
            .submit_cascade(eng1, eng2_opt, prep1, docs_owned, doc_ids_owned, k);
        let mut out = rx.await.map_err(|_| MetalError::SchedulerShutdown)??;
        if missing_stage2 && out.stage2_error.is_none() {
            out.stage2_error = Some(format!(
                "requested stage2 rerank model {:?} is not loaded",
                stage2_model.unwrap_or("")
            ));
        }
        self.maybe_schedule_token_cache_flush();
        Ok(out)
    }

    /// Non-blocking speculative query-prefix delta KV warmup (Priority::Prewarm).
    /// Returns the list of model IDs scheduled for prewarming.
    pub fn prewarm_query_kv(&self, query: &str, models: Option<&[String]>) -> Vec<String> {
        let query_trimmed = query.trim();
        if query_trimmed.is_empty() {
            return Vec::new();
        }
        let (targets, has_embed) = {
            let st = self.state.read();
            let mut list: Vec<Arc<RerankEngine>> = Vec::new();
            let mut seen = HashSet::new();
            if let Some(req_models) = models {
                for m in req_models {
                    if let Some(eng) = st.holder.resolve_rerank(Some(m))
                        && seen.insert(eng.model_id().to_string())
                        && !eng.profile().doc_first
                        && eng.config().use_prefix_cache
                        && !eng.has_cached_query_kv(query_trimmed)
                    {
                        list.push(eng);
                    }
                }
            } else {
                for id in &st.holder.rerank_order {
                    if let Some(eng) = st.holder.rerank_engines.get(id)
                        && !eng.profile().doc_first
                        && eng.config().use_prefix_cache
                        && !eng.has_cached_query_kv(query_trimmed)
                    {
                        list.push(eng.clone());
                    }
                }
            }
            (list, st.holder.embed_engine.is_some())
        };

        if targets.is_empty() {
            return Vec::new();
        }

        let mut work = Vec::with_capacity(targets.len());
        let mut scheduled = Vec::with_capacity(targets.len());
        for eng in targets {
            if let Ok(q_tail) = eng.encode_query_tail(query_trimmed) {
                scheduled.push(eng.model_id().to_string());
                work.push((eng, q_tail));
            }
        }

        let scheduler = self.scheduler.clone();
        let q_owned = query_trimmed.to_string();
        if has_embed && tokio::runtime::Handle::try_current().is_ok() {
            // Defer by 2ms when an embedding engine is co-hosted so concurrent interactive
            // query embedding runs ahead of speculative prewarm.
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                for (eng, q_tail) in work {
                    let _ =
                        scheduler.submit_prewarm(eng, q_owned.clone(), q_tail, Priority::Prewarm);
                }
            });
        } else {
            for (eng, q_tail) in work {
                let _ = scheduler.submit_prewarm(eng, q_owned.clone(), q_tail, Priority::Prewarm);
            }
        }
        scheduled
    }

    /// Generate Matryoshka-truncated, FP32 L2-normalized causal embeddings in-process.
    pub async fn embed(
        &self,
        model: Option<&str>,
        texts: &[String],
        input_type: EmbedInputType,
        dimensions: Option<usize>,
    ) -> Result<EmbedOutput> {
        let (backend, engine_opt, llama_opt) = {
            let st = self.state.read();
            (st.backend, st.holder.resolve_embed(model), st.llama.clone())
        };

        if backend == Some(BackendKind::Llama)
            && let Some(llama) = llama_opt
        {
            if !llama.supports_embed() {
                return Err(MetalError::ModelNotLoaded(
                    "llama-server is running in reranking mode and does not support embeddings"
                        .to_string(),
                ));
            }
            return llama.embed(texts, dimensions).await;
        }

        let engine = engine_opt.ok_or_else(|| {
            MetalError::ModelNotLoaded(format!(
                "requested embedding model {:?} is not loaded",
                model.unwrap_or("")
            ))
        })?;

        let priority = if input_type == EmbedInputType::Query
            || (input_type != EmbedInputType::Document && texts.len() <= 2)
        {
            Priority::Interactive
        } else {
            Priority::Background
        };

        let texts_owned = texts.to_vec();
        let eng_prep = engine.clone();
        let prepared =
            tokio::task::spawn_blocking(move || eng_prep.prepare(&texts_owned, input_type))
                .await
                .map_err(|e| MetalError::GpuExecution(format!("embed prepare failed: {e}")))??;

        let rx = self
            .scheduler
            .submit_embed(priority, engine.clone(), prepared, dimensions);
        let (embeddings, meta) = rx.await.map_err(|_| MetalError::SchedulerShutdown)??;
        let prompt_tokens = meta.prompt_tokens;
        self.maybe_schedule_token_cache_flush();

        Ok(EmbedOutput {
            model: engine.model_id().to_string(),
            embeddings,
            prompt_tokens,
            meta,
        })
    }

    /// Speculatively warm L1 RAM from L2 NVMe for Document-First candidate documents (non-blocking).
    /// Returns `true` if a background prefetch task was scheduled.
    pub fn prefetch_doc_kv(&self, model: Option<&str>, docs: &[String]) -> bool {
        if docs.is_empty() {
            return false;
        }
        let eng = {
            let st = self.state.read();
            st.holder.resolve_rerank(model)
        };
        let Some(engine) = eng else {
            return false;
        };
        if !engine.profile().doc_first {
            return false;
        }
        let docs_owned = docs.to_vec();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(move || {
                let _ = engine.prefetch_doc_kv(&docs_owned);
            });
        } else {
            let _ = engine.prefetch_doc_kv(&docs_owned);
        }
        true
    }

    /// Clear runtime KV, tokenization, and Document-KV caches across all resident engines
    /// without unloading model weights.
    pub fn clear_caches(&self) {
        let st = self.state.read();
        for eng in st.holder.rerank_engines.values() {
            eng.clear_caches();
        }
        for cache in st.holder.shared_doc_caches.values() {
            cache.clear();
        }
        if let Some(ref emb) = st.holder.embed_engine {
            emb.clear_caches();
        }
    }

    /// Persist all non-empty tokenization caches to `cache_dir` immediately (when configured).
    /// Returns the number of snapshot files successfully persisted to disk.
    pub fn flush_token_caches(&self) -> Result<usize> {
        let st = self.state.read();
        st.holder
            .flush_token_caches(st.cfg.cache_dir.as_deref())
            .map_err(MetalError::Io)
    }

    /// Return detailed KV and tokenization cache telemetry across all resident engines.
    pub fn kv_cache_stats(&self) -> LocalKvCacheStats {
        let st = self.state.read();
        let state_str = if st.closed {
            "stopped"
        } else if st.last_error.is_some() {
            "error"
        } else if (st.backend == Some(BackendKind::Llama) && st.llama.is_some())
            || st.holder.primary().is_some()
            || st.holder.embed_engine.is_some()
        {
            "ready"
        } else if !is_apple_silicon() {
            "unsupported"
        } else {
            "idle"
        };

        let mut rerankers = Vec::with_capacity(st.holder.rerank_order.len());
        for mid in &st.holder.rerank_order {
            if let Some(eng) = st.holder.rerank_engines.get(mid) {
                let tok = eng.doc_tok_cache();
                rerankers.push(RerankerKvStats {
                    model_id: eng.model_id().to_string(),
                    profile: eng.profile_name().to_string(),
                    kernel: eng.kernel_mode().to_string(),
                    doc_first: eng.profile().doc_first,
                    prefix_cache_enabled: eng.config().use_prefix_cache,
                    static_kv_bytes: eng.static_kv_bytes(),
                    query_kv_entries: eng.cached_query_kv_count(),
                    query_kv_bytes: eng.cached_query_kv_bytes(),
                    query_kv_hits: eng.query_kv_hits(),
                    query_kv_misses: eng.query_kv_misses(),
                    token_cache_entries: tok.len(),
                    token_cache_capacity: tok.capacity(),
                    token_cache_hits: tok.hits(),
                    token_cache_misses: tok.misses(),
                    doc_kv: eng.doc_kv_stats(),
                });
            }
        }

        let embedding = st.holder.embed_engine.as_ref().map(|emb| {
            let tok = emb.tok_cache();
            EmbeddingKvStats {
                model_id: emb.model_id().to_string(),
                profile: emb.profile_name().to_string(),
                kernel: emb.kernel_mode().to_string(),
                static_query_kv_active: emb.has_static_query_kv(),
                static_query_prefix_len: emb.static_query_prefix_len(),
                static_query_kv_bytes: emb.static_query_kv_bytes(),
                token_cache_entries: tok.len(),
                token_cache_capacity: tok.capacity(),
                token_cache_hits: tok.hits(),
                token_cache_misses: tok.misses(),
            }
        });

        let (llama_kv_cache_type, llama_cache_ram_mb) = if st.backend == Some(BackendKind::Llama) {
            (
                Some(st.cfg.kv_cache_type.clone()),
                Some(st.cfg.cache_ram_mb),
            )
        } else {
            (None, None)
        };

        LocalKvCacheStats {
            backend: st.backend,
            state: state_str.to_string(),
            device: st.holder.device_name.clone(),
            cache_dir: st.cfg.cache_dir.as_ref().map(|p| p.display().to_string()),
            llama_kv_cache_type,
            llama_cache_ram_mb,
            rerankers,
            embedding,
        }
    }

    fn maybe_schedule_token_cache_flush(&self) {
        const MIN_DIRTY_INSERTS: usize = 256;
        const MIN_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

        let jobs: Vec<(Arc<TokenIDCache>, std::path::PathBuf, String)> = {
            let st = self.state.read();
            let Some(ref dir) = st.cfg.cache_dir else {
                return;
            };
            let mut out = Vec::new();
            for (sig, cache) in &st.holder.shared_doc_caches {
                if cache.try_claim_flush(MIN_DIRTY_INSERTS, MIN_FLUSH_INTERVAL) {
                    let path = token_cache_path(dir, "rerank", &sig.0, sig.1, sig.2);
                    let fp = format!("{}:{}:{}", sig.0, sig.1, sig.2);
                    out.push((cache.clone(), path, fp));
                }
            }
            out
        };

        let embed_dirty = {
            let st = self.state.read();
            if let (Some(dir), Some(emb)) =
                (st.cfg.cache_dir.as_ref(), st.holder.embed_engine.as_ref())
                && emb
                    .tok_cache()
                    .try_claim_flush(MIN_DIRTY_INSERTS, MIN_FLUSH_INTERVAL)
            {
                let fp = format!("{}:{}", emb.tokenizer_fp(), emb.config().max_doc_tokens);
                let path = token_cache_path(
                    dir,
                    "embed",
                    emb.tokenizer_fp(),
                    false,
                    emb.config().max_doc_tokens,
                );
                Some((emb.clone(), path, fp))
            } else {
                None
            }
        };

        if jobs.is_empty() && embed_dirty.is_none() {
            return;
        }

        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(move || {
                for (cache, path, fp) in jobs {
                    let _ = cache.save_to_file(&path, &fp);
                }
                if let Some((emb, path, fp)) = embed_dirty {
                    let _ = emb.tok_cache().save_to_file(&path, &fp);
                }
            });
        } else {
            for (cache, _, _) in jobs {
                cache.release_flush_claim();
            }
            if let Some((emb, _, _)) = embed_dirty {
                emb.tok_cache().release_flush_claim();
            }
        }
    }

    /// Return current runtime health, loaded models, active kernels, device info, and cached HF inventory.
    pub fn health(&self) -> RuntimeHealth {
        let st = self.state.read();
        let metal_supported = is_apple_silicon();
        let cached_models = discover_cached_models();
        let cached_embed_models = discover_cached_embed_models();

        if st.closed {
            return RuntimeHealth {
                metal_supported,
                backend: st.backend,
                state: "stopped".to_string(),
                active_model: None,
                active_models: Vec::new(),
                active_embed_model: None,
                embed_dimensions: 0,
                embed_profile: None,
                embed_kernel: None,
                profile: None,
                profiles: HashMap::new(),
                kernels: HashMap::new(),
                device: st.holder.device_name.clone(),
                prefix_cache: st.cfg.use_prefix_cache,
                cached_models,
                cached_embed_models,
                error: st.last_error.clone(),
            };
        }

        if st.backend == Some(BackendKind::Llama)
            && let Some(ref llama) = st.llama
        {
            let active_rerank = llama.supports_rerank().then(|| llama.model().to_string());
            let active_embed = llama.supports_embed().then(|| llama.model().to_string());
            return RuntimeHealth {
                metal_supported,
                backend: Some(BackendKind::Llama),
                state: if st.last_error.is_some() {
                    "error".to_string()
                } else {
                    "ready".to_string()
                },
                active_model: active_rerank.clone(),
                active_models: active_rerank.into_iter().collect(),
                active_embed_model: active_embed.clone(),
                embed_dimensions: if active_embed.is_some() {
                    st.cfg.embed_dimensions
                } else {
                    0
                },
                embed_profile: None,
                embed_kernel: active_embed.as_ref().map(|_| "llama_server".to_string()),
                profile: None,
                profiles: HashMap::new(),
                kernels: HashMap::from([(llama.model().to_string(), "llama_server".to_string())]),
                device: st.holder.device_name.clone(),
                prefix_cache: false,
                cached_models,
                cached_embed_models,
                error: st.last_error.clone(),
            };
        }

        let prim = st.holder.primary();
        let emb = st.holder.embed_engine.clone();
        if prim.is_none() && emb.is_none() {
            return RuntimeHealth {
                metal_supported,
                backend: st.backend,
                state: if !metal_supported {
                    "unsupported".to_string()
                } else {
                    "idle".to_string()
                },
                active_model: None,
                active_models: Vec::new(),
                active_embed_model: None,
                embed_dimensions: 0,
                embed_profile: None,
                embed_kernel: None,
                profile: None,
                profiles: HashMap::new(),
                kernels: HashMap::new(),
                device: st.holder.device_name.clone(),
                prefix_cache: st.cfg.use_prefix_cache,
                cached_models,
                cached_embed_models,
                error: st.last_error.clone(),
            };
        }

        let mut profiles = HashMap::new();
        let mut kernels = HashMap::new();
        for id in &st.holder.rerank_order {
            if let Some(eng) = st.holder.rerank_engines.get(id) {
                profiles.insert(id.clone(), eng.profile_name().to_string());
                kernels.insert(id.clone(), eng.kernel_mode().to_string());
            }
        }

        RuntimeHealth {
            metal_supported,
            backend: Some(BackendKind::Metal),
            state: if st.last_error.is_some() {
                "error".to_string()
            } else {
                "ready".to_string()
            },
            active_model: prim.as_ref().map(|e| e.model_id().to_string()),
            active_models: st.holder.rerank_order.clone(),
            active_embed_model: emb.as_ref().map(|e| e.model_id().to_string()),
            embed_dimensions: emb
                .as_ref()
                .map(|e| e.effective_dimensions(None))
                .unwrap_or(0),
            embed_profile: emb.as_ref().map(|e| e.profile_name().to_string()),
            embed_kernel: emb.as_ref().map(|e| e.kernel_mode().to_string()),
            profile: prim.as_ref().map(|e| e.profile_name().to_string()),
            profiles,
            kernels,
            device: st.holder.device_name.clone(),
            prefix_cache: prim
                .as_ref()
                .map(|e| e.config().use_prefix_cache)
                .unwrap_or(st.cfg.use_prefix_cache),
            cached_models,
            cached_embed_models,
            error: st.last_error.clone(),
        }
    }

    /// Gracefully drain in-flight GPU work, flush tokenization caches, stop any `llama-server`
    /// child, release RAM/GPU buffers (preserving persisted L2 NVMe `.mskv` files on disk),
    /// and shut down the GPU scheduler.
    pub fn close(&self) {
        let llama = {
            let mut st = self.state.write();
            st.closed = true;
            st.started = false;
            st.llama.take()
        };
        if let Some(llama) = llama {
            llama.stop();
        }
        // Drain all in-flight GPU jobs and model sync closures BEFORE clearing engines/caches.
        self.scheduler.shutdown();

        let mut st = self.state.write();
        let _ = st.holder.flush_token_caches(st.cfg.cache_dir.as_deref());
        for eng in st.holder.rerank_engines.values() {
            eng.clear_ram_caches();
        }
        st.holder.rerank_engines.clear();
        st.holder.rerank_order.clear();
        st.holder.alias_map.clear();
        st.holder.shared_doc_caches.clear();
        if let Some(emb) = st.holder.embed_engine.take() {
            emb.clear_caches();
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            st.holder.ctx = None;
        }
    }

    async fn sync_metal_locked(
        &self,
        rerank_specs: Option<Vec<String>>,
        embed_spec: Option<(String, usize)>,
        update_embed: bool,
    ) -> Result<()> {
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (rerank_specs, embed_spec, update_embed);
            Err(MetalError::UnsupportedPlatform(
                "pure-Rust Metal backend requires macOS Apple Silicon (macos/aarch64)".to_string(),
            ))
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let state = self.state.clone();
            let rx = self
                .scheduler
                .submit_callable(Priority::Interactive, move || {
                    let (cfg, existing_ctx, existing_rerank, existing_embed) = {
                        let st = state.read();
                        if st.closed {
                            return Err(MetalError::InvalidConfig(
                                "local runtime manager is closed".to_string(),
                            ));
                        }
                        (
                            st.cfg.clone(),
                            st.holder.ctx.clone(),
                            st.holder.rerank_engines.clone(),
                            st.holder.embed_engine.clone(),
                        )
                    };

                    let want_empty_rerank = rerank_specs.as_ref().is_some_and(|v| v.is_empty());
                    let want_empty_embed = update_embed && embed_spec.is_none();
                    let need_ctx = rerank_specs.as_ref().is_some_and(|v| !v.is_empty())
                        || (update_embed && embed_spec.is_some());

                    let ctx = if need_ctx {
                        match existing_ctx {
                            Some(c) => Some(c),
                            None => Some(Arc::new(MetalContext::new()?)),
                        }
                    } else {
                        existing_ctx
                    };

                    let mut next_order: Option<Vec<String>> = None;
                    let mut next_rerank: Option<HashMap<String, Arc<RerankEngine>>> = None;
                    let mut next_aliases: Option<HashMap<String, String>> = None;

                    if let Some(models) = rerank_specs {
                        let mut order = Vec::with_capacity(models.len());
                        let mut map = HashMap::with_capacity(models.len());
                        let mut aliases = HashMap::with_capacity(models.len() * 2);

                        for (idx, mid) in models.into_iter().enumerate() {
                            let alias = if idx == 0 && !cfg.alias.is_empty() {
                                cfg.alias.clone()
                            } else {
                                mid.clone()
                            };
                            if let Some(ex) = existing_rerank.get(&mid) {
                                order.push(mid.clone());
                                map.insert(mid.clone(), ex.clone());
                                aliases.insert(alias, mid.clone());
                                aliases.insert(ex.alias().to_string(), mid);
                            } else {
                                let c = ctx.as_ref().expect("MetalContext initialized").clone();
                                let ecfg = RerankEngineConfig {
                                    model_id: mid.clone(),
                                    alias: alias.clone(),
                                    profile: if idx == 0 {
                                        cfg.profile.clone()
                                    } else {
                                        "auto".to_string()
                                    },
                                    max_batch_docs: cfg.max_batch_docs,
                                    max_batch_tokens: cfg.max_batch_tokens,
                                    max_doc_tokens: cfg.max_doc_tokens,
                                    use_prefix_cache: cfg.use_prefix_cache,
                                    query_prefix_cache_max_entries: cfg
                                        .query_prefix_cache_max_entries,
                                    query_prefix_cache_max_bytes: cfg.query_prefix_cache_max_bytes,
                                    doc_token_cache_max_entries: cfg.doc_token_cache_max_entries,
                                    cache_dir: cfg.cache_dir.clone(),
                                    doc_kv_ram_bytes: cfg.doc_kv_ram_bytes,
                                    doc_kv_disk_bytes: cfg.doc_kv_disk_bytes,
                                    doc_kv_min_tokens: cfg.doc_kv_min_tokens,
                                };
                                let eng = Arc::new(RerankEngine::load(ecfg, c)?);
                                order.push(mid.clone());
                                map.insert(mid.clone(), eng);
                                aliases.insert(alias, mid);
                            }
                        }
                        next_order = Some(order);
                        next_rerank = Some(map);
                        next_aliases = Some(aliases);
                    }

                    let mut next_embed: Option<Option<Arc<EmbeddingEngine>>> = None;
                    if update_embed {
                        if let Some((emid, edims)) = embed_spec {
                            let reuse = existing_embed.as_ref().is_some_and(|e| {
                                e.model_id() == emid && e.config().default_dimensions == edims
                            });
                            if reuse {
                                next_embed = Some(existing_embed.clone());
                            } else {
                                let c = ctx.as_ref().expect("MetalContext initialized").clone();
                                let ecfg = EmbedEngineConfig {
                                    model_id: emid,
                                    default_dimensions: edims,
                                    max_batch_docs: cfg.max_batch_docs,
                                    max_batch_tokens: cfg.max_batch_tokens,
                                    max_doc_tokens: cfg.max_doc_tokens.min(8192),
                                    token_cache_max_entries: cfg.doc_token_cache_max_entries,
                                    use_prefix_cache: cfg.use_prefix_cache,
                                };
                                let eng = Arc::new(EmbeddingEngine::load(ecfg, c)?);
                                if let Some(ref dir) = cfg.cache_dir {
                                    let fp = format!(
                                        "{}:{}",
                                        eng.tokenizer_fp(),
                                        eng.config().max_doc_tokens
                                    );
                                    let path = token_cache_path(
                                        dir,
                                        "embed",
                                        eng.tokenizer_fp(),
                                        false,
                                        eng.config().max_doc_tokens,
                                    );
                                    let _ = eng.tok_cache().load_from_file(&path, &fp);
                                }
                                next_embed = Some(Some(eng));
                            }
                        } else {
                            next_embed = Some(None);
                        }
                    }

                    let mut st = state.write();
                    if st.closed {
                        return Err(MetalError::InvalidConfig(
                            "local runtime manager is closed".to_string(),
                        ));
                    }
                    if let Some(llama) = st.llama.take() {
                        llama.stop();
                    }
                    if let Some(c) = ctx {
                        st.holder.device_name = c.device_name().to_string();
                        st.holder.ctx = Some(c);
                    }
                    if let (Some(order), Some(map), Some(aliases)) =
                        (next_order, next_rerank, next_aliases)
                    {
                        st.holder.rerank_order = order;
                        st.holder.rerank_engines = map;
                        st.holder.alias_map = aliases;
                        let cache_dir = st.cfg.cache_dir.clone();
                        st.holder.reconcile_shared_doc_caches(cache_dir.as_deref());
                    }
                    if let Some(emb) = next_embed {
                        st.holder.embed_engine = emb;
                    }
                    let has_any =
                        !st.holder.rerank_engines.is_empty() || st.holder.embed_engine.is_some();
                    if has_any {
                        st.backend = Some(BackendKind::Metal);
                        st.started = true;
                        st.last_error = None;
                    } else if want_empty_rerank || want_empty_embed {
                        st.started = false;
                    }
                    Ok(())
                });
            rx.await.map_err(|_| MetalError::SchedulerShutdown)??;
            Ok(())
        }
    }
}

impl Drop for LocalRuntimeManager {
    fn drop(&mut self) {
        self.close();
    }
}
