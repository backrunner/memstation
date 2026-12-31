//! Structured JSON LLM client for memory summarization, fact/impression analysis, and scoring.
//!
//! Enforces strict 128 KiB input budgets, deterministic struct-ordered JSON serialization
//! (for upstream prompt KV-cache prefix hits), and 2-attempt schema/grounding correction
//! via [`generate_validated`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use memstation_domain::{
    AICall, ContentBlock, DomainError, DomainResult, MessageRole, Mode, Protocol, Provider,
    UnifiedMessage, UnifiedRequest, parse_model_reference,
};
use memstation_provider::ProviderRegistry;
use memstation_store::AICallRepository;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::settings::SettingsService;

pub const DEFAULT_MIN_OUTPUT_TOKENS: i32 = 16_384;
pub const DEFAULT_MAX_OUTPUT_TOKENS: i32 = 65_536;
pub const MAX_MEMORY_LLM_INPUT_BYTES: usize = 128 * 1024;

/// Role selecting which configured user/default model executes the memory LLM task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryLlmRole {
    SummaryModel,
    AnalysisModel,
}

impl MemoryLlmRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SummaryModel => "summary_model",
            Self::AnalysisModel => "analysis_model",
        }
    }
}

/// Request payload sent to a [`MemoryLlmGenerator`].
#[derive(Debug, Clone)]
pub struct MemoryLlmRequest {
    pub user_id: String,
    pub role: MemoryLlmRole,
    pub task: String,
    pub instruction: String,
    /// Pre-serialized deterministic JSON payload (e.g. struct with static prefix fields first).
    pub input_json: String,
    pub max_output_tokens: i32,
    /// Optional trailing correction turn appended on schema/grounding retry so the
    /// `[System(instruction), User(input_json)]` prefix stays 100% byte-identical for
    /// upstream LLM Prefix KV Cache reuse.
    pub retry_correction: Option<String>,
}

impl MemoryLlmRequest {
    /// Serializes `input` in exact struct field declaration order for prompt KV-cache stability.
    pub fn from_struct<T: Serialize>(
        user_id: impl Into<String>,
        role: MemoryLlmRole,
        task: impl Into<String>,
        instruction: impl Into<String>,
        input: &T,
        max_output_tokens: i32,
    ) -> DomainResult<Self> {
        let input_json = serde_json::to_string(input)
            .map_err(|e| DomainError::Internal(format!("serialize memory LLM input: {e}")))?;
        validate_input_size(&input_json)?;
        Ok(Self {
            user_id: user_id.into(),
            role,
            task: task.into(),
            instruction: instruction.into(),
            input_json,
            max_output_tokens,
            retry_correction: None,
        })
    }
}

fn validate_input_size(input: &str) -> DomainResult<()> {
    if input.len() > MAX_MEMORY_LLM_INPUT_BYTES {
        return Err(DomainError::Validation(
            "memory LLM input exceeds 128 KiB budget".into(),
        ));
    }
    Ok(())
}

/// Explicit JSON-object LLM generator interface (no silent rule-based fallback).
#[async_trait]
pub trait MemoryLlmGenerator: Send + Sync {
    async fn generate(&self, request: &MemoryLlmRequest) -> DomainResult<Value>;

    fn generation_policy_id(&self) -> String {
        String::new()
    }
}

/// Configuration options for [`MemoryLlmClient`].
#[derive(Debug, Clone)]
pub struct MemoryLlmOptions {
    pub strategy: String,
    pub reasoning_effort: String,
    pub temperature: Option<f64>,
    pub min_output_tokens: i32,
    pub max_output_tokens: i32,
    pub timeout: Duration,
    pub default_provider: Provider,
    pub default_summary_model: String,
    pub default_analysis_model: String,
}

