//! Runtime system configuration persisted via [`SystemConfigRepository`] with
//! atomic hot-reload hooks across gateway, memory engine, reranker, cache, rate limiter,
//! and multimodal subsystems.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use memstation_config::{Config, MultimodalConfig};
use memstation_domain::{
    DomainError, DomainResult, ProcessingPolicy, Provider, parse_rerank_model,
};
use memstation_store::{SystemConfigRepository, SystemSettingRecord};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

pub const DEFAULT_SYSTEM_SETTING_ID: &str = "default";

/// Effective runtime system configuration snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemConfigSnapshot {
    pub default_provider: Provider,
    pub internal_default_provider: Provider,
    pub vector_store_backend: String,
    pub conversation_timeout_seconds: i32,
    pub provider_timeout_seconds: i32,
    pub message_threshold: i32,
    pub token_threshold: i32,
    pub max_context_tokens: i32,
    pub max_injection_tokens: i32,
    pub rerank_model: String,
    pub rerank_stage2_model: String,
    pub rerank_cascade_top_k: usize,
    pub rerank_candidate_multiplier: usize,
    pub rerank_min_candidates: usize,
    pub rerank_max_candidates: usize,
    pub memory_relation_max_hops: usize,
    pub memory_relation_hop_decay_lambda: f64,
    pub memory_relation_hop_decay_exponent: f64,
    pub rate_limit_rps: u32,
    pub rate_limit_burst: u32,
    pub cache_ttl_seconds: u64,
    pub cors_allowed_origins: Vec<String>,
    pub session_cookie_cross_site: bool,
    pub multimodal_enabled: bool,
    pub multimodal_storage_backend: String,
    pub multimodal_storage_local_root: String,
    pub multimodal_storage_bucket: String,
    pub multimodal_extract_image_model: String,
    pub multimodal_extract_audio_model: String,
    pub multimodal_extract_video_model: String,
    pub multimodal_extract_file_model: String,
    pub multimodal_audio_transcription_enabled: bool,
    pub multimodal_video_frame_sampling_enabled: bool,
    pub multimodal_max_asset_bytes: i64,
    pub multimodal_allowed_mime_types: Vec<String>,
    pub processing_policy: ProcessingPolicy,
}

impl SystemConfigSnapshot {
    pub fn from_config(cfg: &Config, processing_policy: ProcessingPolicy) -> Self {
        Self {
            default_provider: cfg.default_provider.clone(),
            internal_default_provider: cfg.internal_default_provider.clone(),
            vector_store_backend: cfg.vector_store_backend.clone(),
            conversation_timeout_seconds: (cfg.conversation_timeout_minutes.max(1) * 60) as i32,
            provider_timeout_seconds: cfg.provider_timeout_seconds.max(1) as i32,
            message_threshold: cfg.message_threshold,
            token_threshold: cfg.token_threshold,
            max_context_tokens: cfg.max_context_tokens,
            max_injection_tokens: cfg.max_injection_tokens,
            rerank_model: cfg.rerank_model.clone(),
            rerank_stage2_model: cfg.rerank_stage2_model.clone(),
            rerank_cascade_top_k: cfg.rerank_cascade_top_k,
            rerank_candidate_multiplier: cfg.rerank_candidate_multiplier,
            rerank_min_candidates: cfg.rerank_min_candidates,
            rerank_max_candidates: cfg.rerank_max_candidates,
            memory_relation_max_hops: cfg.memory_relation_max_hops,
            memory_relation_hop_decay_lambda: cfg.memory_relation_hop_decay_lambda,
            memory_relation_hop_decay_exponent: cfg.memory_relation_hop_decay_exponent,
            rate_limit_rps: cfg.rate_limit_rps,
            rate_limit_burst: cfg.rate_limit_burst,
            cache_ttl_seconds: cfg.cache_ttl_seconds,
            cors_allowed_origins: cfg.cors_allowed_origins.clone(),
            session_cookie_cross_site: cfg.session_cookie_cross_site,
            multimodal_enabled: cfg.multimodal.enabled,
            multimodal_storage_backend: cfg.multimodal.storage_backend.clone(),
            multimodal_storage_local_root: cfg.multimodal.storage_local_root.clone(),
            multimodal_storage_bucket: cfg.multimodal.storage_bucket.clone(),
            multimodal_extract_image_model: cfg.multimodal.image_model.clone(),
            multimodal_extract_audio_model: cfg.multimodal.audio_model.clone(),
            multimodal_extract_video_model: cfg.multimodal.video_model.clone(),
            multimodal_extract_file_model: cfg.multimodal.file_model.clone(),
            multimodal_audio_transcription_enabled: cfg.multimodal.audio_transcription_enabled,
            multimodal_video_frame_sampling_enabled: cfg.multimodal.video_frame_sampling_enabled,
            multimodal_max_asset_bytes: cfg.multimodal.max_asset_bytes,
            multimodal_allowed_mime_types: cfg.multimodal.allowed_mime_types.clone(),
            processing_policy,
        }
    }

