//! Reranking service routing `Provider::Mlx` directly in-process to `memstation-metal::LocalRuntimeManager`
//! (zero HTTP!) and cloud/compatible providers (`Cohere`, `Jina`, `OpenRouter`, `RerankCompatible`)
//! via `reqwest` `/rerank`.
//!
//! Includes:
//! - L1 `TtlLru` (65,536 entries, 15m TTL) + optional L2 `JsonStore` score caching
//! - Request-level exact-text deduplication
//! - Atomic batch validation (finite scores in `[0.0, 1.0]`, no missing/duplicate/out-of-range indices)
//! - Native two-stage `rerank_cascade` fast path on local Metal
//! - Non-blocking speculative `prepare_query` KV prewarm (local Metal only)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_cache::{JsonStore, TtlLru};
use memstation_domain::{
    AICall, DomainError, DomainResult, Provider, RerankCascadeInput, RerankCascadeOutput,
    RerankInput, RerankResult, parse_rerank_model,
};
use memstation_metal::LocalRuntimeManager;
use memstation_provider::{ConfigResolver, HttpClient};
use memstation_store::AICallRepository;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::Reranker;

pub const DEFAULT_RERANK_CACHE_ENTRIES: usize = 65_536;
pub const DEFAULT_RERANK_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Cache telemetry snapshot for score / vector L1 + L2 service caches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceCacheStats {
    pub l1_entries: usize,
    pub l1_capacity: usize,
    pub l1_ttl_seconds: u64,
    pub l2_enabled: bool,
    pub l1_hits: u64,
    pub l2_hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
}

#[derive(Debug, Clone)]
struct RerankRuntime {
    provider: Provider,
    model: String,
    base_url: String,
    api_key: String,
    in_process_metal: bool,
}

#[derive(Debug, Deserialize)]
struct HttpRerankItem {
    index: Option<usize>,
    relevance_score: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct HttpRerankResponse {
    results: Vec<HttpRerankItem>,
}

/// Unified reranking service supporting in-process Apple Silicon Metal GPU engines and remote HTTP rerankers.
pub struct RerankService {
    local_runtime: Option<Arc<LocalRuntimeManager>>,
    resolver: Arc<dyn ConfigResolver>,
    http: HttpClient,
    default_model: RwLock<String>,
    l1_cache: TtlLru<String, f64>,
    l2_cache: Option<JsonStore>,
    l1_hits: AtomicU64,
    l2_hits: AtomicU64,
    misses: AtomicU64,
    ledger: Option<Arc<dyn AICallRepository>>,
    broker: Option<Arc<crate::AiBrokerClient>>,
    processing_strategy: RwLock<String>,
}

impl RerankService {
    pub fn new(
        resolver: Arc<dyn ConfigResolver>,
        default_model: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            local_runtime: None,
            resolver,
            http: HttpClient::new(timeout),
            default_model: RwLock::new(default_model.into().trim().to_string()),
            l1_cache: TtlLru::new(DEFAULT_RERANK_CACHE_ENTRIES, DEFAULT_RERANK_CACHE_TTL),
            l2_cache: None,
            l1_hits: AtomicU64::new(0),
            l2_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            ledger: None,
            broker: None,
            processing_strategy: RwLock::new("generative".into()),
        }
    }

    pub fn with_local_runtime(mut self, runtime: Arc<LocalRuntimeManager>) -> Self {
        self.local_runtime = Some(runtime);
        self
    }

    pub fn with_l2_cache(mut self, store: JsonStore) -> Self {
        self.l2_cache = Some(store);
        self
    }

    pub(crate) fn with_broker(mut self, broker: Option<Arc<crate::AiBrokerClient>>) -> Self {
        self.broker = broker;
        self
    }