impl Default for MemoryLlmOptions {
    fn default() -> Self {
        Self {
            strategy: "generative".into(),
            reasoning_effort: String::new(),
            temperature: None,
            min_output_tokens: DEFAULT_MIN_OUTPUT_TOKENS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            timeout: Duration::from_secs(300),
            default_provider: Provider::OpenAICompatible,
            default_summary_model: String::new(),
            default_analysis_model: String::new(),
        }
    }
}

/// Production [`MemoryLlmGenerator`] backed by [`ProviderRegistry`], [`SettingsService`],
/// and optional [`AICallRepository`] ledger recording.
pub struct MemoryLlmClient {
    providers: Arc<ProviderRegistry>,
    settings: Option<Arc<SettingsService>>,
    ledger: Option<Arc<dyn AICallRepository>>,
    broker: Option<Arc<crate::AiBrokerClient>>,
    options: MemoryLlmOptions,
}

impl MemoryLlmClient {
    pub fn new(
        providers: Arc<ProviderRegistry>,
        settings: Option<Arc<SettingsService>>,
        options: MemoryLlmOptions,
    ) -> Self {
        Self {
            providers,
            settings,
            ledger: None,
            broker: None,
            options,
        }
    }

    pub(crate) fn with_broker(mut self, broker: Option<Arc<crate::AiBrokerClient>>) -> Self {
        self.broker = broker;
        self
    }

    pub fn with_ledger(mut self, ledger: Arc<dyn AICallRepository>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    fn effective_output_tokens(&self, requested: i32) -> i32 {
        let min_tok = self.options.min_output_tokens.max(512);
        let max_tok = self.options.max_output_tokens.max(min_tok);
        if requested <= 0 {
            min_tok
        } else {
            requested.clamp(min_tok, max_tok)
        }
    }

    async fn resolve_model(
        &self,
        user_id: &str,
        role: MemoryLlmRole,
    ) -> DomainResult<(Provider, String)> {
        let mut raw = String::new();
        if let Some(settings) = &self.settings
            && !user_id.trim().is_empty()
        {
            let snap = settings.get_for_user(user_id).await?;
            raw = match role {
                MemoryLlmRole::SummaryModel => snap.summary_model,
                MemoryLlmRole::AnalysisModel => snap.analysis_model,
            };
        }
        if raw.trim().is_empty() {
            raw = match role {
                MemoryLlmRole::SummaryModel => self.options.default_summary_model.clone(),
                MemoryLlmRole::AnalysisModel => self.options.default_analysis_model.clone(),
            };
        }
        if raw.trim().is_empty() {
            return Err(DomainError::Validation(format!(
                "{} is not configured",
                role.as_str()
            )));
        }
        let (provider, model) = parse_model_reference(&raw, self.options.default_provider.clone());
        if model.trim().is_empty() {
            return Err(DomainError::Validation(format!(
                "{} model name is empty",
                role.as_str()
            )));
        }
        Ok((provider, model))
    }
}

#[async_trait]
impl MemoryLlmGenerator for MemoryLlmClient {
    fn generation_policy_id(&self) -> String {
        let temp = self
            .options
            .temperature
            .map(|t| format!("{t}"))
            .unwrap_or_else(|| "provider_default".into());
        format!(
            "memory_llm_v7:{}:{}:{}:{}:{}",
            self.options.reasoning_effort,
            self.options.min_output_tokens,
            self.options.max_output_tokens,
            self.options.strategy,
            temp
        )
    }

