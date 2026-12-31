use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use memstation_domain::{
    ContentBlock, ContentBlockType, DomainError, MessageRole, Protocol, Provider, StreamEvent,
    StreamEventType, ToolCall, ToolDefinition, UnifiedMessage, UnifiedRequest, UnifiedResponse,
    UsageRecord,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::client::{HttpClient, SseEvent, emit_stream_event, read_sse_response};
use crate::{
    ConfigResolver, RuntimeConfig, first_non_empty, inline_data, json_i32, json_i64, json_string,
    message_text, metadata_string, metadata_without, native_source_fields, native_source_filename,
    raw_json_text, tool_result_content,
};

/// OpenAI upstream adapter supporting both Chat Completions (`/chat/completions`)
/// and Responses API (`/responses`).
pub struct OpenAIAdapter {
    http: HttpClient,
    resolver: Arc<dyn ConfigResolver>,
    name: Provider,
    use_responses: bool,
}

impl OpenAIAdapter {
    pub fn new_compatible(resolver: Arc<dyn ConfigResolver>, timeout: Duration) -> Self {
        Self {
            http: HttpClient::new(timeout),
            resolver,
            name: Provider::OpenAICompatible,
            use_responses: false,
        }
    }

    pub fn new_responses(resolver: Arc<dyn ConfigResolver>, timeout: Duration) -> Self {
        Self {
            http: HttpClient::new(timeout),
            resolver,
            name: Provider::OpenAIResponses,
            use_responses: true,
        }
    }

    pub fn with_http_client(mut self, http: HttpClient) -> Self {
        self.http = http;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.http.timeout()
    }

    pub fn set_timeout(&self, timeout: Duration) {
        self.http.set_timeout(timeout);
    }

    async fn resolve_config(&self) -> Result<RuntimeConfig, DomainError> {
        let cfg = self.resolver.resolve(&self.name).await?;
        if cfg.api_key.trim().is_empty() {
            return Err(DomainError::Unavailable(format!(
                "{} api key is not configured",
                self.name
            )));
        }
        Ok(cfg)
    }

    async fn complete_chat(
        &self,
        req: &UnifiedRequest,
        cfg: &RuntimeConfig,
    ) -> Result<UnifiedResponse, DomainError> {
        let mut payload = build_chat_payload(req, false);
        strip_unsupported_auto_cache_key(&mut payload, &req.provider_metadata, &cfg.base_url);
        let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
        let auth = format!("Bearer {}", cfg.api_key);
        let (raw, _) = self
            .http
            .do_json_request(
                &self.name,
                reqwest::Method::POST,
                &endpoint,
                &[("Authorization", auth.as_str())],
                &payload,
            )
            .await?;
        parse_chat_response(&raw, req, self.name.clone())
    }

    async fn complete_responses(
        &self,
        req: &UnifiedRequest,
        cfg: &RuntimeConfig,
    ) -> Result<UnifiedResponse, DomainError> {
        let mut payload = build_responses_payload(req, false);
        strip_unsupported_auto_cache_key(&mut payload, &req.provider_metadata, &cfg.base_url);
        let endpoint = format!("{}/responses", cfg.base_url.trim_end_matches('/'));
        let auth = format!("Bearer {}", cfg.api_key);
        let (raw, _) = self
            .http
            .do_json_request(
                &self.name,
                reqwest::Method::POST,
                &endpoint,
                &[("Authorization", auth.as_str())],
                &payload,
            )
            .await?;
        parse_responses_response(&raw, req, self.name.clone())
    }

    async fn stream_chat(
        &self,
        req: &UnifiedRequest,
        cfg: &RuntimeConfig,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let mut payload = build_chat_payload(req, true);
        strip_unsupported_auto_cache_key(&mut payload, &req.provider_metadata, &cfg.base_url);
        let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
        let auth = format!("Bearer {}", cfg.api_key);
        let (response, deadline) = self
            .http
            .do_stream_request_with_deadline(
                &self.name,
                reqwest::Method::POST,
                &endpoint,
                &[("Authorization", auth.as_str())],
                &payload,
            )
            .await?;

        let mut state = ChatStreamState::new(req.protocol.clone(), self.name.clone(), &req.model);
        let tx_ref = &tx;
        read_sse_response(response, &self.name, deadline, |sse| {
            let emitted = state.apply_sse_event(&sse);
            async move {
                for event in emitted? {
                    emit_stream_event(tx_ref, event).await?;
                }
                Ok(())
            }
        })
        .await?;

        if state.finish_reason.is_empty() {
            return Err(DomainError::Unavailable(
                "OpenAI stream ended before completion".into(),
            ));
        }
        let (start_event, unified) = state.finalize();
        if let Some(event) = start_event {
            emit_stream_event(&tx, event).await?;
        }
        Ok(unified)
    }

    async fn stream_responses(
        &self,
        req: &UnifiedRequest,
        cfg: &RuntimeConfig,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let mut payload = build_responses_payload(req, true);
        strip_unsupported_auto_cache_key(&mut payload, &req.provider_metadata, &cfg.base_url);
        let endpoint = format!("{}/responses", cfg.base_url.trim_end_matches('/'));
        let auth = format!("Bearer {}", cfg.api_key);
        let (response, deadline) = self
            .http
            .do_stream_request_with_deadline(
                &self.name,
                reqwest::Method::POST,
                &endpoint,
                &[("Authorization", auth.as_str())],
                &payload,
            )
            .await?;

        let mut state =
            ResponsesStreamState::new(req.protocol.clone(), self.name.clone(), &req.model);
        let tx_ref = &tx;
        read_sse_response(response, &self.name, deadline, |sse| {
            let emitted = state.apply_sse_event(&sse);
            async move {
                for event in emitted? {
                    emit_stream_event(tx_ref, event).await?;
                }
                Ok(())
            }
        })
        .await?;

        if state.finish_reason.is_empty() {
            return Err(DomainError::Unavailable(
                "OpenAI stream ended before completion".into(),
            ));
        }
        let (start_event, unified) = state.finalize();
        if let Some(event) = start_event {
            emit_stream_event(&tx, event).await?;
        }
        Ok(unified)
    }
}

#[async_trait]
impl crate::ProviderAdapter for OpenAIAdapter {
    fn name(&self) -> Provider {
        self.name.clone()
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        validate_reasoning_controls(req, &self.name)?;
        let cfg = self.resolve_config().await?;
        if self.use_responses {
            self.complete_responses(req, &cfg).await
        } else {
            self.complete_chat(req, &cfg).await
        }
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        validate_reasoning_controls(req, &self.name)?;
        let cfg = self.resolve_config().await?;
        if self.use_responses {
            self.stream_responses(req, &cfg, tx).await
        } else {
            self.stream_chat(req, &cfg, tx).await
        }
    }

    fn set_timeout(&self, timeout: Duration) {
        self.http.set_timeout(timeout);
    }
}

/// Accept only the explicit Chat toggle. Other vendor parameters must
/// never travel with this control in untrusted provider metadata.
pub fn chat_thinking_type(value: &Value) -> Option<&str> {
    let fields = value.as_object()?;
    if fields.len() != 1 {
        return None;
    }
    fields
        .get("type")?
        .as_str()
        .filter(|kind| matches!(*kind, "enabled" | "disabled"))
}

/// Check the resolved route before streaming or forwarding caller controls.
/// A request may arrive from HTTP or through provider metadata on the RPC.
pub fn validate_reasoning_controls(
    req: &UnifiedRequest,
    upstream: &Provider,
) -> Result<(), DomainError> {
    let effort = &req.reasoning_effort;
    if !effort.is_empty() {
        if !matches!(
            upstream,
            Provider::OpenAICompatible | Provider::OpenAIResponses
        ) {
            return Err(DomainError::Validation(
                "reasoning effort requires an OpenAI Chat or Responses upstream".into(),
            ));
        }
        if effort
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(DomainError::Validation("invalid reasoning effort".into()));
        }
    }
    if let Some(thinking) = req.provider_metadata.get("thinking") {
        if req.protocol != Protocol::OpenAIChat || *upstream != Provider::OpenAICompatible {
            return Err(DomainError::Validation(
                "thinking requires Chat Completions on both sides of the gateway".into(),
            ));
        }
        let mode = chat_thinking_type(thinking).ok_or_else(|| {
            DomainError::Validation(
                "thinking must contain only type set to enabled or disabled".into(),
            )
        })?;
        if (mode == "disabled" && !effort.is_empty()) || (mode == "enabled" && effort == "none") {
            return Err(DomainError::Validation(
                "conflicting thinking and reasoning_effort".into(),
            ));
        }
    }
    Ok(())
}