    pub fn with_ledger(mut self, ledger: Arc<dyn AICallRepository>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    pub fn with_retry_policy(mut self, max_attempts: usize, max_backoff: Duration) -> Self {
        self.http = self.http.with_retry_policy(max_attempts, max_backoff);
        self
    }

    pub fn set_default_model(&self, model: impl Into<String>) {
        *self.default_model.write() = model.into().trim().to_string();
    }

    pub fn set_timeout(&self, timeout: Duration) {
        self.http.set_timeout(timeout);
    }

    pub fn set_processing_strategy(&self, strategy: impl Into<String>) {
        *self.processing_strategy.write() = strategy.into();
    }

    pub fn clear_cache(&self) {
        self.l1_cache.clear();
    }

    pub async fn clear_l2_cache(&self) {
        self.l1_cache.clear();
        if let Some(l2) = &self.l2_cache {
            let _ = l2.delete_prefix("rerank:score:").await;
        }
    }

    pub fn cache_stats(&self) -> ServiceCacheStats {
        let l1_hits = self.l1_hits.load(Ordering::Relaxed);
        let l2_hits = self.l2_hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = l1_hits + l2_hits + misses;
        let hit_rate = if total > 0 {
            ((l1_hits + l2_hits) as f64) / (total as f64)
        } else {
            0.0
        };
        ServiceCacheStats {
            l1_entries: self.l1_cache.len(),
            l1_capacity: self.l1_cache.capacity(),
            l1_ttl_seconds: self.l1_cache.ttl().as_secs(),
            l2_enabled: self.l2_cache.is_some(),
            l1_hits,
            l2_hits,
            misses,
            hit_rate,
        }
    }

    async fn resolve_runtime(&self, requested_model: &str) -> DomainResult<RerankRuntime> {
        let model_spec = {
            let trimmed = requested_model.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                self.default_model.read().clone()
            }
        };
        if model_spec.is_empty() {
            return Err(DomainError::Validation(
                "rerank model is not configured".into(),
            ));
        }
        let (provider, model) = parse_rerank_model(&model_spec)?;

        // Route Provider::Mlx directly to in-process LocalRuntimeManager when attached.
        if provider == Provider::Mlx && self.local_runtime.is_some() {
            return Ok(RerankRuntime {
                provider,
                model,
                base_url: "inprocess://metal".into(),
                api_key: String::new(),
                in_process_metal: true,
            });
        }

        let cfg = self.resolver.resolve(&provider).await?;
        let base_url = cfg.base_url.trim().trim_end_matches('/').to_string();
        let api_key = cfg.api_key.trim().to_string();

        if base_url.is_empty() {
            return Err(DomainError::Unavailable(format!(
                "rerank endpoint is not configured for provider {provider}"
            )));
        }
        if api_key.is_empty() && !provider.rerank_api_key_optional() {
            return Err(DomainError::Unauthorized(format!(
                "rerank api key is not configured for provider {provider}"
            )));
        }

        Ok(RerankRuntime {
            provider,
            model,
            base_url,
            api_key,
            in_process_metal: false,
        })
    }

    async fn get_cached_scores_batch(&self, keys: &[String]) -> Vec<Option<f64>> {
        let mut out = vec![None; keys.len()];
        let mut l2_indices = Vec::new();
        let mut l2_keys = Vec::new();
        let mut l1_hit_n = 0u64;
        let mut miss_n = 0u64;
        for (i, key) in keys.iter().enumerate() {
            if let Some(score) = self.l1_cache.get(key) {
                out[i] = Some(score);
                l1_hit_n += 1;
            } else if self.l2_cache.is_some() {
                l2_indices.push(i);
                l2_keys.push(key.clone());
            } else {
                miss_n += 1;
            }
        }
        if l1_hit_n > 0 {
            self.l1_hits.fetch_add(l1_hit_n, Ordering::Relaxed);
        }
        if !l2_keys.is_empty()
            && let Some(l2) = &self.l2_cache
        {
            let fetched = if l2.is_redis_enabled() {
                l2.get_many_redis_json::<f64>(&l2_keys).await
            } else {
                l2.get_many_json::<f64>(&l2_keys).await
            };
            let mut l2_hit_n = 0u64;
            for ((idx, key), val) in l2_indices.into_iter().zip(l2_keys).zip(fetched) {
                if let Some(score) = val
                    && is_valid_score(score)
                {
                    self.l1_cache.set(key, score);
                    out[idx] = Some(score);
                    l2_hit_n += 1;
                } else {
                    miss_n += 1;
                }
            }
            if l2_hit_n > 0 {
                self.l2_hits.fetch_add(l2_hit_n, Ordering::Relaxed);
            }
        }
        if miss_n > 0 {
            self.misses.fetch_add(miss_n, Ordering::Relaxed);
        }
        out
    }

