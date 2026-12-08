//! Configuration and public request/response types for MemStation's local inference runtime.

use crate::cache::{DOC_TOKEN_LRU_MAX, QUERY_PREFIX_LRU_MAX, QUERY_PREFIX_LRU_MAX_BYTES};
use crate::error::{MetalError, Result};
use crate::kv_store::{
    DEFAULT_DOC_KV_DISK_BYTES, DEFAULT_DOC_KV_MIN_TOKENS, DEFAULT_DOC_KV_RAM_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

/// Operating mode for the local inference runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeMode {
    #[default]
    Off,
    Auto,
    Metal,
    Llama,
}

impl RuntimeMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Metal => "metal",
            Self::Llama => "llama",
        }
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl fmt::Display for RuntimeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RuntimeMode {
    type Err = MetalError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "metal" => Ok(Self::Metal),
            "llama" => Ok(Self::Llama),
            other => Err(MetalError::InvalidConfig(format!(
                "invalid local runtime mode {other:?}: expected off, auto, metal, or llama"
            ))),
        }
    }
}

/// Concrete local inference backend selected for the current host and model format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Metal,
    Llama,
}

impl BackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Metal => "metal",
            Self::Llama => "llama",
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Top-level configuration for `LocalRuntimeManager`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalRuntimeConfig {
    pub mode: RuntimeMode,
    /// Primary reranker Hugging Face repo ID, local directory, or `.gguf` file.
    pub model: String,
    /// Optional extra co-resident reranker models (at most 1 extra; max 2 total rerankers).
    pub extra_models: Vec<String>,
    /// Optional local causal embedding Hugging Face repo ID or local directory.
    pub embed_model: String,
    /// Optional Matryoshka truncation dimensions (0 = native model hidden_size).
    pub embed_dimensions: usize,
    /// Public alias exposed in rerank responses when using primary model.
    pub alias: String,
    /// Reranker prompt profile ("auto", "qwen3_reranker", "mxbai_rerank_v2", "bge_reranker_gemma", "generic_causal").
    pub profile: String,
    /// Path or binary name of `llama-server` for `.gguf` or non-macOS fallback.
    pub llama_bin: String,
    /// Optional loopback port for `llama-server` (0 = auto-allocate ephemeral port).
    pub port: u16,
    /// Optional bearer API key for `llama-server` loopback authentication.
    pub api_key: String,
    pub max_batch_docs: usize,
    pub max_batch_tokens: usize,
    pub max_doc_tokens: usize,
    pub cache_limit_mb: usize,
    pub parallel: usize,
    pub context_size: usize,
    pub batch_size: usize,
    pub ubatch_size: usize,
    pub startup_timeout: Duration,
    pub use_prefix_cache: bool,
    pub query_prefix_cache_max_entries: usize,
    pub query_prefix_cache_max_bytes: usize,
    pub doc_token_cache_max_entries: usize,
    /// KV cache quantization type passed to `llama-server` (`-ctk` / `-ctv`), default `"q8_0"`.
    /// Empty string or `"f16"` disables KV quantization.
    pub kv_cache_type: String,
    /// Prompt KV RAM cache budget in MiB passed to `llama-server` (`--cache-ram`), default `2048`.
    pub cache_ram_mb: usize,
    /// Optional local directory for persisting `TokenIDCache` snapshots and bounded
    /// Document-First INT8 KV files across restarts.
    pub cache_dir: Option<PathBuf>,
    /// Bounded RAM budget for Document-First INT8 KV cache entries (default 512 MiB).
    pub doc_kv_ram_bytes: usize,
    /// Bounded NVMe disk budget for Document-First INT8 KV cache entries (default 4 GiB).
    pub doc_kv_disk_bytes: usize,
    /// Minimum document token length eligible for Document-First KV caching (default 256).
    pub doc_kv_min_tokens: usize,
}

impl Default for LocalRuntimeConfig {
    fn default() -> Self {
        Self {
            mode: RuntimeMode::Off,
            model: String::new(),
            extra_models: Vec::new(),
            embed_model: String::new(),
            embed_dimensions: 0,
            alias: "local-ranker".to_string(),
            profile: "auto".to_string(),
            llama_bin: "llama-server".to_string(),
            port: 0,
            api_key: String::new(),
            max_batch_docs: 64,
            max_batch_tokens: 16_384,
            max_doc_tokens: 24_576,
            cache_limit_mb: 2048,
            parallel: 8,
            context_size: 32_768,
            batch_size: 8192,
            ubatch_size: 4096,
            startup_timeout: Duration::from_secs(120),
            use_prefix_cache: true,
            query_prefix_cache_max_entries: QUERY_PREFIX_LRU_MAX,
            query_prefix_cache_max_bytes: QUERY_PREFIX_LRU_MAX_BYTES,
            doc_token_cache_max_entries: DOC_TOKEN_LRU_MAX,
            kv_cache_type: "q8_0".to_string(),
            cache_ram_mb: 2048,
            cache_dir: None,
            doc_kv_ram_bytes: DEFAULT_DOC_KV_RAM_BYTES,
            doc_kv_disk_bytes: DEFAULT_DOC_KV_DISK_BYTES,
            doc_kv_min_tokens: DEFAULT_DOC_KV_MIN_TOKENS,
        }
    }
}