/// Build an OpenAI Chat Completions (`/chat/completions`) request JSON payload.
pub fn build_chat_payload(req: &UnifiedRequest, stream: bool) -> Value {
    let mut payload = Map::new();
    payload.insert("model".into(), Value::String(req.model.clone()));
    payload.insert(
        "messages".into(),
        Value::Array(build_chat_messages(&req.messages)),
    );
    payload.insert("stream".into(), Value::Bool(stream));

    if stream {
        payload.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    if let Some(temp) = req.temperature {
        payload.insert("temperature".into(), json!(temp));
    }
    if req.max_output_tokens > 0 {
        payload.insert("max_tokens".into(), json!(req.max_output_tokens));
    }
    if req.json_output {
        payload.insert("response_format".into(), json!({ "type": "json_object" }));
    }
    if req.protocol == Protocol::OpenAIChat
        && let Some(kind) = req
            .provider_metadata
            .get("thinking")
            .and_then(chat_thinking_type)
    {
        payload.insert("thinking".into(), json!({ "type": kind }));
    }
    if !req.reasoning_effort.trim().is_empty() {
        payload.insert(
            "reasoning_effort".into(),
            Value::String(req.reasoning_effort.clone()),
        );
    }
    if !req.tools.is_empty() {
        payload.insert("tools".into(), Value::Array(build_chat_tools(&req.tools)));
    }
    if let Some(cache_key) = prompt_cache_key(&req.provider_metadata) {
        payload.insert("prompt_cache_key".into(), Value::String(cache_key));
    }

    Value::Object(payload)
}

/// Build an OpenAI Responses API (`/responses`) request JSON payload.
pub fn build_responses_payload(req: &UnifiedRequest, stream: bool) -> Value {
    let mut payload = Map::new();
    payload.insert("model".into(), Value::String(req.model.clone()));
    payload.insert(
        "input".into(),
        Value::Array(build_responses_input(&req.messages)),
    );
    payload.insert("stream".into(), Value::Bool(stream));

    if let Some(temp) = req.temperature {
        payload.insert("temperature".into(), json!(temp));
    }
    if req.max_output_tokens > 0 {
        payload.insert("max_output_tokens".into(), json!(req.max_output_tokens));
    }
    if req.json_output {
        payload.insert(
            "text".into(),
            json!({ "format": { "type": "json_object" } }),
        );
    }
    if !req.reasoning_effort.trim().is_empty() {
        payload.insert(
            "reasoning".into(),
            json!({ "effort": req.reasoning_effort }),
        );
    }
    if !req.tools.is_empty() {
        payload.insert(
            "tools".into(),
            Value::Array(build_responses_tools(&req.tools)),
        );
    }
    if let Some(cache_key) = prompt_cache_key(&req.provider_metadata) {
        payload.insert("prompt_cache_key".into(), Value::String(cache_key));
    }

    Value::Object(payload)
}

fn prompt_cache_key(metadata: &HashMap<String, Value>) -> Option<String> {
    metadata
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Strip auto-generated `prompt_cache_key` when talking to non-OpenAI compatible endpoints
/// (e.g. Groq, Mistral, Cerebras, Ollama, vLLM) so strict validators do not reject HTTP 400.
/// Caller-explicit `prompt_cache_key` values are always preserved.
fn strip_unsupported_auto_cache_key(
    payload: &mut Value,
    metadata: &HashMap<String, Value>,
    base_url: &str,
) {
    let is_auto = metadata
        .get("_auto_prompt_cache_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_auto {
        return;
    }
    let lower = base_url.trim().to_ascii_lowercase();
    let supports_openai_cache_key =
        lower.is_empty() || lower.contains("api.openai.com") || lower.contains("openai.azure.com");
    if !supports_openai_cache_key && let Some(obj) = payload.as_object_mut() {
        obj.remove("prompt_cache_key");
    }
}

/// Parse an OpenAI Chat Completions JSON response into a [`UnifiedResponse`].
pub fn parse_chat_response(
    raw: &[u8],
    req: &UnifiedRequest,
    provider: Provider,
) -> Result<UnifiedResponse, DomainError> {
    let parsed: OpenAIChatResponse = serde_json::from_slice(raw)
        .map_err(|err| DomainError::Unavailable(format!("decode openai chat response: {err}")))?;

    let mut text = String::new();
    let mut role = MessageRole::Assistant;
    let mut tool_calls = Vec::new();
    let mut blocks = Vec::new();
    let mut finish_reason = String::new();

    if let Some(choice) = parsed.choices.into_iter().next() {
        finish_reason = choice.finish_reason.unwrap_or_default();
        blocks = content_to_blocks(&choice.message.content);
        text = blocks_text(&blocks);
        if text.is_empty() {
            text = content_to_text(&choice.message.content);
        }
        if !choice.message.role.trim().is_empty() {
            role = MessageRole::parse(&choice.message.role);
        }
        tool_calls = parse_chat_tool_calls(choice.message.tool_calls);
    }

    let created_at = parsed
        .created
        .filter(|&ts| ts > 0)
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single())
        .unwrap_or_else(Utc::now);

    let response_id = if parsed.id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        parsed.id
    };
    let model = first_non_empty(&[&parsed.model, &req.model]).to_string();
    let usage = parse_chat_usage(&parsed.usage)?;

    let mut unified = new_unified_response(
        req.protocol.clone(),
        response_id,
        provider,
        model,
        role,
        text,
        created_at,
        usage,
    );
    if !blocks.is_empty() {
        unified.message.blocks = blocks;
    }
    unified.message.tool_calls = tool_calls;
    unified.finish_reason = finish_reason;
    Ok(unified)
}

/// Parse an OpenAI Responses API JSON response into a [`UnifiedResponse`].
pub fn parse_responses_response(
    raw: &[u8],
    req: &UnifiedRequest,
    provider: Provider,
) -> Result<UnifiedResponse, DomainError> {
    let parsed: OpenAIResponsesResponse = serde_json::from_slice(raw).map_err(|err| {
        DomainError::Unavailable(format!("decode openai responses payload: {err}"))
    })?;

    let response_id = if parsed.id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        parsed.id
    };
    let model = first_non_empty(&[&parsed.model, &req.model]).to_string();
    let finish_reason = responses_finish_reason(&parsed.status, parsed.incomplete_details.as_ref());
    let (blocks, text, tool_calls) = extract_responses_output(&parsed.output);
    let usage = parsed.usage.into_usage_record();

    let mut unified = new_unified_response(
        req.protocol.clone(),
        response_id,
        provider,
        model,
        MessageRole::Assistant,
        text,
        Utc::now(),
        usage,
    );
    if !blocks.is_empty() {
        unified.message.blocks = blocks;
    }
    unified.message.tool_calls = tool_calls;
    unified.finish_reason = finish_reason;
    Ok(unified)
}

/// Stateful incremental SSE parser for OpenAI Chat Completions streams.
pub struct ChatStreamState {
    protocol: Protocol,
    provider: Provider,
    response_id: String,
    model: String,
    role: MessageRole,
    created_at: DateTime<Utc>,
    text: String,
    usage: UsageRecord,
    finish_reason: String,
    tools: ChatToolCallAccumulator,
    started: bool,
}

impl ChatStreamState {
    pub fn new(protocol: Protocol, provider: Provider, model: impl Into<String>) -> Self {
        Self {
            protocol,
            provider,
            response_id: String::new(),
            model: model.into(),
            role: MessageRole::Assistant,
            created_at: Utc::now(),
            text: String::new(),
            usage: UsageRecord::default(),
            finish_reason: String::new(),
            tools: ChatToolCallAccumulator::default(),
            started: false,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<StreamEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        if self.response_id.is_empty() {
            self.response_id = Uuid::new_v4().to_string();
        }
        out.push(StreamEvent {
            event_type: StreamEventType::ResponseStart,
            response_id: self.response_id.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            role: self.role.clone(),
            delta: String::new(),
            usage: None,
            created_at: self.created_at,
        });
    }

    pub fn apply_sse_event(&mut self, event: &SseEvent) -> Result<Vec<StreamEvent>, DomainError> {
        let data = event.data.trim();
        if data == "[DONE]" && self.started && self.finish_reason.is_empty() {
            self.finish_reason = "stop".into();
        }
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }

        let chunk: OpenAIChatStreamChunk = serde_json::from_str(data).map_err(|err| {
            DomainError::Unavailable(format!("decode openai chat stream chunk: {err}"))
        })?;

        if chunk.error.is_some() {
            return Err(DomainError::Unavailable("OpenAI chat stream failed".into()));
        }
        if !chunk.id.is_empty() {
            self.response_id = chunk.id;
        }
        if !chunk.model.is_empty() {
            self.model = chunk.model;
        }
        if let Some(ts) = chunk.created.filter(|&ts| ts > 0)
            && let Some(dt) = Utc.timestamp_opt(ts, 0).single()
        {
            self.created_at = dt;
        }
        if let Some(choice) = chunk.choices.first()
            && !choice.delta.role.trim().is_empty()
        {
            self.role = MessageRole::parse(&choice.delta.role);
        }

        let mut events = Vec::new();
        self.ensure_started(&mut events);

        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(reason) = choice.finish_reason
                && !reason.trim().is_empty()
            {
                self.finish_reason = reason;
            }
            self.tools.add(choice.delta.tool_calls);
            let delta = content_to_text(&choice.delta.content);
            if !delta.is_empty() {
                self.text.push_str(&delta);
                events.push(StreamEvent {
                    event_type: StreamEventType::TextDelta,
                    response_id: self.response_id.clone(),
                    provider: self.provider.clone(),
                    model: self.model.clone(),
                    role: self.role.clone(),
                    delta,
                    usage: None,
                    created_at: self.created_at,
                });
            }
        }

        if !chunk.usage.is_null() {
            let record = parse_chat_usage(&chunk.usage)?;
            if usage_is_non_empty(&record) {
                self.usage = record.clone();
                events.push(StreamEvent {
                    event_type: StreamEventType::Usage,
                    response_id: self.response_id.clone(),
                    provider: self.provider.clone(),
                    model: self.model.clone(),
                    role: self.role.clone(),
                    delta: String::new(),
                    usage: Some(record),
                    created_at: self.created_at,
                });
            }
        }

        Ok(events)
    }

    pub fn finalize(mut self) -> (Option<StreamEvent>, UnifiedResponse) {
        let mut start_events = Vec::new();
        if !self.started {
            self.ensure_started(&mut start_events);
        }
        let mut unified = new_unified_response(
            self.protocol,
            self.response_id,
            self.provider,
            self.model,
            self.role,
            self.text,
            self.created_at,
            self.usage,
        );
        unified.message.tool_calls = self.tools.into_tool_calls();
        unified.finish_reason = self.finish_reason;
        (start_events.into_iter().next(), unified)
    }
}

