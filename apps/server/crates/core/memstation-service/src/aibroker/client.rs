//! The scope belongs to the future doing the work. It is not a process-wide
//! current workspace and is never inferred from model input or document text.
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Instant;

use chrono::Utc;
use memstation_domain::{
    AICall, DomainError, DomainResult, EmbeddingInput, EmbeddingResult, RerankInput, RerankResult,
    SearchInput,
};
use memstation_store::EmbeddingIndexProfile;
use reqwest::{Method, Response, header::HeaderMap};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::AiBrokerClient;

#[cfg(test)]
mod tests;

tokio::task_local! {
    static ACTIVE_SCOPE: BrokerScope;
}

/// Bound only after workspace access and the active index generation have been resolved.
#[derive(Clone)]
pub struct BrokerScope {
    pub user_id: String,
    pub workspace_id: String,
    pub partition_id: String,
    pub job_id: String,
    pub attempt: i32,
    pub generation_id: String,
    pub embedding_version: i32,
}

impl BrokerScope {
    pub fn search(input: &SearchInput, embedding_version: i32) -> Self {
        Self {
            user_id: input.user_id.clone(),
            workspace_id: input.workspace_id.clone(),
            partition_id: String::new(),
            job_id: Uuid::new_v4().to_string(),
            attempt: 0,
            generation_id: input.generation_id.clone(),
            embedding_version,
        }
    }
    pub async fn run<F: Future>(self, future: F) -> F::Output {
        ACTIVE_SCOPE.scope(self, future).await
    }
    fn current(user: &str) -> DomainResult<Self> {
        let scope = ACTIVE_SCOPE
            .try_with(Clone::clone)
            .map_err(|_| DomainError::AccessDenied)?;
        if user.is_empty()
            || user != scope.user_id
            || scope.workspace_id.trim().is_empty()
            || scope.job_id.trim().is_empty()
            || !(0..=100_000).contains(&scope.attempt)
        {
            return Err(DomainError::AccessDenied);
        }
        Ok(scope)
    }
}