    async fn put_cached_scores_batch(&self, entries: &[(String, f64)]) {
        let mut valid_entries = Vec::with_capacity(entries.len());
        for (key, score) in entries {
            if is_valid_score(*score) {
                self.l1_cache.set(key.clone(), *score);
                valid_entries.push((key.clone(), *score));
            }
        }
        if !valid_entries.is_empty()
            && let Some(l2) = &self.l2_cache
        {
            if l2.is_redis_enabled() {
                let _ = l2.set_many_redis_json(&valid_entries).await;
            } else {
                let _ = l2.set_many_json(&valid_entries).await;
            }
        }
    }

    async fn start_ledger_call(&self, user_id: &str, model: &str) -> Option<AICall> {
        let ledger = self.ledger.as_ref()?;
        let now = Utc::now();
        let call = AICall {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            workspace_id: String::new(),
            role: "rerank".into(),
            stage: "rerank".into(),
            strategy: self.processing_strategy.read().clone(),
            model_alias: model.to_string(),
            usage_authority: "memstation".into(),
            status: "started".into(),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let _ = ledger.start_ai_call(call.clone()).await;
        Some(call)
    }

    async fn finish_ledger_call(
        &self,
        call: Option<AICall>,
        duration_ms: i64,
        err: Option<&DomainError>,
    ) {
        let (Some(ledger), Some(mut call)) = (&self.ledger, call) else {
            return;
        };
        call.duration_ms = duration_ms;
        call.updated_at = Utc::now();
        if let Some(e) = err {
            call.status = "failed".into();
            call.failure_code = e.to_string();
        } else {
            call.status = "complete".into();
        }
        let _ = ledger.finish_ai_call(call).await;
    }

    async fn score_uncached_remote(
        &self,
        rt: &RerankRuntime,
        query: &str,
        unique_texts: &[String],
        upstream_top_n: usize,
    ) -> DomainResult<Vec<(usize, f64)>> {
        let endpoint = format!("{}/rerank", rt.base_url);
        let auth_header = format!("Bearer {}", rt.api_key);
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !rt.api_key.is_empty() {
            headers.push(("Authorization", auth_header.as_str()));
        }
        let payload = json!({
            "model": rt.model,
            "query": query,
            "documents": unique_texts,
            "top_n": upstream_top_n,
        });

        let (raw, _status) = self
            .http
            .do_json_request(
                &rt.provider,
                reqwest::Method::POST,
                &endpoint,
                &headers,
                &payload,
            )
            .await?;

        let parsed: HttpRerankResponse = serde_json::from_slice(&raw)
            .map_err(|e| DomainError::Unavailable(format!("invalid rerank JSON response: {e}")))?;

        validate_batch_items(&parsed.results, unique_texts.len(), upstream_top_n)
    }
}

#[async_trait]
impl Reranker for RerankService {
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        if input.documents.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(broker) = &self.broker {
            return broker.rerank(input).await;
        }
        let rt = self.resolve_runtime(&input.model).await?;
        let query = input.query.trim();
        let query_hash = sha256_hex(query.as_bytes());
        let limit = if input.top_n == 0 || input.top_n > input.documents.len() {
            input.documents.len()
        } else {
            input.top_n
        };

        let mut doc_texts = Vec::with_capacity(input.documents.len());
        let mut doc_hashes = Vec::with_capacity(input.documents.len());
        let mut cache_keys = Vec::with_capacity(input.documents.len());
        for doc in &input.documents {
            let text = doc.text.trim().to_string();
            let doc_hash = sha256_hex(text.as_bytes());
            let cache_key = make_rerank_cache_key(
                &input.user_id,
                &rt.provider,
                &rt.base_url,
                &rt.model,
                &query_hash,
                &doc_hash,
            );
            doc_texts.push(text);
            doc_hashes.push(doc_hash);
            cache_keys.push(cache_key);
        }

        let batch_hits = self.get_cached_scores_batch(&cache_keys).await;