impl LocalRuntimeConfig {
    pub fn normalized(mut self) -> Self {
        let def = Self::default();
        self.model = self.model.trim().to_string();
        self.extra_models = clean_model_list(&self.extra_models);
        self.embed_model = self.embed_model.trim().to_string();
        self.alias = self.alias.trim().to_string();
        if self.alias.is_empty() {
            self.alias = def.alias;
        }
        self.profile = self.profile.trim().to_ascii_lowercase();
        if self.profile.is_empty() {
            self.profile = def.profile;
        }
        self.llama_bin = self.llama_bin.trim().to_string();
        if self.llama_bin.is_empty() {
            self.llama_bin = def.llama_bin;
        }
        self.api_key = self.api_key.trim().to_string();
        if self.max_batch_docs == 0 {
            self.max_batch_docs = def.max_batch_docs;
        }
        if self.max_batch_tokens == 0 {
            self.max_batch_tokens = def.max_batch_tokens;
        }
        if self.max_doc_tokens == 0 {
            self.max_doc_tokens = def.max_doc_tokens;
        }
        if self.cache_limit_mb == 0 {
            self.cache_limit_mb = def.cache_limit_mb;
        }
        if self.parallel == 0 {
            self.parallel = def.parallel;
        }
        if self.context_size == 0 {
            self.context_size = def.context_size;
        }
        if self.batch_size == 0 {
            self.batch_size = def.batch_size;
        }
        if self.ubatch_size == 0 {
            self.ubatch_size = def.ubatch_size;
        }
        if self.startup_timeout.is_zero() {
            self.startup_timeout = def.startup_timeout;
        }
        if self.query_prefix_cache_max_entries == 0 {
            self.query_prefix_cache_max_entries = def.query_prefix_cache_max_entries;
        }
        if self.query_prefix_cache_max_bytes == 0 {
            self.query_prefix_cache_max_bytes = def.query_prefix_cache_max_bytes;
        }
        if self.doc_token_cache_max_entries == 0 {
            self.doc_token_cache_max_entries = def.doc_token_cache_max_entries;
        }
        self.kv_cache_type = self.kv_cache_type.trim().to_ascii_lowercase();
        if self.cache_ram_mb == 0 {
            self.cache_ram_mb = self.cache_limit_mb;
        }
        if self.doc_kv_ram_bytes == 0 {
            self.doc_kv_ram_bytes = def.doc_kv_ram_bytes;
        }
        if self.doc_kv_min_tokens == 0 {
            self.doc_kv_min_tokens = def.doc_kv_min_tokens;
        }
        self
    }

    pub fn enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    pub fn validate(&self) -> Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        if self.model.trim().is_empty()
            && self.extra_models.is_empty()
            && self.embed_model.trim().is_empty()
        {
            return Err(MetalError::InvalidConfig(
                "at least one rerank model or embed_model is required when local runtime is enabled"
                    .to_string(),
            ));
        }
        let all_rerank = self.all_rerank_models();
        if all_rerank.len() > 2 {
            return Err(MetalError::InvalidConfig(format!(
                "at most 2 concurrent rerank models are supported, got {}",
                all_rerank.len()
            )));
        }
        if self.embed_dimensions > 8192 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid embed_dimensions {}",
                self.embed_dimensions
            )));
        }
        if self.max_batch_docs > 512 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid max_batch_docs {}",
                self.max_batch_docs
            )));
        }
        if self.max_batch_tokens > 262_144 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid max_batch_tokens {}",
                self.max_batch_tokens
            )));
        }
        if self.max_doc_tokens > 131_072 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid max_doc_tokens {}",
                self.max_doc_tokens
            )));
        }
        if self.cache_limit_mb > 65_536 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid cache_limit_mb {}",
                self.cache_limit_mb
            )));
        }
        if self.parallel > 64 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid parallel {}",
                self.parallel
            )));
        }
        if self.context_size > 262_144 {
            return Err(MetalError::InvalidConfig(format!(
                "invalid context_size {}",
                self.context_size
            )));
        }
        if self.startup_timeout > Duration::from_secs(30 * 60) {
            return Err(MetalError::InvalidConfig(format!(
                "invalid startup_timeout {:?}",
                self.startup_timeout
            )));
        }
        Ok(())
    }

    /// Returns deduplicated list of configured rerank models (`model` + `extra_models`).
    pub fn all_rerank_models(&self) -> Vec<String> {
        let mut raw = Vec::with_capacity(1 + self.extra_models.len());
        if !self.model.trim().is_empty() {
            raw.push(self.model.clone());
        }
        raw.extend(self.extra_models.iter().cloned());
        clean_model_list(&raw)
    }
}