    async fn generate(&self, request: &MemoryLlmRequest) -> DomainResult<Value> {
        if let Some(temp) = self.options.temperature
            && (!temp.is_finite() || !(0.0..=2.0).contains(&temp))
        {
            return Err(DomainError::Validation(
                "invalid memory LLM temperature".into(),
            ));
        }
        validate_input_size(&request.input_json)?;

        let mut messages = vec![
            UnifiedMessage {
                role: MessageRole::System,
                text: request.instruction.clone(),
                blocks: vec![ContentBlock::text(request.instruction.clone())],
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::User,
                text: request.input_json.clone(),
                blocks: vec![ContentBlock::text(request.input_json.clone())],
                ..Default::default()
            },
        ];
        if let Some(correction) = request
            .retry_correction
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            // Keep [System(instruction), User(input_json)] 100% immutable so retries
            // hit upstream prefix KV cache across up to 128 KiB of input payload.
            messages.push(UnifiedMessage {
                role: MessageRole::Assistant,
                text: "[previous output rejected by schema validator]".into(),
                blocks: vec![ContentBlock::text(
                    "[previous output rejected by schema validator]",
                )],
                ..Default::default()
            });
            messages.push(UnifiedMessage {
                role: MessageRole::User,
                text: correction.to_string(),
                blocks: vec![ContentBlock::text(correction.to_string())],
                ..Default::default()
            });
        }

        if let Some(broker) = &self.broker {
            let role = match request.role {
                MemoryLlmRole::AnalysisModel => "analysis",
                MemoryLlmRole::SummaryModel => "summary",
            };
            let mut body = json!({
                "stream":false,
                "messages":messages.iter().map(|m|json!({"role":m.role,"content":m.text})).collect::<Vec<_>>(),
                "response_format":{"type":"json_object"},
                "max_tokens":self.effective_output_tokens(request.max_output_tokens),
            });
            if !self.options.reasoning_effort.trim().is_empty() {
                body["reasoning_effort"] = json!(self.options.reasoning_effort);
            }
            return broker
                .text(&request.user_id, role, &request.task, body)
                .await;
        }

        let (provider, model) = self.resolve_model(&request.user_id, request.role).await?;
        let adapter = self.providers.resolve(&provider)?;
        if !self.options.reasoning_effort.trim().is_empty()
            && !matches!(
                adapter.name(),
                Provider::OpenAICompatible | Provider::OpenAIResponses
            )
        {
            return Err(DomainError::Validation(
                "memory reasoning effort requires an OpenAI-compatible provider".into(),
            ));
        }
        // Route all batches of the same user + task family (e.g. analysis.batch.*) to one
        // OpenAI cache shard and enable Anthropic ephemeral breakpoints automatically.
        let task_family = request
            .task
            .split(".batch.")
            .next()
            .unwrap_or(&request.task);
        let mut h = Sha256::new();
        h.update(b"memstation:mem_llm:v1:");
        h.update(request.user_id.as_bytes());
        h.update(b"|");
        h.update(request.role.as_str().as_bytes());
        h.update(b"|");
        h.update(task_family.as_bytes());
        h.update(b"|");
        h.update(model.as_bytes());
        let cache_key = format!("ms:mem:{}", &hex::encode(h.finalize())[..24]);

        let mut provider_metadata = HashMap::new();
        provider_metadata.insert("prompt_cache_key".into(), Value::String(cache_key));
        provider_metadata.insert("_auto_prompt_cache_key".into(), Value::Bool(true));
        provider_metadata.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        // Pin Anthropic's message cache breakpoint on User(input_json) (messages[0]) so
        // Attempt 0 writes it to cache and Attempt 1 retries read it with 100% prefix hit
        // without paying a wasted 1.25x cache-write surcharge on the rejection turn.
        provider_metadata.insert("cache_first_user_turn".into(), Value::Bool(true));

        let unified_req = UnifiedRequest {
            request_id: Uuid::new_v4().to_string(),
            user_id: request.user_id.clone(),
            protocol: Protocol::OpenAIChat,
            provider: adapter.name(),
            mode: Mode::Transparent,
            model: model.clone(),
            stream: false,
            max_output_tokens: self.effective_output_tokens(request.max_output_tokens),
            temperature: self.options.temperature,
            json_output: true,
            reasoning_effort: self.options.reasoning_effort.clone(),
            memory_persist: Some(false),
            messages,
            provider_metadata,
            received_at: Utc::now(),
            ..Default::default()
        };