/// Stateful incremental SSE parser for OpenAI Responses API streams.
pub struct ResponsesStreamState {
    protocol: Protocol,
    provider: Provider,
    response_id: String,
    model: String,
    role: MessageRole,
    created_at: DateTime<Utc>,
    text: String,
    usage: UsageRecord,
    finish_reason: String,
    tools: ResponsesToolCallAccumulator,
    started: bool,
}

impl ResponsesStreamState {
    pub fn new(protocol: Protocol, provider: Provider, model: impl Into<String>) -> Self {
        Self {
            protocol,
            provider,
            response_id: String::new(),
            model: model.into(),
            role: MessageRole::Assistant,
            created_at: Utc::now(),
            text: String::new(),
            usage: UsageRecord::default(),
            finish_reason: String::new(),
            tools: ResponsesToolCallAccumulator::default(),
            started: false,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<StreamEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        if self.response_id.is_empty() {
            self.response_id = Uuid::new_v4().to_string();
        }
        out.push(StreamEvent {
            event_type: StreamEventType::ResponseStart,
            response_id: self.response_id.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            role: self.role.clone(),
            delta: String::new(),
            usage: None,
            created_at: self.created_at,
        });
    }

    pub fn apply_sse_event(&mut self, event: &SseEvent) -> Result<Vec<StreamEvent>, DomainError> {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }

        let chunk: OpenAIResponsesStreamChunk = serde_json::from_str(data).map_err(|err| {
            DomainError::Unavailable(format!("decode openai responses stream chunk: {err}"))
        })?;

        if let Some(resp) = &chunk.response {
            if !resp.id.is_empty() {
                self.response_id = resp.id.clone();
            }
            if !resp.model.is_empty() {
                self.model = resp.model.clone();
            }
        }

        let event_kind = if !chunk.event_type.is_empty() {
            chunk.event_type.as_str()
        } else {
            event.event.trim()
        };

        let mut events = Vec::new();
        match event_kind {
            "response.failed" | "error" => {
                return Err(DomainError::Unavailable(
                    "OpenAI response stream failed".into(),
                ));
            }
            "response.created" => {
                self.ensure_started(&mut events);
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = &chunk.item
                    && item.item_type == "function_call"
                {
                    self.tools.add_item(
                        chunk.output_index,
                        &item.id,
                        &item.call_id,
                        &item.name,
                        &item.arguments,
                    );
                }
                self.ensure_started(&mut events);
            }
            "response.function_call_arguments.delta" => {
                self.tools
                    .add_arguments_delta(chunk.output_index, &chunk.item_id, &chunk.delta);
                self.ensure_started(&mut events);
            }
            "response.function_call_arguments.done" => {
                self.tools.add_arguments_done(
                    chunk.output_index,
                    &chunk.item_id,
                    &chunk.call_id,
                    &chunk.name,
                    &chunk.arguments,
                );
                self.ensure_started(&mut events);
            }
            "response.output_text.delta" => {
                self.ensure_started(&mut events);
                if !chunk.delta.is_empty() {
                    self.text.push_str(&chunk.delta);
                    events.push(StreamEvent {
                        event_type: StreamEventType::TextDelta,
                        response_id: self.response_id.clone(),
                        provider: self.provider.clone(),
                        model: self.model.clone(),
                        role: self.role.clone(),
                        delta: chunk.delta,
                        usage: None,
                        created_at: self.created_at,
                    });
                }
            }
            "response.completed" | "response.incomplete" => {
                self.ensure_started(&mut events);
                if let Some(resp) = chunk.response {
                    let (_, completed_text, completed_tools) =
                        extract_responses_output(&resp.output);
                    if self.text.is_empty() && !completed_text.is_empty() {
                        self.text.push_str(&completed_text);
                        events.push(StreamEvent {
                            event_type: StreamEventType::TextDelta,
                            response_id: self.response_id.clone(),
                            provider: self.provider.clone(),
                            model: self.model.clone(),
                            role: self.role.clone(),
                            delta: completed_text,
                            usage: None,
                            created_at: self.created_at,
                        });
                    }
                    self.tools.add_completed(completed_tools);
                    let reason =
                        responses_finish_reason(&resp.status, resp.incomplete_details.as_ref());
                    if !reason.is_empty() {
                        self.finish_reason = reason;
                    }
                    let record = resp.usage.into_usage_record();
                    if usage_is_non_empty(&record) {
                        self.usage = record.clone();
                        events.push(StreamEvent {
                            event_type: StreamEventType::Usage,
                            response_id: self.response_id.clone(),
                            provider: self.provider.clone(),
                            model: self.model.clone(),
                            role: self.role.clone(),
                            delta: String::new(),
                            usage: Some(record),
                            created_at: self.created_at,
                        });
                    }
                }
            }
            _ => {}
        }

        Ok(events)
    }

    pub fn finalize(mut self) -> (Option<StreamEvent>, UnifiedResponse) {
        let mut start_events = Vec::new();
        if !self.started {
            self.ensure_started(&mut start_events);
        }
        let mut unified = new_unified_response(
            self.protocol,
            self.response_id,
            self.provider,
            self.model,
            self.role,
            self.text,
            self.created_at,
            self.usage,
        );
        unified.message.tool_calls = self.tools.into_tool_calls();
        unified.finish_reason = self.finish_reason;
        (start_events.into_iter().next(), unified)
    }
}

// --- Deserialization wire types ---

#[derive(Debug, Default, Deserialize)]
struct OpenAITokenDetails {
    #[serde(default)]
    cached_tokens: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatUsage {
    #[serde(default)]
    prompt_tokens: i32,
    #[serde(default)]
    completion_tokens: i32,
    #[serde(default)]
    total_tokens: i32,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAITokenDetails>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<i32>,
}

/// Chat cache hits are a subset of prompt tokens. DeepSeek can report
/// the same count in two fields, including an explicit nested zero.
pub fn parse_chat_usage(value: &Value) -> Result<UsageRecord, DomainError> {
    if value.is_null() {
        return Ok(UsageRecord::default());
    }
    let invalid = || DomainError::Unavailable("invalid chat completion usage".into());
    if !value.is_object()
        || value
            .get("prompt_tokens_details")
            .is_some_and(|v| !v.is_null() && !v.is_object())
    {
        return Err(invalid());
    }
    let usage = OpenAIChatUsage::deserialize(value).map_err(|_| invalid())?;
    let cached = usage
        .prompt_tokens_details
        .and_then(|details| details.cached_tokens)
        .or(usage.prompt_cache_hit_tokens)
        .unwrap_or(0);
    if usage.prompt_tokens < 0
        || usage.completion_tokens < 0
        || usage.total_tokens < 0
        || usage
            .prompt_cache_hit_tokens
            .is_some_and(|n| !(0..=usage.prompt_tokens).contains(&n))
        || !(0..=usage.prompt_tokens).contains(&cached)
    {
        return Err(invalid());
    }
    let total = if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.prompt_tokens.saturating_add(usage.completion_tokens)
    };
    Ok(UsageRecord {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
        total_tokens: total,
        cached_input_tokens: cached,
        cache_creation_tokens: 0,
    })
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIResponsesUsage {
    #[serde(default)]
    input_tokens: i32,
    #[serde(default)]
    output_tokens: i32,
    #[serde(default)]
    total_tokens: i32,
    #[serde(default)]
    input_tokens_details: Option<OpenAITokenDetails>,
}

impl OpenAIResponsesUsage {
    fn into_usage_record(self) -> UsageRecord {
        let total = if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.input_tokens.saturating_add(self.output_tokens)
        };
        UsageRecord {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            total_tokens: total,
            cached_input_tokens: self
                .input_tokens_details
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0),
            cache_creation_tokens: 0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    choices: Vec<OpenAIChatChoice>,
    #[serde(default)]
    usage: Value,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatChoice {
    #[serde(default)]
    finish_reason: Option<String>,
    #[serde(default)]
    message: OpenAIChatMessage,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatMessage {
    #[serde(default)]
    role: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_calls: Vec<OpenAIChatToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatToolCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: OpenAIFunctionCall,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIFunctionCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatStreamChunk {
    error: Option<Value>,
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    choices: Vec<OpenAIChatStreamChoice>,
    #[serde(default)]
    usage: Value,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatStreamChoice {
    #[serde(default)]
    finish_reason: Option<String>,
    #[serde(default)]
    delta: OpenAIChatStreamDelta,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatStreamDelta {
    #[serde(default)]
    role: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_calls: Vec<OpenAIChatStreamToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIChatStreamToolCall {
    #[serde(default)]
    index: i32,
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: OpenAIFunctionCall,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIIncompleteDetails {
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIResponsesResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    incomplete_details: Option<OpenAIIncompleteDetails>,
    #[serde(default)]
    output: Vec<OpenAIResponsesOutputItem>,
    #[serde(default)]
    usage: OpenAIResponsesUsage,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIResponsesOutputItem {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    arguments: String,
    #[serde(default)]
    content: Vec<Map<String, Value>>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIResponsesStreamChunk {
    #[serde(rename = "type", default)]
    event_type: String,
    #[serde(default)]
    delta: String,
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    arguments: String,
    #[serde(default)]
    item: Option<OpenAIResponsesStreamItem>,
    #[serde(default)]
    output_index: Option<i32>,
    #[serde(default)]
    response: Option<OpenAIResponsesResponse>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAIResponsesStreamItem {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    item_type: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

// --- Payload builders ---

fn build_chat_messages(messages: &[UnifiedMessage]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == MessageRole::Tool && !message.tool_results.is_empty() {
            for result in &message.tool_results {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": result.tool_call_id,
                    "content": tool_result_content(result),
                }));
            }
            continue;
        }
        if message.role == MessageRole::Assistant && !message.tool_calls.is_empty() {
            let content = chat_content(message).unwrap_or(Value::Null);
            out.push(json!({
                "role": message.role.as_str(),
                "content": content,
                "tool_calls": build_chat_tool_calls(&message.tool_calls),
            }));
            continue;
        }
        let content = chat_content(message).unwrap_or_else(|| Value::String(message_text(message)));
        out.push(json!({
            "role": message.role.as_str(),
            "content": content,
        }));
    }
    out
}

fn build_responses_input(messages: &[UnifiedMessage]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == MessageRole::Tool && !message.tool_results.is_empty() {
            for result in &message.tool_results {
                let output = match &result.output {
                    Value::String(_) | Value::Array(_) => result.output.clone(),
                    _ => Value::String(tool_result_content(result)),
                };
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": result.tool_call_id,
                    "output": output,
                }));
            }
            continue;
        }
        if message.role == MessageRole::Assistant && !message.tool_calls.is_empty() {
            for call in &message.tool_calls {
                out.push(json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.name,
                    "arguments": marshal_arguments(&call.arguments),
                }));
            }
            if message_text(message).is_empty() {
                continue;
            }
        }

        let mut content = build_openai_responses_content(message);
        if content.is_empty() {
            let text = message_text(message);
            if text.is_empty() {
                continue;
            }
            content.push(json!({
                "type": "input_text",
                "text": text,
            }));
        }
        out.push(json!({
            "role": message.role.as_str(),
            "content": content,
        }));
    }

    if out.is_empty() {
        out.push(json!({
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": "Continue.",
            }],
        }));
    }
    out
}

