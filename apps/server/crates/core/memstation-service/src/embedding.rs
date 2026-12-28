//! Embedding service routing `Provider::Mlx` directly in-process to `memstation-metal::LocalRuntimeManager`
//! (zero HTTP!) and OpenAI-compatible endpoints via `reqwest` `/embeddings`.
//!
//! Includes:
//! - L1 `TtlLru` (16,384 entries, 30m TTL) + optional L2 `JsonStore` cache
//! - Request-level exact-text deduplication and chunked batching (max 64 texts/request)
//! - Matryoshka dimension handling and L2 normalization safety

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_cache::{JsonStore, TtlLru};
use memstation_domain::{
    AICall, DomainError, DomainResult, EmbeddingInput, EmbeddingResult, Provider,
    parse_model_reference,
};
use memstation_metal::{EmbedInputType, LocalRuntimeManager};
use memstation_provider::{ConfigResolver, HttpClient};
use memstation_store::AICallRepository;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::Embedder;
use crate::rerank::ServiceCacheStats;
use crate::settings::SettingsService;

pub const DEFAULT_EMBEDDING_CACHE_ENTRIES: usize = 16_384;
pub const DEFAULT_EMBEDDING_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
pub const MAX_EMBEDDING_BATCH_SIZE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EmbeddingRuntime {
    provider: Provider,
    model: String,
    base_url: String,
    api_key: String,
    in_process_metal: bool,
}

