//! High-level Apple Silicon Metal inference engines:
//! - `RerankEngine`: Causal cross-encoder reranker with two-level KV prefix caching
//!   (`static_kv` + delta-only `QueryPrefixKVCache`), shared `TokenIDCache`, 2-row FP32
//!   classifier head, exact-text deduplication, and same-query request coalescing.
//! - `EmbeddingEngine`: Causal embedding model (`Qwen3-Embedding`, `E5`, etc.) with
//!   asymmetric query/doc formatting, EOS appending, Matryoshka dimension truncation,
//!   FP32 L2 normalization, and micro-batch preemption for interactive priority scheduling.

use crate::cache::{TokenIDCache, pack_token_chunks};
use crate::config::{EmbedEngineConfig, EmbedInputType, EmbedMeta, RerankEngineConfig, RerankMeta};
use crate::error::{MetalError, Result};
use crate::kv_store::{KvStoreStats, PersistentDocKvStore, doc_kv_cache_key};
use crate::profile::{EmbeddingProfile, RerankerProfile};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokenizers::Tokenizer;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::{
    cache::{QueryPrefixKVCache, tokenizer_fingerprint},
    kv_store::{DEFAULT_DOC_KV_MIN_HIDDEN_SIZE, QuantizedDocKv},
    metal::{KvCachePrefix, MetalBuffer, MetalCausalRunner, MetalContext},
    model_loader::{
        ModelConfig, SafetensorsStore, load_tokenizer_and_specials, resolve_model_path,
    },
    profile::{detect_embedding_profile, detect_reranker_profile},
};

/// CPU-prepared rerank payload ready for GPU execution.
#[derive(Debug, Clone)]
pub struct PreparedRerank {
    pub count: usize,
    pub unique_count: usize,
    pub query: String,
    pub q_tail_ids: Vec<u32>,
    pub prefix_len: usize,
    pub unique_seqs: Vec<(usize, Vec<u32>)>,
    pub unique_doc_texts: Vec<String>,
    pub dup_groups: Vec<Vec<usize>>,
    pub doc_tokens: usize,
}

/// CPU-prepared embedding payload ready for GPU execution.
#[derive(Debug, Clone)]
pub struct PreparedEmbed {
    pub count: usize,
    pub unique_count: usize,
    pub input_type: EmbedInputType,
    pub use_static_query_kv: bool,
    pub unique_seqs: Vec<(usize, Vec<u32>)>,
    pub batches: Vec<Vec<(usize, Vec<u32>)>>,
    pub dup_groups: Vec<Vec<usize>>,
    pub prompt_tokens: usize,
}

/// Result of a potentially preemptible embedding execution step.
pub enum EmbedStepResult {
    Completed {
        vectors: Vec<Vec<f32>>,
        meta: EmbedMeta,
    },
    Yielded {
        next_batch_idx: usize,
        partial_vectors: Vec<Option<Vec<f32>>>,
    },
}

/// Pure-Rust Apple Silicon Metal causal reranker engine.
pub struct RerankEngine {
    cfg: RerankEngineConfig,
    profile: RerankerProfile,
    tokenizer: Tokenizer,
    tokenizer_fp: String,
    pos_id: u32,
    neg_id: u32,
    system_prefix_ids: Vec<u32>,
    doc_suffix_ids: Vec<u32>,
    doc_tok_lru: RwLock<Arc<TokenIDCache>>,
    doc_kv_store: Option<Arc<PersistentDocKvStore>>,
    load_ms: f64,
    device_name: String,

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    runner: MetalCausalRunner,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    cls_weight: MetalBuffer,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    static_kv: Option<KvCachePrefix>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    query_kv_lru: QueryPrefixKVCache<KvCachePrefix>,
}

impl RerankEngine {
    /// Load a Hugging Face safetensors reranker onto the shared Metal GPU context.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn load(cfg: RerankEngineConfig, ctx: Arc<MetalContext>) -> Result<Self> {
        let t0 = Instant::now();
        let model_dir = resolve_model_path(&cfg.model_id)?;
        let model_cfg = ModelConfig::load_from_dir(&model_dir)?;
        let (tokenizer, specials) = load_tokenizer_and_specials(&model_dir, &model_cfg)?;
        let tokenizer_fp = tokenizer_fingerprint(
            &tokenizer,
            Some(specials.pad_id),
            specials.eos_id,
            specials.bos_id,
        );

        let profile = detect_reranker_profile(&cfg.model_id, &model_cfg.model_type, &cfg.profile)?;
        let (pos_id, neg_id) =
            resolve_label_tokens(&tokenizer, &cfg.model_id, profile.label_pairs)?;

        let store = SafetensorsStore::open_dir(&model_dir)?;
        let cls_head_f32 = store.extract_binary_head(&model_cfg, pos_id, neg_id)?;
        let cls_weight = ctx.buffer_from_slice(&cls_head_f32)?;

        let runner = MetalCausalRunner::load(ctx.clone(), &model_cfg, &store)?;
        let system_prefix_ids = encode_single(&tokenizer, profile.system_prefix)?;
        let doc_suffix_ids = encode_single(&tokenizer, profile.doc_suffix)?;

        let static_kv = if cfg.use_prefix_cache && !system_prefix_ids.is_empty() {
            Some(runner.prefill_kv_w8a16(&system_prefix_ids, None)?)
        } else {
            None
        };