        let started = Instant::now();
        let ledger_call = if let Some(ledger) = &self.ledger {
            let now = Utc::now();
            let call = AICall {
                id: Uuid::new_v4().to_string(),
                user_id: request.user_id.clone(),
                role: request.role.as_str().to_string(),
                stage: request.task.clone(),
                strategy: self.options.strategy.clone(),
                model_alias: model.clone(),
                usage_authority: "memstation".into(),
                status: "started".into(),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            let _ = ledger.start_ai_call(call.clone()).await;
            Some(call)
        } else {
            None
        };

        let resp_res = tokio::time::timeout(self.options.timeout, adapter.complete(&unified_req))
            .await
            .map_err(|_| DomainError::Unavailable("memory LLM request timed out".into()))?;

        let elapsed_ms = started.elapsed().as_millis() as i64;
        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                if let (Some(ledger), Some(mut call)) = (&self.ledger, ledger_call) {
                    call.duration_ms = elapsed_ms;
                    call.status = "failed".into();
                    call.failure_code = err.to_string();
                    call.updated_at = Utc::now();
                    let _ = ledger.finish_ai_call(call).await;
                }
                return Err(err);
            }
        };

        if let (Some(ledger), Some(mut call)) = (&self.ledger, ledger_call) {
            call.duration_ms = elapsed_ms;
            call.input_tokens = resp.usage.input_tokens;
            call.output_tokens = resp.usage.output_tokens;
            call.cached_input_tokens = resp.usage.cached_input_tokens;
            call.cache_creation_tokens = resp.usage.cache_creation_tokens;
            call.usage_known = resp.usage.total_tokens > 0;
            call.status = "complete".into();
            call.updated_at = Utc::now();
            let _ = ledger.finish_ai_call(call).await;
        }

        let raw_text = resp.message.effective_text();
        extract_json_object(&raw_text)
    }
}

/// Extracts and validates a single JSON object from a model text response (stripping optional
/// outer markdown ```json fences when present).
pub fn extract_json_object(raw: &str) -> DomainResult<Value> {
    let trimmed = raw.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, body)| body).unwrap_or(rest);
        after_lang
            .trim()
            .strip_suffix("```")
            .map(str::trim)
            .unwrap_or(trimmed)
    } else {
        trimmed
    };

    let parsed: Value = serde_json::from_str(candidate)
        .map_err(|_| DomainError::Validation("memory LLM returned invalid JSON object".into()))?;
    if !parsed.is_object() {
        return Err(DomainError::Validation(
            "memory LLM returned invalid JSON object".into(),
        ));
    }
    Ok(parsed)
}

/// Executes a structured memory LLM request with at most 2 attempts (initial + 1 strict
/// schema/grounding correction retry). Never promotes untrusted model field names into the
/// retry instruction.
pub async fn generate_validated<T, F>(
    generator: &dyn MemoryLlmGenerator,
    mut request: MemoryLlmRequest,
    correction_hint: &str,
    mut validate: F,
) -> DomainResult<T>
where
    T: DeserializeOwned,
    F: FnMut(&T) -> DomainResult<()>,
{
    for attempt in 0..2 {
        let raw = match generator.generate(&request).await {
            Ok(val) => val,
            Err(DomainError::Validation(msg))
                if attempt == 0 && msg.contains("invalid JSON object") =>
            {
                request.retry_correction = Some(
                    "The previous response was not a valid JSON object. Regenerate one complete JSON object from the same original sources and exact requested schema, without prose or markdown. This is the only format correction attempt.".into(),
                );
                continue;
            }
            Err(err) => return Err(err),
        };

        let mut grounding_failed = false;
        let check_res: Result<T, DomainError> = match serde_json::from_value::<T>(raw) {
            Ok(parsed) => match validate(&parsed) {
                Ok(()) => return Ok(parsed),
                Err(err) => {
                    grounding_failed = true;
                    Err(err)
                }
            },
            Err(err) => Err(DomainError::Validation(format!(
                "schema decode failed: {err}"
            ))),
        };

        let err = check_res
            .err()
            .unwrap_or_else(|| DomainError::Validation("memory LLM validation failed".into()));
        if attempt == 1 {
            return Err(DomainError::Validation(format!(
                "memory LLM validation correction failed: {err}"
            )));
        }

        let hint = if grounding_failed {
            if let Some(reason) = static_validation_reason(&err) {
                format!(
                    "The previous response failed source-grounding validation ({reason}). Correct the result using only the original sources. {correction_hint}"
                )
            } else {
                format!(
                    "The previous response failed source-grounding validation. Correct the result using only the original sources. {correction_hint}"
                )
            }
        } else {
            format!("The previous response failed strict JSON schema validation. {correction_hint}")
        };

        request.retry_correction = Some(format!(
            "{hint} Regenerate one complete JSON object from the same original sources using the exact requested schema. Array fields must be JSON arrays, never a single string. Keep all required fields and omit unknown fields. Do not invent evidence or change source facts to satisfy the schema. This is the only schema correction attempt."
        ));
    }

    Err(DomainError::Validation(
        "memory LLM schema correction exhausted".into(),
    ))
}