#[derive(Debug, Deserialize)]
struct OpenAIEmbeddingDatum {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct OpenAIEmbeddingUsage {
    #[serde(default)]
    prompt_tokens: i32,
    #[serde(default)]
    total_tokens: i32,
}

#[derive(Debug, Deserialize)]
struct OpenAIEmbeddingResponse {
    #[serde(default)]
    model: String,
    data: Vec<OpenAIEmbeddingDatum>,
    #[serde(default)]
    usage: Option<OpenAIEmbeddingUsage>,
}

/// Unified embedding service supporting in-process Apple Silicon Metal GPU engines and remote HTTP endpoints.
pub struct EmbeddingService {
    local_runtime: Option<Arc<LocalRuntimeManager>>,
    resolver: Arc<dyn ConfigResolver>,
    settings: Option<Arc<SettingsService>>,
    http: HttpClient,
    default_model: RwLock<String>,
    default_dimensions: RwLock<usize>,
    l1_cache: TtlLru<String, EmbeddingResult>,
    l2_cache: Option<JsonStore>,
    l1_hits: AtomicU64,
    l2_hits: AtomicU64,
    misses: AtomicU64,
    ledger: Option<Arc<dyn AICallRepository>>,
    broker: Option<Arc<crate::AiBrokerClient>>,
    processing_strategy: RwLock<String>,
}

impl EmbeddingService {
    pub fn new(
        resolver: Arc<dyn ConfigResolver>,
        default_model: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            local_runtime: None,
            resolver,
            settings: None,
            http: HttpClient::new(timeout),
            default_model: RwLock::new(default_model.into().trim().to_string()),
            default_dimensions: RwLock::new(0),
            l1_cache: TtlLru::new(DEFAULT_EMBEDDING_CACHE_ENTRIES, DEFAULT_EMBEDDING_CACHE_TTL),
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

    pub fn with_settings(mut self, settings: Arc<SettingsService>) -> Self {
        self.settings = Some(settings);
        self
    }

    pub fn with_default_dimensions(self, dims: usize) -> Self {
        *self.default_dimensions.write() = dims;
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

    pub fn set_default_dimensions(&self, dims: usize) {
        *self.default_dimensions.write() = dims;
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
            let _ = l2.delete_prefix("embed:vec:").await;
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

    fn effective_dimensions(&self, requested: usize) -> usize {
        if requested > 0 {
            requested
        } else {
            *self.default_dimensions.read()
        }
    }

    async fn resolve_runtime(&self, input: &EmbeddingInput) -> DomainResult<EmbeddingRuntime> {
        let mut raw_model = input.model.trim().to_string();
        let mut user_base_url = String::new();
        let mut user_api_key = String::new();

        if let Some(settings) = &self.settings
            && !input.user_id.trim().is_empty()
        {
            let ov = settings.resolve_embedding_runtime(&input.user_id).await?;
            if raw_model.is_empty() && !ov.model.trim().is_empty() {
                raw_model = ov.model.trim().to_string();
            }
            user_base_url = ov.base_url;
            user_api_key = ov.api_key;
        }
        if raw_model.is_empty() {
            raw_model = self.default_model.read().clone();
        }
        if raw_model.is_empty() {
            return Err(DomainError::Validation(
                "embedding model is not configured".into(),
            ));
        }

        let (provider, model) = parse_model_reference(&raw_model, Provider::OpenAICompatible);
        if model.trim().is_empty() {
            return Err(DomainError::Validation(
                "embedding model name is required".into(),
            ));
        }
        if !matches!(provider, Provider::OpenAICompatible | Provider::Mlx) {
            return Err(DomainError::Validation(format!(
                "unsupported embedding provider: {provider}"
            )));
        }

        if provider == Provider::Mlx && self.local_runtime.is_some() {
            return Ok(EmbeddingRuntime {
                provider,
                model,
                base_url: "inprocess://metal".into(),
                api_key: String::new(),
                in_process_metal: true,
            });
        }

        let resolved = self.resolver.resolve(&provider).await?;
        let base_url = if !user_base_url.trim().is_empty() {
            user_base_url
        } else {
            resolved.base_url
        }
        .trim()
        .trim_end_matches('/')
        .to_string();

        let api_key = if !user_api_key.trim().is_empty() {
            user_api_key
        } else {
            resolved.api_key
        }
        .trim()
        .to_string();

        if base_url.is_empty() {
            return Err(DomainError::Unavailable(
                "embedding endpoint is not configured".into(),
            ));
        }
        if api_key.is_empty() && provider != Provider::Mlx {
            return Err(DomainError::Unauthorized(
                "embedding api key is not configured".into(),
            ));
        }

        Ok(EmbeddingRuntime {
            provider,
            model,
            base_url,
            api_key,
            in_process_metal: false,
        })
    }

    async fn get_cached_batch(&self, keys: &[String]) -> Vec<Option<EmbeddingResult>> {
        let mut out: Vec<Option<EmbeddingResult>> = (0..keys.len()).map(|_| None).collect();
        let mut l2_indices = Vec::new();
        let mut l2_keys = Vec::new();
        let mut l1_hit_n = 0u64;
        let mut miss_n = 0u64;

        for (i, key) in keys.iter().enumerate() {
            if let Some(mut hit) = self.l1_cache.get(key) {
                hit.tokens = 0;
                out[i] = Some(hit);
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
                l2.get_many_redis_json::<EmbeddingResult>(&l2_keys).await
            } else {
                l2.get_many_json::<EmbeddingResult>(&l2_keys).await
            };
            let mut l2_hit_n = 0u64;
            for ((idx, key), val) in l2_indices.into_iter().zip(l2_keys).zip(fetched) {
                if let Some(mut hit) = val
                    && !hit.vector.is_empty()
                {
                    hit.tokens = 0;
                    self.l1_cache.set(key, hit.clone());
                    out[idx] = Some(hit);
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

    async fn put_cached_batch(&self, entries: &[(String, EmbeddingResult)]) {
        let mut valid_entries = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            if !value.vector.is_empty() {
                let mut stored = value.clone();
                stored.tokens = 0;
                self.l1_cache.set(key.clone(), stored.clone());
                valid_entries.push((key.clone(), stored));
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

    async fn execute_chunk(
        &self,
        user_id: &str,
        rt: &EmbeddingRuntime,
        input_type: &str,
        dimensions: usize,
        texts: &[String],
    ) -> DomainResult<(String, Vec<Vec<f32>>, i32)> {
        let started = std::time::Instant::now();
        let ledger_call = self.start_ledger_call(user_id, &rt.model, input_type).await;

        let res = if rt.in_process_metal {
            let mgr = self.local_runtime.as_ref().ok_or_else(|| {
                DomainError::Unavailable("local Metal runtime is not attached".into())
            })?;
            let metal_type = match input_type {
                "query" => EmbedInputType::Query,
                "document" => EmbedInputType::Document,
                _ => EmbedInputType::Auto,
            };
            let dims_opt = (dimensions > 0).then_some(dimensions);
            mgr.embed(Some(&rt.model), texts, metal_type, dims_opt)
                .await
                .map(|out| (out.model, out.embeddings, out.prompt_tokens as i32))
                .map_err(|e| DomainError::Unavailable(format!("local metal embed failed: {e}")))
        } else {
            self.execute_chunk_http(rt, input_type, dimensions, texts)
                .await
        };

        let elapsed_ms = started.elapsed().as_millis() as i64;
        match res {
            Ok((model, mut vectors, tokens)) => {
                if vectors.len() != texts.len() {
                    let err = DomainError::Unavailable(format!(
                        "embedding response count mismatch: expected {}, got {}",
                        texts.len(),
                        vectors.len()
                    ));
                    self.finish_ledger_call(ledger_call, elapsed_ms, 0, Some(&err))
                        .await;
                    return Err(err);
                }
                for vec in &mut vectors {
                    if vec.is_empty() || vec.iter().any(|v| !v.is_finite()) {
                        let err = DomainError::Unavailable(
                            "embedding vector contains empty or non-finite values".into(),
                        );
                        self.finish_ledger_call(ledger_call, elapsed_ms, 0, Some(&err))
                            .await;
                        return Err(err);
                    }
                    // Enforce Matryoshka truncation + FP32 L2 renormalization if upstream returned wider vectors.
                    if dimensions > 0 && vec.len() > dimensions {
                        vec.truncate(dimensions);
                        l2_normalize_inplace(vec);
                    }
                }
                self.finish_ledger_call(ledger_call, elapsed_ms, tokens, None)
                    .await;
                Ok((model, vectors, tokens))
            }
            Err(err) => {
                self.finish_ledger_call(ledger_call, elapsed_ms, 0, Some(&err))
                    .await;
                Err(err)
            }
        }
    }

    async fn execute_chunk_http(
        &self,
        rt: &EmbeddingRuntime,
        input_type: &str,
        dimensions: usize,
        texts: &[String],
    ) -> DomainResult<(String, Vec<Vec<f32>>, i32)> {
        let endpoint = format!("{}/embeddings", rt.base_url);
        let auth_header = format!("Bearer {}", rt.api_key);
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !rt.api_key.is_empty() {
            headers.push(("Authorization", auth_header.as_str()));
        }

        let mut payload = Map::new();
        payload.insert("model".into(), Value::String(rt.model.clone()));
        payload.insert("input".into(), json!(texts));
        if dimensions > 0 {
            payload.insert("dimensions".into(), json!(dimensions));
        }
        if !input_type.is_empty() {
            payload.insert("input_type".into(), Value::String(input_type.to_string()));
        }

        let (raw, _status) = self
            .http
            .do_json_request(
                &rt.provider,
                reqwest::Method::POST,
                &endpoint,
                &headers,
                &Value::Object(payload),
            )
            .await?;

        let parsed: OpenAIEmbeddingResponse = serde_json::from_slice(&raw).map_err(|e| {
            DomainError::Unavailable(format!("invalid embedding JSON response: {e}"))
        })?;
        if parsed.data.len() != texts.len() {
            return Err(DomainError::Unavailable(format!(
                "embedding response incomplete: expected {}, got {}",
                texts.len(),
                parsed.data.len()
            )));
        }

        let mut ordered = vec![Vec::new(); texts.len()];
        let mut seen = vec![false; texts.len()];
        for datum in parsed.data {
            if datum.index >= texts.len() || seen[datum.index] {
                return Err(DomainError::Unavailable(
                    "embedding response contains invalid or duplicate index".into(),
                ));
            }
            seen[datum.index] = true;
            ordered[datum.index] = datum.embedding;
        }
        let tokens = parsed
            .usage
            .map(|u| {
                if u.prompt_tokens > 0 {
                    u.prompt_tokens
                } else {
                    u.total_tokens
                }
            })
            .unwrap_or(0);
        let model = if parsed.model.trim().is_empty() {
            rt.model.clone()
        } else {
            parsed.model
        };
        Ok((model, ordered, tokens))
    }

    async fn start_ledger_call(
        &self,
        user_id: &str,
        model: &str,
        input_type: &str,
    ) -> Option<AICall> {
        let ledger = self.ledger.as_ref()?;
        let now = Utc::now();
        let stage = if input_type == "query" {
            "embedding.query"
        } else {
            "embedding.generate"
        };
        let call = AICall {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            role: "embedding".into(),
            stage: stage.into(),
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
        tokens: i32,
        err: Option<&DomainError>,
    ) {
        let (Some(ledger), Some(mut call)) = (&self.ledger, call) else {
            return;
        };
        call.duration_ms = duration_ms;
        call.input_tokens = tokens;
        call.usage_known = tokens > 0;
        call.updated_at = Utc::now();
        if let Some(e) = err {
            call.status = "failed".into();
            call.failure_code = e.to_string();
        } else {
            call.status = "complete".into();
        }
        let _ = ledger.finish_ai_call(call).await;
    }
}

#[async_trait]
impl Embedder for EmbeddingService {
    async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult> {
        let mut results = self.embed_batch(vec![input]).await?;
        results
            .pop()
            .ok_or_else(|| DomainError::Internal("missing embedding result".into()))
    }

    async fn embed_batch(&self, inputs: Vec<EmbeddingInput>) -> DomainResult<Vec<EmbeddingResult>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(broker) = &self.broker {
            // The broker API accepts exactly one input per scoped, accounted call.
            let mut results = Vec::with_capacity(inputs.len());
            for input in inputs {
                let mut result = broker.embed(input).await?;
                l2_normalize_inplace(&mut result.vector);
                results.push(result);
            }
            return Ok(results);
        }
        let mut results: Vec<Option<EmbeddingResult>> = vec![None; inputs.len()];

        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        struct GroupKey {
            user_id: String,
            rt: EmbeddingRuntime,
            input_type: String,
            dimensions: usize,
        }

        struct GroupBatch {
            key: GroupKey,
            /// Maps unique text hash -> index in `unique_texts`.
            dedup: HashMap<String, usize>,
            unique_texts: Vec<String>,
            unique_cache_keys: Vec<String>,
            orig_indices: Vec<Vec<usize>>,
        }

        let mut resolved_items = Vec::with_capacity(inputs.len());
        let mut cache_keys = Vec::with_capacity(inputs.len());
        for input in inputs {
            let rt = self.resolve_runtime(&input).await?;
            let input_type = normalize_input_type(&input.input_type).to_string();
            let dimensions = self.effective_dimensions(input.dimensions);
            let text_hash = hex::encode(Sha256::digest(input.text.as_bytes()));
            let cache_key =
                make_embedding_cache_key(&input.user_id, &rt, &input_type, dimensions, &text_hash);
            cache_keys.push(cache_key.clone());
            resolved_items.push((input, rt, input_type, dimensions, text_hash, cache_key));
        }

        let batch_hits = self.get_cached_batch(&cache_keys).await;

        let mut group_order: Vec<GroupKey> = Vec::new();
        let mut groups: HashMap<GroupKey, GroupBatch> = HashMap::new();

        for (i, ((input, rt, input_type, dimensions, text_hash, cache_key), cached)) in
            resolved_items.into_iter().zip(batch_hits).enumerate()
        {
            if let Some(hit) = cached {
                results[i] = Some(hit);
                continue;
            }

            let gk = GroupKey {
                user_id: input.user_id,
                rt,
                input_type,
                dimensions,
            };
            let batch = groups.entry(gk.clone()).or_insert_with(|| {
                group_order.push(gk.clone());
                GroupBatch {
                    key: gk,
                    dedup: HashMap::new(),
                    unique_texts: Vec::new(),
                    unique_cache_keys: Vec::new(),
                    orig_indices: Vec::new(),
                }
            });

            if let Some(&uid) = batch.dedup.get(&text_hash) {
                batch.orig_indices[uid].push(i);
            } else {
                let uid = batch.unique_texts.len();
                batch.dedup.insert(text_hash, uid);
                batch.unique_texts.push(input.text);
                batch.unique_cache_keys.push(cache_key);
                batch.orig_indices.push(vec![i]);
            }
        }

        for gk in group_order {
            let Some(batch) = groups.remove(&gk) else {
                continue;
            };
            let total = batch.unique_texts.len();
            let mut offset = 0usize;
            while offset < total {
                let end = (offset + MAX_EMBEDDING_BATCH_SIZE).min(total);
                let slice = &batch.unique_texts[offset..end];
                let (model, vectors, total_tokens) = self
                    .execute_chunk(
                        &batch.key.user_id,
                        &batch.key.rt,
                        &batch.key.input_type,
                        batch.key.dimensions,
                        slice,
                    )
                    .await?;

                let mut to_cache = Vec::with_capacity(vectors.len());
                for (local_idx, vector) in vectors.into_iter().enumerate() {
                    let uid = offset + local_idx;
                    let res = EmbeddingResult {
                        model: model.clone(),
                        vector,
                        tokens: if local_idx == 0 { total_tokens } else { 0 },
                    };
                    to_cache.push((batch.unique_cache_keys[uid].clone(), res.clone()));
                    for (j, &orig_idx) in batch.orig_indices[uid].iter().enumerate() {
                        let mut item = res.clone();
                        if j > 0 {
                            item.tokens = 0;
                        }
                        results[orig_idx] = Some(item);
                    }
                }
                self.put_cached_batch(&to_cache).await;
                offset = end;
            }
        }

        results
            .into_iter()
            .map(|item| {
                item.ok_or_else(|| DomainError::Internal("missing embedding batch item".into()))
            })
            .collect()
    }
}

fn normalize_input_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "query" => "query",
        "document" => "document",
        _ => "",
    }
}

fn make_embedding_cache_key(
    user_id: &str,
    rt: &EmbeddingRuntime,
    input_type: &str,
    dimensions: usize,
    text_hash: &str,
) -> String {
    let mut h = Sha256::new();
    h.update(b"embed:v1:");
    h.update(user_id.as_bytes());
    h.update(b"|");
    h.update(rt.provider.as_str().as_bytes());
    h.update(b"|");
    h.update(rt.base_url.as_bytes());
    h.update(b"|");
    h.update(rt.model.as_bytes());
    h.update(b"|");
    h.update(input_type.as_bytes());
    h.update(b"|");
    h.update(dimensions.to_string().as_bytes());
    h.update(b"|");
    h.update(text_hash.as_bytes());
    format!("embed:vec:{}", hex::encode(h.finalize()))
}

fn l2_normalize_inplace(vec: &mut [f32]) {
    let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
    if norm_sq > 0.0 {
        let inv = (1.0 / norm_sq.sqrt()) as f32;
        for x in vec.iter_mut() {
            *x *= inv;
        }
    }
}
