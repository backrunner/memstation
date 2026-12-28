//! Memory processing policy & entity/span extraction service.
//!
//! Supports direct in-process invocation of `memstation-extractor::AsyncSpanExtractor`
//! (pure-Rust ONNX Runtime GLiNER, zero HTTP!) as well as optional external HTTP
//! `/extract` and `/entities` endpoints with strict grounding validation and timeout budgets.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_cache::TtlLru;
use memstation_config::ProcessingConfig;
use memstation_domain::{AICall, DomainError, DomainResult, EntityAlias, ProcessingPolicy};
use memstation_extractor::{
    AsyncSpanExtractor, ExtractRequest, ExtractResponse, ExtractionPurpose, MAX_SPANS,
    MAX_WINDOW_CHARS, Observation, PROTOCOL_VERSION, validate_observation,
};
use memstation_store::AICallRepository;
use reqwest::Url;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::{QueryEntities, QueryEntityExtractor};

const EXTRACT_BATCH_WINDOWS: usize = 16;
const QUERY_ENTITY_CACHE_MAX: usize = 256;
const QUERY_ENTITY_CACHE_TTL: Duration = Duration::from_secs(120);
const MAX_HTTP_RESPONSE_BYTES: usize = 1 << 20;

const ALLOWED_QUERY_ENTITY_LABELS: &[&str] = &[
    "person",
    "organization",
    "location",
    "project",
    "product",
    "technical_identifier",
];

/// Runs entity/span extraction (in-process ONNX GLiNER or HTTP fallback) and computes
/// deterministic `ProcessingPolicy` and hybrid semantic-promotion decisions.
pub struct ProcessingService {
    config: ProcessingConfig,
    in_process: Option<Arc<dyn AsyncSpanExtractor>>,
    http: reqwest::Client,
    ledger: Option<Arc<dyn AICallRepository>>,
    query_cache: TtlLru<String, Vec<String>>,
}

impl ProcessingService {
    /// Creates a `ProcessingService` backed by an in-process [`AsyncSpanExtractor`] (zero HTTP).
    pub fn with_in_process(
        mut config: ProcessingConfig,
        extractor: Arc<dyn AsyncSpanExtractor>,
        ledger: Option<Arc<dyn AICallRepository>>,
    ) -> DomainResult<Self> {
        let ident = extractor.identity();
        if config.model.trim().is_empty() {
            config.model = ident.model;
        }
        if config.revision.trim().is_empty() {
            config.revision = ident.revision;
        }
        if config.splitter.trim().is_empty() {
            config.splitter = ident.splitter;
        }
        validate_base_processing_config(&config)?;
        Ok(Self {
            config,
            in_process: Some(extractor),
            http: build_no_redirect_http_client(),
            ledger,
            query_cache: TtlLru::new(QUERY_ENTITY_CACHE_MAX, QUERY_ENTITY_CACHE_TTL),
        })
    }

    /// Creates a `ProcessingService` using configured settings (validating HTTP endpoint if configured,
    /// or operating in policy-only generative mode when no extractor is configured).
    pub fn new(
        config: ProcessingConfig,
        ledger: Option<Arc<dyn AICallRepository>>,
    ) -> DomainResult<Self> {
        validate_base_processing_config(&config)?;
        if !config.extractor_url.trim().is_empty() {
            validate_http_extractor_config(&config)?;
        }
        Ok(Self {
            config,
            in_process: None,
            http: build_no_redirect_http_client(),
            ledger,
            query_cache: TtlLru::new(QUERY_ENTITY_CACHE_MAX, QUERY_ENTITY_CACHE_TTL),
        })
    }

    pub fn config(&self) -> &ProcessingConfig {
        &self.config
    }

    pub fn has_extractor(&self) -> bool {
        self.in_process.is_some() || !self.config.extractor_url.trim().is_empty()
    }

    /// Computes the deterministic processing policy identity (`processing-v3:<sha256>`).
    /// Read-side latency tuning (`entity_recall_timeout_ms`) is excluded from the identity hash
    /// so read-side timeouts never invalidate queued source-processing jobs.
    pub fn policy(&self) -> ProcessingPolicy {
        processing_policy_from_config(&self.config)
    }