        let mut cached_scores: HashMap<usize, f64> = HashMap::new();
        let mut miss_text_to_uid: HashMap<String, usize> = HashMap::new();
        let mut unique_miss_texts: Vec<String> = Vec::new();
        let mut unique_miss_keys: Vec<String> = Vec::new();
        let mut miss_orig_indices: Vec<Vec<usize>> = Vec::new();

        for (i, ((text, doc_hash), (cache_key, hit))) in doc_texts
            .into_iter()
            .zip(doc_hashes)
            .zip(cache_keys.into_iter().zip(batch_hits))
            .enumerate()
        {
            if let Some(score) = hit {
                cached_scores.insert(i, score);
                continue;
            }
            if let Some(&uid) = miss_text_to_uid.get(&doc_hash) {
                miss_orig_indices[uid].push(i);
                continue;
            }
            let uid = unique_miss_texts.len();
            miss_text_to_uid.insert(doc_hash, uid);
            unique_miss_texts.push(text);
            unique_miss_keys.push(cache_key);
            miss_orig_indices.push(vec![i]);
        }

        // Fast path: 100% cache hit.
        if unique_miss_texts.is_empty() {
            let mut out: Vec<RerankResult> = input
                .documents
                .iter()
                .enumerate()
                .map(|(i, doc)| RerankResult {
                    document_id: doc.id.clone(),
                    index: i,
                    score: cached_scores[&i],
                })
                .collect();
            sort_rerank_results(&mut out);
            out.truncate(limit);
            return Ok(out);
        }

        // Preserve exact upstream top_n when no cached hits exist and caller asked for a truncated top_n;
        // otherwise request every uncached document so merged ranking is complete.
        let upstream_top_n = if cached_scores.is_empty() && limit < unique_miss_texts.len() {
            limit
        } else {
            unique_miss_texts.len()
        };

        let started = std::time::Instant::now();
        let ledger_call = self.start_ledger_call(&input.user_id, &rt.model).await;

        let scored_result: DomainResult<Vec<(usize, f64)>> = if rt.in_process_metal {
            let mgr = self.local_runtime.as_ref().ok_or_else(|| {
                DomainError::Unavailable("local Metal runtime is not attached".into())
            })?;
            match mgr
                .rerank(
                    Some(&rt.model),
                    query,
                    &unique_miss_texts,
                    Some(upstream_top_n),
                )
                .await
            {
                Ok(out) => {
                    let raw_items: Vec<HttpRerankItem> = out
                        .results
                        .into_iter()
                        .map(|r| HttpRerankItem {
                            index: Some(r.index),
                            relevance_score: Some(r.relevance_score),
                        })
                        .collect();
                    validate_batch_items(&raw_items, unique_miss_texts.len(), upstream_top_n)
                }
                Err(err) => Err(DomainError::Unavailable(format!(
                    "local metal rerank failed: {err}"
                ))),
            }
        } else {
            self.score_uncached_remote(&rt, query, &unique_miss_texts, upstream_top_n)
                .await
        };

        let elapsed_ms = started.elapsed().as_millis() as i64;
        let scored_pairs = match scored_result {
            Ok(pairs) => {
                self.finish_ledger_call(ledger_call, elapsed_ms, None).await;
                pairs
            }
            Err(err) => {
                self.finish_ledger_call(ledger_call, elapsed_ms, Some(&err))
                    .await;
                // Atomic batch validation: write NOTHING to cache on error.
                return Err(err);
            }
        };

        // Populate cache atomically only after full batch validation succeeded.
        let mut final_scores: HashMap<usize, f64> = cached_scores;
        let mut to_cache = Vec::with_capacity(scored_pairs.len());
        for (uid, score) in scored_pairs {
            to_cache.push((unique_miss_keys[uid].clone(), score));
            for &orig_idx in &miss_orig_indices[uid] {
                final_scores.insert(orig_idx, score);
            }
        }
        self.put_cached_scores_batch(&to_cache).await;

        let mut out: Vec<RerankResult> = final_scores
            .into_iter()
            .map(|(orig_idx, score)| RerankResult {
                document_id: input.documents[orig_idx].id.clone(),
                index: orig_idx,
                score,
            })
            .collect();
        sort_rerank_results(&mut out);
        out.truncate(limit);
        Ok(out)
    }