const LIMIT: usize = 2 * 1024 * 1024;
fn invalid() -> DomainError {
    DomainError::Unavailable("invalid memory broker response".into())
}
fn field(headers: &HeaderMap, key: &str) -> DomainResult<String> {
    let mut fields = headers.get_all(key).iter();
    let first = fields
        .next()
        .and_then(|s| s.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .ok_or_else(invalid)?;
    if fields.next().is_some() {
        return Err(invalid());
    }
    Ok(first.to_string())
}
fn validate_response(headers: &HeaderMap, call: &AICall) -> DomainResult<()> {
    if field(headers, "x-memstation-broker-version")? != "1"
        || field(headers, "x-memstation-call-id")? != call.id
    {
        return Err(invalid());
    }
    Ok(())
}

async fn json_body(mut response: Response) -> DomainResult<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
        if bytes.len().saturating_add(chunk.len()) > LIMIT {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: i32,
    completion_tokens: i32,
    #[serde(default)]
    cached_input_tokens: i32,
    #[serde(default)]
    cache_creation_tokens: i32,
}

fn apply_usage(call: &mut AICall, usage: Usage) -> DomainResult<()> {
    if [
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.cached_input_tokens,
        usage.cache_creation_tokens,
    ]
    .iter()
    .any(|&v| v < 0)
    {
        return Err(invalid());
    }
    call.input_tokens = usage.prompt_tokens;
    call.output_tokens = usage.completion_tokens;
    call.cached_input_tokens = usage.cached_input_tokens;
    call.cache_creation_tokens = usage.cache_creation_tokens;
    call.usage_known = true;
    Ok(())
}

impl AiBrokerClient {
    fn request(&self, call: &AICall, method: Method, path: &str) -> reqwest::RequestBuilder {
        let endpoint = format!("{}/{}", self.config.base_url.trim_end_matches('/'), path);
        let span = Uuid::new_v4().simple().to_string();
        let mut req = self
            .http
            .request(method, endpoint)
            .bearer_auth(&self.config.credential)
            .header("X-MemStation-Internal-Call", "memory-broker-v1")
            .header("X-MemStation-Broker-Version", "1")
            .header("X-MemStation-Workspace", &call.workspace_id)
            .header("X-MemStation-Role", &call.role)
            .header("X-MemStation-Job", &call.job_id)
            .header("X-MemStation-Attempt", call.attempt.to_string())
            .header("X-MemStation-Call-Id", &call.id)
            .header(
                "traceparent",
                format!("00-{}-{}-01", call.trace_id, &span[..16]),
            );
        if call.role == "embedding" {
            req = req
                .header(
                    "X-MemStation-Model-Version",
                    &self.config.embedding.model_version,
                )
                .header(
                    "X-MemStation-Embedding-Fingerprint",
                    &self.config.embedding.fingerprint,
                );
        }
        req
    }

    async fn invoke<T>(
        &self,
        scope: BrokerScope,
        role: &str,
        stage: &str,
        mut body: Value,
        decode: impl FnOnce(Value, &AICall) -> DomainResult<T>,
    ) -> DomainResult<T> {
        let path = match role {
            "summary" | "analysis" => "chat/completions",
            "embedding" => "embeddings",
            "rerank" => "memory/rerank/v1",
            _ => return Err(DomainError::AccessDenied),
        };
        let alias = self
            .config
            .roles
            .get(role)
            .ok_or(DomainError::AccessDenied)?;
        body["model"] = Value::String(alias.clone());
        let now = Utc::now();
        let mut call = AICall {
            id: Uuid::new_v4().to_string(),
            trace_id: Uuid::new_v4().simple().to_string(),
            workspace_id: scope.workspace_id,
            user_id: scope.user_id,
            partition_id: scope.partition_id,
            job_id: scope.job_id,
            attempt: scope.attempt,
            role: role.into(),
            stage: stage.into(),
            model_alias: alias.clone(),
            strategy: self.config.strategy.clone(),
            status: "started".into(),
            usage_authority: "broker".into(),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        self.ledger.start_ai_call(call.clone()).await?;
        // A dropped future (worker shutdown, recall deadline) may have reached the broker.
        // Make this call reconcilable before sending the first byte.
        call.status = "unknown".into();
        self.ledger.finish_ai_call(call.clone()).await?;
        let started = Instant::now();
        let result = async {
            let resp = self
                .request(&call, Method::POST, path)
                .json(&body)
                .send()
                .await
                .map_err(|_| {
                    DomainError::Unavailable("memory broker request unavailable".into())
                })?;
            if !resp.status().is_success() {
                let status = resp.status();
                if status.is_client_error() && !matches!(status.as_u16(), 408 | 409) {
                    call.status = "failed".into();
                }
                call.failure_code = format!("broker_http_{}", status.as_u16());
                return Err(DomainError::Unavailable(call.failure_code.clone()));
            }
            let headers = resp.headers();
            validate_response(headers, &call)?;
            let request_id = field(headers, "x-memstation-request-id")?;
            let usage_id = field(headers, "x-memstation-usage-id")?;
            let model = field(headers, "x-memstation-model-version")?;
            if role == "embedding"
                && (model != self.config.embedding.model_version
                    || field(headers, "x-memstation-embedding-fingerprint")?
                        != self.config.embedding.fingerprint)
            {
                call.status = "failed".into();
                call.failure_code = "embedding_identity_mismatch".into();
                return Err(invalid());
            }
            if headers.contains_key("x-memstation-reported-cost")
                || headers.contains_key("x-memstation-currency")
            {
                call.reported_cost = field(headers, "x-memstation-reported-cost")?;
                call.currency = field(headers, "x-memstation-currency")?;
            }
            let data = json_body(resp).await?;
            if data["model"].as_str() != Some(&model) {
                return Err(invalid());
            }
            let usage = serde_json::from_value(data["usage"].clone()).map_err(|_| invalid())?;
            apply_usage(&mut call, usage)?;
            call.provider_request_id = request_id;
            call.broker_usage_id = usage_id;
            call.model_version = model;
            // Once the receipt is valid, a malformed payload is a known failed operation.
            call.status = "failed".into();
            let output = decode(data, &call)?;
            call.status = "complete".into();
            Ok(output)
        }
        .await;
        call.updated_at = Utc::now();
        call.duration_ms = started.elapsed().as_millis() as i64;
        if result.is_err() && call.failure_code.is_empty() {
            call.failure_code = if call.status == "unknown" {
                "broker_unconfirmed"
            } else {
                "broker_invalid_output"
            }
            .into();
        }
        self.ledger.finish_ai_call(call).await?;
        result
    }

    pub(crate) async fn text(
        &self,
        user: &str,
        role: &str,
        stage: &str,
        body: Value,
    ) -> DomainResult<Value> {
        self.invoke(BrokerScope::current(user)?, role, stage, body, |data, _| {
            let choices = data["choices"]
                .as_array()
                .filter(|rows| rows.len() == 1)
                .ok_or_else(invalid)?;
            let choice = &choices[0];
            let msg = &choice["message"];
            if choice["finish_reason"] != "stop"
                || msg["role"] != "assistant"
                || !msg["refusal"].is_null()
                || !msg["tool_calls"].is_null()
                || !msg["function_call"].is_null()
            {
                return Err(invalid());
            }
            let content = msg["content"].as_str().ok_or_else(invalid)?;
            serde_json::from_str::<Value>(content)
                .ok()
                .filter(Value::is_object)
                .ok_or_else(invalid)
        })
        .await
    }

    async fn pin_index(&self, scope: &BrokerScope) -> DomainResult<()> {
        if scope.generation_id.is_empty() || scope.embedding_version <= 0 {
            return Err(DomainError::Validation(
                "AI broker requires an index generation".into(),
            ));
        }
        let identity = &self.config.embedding;
        let profile = match self
            .ledger
            .get_embedding_profile(
                &scope.user_id,
                &scope.workspace_id,
                &scope.generation_id,
                scope.embedding_version,
            )
            .await?
        {
            Some(current) => current,
            None => {
                self.ledger
                    .upsert_embedding_profile(EmbeddingIndexProfile {
                        user_id: scope.user_id.clone(),
                        workspace_id: scope.workspace_id.clone(),
                        generation_id: scope.generation_id.clone(),
                        embedding_version: scope.embedding_version,
                        model_version: identity.model_version.clone(),
                        fingerprint: identity.fingerprint.clone(),
                        dimensions: identity.dimensions,
                        ..Default::default()
                    })
                    .await?
            }
        };
        if profile.model_version != identity.model_version
            || profile.dimensions != identity.dimensions
            || profile.fingerprint != identity.fingerprint
        {
            return Err(DomainError::Validation(
                "broker embedding generation mismatch".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult> {
        let scope = BrokerScope::current(&input.user_id)?;
        let dims = self.config.embedding.dimensions as usize;
        if input.dimensions != 0 && input.dimensions != dims {
            return Err(DomainError::Validation(
                "broker embedding dimensions mismatch".into(),
            ));
        }
        self.pin_index(&scope).await?;
        let body = json!({"input":input.text,"dimensions":dims});
        let stage = if input.input_type == "query" {
            "embedding.query"
        } else {
            "embedding.document"
        };
        self.invoke(scope, "embedding", stage, body, |data, call| {
            let rows = data["data"]
                .as_array()
                .filter(|a| a.len() == 1)
                .ok_or_else(invalid)?;
            if rows[0]["index"] != 0 {
                return Err(invalid());
            }
            let vector: Vec<f32> =
                serde_json::from_value(rows[0]["embedding"].clone()).map_err(|_| invalid())?;
            if vector.len() != dims
                || vector.iter().any(|v| !v.is_finite())
                || vector.iter().all(|v| *v == 0.)
            {
                return Err(invalid());
            }
            Ok(EmbeddingResult {
                model: call.model_version.clone(),
                vector,
                tokens: call.input_tokens,
            })
        })
        .await
    }

    pub(crate) async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>> {
        let scope = BrokerScope::current(&input.user_id)?;
        let ids: HashMap<_, _> = input
            .documents
            .iter()
            .enumerate()
            .map(|(i, d)| (d.id.as_str(), i))
            .collect();
        if ids.len() != input.documents.len()
            || ids.len() > 200
            || ids.keys().any(|id| id.trim().is_empty())
        {
            return Err(DomainError::Validation(
                "invalid broker rerank documents".into(),
            ));
        }
        let body =
            json!({"version":1,"query":input.query,"documents":input.documents,"top_n":ids.len()});
        self.invoke(scope, "rerank", "rerank", body, |data, _| {
            if data["version"] != 1 {
                return Err(invalid());
            }
            let rows = data["results"]
                .as_array()
                .filter(|r| r.len() == ids.len())
                .ok_or_else(invalid)?;
            let mut seen = HashSet::new();
            let mut results = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row["document_id"].as_str().ok_or_else(invalid)?;
                let index = *ids.get(id).ok_or_else(invalid)?;
                let score = row["score"]
                    .as_f64()
                    .filter(|v| (0.0..=1.).contains(v))
                    .ok_or_else(invalid)?;
                if !seen.insert(index) {
                    return Err(invalid());
                }
                results.push(RerankResult {
                    index,
                    document_id: id.into(),
                    score,
                });
            }
            results.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
            if input.top_n > 0 {
                results.truncate(input.top_n);
            }
            Ok(results)
        })
        .await
    }
    pub async fn reconcile_call(&self, mut call: AICall) -> DomainResult<AICall> {
        if call.usage_authority != "broker"
            || call.status != "unknown"
            || Uuid::parse_str(&call.id).is_err()
            || !self.config.roles.contains_key(&call.role)
        {
            return Err(DomainError::AccessDenied);
        }
        let resp = self
            .request(&call, Method::GET, &format!("memory/calls/{}", call.id))
            .send()
            .await
            .map_err(|_| DomainError::Unavailable("broker reconciliation unavailable".into()))?;
        if !resp.status().is_success() {
            return Err(DomainError::Unavailable(
                "broker reconciliation rejected".into(),
            ));
        }
        validate_response(resp.headers(), &call)?;
        let headers = resp.headers().clone();
        let data = json_body(resp).await?;
        if data["call_id"] != call.id
            || data["workspace_id"] != call.workspace_id
            || data["role"] != call.role
        {
            return Err(invalid());
        }
        match data["status"].as_str() {
            Some("unknown" | "processing") => return Ok(call),
            Some("complete") => call.status = "complete".into(),
            Some("failed") => call.status = "failed".into(),
            _ => return Err(invalid()),
        }
        let required = |key: &str| {
            data[key]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 512)
                .map(str::to_owned)
                .ok_or_else(invalid)
        };
        if call.status == "complete"
            || (data["input_tokens"].is_number() && data["output_tokens"].is_number())
        {
            let tokens = |key: &str| {
                data[key]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(invalid)
            };
            apply_usage(
                &mut call,
                Usage {
                    prompt_tokens: tokens("input_tokens")?,
                    completion_tokens: tokens("output_tokens")?,
                    cached_input_tokens: if data["cached_input_tokens"].is_null() {
                        0
                    } else {
                        tokens("cached_input_tokens")?
                    },
                    cache_creation_tokens: if data["cache_creation_tokens"].is_null() {
                        0
                    } else {
                        tokens("cache_creation_tokens")?
                    },
                },
            )?;
            call.provider_request_id = required("request_id")?;
            call.broker_usage_id = required("usage_id")?;
            call.model_version = required("model_version")?;
            if field(&headers, "x-memstation-request-id")? != call.provider_request_id
                || field(&headers, "x-memstation-usage-id")? != call.broker_usage_id
                || field(&headers, "x-memstation-model-version")? != call.model_version
                || (call.status == "complete"
                    && call.role == "embedding"
                    && (call.model_version != self.config.embedding.model_version
                        || field(&headers, "x-memstation-embedding-fingerprint")?
                            != self.config.embedding.fingerprint))
            {
                return Err(invalid());
            }
        }
        call.failure_code = data["failure_code"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(128)
            .collect();
        if let (Some(cost), Some(currency)) =
            (data["reported_cost"].as_str(), data["currency"].as_str())
        {
            call.reported_cost = cost.into();
            call.currency = currency.into();
        }
        call.updated_at = Utc::now();
        self.ledger.finish_ai_call(call.clone()).await?;
        Ok(call)
    }
}