    /// Runs entity & routing extraction over source or query text windows in bounded batches of 16.
    pub async fn extract(
        &self,
        user_id: &str,
        workspace_id: &str,
        texts: &[String],
        purpose: ExtractionPurpose,
    ) -> DomainResult<Vec<Observation>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if !self.has_extractor() {
            return Err(DomainError::Unavailable(
                "lightweight extraction is not configured".into(),
            ));
        }
        for t in texts {
            if t.chars().count() > MAX_WINDOW_CHARS {
                return Err(DomainError::Validation(format!(
                    "extraction text window exceeds {MAX_WINDOW_CHARS} characters"
                )));
            }
        }

        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(EXTRACT_BATCH_WINDOWS) {
            let batch = self
                .extract_batch(user_id, workspace_id, chunk, purpose)
                .await?;
            out.extend(batch);
        }
        Ok(out)
    }

    /// Determines whether a source scope should be promoted to semantic LLM analysis
    /// under the configured strategy (`generative`, `lightweight`, `hybrid`).
    pub fn promote(&self, scope: &str, observations: &[Observation]) -> (bool, &'static str) {
        match self.config.strategy.as_str() {
            "lightweight" => (false, "not_requested"),
            "hybrid" => {
                for obs in observations {
                    if !obs.supported || obs.needs_semantic >= self.config.threshold {
                        return (true, "model_signal");
                    }
                }
                let identity = self.policy().identity;
                let digest = Sha256::digest(format!("{identity}:{scope}").as_bytes());
                let sample_u32 = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
                let sample = (sample_u32 as f64 + 0.5) / 4_294_967_296.0;
                if sample < self.config.audit_rate {
                    (true, "audit_sample")
                } else {
                    (false, "deferred")
                }
            }
            _ => (true, "generative"),
        }
    }

    async fn extract_batch(
        &self,
        user_id: &str,
        workspace_id: &str,
        texts: &[String],
        purpose: ExtractionPurpose,
    ) -> DomainResult<Vec<Observation>> {
        let timeout = match purpose {
            ExtractionPurpose::Query => {
                Duration::from_millis(self.config.entity_recall_timeout_ms.clamp(1, 5000) as u64)
            }
            ExtractionPurpose::Source => Duration::from_secs(60),
        };
        let stage = match purpose {
            ExtractionPurpose::Query => "entity.query.extract",
            ExtractionPurpose::Source => "lightweight.extract",
        };

        let started = std::time::Instant::now();
        let ledger_call = self.start_ledger_call(user_id, workspace_id, stage).await;

        let res = if let Some(extractor) = &self.in_process {
            let fut = extractor.extract_batch_async(texts, purpose);
            match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(obs)) => validate_observations_batch(texts, obs),
                Ok(Err(err)) => Err(DomainError::Unavailable(format!(
                    "in-process extractor failed: {err}"
                ))),
                Err(_) => Err(DomainError::Unavailable(
                    "in-process extractor timed out".into(),
                )),
            }
        } else {
            self.extract_batch_http(texts, purpose, timeout).await
        };

        let elapsed_ms = started.elapsed().as_millis() as i64;
        match res {
            Ok(obs) => {
                self.finish_ledger_call(ledger_call, elapsed_ms, None).await;
                Ok(obs)
            }
            Err(err) => {
                self.finish_ledger_call(ledger_call, elapsed_ms, Some(&err))
                    .await;
                Err(err)
            }
        }
    }

    async fn extract_batch_http(
        &self,
        texts: &[String],
        purpose: ExtractionPurpose,
        timeout: Duration,
    ) -> DomainResult<Vec<Observation>> {
        let path = match purpose {
            ExtractionPurpose::Query => "/entities",
            ExtractionPurpose::Source => "/extract",
        };
        let endpoint = format!("{}{path}", self.config.extractor_url.trim_end_matches('/'));
        let payload = ExtractRequest {
            version: PROTOCOL_VERSION,
            model: self.config.model.clone(),
            revision: self.config.revision.clone(),
            splitter: self.config.splitter.clone(),
            texts: texts.to_vec(),
        };

        let mut req = self
            .http
            .post(&endpoint)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .json(&payload);
        if !self.config.extractor_api_key.trim().is_empty() {
            req = req.header(
                "Authorization",
                format!("Bearer {}", self.config.extractor_api_key.trim()),
            );
        }
        if purpose == ExtractionPurpose::Query {
            req = req.header("X-Memstation-Timeout-Ms", timeout.as_millis().to_string());
        }

        let resp = req
            .send()
            .await
            .map_err(|_| DomainError::Unavailable("lightweight extractor unavailable".into()))?;
        if !resp.status().is_success() {
            return Err(DomainError::Unavailable(format!(
                "lightweight extractor rejected request (HTTP {})",
                resp.status().as_u16()
            )));
        }
        let body = resp.bytes().await.map_err(|_| {
            DomainError::Unavailable("failed reading lightweight extractor response".into())
        })?;
        if body.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(DomainError::Unavailable(
                "lightweight extractor response exceeds budget".into(),
            ));
        }

        let parsed: ExtractResponse = serde_json::from_slice(&body)
            .map_err(|_| DomainError::Unavailable("invalid lightweight response".into()))?;
        if parsed.version != PROTOCOL_VERSION
            || parsed.model != self.config.model
            || parsed.revision != self.config.revision
            || parsed.splitter != self.config.splitter
        {
            return Err(DomainError::Unavailable(
                "lightweight extractor identity mismatch".into(),
            ));
        }
        validate_observations_batch(texts, parsed.observations)
    }

    async fn start_ledger_call(
        &self,
        user_id: &str,
        workspace_id: &str,
        stage: &str,
    ) -> Option<AICall> {
        let ledger = self.ledger.as_ref()?;
        let now = Utc::now();
        let call = AICall {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            workspace_id: workspace_id.to_owned(),
            role: "extraction".into(),
            stage: stage.into(),
            strategy: self.config.strategy.clone(),
            model_alias: self.config.model.clone(),
            model_version: self.config.revision.clone(),
            usage_authority: "local".into(),
            status: "running".into(),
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
}

#[async_trait]
impl QueryEntityExtractor for ProcessingService {
    async fn extract_query_entities(
        &self,
        user_id: &str,
        workspace_id: &str,
        query: &str,
    ) -> DomainResult<QueryEntities> {
        let trimmed = query.trim();
        if trimmed.chars().count() > MAX_WINDOW_CHARS {
            return Err(DomainError::Validation(
                "entity query exceeds 512 character budget".into(),
            ));
        }
        if trimmed.is_empty() {
            return Ok(QueryEntities {
                names: Vec::new(),
                cache_hit: false,
            });
        }

        let identity = self.policy().identity;
        let cache_key = {
            let mut h = Sha256::new();
            h.update(b"query-entities-v1:");
            h.update(identity.as_bytes());
            h.update(b"|");
            h.update(user_id.as_bytes());
            h.update(b"|");
            h.update(workspace_id.as_bytes());
            h.update(b"|");
            h.update(trimmed.as_bytes());
            hex::encode(h.finalize())
        };

        if let Some(cached) = self.query_cache.get(&cache_key) {
            return Ok(QueryEntities {
                names: cached,
                cache_hit: true,
            });
        }

        let observations = self
            .extract(
                user_id,
                workspace_id,
                &[trimmed.to_string()],
                ExtractionPurpose::Query,
            )
            .await?;

        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for obs in observations {
            for span in obs.spans {
                if !ALLOWED_QUERY_ENTITY_LABELS.contains(&span.label.as_str()) {
                    continue;
                }
                let name = EntityAlias::normalize(&span.text);
                if name.is_empty()
                    || name.len() > 256
                    || span.confidence < 0.5
                    || !seen.insert(name.clone())
                {
                    continue;
                }
                names.push(name);
                if names.len() == 8 {
                    break;
                }
            }
            if names.len() == 8 {
                break;
            }
        }

        self.query_cache.set(cache_key, names.clone());
        Ok(QueryEntities {
            names,
            cache_hit: false,
        })
    }
}

/// Computes the canonical [`ProcessingPolicy`] from a [`ProcessingConfig`].
pub fn processing_policy_from_config(cfg: &ProcessingConfig) -> ProcessingPolicy {
    #[derive(Serialize)]
    struct IdentityInput<'a> {
        entity_recall_timeout_ms: i64,
        strategy: &'a str,
        model: &'a str,
        revision: &'a str,
        splitter: &'a str,
        threshold: f64,
        audit_rate: f64,
        max_semantic_bytes: i64,
    }
    let identity_input = IdentityInput {
        entity_recall_timeout_ms: 0,
        strategy: &cfg.strategy,
        model: &cfg.model,
        revision: &cfg.revision,
        splitter: &cfg.splitter,
        threshold: cfg.threshold,
        audit_rate: cfg.audit_rate,
        max_semantic_bytes: cfg.max_semantic_bytes,
    };
    let serialized = serde_json::to_vec(&identity_input).unwrap_or_default();
    let identity = format!("processing-v3:{}", hex::encode(Sha256::digest(&serialized)));

    ProcessingPolicy {
        entity_recall_timeout_ms: cfg.entity_recall_timeout_ms,
        strategy: cfg.strategy.clone(),
        model: cfg.model.clone(),
        revision: cfg.revision.clone(),
        splitter: cfg.splitter.clone(),
        threshold: cfg.threshold,
        audit_rate: cfg.audit_rate,
        max_semantic_bytes: cfg.max_semantic_bytes,
        identity,
    }
}

