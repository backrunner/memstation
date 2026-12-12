use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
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
    ConfigResolver, RuntimeConfig, first_non_empty, inline_data, join_system, json_i32, json_i64,
    json_string, metadata_string, metadata_without, raw_json_text, split_system_messages,
    tool_result_content,
};

pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const DEFAULT_ANTHROPIC_MAX_TOKENS: i32 = 1024;

/// Anthropic Messages API (`/messages`) upstream adapter.
pub struct AnthropicAdapter {
    http: HttpClient,
    resolver: Arc<dyn ConfigResolver>,
}

impl AnthropicAdapter {
    pub fn new(resolver: Arc<dyn ConfigResolver>, timeout: Duration) -> Self {
        Self {
            http: HttpClient::new(timeout),
            resolver,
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
        let cfg = self.resolver.resolve(&Provider::Anthropic).await?;
        if cfg.api_key.trim().is_empty() {
            return Err(DomainError::Unavailable(
                "anthropic api key is not configured".into(),
            ));
        }
        Ok(cfg)
    }
}

#[async_trait]
impl crate::ProviderAdapter for AnthropicAdapter {
    fn name(&self) -> Provider {
        Provider::Anthropic
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        let cfg = self.resolve_config().await?;
        let payload = build_anthropic_payload(req, false);
        let endpoint = format!("{}/messages", cfg.base_url.trim_end_matches('/'));
        let (raw, _) = self
            .http
            .do_json_request(
                &Provider::Anthropic,
                reqwest::Method::POST,
                &endpoint,
                &[
                    ("x-api-key", cfg.api_key.as_str()),
                    ("anthropic-version", ANTHROPIC_API_VERSION),
                ],
                &payload,
            )
            .await?;
        parse_anthropic_response(&raw, req)
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let cfg = self.resolve_config().await?;
        let payload = build_anthropic_payload(req, true);
        let endpoint = format!("{}/messages", cfg.base_url.trim_end_matches('/'));
        let (response, deadline) = self
            .http
            .do_stream_request_with_deadline(
                &Provider::Anthropic,
                reqwest::Method::POST,
                &endpoint,
                &[
                    ("x-api-key", cfg.api_key.as_str()),
                    ("anthropic-version", ANTHROPIC_API_VERSION),
                ],
                &payload,
            )
            .await?;

        let mut state = AnthropicStreamState::new(req.protocol.clone(), &req.model);
        let tx_ref = &tx;
        read_sse_response(response, &Provider::Anthropic, deadline, |sse| {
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
                "Anthropic stream ended before completion".into(),
            ));
        }
        let (start_event, unified) = state.finalize();
        if let Some(event) = start_event {
            emit_stream_event(&tx, event).await?;
        }
        Ok(unified)
    }

    fn set_timeout(&self, timeout: Duration) {
        self.http.set_timeout(timeout);
    }
}