    pub fn multimodal_config(&self) -> MultimodalConfig {
        MultimodalConfig {
            enabled: self.multimodal_enabled,
            storage_backend: self.multimodal_storage_backend.clone(),
            storage_local_root: self.multimodal_storage_local_root.clone(),
            storage_bucket: self.multimodal_storage_bucket.clone(),
            image_model: self.multimodal_extract_image_model.clone(),
            audio_model: self.multimodal_extract_audio_model.clone(),
            video_model: self.multimodal_extract_video_model.clone(),
            file_model: self.multimodal_extract_file_model.clone(),
            audio_transcription_enabled: self.multimodal_audio_transcription_enabled,
            video_frame_sampling_enabled: self.multimodal_video_frame_sampling_enabled,
            max_asset_bytes: self.multimodal_max_asset_bytes,
            allowed_mime_types: self.multimodal_allowed_mime_types.clone(),
        }
    }

    pub fn validate(&self) -> DomainResult<()> {
        if !Provider::chat_providers().contains(&self.default_provider) {
            return Err(DomainError::Validation(format!(
                "unsupported default_provider: {}",
                self.default_provider
            )));
        }
        if !Provider::chat_providers().contains(&self.internal_default_provider) {
            return Err(DomainError::Validation(format!(
                "unsupported internal_default_provider: {}",
                self.internal_default_provider
            )));
        }
        if !matches!(
            self.vector_store_backend.as_str(),
            "pgvector" | "qdrant" | "milvus" | "memory"
        ) {
            return Err(DomainError::Validation(format!(
                "unsupported vector_store_backend: {}",
                self.vector_store_backend
            )));
        }
        if self.conversation_timeout_seconds < 30 || self.conversation_timeout_seconds > 86_400 {
            return Err(DomainError::Validation(
                "conversation_timeout_seconds must be between 30 and 86400".into(),
            ));
        }
        if self.provider_timeout_seconds < 1 || self.provider_timeout_seconds > 600 {
            return Err(DomainError::Validation(
                "provider_timeout_seconds must be between 1 and 600".into(),
            ));
        }
        if self.message_threshold < 1 || self.token_threshold < 256 {
            return Err(DomainError::Validation(
                "message_threshold must be >= 1 and token_threshold >= 256".into(),
            ));
        }
        if self.max_context_tokens < 256 || self.max_injection_tokens < 64 {
            return Err(DomainError::Validation(
                "max_context_tokens must be >= 256 and max_injection_tokens >= 64".into(),
            ));
        }
        if !self.rerank_model.trim().is_empty() {
            parse_rerank_model(&self.rerank_model)?;
        }
        if !self.rerank_stage2_model.trim().is_empty() {
            parse_rerank_model(&self.rerank_stage2_model)?;
            if self.rerank_model.trim().is_empty() {
                return Err(DomainError::Validation(
                    "rerank_stage2_model requires rerank_model to be configured".into(),
                ));
            }
        }
        if self.rerank_cascade_top_k == 0 || self.rerank_cascade_top_k > 200 {
            return Err(DomainError::Validation(
                "rerank_cascade_top_k must be between 1 and 200".into(),
            ));
        }
        if self.rerank_candidate_multiplier == 0 || self.rerank_candidate_multiplier > 16 {
            return Err(DomainError::Validation(
                "rerank_candidate_multiplier must be between 1 and 16".into(),
            ));
        }
        if self.rerank_min_candidates == 0
            || self.rerank_max_candidates == 0
            || self.rerank_min_candidates > self.rerank_max_candidates
            || self.rerank_max_candidates > 200
        {
            return Err(DomainError::Validation(
                "rerank candidate bounds must satisfy 1 <= min <= max <= 200".into(),
            ));
        }
        if self.memory_relation_max_hops == 0 || self.memory_relation_max_hops > 4 {
            return Err(DomainError::Validation(
                "memory_relation_max_hops must be between 1 and 4".into(),
            ));
        }
        if !self.memory_relation_hop_decay_lambda.is_finite()
            || !(0.0..=2.0).contains(&self.memory_relation_hop_decay_lambda)
        {
            return Err(DomainError::Validation(
                "memory_relation_hop_decay_lambda must be in [0.0, 2.0]".into(),
            ));
        }
        if !self.memory_relation_hop_decay_exponent.is_finite()
            || !(0.1..=3.0).contains(&self.memory_relation_hop_decay_exponent)
        {
            return Err(DomainError::Validation(
                "memory_relation_hop_decay_exponent must be in [0.1, 3.0]".into(),
            ));
        }
        if self.cache_ttl_seconds == 0 || self.cache_ttl_seconds > 86_400 {
            return Err(DomainError::Validation(
                "cache_ttl_seconds must be between 1 and 86400".into(),
            ));
        }
        if self.multimodal_max_asset_bytes <= 0 {
            return Err(DomainError::Validation(
                "multimodal_max_asset_bytes must be positive".into(),
            ));
        }
        Ok(())
    }
}