fn validate_base_processing_config(cfg: &ProcessingConfig) -> DomainResult<()> {
    if !matches!(
        cfg.strategy.as_str(),
        "generative" | "lightweight" | "hybrid"
    ) {
        return Err(DomainError::Validation(format!(
            "invalid memory processing strategy: {}",
            cfg.strategy
        )));
    }
    if !cfg.threshold.is_finite() || cfg.threshold <= 0.0 || cfg.threshold > 1.0 {
        return Err(DomainError::Validation(
            "processing threshold must be in (0.0, 1.0]".into(),
        ));
    }
    if !cfg.audit_rate.is_finite() || !(0.0..=1.0).contains(&cfg.audit_rate) {
        return Err(DomainError::Validation(
            "processing audit_rate must be in [0.0, 1.0]".into(),
        ));
    }
    if cfg.entity_recall_timeout_ms < 1 || cfg.entity_recall_timeout_ms > 5000 {
        return Err(DomainError::Validation(
            "entity_recall_timeout_ms must be between 1 and 5000".into(),
        ));
    }
    if cfg.max_semantic_bytes < 1 {
        return Err(DomainError::Validation(
            "max_semantic_bytes must be >= 1".into(),
        ));
    }
    if !cfg.splitter.is_empty() && !matches!(cfg.splitter.as_str(), "char" | "whitespace") {
        return Err(DomainError::Validation(format!(
            "invalid splitter: {}",
            cfg.splitter
        )));
    }
    Ok(())
}

