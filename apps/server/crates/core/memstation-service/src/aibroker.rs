//! External AI Broker HTTP client and `AIUsageService` (`list`, `report`, `reconcile`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use memstation_domain::{
    AICall, AIUsageQuery, AccessContext, CAPABILITY_USAGE_READ, DomainError, DomainResult,
    EmbeddingIdentity,
};
use memstation_store::AICallRepository;
use reqwest::Url;
use serde::{Deserialize, Serialize};
mod client;
pub use client::BrokerScope;

/// Configuration for calling an external AI broker runtime.
#[derive(Clone)]
pub struct AiBrokerConfig {
    pub strategy: String,
    pub base_url: String,
    pub credential: String,
    pub roles: HashMap<String, String>,
    pub embedding: EmbeddingIdentity,
    pub timeout: Duration,
}

impl AiBrokerConfig {
    pub fn from_config(cfg: &memstation_config::Config) -> DomainResult<Option<Self>> {
        if cfg.memory_ai_backend == "direct" {
            return Ok(None);
        }
        if cfg.memory_ai_backend != "broker"
            || cfg.memory_broker_credential == cfg.master_key
            || cfg.memory_broker_credential == cfg.admin_token
        {
            return Err(DomainError::Validation(
                "invalid AI backend or shared credential".into(),
            ));
        }
        let config = Self {
            strategy: cfg.processing.strategy.clone(),
            base_url: cfg.memory_broker_base_url.clone(),
            credential: cfg.memory_broker_credential.clone(),
            roles: HashMap::from([
                ("summary".into(), cfg.memory_broker_summary_alias.clone()),
                ("analysis".into(), cfg.memory_broker_analysis_alias.clone()),
                (
                    "embedding".into(),
                    cfg.memory_broker_embedding_alias.clone(),
                ),
                ("rerank".into(), cfg.memory_broker_rerank_alias.clone()),
            ]),
            embedding: EmbeddingIdentity {
                model_version: cfg.memory_broker_embedding_model.clone(),
                dimensions: cfg.memory_broker_embedding_dimensions,
                fingerprint: cfg.memory_broker_embedding_fingerprint.clone(),
            },
            timeout: cfg.memory_llm_timeout(),
        };
        config.validate()?;
        Ok(Some(config))
    }
    pub fn validate(&self) -> DomainResult<()> {
        let parsed = Url::parse(self.base_url.trim())
            .map_err(|_| DomainError::Validation("invalid AI broker base_url".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().unwrap_or_default().is_empty()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || self.credential.trim().is_empty()
            || self.credential.contains('\r')
            || self.credential.contains('\n')
        {
            return Err(DomainError::Validation(
                "invalid AI broker configuration".into(),
            ));
        }
        if self.embedding.fingerprint.trim().is_empty()
            || !(1..=65536).contains(&self.embedding.dimensions)
            || self.embedding.model_version.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "pinned broker embedding identity required".into(),
            ));
        }
        let mut seen = HashSet::new();
        for role in ["summary", "analysis", "embedding", "rerank"] {
            let alias = self.roles.get(role).map(|s| s.trim()).unwrap_or_default();
            if alias.is_empty() || alias.len() > 256 || !seen.insert(alias.to_string()) {
                return Err(DomainError::Validation(
                    "distinct configured broker role aliases required".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Authenticated client for scoped memory inference and usage reconciliation.
pub struct AiBrokerClient {
    config: AiBrokerConfig,
    http: reqwest::Client,
    ledger: Arc<dyn AICallRepository>,
}

impl AiBrokerClient {
    pub fn new(config: AiBrokerConfig, ledger: Arc<dyn AICallRepository>) -> DomainResult<Self> {
        config.validate()?;
        let timeout = if config.timeout.is_zero() {
            Duration::from_secs(90)
        } else {
            config.timeout
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| {
                DomainError::Unavailable("cannot configure AI broker HTTP client".into())
            })?;
        Ok(Self {
            config,
            http,
            ledger,
        })
    }

    pub fn config(&self) -> &AiBrokerConfig {
        &self.config
    }
}

/// Aggregated summary bucket for an [`AiUsageReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AiUsageBucket {
    pub key: String,
    pub calls: usize,
    pub complete_calls: usize,
    pub failed_calls: usize,
    pub unknown_calls: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub cache_creation_tokens: i64,
    pub total_duration_ms: i64,
}

/// Aggregated AI call usage report across a time window and filter set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AiUsageReport {
    pub total_calls: usize,
    pub complete_calls: usize,
    pub failed_calls: usize,
    pub unknown_calls: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub cache_creation_tokens: i64,
    pub total_duration_ms: i64,
    pub by_stage: Vec<AiUsageBucket>,
    pub by_model: Vec<AiUsageBucket>,
}

const USAGE_PAGE_SIZE: usize = 100;

/// Queries, aggregates, and reconciles internal memory AI call ledger records.
pub struct AiUsageService {
    ledger: Arc<dyn AICallRepository>,
    broker: Option<Arc<AiBrokerClient>>,
}

impl AiUsageService {
    pub fn new(ledger: Arc<dyn AICallRepository>, broker: Option<Arc<AiBrokerClient>>) -> Self {
        Self { ledger, broker }
    }

    pub async fn list(
        &self,
        access: &AccessContext,
        query: AIUsageQuery,
        after: &str,
        limit: usize,
    ) -> DomainResult<Vec<AICall>> {
        let q = normalize_usage_query(access, query)?;
        let limit = if limit == 0 {
            50
        } else {
            limit.min(USAGE_PAGE_SIZE)
        };
        self.ledger
            .list_ai_calls(&access.user_id, q, after, limit)
            .await
    }

    pub async fn report(
        &self,
        access: &AccessContext,
        query: AIUsageQuery,
    ) -> DomainResult<AiUsageReport> {
        let q = normalize_usage_query(access, query)?;
        let mut report = AiUsageReport::default();
        let mut stages: HashMap<String, AiUsageBucket> = HashMap::new();
        let mut models: HashMap<String, AiUsageBucket> = HashMap::new();

        // Keep one half-open time interval across pages. Storage caps a page
        // at 100 and does not use a large limit to mean "all records".
        let mut after = String::new();
        loop {
            let calls = self
                .ledger
                .list_ai_calls(&access.user_id, q.clone(), &after, USAGE_PAGE_SIZE)
                .await?;
            let more = calls.len() == USAGE_PAGE_SIZE;
            if more {
                let next = &calls[USAGE_PAGE_SIZE - 1].id;
                if next.is_empty() || next == &after {
                    return Err(DomainError::Unavailable(
                        "usage cursor did not advance".into(),
                    ));
                }
                after.clone_from(next);
            }
            for call in calls {
                report.total_calls += 1;
                report.input_tokens += call.input_tokens as i64;
                report.output_tokens += call.output_tokens as i64;
                report.cached_input_tokens += call.cached_input_tokens as i64;
                report.cache_creation_tokens += call.cache_creation_tokens as i64;
                report.total_duration_ms += call.duration_ms;
                match call.status.as_str() {
                    "complete" => report.complete_calls += 1,
                    "failed" => report.failed_calls += 1,
                    _ => report.unknown_calls += 1,
                }

                let stage_key = if call.stage.is_empty() {
                    call.role.clone()
                } else {
                    call.stage.clone()
                };
                accumulate_bucket(&mut stages, &stage_key, &call);
                accumulate_bucket(&mut models, &call.model_alias, &call);
            }
            if !more {
                break;
            }
        }

        let mut by_stage: Vec<AiUsageBucket> = stages.into_values().collect();
        by_stage.sort_by(|a, b| a.key.cmp(&b.key));
        let mut by_model: Vec<AiUsageBucket> = models.into_values().collect();
        by_model.sort_by(|a, b| a.key.cmp(&b.key));
        report.by_stage = by_stage;
        report.by_model = by_model;

        Ok(report)
    }

    pub async fn reconcile(&self, access: &AccessContext, call_id: &str) -> DomainResult<AICall> {
        if !access.allows(CAPABILITY_USAGE_READ) {
            return Err(DomainError::AccessDenied);
        }
        let ws = access.effective_workspace();
        let call = self
            .ledger
            .get_ai_call(&access.user_id, &ws, call_id)
            .await?
            .filter(|call| call.in_partition(&access.partition_id))
            .ok_or_else(|| DomainError::NotFound(format!("ai call not found: {call_id}")))?;
        if call.status != "unknown" || call.usage_authority != "broker" {
            return Ok(call);
        }
        let broker = self.broker.as_ref().ok_or(DomainError::AccessDenied)?;
        broker.reconcile_call(call).await
    }
}

fn accumulate_bucket(map: &mut HashMap<String, AiUsageBucket>, key: &str, call: &AICall) {
    let entry = map.entry(key.to_string()).or_insert_with(|| AiUsageBucket {
        key: key.to_string(),
        ..Default::default()
    });
    entry.calls += 1;
    entry.input_tokens += call.input_tokens as i64;
    entry.output_tokens += call.output_tokens as i64;
    entry.cached_input_tokens += call.cached_input_tokens as i64;
    entry.cache_creation_tokens += call.cache_creation_tokens as i64;
    entry.total_duration_ms += call.duration_ms;
    match call.status.as_str() {
        "complete" => entry.complete_calls += 1,
        "failed" => entry.failed_calls += 1,
        _ => entry.unknown_calls += 1,
    }
}

fn normalize_usage_query(
    access: &AccessContext,
    mut q: AIUsageQuery,
) -> DomainResult<AIUsageQuery> {
    if !access.allows(CAPABILITY_USAGE_READ)
        || (!q.workspace_id.is_empty() && q.workspace_id != access.effective_workspace())
    {
        return Err(DomainError::AccessDenied);
    }
    q.workspace_id = access.effective_workspace();
    q.partition_id.clone_from(&access.partition_id);
    let until = q.until.unwrap_or_else(Utc::now);
    let since = q.since.unwrap_or_else(|| until - ChronoDuration::days(30));
    if until <= since
        || (until - since) > ChronoDuration::days(366)
        || q.stage.len() > 120
        || q.model.len() > 256
        || q.strategy.len() > 32
        || q.status.len() > 32
    {
        return Err(DomainError::Validation("invalid usage query".into()));
    }
    q.since = Some(since);
    q.until = Some(until);
    Ok(q)
}

#[cfg(test)]
mod usage_tests;