/// Configuration for a single loaded `RerankEngine`.
#[derive(Debug, Clone)]
pub struct RerankEngineConfig {
    pub model_id: String,
    pub alias: String,
    pub profile: String,
    pub max_batch_docs: usize,
    pub max_batch_tokens: usize,
    pub max_doc_tokens: usize,
    pub use_prefix_cache: bool,
    pub query_prefix_cache_max_entries: usize,
    pub query_prefix_cache_max_bytes: usize,
    pub doc_token_cache_max_entries: usize,
    pub cache_dir: Option<PathBuf>,
    pub doc_kv_ram_bytes: usize,
    pub doc_kv_disk_bytes: usize,
    pub doc_kv_min_tokens: usize,
}

impl RerankEngineConfig {
    pub fn new(model_id: impl Into<String>) -> Self {
        let id = model_id.into();
        Self {
            alias: id.clone(),
            model_id: id,
            profile: "auto".to_string(),
            max_batch_docs: 64,
            max_batch_tokens: 16_384,
            max_doc_tokens: 24_576,
            use_prefix_cache: true,
            query_prefix_cache_max_entries: QUERY_PREFIX_LRU_MAX,
            query_prefix_cache_max_bytes: QUERY_PREFIX_LRU_MAX_BYTES,
            doc_token_cache_max_entries: DOC_TOKEN_LRU_MAX,
            cache_dir: None,
            doc_kv_ram_bytes: DEFAULT_DOC_KV_RAM_BYTES,
            doc_kv_disk_bytes: DEFAULT_DOC_KV_DISK_BYTES,
            doc_kv_min_tokens: DEFAULT_DOC_KV_MIN_TOKENS,
        }
    }
}

/// Configuration for a single loaded `EmbeddingEngine`.
#[derive(Debug, Clone)]
pub struct EmbedEngineConfig {
    pub model_id: String,
    pub default_dimensions: usize,
    pub max_batch_docs: usize,
    pub max_batch_tokens: usize,
    pub max_doc_tokens: usize,
    pub token_cache_max_entries: usize,
    pub use_prefix_cache: bool,
}

impl EmbedEngineConfig {
    pub fn new(model_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            default_dimensions: 0,
            max_batch_docs: 64,
            max_batch_tokens: 16_384,
            max_doc_tokens: 8192,
            token_cache_max_entries: DOC_TOKEN_LRU_MAX,
            use_prefix_cache: true,
        }
    }
}

/// Returns true if the model string points to a `.gguf` file.
pub fn is_gguf_model(model: &str) -> bool {
    model.trim().to_ascii_lowercase().ends_with(".gguf")
}

/// Returns true if compiled and running on macOS Apple Silicon (`macos` + `aarch64`).
pub const fn is_apple_silicon() -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

/// Resolved backend selection for a validated config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBackend {
    pub backend: BackendKind,
    pub is_apple_silicon: bool,
}

/// Resolves which backend (`Metal` vs `Llama`) should serve the given configuration.
pub fn resolve_backend(cfg: &LocalRuntimeConfig, apple_silicon: bool) -> Result<ResolvedBackend> {
    let cfg = cfg.clone().normalized();
    cfg.validate()?;
    if !cfg.enabled() {
        return Err(MetalError::InvalidConfig(
            "local runtime is disabled".to_string(),
        ));
    }

    let any_gguf = cfg.all_rerank_models().iter().any(|m| is_gguf_model(m))
        || (!cfg.embed_model.is_empty() && is_gguf_model(&cfg.embed_model));

    match cfg.mode {
        RuntimeMode::Metal => {
            if !apple_silicon {
                return Err(MetalError::UnsupportedPlatform(
                    "pure-Rust Metal backend requires macOS Apple Silicon (macos/aarch64)"
                        .to_string(),
                ));
            }
            if any_gguf {
                return Err(MetalError::InvalidConfig(
                    "Metal backend requires Hugging Face safetensors directories or repo IDs, not .gguf files"
                        .to_string(),
                ));
            }
            Ok(ResolvedBackend {
                backend: BackendKind::Metal,
                is_apple_silicon: true,
            })
        }
        RuntimeMode::Llama => Ok(ResolvedBackend {
            backend: BackendKind::Llama,
            is_apple_silicon: apple_silicon,
        }),
        RuntimeMode::Auto => {
            if apple_silicon && !any_gguf {
                Ok(ResolvedBackend {
                    backend: BackendKind::Metal,
                    is_apple_silicon: true,
                })
            } else {
                Ok(ResolvedBackend {
                    backend: BackendKind::Llama,
                    is_apple_silicon: apple_silicon,
                })
            }
        }
        RuntimeMode::Off => Err(MetalError::InvalidConfig(
            "local runtime is disabled".to_string(),
        )),
    }
}