fn validate_http_extractor_config(cfg: &ProcessingConfig) -> DomainResult<()> {
    let parsed = Url::parse(cfg.extractor_url.trim())
        .map_err(|_| DomainError::Validation("invalid processing extractor_url".into()))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().unwrap_or_default().is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(DomainError::Validation(
            "invalid pinned processing extractor_url".into(),
        ));
    }
    if cfg.extractor_api_key.contains('\r') || cfg.extractor_api_key.contains('\n') {
        return Err(DomainError::Validation(
            "processing extractor token must not contain newlines".into(),
        ));
    }
    if cfg.model.trim().is_empty() || cfg.revision.trim().is_empty() {
        return Err(DomainError::Validation(
            "HTTP lightweight extraction requires model and pinned revision".into(),
        ));
    }
    Ok(())
}

fn validate_observations_batch(
    texts: &[String],
    observations: Vec<Observation>,
) -> DomainResult<Vec<Observation>> {
    if observations.len() != texts.len() {
        return Err(DomainError::Unavailable(
            "lightweight extractor observation count mismatch".into(),
        ));
    }
    for (text, obs) in texts.iter().zip(observations.iter()) {
        if obs.spans.len() > MAX_SPANS {
            return Err(DomainError::Unavailable(
                "lightweight observation exceeds max spans".into(),
            ));
        }
        validate_observation(text, obs).map_err(|e| {
            DomainError::Unavailable(format!("ungrounded lightweight observation: {e}"))
        })?;
    }
    Ok(observations)
}

fn build_no_redirect_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}