fn build_chat_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                }
            })
        })
        .collect()
}

fn build_responses_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
            })
        })
        .collect()
}

fn build_chat_tool_calls(items: &[ToolCall]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "type": "function",
                "function": {
                    "name": item.name,
                    "arguments": marshal_arguments(&item.arguments),
                }
            })
        })
        .collect()
}

/// Convert a [`UnifiedMessage`] into OpenAI Chat Completions `content` (string or multimodal array).
pub fn chat_content(message: &UnifiedMessage) -> Option<Value> {
    let blocks = canonical_blocks(message);
    if blocks.is_empty() {
        return None;
    }
    if blocks.len() == 1 && blocks[0].block_type == ContentBlockType::Text {
        return Some(Value::String(blocks[0].text_proxy()));
    }
    let items: Vec<Value> = blocks.iter().map(chat_content_block).collect();
    if items.is_empty() {
        Some(Value::String(message_text(message)))
    } else {
        Some(Value::Array(items))
    }
}

fn build_openai_responses_content(message: &UnifiedMessage) -> Vec<Value> {
    let blocks = canonical_blocks(message);
    blocks
        .iter()
        .map(|block| openai_responses_content_block(block, false))
        .collect()
}

fn canonical_blocks(message: &UnifiedMessage) -> Vec<ContentBlock> {
    if !message.blocks.is_empty() {
        return message.blocks.clone();
    }
    if message.text.trim().is_empty() {
        return Vec::new();
    }
    vec![ContentBlock::text(message.text.clone())]
}

fn chat_content_block(block: &ContentBlock) -> Value {
    match block.block_type {
        ContentBlockType::Text => json!({
            "type": "text",
            "text": block.text_proxy(),
        }),
        ContentBlockType::Image => {
            if !block.source_url.is_empty() {
                json!({
                    "type": "image_url",
                    "image_url": { "url": block.source_url },
                })
            } else {
                omitted_chat_block(&block.block_type)
            }
        }
        ContentBlockType::Audio => {
            if let Some((mime_type, data)) = inline_data(&block.source_url)
                && matches!(mime_type.as_str(), "audio/wav" | "audio/mpeg" | "audio/mp3")
            {
                let format = if mime_type == "audio/wav" {
                    "wav"
                } else {
                    "mp3"
                };
                json!({
                    "type": "input_audio",
                    "input_audio": {
                        "data": data,
                        "format": format,
                    }
                })
            } else {
                omitted_chat_block(&block.block_type)
            }
        }
        ContentBlockType::File => {
            let mut file = Map::new();
            if !block.provider_file_id.is_empty() {
                file.insert(
                    "file_id".into(),
                    Value::String(block.provider_file_id.clone()),
                );
            } else if inline_data(&block.source_url).is_some() {
                file.insert("file_data".into(), Value::String(block.source_url.clone()));
                file.insert("filename".into(), Value::String(block.filename.clone()));
            }
            if !file.is_empty() {
                json!({
                    "type": "file",
                    "file": Value::Object(file),
                })
            } else {
                omitted_chat_block(&block.block_type)
            }
        }
        ContentBlockType::Video => omitted_chat_block(&block.block_type),
        _ => json!({
            "type": "text",
            "text": block.text_proxy(),
        }),
    }
}

fn omitted_chat_block(block_type: &ContentBlockType) -> Value {
    json!({
        "type": "text",
        "text": format!("[{} omitted: unsupported source format]", block_type.as_str()),
    })
}

fn openai_responses_content_block(block: &ContentBlock, output: bool) -> Value {
    match block.block_type {
        ContentBlockType::Text => {
            let kind = if output { "output_text" } else { "input_text" };
            json!({
                "type": kind,
                "text": block.text_proxy(),
            })
        }
        ContentBlockType::Image => {
            let mut item = Map::new();
            item.insert("type".into(), Value::String("input_image".into()));
            if !block.provider_file_id.is_empty() {
                item.insert(
                    "file_id".into(),
                    Value::String(block.provider_file_id.clone()),
                );
                Value::Object(item)
            } else if !block.source_url.is_empty() {
                item.insert("image_url".into(), Value::String(block.source_url.clone()));
                Value::Object(item)
            } else {
                omitted_responses_block(&block.block_type)
            }
        }
        ContentBlockType::File => {
            let mut item = Map::new();
            item.insert("type".into(), Value::String("input_file".into()));
            if !block.provider_file_id.is_empty() {
                item.insert(
                    "file_id".into(),
                    Value::String(block.provider_file_id.clone()),
                );
                Value::Object(item)
            } else if inline_data(&block.source_url).is_some() {
                item.insert("file_data".into(), Value::String(block.source_url.clone()));
                item.insert("filename".into(), Value::String(block.filename.clone()));
                Value::Object(item)
            } else if !block.source_url.is_empty() {
                item.insert("file_url".into(), Value::String(block.source_url.clone()));
                Value::Object(item)
            } else {
                omitted_responses_block(&block.block_type)
            }
        }
        ContentBlockType::Audio | ContentBlockType::Video => {
            omitted_responses_block(&block.block_type)
        }
        _ => json!({
            "type": "input_text",
            "text": block.text_proxy(),
        }),
    }
}

fn omitted_responses_block(block_type: &ContentBlockType) -> Value {
    json!({
        "type": "input_text",
        "text": format!("[{} omitted: unsupported source format]", block_type.as_str()),
    })
}

// --- Response parsing helpers ---

fn responses_finish_reason(status: &str, incomplete: Option<&OpenAIIncompleteDetails>) -> String {
    if let Some(details) = incomplete {
        let reason = details.reason.trim();
        if !reason.is_empty() {
            return if reason == "max_output_tokens" {
                "length".to_string()
            } else {
                reason.to_string()
            };
        }
    }
    match status.trim() {
        "completed" => "stop".to_string(),
        "" => String::new(),
        other => other.to_string(),
    }
}

fn extract_responses_output(
    output: &[OpenAIResponsesOutputItem],
) -> (Vec<ContentBlock>, String, Vec<ToolCall>) {
    let mut parts = Vec::new();
    let mut blocks = Vec::new();
    let mut tool_calls = Vec::new();

    for item in output {
        if item.item_type == "function_call" {
            let id = first_non_empty(&[&item.call_id, &item.id]).to_string();
            tool_calls.push(ToolCall {
                id,
                name: item.name.clone(),
                arguments: parse_arguments(&item.arguments),
            });
            continue;
        }
        for raw_block in &item.content {
            let block = block_from_map(raw_block);
            let proxy = block.text_proxy();
            if !proxy.is_empty() {
                parts.push(proxy);
            }
            blocks.push(block);
        }
    }

    (blocks, parts.join("\n"), tool_calls)
}

fn content_to_text(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                if let Some(map) = item.as_object() {
                    let text = json_string(map, "text");
                    if !text.is_empty() {
                        parts.push(text);
                    } else {
                        let out_text = json_string(map, "output_text");
                        if !out_text.is_empty() {
                            parts.push(out_text);
                        }
                    }
                }
            }
            parts.join("\n")
        }
        other => {
            let blocks = content_to_blocks(other);
            let text = blocks_text(&blocks);
            if !text.is_empty() {
                text
            } else {
                other.to_string()
            }
        }
    }
}

fn content_to_blocks(content: &Value) -> Vec<ContentBlock> {
    match content {
        Value::Null => Vec::new(),
        Value::String(s) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![ContentBlock::text(s.clone())]
            }
        }
        Value::Array(items) => {
            let mut blocks = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => {
                        blocks.push(ContentBlock::text(s.clone()));
                    }
                    Value::Object(map) => {
                        blocks.push(block_from_map(map));
                    }
                    _ => {}
                }
            }
            blocks
        }
        Value::Object(map) => vec![block_from_map(map)],
        _ => Vec::new(),
    }
}