/// Build an Anthropic Messages API (`/messages`) request JSON payload.
pub fn build_anthropic_payload(req: &UnifiedRequest, stream: bool) -> Value {
    let (system_parts, chat_messages) = split_system_messages(&req.messages);
    let max_tokens = if req.max_output_tokens > 0 {
        req.max_output_tokens
    } else {
        DEFAULT_ANTHROPIC_MAX_TOKENS
    };

    let cache_control = resolve_system_cache_control(&req.provider_metadata);
    let cache_first_user = req
        .provider_metadata
        .get("cache_first_user_turn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut anthropic_messages = build_anthropic_messages(&chat_messages);
    if let Some(ref cc) = cache_control {
        if cache_first_user && !anthropic_messages.is_empty() {
            // Pin breakpoint on messages[0] (User input payload) so Attempt 0 caches it
            // and retry turns hit the cached prefix without paying cache-write on the
            // transient rejection message.
            apply_message_cache_control(&mut anthropic_messages[0], cc);
        } else if anthropic_messages.len() >= 2 {
            // Place a rolling prefix breakpoint on the last historical turn (messages[len - 2])
            // so multi-turn conversations reuse cached KV across the entire history prefix
            // while keeping the active final user turn dynamic.
            let bp_idx = anthropic_messages.len() - 2;
            apply_message_cache_control(&mut anthropic_messages[bp_idx], cc);
        }
    }

    let mut payload = Map::new();
    payload.insert("model".into(), Value::String(req.model.clone()));
    payload.insert("max_tokens".into(), json!(max_tokens));
    payload.insert("messages".into(), Value::Array(anthropic_messages));

    if stream {
        payload.insert("stream".into(), Value::Bool(true));
    }
    if let Some(temp) = req.temperature {
        payload.insert("temperature".into(), json!(temp));
    }

    let system_text = join_system(&system_parts);
    if !system_text.is_empty() {
        if let Some(ref cc) = cache_control {
            payload.insert(
                "system".into(),
                json!([{
                    "type": "text",
                    "text": system_text,
                    "cache_control": cc,
                }]),
            );
        } else {
            payload.insert("system".into(), Value::String(system_text));
        }
    }

    if !req.tools.is_empty() {
        let mut tools = build_anthropic_tools(&req.tools);
        if let Some(ref cc) = cache_control
            && let Some(Value::Object(last_tool)) = tools.last_mut()
        {
            last_tool.insert("cache_control".into(), cc.clone());
        }
        payload.insert("tools".into(), Value::Array(tools));
    }

    Value::Object(payload)
}

fn apply_message_cache_control(message: &mut Value, cache_control: &Value) {
    if let Some(Value::Array(blocks)) = message.get_mut("content")
        && let Some(Value::Object(last_block)) = blocks.last_mut()
    {
        last_block.insert("cache_control".into(), cache_control.clone());
    }
}

fn resolve_system_cache_control(metadata: &HashMap<String, Value>) -> Option<Value> {
    for key in ["cache_control", "system_cache_control"] {
        if let Some(val) = metadata.get(key) {
            match val {
                Value::Bool(true) => return Some(json!({ "type": "ephemeral" })),
                Value::String(kind) if !kind.trim().is_empty() => {
                    return Some(json!({ "type": kind.trim() }));
                }
                Value::Object(obj) if !obj.is_empty() => return Some(Value::Object(obj.clone())),
                _ => {}
            }
        }
    }
    for key in ["prompt_cache", "enable_prompt_cache"] {
        if matches!(metadata.get(key), Some(Value::Bool(true))) {
            return Some(json!({ "type": "ephemeral" }));
        }
    }
    None
}

/// Parse an Anthropic Messages JSON response into a [`UnifiedResponse`].
pub fn parse_anthropic_response(
    raw: &[u8],
    req: &UnifiedRequest,
) -> Result<UnifiedResponse, DomainError> {
    let parsed: AnthropicResponse = serde_json::from_slice(raw)
        .map_err(|err| DomainError::Unavailable(format!("decode anthropic response: {err}")))?;

    let response_id = if parsed.id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        parsed.id
    };
    let model = first_non_empty(&[&parsed.model, &req.model]).to_string();
    let role = parse_role(&parsed.role);

    let mut blocks = Vec::with_capacity(parsed.content.len());
    let mut parts = Vec::with_capacity(parsed.content.len());
    let mut tool_calls = Vec::new();

    for item in &parsed.content {
        match json_string(item, "type").trim() {
            "text" => {
                let block = anthropic_response_block(item);
                let proxy = block.text_proxy();
                if !proxy.is_empty() {
                    parts.push(proxy);
                }
                blocks.push(block);
            }
            "tool_use" => {
                tool_calls.push(ToolCall {
                    id: json_string(item, "id"),
                    name: json_string(item, "name"),
                    arguments: item.get("input").cloned().unwrap_or(Value::Null),
                });
            }
            _ => {
                if let Some(block) = anthropic_response_block_opt(item) {
                    let proxy = block.text_proxy();
                    if !proxy.is_empty() {
                        parts.push(proxy);
                    }
                    blocks.push(block);
                }
            }
        }
    }

    let text = parts.join("\n");
    let usage = parsed.usage.into_usage_record();
    let mut raw_meta = HashMap::new();
    raw_meta.insert("provider".into(), Value::String("anthropic".into()));

    Ok(UnifiedResponse {
        response_id,
        protocol: req.protocol.clone(),
        provider: Provider::Anthropic,
        model,
        message: UnifiedMessage {
            role,
            text,
            blocks,
            tool_calls,
            ..Default::default()
        },
        usage,
        finish_reason: parsed.stop_reason.unwrap_or_default(),
        created_at: Utc::now(),
        raw: raw_meta,
    })
}

/// Stateful incremental SSE parser for Anthropic Messages streams.
pub struct AnthropicStreamState {
    protocol: Protocol,
    response_id: String,
    model: String,
    role: MessageRole,
    created_at: DateTime<Utc>,
    text: String,
    usage: UsageRecord,
    finish_reason: String,
    tools: StreamToolUseAccumulator,
    started: bool,
}