        let doc_tok_lru = Arc::new(TokenIDCache::new(cfg.doc_token_cache_max_entries));
        let doc_kv_store = if profile.doc_first {
            let disk_dir = cfg.cache_dir.as_ref().map(|d| d.join("doc_kv"));
            match PersistentDocKvStore::new(cfg.doc_kv_ram_bytes, disk_dir, cfg.doc_kv_disk_bytes) {
                Ok(store) => Some(Arc::new(store)),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to initialize persistent doc KV store; using RAM-only store");
                    PersistentDocKvStore::new(cfg.doc_kv_ram_bytes, None, 0)
                        .ok()
                        .map(Arc::new)
                }
            }
        } else {
            None
        };
        let query_kv_lru = QueryPrefixKVCache::new(
            cfg.query_prefix_cache_max_entries,
            cfg.query_prefix_cache_max_bytes,
        );

        let device_name = ctx.device_name().to_string();
        let mut engine = Self {
            cfg,
            profile,
            tokenizer,
            tokenizer_fp,
            pos_id,
            neg_id,
            system_prefix_ids,
            doc_suffix_ids,
            doc_tok_lru: RwLock::new(doc_tok_lru),
            doc_kv_store,
            load_ms: 0.0,
            device_name,
            runner,
            cls_weight,
            static_kv,
            query_kv_lru,
        };

        // Warm up GPU pipelines across multi-doc (M>=64), medium (32<=M<64), and 1-doc (M<32) regimes.
        let warm_multi: Vec<String> = (0..8)
            .map(|i| {
                let rep = "passage tokens for metal pipeline compilation ".repeat(1 + (i % 4));
                format!("warmup doc {i} {rep}")
            })
            .collect();
        let p_multi = engine.prepare("warmup query", &warm_multi)?;
        let _ = engine.score_prepared(&p_multi)?;

        let warm_med = vec![
            "warmup medium document alpha beta gamma delta".to_string(),
            "warmup medium document epsilon zeta eta theta".to_string(),
        ];
        let p_med = engine.prepare("warmup query", &warm_med)?;
        let _ = engine.score_prepared(&p_med)?;

        let warm_one = vec!["warmup document one".to_string()];
        let p_one = engine.prepare("warmup query", &warm_one)?;
        let _ = engine.score_prepared(&p_one)?;

        engine.query_kv_lru.clear();
        engine.doc_tok_lru.read().clear();
        engine.load_ms = t0.elapsed().as_secs_f64() * 1000.0;

        tracing::info!(
            model = %engine.cfg.model_id,
            profile = engine.profile.name,
            kernel = engine.kernel_mode(),
            pos_id = engine.pos_id,
            neg_id = engine.neg_id,
            load_ms = engine.load_ms,
            "loaded pure-Rust Metal RerankEngine"
        );
        Ok(engine)
    }

    pub fn config(&self) -> &RerankEngineConfig {
        &self.cfg
    }

    pub fn model_id(&self) -> &str {
        &self.cfg.model_id
    }

    pub fn alias(&self) -> &str {
        &self.cfg.alias
    }

    pub fn profile(&self) -> RerankerProfile {
        self.profile
    }

    pub fn profile_name(&self) -> &'static str {
        self.profile.name
    }

    pub fn pos_neg_ids(&self) -> (u32, u32) {
        (self.pos_id, self.neg_id)
    }

    pub fn load_ms(&self) -> f64 {
        self.load_ms
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn kernel_mode(&self) -> &'static str {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.runner.kernel_mode.as_str()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            "unsupported"
        }
    }

    pub fn doc_cache_signature(&self) -> (String, bool, usize) {
        (
            self.tokenizer_fp.clone(),
            self.profile.leading_space_doc,
            self.cfg.max_doc_tokens,
        )
    }

    pub fn doc_tok_cache(&self) -> Arc<TokenIDCache> {
        self.doc_tok_lru.read().clone()
    }

    pub fn attach_shared_doc_tok_cache(&self, shared: Arc<TokenIDCache>) {
        *self.doc_tok_lru.write() = shared;
    }

    pub fn clear_caches(&self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.query_kv_lru.clear();
        self.doc_tok_lru.read().clear();
        if let Some(ref store) = self.doc_kv_store {
            store.clear();
        }
    }

    /// Clear only in-memory RAM caches (preserving persisted L2 NVMe Doc-KV snapshots across restarts).
    pub fn clear_ram_caches(&self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        self.query_kv_lru.clear();
        self.doc_tok_lru.read().clear();
        if let Some(ref store) = self.doc_kv_store {
            store.clear_ram_only();
        }
    }

    pub fn doc_kv_stats(&self) -> Option<KvStoreStats> {
        self.doc_kv_store.as_ref().map(|s| s.stats())
    }

    /// Speculatively warm L1 RAM from L2 NVMe for Document-First candidates before scoring.
    /// No-op for standard Query-First models.
    pub fn prefetch_doc_kv(&self, docs: &[String]) -> usize {
        if !self.profile.doc_first || docs.is_empty() {
            return 0;
        }
        let Some(ref store) = self.doc_kv_store else {
            return 0;
        };
        let keys: Vec<String> = docs
            .iter()
            .map(|d| {
                doc_kv_cache_key(
                    &self.cfg.model_id,
                    self.profile.name,
                    self.cfg.max_doc_tokens,
                    d,
                )
            })
            .collect();
        store.prefetch_from_disk(&keys)
    }

    /// Evict L1 RAM entries in the Document-KV store while keeping L2 NVMe snapshots intact.
    pub fn clear_doc_kv_ram_only(&self) {
        if let Some(ref store) = self.doc_kv_store {
            store.clear_ram_only();
        }
    }

    pub fn cached_query_kv_count(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.query_kv_lru.len()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn cached_query_kv_bytes(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.query_kv_lru.total_bytes()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn query_kv_hits(&self) -> u64 {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.query_kv_lru.hits()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn query_kv_misses(&self) -> u64 {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.query_kv_lru.misses()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn static_kv_bytes(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            use crate::cache::ByteSized;
            self.static_kv.as_ref().map(|s| s.byte_size()).unwrap_or(0)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn has_cached_query_kv(&self, query: &str) -> bool {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            !self.profile.doc_first
                && self.cfg.use_prefix_cache
                && self.query_kv_lru.contains(query)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = query;
            false
        }
    }

    pub fn encode_query_tail(&self, query: &str) -> Result<Vec<u32>> {
        if self.profile.doc_first {
            // In Doc-First layout, query follows the document: `\n<Query>: <query><doc_suffix>`.
            let mut q_text =
                String::with_capacity(self.profile.query_doc_sep.len() + query.len() + 2);
            q_text.push_str(self.profile.query_doc_sep);
            if self.profile.leading_space_query {
                q_text.push(' ');
            }
            q_text.push_str(query);
            let mut ids = encode_single(&self.tokenizer, &q_text)?;
            ids.extend_from_slice(&self.doc_suffix_ids);
            return Ok(ids);
        }
        let mut q_text = String::with_capacity(query.len() + self.profile.query_doc_sep.len() + 2);
        if self.profile.leading_space_query {
            q_text.push(' ');
        }
        q_text.push_str(query);
        q_text.push_str(self.profile.query_doc_sep);
        encode_single(&self.tokenizer, &q_text)
    }

    /// Precompute ONLY the delta `q_tail` KV for `query` and store in `QueryPrefixKVCache`.
    /// Returns `true` if prewarm executed on GPU, `false` if already cached or skipped.
    pub fn prewarm_query_kv(&self, query: &str, q_tail_ids: Option<&[u32]>) -> Result<bool> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            if self.profile.doc_first || !self.cfg.use_prefix_cache || query.is_empty() {
                return Ok(false);
            }
            if self.query_kv_lru.get(query).is_some() {
                return Ok(false);
            }
            let owned_tail;
            let tail = match q_tail_ids {
                Some(ids) => ids,
                None => {
                    owned_tail = self.encode_query_tail(query)?;
                    &owned_tail
                }
            };
            let _ = self.get_or_prefill_delta_kv(query, tail)?;
            Ok(true)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (query, q_tail_ids);
            Err(MetalError::UnsupportedPlatform(
                "Metal rerank engine requires macOS Apple Silicon".to_string(),
            ))
        }
    }

    /// CPU-side exact-text deduplication and LRU + parallel batch tokenization.
    pub fn prepare(&self, query: &str, documents: &[String]) -> Result<PreparedRerank> {
        if documents.is_empty() {
            return Ok(PreparedRerank {
                count: 0,
                unique_count: 0,
                query: query.to_string(),
                q_tail_ids: Vec::new(),
                prefix_len: 0,
                unique_seqs: Vec::new(),
                unique_doc_texts: Vec::new(),
                dup_groups: Vec::new(),
                doc_tokens: 0,
            });
        }

        let mut text_to_uid: HashMap<&str, usize> = HashMap::with_capacity(documents.len());
        let mut unique_docs: Vec<&str> = Vec::with_capacity(documents.len());
        let mut dup_groups: Vec<Vec<usize>> = Vec::with_capacity(documents.len());

        for (idx, doc) in documents.iter().enumerate() {
            if let Some(&uid) = text_to_uid.get(doc.as_str()) {
                dup_groups[uid].push(idx);
            } else {
                let uid = unique_docs.len();
                text_to_uid.insert(doc.as_str(), uid);
                unique_docs.push(doc.as_str());
                dup_groups.push(vec![idx]);
            }
        }

        let q_tail_ids = self.encode_query_tail(query)?;
        let prefix_len = self.system_prefix_ids.len() + q_tail_ids.len();

        let tok_cache = self.doc_tok_lru.read().clone();
        let mut doc_ids_all: Vec<Option<Arc<Vec<u32>>>> = vec![None; unique_docs.len()];
        let mut miss_uids: Vec<usize> = Vec::new();
        let mut miss_texts: Vec<String> = Vec::new();

        for (uid, &doc) in unique_docs.iter().enumerate() {
            if let Some(cached) = tok_cache.get(doc) {
                doc_ids_all[uid] = Some(cached);
            } else {
                miss_uids.push(uid);
                if self.profile.leading_space_doc {
                    let mut s = String::with_capacity(doc.len() + 1);
                    s.push(' ');
                    s.push_str(doc);
                    miss_texts.push(s);
                } else {
                    miss_texts.push(doc.to_string());
                }
            }
        }

        if !miss_texts.is_empty() {
            let encoded = encode_batch(&self.tokenizer, &miss_texts)?;
            let mut to_cache = Vec::with_capacity(miss_uids.len());
            for (uid, mut ids) in miss_uids.into_iter().zip(encoded) {
                if self.cfg.max_doc_tokens > 0 && ids.len() > self.cfg.max_doc_tokens {
                    ids.truncate(self.cfg.max_doc_tokens);
                }
                let arc_ids = Arc::new(ids);
                doc_ids_all[uid] = Some(arc_ids.clone());
                to_cache.push((unique_docs[uid].to_string(), arc_ids));
            }
            tok_cache.put_many(to_cache);
        }

        let mut unique_seqs = Vec::with_capacity(unique_docs.len());
        let mut total_doc_tokens = 0usize;

        if self.profile.doc_first {
            // Doc-First layout: `unique_seqs` stores raw doc token IDs so heavy long
            // documents can hit/populate `PersistentDocKvStore` independently of query.
            for (uid, opt_ids) in doc_ids_all.into_iter().enumerate() {
                let doc_ids = opt_ids.expect("all unique doc token IDs populated");
                total_doc_tokens += doc_ids.len() + q_tail_ids.len();
                unique_seqs.push((uid, (*doc_ids).clone()));
            }
            let unique_doc_texts: Vec<String> =
                unique_docs.into_iter().map(str::to_string).collect();
            return Ok(PreparedRerank {
                count: documents.len(),
                unique_count: unique_doc_texts.len(),
                query: query.to_string(),
                q_tail_ids,
                prefix_len: if self.cfg.use_prefix_cache {
                    self.system_prefix_ids.len()
                } else {
                    0
                },
                unique_seqs,
                unique_doc_texts,
                dup_groups,
                doc_tokens: total_doc_tokens,
            });
        }

        for (uid, opt_ids) in doc_ids_all.into_iter().enumerate() {
            let doc_ids = opt_ids.expect("all unique doc token IDs populated");
            let seq = if self.cfg.use_prefix_cache {
                let mut v = Vec::with_capacity(doc_ids.len() + self.doc_suffix_ids.len());
                v.extend_from_slice(&doc_ids);
                v.extend_from_slice(&self.doc_suffix_ids);
                v
            } else {
                let mut v =
                    Vec::with_capacity(prefix_len + doc_ids.len() + self.doc_suffix_ids.len());
                v.extend_from_slice(&self.system_prefix_ids);
                v.extend_from_slice(&q_tail_ids);
                v.extend_from_slice(&doc_ids);
                v.extend_from_slice(&self.doc_suffix_ids);
                v
            };
            total_doc_tokens += seq.len();
            unique_seqs.push((uid, seq));
        }

        Ok(PreparedRerank {
            count: documents.len(),
            unique_count: unique_docs.len(),
            query: query.to_string(),
            q_tail_ids,
            prefix_len: if self.cfg.use_prefix_cache {
                prefix_len
            } else {
                0
            },
            unique_seqs,
            unique_doc_texts: Vec::new(),
            dup_groups,
            doc_tokens: total_doc_tokens,
        })
    }

    /// Execute GPU forward pass for one prepared rerank request.
    pub fn score_prepared(&self, prepared: &PreparedRerank) -> Result<(Vec<f64>, RerankMeta)> {
        let t0 = Instant::now();
        if prepared.count == 0 {
            return Ok((
                Vec::new(),
                RerankMeta {
                    kernel: self.kernel_mode().to_string(),
                    coalesced_requests: 1,
                    ..Default::default()
                },
            ));
        }

        let (scores_by_uid, batch_count) = if self.profile.doc_first {
            self.score_doc_first(
                &prepared.unique_seqs,
                &prepared.unique_doc_texts,
                &prepared.q_tail_ids,
            )?
        } else {
            self.score_unique_sequences(
                &prepared.unique_seqs,
                &prepared.query,
                &prepared.q_tail_ids,
            )?
        };
        let mut scores = vec![0.0f64; prepared.count];
        for (uid, score) in scores_by_uid {
            for &orig_idx in &prepared.dup_groups[uid] {
                scores[orig_idx] = score;
            }
        }
        let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        Ok((
            scores,
            RerankMeta {
                batches: batch_count,
                prefix_tokens: prepared.prefix_len,
                doc_tokens: prepared.doc_tokens,
                dedup_saved: prepared.count.saturating_sub(prepared.unique_count),
                gpu_ms,
                kernel: self.kernel_mode().to_string(),
                coalesced_requests: 1,
            },
        ))
    }

    /// Score multiple queued requests sharing the exact same query in ONE joint GPU pass.
    pub fn score_coalesced_same_query(
        &self,
        prepared_list: &[PreparedRerank],
    ) -> Result<Vec<(Vec<f64>, RerankMeta)>> {
        if prepared_list.len() == 1 {
            return Ok(vec![self.score_prepared(&prepared_list[0])?]);
        }
        if self.profile.doc_first {
            return prepared_list
                .iter()
                .map(|p| self.score_prepared(p))
                .collect();
        }
        let t0 = Instant::now();
        // Pick query_tail from the first non-empty request so a coalesced 0-doc request
        // never zeroes out the shared delta query KV prefix.
        let Some(anchor) = prepared_list.iter().find(|p| p.count > 0) else {
            return Ok(prepared_list
                .iter()
                .map(|p| {
                    (
                        Vec::new(),
                        RerankMeta {
                            batches: 0,
                            prefix_tokens: p.prefix_len,
                            doc_tokens: 0,
                            dedup_saved: 0,
                            gpu_ms: 0.0,
                            kernel: self.kernel_mode().to_string(),
                            coalesced_requests: prepared_list.len(),
                        },
                    )
                })
                .collect());
        };
        let mut flat_seqs: Vec<(usize, Vec<u32>)> = Vec::new();
        let mut flat_meta: Vec<(usize, usize)> = Vec::new();

        for (req_idx, prep) in prepared_list.iter().enumerate() {
            for (uid, seq) in &prep.unique_seqs {
                let flat_id = flat_seqs.len();
                flat_seqs.push((flat_id, seq.clone()));
                flat_meta.push((req_idx, *uid));
            }
        }

        let (scores_by_flat, batch_count) =
            self.score_unique_sequences(&flat_seqs, &anchor.query, &anchor.q_tail_ids)?;

        let mut per_req_scores: Vec<Vec<f64>> = prepared_list
            .iter()
            .map(|p| vec![0.0f64; p.count])
            .collect();
        for (flat_id, score) in scores_by_flat {
            let (req_idx, uid) = flat_meta[flat_id];
            for &orig_idx in &prepared_list[req_idx].dup_groups[uid] {
                per_req_scores[req_idx][orig_idx] = score;
            }
        }

        let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        let coalesced = prepared_list.len();
        let mut outputs = Vec::with_capacity(coalesced);
        for (req_idx, prep) in prepared_list.iter().enumerate() {
            outputs.push((
                std::mem::take(&mut per_req_scores[req_idx]),
                RerankMeta {
                    batches: batch_count,
                    prefix_tokens: prep.prefix_len,
                    doc_tokens: prep.doc_tokens,
                    dedup_saved: prep.count.saturating_sub(prep.unique_count),
                    gpu_ms,
                    kernel: self.kernel_mode().to_string(),
                    coalesced_requests: coalesced,
                },
            ));
        }
        Ok(outputs)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn get_or_prefill_delta_kv(
        &self,
        query: &str,
        q_tail_ids: &[u32],
    ) -> Result<Option<Arc<KvCachePrefix>>> {
        if !self.cfg.use_prefix_cache || q_tail_ids.is_empty() {
            return Ok(None);
        }
        if let Some(hit) = self.query_kv_lru.get(query) {
            return Ok(Some(hit));
        }
        let delta = Arc::new(
            self.runner
                .prefill_kv_w8a16(q_tail_ids, self.static_kv.as_ref())?,
        );
        self.query_kv_lru.put(query.to_string(), delta.clone());
        Ok(Some(delta))
    }

    fn score_unique_sequences(
        &self,
        unique_seqs: &[(usize, Vec<u32>)],
        query: &str,
        q_tail_ids: &[u32],
    ) -> Result<(HashMap<usize, f64>, usize)> {
        if unique_seqs.is_empty() {
            return Ok((HashMap::new(), 0));
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let delta_kv = if self.cfg.use_prefix_cache {
                self.get_or_prefill_delta_kv(query, q_tail_ids)?
            } else {
                None
            };
            let static_ref = if self.cfg.use_prefix_cache {
                self.static_kv.as_ref()
            } else {
                None
            };

            let pack_limit = self
                .runner
                .recommended_pack_limit(self.cfg.max_batch_tokens);
            let chunks = pack_token_chunks(unique_seqs, pack_limit);
            let batch_count = chunks.len();
            let mut out_map = HashMap::with_capacity(unique_seqs.len());

            for chunk in &chunks {
                let (uids, probs) = self.runner.forward_chunk_rerank_probs(
                    chunk,
                    static_ref,
                    delta_kv.as_deref(),
                    &self.cls_weight,
                    self.cfg.max_batch_docs.max(64),
                    self.cfg.max_batch_tokens,
                )?;
                for (uid, p) in uids.into_iter().zip(probs) {
                    out_map.insert(uid, p);
                }
            }
            Ok((out_map, batch_count))
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (query, q_tail_ids);
            Err(MetalError::UnsupportedPlatform(
                "Metal rerank engine requires macOS Apple Silicon".to_string(),
            ))
        }
    }

    /// Document-First scoring path (`System -> Document -> Query -> Suffix`) backed by
    /// bounded INT8 group-64 L1 RAM + L2 NVMe `PersistentDocKvStore` for heavy models
    /// (`hidden_size >= 2048`) and long documents (`>= doc_kv_min_tokens`).
    ///
    /// - Looks up all cacheable long documents in parallel across threads (overlapping NVMe reads).
    /// - Evaluates ALL cached/computed heterogeneous-length documents in batched single-pass
    ///   Metal command buffers (`forward_batched_doc_first_probs`), dequantizing INT8->BF16 on GPU
    ///   and sweeping model weights ONCE per batch instead of once per document.
    fn score_doc_first(
        &self,
        unique_docs: &[(usize, Vec<u32>)],
        unique_doc_texts: &[String],
        query_suffix_ids: &[u32],
    ) -> Result<(HashMap<usize, f64>, usize)> {
        if unique_docs.is_empty() {
            return Ok((HashMap::new(), 0));
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            const MAX_DOC_KV_TOKENS_PER_BATCH: usize = 16_384;

            let static_ref = if self.cfg.use_prefix_cache {
                self.static_kv.as_ref()
            } else {
                None
            };
            let heavy_model = self.runner.hidden_size >= DEFAULT_DOC_KV_MIN_HIDDEN_SIZE;
            let min_toks = self.cfg.doc_kv_min_tokens.max(1);
            let mut out_map = HashMap::with_capacity(unique_docs.len());
            let mut short_seqs: Vec<(usize, Vec<u32>)> = Vec::new();
            let mut cacheable: Vec<(usize, &[u32], String)> = Vec::new();
            let mut batch_count = 0usize;

            for (uid, doc_ids) in unique_docs {
                let can_cache = self.cfg.use_prefix_cache
                    && heavy_model
                    && doc_ids.len() >= min_toks
                    && self.doc_kv_store.is_some();

                if can_cache {
                    let doc_text = unique_doc_texts.get(*uid).map(String::as_str).unwrap_or("");
                    let key = doc_kv_cache_key(
                        &self.cfg.model_id,
                        self.profile.name,
                        self.cfg.max_doc_tokens,
                        doc_text,
                    );
                    cacheable.push((*uid, doc_ids.as_slice(), key));
                } else {
                    // Short documents or small models: direct packed NAX W8A8 is faster than KV IO.
                    let mut seq = Vec::with_capacity(
                        (if static_ref.is_some() {
                            0
                        } else {
                            self.system_prefix_ids.len()
                        }) + doc_ids.len()
                            + query_suffix_ids.len(),
                    );
                    if static_ref.is_none() {
                        seq.extend_from_slice(&self.system_prefix_ids);
                    }
                    seq.extend_from_slice(doc_ids);
                    seq.extend_from_slice(query_suffix_ids);
                    short_seqs.push((*uid, seq));
                }
            }

            if !cacheable.is_empty()
                && let Some(ref store) = self.doc_kv_store
            {
                let keys: Vec<String> = cacheable.iter().map(|(_, _, k)| k.clone()).collect();
                let lookups = store.get_many(&keys);
                let mut ready: Vec<(usize, Arc<QuantizedDocKv>)> =
                    Vec::with_capacity(cacheable.len());

                for ((uid, doc_ids, key), hit) in cacheable.into_iter().zip(lookups) {
                    let quantized = if let Some(q) = hit {
                        q
                    } else {
                        let computed = self.runner.prefill_kv_w8a16(doc_ids, static_ref)?;
                        let q = Arc::new(
                            computed.to_quantized_i8(self.runner.n_kv_heads, self.runner.head_dim),
                        );
                        store.put(key, q.clone());
                        q
                    };
                    ready.push((uid, quantized));
                }

                // Sort by cached doc length to minimize max_l_k attention buffer padding per chunk.
                ready.sort_by_key(|(_, kv)| kv.seq_len);

                let max_docs = self.cfg.max_batch_docs.max(1);
                let l_q = query_suffix_ids.len().max(1);
                let max_docs_by_toks = (self.cfg.max_batch_tokens / l_q).max(1);
                let chunk_doc_cap = max_docs.min(max_docs_by_toks);

                let mut start = 0usize;
                while start < ready.len() {
                    let mut end = start;
                    let mut sum_doc_toks = 0usize;
                    while end < ready.len() && (end - start) < chunk_doc_cap {
                        let d_len = ready[end].1.seq_len;
                        if end > start && sum_doc_toks + d_len > MAX_DOC_KV_TOKENS_PER_BATCH {
                            break;
                        }
                        sum_doc_toks += d_len;
                        end += 1;
                    }

                    let slice = &ready[start..end];
                    let kv_refs: Vec<&QuantizedDocKv> =
                        slice.iter().map(|(_, q)| q.as_ref()).collect();
                    let probs = self.runner.forward_batched_doc_first_probs(
                        &kv_refs,
                        query_suffix_ids,
                        static_ref,
                        &self.cls_weight,
                    )?;
                    batch_count += 1;
                    for ((uid, _), p) in slice.iter().zip(probs) {
                        out_map.insert(*uid, p);
                    }
                    start = end;
                }
            }

            if !short_seqs.is_empty() {
                let pack_limit = self
                    .runner
                    .recommended_pack_limit(self.cfg.max_batch_tokens);
                let chunks = pack_token_chunks(&short_seqs, pack_limit);
                batch_count += chunks.len();
                for chunk in &chunks {
                    let (uids, probs) = self.runner.forward_chunk_rerank_probs(
                        chunk,
                        static_ref,
                        None,
                        &self.cls_weight,
                        self.cfg.max_batch_docs.max(64),
                        self.cfg.max_batch_tokens,
                    )?;
                    for (id, p) in uids.into_iter().zip(probs) {
                        out_map.insert(id, p);
                    }
                }
            }

            Ok((out_map, batch_count))
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (unique_doc_texts, query_suffix_ids);
            Err(MetalError::UnsupportedPlatform(
                "Metal rerank engine requires macOS Apple Silicon".to_string(),
            ))
        }
    }
}

/// Pure-Rust Apple Silicon Metal causal embedding engine (`Qwen3-Embedding`, `E5`, etc.).
pub struct EmbeddingEngine {
    cfg: EmbedEngineConfig,
    profile: EmbeddingProfile,
    tokenizer: Tokenizer,
    tokenizer_fp: String,
    pad_id: u32,
    eos_id: Option<u32>,
    native_dimensions: usize,
    static_query_prefix_has_space: bool,
    static_query_prefix_len: usize,
    tok_lru: TokenIDCache,
    load_ms: f64,
    device_name: String,

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    runner: MetalCausalRunner,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    static_query_kv: Option<KvCachePrefix>,
}

impl EmbeddingEngine {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn load(cfg: EmbedEngineConfig, ctx: Arc<MetalContext>) -> Result<Self> {
        let t0 = Instant::now();
        let model_dir = resolve_model_path(&cfg.model_id)?;
        let model_cfg = ModelConfig::load_from_dir(&model_dir)?;
        let (tokenizer, specials) = load_tokenizer_and_specials(&model_dir, &model_cfg)?;
        let tokenizer_fp = tokenizer_fingerprint(
            &tokenizer,
            Some(specials.pad_id),
            specials.eos_id,
            specials.bos_id,
        );
        let profile = detect_embedding_profile(&cfg.model_id, &model_cfg.model_type);
        let store = SafetensorsStore::open_dir(&model_dir)?;
        let runner = MetalCausalRunner::load(ctx.clone(), &model_cfg, &store)?;
        let native_dimensions = model_cfg.hidden_size;
        let device_name = ctx.device_name().to_string();

        // Precompute static query_prefix KV (e.g. 18 tokens for Qwen3-Embedding / E5) ONLY
        // when BPE boundary split is verified bit-exact against full-string tokenization.
        let mut static_query_prefix_has_space = false;
        let mut static_query_prefix_len = 0usize;
        let mut static_query_kv = None;
        if cfg.use_prefix_cache && !profile.query_prefix.is_empty() {
            let prefix_base = profile.query_prefix.trim_end_matches(' ');
            let has_space = prefix_base.len() < profile.query_prefix.len();
            if let Ok(prefix_ids) = encode_single(&tokenizer, prefix_base)
                && !prefix_ids.is_empty()
                && verify_bpe_prefix_split(&tokenizer, prefix_base, has_space, &prefix_ids)
            {
                static_query_prefix_has_space = has_space;
                static_query_prefix_len = prefix_ids.len();
                static_query_kv = Some(runner.prefill_kv_w8a16(&prefix_ids, None)?);
            }
        }

        let mut engine = Self {
            tok_lru: TokenIDCache::new(cfg.token_cache_max_entries),
            cfg,
            profile,
            tokenizer,
            tokenizer_fp,
            pad_id: specials.pad_id,
            eos_id: specials.eos_id,
            native_dimensions,
            static_query_prefix_has_space,
            static_query_prefix_len,
            load_ms: 0.0,
            device_name,
            runner,
            static_query_kv,
        };

        // Warm up both single-query W8A16 and multi-doc packed W8A8/SDPA pipelines.
        let warm_q = engine.prepare(
            &["warmup embedding query".to_string()],
            EmbedInputType::Query,
        )?;
        let _ = engine.embed_prepared(&warm_q, None, None, 0, None)?;
        let warm_docs: Vec<String> = (0..8)
            .map(|i| {
                let rep = "passage tokens for metal embedding pipeline ".repeat(1 + (i % 4));
                format!("warmup embedding doc {i} {rep}")
            })
            .collect();
        let warm_d = engine.prepare(&warm_docs, EmbedInputType::Document)?;
        let _ = engine.embed_prepared(&warm_d, None, None, 0, None)?;

        engine.tok_lru.clear();
        engine.load_ms = t0.elapsed().as_secs_f64() * 1000.0;

        tracing::info!(
            model = %engine.cfg.model_id,
            profile = engine.profile.name,
            dims = engine.effective_dimensions(None),
            kernel = engine.kernel_mode(),
            load_ms = engine.load_ms,
            "loaded pure-Rust Metal EmbeddingEngine"
        );
        Ok(engine)
    }

    pub fn config(&self) -> &EmbedEngineConfig {
        &self.cfg
    }

    pub fn model_id(&self) -> &str {
        &self.cfg.model_id
    }

    pub fn profile(&self) -> EmbeddingProfile {
        self.profile
    }

    pub fn profile_name(&self) -> &'static str {
        self.profile.name
    }

    pub fn native_dimensions(&self) -> usize {
        self.native_dimensions
    }

    pub fn effective_dimensions(&self, requested: Option<usize>) -> usize {
        let mut dims = requested.unwrap_or(0);
        if dims == 0 {
            dims = self.cfg.default_dimensions;
        }
        if dims > 0 && self.native_dimensions > 0 {
            dims.min(self.native_dimensions)
        } else if dims > 0 {
            dims
        } else {
            self.native_dimensions
        }
    }

    pub fn load_ms(&self) -> f64 {
        self.load_ms
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn kernel_mode(&self) -> &'static str {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.runner.kernel_mode.as_str()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            "unsupported"
        }
    }

    pub fn clear_caches(&self) {
        self.tok_lru.clear();
    }

    pub fn tok_cache(&self) -> &TokenIDCache {
        &self.tok_lru
    }

    pub fn tokenizer_fp(&self) -> &str {
        &self.tokenizer_fp
    }

    pub fn has_static_query_kv(&self) -> bool {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.static_query_kv.is_some()
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            false
        }
    }

    pub fn static_query_kv_bytes(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            use crate::cache::ByteSized;
            self.static_query_kv
                .as_ref()
                .map(|s| s.byte_size())
                .unwrap_or(0)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            0
        }
    }

    pub fn static_query_prefix_len(&self) -> usize {
        self.static_query_prefix_len
    }

    fn format_text(&self, text: &str, input_type: EmbedInputType) -> String {
        match input_type {
            EmbedInputType::Query
                if !self.profile.query_prefix.is_empty() && !text.starts_with("Instruct:") =>
            {
                let mut s = String::with_capacity(self.profile.query_prefix.len() + text.len());
                s.push_str(self.profile.query_prefix);
                s.push_str(text);
                s
            }
            EmbedInputType::Document if !self.profile.doc_prefix.is_empty() => {
                let mut s = String::with_capacity(self.profile.doc_prefix.len() + text.len());
                s.push_str(self.profile.doc_prefix);
                s.push_str(text);
                s
            }
            _ => text.to_string(),
        }
    }

    /// CPU-side asymmetric formatting, exact-text deduplication, LRU + parallel batch tokenization,
    /// static query prefix KV stripping, EOS appending, and length-packed chunking.
    pub fn prepare(&self, texts: &[String], input_type: EmbedInputType) -> Result<PreparedEmbed> {
        if texts.is_empty() {
            return Ok(PreparedEmbed {
                count: 0,
                unique_count: 0,
                input_type,
                use_static_query_kv: false,
                unique_seqs: Vec::new(),
                batches: Vec::new(),
                dup_groups: Vec::new(),
                prompt_tokens: 0,
            });
        }

        // Use precomputed static query_prefix KV whenever all queries in the batch share
        // the standard instruction prefix and have a clean BPE boundary.
        let use_static_query_kv = input_type == EmbedInputType::Query
            && self.has_static_query_kv()
            && texts.iter().all(|t| {
                !t.is_empty()
                    && !t.starts_with("Instruct:")
                    && !t.chars().next().is_some_and(char::is_whitespace)
            });

        let formatted: Vec<String> = if use_static_query_kv {
            texts
                .iter()
                .map(|t| {
                    if self.static_query_prefix_has_space {
                        let mut s = String::with_capacity(t.len() + 1);
                        s.push(' ');
                        s.push_str(t);
                        s
                    } else {
                        t.clone()
                    }
                })
                .collect()
        } else {
            texts
                .iter()
                .map(|t| self.format_text(t, input_type))
                .collect()
        };

        let mut text_to_uid: HashMap<&str, usize> = HashMap::with_capacity(formatted.len());
        let mut unique_texts: Vec<&str> = Vec::with_capacity(formatted.len());
        let mut dup_groups: Vec<Vec<usize>> = Vec::with_capacity(formatted.len());

        for (idx, text) in formatted.iter().enumerate() {
            if let Some(&uid) = text_to_uid.get(text.as_str()) {
                dup_groups[uid].push(idx);
            } else {
                let uid = unique_texts.len();
                text_to_uid.insert(text.as_str(), uid);
                unique_texts.push(text.as_str());
                dup_groups.push(vec![idx]);
            }
        }

        let mut tok_lists: Vec<Option<Arc<Vec<u32>>>> = vec![None; unique_texts.len()];
        let mut miss_uids: Vec<usize> = Vec::new();
        let mut miss_texts: Vec<String> = Vec::new();
        let max_tail_tokens = if use_static_query_kv && self.cfg.max_doc_tokens > 0 {
            self.cfg
                .max_doc_tokens
                .saturating_sub(self.static_query_prefix_len)
                .max(1)
        } else {
            self.cfg.max_doc_tokens
        };

        // Namespace static-query-KV token cache keys separately from document keys so
        // different truncation budgets (`max_doc_tokens - static_query_prefix_len` vs
        // `max_doc_tokens`) can never collide on identical strings.
        let cache_key_for = |text: &str| -> String {
            if use_static_query_kv {
                let mut k = String::with_capacity(5 + text.len());
                k.push_str("\0qkv\0");
                k.push_str(text);
                k
            } else {
                text.to_string()
            }
        };

        for (uid, &text) in unique_texts.iter().enumerate() {
            let ck = cache_key_for(text);
            if let Some(cached) = self.tok_lru.get(&ck) {
                tok_lists[uid] = Some(cached);
            } else {
                miss_uids.push(uid);
                miss_texts.push(text.to_string());
            }
        }

        if !miss_texts.is_empty() {
            let encoded = encode_batch(&self.tokenizer, &miss_texts)?;
            let mut to_cache = Vec::with_capacity(miss_uids.len());
            for (uid, mut ids) in miss_uids.into_iter().zip(encoded) {
                if ids.is_empty() {
                    ids.push(self.pad_id);
                }
                if max_tail_tokens > 0 && ids.len() > max_tail_tokens {
                    ids.truncate(max_tail_tokens);
                }
                if self.profile.append_eos
                    && let Some(eos) = self.eos_id
                    && ids.last().copied() != Some(eos)
                {
                    if max_tail_tokens > 0 && ids.len() >= max_tail_tokens {
                        if let Some(last) = ids.last_mut() {
                            *last = eos;
                        }
                    } else {
                        ids.push(eos);
                    }
                }
                let arc_ids = Arc::new(ids);
                tok_lists[uid] = Some(arc_ids.clone());
                to_cache.push((cache_key_for(unique_texts[uid]), arc_ids));
            }
            self.tok_lru.put_many(to_cache);
        }

        let mut unique_seqs = Vec::with_capacity(unique_texts.len());
        let mut prompt_tokens = 0usize;
        let prefix_accounting = if use_static_query_kv {
            self.static_query_prefix_len
        } else {
            0
        };
        for (uid, opt_ids) in tok_lists.into_iter().enumerate() {
            let ids = opt_ids.expect("all unique embedding token IDs populated");
            prompt_tokens += (ids.len() + prefix_accounting) * dup_groups[uid].len();
            unique_seqs.push((uid, (*ids).clone()));
        }

        let pack_limit = self.recommended_pack_limit();
        let batches = pack_token_chunks(&unique_seqs, pack_limit);

        Ok(PreparedEmbed {
            count: texts.len(),
            unique_count: unique_texts.len(),
            input_type,
            use_static_query_kv,
            unique_seqs,
            batches,
            dup_groups,
            prompt_tokens,
        })
    }

    fn recommended_pack_limit(&self) -> usize {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.runner
                .recommended_pack_limit(self.cfg.max_batch_tokens)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            self.cfg.max_batch_tokens.clamp(512, 4096)
        }
    }

    /// Execute embedding forward pass with optional micro-batch preemption for Background jobs.
    pub fn embed_prepared(
        &self,
        prepared: &PreparedEmbed,
        dimensions: Option<usize>,
        should_yield: Option<&dyn Fn() -> bool>,
        start_batch_idx: usize,
        partial_vectors: Option<Vec<Option<Vec<f32>>>>,
    ) -> Result<EmbedStepResult> {
        if prepared.count == 0 {
            return Ok(EmbedStepResult::Completed {
                vectors: Vec::new(),
                meta: EmbedMeta {
                    dimensions: self.effective_dimensions(dimensions),
                    kernel: self.kernel_mode().to_string(),
                    coalesced_requests: 1,
                    ..Default::default()
                },
            });
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let t0 = Instant::now();
            let target_dims = self.effective_dimensions(dimensions);
            let mut vectors = partial_vectors.unwrap_or_else(|| vec![None; prepared.count]);
            for idx in start_batch_idx..prepared.batches.len() {
                if idx > start_batch_idx
                    && let Some(check) = should_yield
                    && check()
                {
                    return Ok(EmbedStepResult::Yielded {
                        next_batch_idx: idx,
                        partial_vectors: vectors,
                    });
                }

                let batch = &prepared.batches[idx];
                let static_kv = if prepared.use_static_query_kv {
                    self.static_query_kv.as_ref()
                } else {
                    None
                };
                let (uids, vecs) = self.runner.forward_chunk_embeddings(
                    batch,
                    static_kv,
                    target_dims,
                    self.cfg.max_batch_docs.max(64),
                    self.cfg.max_batch_tokens,
                )?;
                for (uid, vec) in uids.into_iter().zip(vecs) {
                    let group = &prepared.dup_groups[uid];
                    for (pos, &orig_idx) in group.iter().enumerate() {
                        if pos + 1 == group.len() {
                            vectors[orig_idx] = Some(vec);
                            break;
                        } else {
                            vectors[orig_idx] = Some(vec.clone());
                        }
                    }
                }
            }

            let final_vectors: Vec<Vec<f32>> =
                vectors.into_iter().map(|v| v.unwrap_or_default()).collect();
            let dims_out = final_vectors
                .first()
                .map(|v| v.len())
                .unwrap_or(target_dims);
            let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

            Ok(EmbedStepResult::Completed {
                vectors: final_vectors,
                meta: EmbedMeta {
                    batches: prepared.batches.len(),
                    prompt_tokens: prepared.prompt_tokens,
                    dedup_saved: prepared.count.saturating_sub(prepared.unique_count),
                    dimensions: dims_out,
                    gpu_ms,
                    kernel: self.kernel_mode().to_string(),
                    coalesced_requests: 1,
                },
            })
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (should_yield, start_batch_idx, partial_vectors);
            Err(MetalError::UnsupportedPlatform(
                "Metal embedding engine requires macOS Apple Silicon".to_string(),
            ))
        }
    }

    /// Embed multiple queued interactive requests sharing `(model, input_type, dimensions)` jointly.
    pub fn embed_coalesced(
        &self,
        prepared_list: &[PreparedEmbed],
        dimensions: Option<usize>,
    ) -> Result<Vec<(Vec<Vec<f32>>, EmbedMeta)>> {
        if prepared_list.len() == 1 {
            match self.embed_prepared(&prepared_list[0], dimensions, None, 0, None)? {
                EmbedStepResult::Completed { vectors, meta } => return Ok(vec![(vectors, meta)]),
                EmbedStepResult::Yielded { .. } => unreachable!(),
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let first_prefixed = prepared_list[0].use_static_query_kv;
            if prepared_list
                .iter()
                .any(|p| p.use_static_query_kv != first_prefixed)
            {
                let mut results = Vec::with_capacity(prepared_list.len());
                for prep in prepared_list {
                    match self.embed_prepared(prep, dimensions, None, 0, None)? {
                        EmbedStepResult::Completed { vectors, meta } => {
                            results.push((vectors, meta));
                        }
                        EmbedStepResult::Yielded { .. } => unreachable!(),
                    }
                }
                return Ok(results);
            }
            let static_kv = if first_prefixed {
                self.static_query_kv.as_ref()
            } else {
                None
            };
            let t0 = Instant::now();
            let target_dims = self.effective_dimensions(dimensions);
            let mut flat_seqs: Vec<(usize, Vec<u32>)> = Vec::new();
            let mut flat_meta: Vec<(usize, usize)> = Vec::new();

            for (req_idx, prep) in prepared_list.iter().enumerate() {
                for (uid, seq) in &prep.unique_seqs {
                    let flat_id = flat_seqs.len();
                    flat_seqs.push((flat_id, seq.clone()));
                    flat_meta.push((req_idx, *uid));
                }
            }

            let batches = pack_token_chunks(&flat_seqs, self.recommended_pack_limit());
            let mut per_req_vecs: Vec<Vec<Vec<f32>>> = prepared_list
                .iter()
                .map(|p| vec![Vec::new(); p.count])
                .collect();

            for batch in &batches {
                let (uids, vecs) = self.runner.forward_chunk_embeddings(
                    batch,
                    static_kv,
                    target_dims,
                    self.cfg.max_batch_docs.max(64),
                    self.cfg.max_batch_tokens,
                )?;
                for (flat_id, vec) in uids.into_iter().zip(vecs) {
                    let (req_idx, uid) = flat_meta[flat_id];
                    let group = &prepared_list[req_idx].dup_groups[uid];
                    for &orig_idx in group {
                        per_req_vecs[req_idx][orig_idx] = vec.clone();
                    }
                }
            }

            let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            let coalesced = prepared_list.len();
            let mut outputs = Vec::with_capacity(coalesced);
            for (req_idx, prep) in prepared_list.iter().enumerate() {
                let vecs = std::mem::take(&mut per_req_vecs[req_idx]);
                let dims_out = vecs.first().map(|v| v.len()).unwrap_or(target_dims);
                outputs.push((
                    vecs,
                    EmbedMeta {
                        batches: batches.len(),
                        prompt_tokens: prep.prompt_tokens,
                        dedup_saved: prep.count.saturating_sub(prep.unique_count),
                        dimensions: dims_out,
                        gpu_ms,
                        kernel: self.kernel_mode().to_string(),
                        coalesced_requests: coalesced,
                    },
                ));
            }
            Ok(outputs)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = dimensions;
            Err(MetalError::UnsupportedPlatform(
                "Metal embedding engine requires macOS Apple Silicon".to_string(),
            ))
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn verify_bpe_prefix_split(
    tokenizer: &Tokenizer,
    prefix_base: &str,
    has_space: bool,
    prefix_ids: &[u32],
) -> bool {
    const PROBES: &[&str] = &[
        "What is the capital of France?",
        "PostgreSQL vector search performance",
        "中文长期记忆检索测试",
    ];
    for probe in PROBES {
        let mut full = String::with_capacity(prefix_base.len() + probe.len() + 2);
        full.push_str(prefix_base);
        let mut tail = String::with_capacity(probe.len() + 1);
        if has_space {
            full.push(' ');
            tail.push(' ');
        }
        full.push_str(probe);
        tail.push_str(probe);

        let Ok(full_ids) = encode_single(tokenizer, &full) else {
            return false;
        };
        let Ok(tail_ids) = encode_single(tokenizer, &tail) else {
            return false;
        };
        if full_ids.len() != prefix_ids.len() + tail_ids.len()
            || &full_ids[..prefix_ids.len()] != prefix_ids
            || &full_ids[prefix_ids.len()..] != tail_ids.as_slice()
        {
            return false;
        }
    }
    true
}

fn encode_single(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>> {
    let enc = tokenizer
        .encode(text, false)
        .map_err(|e| MetalError::Tokenizer(format!("encode failed: {e}")))?;
    Ok(enc.get_ids().to_vec())
}

fn encode_batch(tokenizer: &Tokenizer, texts: &[String]) -> Result<Vec<Vec<u32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    if texts.len() >= 4 {
        let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
        if let Ok(encodings) = tokenizer.encode_batch(refs, false) {
            return Ok(encodings
                .into_iter()
                .map(|e| e.get_ids().to_vec())
                .collect());
        }
    }
    texts.iter().map(|t| encode_single(tokenizer, t)).collect()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn resolve_label_tokens(
    tokenizer: &Tokenizer,
    model_id: &str,
    pairs: &[(&str, &str)],
) -> Result<(u32, u32)> {
    for &(pos_text, neg_text) in pairs {
        let pos_ids = encode_single(tokenizer, pos_text)?;
        let neg_ids = encode_single(tokenizer, neg_text)?;
        if pos_ids.len() == 1 && neg_ids.len() == 1 && pos_ids[0] != neg_ids[0] {
            return Ok((pos_ids[0], neg_ids[0]));
        }
    }
    Err(MetalError::Tokenizer(format!(
        "tokenizer for {model_id:?} has no single-token positive/negative scoring pair in {pairs:?}"
    )))
}