/// Partial update patch for [`SystemConfigService::update`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemConfigPatch {
    pub default_provider: Option<Provider>,
    pub internal_default_provider: Option<Provider>,
    pub vector_store_backend: Option<String>,
    pub conversation_timeout_seconds: Option<i32>,
    pub provider_timeout_seconds: Option<i32>,
    pub message_threshold: Option<i32>,
    pub token_threshold: Option<i32>,
    pub max_context_tokens: Option<i32>,
    pub max_injection_tokens: Option<i32>,
    pub rerank_model: Option<String>,
    pub rerank_stage2_model: Option<String>,
    pub rerank_cascade_top_k: Option<usize>,
    pub rerank_candidate_multiplier: Option<usize>,
    pub rerank_min_candidates: Option<usize>,
    pub rerank_max_candidates: Option<usize>,
    pub memory_relation_max_hops: Option<usize>,
    pub memory_relation_hop_decay_lambda: Option<f64>,
    pub memory_relation_hop_decay_exponent: Option<f64>,
    pub rate_limit_rps: Option<u32>,
    pub rate_limit_burst: Option<u32>,
    pub cache_ttl_seconds: Option<u64>,
    pub cors_allowed_origins: Option<Vec<String>>,
    pub session_cookie_cross_site: Option<bool>,
    pub multimodal_enabled: Option<bool>,
    pub multimodal_storage_backend: Option<String>,
    pub multimodal_storage_local_root: Option<String>,
    pub multimodal_storage_bucket: Option<String>,
    pub multimodal_extract_image_model: Option<String>,
    pub multimodal_extract_audio_model: Option<String>,
    pub multimodal_extract_video_model: Option<String>,
    pub multimodal_extract_file_model: Option<String>,
    pub multimodal_audio_transcription_enabled: Option<bool>,
    pub multimodal_video_frame_sampling_enabled: Option<bool>,
    pub multimodal_max_asset_bytes: Option<i64>,
    pub multimodal_allowed_mime_types: Option<Vec<String>>,
    /// Field names explicitly cleared back to environment defaults.
    #[serde(default)]
    pub clear_fields: Vec<String>,
}

/// Metadata describing whether a runtime field is live-applied and its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemFieldMeta {
    pub apply_mode: &'static str,
    pub source: &'static str,
    pub category: &'static str,
}

pub type RerankConfigHook = Arc<dyn Fn(String, String, usize, usize, usize, usize) + Send + Sync>;
pub type RelationRecallHook = Arc<dyn Fn(usize, f64, f64) + Send + Sync>;

/// Live atomic reload hooks invoked whenever [`SystemConfigService`] loads or updates settings.
#[derive(Default)]
pub struct SystemConfigHooks {
    pub on_default_provider: Option<Arc<dyn Fn(Provider) + Send + Sync>>,
    pub on_internal_default_provider: Option<Arc<dyn Fn(Provider) + Send + Sync>>,
    pub on_provider_timeout: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
    pub on_conversation_timeout: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
    pub on_thresholds: Option<Arc<dyn Fn(i32, i32) + Send + Sync>>,
    pub on_max_context_tokens: Option<Arc<dyn Fn(i32) + Send + Sync>>,
    pub on_max_injection_tokens: Option<Arc<dyn Fn(i32) + Send + Sync>>,
    pub on_rerank_config: Option<RerankConfigHook>,
    pub on_relation_recall: Option<RelationRecallHook>,
    pub on_rate_limit: Option<Arc<dyn Fn(u32, u32) + Send + Sync>>,
    pub on_cache_ttl: Option<Arc<dyn Fn(Duration) + Send + Sync>>,
    pub on_cors_origins: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    pub on_multimodal: Option<Arc<dyn Fn(MultimodalConfig) + Send + Sync>>,
}

/// Manages runtime system configuration with durable DB overrides and atomic reload hooks.
pub struct SystemConfigService {
    repo: Option<Arc<dyn SystemConfigRepository>>,
    defaults: SystemConfigSnapshot,
    overrides: RwLock<SystemConfigPatch>,
    effective: RwLock<SystemConfigSnapshot>,
    hooks: RwLock<SystemConfigHooks>,
}