fn block_from_map(item: &Map<String, Value>) -> ContentBlock {
    let raw = raw_json_text(&Value::Object(item.clone()));
    let block_type = json_string(item, "type").trim().to_ascii_lowercase();
    match block_type.as_str() {
        "" | "text" | "input_text" | "output_text" => {
            let text_val = json_string(item, "text");
            let out_val = json_string(item, "output_text");
            ContentBlock {
                block_type: ContentBlockType::Text,
                text: first_non_empty(&[&text_val, &out_val]).to_string(),
                raw,
                metadata: metadata_without(item, &["type", "text", "output_text"]),
                ..Default::default()
            }
        }
        "input_image" | "image" | "image_url" => {
            let (source_url, file_id, mime_type, metadata) = image_source_fields(item);
            let fname_item = json_string(item, "filename");
            let fname_meta = metadata_string(&metadata, "filename");
            let fname_native = native_source_filename(item);
            let txt_item = json_string(item, "text");
            let txt_cap = metadata_string(&metadata, "caption");
            let txt_ocr = metadata_string(&metadata, "ocr_text");
            ContentBlock {
                block_type: ContentBlockType::Image,
                blob_id: json_string(item, "blob_id"),
                source_url,
                provider_file_id: file_id,
                mime_type,
                filename: first_non_empty(&[&fname_item, &fname_meta, &fname_native]).to_string(),
                text: first_non_empty(&[&txt_item, &txt_cap, &txt_ocr]).to_string(),
                raw,
                metadata,
                ..Default::default()
            }
        }
        "input_audio" | "audio" => {
            let (source_url, file_id, mime_type, metadata) = media_source_fields(item, "audio");
            let fname_item = json_string(item, "filename");
            let fname_meta = metadata_string(&metadata, "filename");
            let fname_native = native_source_filename(item);
            let txt_item = json_string(item, "text");
            let txt_tr = metadata_string(&metadata, "transcript");
            let txt_sum = metadata_string(&metadata, "summary");
            ContentBlock {
                block_type: ContentBlockType::Audio,
                blob_id: json_string(item, "blob_id"),
                source_url,
                provider_file_id: file_id,
                mime_type,
                filename: first_non_empty(&[&fname_item, &fname_meta, &fname_native]).to_string(),
                text: first_non_empty(&[&txt_item, &txt_tr, &txt_sum]).to_string(),
                raw,
                start_ms: json_i64(item.get("start_ms")),
                end_ms: json_i64(item.get("end_ms")),
                duration_ms: json_i64(item.get("duration_ms")),
                metadata,
                ..Default::default()
            }
        }
        "input_video" | "video" => {
            let (source_url, file_id, mime_type, metadata) = media_source_fields(item, "video");
            let fname_item = json_string(item, "filename");
            let fname_meta = metadata_string(&metadata, "filename");
            let fname_native = native_source_filename(item);
            let txt_item = json_string(item, "text");
            let txt_tr = metadata_string(&metadata, "transcript");
            let txt_sum = metadata_string(&metadata, "summary");
            let txt_kf = metadata_string(&metadata, "keyframe_summary");
            ContentBlock {
                block_type: ContentBlockType::Video,
                blob_id: json_string(item, "blob_id"),
                source_url,
                provider_file_id: file_id,
                mime_type,
                filename: first_non_empty(&[&fname_item, &fname_meta, &fname_native]).to_string(),
                text: first_non_empty(&[&txt_item, &txt_tr, &txt_sum, &txt_kf]).to_string(),
                raw,
                start_ms: json_i64(item.get("start_ms")),
                end_ms: json_i64(item.get("end_ms")),
                duration_ms: json_i64(item.get("duration_ms")),
                metadata,
                ..Default::default()
            }
        }
        "file" | "input_file" | "document" => {
            let (source_url, file_id, mime_type, metadata) = media_source_fields(item, "file");
            let fname_item = json_string(item, "filename");
            let fname_meta = metadata_string(&metadata, "filename");
            let fname_native = native_source_filename(item);
            let txt_item = json_string(item, "text");
            let txt_doc = metadata_string(&metadata, "document_text");
            let txt_parsed = metadata_string(&metadata, "parsed_text");
            ContentBlock {
                block_type: ContentBlockType::File,
                blob_id: json_string(item, "blob_id"),
                source_url,
                provider_file_id: file_id,
                mime_type,
                filename: first_non_empty(&[&fname_item, &fname_meta, &fname_native]).to_string(),
                text: first_non_empty(&[&txt_item, &txt_doc, &txt_parsed]).to_string(),
                raw,
                page_index: json_i32(item.get("page_index")),
                start_ms: json_i64(item.get("start_ms")),
                end_ms: json_i64(item.get("end_ms")),
                metadata,
                ..Default::default()
            }
        }
        _ => ContentBlock {
            block_type: ContentBlockType::Unknown,
            text: json_string(item, "text"),
            raw,
            metadata: metadata_without(item, &["type", "text"]),
            ..Default::default()
        },
    }
}

fn image_source_fields(
    item: &Map<String, Value>,
) -> (String, String, String, HashMap<String, Value>) {
    if let Some((u, id, mime)) = native_source_fields(item, "image") {
        return (u, id, mime, HashMap::new());
    }
    let mut metadata =
        metadata_without(item, &["type", "text", "image_url", "file_id", "mime_type"]);
    match item.get("image_url") {
        Some(Value::String(u)) => (
            u.clone(),
            json_string(item, "file_id"),
            json_string(item, "mime_type"),
            metadata,
        ),
        Some(Value::Object(nested)) => {
            for (k, v) in nested {
                metadata.insert(k.clone(), v.clone());
            }
            let url = {
                let u1 = json_string(nested, "url");
                let u2 = json_string(nested, "image_url");
                first_non_empty(&[&u1, &u2]).to_string()
            };
            let fid = {
                let f1 = json_string(item, "file_id");
                let f2 = json_string(nested, "file_id");
                first_non_empty(&[&f1, &f2]).to_string()
            };
            let mime = {
                let m1 = json_string(item, "mime_type");
                let m2 = json_string(nested, "mime_type");
                first_non_empty(&[&m1, &m2]).to_string()
            };
            (url, fid, mime, metadata)
        }
        _ => (
            json_string(item, "source_url"),
            json_string(item, "file_id"),
            json_string(item, "mime_type"),
            metadata,
        ),
    }
}

fn media_source_fields(
    item: &Map<String, Value>,
    key: &str,
) -> (String, String, String, HashMap<String, Value>) {
    if let Some((u, id, mime)) = native_source_fields(item, key) {
        return (u, id, mime, HashMap::new());
    }
    let mut metadata = metadata_without(
        item,
        &["type", "text", key, "mime_type", "file_id", "source_url"],
    );
    match item.get(key) {
        Some(Value::String(u)) => (
            u.clone(),
            json_string(item, "file_id"),
            json_string(item, "mime_type"),
            metadata,
        ),
        Some(Value::Object(nested)) => {
            for (k, v) in nested {
                metadata.insert(k.clone(), v.clone());
            }
            let url = {
                let u1 = json_string(nested, "url");
                let u2 = json_string(nested, "source_url");
                let u3 = json_string(item, "source_url");
                first_non_empty(&[&u1, &u2, &u3]).to_string()
            };
            let fid = {
                let f1 = json_string(nested, "file_id");
                let f2 = json_string(item, "file_id");
                first_non_empty(&[&f1, &f2]).to_string()
            };
            let mime = {
                let m1 = json_string(nested, "mime_type");
                let m2 = json_string(item, "mime_type");
                first_non_empty(&[&m1, &m2]).to_string()
            };
            (url, fid, mime, metadata)
        }
        _ => (
            json_string(item, "source_url"),
            json_string(item, "file_id"),
            json_string(item, "mime_type"),
            metadata,
        ),
    }
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    let parts: Vec<String> = blocks
        .iter()
        .map(ContentBlock::text_proxy)
        .filter(|s| !s.is_empty())
        .collect();
    parts.join("\n")
}

fn parse_chat_tool_calls(items: Vec<OpenAIChatToolCall>) -> Vec<ToolCall> {
    items
        .into_iter()
        .map(|item| ToolCall {
            id: item.id,
            name: item.function.name,
            arguments: parse_arguments(&item.function.arguments),
        })
        .collect()
}

// --- Tool call streaming accumulators ---

#[derive(Default)]
struct ChatToolCallAccumulator {
    items: Vec<ChatToolCallState>,
}

#[derive(Default)]
struct ChatToolCallState {
    id: String,
    name: String,
    arguments: String,
}

impl ChatToolCallAccumulator {
    fn add(&mut self, items: Vec<OpenAIChatStreamToolCall>) {
        for item in items {
            if item.index < 0 {
                continue;
            }
            let idx = item.index as usize;
            while self.items.len() <= idx {
                self.items.push(ChatToolCallState::default());
            }
            let state = &mut self.items[idx];
            if !item.id.trim().is_empty() {
                state.id = item.id;
            }
            if !item.function.name.trim().is_empty() {
                state.name = item.function.name;
            }
            if !item.function.arguments.is_empty() {
                state.arguments.push_str(&item.function.arguments);
            }
        }
    }

    fn into_tool_calls(self) -> Vec<ToolCall> {
        let mut out = Vec::with_capacity(self.items.len());
        for (idx, item) in self.items.into_iter().enumerate() {
            if item.id.trim().is_empty()
                && item.name.trim().is_empty()
                && item.arguments.trim().is_empty()
            {
                continue;
            }
            let id = if item.id.trim().is_empty() {
                format!("call-{}", idx + 1)
            } else {
                item.id
            };
            out.push(ToolCall {
                id,
                name: item.name,
                arguments: parse_arguments(&item.arguments),
            });
        }
        out
    }
}

#[derive(Default)]
struct ResponsesToolCallAccumulator {
    items: BTreeMap<i32, ResponsesToolCallState>,
    index_by_item_id: HashMap<String, i32>,
    completed: Vec<ToolCall>,
}

#[derive(Default)]
struct ResponsesToolCallState {
    item_id: String,
    call: ToolCall,
    arguments: String,
    arguments_set: bool,
}