impl AnthropicStreamState {
    pub fn new(protocol: Protocol, model: impl Into<String>) -> Self {
        Self {
            protocol,
            response_id: String::new(),
            model: model.into(),
            role: MessageRole::Assistant,
            created_at: Utc::now(),
            text: String::new(),
            usage: UsageRecord::default(),
            finish_reason: String::new(),
            tools: StreamToolUseAccumulator::default(),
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
            provider: Provider::Anthropic,
            model: self.model.clone(),
            role: self.role.clone(),
            delta: String::new(),
            usage: None,
            created_at: self.created_at,
        });
    }

    pub fn apply_sse_event(&mut self, event: &SseEvent) -> Result<Vec<StreamEvent>, DomainError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }

        let event_name = if !event.event.trim().is_empty() {
            event.event.trim().to_string()
        } else {
            serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|v| {
                    v.get("type")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .unwrap_or_default()
        };

        let mut events = Vec::new();
        match event_name.as_str() {
            "error" => return Err(DomainError::Unavailable("Anthropic stream failed".into())),
            "ping" | "content_block_stop" | "message_stop" => return Ok(events),
            "message_start" => {
                let chunk: MessageStartEvent = serde_json::from_str(data).map_err(|err| {
                    DomainError::Unavailable(format!("decode anthropic message_start: {err}"))
                })?;
                if !chunk.message.id.is_empty() {
                    self.response_id = chunk.message.id;
                }
                if !chunk.message.model.is_empty() {
                    self.model = chunk.message.model;
                }
                self.role = parse_role(&chunk.message.role);
                self.usage = chunk.message.usage.into_usage_record();
                self.ensure_started(&mut events);
                if self.usage.total_tokens > 0 {
                    events.push(StreamEvent {
                        event_type: StreamEventType::Usage,
                        response_id: self.response_id.clone(),
                        provider: Provider::Anthropic,
                        model: self.model.clone(),
                        role: self.role.clone(),
                        delta: String::new(),
                        usage: Some(self.usage.clone()),
                        created_at: self.created_at,
                    });
                }
            }
            "content_block_start" => {
                let chunk: ContentBlockStartEvent = serde_json::from_str(data).map_err(|err| {
                    DomainError::Unavailable(format!("decode anthropic content_block_start: {err}"))
                })?;
                if json_string(&chunk.content_block, "type") == "tool_use" {
                    self.tools.start(
                        chunk.index,
                        &json_string(&chunk.content_block, "id"),
                        &json_string(&chunk.content_block, "name"),
                        chunk.content_block.get("input").cloned(),
                    );
                    self.ensure_started(&mut events);
                }
            }
            "content_block_delta" => {
                let chunk: ContentBlockDeltaEvent = serde_json::from_str(data).map_err(|err| {
                    DomainError::Unavailable(format!("decode anthropic content_block_delta: {err}"))
                })?;
                match chunk.delta.delta_type.as_str() {
                    "input_json_delta" => {
                        self.tools
                            .add_input_delta(chunk.index, &chunk.delta.partial_json);
                        self.ensure_started(&mut events);
                    }
                    "text_delta" if !chunk.delta.text.is_empty() => {
                        self.ensure_started(&mut events);
                        self.text.push_str(&chunk.delta.text);
                        events.push(StreamEvent {
                            event_type: StreamEventType::TextDelta,
                            response_id: self.response_id.clone(),
                            provider: Provider::Anthropic,
                            model: self.model.clone(),
                            role: self.role.clone(),
                            delta: chunk.delta.text,
                            usage: None,
                            created_at: self.created_at,
                        });
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let chunk: MessageDeltaEvent = serde_json::from_str(data).map_err(|err| {
                    DomainError::Unavailable(format!("decode anthropic message_delta: {err}"))
                })?;
                if let Some(reason) = chunk
                    .delta
                    .and_then(|d| d.stop_reason)
                    .filter(|s| !s.trim().is_empty())
                {
                    self.finish_reason = reason;
                }
                if let Some(usage_delta) = chunk.usage {
                    if let Some(v) = usage_delta.input_tokens {
                        self.usage.input_tokens = self.usage.input_tokens.max(v);
                    }
                    if let Some(v) = usage_delta.output_tokens {
                        self.usage.output_tokens = self.usage.output_tokens.max(v);
                    }
                    if let Some(v) = usage_delta.cache_read_input_tokens {
                        self.usage.cached_input_tokens = self.usage.cached_input_tokens.max(v);
                    }
                    if let Some(v) = usage_delta.cache_creation_input_tokens {
                        self.usage.cache_creation_tokens = self.usage.cache_creation_tokens.max(v);
                    }
                    self.usage.total_tokens = self
                        .usage
                        .input_tokens
                        .saturating_add(self.usage.output_tokens)
                        .saturating_add(self.usage.cached_input_tokens)
                        .saturating_add(self.usage.cache_creation_tokens);

                    if self.usage.total_tokens > 0 {
                        self.ensure_started(&mut events);
                        events.push(StreamEvent {
                            event_type: StreamEventType::Usage,
                            response_id: self.response_id.clone(),
                            provider: Provider::Anthropic,
                            model: self.model.clone(),
                            role: self.role.clone(),
                            delta: String::new(),
                            usage: Some(self.usage.clone()),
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
        let blocks = if self.text.trim().is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::text(self.text.clone())]
        };
        let mut raw_meta = HashMap::new();
        raw_meta.insert("provider".into(), Value::String("anthropic".into()));

        let unified = UnifiedResponse {
            response_id: self.response_id,
            protocol: self.protocol,
            provider: Provider::Anthropic,
            model: self.model,
            message: UnifiedMessage {
                role: self.role,
                text: self.text,
                blocks,
                tool_calls: self.tools.into_tool_calls(),
                ..Default::default()
            },
            usage: self.usage,
            finish_reason: self.finish_reason,
            created_at: self.created_at,
            raw: raw_meta,
        };
        (start_events.into_iter().next(), unified)
    }
}

// --- Deserialization wire types ---

#[derive(Debug, Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: i32,
    #[serde(default)]
    output_tokens: i32,
    #[serde(default)]
    cache_read_input_tokens: i32,
    #[serde(default)]
    cache_creation_input_tokens: i32,
}

impl AnthropicUsage {
    fn into_usage_record(self) -> UsageRecord {
        UsageRecord {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            total_tokens: self
                .input_tokens
                .saturating_add(self.output_tokens)
                .saturating_add(self.cache_read_input_tokens)
                .saturating_add(self.cache_creation_input_tokens),
            cached_input_tokens: self.cache_read_input_tokens,
            cache_creation_tokens: self.cache_creation_input_tokens,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    content: Vec<Map<String, Value>>,
    #[serde(default)]
    usage: AnthropicUsage,
}

#[derive(Debug, Default, Deserialize)]
struct MessageStartEvent {
    #[serde(default)]
    message: MessageStartBody,
}

#[derive(Debug, Default, Deserialize)]
struct MessageStartBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    usage: AnthropicUsage,
}

#[derive(Debug, Default, Deserialize)]
struct ContentBlockStartEvent {
    #[serde(default)]
    index: i32,
    #[serde(default)]
    content_block: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ContentBlockDeltaEvent {
    #[serde(default)]
    index: i32,
    #[serde(default)]
    delta: ContentBlockDelta,
}

#[derive(Debug, Default, Deserialize)]
struct ContentBlockDelta {
    #[serde(rename = "type", default)]
    delta_type: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    partial_json: String,
}

#[derive(Debug, Default, Deserialize)]
struct MessageDeltaEvent {
    #[serde(default)]
    delta: Option<MessageDeltaBody>,
    #[serde(default)]
    usage: Option<AnthropicUsageDelta>,
}

#[derive(Debug, Default, Deserialize)]
struct MessageDeltaBody {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicUsageDelta {
    #[serde(default)]
    input_tokens: Option<i32>,
    #[serde(default)]
    output_tokens: Option<i32>,
    #[serde(default)]
    cache_read_input_tokens: Option<i32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<i32>,
}

// --- Payload builders ---

fn build_anthropic_messages(messages: &[UnifiedMessage]) -> Vec<Value> {
    if messages.is_empty() {
        return vec![json!({
            "role": "user",
            "content": [{
                "type": "text",
                "text": "Continue.",
            }],
        })];
    }

    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == MessageRole::Tool && !message.tool_results.is_empty() {
            let mut content: Vec<Value> = message
                .tool_results
                .iter()
                .map(|result| {
                    let output = match &result.output {
                        Value::String(_) | Value::Array(_) => result.output.clone(),
                        _ => Value::String(tool_result_content(result)),
                    };
                    json!({
                        "type": "tool_result",
                        "tool_use_id": result.tool_call_id,
                        "content": output,
                    })
                })
                .collect();
            // Anthropic requires consecutive tool_result blocks from parallel tool calls to be
            // grouped inside a single `"role": "user"` turn.
            if let Some(prev) = out.last_mut()
                && prev.get("role").and_then(Value::as_str) == Some("user")
                && let Some(prev_arr) = prev.get_mut("content").and_then(Value::as_array_mut)
                && prev_arr
                    .first()
                    .and_then(|v| v.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_result")
            {
                prev_arr.append(&mut content);
            } else {
                out.push(json!({
                    "role": "user",
                    "content": content,
                }));
            }
            continue;
        }

        let mut content = build_anthropic_blocks(message);
        for call in &message.tool_calls {
            let input = if call.arguments.is_object() {
                call.arguments.clone()
            } else if call.arguments.is_null() {
                json!({})
            } else {
                call.arguments.clone()
            };
            content.push(json!({
                "type": "tool_use",
                "id": call.id,
                "name": call.name,
                "input": input,
            }));
        }
        if content.is_empty() {
            content.push(json!({
                "type": "text",
                "text": "Continue.",
            }));
        }
        let role = match message.role {
            MessageRole::Assistant => "assistant",
            _ => "user",
        };
        if role == "user"
            && let Some(prev) = out.last_mut()
            && prev.get("role").and_then(Value::as_str) == Some("user")
            && let Some(prev_arr) = prev.get_mut("content").and_then(Value::as_array_mut)
        {
            prev_arr.append(&mut content);
        } else {
            out.push(json!({
                "role": role,
                "content": content,
            }));
        }
    }
    out
}

fn build_anthropic_blocks(message: &UnifiedMessage) -> Vec<Value> {
    let owned_fallback;
    let blocks: &[ContentBlock] = if !message.blocks.is_empty() {
        &message.blocks
    } else if !message.text.trim().is_empty() {
        owned_fallback = [ContentBlock::text(message.text.clone())];
        &owned_fallback
    } else {
        &[]
    };

    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.block_type {
            ContentBlockType::Text => {
                let text = block.text_proxy();
                if !text.is_empty() {
                    out.push(json!({
                        "type": "text",
                        "text": text,
                    }));
                }
            }
            ContentBlockType::Image | ContentBlockType::File => {
                let kind = if block.block_type == ContentBlockType::File {
                    "document"
                } else {
                    "image"
                };
                let source = if !block.provider_file_id.is_empty() {
                    Some(json!({
                        "type": "file",
                        "file_id": block.provider_file_id,
                    }))
                } else if let Some((mime_type, data)) = inline_data(&block.source_url) {
                    Some(json!({
                        "type": "base64",
                        "media_type": mime_type,
                        "data": data,
                    }))
                } else if !block.source_url.is_empty() {
                    Some(json!({
                        "type": "url",
                        "url": block.source_url,
                    }))
                } else {
                    None
                };

                if let Some(source) = source {
                    out.push(json!({
                        "type": kind,
                        "source": source,
                    }));
                } else {
                    out.push(json!({
                        "type": "text",
                        "text": format!("[{} omitted: source unavailable]", block.block_type.as_str()),
                    }));
                }
            }
            ContentBlockType::Audio | ContentBlockType::Video => {
                out.push(json!({
                    "type": "text",
                    "text": format!("[{} omitted: unsupported by protocol]", block.block_type.as_str()),
                }));
            }
            _ => {
                let text = block.text_proxy();
                if !text.is_empty() {
                    out.push(json!({
                        "type": "text",
                        "text": text,
                    }));
                }
            }
        }
    }
    out
}

fn build_anthropic_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
            })
        })
        .collect()
}

// --- Response block & streaming tool accumulators ---

fn anthropic_response_block(item: &Map<String, Value>) -> ContentBlock {
    anthropic_response_block_opt(item).unwrap_or_default()
}

fn anthropic_response_block_opt(item: &Map<String, Value>) -> Option<ContentBlock> {
    let raw = raw_json_text(&Value::Object(item.clone()));
    let all_meta = metadata_without(item, &[]);
    match json_string(item, "type").trim() {
        "text" => Some(ContentBlock {
            block_type: ContentBlockType::Text,
            text: json_string(item, "text"),
            raw,
            metadata: metadata_without(item, &["type", "text"]),
            ..Default::default()
        }),
        "image" => {
            let mut source_url = json_string(item, "source_url");
            if source_url.is_empty()
                && let Some(source) = item.get("source").and_then(Value::as_object)
            {
                source_url = json_string(source, "url");
            }
            let mime1 = json_string(item, "mime_type");
            let mime2 = json_string(item, "media_type");
            let t1 = json_string(item, "text");
            let t2 = metadata_string(&all_meta, "caption");
            let t3 = metadata_string(&all_meta, "ocr_text");
            Some(ContentBlock {
                block_type: ContentBlockType::Image,
                source_url,
                provider_file_id: json_string(item, "file_id"),
                mime_type: first_non_empty(&[&mime1, &mime2]).to_string(),
                filename: json_string(item, "filename"),
                text: first_non_empty(&[&t1, &t2, &t3]).to_string(),
                raw,
                metadata: metadata_without(
                    item,
                    &[
                        "type",
                        "source_url",
                        "file_id",
                        "mime_type",
                        "media_type",
                        "filename",
                        "text",
                    ],
                ),
                ..Default::default()
            })
        }
        "document" | "file" => {
            let mime1 = json_string(item, "mime_type");
            let mime2 = json_string(item, "media_type");
            let t1 = json_string(item, "text");
            let t2 = metadata_string(&all_meta, "document_text");
            let t3 = metadata_string(&all_meta, "parsed_text");
            Some(ContentBlock {
                block_type: ContentBlockType::File,
                source_url: json_string(item, "source_url"),
                provider_file_id: json_string(item, "file_id"),
                mime_type: first_non_empty(&[&mime1, &mime2]).to_string(),
                filename: json_string(item, "filename"),
                text: first_non_empty(&[&t1, &t2, &t3]).to_string(),
                raw,
                page_index: json_i32(item.get("page_index")),
                metadata: metadata_without(
                    item,
                    &[
                        "type",
                        "source_url",
                        "file_id",
                        "mime_type",
                        "media_type",
                        "filename",
                        "text",
                        "page_index",
                    ],
                ),
                ..Default::default()
            })
        }
        "audio" => {
            let mime1 = json_string(item, "mime_type");
            let mime2 = json_string(item, "media_type");
            let t1 = json_string(item, "text");
            let t2 = metadata_string(&all_meta, "transcript");
            let t3 = metadata_string(&all_meta, "summary");
            Some(ContentBlock {
                block_type: ContentBlockType::Audio,
                source_url: json_string(item, "source_url"),
                provider_file_id: json_string(item, "file_id"),
                mime_type: first_non_empty(&[&mime1, &mime2]).to_string(),
                filename: json_string(item, "filename"),
                text: first_non_empty(&[&t1, &t2, &t3]).to_string(),
                raw,
                start_ms: json_i64(item.get("start_ms")),
                end_ms: json_i64(item.get("end_ms")),
                metadata: metadata_without(
                    item,
                    &[
                        "type",
                        "source_url",
                        "file_id",
                        "mime_type",
                        "media_type",
                        "filename",
                        "text",
                        "start_ms",
                        "end_ms",
                    ],
                ),
                ..Default::default()
            })
        }
        "video" => {
            let mime1 = json_string(item, "mime_type");
            let mime2 = json_string(item, "media_type");
            let t1 = json_string(item, "text");
            let t2 = metadata_string(&all_meta, "transcript");
            let t3 = metadata_string(&all_meta, "summary");
            let t4 = metadata_string(&all_meta, "keyframe_summary");
            Some(ContentBlock {
                block_type: ContentBlockType::Video,
                source_url: json_string(item, "source_url"),
                provider_file_id: json_string(item, "file_id"),
                mime_type: first_non_empty(&[&mime1, &mime2]).to_string(),
                filename: json_string(item, "filename"),
                text: first_non_empty(&[&t1, &t2, &t3, &t4]).to_string(),
                raw,
                start_ms: json_i64(item.get("start_ms")),
                end_ms: json_i64(item.get("end_ms")),
                metadata: metadata_without(
                    item,
                    &[
                        "type",
                        "source_url",
                        "file_id",
                        "mime_type",
                        "media_type",
                        "filename",
                        "text",
                        "start_ms",
                        "end_ms",
                    ],
                ),
                ..Default::default()
            })
        }
        _ => {
            let text = json_string(item, "text");
            if text.trim().is_empty() && raw.trim().is_empty() {
                return None;
            }
            Some(ContentBlock {
                block_type: ContentBlockType::Unknown,
                text,
                raw,
                metadata: metadata_without(item, &["type", "text"]),
                ..Default::default()
            })
        }
    }
}

#[derive(Default)]
struct StreamToolUseAccumulator {
    items: Vec<StreamToolUseState>,
}

#[derive(Default)]
struct StreamToolUseState {
    id: String,
    name: String,
    input: Option<Value>,
    input_raw: String,
}

impl StreamToolUseAccumulator {
    fn start(&mut self, index: i32, id: &str, name: &str, input: Option<Value>) {
        if index < 0 {
            return;
        }
        let idx = index as usize;
        while self.items.len() <= idx {
            self.items.push(StreamToolUseState::default());
        }
        let state = &mut self.items[idx];
        if !id.trim().is_empty() {
            state.id = id.to_string();
        }
        if !name.trim().is_empty() {
            state.name = name.to_string();
        }
        if let Some(val) = input
            && !val.is_null()
        {
            state.input = Some(val);
        }
    }

    fn add_input_delta(&mut self, index: i32, partial_json: &str) {
        if index < 0 || partial_json.is_empty() {
            return;
        }
        let idx = index as usize;
        while self.items.len() <= idx {
            self.items.push(StreamToolUseState::default());
        }
        self.items[idx].input_raw.push_str(partial_json);
    }

    fn into_tool_calls(self) -> Vec<ToolCall> {
        let mut out = Vec::with_capacity(self.items.len());
        for (index, item) in self.items.into_iter().enumerate() {
            if item.id.trim().is_empty()
                && item.name.trim().is_empty()
                && item.input_raw.trim().is_empty()
                && item.input.is_none()
            {
                continue;
            }
            let id = if item.id.trim().is_empty() {
                format!("toolu_{}", index + 1)
            } else {
                item.id
            };
            let raw = item.input_raw.trim();
            let arguments = if !raw.is_empty() {
                serde_json::from_str::<Value>(raw)
                    .unwrap_or_else(|_| Value::String(raw.to_string()))
            } else {
                item.input.unwrap_or(Value::Null)
            };
            out.push(ToolCall {
                id,
                name: item.name,
                arguments,
            });
        }
        out
    }
}

fn parse_role(value: &str) -> MessageRole {
    if value.trim().is_empty() {
        MessageRole::Assistant
    } else {
        MessageRole::parse(value)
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
    fn anthropic_payload_supports_system_cache_control_multimodal_and_tools() {
        let img_b64 = BASE64_STANDARD.encode(b"\x89PNG");
        let mut req = UnifiedRequest {
            protocol: Protocol::Anthropic,
            provider: Provider::Anthropic,
            model: "claude-sonnet-4-20250514".into(),
            max_output_tokens: 2048,
            temperature: Some(0.3),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "You are a memory assistant.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    blocks: vec![
                        ContentBlock::text("Analyze this"),
                        ContentBlock {
                            block_type: ContentBlockType::Image,
                            source_url: format!("data:image/png;base64,{img_b64}"),
                            ..Default::default()
                        },
                        ContentBlock {
                            block_type: ContentBlockType::File,
                            provider_file_id: "file_ant_1".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![ToolCall {
                        id: "toolu_1".into(),
                        name: "recall_memory".into(),
                        arguments: json!({"query": "tea"}),
                    }],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Tool,
                    tool_results: vec![ToolResult {
                        tool_call_id: "toolu_1".into(),
                        name: "recall_memory".into(),
                        output: json!({"content": "Prefers oolong tea"}),
                    }],
                    ..Default::default()
                },
            ],
            tools: vec![ToolDefinition {
                name: "recall_memory".into(),
                description: "Recall memories".into(),
                input_schema: HashMap::from([("type".into(), json!("object"))]),
                read_only: true,
            }],
            ..Default::default()
        };

        // Without cache_control metadata: plain string system
        let plain = build_anthropic_payload(&req, false);
        assert_eq!(plain["system"], "You are a memory assistant.");
        assert_eq!(plain["max_tokens"], 2048);
        assert!(plain.get("stream").is_none());

        // With cache_control metadata: structured system block with ephemeral cache_control
        req.provider_metadata
            .insert("cache_control".into(), json!({ "type": "ephemeral" }));
        let cached = build_anthropic_payload(&req, true);
        assert_eq!(cached["stream"], true);
        assert_eq!(cached["system"][0]["type"], "text");
        assert_eq!(cached["system"][0]["text"], "You are a memory assistant.");
        assert_eq!(cached["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(cached["tools"][0]["cache_control"]["type"], "ephemeral");

        let user_blocks = cached["messages"][0]["content"].as_array().unwrap();
        assert_eq!(user_blocks[0]["type"], "text");
        assert_eq!(user_blocks[1]["type"], "image");
        assert_eq!(user_blocks[1]["source"]["type"], "base64");
        assert_eq!(user_blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(user_blocks[2]["type"], "document");
        assert_eq!(user_blocks[2]["source"]["type"], "file");
        assert_eq!(user_blocks[2]["source"]["file_id"], "file_ant_1");

        assert_eq!(cached["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(cached["messages"][2]["role"], "user");
        assert_eq!(cached["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(
            cached["messages"][2]["content"][0]["tool_use_id"],
            "toolu_1"
        );
        assert_eq!(
            cached["messages"][2]["content"][0]["content"],
            "Prefers oolong tea"
        );
    }

    #[test]
    fn anthropic_response_parses_cache_tokens_tool_use_and_stop_reason() {
        let req = UnifiedRequest {
            protocol: Protocol::Anthropic,
            model: "claude-sonnet-4-20250514".into(),
            ..Default::default()
        };
        let raw = br#"{
            "id": "msg_01abc",
            "model": "claude-sonnet-4-20250514",
            "role": "assistant",
            "stop_reason": "tool_use",
            "content": [
                {"type": "text", "text": "Checking memory."},
                {"type": "tool_use", "id": "toolu_99", "name": "get_key_memory", "input": {"key": "preferences"}}
            ],
            "usage": {
                "input_tokens": 120,
                "output_tokens": 45,
                "cache_read_input_tokens": 1500,
                "cache_creation_input_tokens": 300
            }
        }"#;

        let resp = parse_anthropic_response(raw, &req).unwrap();
        assert_eq!(resp.response_id, "msg_01abc");
        assert_eq!(resp.finish_reason, "tool_use");
        assert_eq!(resp.message.text, "Checking memory.");
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "toolu_99");
        assert_eq!(resp.message.tool_calls[0].name, "get_key_memory");
        assert_eq!(
            resp.message.tool_calls[0].arguments,
            json!({"key": "preferences"})
        );
        assert_eq!(resp.usage.input_tokens, 120);
        assert_eq!(resp.usage.output_tokens, 45);
        assert_eq!(resp.usage.cached_input_tokens, 1500);
        assert_eq!(resp.usage.cache_creation_tokens, 300);
        assert_eq!(resp.usage.total_tokens, 1965);
    }

    #[test]
    fn anthropic_stream_state_parses_message_start_deltas_tools_and_cache_usage() {
        let mut state = AnthropicStreamState::new(Protocol::Anthropic, "claude-sonnet-4-20250514");
        let events = [
            SseEvent {
                event: "message_start".into(),
                data: r#"{"type":"message_start","message":{"id":"msg_s1","model":"claude-sonnet-4-20250514","role":"assistant","usage":{"input_tokens":80,"output_tokens":1,"cache_read_input_tokens":1024,"cache_creation_input_tokens":256}}}"#.into(),
            },
            SseEvent {
                event: "content_block_delta".into(),
                data: r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done: "}}"#.into(),
            },
            SseEvent {
                event: "content_block_delta".into(),
                data: r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"all set"}}"#.into(),
            },
            SseEvent {
                event: "content_block_start".into(),
                data: r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_7","name":"recall_memory","input":{}}}"#.into(),
            },
            SseEvent {
                event: "content_block_delta".into(),
                data: r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"tri"}}"#.into(),
            },
            SseEvent {
                event: "content_block_delta".into(),
                data: r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"p\"}"}}"#.into(),
            },
            SseEvent {
                event: "message_delta".into(),
                data: r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#.into(),
            },
        ];

        let mut emitted = Vec::new();
        for ev in &events {
            emitted.extend(state.apply_sse_event(ev).unwrap());
        }
        let (_, unified) = state.finalize();

        assert_eq!(unified.response_id, "msg_s1");
        assert_eq!(unified.message.text, "Done: all set");
        assert_eq!(unified.finish_reason, "end_turn");
        assert_eq!(unified.usage.input_tokens, 80);
        assert_eq!(unified.usage.output_tokens, 42);
        assert_eq!(unified.usage.cached_input_tokens, 1024);
        assert_eq!(unified.usage.cache_creation_tokens, 256);
        assert_eq!(unified.usage.total_tokens, 1402);
        assert_eq!(unified.message.tool_calls.len(), 1);
        assert_eq!(unified.message.tool_calls[0].id, "toolu_7");
        assert_eq!(
            unified.message.tool_calls[0].arguments,
            json!({"q": "trip"})
        );

        assert_eq!(emitted[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(emitted[1].event_type, StreamEventType::Usage);
        assert_eq!(emitted[2].delta, "Done: ");
        assert_eq!(emitted[3].delta, "all set");
        assert_eq!(emitted.last().unwrap().event_type, StreamEventType::Usage);
    }

    #[tokio::test]
    async fn anthropic_adapter_sends_required_headers_and_parses_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(raw_req.starts_with("post /v1/messages "));
            assert!(raw_req.contains("anthropic-version: 2023-06-01"));
            assert!(raw_req.contains("x-api-key: sk-ant-test"));

            let body = r#"{"id":"msg_live","model":"claude-sonnet-4-20250514","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Hello from Claude"}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":20}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let resolver = Arc::new(StaticConfigResolver::single(
            Provider::Anthropic,
            RuntimeConfig::new(format!("http://{addr}/v1"), "sk-ant-test"),
        ));
        let adapter = AnthropicAdapter::new(resolver, Duration::from_secs(5));
        let req = UnifiedRequest {
            protocol: Protocol::Anthropic,
            provider: Provider::Anthropic,
            model: "claude-sonnet-4-20250514".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Hello".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let unified = adapter.complete(&req).await.unwrap();
        server.await.unwrap();
        assert_eq!(unified.message.text, "Hello from Claude");
        assert_eq!(unified.usage.cached_input_tokens, 20);
        assert_eq!(unified.finish_reason, "end_turn");
    }

    #[tokio::test]
    async fn anthropic_adapter_streams_end_to_end_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]);
            assert!(raw_req.contains("\"cache_control\":{\"type\":\"ephemeral\"}"));

            let sse = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stream\",\"model\":\"claude-sonnet-4-20250514\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":50,\"output_tokens\":0,\"cache_read_input_tokens\":400,\"cache_creation_input_tokens\":100}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Anthropic\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":15}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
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
            Provider::Anthropic,
            RuntimeConfig::new(format!("http://{addr}/v1"), "sk-ant-stream"),
        ));
        let adapter = AnthropicAdapter::new(resolver, Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(16);

        let req = UnifiedRequest {
            protocol: Protocol::Anthropic,
            provider: Provider::Anthropic,
            model: "claude-sonnet-4-20250514".into(),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "Cache this system prompt.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "Say hi".into(),
                    ..Default::default()
                },
            ],
            provider_metadata: HashMap::from([("cache_control".into(), json!(true))]),
            ..Default::default()
        };

        let unified = adapter.stream(&req, tx).await.unwrap();
        let mut received = Vec::new();
        while let Some(ev) = rx.recv().await {
            received.push(ev);
        }
        server.await.unwrap();

        assert_eq!(unified.response_id, "msg_stream");
        assert_eq!(unified.message.text, "Hello Anthropic");
        assert_eq!(unified.finish_reason, "end_turn");
        assert_eq!(unified.usage.input_tokens, 50);
        assert_eq!(unified.usage.output_tokens, 15);
        assert_eq!(unified.usage.cached_input_tokens, 400);
        assert_eq!(unified.usage.cache_creation_tokens, 100);
        assert_eq!(unified.usage.total_tokens, 565);
        assert_eq!(received.len(), 5);
        assert_eq!(received[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(received[1].event_type, StreamEventType::Usage);
        assert_eq!(received[2].delta, "Hello ");
        assert_eq!(received[3].delta, "Anthropic");
        assert_eq!(received[4].event_type, StreamEventType::Usage);
    }

    #[test]
    fn anthropic_multi_turn_places_rolling_history_breakpoint_before_final_turn() {
        let req = UnifiedRequest {
            model: "claude-sonnet-4-20250514".into(),
            provider_metadata: HashMap::from([(
                "cache_control".into(),
                json!({ "type": "ephemeral" }),
            )]),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "Static system prompt.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "Turn 1 question".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: "Turn 1 answer".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "Turn 2 dynamic prompt".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let payload = build_anthropic_payload(&req, false);
        assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            payload["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            payload["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }

    #[test]
    fn anthropic_merges_parallel_tool_results_and_marks_first_user_turn_cache_breakpoint() {
        let req = UnifiedRequest {
            model: "claude-sonnet-4-20250514".into(),
            provider_metadata: HashMap::from([
                ("cache_control".into(), json!({ "type": "ephemeral" })),
                ("cache_first_user_turn".into(), json!(true)),
            ]),
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "System instruction".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "Large source transcript".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![
                        ToolCall {
                            id: "tc1".into(),
                            name: "tool_a".into(),
                            arguments: json!({}),
                        },
                        ToolCall {
                            id: "tc2".into(),
                            name: "tool_b".into(),
                            arguments: json!({}),
                        },
                    ],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Tool,
                    tool_results: vec![ToolResult {
                        tool_call_id: "tc1".into(),
                        name: "tool_a".into(),
                        output: json!("res1"),
                    }],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Tool,
                    tool_results: vec![ToolResult {
                        tool_call_id: "tc2".into(),
                        name: "tool_b".into(),
                        output: json!("res2"),
                    }],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    text: "[Memory Context]\nCoffee fact".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let payload = build_anthropic_payload(&req, false);
        let msgs = payload["messages"].as_array().unwrap();
        // [User(source), Assistant(2 tool_uses), User(tool_result1 + tool_result2 + memory_context)]
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[2]["role"], "user");
        let last_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks.len(), 3);
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[1]["type"], "tool_result");
        assert_eq!(last_blocks[2]["type"], "text");
    }
}