    async fn rerank_cascade(
        &self,
        input: RerankCascadeInput,
    ) -> DomainResult<Option<RerankCascadeOutput>> {
        if input.documents.is_empty() {
            return Ok(Some(RerankCascadeOutput::default()));
        }
        if self.broker.is_some() {
            return Ok(None);
        }
        let rt1 = self.resolve_runtime(&input.stage1_model).await?;
        let rt2 = self.resolve_runtime(&input.stage2_model).await?;
        if !rt1.in_process_metal || !rt2.in_process_metal {
            return Ok(None);
        }
        let Some(mgr) = &self.local_runtime else {
            return Ok(None);
        };

        let query = input.query.trim();
        let query_hash = sha256_hex(query.as_bytes());
        let doc_texts: Vec<String> = input
            .documents
            .iter()
            .map(|d| d.text.trim().to_string())
            .collect();
        let doc_ids: Vec<String> = input.documents.iter().map(|d| d.id.clone()).collect();
        let promote_k = if input.promote_k == 0 || input.promote_k > input.documents.len() {
            input.documents.len()
        } else {
            input.promote_k
        };

        let mut doc_hashes = Vec::with_capacity(doc_texts.len());
        let mut stage1_keys = Vec::with_capacity(doc_texts.len());
        let mut stage2_keys = Vec::with_capacity(doc_texts.len());
        for text in &doc_texts {
            let doc_hash = sha256_hex(text.as_bytes());
            let k1 = make_rerank_cache_key(
                &input.user_id,
                &rt1.provider,
                &rt1.base_url,
                &rt1.model,
                &query_hash,
                &doc_hash,
            );
            let k2 = make_rerank_cache_key(
                &input.user_id,
                &rt2.provider,
                &rt2.base_url,
                &rt2.model,
                &query_hash,
                &doc_hash,
            );
            doc_hashes.push(doc_hash);
            stage1_keys.push(k1);
            stage2_keys.push(k2);
        }

        let s1_hits = self.get_cached_scores_batch(&stage1_keys).await;
        let any_s1_hit = s1_hits.iter().any(Option::is_some);

        // Cold Stage-1 fast path: single-call native Metal cascade with overlapping Stage-2 prewarm.
        if !any_s1_hit {
            let started = std::time::Instant::now();
            let ledger1 = self.start_ledger_call(&input.user_id, &rt1.model).await;
            let cascade_out = match mgr
                .rerank_cascade(
                    &rt1.model,
                    Some(&rt2.model),
                    query,
                    &doc_texts,
                    Some(&doc_ids),
                    promote_k,
                )
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    let derr =
                        DomainError::Unavailable(format!("local metal cascade failed: {err}"));
                    self.finish_ledger_call(
                        ledger1,
                        started.elapsed().as_millis() as i64,
                        Some(&derr),
                    )
                    .await;
                    return Err(derr);
                }
            };

            let s1_items: Vec<HttpRerankItem> = cascade_out
                .stage1_results
                .iter()
                .map(|r| HttpRerankItem {
                    index: Some(r.index),
                    relevance_score: Some(r.relevance_score),
                })
                .collect();
            let s1_valid = match validate_batch_items(&s1_items, doc_texts.len(), doc_texts.len()) {
                Ok(pairs) => {
                    self.finish_ledger_call(
                        ledger1,
                        cascade_out.meta.stage1_ms.round() as i64,
                        None,
                    )
                    .await;
                    pairs
                }
                Err(err) => {
                    self.finish_ledger_call(
                        ledger1,
                        started.elapsed().as_millis() as i64,
                        Some(&err),
                    )
                    .await;
                    return Err(err);
                }
            };