impl ResponsesToolCallAccumulator {
    fn add_item(
        &mut self,
        index: Option<i32>,
        id: &str,
        call_id: &str,
        name: &str,
        arguments: &str,
    ) {
        let resolved = self.resolve_index(index, &[id, call_id]);
        let current = self.items.entry(resolved).or_default();
        if !id.trim().is_empty() {
            current.item_id = id.to_string();
        }
        if !id.trim().is_empty() || !call_id.trim().is_empty() {
            current.call.id = first_non_empty(&[call_id, id]).to_string();
        }
        if !name.trim().is_empty() {
            current.call.name = name.to_string();
        }
        if !arguments.trim().is_empty() {
            current.arguments = arguments.to_string();
            current.arguments_set = true;
        }
        self.record_index(resolved, &[id, call_id]);
    }

    fn add_arguments_delta(&mut self, index: Option<i32>, item_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let resolved = self.resolve_index(index, &[item_id]);
        let current = self.items.entry(resolved).or_default();
        if !item_id.trim().is_empty() {
            current.item_id = item_id.to_string();
        }
        current.arguments.push_str(delta);
        current.arguments_set = true;
        self.record_index(resolved, &[item_id]);
    }

    fn add_arguments_done(
        &mut self,
        index: Option<i32>,
        item_id: &str,
        call_id: &str,
        name: &str,
        arguments: &str,
    ) {
        let resolved = self.resolve_index(index, &[item_id, call_id]);
        let current = self.items.entry(resolved).or_default();
        if !item_id.trim().is_empty() {
            current.item_id = item_id.to_string();
        }
        if !call_id.trim().is_empty() {
            current.call.id = call_id.to_string();
        }
        if !name.trim().is_empty() {
            current.call.name = name.to_string();
        }
        if !arguments.trim().is_empty() {
            current.arguments = arguments.to_string();
            current.arguments_set = true;
        }
        self.record_index(resolved, &[item_id, call_id]);
    }

    fn add_completed(&mut self, items: Vec<ToolCall>) {
        self.completed.extend(items);
    }

    fn into_tool_calls(self) -> Vec<ToolCall> {
        let mut out = Vec::with_capacity(self.completed.len() + self.items.len());
        let mut seen = HashSet::new();

        let mut append = |call: ToolCall| {
            if call.id.trim().is_empty() && call.name.trim().is_empty() {
                return;
            }
            let key = first_non_empty(&[&call.id, &call.name]).to_string();
            if key.trim().is_empty() {
                out.push(call);
                return;
            }
            if seen.insert(key) {
                out.push(call);
            }
        };

        for call in self.completed {
            append(call);
        }
        for (index, state) in self.items {
            let mut call = state.call;
            if call.id.trim().is_empty() {
                let fallback = format!("call-{}", index + 1);
                call.id = first_non_empty(&[&state.item_id, &fallback]).to_string();
            }
            if state.arguments_set {
                call.arguments = parse_arguments(&state.arguments);
            }
            append(call);
        }
        out
    }

    fn resolve_index(&self, index: Option<i32>, ids: &[&str]) -> i32 {
        if let Some(i) = index
            && i >= 0
        {
            return i;
        }
        for id in ids {
            let trimmed = id.trim();
            if !trimmed.is_empty()
                && let Some(&existing) = self.index_by_item_id.get(trimmed)
            {
                return existing;
            }
        }
        let mut next = 0;
        while self.items.contains_key(&next) {
            next += 1;
        }
        next
    }

    fn record_index(&mut self, index: i32, ids: &[&str]) {
        if index < 0 {
            return;
        }
        for id in ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                self.index_by_item_id.insert(trimmed.to_string(), index);
            }
        }
    }
}

fn marshal_arguments(arguments: &Value) -> String {
    if arguments.is_null() {
        return "{}".to_string();
    }
    serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string())
}

fn parse_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| Value::String(trimmed.to_string()))
}

fn usage_is_non_empty(usage: &UsageRecord) -> bool {
    usage.total_tokens > 0
        || usage.input_tokens > 0
        || usage.output_tokens > 0
        || usage.cached_input_tokens > 0
        || usage.cache_creation_tokens > 0
}