/// Clean & deduplicate a list of model IDs while preserving order.
pub fn clean_model_list(models: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(models.len());
    for raw in models {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Single scored document in a rerank response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankResult {
    pub index: usize,
    pub relevance_score: f64,
}

/// Execution telemetry for a rerank pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RerankMeta {
    pub batches: usize,
    pub prefix_tokens: usize,
    pub doc_tokens: usize,
    pub dedup_saved: usize,
    pub gpu_ms: f64,
    pub kernel: String,
    pub coalesced_requests: usize,
}

/// Output of a single-stage rerank call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RerankOutput {
    pub model: String,
    pub results: Vec<RerankResult>,
    pub meta: RerankMeta,
}

/// Execution telemetry for a two-stage cascade rerank call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CascadeMeta {
    pub stage1_ms: f64,
    pub stage2_ms: f64,
    pub stage1_batches: usize,
    pub stage2_batches: usize,
    pub stage2_candidates: usize,
    pub prefix_tokens: usize,
    pub doc_tokens: usize,
}

/// Output of a single-call two-stage rerank cascade.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CascadeOutput {
    pub stage1_model: String,
    pub stage2_model: String,
    pub stage1_results: Vec<RerankResult>,
    pub stage2_results: Vec<RerankResult>,
    pub stage2_error: Option<String>,
    pub meta: CascadeMeta,
}

/// Input role for asymmetric embedding models (e.g. Qwen3-Embedding / E5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EmbedInputType {
    #[default]
    Auto,
    Query,
    Document,
}

impl EmbedInputType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "",
            Self::Query => "query",
            Self::Document => "document",
        }
    }
}

/// Execution telemetry for an embedding pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbedMeta {
    pub batches: usize,
    pub prompt_tokens: usize,
    pub dedup_saved: usize,
    pub dimensions: usize,
    pub gpu_ms: f64,
    pub kernel: String,
    pub coalesced_requests: usize,
}

/// Output of an embedding call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbedOutput {
    pub model: String,
    pub embeddings: Vec<Vec<f32>>,
    pub prompt_tokens: usize,
    pub meta: EmbedMeta,
}

/// Health and inventory snapshot of `LocalRuntimeManager`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeHealth {
    pub metal_supported: bool,
    pub backend: Option<BackendKind>,
    pub state: String,
    pub active_model: Option<String>,
    pub active_models: Vec<String>,
    pub active_embed_model: Option<String>,
    pub embed_dimensions: usize,
    pub embed_profile: Option<String>,
    pub embed_kernel: Option<String>,
    pub profile: Option<String>,
    pub profiles: HashMap<String, String>,
    pub kernels: HashMap<String, String>,
    pub device: String,
    pub prefix_cache: bool,
    pub cached_models: Vec<String>,
    pub cached_embed_models: Vec<String>,
    pub error: Option<String>,
}

/// Per-model KV and tokenization cache telemetry for a resident `RerankEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RerankerKvStats {
    pub model_id: String,
    pub profile: String,
    pub kernel: String,
    pub doc_first: bool,
    pub prefix_cache_enabled: bool,
    pub static_kv_bytes: usize,
    pub query_kv_entries: usize,
    pub query_kv_bytes: usize,
    pub query_kv_hits: u64,
    pub query_kv_misses: u64,
    pub token_cache_entries: usize,
    pub token_cache_capacity: usize,
    pub token_cache_hits: u64,
    pub token_cache_misses: u64,
    pub doc_kv: Option<crate::kv_store::KvStoreStats>,
}

/// KV and tokenization cache telemetry for the resident `EmbeddingEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbeddingKvStats {
    pub model_id: String,
    pub profile: String,
    pub kernel: String,
    pub static_query_kv_active: bool,
    pub static_query_prefix_len: usize,
    pub static_query_kv_bytes: usize,
    pub token_cache_entries: usize,
    pub token_cache_capacity: usize,
    pub token_cache_hits: u64,
    pub token_cache_misses: u64,
}

/// Aggregated KV and tokenization cache telemetry across `LocalRuntimeManager`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalKvCacheStats {
    pub backend: Option<BackendKind>,
    pub state: String,
    pub device: String,
    pub cache_dir: Option<String>,
    pub llama_kv_cache_type: Option<String>,
    pub llama_cache_ram_mb: Option<usize>,
    pub rerankers: Vec<RerankerKvStats>,
    pub embedding: Option<EmbeddingKvStats>,
}