/// Maps internal validation errors to fixed, allowlisted remediation guidance so retry prompts
/// pinpoint the exact broken contract rule without ever reflecting untrusted model strings.
fn static_validation_reason(err: &DomainError) -> Option<&'static str> {
    let DomainError::Validation(msg) = err else {
        return None;
    };
    const REASONS: &[(&str, &str)] = &[
        (
            "LLM quote is not a verbatim span of the referenced source",
            "at least one quote.text is not an exact contiguous substring of its source_id message; copy the exact contiguous span without '...' or word changes, or omit that item",
        ),
        (
            "LLM quote references unknown source",
            "a quote.source_id did not match an id in evidence_source_ids",
        ),
        (
            "assistant and system messages cannot support extracted facts",
            "quotes cited a context-only assistant/system message instead of a user/tool source in evidence_source_ids",
        ),
        (
            "LLM memory requires verbatim quote evidence",
            "an extracted entry had an empty quotes array",
        ),
        ("empty LLM quote", "a quote object had empty text"),
        (
            "validity interval: valid_to must be after valid_from",
            "valid_to preceded valid_from; leave valid_to empty (\"\") for single-day or point-in-time events, or set valid_to strictly after valid_from",
        ),
        (
            "invalid LLM fact validity timestamp",
            "valid_from or valid_to was not empty or RFC3339 (e.g. 2025-02-10T00:00:00Z)",
        ),
        (
            "invalid LLM relation endpoints",
            "a relation referenced a source_key/target_key not defined in this batch or linked a key to itself",
        ),
        (
            "invalid LLM relation type:",
            "a relation used a type outside [mentions_entity, supports, depends_on, resulted_in, used_tool, produced_artifact]",
        ),
        (
            "duplicate LLM",
            "duplicate key across extracted entries in the same batch",
        ),
        (
            "invalid LLM fact category",
            "category was outside [identity, preference, relationship, work, health, schedule, location, travel, skill, finance, opinion, event, general]",
        ),
        (
            "invalid LLM fact identity",
            "a fact key violated [a-z0-9_.-]+ or length <= 120",
        ),
        (
            "invalid LLM generic memory fields",
            "an items entry had invalid key, type, empty title/status, or disallowed type",
        ),
        (
            "invalid LLM entity identity",
            "an entity item lacked non-empty entity_kind or canonical_name",
        ),
        (
            "invalid LLM memory text or score ranges",
            "empty content or scores outside importance [0.5, 2.0], decay_factor [0.5, 3.0], confidence [0.0, 1.0]",
        ),
        (
            "LLM supersedes references an unrelated",
            "supersedes contained an ID not matching an active existing_facts entry with identical key and subject",
        ),
    ];
    REASONS
        .iter()
        .find_map(|(needle, advice)| msg.contains(needle).then_some(*advice))
}