#[allow(clippy::too_many_arguments)]
fn new_unified_response(
    protocol: Protocol,
    response_id: String,
    provider: Provider,
    model: String,
    role: MessageRole,
    text: String,
    created_at: DateTime<Utc>,
    usage: UsageRecord,
) -> UnifiedResponse {
    let response_id = if response_id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        response_id
    };
    let blocks = if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![ContentBlock::text(text.clone())]
    };
    let mut raw = HashMap::new();
    raw.insert(
        "provider".into(),
        Value::String(provider.as_str().to_string()),
    );
    UnifiedResponse {
        response_id,
        protocol,
        provider,
        model,
        message: UnifiedMessage {
            role,
            text,
            blocks,
            ..Default::default()
        },
        usage,
        finish_reason: String::new(),
        created_at,
        raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderAdapter, StaticConfigResolver};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use memstation_domain::ToolResult;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn chat_usage_normalizes_flat_cache_hits_once() {
        for (details, expected) in [
            (Value::Null, 32),
            (json!({}), 32),
            (json!({"cached_tokens":32}), 32),
            (json!({"cached_tokens":0}), 0),
        ] {
            let usage = json!({
                "prompt_tokens": 80,
                "completion_tokens": 7,
                "prompt_cache_hit_tokens": 32,
                "prompt_cache_miss_tokens": 48,
                "prompt_tokens_details": details
            });
            let raw = json!({"usage":usage, "choices":[{"message":{"content":"answer"}}]});
            let response = parse_chat_response(
                raw.to_string().as_bytes(),
                &UnifiedRequest::default(),
                Provider::OpenAICompatible,
            )
            .unwrap();
            let record = parse_chat_usage(&usage).unwrap();
            assert_eq!(response.usage, record);
            assert_eq!(record.cached_input_tokens, expected);
            assert_eq!(record.cache_creation_tokens, 0);
            assert_eq!(record.input_tokens, 80);
            assert_eq!(record.total_tokens, 87);
        }
        assert_eq!(
            parse_chat_usage(&Value::Null).unwrap(),
            UsageRecord::default()
        );
        for invalid in [
            json!({"prompt_cache_hit_tokens":-1}),
            json!({"prompt_tokens":2, "prompt_cache_hit_tokens":4}),
            json!({"prompt_tokens_details":{"cached_tokens":"2"}}),
            json!({"prompt_tokens_details":[0]}),
            json!({"prompt_tokens_details":{"cached_tokens":0},"prompt_cache_hit_tokens":-1}),
            json!({"prompt_tokens":4_294_967_296_u64}),
        ] {
            assert!(parse_chat_usage(&invalid).is_err());
        }
    }

    #[test]
    fn chat_stream_normalizes_flat_cache_hits_without_reasoning() {
        let mut state =
            ChatStreamState::new(Protocol::OpenAIChat, Provider::OpenAICompatible, "fixture");
        let mut events = Vec::new();
        for chunk in [
            json!({"choices":[{"delta":{"role":"assistant","reasoning_content":"hidden"}}]}),
            json!({"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":90,"completion_tokens":7,"total_tokens":97,
                    "prompt_cache_hit_tokens":64,"prompt_cache_miss_tokens":26}}),
        ] {
            events.extend(
                state
                    .apply_sse_event(&SseEvent {
                        event: String::new(),
                        data: chunk.to_string(),
                    })
                    .unwrap(),
            );
        }
        let (_, response) = state.finalize();
        assert_eq!(response.message.text, "answer");
        assert_eq!(response.usage.cached_input_tokens, 64);
        assert_eq!(response.usage.total_tokens, 97);
        assert_eq!(events.last().unwrap().usage.as_ref(), Some(&response.usage));
        assert!(!serde_json::to_string(&events).unwrap().contains("hidden"));
        assert!(!serde_json::to_string(&response).unwrap().contains("hidden"));
    }

    #[test]
    fn chat_thinking_is_validated_and_isolated() {
        let mut req = UnifiedRequest::default();
        assert!(build_chat_payload(&req, false).get("thinking").is_none());
        for bad in [
            Value::Null,
            json!("enabled"),
            json!(["enabled"]),
            json!({"type":"automatic"}),
            json!({"type":"disabled","extra":true}),
        ] {
            req.provider_metadata.insert("thinking".into(), bad);
            assert!(validate_reasoning_controls(&req, &Provider::OpenAICompatible).is_err());
            assert!(build_chat_payload(&req, true).get("thinking").is_none());
        }
        for kind in ["disabled", "enabled"] {
            req.provider_metadata
                .insert("thinking".into(), json!({"type":kind}));
            validate_reasoning_controls(&req, &Provider::OpenAICompatible).unwrap();
            for stream in [false, true] {
                assert_eq!(
                    build_chat_payload(&req, stream)["thinking"],
                    json!({"type":kind})
                );
                assert!(
                    build_responses_payload(&req, stream)
                        .get("thinking")
                        .is_none()
                );
            }
            for upstream in [
                Provider::OpenAIResponses,
                Provider::Anthropic,
                Provider::Gemini,
            ] {
                assert!(validate_reasoning_controls(&req, &upstream).is_err());
            }
        }
        req.protocol = Protocol::OpenAIResponses;
        assert!(validate_reasoning_controls(&req, &Provider::OpenAICompatible).is_err());
        assert!(build_chat_payload(&req, true).get("thinking").is_none());
    }

    #[test]
    fn chat_payload_includes_multimodal_tools_reasoning_json_and_cache_key() {
        let wav_b64 = BASE64_STANDARD.encode(b"RIFF");
        let pdf_b64 = BASE64_STANDARD.encode(b"%PDF-1.4");
        let mut req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::OpenAICompatible,
            model: "gpt-4o-mini".into(),
            temperature: Some(0.2),
            max_output_tokens: 2048,
            json_output: true,
            reasoning_effort: "low".into(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "System instructions".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    blocks: vec![
                        ContentBlock::text("Describe these"),
                        ContentBlock {
                            block_type: ContentBlockType::Image,
                            source_url: "https://example.com/cat.png".into(),
                            ..Default::default()
                        },
                        ContentBlock {
                            block_type: ContentBlockType::Audio,
                            source_url: format!("data:audio/wav;base64,{wav_b64}"),
                            ..Default::default()
                        },
                        ContentBlock {
                            block_type: ContentBlockType::File,
                            source_url: format!("data:application/pdf;base64,{pdf_b64}"),
                            filename: "report.pdf".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![ToolCall {
                        id: "call_1".into(),
                        name: "recall_memory".into(),
                        arguments: json!({"query": "cats"}),
                    }],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Tool,
                    tool_results: vec![ToolResult {
                        tool_call_id: "call_1".into(),
                        name: "recall_memory".into(),
                        output: json!({"items": ["fluffy"]}),
                    }],
                    ..Default::default()
                },
            ],
            tools: vec![ToolDefinition {
                name: "recall_memory".into(),
                description: "Search long-term memory".into(),
                input_schema: HashMap::from([("type".into(), json!("object"))]),
                read_only: true,
            }],
            provider_metadata: HashMap::from([(
                "prompt_cache_key".into(),
                json!("memstation:user-42"),
            )]),
            ..Default::default()
        };

        let payload = build_chat_payload(&req, true);
        assert_eq!(payload["model"], "gpt-4o-mini");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["stream_options"]["include_usage"], true);
        assert_eq!(payload["temperature"], 0.2);
        assert_eq!(payload["max_tokens"], 2048);
        assert_eq!(payload["response_format"]["type"], "json_object");
        assert_eq!(payload["reasoning_effort"], "low");
        assert_eq!(payload["prompt_cache_key"], "memstation:user-42");
        assert_eq!(payload["tools"][0]["function"]["name"], "recall_memory");

        let user_blocks = payload["messages"][1]["content"].as_array().unwrap();
        assert_eq!(user_blocks[0]["type"], "text");
        assert_eq!(user_blocks[1]["type"], "image_url");
        assert_eq!(
            user_blocks[1]["image_url"]["url"],
            "https://example.com/cat.png"
        );
        assert_eq!(user_blocks[2]["type"], "input_audio");
        assert_eq!(user_blocks[2]["input_audio"]["format"], "wav");
        assert_eq!(user_blocks[3]["type"], "file");
        assert_eq!(user_blocks[3]["file"]["filename"], "report.pdf");

        assert_eq!(payload["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(payload["messages"][3]["role"], "tool");
        assert_eq!(payload["messages"][3]["tool_call_id"], "call_1");

        // Blank cache key is omitted
        req.provider_metadata
            .insert("prompt_cache_key".into(), json!("   "));
        let payload2 = build_chat_payload(&req, false);
        assert!(payload2.get("prompt_cache_key").is_none());
        assert!(payload2.get("stream_options").is_none());
    }

    #[test]
    fn responses_payload_uses_protocol_specific_reasoning_format_and_tools() {
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIResponses,
            provider: Provider::OpenAIResponses,
            model: "o4-mini".into(),
            max_output_tokens: 4096,
            json_output: true,
            reasoning_effort: "medium".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                blocks: vec![
                    ContentBlock::text("Check this image"),
                    ContentBlock {
                        block_type: ContentBlockType::Image,
                        source_url: "https://example.com/pic.jpg".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            tools: vec![ToolDefinition {
                name: "get_key_memory".into(),
                description: "Get key memory".into(),
                input_schema: HashMap::from([("type".into(), json!("object"))]),
                read_only: true,
            }],
            provider_metadata: HashMap::from([("prompt_cache_key".into(), json!("resp-cache-1"))]),
            ..Default::default()
        };

        let payload = build_responses_payload(&req, false);
        assert!(payload.get("reasoning_effort").is_none());
        assert_eq!(payload["reasoning"]["effort"], "medium");
        assert_eq!(payload["max_output_tokens"], 4096);
        assert_eq!(payload["text"]["format"]["type"], "json_object");
        assert_eq!(payload["prompt_cache_key"], "resp-cache-1");
        assert_eq!(payload["tools"][0]["type"], "function");
        assert_eq!(payload["tools"][0]["name"], "get_key_memory");
        assert_eq!(payload["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(payload["input"][0]["content"][1]["type"], "input_image");
    }

    #[test]
    fn chat_response_preserves_truncation_cached_tokens_and_tool_calls_without_reasoning_leak() {
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            model: "fixture".into(),
            ..Default::default()
        };

        // Case 1: Truncated reasoning-only response must not leak reasoning_content
        let truncated_raw = br#"{"id":"chatcmpl-1","model":"fixture","choices":[{"finish_reason":"length","message":{"role":"assistant","content":"","reasoning_content":"private chain of thought"}}],"usage":{"prompt_tokens":120,"completion_tokens":8192,"total_tokens":8312,"prompt_tokens_details":{"cached_tokens":96}}}"#;
        let truncated =
            parse_chat_response(truncated_raw, &req, Provider::OpenAICompatible).unwrap();
        assert_eq!(truncated.finish_reason, "length");
        assert_eq!(truncated.message.text, "");
        assert_eq!(truncated.usage.input_tokens, 120);
        assert_eq!(truncated.usage.output_tokens, 8192);
        assert_eq!(truncated.usage.total_tokens, 8312);
        assert_eq!(truncated.usage.cached_input_tokens, 96);

        // Case 2: Tool calls + text
        let tool_raw = br#"{"id":"chatcmpl-2","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_abc","type":"function","function":{"name":"recall_memory","arguments":"{\"query\":\"coffee\"}"}}]}}],"usage":{"prompt_tokens":50,"completion_tokens":20,"total_tokens":70}}"#;
        let resp = parse_chat_response(tool_raw, &req, Provider::OpenAICompatible).unwrap();
        assert_eq!(resp.finish_reason, "tool_calls");
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "call_abc");
        assert_eq!(resp.message.tool_calls[0].name, "recall_memory");
        assert_eq!(
            resp.message.tool_calls[0].arguments,
            json!({"query": "coffee"})
        );
    }

    #[test]
    fn responses_response_parses_cached_tokens_tool_calls_and_finish_reason() {
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIResponses,
            model: "gpt-4.1".into(),
            ..Default::default()
        };
        let raw = br#"{
            "id": "resp_123",
            "model": "gpt-4.1-mini",
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [
                {"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hello world"}]},
                {"id": "fc_1", "type": "function_call", "call_id": "call_9", "name": "lookup", "arguments": "{\"k\":\"v\"}"}
            ],
            "usage": {
                "input_tokens": 500,
                "output_tokens": 60,
                "total_tokens": 560,
                "input_tokens_details": {"cached_tokens": 384}
            }
        }"#;
        let resp = parse_responses_response(raw, &req, Provider::OpenAIResponses).unwrap();
        assert_eq!(resp.response_id, "resp_123");
        assert_eq!(resp.model, "gpt-4.1-mini");
        assert_eq!(resp.finish_reason, "length");
        assert_eq!(resp.message.text, "Hello world");
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "call_9");
        assert_eq!(resp.message.tool_calls[0].arguments, json!({"k": "v"}));
        assert_eq!(resp.usage.cached_input_tokens, 384);
    }

    #[test]
    fn chat_stream_state_parses_deltas_tool_calls_usage_and_done() {
        let mut state =
            ChatStreamState::new(Protocol::OpenAIChat, Provider::OpenAICompatible, "gpt-4o");
        let chunks = [
            r#"{"id":"chatcmpl-s1","model":"gpt-4o","choices":[{"delta":{"role":"assistant","content":"Hel"}}]}"#,
            r#"{"id":"chatcmpl-s1","model":"gpt-4o","choices":[{"delta":{"content":"lo!"}}]}"#,
            r#"{"id":"chatcmpl-s1","model":"gpt-4o","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"recall_memory","arguments":"{\"q\":"}}]}}]}"#,
            r#"{"id":"chatcmpl-s1","model":"gpt-4o","choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"rust\"}"}}]}}]}"#,
            r#"{"id":"chatcmpl-s1","model":"gpt-4o","choices":[],"usage":{"prompt_tokens":200,"completion_tokens":15,"total_tokens":215,"prompt_tokens_details":{"cached_tokens":128}}}"#,
            "[DONE]",
        ];

        let mut emitted = Vec::new();
        for data in chunks {
            emitted.extend(
                state
                    .apply_sse_event(&SseEvent {
                        event: String::new(),
                        data: data.into(),
                    })
                    .unwrap(),
            );
        }
        let (extra_start, unified) = state.finalize();
        assert!(extra_start.is_none());
        assert_eq!(unified.response_id, "chatcmpl-s1");
        assert_eq!(unified.message.text, "Hello!");
        assert_eq!(unified.finish_reason, "tool_calls");
        assert_eq!(unified.message.tool_calls.len(), 1);
        assert_eq!(
            unified.message.tool_calls[0].arguments,
            json!({"q": "rust"})
        );
        assert_eq!(unified.usage.cached_input_tokens, 128);
        assert_eq!(unified.usage.total_tokens, 215);

        assert_eq!(emitted[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(emitted[1].event_type, StreamEventType::TextDelta);
        assert_eq!(emitted[1].delta, "Hel");
        assert_eq!(emitted[2].delta, "lo!");
        assert_eq!(emitted.last().unwrap().event_type, StreamEventType::Usage);
        assert_eq!(
            emitted
                .last()
                .unwrap()
                .usage
                .as_ref()
                .unwrap()
                .cached_input_tokens,
            128
        );
    }

    #[test]
    fn responses_stream_state_parses_text_tool_calls_and_cached_usage() {
        let mut state = ResponsesStreamState::new(
            Protocol::OpenAIResponses,
            Provider::OpenAIResponses,
            "gpt-4.1",
        );
        let events = [
            r#"{"type":"response.created","response":{"id":"resp_s1","model":"gpt-4.1"}}"#,
            r#"{"type":"response.output_text.delta","delta":"Hi "}"#,
            r#"{"type":"response.output_text.delta","delta":"there"}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_42","name":"search","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"{\"term\":"}"#,
            r#"{"type":"response.function_call_arguments.done","output_index":1,"item_id":"fc_1","call_id":"call_42","name":"search","arguments":"{\"term\":\"memory\"}"}"#,
            r#"{"type":"response.completed","response":{"id":"resp_s1","model":"gpt-4.1","status":"completed","output":[],"usage":{"input_tokens":400,"output_tokens":30,"total_tokens":430,"input_tokens_details":{"cached_tokens":256}}}}"#,
        ];

        let mut emitted = Vec::new();
        for data in events {
            emitted.extend(
                state
                    .apply_sse_event(&SseEvent {
                        event: String::new(),
                        data: data.into(),
                    })
                    .unwrap(),
            );
        }
        let (_, unified) = state.finalize();
        assert_eq!(unified.response_id, "resp_s1");
        assert_eq!(unified.message.text, "Hi there");
        assert_eq!(unified.finish_reason, "stop");
        assert_eq!(unified.usage.cached_input_tokens, 256);
        assert_eq!(unified.message.tool_calls.len(), 1);
        assert_eq!(unified.message.tool_calls[0].id, "call_42");
        assert_eq!(unified.message.tool_calls[0].name, "search");
        assert_eq!(
            unified.message.tool_calls[0].arguments,
            json!({"term": "memory"})
        );
        assert_eq!(emitted[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(emitted[1].delta, "Hi ");
        assert_eq!(emitted[2].delta, "there");
        assert_eq!(emitted.last().unwrap().event_type, StreamEventType::Usage);
    }

    #[tokio::test]
    async fn stream_rejects_eof_errors_and_stalled_consumers() {
        for (suffix, capacity) in [
            ("", 8),
            (
                "data: {\"error\":{\"message\":\"failed\"}}\n\ndata: [DONE]\n\n",
                8,
            ),
            ("data: [DONE]\n\n", 1),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let data = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"
                    .to_string()
                    + suffix;
                sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}", data.len()).as_bytes()).await.unwrap();
            });
            let resolver = Arc::new(StaticConfigResolver::single(
                Provider::OpenAICompatible,
                RuntimeConfig::new(format!("http://{addr}/v1"), "fixture"),
            ));
            let adapter = OpenAIAdapter::new_compatible(resolver, Duration::from_millis(500));
            let (tx, _slow_reader) = mpsc::channel(capacity);
            let req = UnifiedRequest {
                protocol: Protocol::OpenAIChat,
                provider: Provider::OpenAICompatible,
                model: "fixture".into(),
                ..Default::default()
            };
            let err = tokio::time::timeout(Duration::from_secs(3), adapter.stream(&req, tx))
                .await
                .unwrap()
                .unwrap_err();
            let reason = if capacity == 1 {
                "consumer timed out"
            } else if suffix.is_empty() {
                "before completion"
            } else {
                "stream failed"
            };
            assert!(err.to_string().contains(reason), "{err}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn openai_adapter_streams_end_to_end_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]);
            assert!(raw_req.starts_with("POST /v1/chat/completions "));
            assert!(
                raw_req
                    .to_ascii_lowercase()
                    .contains("authorization: bearer sk-fixture")
            );

            let sse = concat!(
                "data: {\"id\":\"chat-live\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hello \"}}]}\n\n",
                "data: {\"id\":\"chat-live\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{\"content\":\"Rust\"}}]}\n\n",
                "data: {\"id\":\"chat-live\",\"model\":\"gpt-4o-mini\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let resolver = Arc::new(StaticConfigResolver::single(
            Provider::OpenAICompatible,
            RuntimeConfig::new(format!("http://{addr}/v1"), "sk-fixture"),
        ));
        let adapter = OpenAIAdapter::new_compatible(resolver, Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(16);

        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::OpenAICompatible,
            model: "gpt-4o-mini".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Say hi".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let unified = adapter.stream(&req, tx).await.unwrap();
        let mut received = Vec::new();
        while let Some(ev) = rx.recv().await {
            received.push(ev);
        }
        server.await.unwrap();

        assert_eq!(unified.response_id, "chat-live");
        assert_eq!(unified.message.text, "Hello Rust");
        assert_eq!(unified.finish_reason, "stop");
        assert_eq!(unified.usage.cached_input_tokens, 4);
        assert_eq!(received.len(), 4);
        assert_eq!(received[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(received[1].delta, "Hello ");
        assert_eq!(received[2].delta, "Rust");
        assert_eq!(received[3].event_type, StreamEventType::Usage);
    }

    #[tokio::test]
    async fn openai_responses_adapter_completes_and_streams_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Request 1: non-streaming complete
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let raw_req = String::from_utf8_lossy(&buf[..n]);
                assert!(raw_req.starts_with("POST /v1/responses "));
                assert!(raw_req.contains("\"reasoning\":{\"effort\":\"low\"}"));
                assert!(!raw_req.contains("\"reasoning_effort\""));

                let body = r#"{"id":"resp_c1","model":"o4-mini","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"{\"ok\":true}"}]}],"usage":{"input_tokens":80,"output_tokens":12,"total_tokens":92,"input_tokens_details":{"cached_tokens":64}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }

            // Request 2: streaming SSE
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let raw_req = String::from_utf8_lossy(&buf[..n]);
                assert!(raw_req.starts_with("POST /v1/responses "));

                let sse = concat!(
                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_s2\",\"model\":\"o4-mini\"}}\n\n",
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Streamed\"}\n\n",
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_s2\",\"model\":\"o4-mini\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":40,\"output_tokens\":5,\"total_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":32}}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });

        let resolver = Arc::new(StaticConfigResolver::single(
            Provider::OpenAIResponses,
            RuntimeConfig::new(format!("http://{addr}/v1"), "sk-resp-fixture"),
        ));
        let adapter = OpenAIAdapter::new_responses(resolver, Duration::from_secs(5));
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIResponses,
            provider: Provider::OpenAIResponses,
            model: "o4-mini".into(),
            json_output: true,
            reasoning_effort: "low".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Return json".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let completed = adapter.complete(&req).await.unwrap();
        assert_eq!(completed.response_id, "resp_c1");
        assert_eq!(completed.message.text, "{\"ok\":true}");
        assert_eq!(completed.finish_reason, "stop");
        assert_eq!(completed.usage.cached_input_tokens, 64);

        let (tx, mut rx) = mpsc::channel(16);
        let streamed = adapter.stream(&req, tx).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        server.await.unwrap();

        assert_eq!(streamed.response_id, "resp_s2");
        assert_eq!(streamed.message.text, "Streamed");
        assert_eq!(streamed.usage.cached_input_tokens, 32);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(events[1].delta, "Streamed");
        assert_eq!(events[2].event_type, StreamEventType::Usage);
    }

    #[tokio::test]
    async fn openai_adapter_rejects_missing_api_key() {
        let resolver = Arc::new(StaticConfigResolver::single(
            Provider::OpenAICompatible,
            RuntimeConfig::new("https://api.openai.com/v1", "   "),
        ));
        let adapter = OpenAIAdapter::new_compatible(resolver, Duration::from_secs(5));
        let err = adapter
            .complete(&UnifiedRequest::default())
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)));
        assert!(err.to_string().contains("api key is not configured"));
    }

    #[test]
    fn strip_unsupported_auto_cache_key_respects_endpoint_and_explicit_override() {
        let mut payload = json!({
            "model": "gpt-4.1",
            "prompt_cache_key": "ms:gw:abc123",
        });
        let auto_req = UnifiedRequest {
            provider_metadata: HashMap::from([
                ("prompt_cache_key".into(), json!("ms:gw:abc123")),
                ("_auto_prompt_cache_key".into(), json!(true)),
            ]),
            ..Default::default()
        };
        // Official OpenAI / Azure endpoints retain auto prompt_cache_key.
        strip_unsupported_auto_cache_key(
            &mut payload,
            &auto_req.provider_metadata,
            "https://api.openai.com/v1",
        );
        assert_eq!(payload["prompt_cache_key"], "ms:gw:abc123");

        // Third-party compatible endpoint strips auto prompt_cache_key to avoid 400 errors.
        strip_unsupported_auto_cache_key(
            &mut payload,
            &auto_req.provider_metadata,
            "https://openrouter.ai/api/v1",
        );
        assert!(payload.get("prompt_cache_key").is_none());

        // Caller-explicit prompt_cache_key (without _auto_prompt_cache_key) is ALWAYS preserved.
        let mut explicit_payload = json!({
            "model": "gpt-4.1",
            "prompt_cache_key": "custom-caller-key",
        });
        let explicit_req = UnifiedRequest {
            provider_metadata: HashMap::from([(
                "prompt_cache_key".into(),
                json!("custom-caller-key"),
            )]),
            ..Default::default()
        };
        strip_unsupported_auto_cache_key(
            &mut explicit_payload,
            &explicit_req.provider_metadata,
            "https://openrouter.ai/api/v1",
        );
        assert_eq!(explicit_payload["prompt_cache_key"], "custom-caller-key");
    }
}