            let mut s1_cache_entries = Vec::with_capacity(s1_valid.len());
            let mut stage1_results = Vec::with_capacity(s1_valid.len());
            for (idx, score) in s1_valid {
                s1_cache_entries.push((stage1_keys[idx].clone(), score));
                stage1_results.push(RerankResult {
                    document_id: input.documents[idx].id.clone(),
                    index: idx,
                    score,
                });
            }
            self.put_cached_scores_batch(&s1_cache_entries).await;
            // Match `memory::reranking::validate_and_sort_rerank_results` tie-break order so
            // Stage-2 promotion set is identical to what `rerank_candidates` validates against.
            stage1_results.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.document_id.cmp(&b.document_id))
                    .then_with(|| a.index.cmp(&b.index))
            });

            let mut output = RerankCascadeOutput {
                stage1_results,
                stage2_results: Vec::new(),
                stage1_millis: cascade_out.meta.stage1_ms,
                stage2_millis: cascade_out.meta.stage2_ms,
                stage2_error: None,
            };

            let ledger2 = self.start_ledger_call(&input.user_id, &rt2.model).await;
            if let Some(s2_err) = cascade_out.stage2_error.filter(|s| !s.trim().is_empty()) {
                let derr = DomainError::Unavailable(s2_err.clone());
                self.finish_ledger_call(
                    ledger2,
                    cascade_out.meta.stage2_ms.round() as i64,
                    Some(&derr),
                )
                .await;
                output.stage2_error = Some(s2_err);
                return Ok(Some(output));
            }

            let s2_items: Vec<HttpRerankItem> = cascade_out
                .stage2_results
                .iter()
                .map(|r| HttpRerankItem {
                    index: Some(r.index),
                    relevance_score: Some(r.relevance_score),
                })
                .collect();
            match validate_batch_items(&s2_items, doc_texts.len(), promote_k) {
                Ok(s2_valid) => {
                    let mut s2_cache_entries = Vec::with_capacity(s2_valid.len());
                    let mut stage2_results = Vec::with_capacity(s2_valid.len());
                    for (idx, score) in s2_valid {
                        s2_cache_entries.push((stage2_keys[idx].clone(), score));
                        stage2_results.push(RerankResult {
                            document_id: input.documents[idx].id.clone(),
                            index: idx,
                            score,
                        });
                    }
                    self.put_cached_scores_batch(&s2_cache_entries).await;
                    sort_rerank_results(&mut stage2_results);
                    self.finish_ledger_call(
                        ledger2,
                        cascade_out.meta.stage2_ms.round() as i64,
                        None,
                    )
                    .await;
                    output.stage2_results = stage2_results;
                }
                Err(err) => {
                    self.finish_ledger_call(
                        ledger2,
                        cascade_out.meta.stage2_ms.round() as i64,
                        Some(&err),
                    )
                    .await;
                    output.stage2_error = Some(err.to_string());
                }
            }

            return Ok(Some(output));
        }

        // Cache-aware partial/full hit fast path: reuse every cached Stage-1 and Stage-2 score
        // in-process without bailing out to unoptimized fallback paths.
        let mut s1_scores: HashMap<usize, f64> = HashMap::with_capacity(doc_texts.len());
        let mut s1_miss_dedup: HashMap<String, usize> = HashMap::new();
        let mut s1_miss_texts: Vec<String> = Vec::new();
        let mut s1_miss_keys: Vec<String> = Vec::new();
        let mut s1_miss_indices: Vec<Vec<usize>> = Vec::new();

        for (i, hit) in s1_hits.into_iter().enumerate() {
            if let Some(score) = hit {
                s1_scores.insert(i, score);
            } else if let Some(&uid) = s1_miss_dedup.get(&doc_hashes[i]) {
                s1_miss_indices[uid].push(i);
            } else {
                let uid = s1_miss_texts.len();
                s1_miss_dedup.insert(doc_hashes[i].clone(), uid);
                s1_miss_texts.push(doc_texts[i].clone());
                s1_miss_keys.push(stage1_keys[i].clone());
                s1_miss_indices.push(vec![i]);
            }
        }

        let mut stage1_millis = 0.0f64;
        if !s1_miss_texts.is_empty() {
            let t1 = std::time::Instant::now();
            let ledger1 = self.start_ledger_call(&input.user_id, &rt1.model).await;
            let s1_out = match mgr
                .rerank(
                    Some(&rt1.model),
                    query,
                    &s1_miss_texts,
                    Some(s1_miss_texts.len()),
                )
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    let derr = DomainError::Unavailable(format!(
                        "local metal stage1 rerank failed: {err}"
                    ));
                    self.finish_ledger_call(ledger1, t1.elapsed().as_millis() as i64, Some(&derr))
                        .await;
                    return Err(derr);
                }
            };
            stage1_millis = s1_out.meta.gpu_ms;
            let raw_items: Vec<HttpRerankItem> = s1_out
                .results
                .into_iter()
                .map(|r| HttpRerankItem {
                    index: Some(r.index),
                    relevance_score: Some(r.relevance_score),
                })
                .collect();
            let validated =
                match validate_batch_items(&raw_items, s1_miss_texts.len(), s1_miss_texts.len()) {
                    Ok(pairs) => {
                        self.finish_ledger_call(ledger1, stage1_millis.round() as i64, None)
                            .await;
                        pairs
                    }
                    Err(err) => {
                        self.finish_ledger_call(
                            ledger1,
                            t1.elapsed().as_millis() as i64,
                            Some(&err),
                        )
                        .await;
                        return Err(err);
                    }
                };
            let mut to_cache = Vec::with_capacity(validated.len());
            for (uid, score) in validated {
                to_cache.push((s1_miss_keys[uid].clone(), score));
                for &orig_idx in &s1_miss_indices[uid] {
                    s1_scores.insert(orig_idx, score);
                }
            }
            self.put_cached_scores_batch(&to_cache).await;
        }

        let mut stage1_results: Vec<RerankResult> = s1_scores
            .into_iter()
            .map(|(idx, score)| RerankResult {
                document_id: input.documents[idx].id.clone(),
                index: idx,
                score,
            })
            .collect();
        // Match `memory::reranking::validate_and_sort_rerank_results` tie-break order so
        // Stage-2 promotion set is identical to what `rerank_candidates` validates against.
        stage1_results.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.document_id.cmp(&b.document_id))
                .then_with(|| a.index.cmp(&b.index))
        });

        let promoted_indices: Vec<usize> = stage1_results
            .iter()
            .take(promote_k)
            .map(|r| r.index)
            .collect();
        let promoted_s2_keys: Vec<String> = promoted_indices
            .iter()
            .map(|&idx| stage2_keys[idx].clone())
            .collect();
        let s2_hits = self.get_cached_scores_batch(&promoted_s2_keys).await;

        let mut s2_scores: HashMap<usize, f64> = HashMap::with_capacity(promoted_indices.len());
        let mut s2_miss_dedup: HashMap<String, usize> = HashMap::new();
        let mut s2_miss_texts: Vec<String> = Vec::new();
        let mut s2_miss_keys: Vec<String> = Vec::new();
        let mut s2_miss_indices: Vec<Vec<usize>> = Vec::new();

        for (&orig_idx, hit) in promoted_indices.iter().zip(s2_hits) {
            if let Some(score) = hit {
                s2_scores.insert(orig_idx, score);
            } else if let Some(&uid) = s2_miss_dedup.get(&doc_hashes[orig_idx]) {
                s2_miss_indices[uid].push(orig_idx);
            } else {
                let uid = s2_miss_texts.len();
                s2_miss_dedup.insert(doc_hashes[orig_idx].clone(), uid);
                s2_miss_texts.push(doc_texts[orig_idx].clone());
                s2_miss_keys.push(stage2_keys[orig_idx].clone());
                s2_miss_indices.push(vec![orig_idx]);
            }
        }

        let mut stage2_millis = 0.0f64;
        let mut stage2_error = None;
        if !s2_miss_texts.is_empty() {
            let t2 = std::time::Instant::now();
            let ledger2 = self.start_ledger_call(&input.user_id, &rt2.model).await;
            match mgr
                .rerank(
                    Some(&rt2.model),
                    query,
                    &s2_miss_texts,
                    Some(s2_miss_texts.len()),
                )
                .await
            {
                Ok(s2_out) => {
                    stage2_millis = s2_out.meta.gpu_ms;
                    let raw_items: Vec<HttpRerankItem> = s2_out
                        .results
                        .into_iter()
                        .map(|r| HttpRerankItem {
                            index: Some(r.index),
                            relevance_score: Some(r.relevance_score),
                        })
                        .collect();
                    match validate_batch_items(&raw_items, s2_miss_texts.len(), s2_miss_texts.len())
                    {
                        Ok(validated) => {
                            let mut to_cache = Vec::with_capacity(validated.len());
                            for (uid, score) in validated {
                                to_cache.push((s2_miss_keys[uid].clone(), score));
                                for &orig_idx in &s2_miss_indices[uid] {
                                    s2_scores.insert(orig_idx, score);
                                }
                            }
                            self.put_cached_scores_batch(&to_cache).await;
                            self.finish_ledger_call(ledger2, stage2_millis.round() as i64, None)
                                .await;
                        }
                        Err(err) => {
                            self.finish_ledger_call(
                                ledger2,
                                t2.elapsed().as_millis() as i64,
                                Some(&err),
                            )
                            .await;
                            stage2_error = Some(err.to_string());
                        }
                    }
                }
                Err(err) => {
                    let derr = DomainError::Unavailable(format!(
                        "local metal stage2 rerank failed: {err}"
                    ));
                    self.finish_ledger_call(ledger2, t2.elapsed().as_millis() as i64, Some(&derr))
                        .await;
                    stage2_error = Some(derr.to_string());
                }
            }
        }

        let mut stage2_results = if stage2_error.is_none() {
            s2_scores
                .into_iter()
                .map(|(idx, score)| RerankResult {
                    document_id: input.documents[idx].id.clone(),
                    index: idx,
                    score,
                })
                .collect()
        } else {
            Vec::new()
        };
        sort_rerank_results(&mut stage2_results);

        Ok(Some(RerankCascadeOutput {
            stage1_results,
            stage2_results,
            stage1_millis,
            stage2_millis,
            stage2_error,
        }))
    }

    fn prepare_query(&self, query: &str, models: &[String]) {
        if self.broker.is_some() {
            return;
        }
        let query = query.trim();
        let Some(mgr) = &self.local_runtime else {
            return;
        };
        if query.is_empty() || models.is_empty() {
            return;
        }
        let mut mlx_models = Vec::new();
        for spec in models {
            if let Ok((Provider::Mlx, model_name)) = parse_rerank_model(spec)
                && !mlx_models.contains(&model_name)
            {
                mlx_models.push(model_name);
            }
        }
        if !mlx_models.is_empty() {
            let _ = mgr.prewarm_query_kv(query, Some(&mlx_models));
        }
    }
}