impl SystemConfigService {
    pub fn new(
        cfg: &Config,
        processing_policy: ProcessingPolicy,
        repo: Option<Arc<dyn SystemConfigRepository>>,
    ) -> Self {
        let defaults = SystemConfigSnapshot::from_config(cfg, processing_policy);
        Self {
            repo,
            effective: RwLock::new(defaults.clone()),
            defaults,
            overrides: RwLock::new(SystemConfigPatch::default()),
            hooks: RwLock::new(SystemConfigHooks::default()),
        }
    }

    pub fn set_hooks(&self, hooks: SystemConfigHooks) {
        *self.hooks.write() = hooks;
    }

    /// Loads persisted system overrides from [`SystemConfigRepository`] and applies live hooks.
    pub async fn bootstrap(&self) -> DomainResult<SystemConfigSnapshot> {
        let Some(repo) = &self.repo else {
            let snap = self.snapshot();
            self.apply_hooks(&snap);
            return Ok(snap);
        };
        if let Some(rec) = repo.get_system_setting(DEFAULT_SYSTEM_SETTING_ID).await? {
            let patch = patch_from_record(&rec);
            let merged = self.merge(&patch);
            merged.validate()?;
            *self.overrides.write() = patch;
            *self.effective.write() = merged.clone();
            self.apply_hooks(&merged);
            return Ok(merged);
        }
        let snap = self.snapshot();
        self.apply_hooks(&snap);
        Ok(snap)
    }

    pub fn snapshot(&self) -> SystemConfigSnapshot {
        self.effective.read().clone()
    }

    pub fn defaults(&self) -> &SystemConfigSnapshot {
        &self.defaults
    }

    /// Validates, persists, and atomically applies a configuration patch via reload hooks.
    pub async fn update(&self, patch: SystemConfigPatch) -> DomainResult<SystemConfigSnapshot> {
        let mut next_overrides = self.overrides.read().clone();
        apply_patch(&mut next_overrides, patch);
        let next_effective = self.merge(&next_overrides);
        next_effective.validate()?;

        if let Some(repo) = &self.repo {
            let rec = record_from_patch(&next_overrides);
            repo.upsert_system_setting(rec).await?;
        }

        *self.overrides.write() = next_overrides;
        *self.effective.write() = next_effective.clone();
        self.apply_hooks(&next_effective);
        Ok(next_effective)
    }

    /// Clears all runtime overrides back to environment defaults.
    pub async fn reset(&self) -> DomainResult<SystemConfigSnapshot> {
        let empty = SystemConfigPatch::default();
        if let Some(repo) = &self.repo {
            repo.upsert_system_setting(record_from_patch(&empty))
                .await?;
        }
        *self.overrides.write() = empty;
        *self.effective.write() = self.defaults.clone();
        self.apply_hooks(&self.defaults);
        Ok(self.defaults.clone())
    }