fn validate_batch_items(
    items: &[HttpRerankItem],
    total_docs: usize,
    expected_count: usize,
) -> DomainResult<Vec<(usize, f64)>> {
    if items.len() != expected_count {
        return Err(DomainError::Unavailable(format!(
            "rerank response incomplete: expected {expected_count} items, got {}",
            items.len()
        )));
    }
    let mut seen = vec![false; total_docs];
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (Some(idx), Some(score)) = (item.index, item.relevance_score) else {
            return Err(DomainError::Unavailable(
                "rerank response missing index or relevance_score".into(),
            ));
        };
        if idx >= total_docs || seen[idx] || !is_valid_score(score) {
            return Err(DomainError::Unavailable(
                "rerank response contains invalid index or relevance_score".into(),
            ));
        }
        seen[idx] = true;
        out.push((idx, score));
    }
    Ok(out)
}

fn is_valid_score(score: f64) -> bool {
    score.is_finite() && (0.0..=1.0).contains(&score)
}

fn sort_rerank_results(results: &mut [RerankResult]) {
    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.index.cmp(&b.index))
            .then_with(|| a.document_id.cmp(&b.document_id))
    });
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn make_rerank_cache_key(
    user_id: &str,
    provider: &Provider,
    base_url: &str,
    model: &str,
    query_hash: &str,
    doc_hash: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(b"rerank:v1:");
    h.update(user_id.as_bytes());
    h.update(b"|");
    h.update(provider.as_str().as_bytes());
    h.update(b"|");
    h.update(base_url.as_bytes());
    h.update(b"|");
    h.update(model.as_bytes());
    h.update(b"|");
    h.update(query_hash.as_bytes());
    h.update(b"|");
    h.update(doc_hash.as_bytes());
    format!("rerank:score:{}", hex::encode(h.finalize()))
}