    /// Returns per-field source (`"override"` vs `"default"`) and apply-mode metadata.
    pub fn field_metadata(&self) -> HashMap<&'static str, SystemFieldMeta> {
        let ov = self.overrides.read();
        let meta =
            |overridden: bool, apply_mode: &'static str, category: &'static str| SystemFieldMeta {
                apply_mode,
                source: if overridden { "override" } else { "default" },
                category,
            };
        HashMap::from([
            (
                "default_provider",
                meta(ov.default_provider.is_some(), "live", "gateway"),
            ),
            (
                "internal_default_provider",
                meta(ov.internal_default_provider.is_some(), "live", "memory"),
            ),
            (
                "vector_store_backend",
                meta(ov.vector_store_backend.is_some(), "restart", "storage"),
            ),
            (
                "conversation_timeout_seconds",
                meta(
                    ov.conversation_timeout_seconds.is_some(),
                    "live",
                    "conversation",
                ),
            ),
            (
                "provider_timeout_seconds",
                meta(ov.provider_timeout_seconds.is_some(), "live", "gateway"),
            ),
            (
                "message_threshold",
                meta(ov.message_threshold.is_some(), "live", "conversation"),
            ),
            (
                "token_threshold",
                meta(ov.token_threshold.is_some(), "live", "conversation"),
            ),
            (
                "max_context_tokens",
                meta(ov.max_context_tokens.is_some(), "live", "gateway"),
            ),
            (
                "max_injection_tokens",
                meta(ov.max_injection_tokens.is_some(), "live", "memory"),
            ),
            (
                "rerank_model",
                meta(ov.rerank_model.is_some(), "live", "rerank"),
            ),
            (
                "rerank_stage2_model",
                meta(ov.rerank_stage2_model.is_some(), "live", "rerank"),
            ),
            (
                "rerank_cascade_top_k",
                meta(ov.rerank_cascade_top_k.is_some(), "live", "rerank"),
            ),
            (
                "rerank_candidate_multiplier",
                meta(ov.rerank_candidate_multiplier.is_some(), "live", "rerank"),
            ),
            (
                "rerank_min_candidates",
                meta(ov.rerank_min_candidates.is_some(), "live", "rerank"),
            ),
            (
                "rerank_max_candidates",
                meta(ov.rerank_max_candidates.is_some(), "live", "rerank"),
            ),
            (
                "memory_relation_max_hops",
                meta(ov.memory_relation_max_hops.is_some(), "live", "memory"),
            ),
            (
                "memory_relation_hop_decay_lambda",
                meta(
                    ov.memory_relation_hop_decay_lambda.is_some(),
                    "live",
                    "memory",
                ),
            ),
            (
                "memory_relation_hop_decay_exponent",
                meta(
                    ov.memory_relation_hop_decay_exponent.is_some(),
                    "live",
                    "memory",
                ),
            ),
            (
                "rate_limit_rps",
                meta(ov.rate_limit_rps.is_some(), "live", "security"),
            ),
            (
                "rate_limit_burst",
                meta(ov.rate_limit_burst.is_some(), "live", "security"),
            ),
            (
                "cache_ttl_seconds",
                meta(ov.cache_ttl_seconds.is_some(), "live", "cache"),
            ),
            (
                "cors_allowed_origins",
                meta(ov.cors_allowed_origins.is_some(), "live", "security"),
            ),
            (
                "session_cookie_cross_site",
                meta(ov.session_cookie_cross_site.is_some(), "live", "security"),
            ),
            (
                "multimodal_enabled",
                meta(ov.multimodal_enabled.is_some(), "live", "multimodal"),
            ),
        ])
    }

    fn merge(&self, ov: &SystemConfigPatch) -> SystemConfigSnapshot {
        let mut s = self.defaults.clone();
        if let Some(ref v) = ov.default_provider {
            s.default_provider = v.clone();
        }
        if let Some(ref v) = ov.internal_default_provider {
            s.internal_default_provider = v.clone();
        }
        if let Some(ref v) = ov.vector_store_backend {
            s.vector_store_backend = v.trim().to_ascii_lowercase();
        }
        if let Some(v) = ov.conversation_timeout_seconds {
            s.conversation_timeout_seconds = v;
        }
        if let Some(v) = ov.provider_timeout_seconds {
            s.provider_timeout_seconds = v;
        }
        if let Some(v) = ov.message_threshold {
            s.message_threshold = v;
        }
        if let Some(v) = ov.token_threshold {
            s.token_threshold = v;
        }
        if let Some(v) = ov.max_context_tokens {
            s.max_context_tokens = v;
        }
        if let Some(v) = ov.max_injection_tokens {
            s.max_injection_tokens = v;
        }
        if let Some(ref v) = ov.rerank_model {
            s.rerank_model = v.trim().to_string();
        }
        if let Some(ref v) = ov.rerank_stage2_model {
            s.rerank_stage2_model = v.trim().to_string();
        }
        if let Some(v) = ov.rerank_cascade_top_k {
            s.rerank_cascade_top_k = v;
        }
        if let Some(v) = ov.rerank_candidate_multiplier {
            s.rerank_candidate_multiplier = v;
        }
        if let Some(v) = ov.rerank_min_candidates {
            s.rerank_min_candidates = v;
        }
        if let Some(v) = ov.rerank_max_candidates {
            s.rerank_max_candidates = v;
        }
        if let Some(v) = ov.memory_relation_max_hops {
            s.memory_relation_max_hops = v;
        }
        if let Some(v) = ov.memory_relation_hop_decay_lambda {
            s.memory_relation_hop_decay_lambda = v;
        }
        if let Some(v) = ov.memory_relation_hop_decay_exponent {
            s.memory_relation_hop_decay_exponent = v;
        }
        if let Some(v) = ov.rate_limit_rps {
            s.rate_limit_rps = v;
        }
        if let Some(v) = ov.rate_limit_burst {
            s.rate_limit_burst = v;
        }
        if let Some(v) = ov.cache_ttl_seconds {
            s.cache_ttl_seconds = v;
        }
        if let Some(ref v) = ov.cors_allowed_origins {
            s.cors_allowed_origins = v.clone();
        }
        if let Some(v) = ov.session_cookie_cross_site {
            s.session_cookie_cross_site = v;
        }
        if let Some(v) = ov.multimodal_enabled {
            s.multimodal_enabled = v;
        }
        if let Some(ref v) = ov.multimodal_storage_backend {
            s.multimodal_storage_backend = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_storage_local_root {
            s.multimodal_storage_local_root = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_storage_bucket {
            s.multimodal_storage_bucket = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_extract_image_model {
            s.multimodal_extract_image_model = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_extract_audio_model {
            s.multimodal_extract_audio_model = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_extract_video_model {
            s.multimodal_extract_video_model = v.trim().to_string();
        }
        if let Some(ref v) = ov.multimodal_extract_file_model {
            s.multimodal_extract_file_model = v.trim().to_string();
        }
        if let Some(v) = ov.multimodal_audio_transcription_enabled {
            s.multimodal_audio_transcription_enabled = v;
        }
        if let Some(v) = ov.multimodal_video_frame_sampling_enabled {
            s.multimodal_video_frame_sampling_enabled = v;
        }
        if let Some(v) = ov.multimodal_max_asset_bytes {
            s.multimodal_max_asset_bytes = v;
        }
        if let Some(ref v) = ov.multimodal_allowed_mime_types {
            s.multimodal_allowed_mime_types = v.clone();
        }
        s
    }

    fn apply_hooks(&self, snap: &SystemConfigSnapshot) {
        let hooks = self.hooks.read();
        if let Some(ref f) = hooks.on_default_provider {
            f(snap.default_provider.clone());
        }
        if let Some(ref f) = hooks.on_internal_default_provider {
            f(snap.internal_default_provider.clone());
        }
        if let Some(ref f) = hooks.on_provider_timeout {
            f(Duration::from_secs(
                snap.provider_timeout_seconds.max(1) as u64
            ));
        }
        if let Some(ref f) = hooks.on_conversation_timeout {
            f(Duration::from_secs(
                snap.conversation_timeout_seconds.max(1) as u64,
            ));
        }
        if let Some(ref f) = hooks.on_thresholds {
            f(snap.message_threshold, snap.token_threshold);
        }
        if let Some(ref f) = hooks.on_max_context_tokens {
            f(snap.max_context_tokens);
        }
        if let Some(ref f) = hooks.on_max_injection_tokens {
            f(snap.max_injection_tokens);
        }
        if let Some(ref f) = hooks.on_rerank_config {
            f(
                snap.rerank_model.clone(),
                snap.rerank_stage2_model.clone(),
                snap.rerank_cascade_top_k,
                snap.rerank_candidate_multiplier,
                snap.rerank_min_candidates,
                snap.rerank_max_candidates,
            );
        }
        if let Some(ref f) = hooks.on_relation_recall {
            f(
                snap.memory_relation_max_hops,
                snap.memory_relation_hop_decay_lambda,
                snap.memory_relation_hop_decay_exponent,
            );
        }
        if let Some(ref f) = hooks.on_rate_limit {
            f(snap.rate_limit_rps, snap.rate_limit_burst);
        }
        if let Some(ref f) = hooks.on_cache_ttl {
            f(Duration::from_secs(snap.cache_ttl_seconds.max(1)));
        }
        if let Some(ref f) = hooks.on_cors_origins {
            f(snap.cors_allowed_origins.clone());
        }
        if let Some(ref f) = hooks.on_multimodal {
            f(snap.multimodal_config());
        }
    }
}

fn apply_patch(target: &mut SystemConfigPatch, patch: SystemConfigPatch) {
    for field in &patch.clear_fields {
        match field.trim() {
            "default_provider" => target.default_provider = None,
            "internal_default_provider" => target.internal_default_provider = None,
            "vector_store_backend" => target.vector_store_backend = None,
            "conversation_timeout_seconds" => target.conversation_timeout_seconds = None,
            "provider_timeout_seconds" => target.provider_timeout_seconds = None,
            "message_threshold" => target.message_threshold = None,
            "token_threshold" => target.token_threshold = None,
            "max_context_tokens" => target.max_context_tokens = None,
            "max_injection_tokens" => target.max_injection_tokens = None,
            "rerank_model" => target.rerank_model = None,
            "rerank_stage2_model" => target.rerank_stage2_model = None,
            "rerank_cascade_top_k" => target.rerank_cascade_top_k = None,
            "rerank_candidate_multiplier" => target.rerank_candidate_multiplier = None,
            "rerank_min_candidates" => target.rerank_min_candidates = None,
            "rerank_max_candidates" => target.rerank_max_candidates = None,
            "memory_relation_max_hops" => target.memory_relation_max_hops = None,
            "memory_relation_hop_decay_lambda" => target.memory_relation_hop_decay_lambda = None,
            "memory_relation_hop_decay_exponent" => {
                target.memory_relation_hop_decay_exponent = None
            }
            "rate_limit_rps" => target.rate_limit_rps = None,
            "rate_limit_burst" => target.rate_limit_burst = None,
            "cache_ttl_seconds" => target.cache_ttl_seconds = None,
            "cors_allowed_origins" => target.cors_allowed_origins = None,
            "session_cookie_cross_site" => target.session_cookie_cross_site = None,
            "multimodal_enabled" => target.multimodal_enabled = None,
            "multimodal_storage_backend" => target.multimodal_storage_backend = None,
            "multimodal_storage_local_root" => target.multimodal_storage_local_root = None,
            "multimodal_storage_bucket" => target.multimodal_storage_bucket = None,
            "multimodal_extract_image_model" => target.multimodal_extract_image_model = None,
            "multimodal_extract_audio_model" => target.multimodal_extract_audio_model = None,
            "multimodal_extract_video_model" => target.multimodal_extract_video_model = None,
            "multimodal_extract_file_model" => target.multimodal_extract_file_model = None,
            "multimodal_audio_transcription_enabled" => {
                target.multimodal_audio_transcription_enabled = None
            }
            "multimodal_video_frame_sampling_enabled" => {
                target.multimodal_video_frame_sampling_enabled = None
            }
            "multimodal_max_asset_bytes" => target.multimodal_max_asset_bytes = None,
            "multimodal_allowed_mime_types" => target.multimodal_allowed_mime_types = None,
            _ => {}
        }
    }

    macro_rules! set_if_some {
        ($field:ident) => {
            if patch.$field.is_some() {
                target.$field = patch.$field;
            }
        };
    }

    set_if_some!(default_provider);
    set_if_some!(internal_default_provider);
    set_if_some!(vector_store_backend);
    set_if_some!(conversation_timeout_seconds);
    set_if_some!(provider_timeout_seconds);
    set_if_some!(message_threshold);
    set_if_some!(token_threshold);
    set_if_some!(max_context_tokens);
    set_if_some!(max_injection_tokens);
    set_if_some!(rerank_model);
    set_if_some!(rerank_stage2_model);
    set_if_some!(rerank_cascade_top_k);
    set_if_some!(rerank_candidate_multiplier);
    set_if_some!(rerank_min_candidates);
    set_if_some!(rerank_max_candidates);
    set_if_some!(memory_relation_max_hops);
    set_if_some!(memory_relation_hop_decay_lambda);
    set_if_some!(memory_relation_hop_decay_exponent);
    set_if_some!(rate_limit_rps);
    set_if_some!(rate_limit_burst);
    set_if_some!(cache_ttl_seconds);
    set_if_some!(cors_allowed_origins);
    set_if_some!(session_cookie_cross_site);
    set_if_some!(multimodal_enabled);
    set_if_some!(multimodal_storage_backend);
    set_if_some!(multimodal_storage_local_root);
    set_if_some!(multimodal_storage_bucket);
    set_if_some!(multimodal_extract_image_model);
    set_if_some!(multimodal_extract_audio_model);
    set_if_some!(multimodal_extract_video_model);
    set_if_some!(multimodal_extract_file_model);
    set_if_some!(multimodal_audio_transcription_enabled);
    set_if_some!(multimodal_video_frame_sampling_enabled);
    set_if_some!(multimodal_max_asset_bytes);
    set_if_some!(multimodal_allowed_mime_types);
}

fn patch_from_record(rec: &SystemSettingRecord) -> SystemConfigPatch {
    SystemConfigPatch {
        default_provider: rec.default_provider.as_deref().and_then(Provider::parse),
        internal_default_provider: rec
            .internal_default_provider
            .as_deref()
            .and_then(Provider::parse),
        vector_store_backend: rec.vector_store_backend.clone(),
        conversation_timeout_seconds: rec.conversation_timeout_seconds,
        provider_timeout_seconds: rec.provider_timeout_seconds,
        message_threshold: rec.message_threshold,
        token_threshold: rec.token_threshold,
        max_context_tokens: rec.max_context_tokens,
        max_injection_tokens: rec.max_injection_tokens,
        rerank_model: rec.rerank_model.clone(),
        rerank_stage2_model: None,
        rerank_cascade_top_k: None,
        rerank_candidate_multiplier: rec.rerank_candidate_multiplier.map(|v| v.max(0) as usize),
        rerank_min_candidates: rec.rerank_min_candidates.map(|v| v.max(0) as usize),
        rerank_max_candidates: rec.rerank_max_candidates.map(|v| v.max(0) as usize),
        memory_relation_max_hops: rec.memory_relation_max_hops.map(|v| v.max(0) as usize),
        memory_relation_hop_decay_lambda: rec.memory_relation_hop_decay_lambda,
        memory_relation_hop_decay_exponent: rec.memory_relation_hop_decay_exponent,
        rate_limit_rps: rec.rate_limit_rps.map(|v| v.max(0) as u32),
        rate_limit_burst: rec.rate_limit_burst.map(|v| v.max(0) as u32),
        cache_ttl_seconds: rec.cache_ttl_seconds.map(|v| v.max(0) as u64),
        cors_allowed_origins: rec.cors_allowed_origins.clone(),
        session_cookie_cross_site: rec.session_cookie_cross_site,
        multimodal_enabled: rec.multimodal_enabled,
        multimodal_storage_backend: rec.multimodal_storage_backend.clone(),
        multimodal_storage_local_root: rec.multimodal_storage_local_root.clone(),
        multimodal_storage_bucket: rec.multimodal_storage_bucket.clone(),
        multimodal_extract_image_model: rec.multimodal_extract_image_model.clone(),
        multimodal_extract_audio_model: rec.multimodal_extract_audio_model.clone(),
        multimodal_extract_video_model: rec.multimodal_extract_video_model.clone(),
        multimodal_extract_file_model: rec.multimodal_extract_file_model.clone(),
        multimodal_audio_transcription_enabled: rec.multimodal_audio_transcription_enabled,
        multimodal_video_frame_sampling_enabled: rec.multimodal_video_frame_sampling_enabled,
        multimodal_max_asset_bytes: rec.multimodal_max_asset_bytes,
        multimodal_allowed_mime_types: rec.multimodal_allowed_mime_types.clone(),
        clear_fields: Vec::new(),
    }
}

fn record_from_patch(patch: &SystemConfigPatch) -> SystemSettingRecord {
    let now = Utc::now();
    SystemSettingRecord {
        id: DEFAULT_SYSTEM_SETTING_ID.to_string(),
        default_provider: patch
            .default_provider
            .as_ref()
            .map(|p| p.as_str().to_string()),
        internal_default_provider: patch
            .internal_default_provider
            .as_ref()
            .map(|p| p.as_str().to_string()),
        vector_store_backend: patch.vector_store_backend.clone(),
        conversation_timeout_seconds: patch.conversation_timeout_seconds,
        provider_timeout_seconds: patch.provider_timeout_seconds,
        message_threshold: patch.message_threshold,
        token_threshold: patch.token_threshold,
        max_context_tokens: patch.max_context_tokens,
        max_injection_tokens: patch.max_injection_tokens,
        memory_relation_max_hops: patch.memory_relation_max_hops.map(|v| v as i32),
        memory_relation_hop_decay_lambda: patch.memory_relation_hop_decay_lambda,
        memory_relation_hop_decay_exponent: patch.memory_relation_hop_decay_exponent,
        rerank_model: patch.rerank_model.clone(),
        rerank_candidate_multiplier: patch.rerank_candidate_multiplier.map(|v| v as i32),
        rerank_min_candidates: patch.rerank_min_candidates.map(|v| v as i32),
        rerank_max_candidates: patch.rerank_max_candidates.map(|v| v as i32),
        rate_limit_rps: patch.rate_limit_rps.map(|v| v as i32),
        rate_limit_burst: patch.rate_limit_burst.map(|v| v as i32),
        cache_ttl_seconds: patch.cache_ttl_seconds.map(|v| v as i32),
        cors_allowed_origins: patch.cors_allowed_origins.clone(),
        session_cookie_cross_site: patch.session_cookie_cross_site,
        multimodal_enabled: patch.multimodal_enabled,
        multimodal_storage_backend: patch.multimodal_storage_backend.clone(),
        multimodal_storage_local_root: patch.multimodal_storage_local_root.clone(),
        multimodal_storage_bucket: patch.multimodal_storage_bucket.clone(),
        multimodal_extract_image_model: patch.multimodal_extract_image_model.clone(),
        multimodal_extract_audio_model: patch.multimodal_extract_audio_model.clone(),
        multimodal_extract_video_model: patch.multimodal_extract_video_model.clone(),
        multimodal_extract_file_model: patch.multimodal_extract_file_model.clone(),
        multimodal_audio_transcription_enabled: patch.multimodal_audio_transcription_enabled,
        multimodal_video_frame_sampling_enabled: patch.multimodal_video_frame_sampling_enabled,
        multimodal_max_asset_bytes: patch.multimodal_max_asset_bytes,
        multimodal_allowed_mime_types: patch.multimodal_allowed_mime_types.clone(),
        created_at: now,
        updated_at: now,
    }
}
