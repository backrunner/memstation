use std::collections::{HashMap, HashSet};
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

use crate::client::{
    HttpClient, SseEvent, emit_stream_event, percent_encode_component, read_sse_response,
};
use crate::{
    ConfigResolver, RuntimeConfig, first_non_empty, inline_data, join_system, split_system_messages,
};

/// Google Gemini REST API (`/models/{model}:generateContent` and `:streamGenerateContent?alt=sse`) adapter.
pub struct GeminiAdapter {
    http: HttpClient,
    resolver: Arc<dyn ConfigResolver>,
}

impl GeminiAdapter {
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
        let cfg = self.resolver.resolve(&Provider::Gemini).await?;
        if cfg.api_key.trim().is_empty() {
            return Err(DomainError::Unavailable(
                "gemini api key is not configured".into(),
            ));
        }
        Ok(cfg)
    }

    fn endpoint(&self, cfg: &RuntimeConfig, model: &str, stream: bool) -> String {
        let base = cfg.base_url.trim_end_matches('/');
        let encoded_model = percent_encode_component(model);
        let encoded_key = percent_encode_component(&cfg.api_key);
        if stream {
            format!("{base}/models/{encoded_model}:streamGenerateContent?alt=sse&key={encoded_key}")
        } else {
            format!("{base}/models/{encoded_model}:generateContent?key={encoded_key}")
        }
    }
}

#[async_trait]
impl crate::ProviderAdapter for GeminiAdapter {
    fn name(&self) -> Provider {
        Provider::Gemini
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        let cfg = self.resolve_config().await?;
        let payload = build_gemini_payload(req);
        let endpoint = self.endpoint(&cfg, &req.model, false);
        let (raw, _) = self
            .http
            .do_json_request(
                &Provider::Gemini,
                reqwest::Method::POST,
                &endpoint,
                &[],
                &payload,
            )
            .await?;
        parse_gemini_response(&raw, req)
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let cfg = self.resolve_config().await?;
        let payload = build_gemini_payload(req);
        let endpoint = self.endpoint(&cfg, &req.model, true);
        let (response, deadline) = self
            .http
            .do_stream_request_with_deadline(
                &Provider::Gemini,
                reqwest::Method::POST,
                &endpoint,
                &[],
                &payload,
            )
            .await?;

        let mut state = GeminiStreamState::new(req.protocol.clone(), &req.model);
        let tx_ref = &tx;
        read_sse_response(response, &Provider::Gemini, deadline, |sse| {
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
                "Gemini stream ended before completion".into(),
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

/// Build a Gemini `generateContent` / `streamGenerateContent` request JSON payload.
pub fn build_gemini_payload(req: &UnifiedRequest) -> Value {
    let (system_parts, chat_messages) = split_system_messages(&req.messages);
    let mut payload = Map::new();
    payload.insert(
        "contents".into(),
        Value::Array(build_gemini_contents(&chat_messages)),
    );

    let gen_cfg = build_generation_config(req);
    if !gen_cfg.is_empty() {
        payload.insert("generationConfig".into(), Value::Object(gen_cfg));
    }

    let system_text = join_system(&system_parts);
    if !system_text.is_empty() {
        payload.insert(
            "systemInstruction".into(),
            json!({
                "parts": [{ "text": system_text }],
            }),
        );
    }

    if !req.tools.is_empty() {
        payload.insert("tools".into(), Value::Array(build_gemini_tools(&req.tools)));
    }

    Value::Object(payload)
}

fn build_generation_config(req: &UnifiedRequest) -> Map<String, Value> {
    let mut cfg = Map::new();
    if req.max_output_tokens > 0 {
        cfg.insert("maxOutputTokens".into(), json!(req.max_output_tokens));
    }
    if req.json_output {
        cfg.insert(
            "responseMimeType".into(),
            Value::String("application/json".into()),
        );
    }
    if let Some(temp) = req.temperature {
        cfg.insert("temperature".into(), json!(temp));
    }
    cfg
}

/// Parse a Gemini `generateContent` JSON response into a [`UnifiedResponse`].
pub fn parse_gemini_response(
    raw: &[u8],
    req: &UnifiedRequest,
) -> Result<UnifiedResponse, DomainError> {
    let parsed: GeminiResponse = serde_json::from_slice(raw)
        .map_err(|err| DomainError::Unavailable(format!("decode gemini response: {err}")))?;

    if parsed.error.is_some() {
        return Err(DomainError::Unavailable("Gemini response failed".into()));
    }
    let (role, text, tool_calls, finish_reason) = parsed.extract_message();
    let model = first_non_empty(&[&parsed.model_version, &req.model]).to_string();
    let usage = parsed.usage_metadata.into_usage_record();
    let blocks = if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![ContentBlock::text(text.clone())]
    };
    let mut raw_meta = HashMap::new();
    raw_meta.insert("provider".into(), Value::String("gemini".into()));

    Ok(UnifiedResponse {
        response_id: Uuid::new_v4().to_string(),
        protocol: req.protocol.clone(),
        provider: Provider::Gemini,
        model,
        message: UnifiedMessage {
            role,
            text,
            blocks,
            tool_calls,
            ..Default::default()
        },
        usage,
        finish_reason,
        created_at: Utc::now(),
        raw: raw_meta,
    })
}

/// Stateful incremental SSE parser for Gemini `streamGenerateContent?alt=sse` responses.
pub struct GeminiStreamState {
    protocol: Protocol,
    response_id: String,
    model: String,
    role: MessageRole,
    created_at: DateTime<Utc>,
    accumulated_text: String,
    tool_calls: Vec<ToolCall>,
    usage: UsageRecord,
    finish_reason: String,
    started: bool,
}

impl GeminiStreamState {
    pub fn new(protocol: Protocol, model: impl Into<String>) -> Self {
        Self {
            protocol,
            response_id: Uuid::new_v4().to_string(),
            model: model.into(),
            role: MessageRole::Assistant,
            created_at: Utc::now(),
            accumulated_text: String::new(),
            tool_calls: Vec::new(),
            usage: UsageRecord::default(),
            finish_reason: String::new(),
            started: false,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<StreamEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(StreamEvent {
            event_type: StreamEventType::ResponseStart,
            response_id: self.response_id.clone(),
            provider: Provider::Gemini,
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

        let chunk: GeminiResponse = serde_json::from_str(data).map_err(|err| {
            DomainError::Unavailable(format!("decode gemini stream chunk: {err}"))
        })?;

        if chunk.error.is_some() {
            return Err(DomainError::Unavailable("Gemini stream failed".into()));
        }
        if !chunk.model_version.trim().is_empty() {
            self.model = chunk.model_version.clone();
        }

        let (chunk_role, current_text, chunk_tool_calls, chunk_finish) = chunk.extract_message();
        self.role = chunk_role;
        if !chunk_finish.is_empty() {
            self.finish_reason = chunk_finish;
        }
        merge_tool_calls(&mut self.tool_calls, chunk_tool_calls);

        let mut events = Vec::new();
        self.ensure_started(&mut events);

        let delta = diff_text(&self.accumulated_text, &current_text);
        if !delta.is_empty() {
            self.accumulated_text.push_str(&delta);
            events.push(StreamEvent {
                event_type: StreamEventType::TextDelta,
                response_id: self.response_id.clone(),
                provider: Provider::Gemini,
                model: self.model.clone(),
                role: self.role.clone(),
                delta,
                usage: None,
                created_at: self.created_at,
            });
        }

        let usage = chunk.usage_metadata.into_usage_record();
        if usage.total_tokens > 0
            || usage.input_tokens > 0
            || usage.output_tokens > 0
            || usage.cached_input_tokens > 0
        {
            self.usage = usage.clone();
            events.push(StreamEvent {
                event_type: StreamEventType::Usage,
                response_id: self.response_id.clone(),
                provider: Provider::Gemini,
                model: self.model.clone(),
                role: self.role.clone(),
                delta: String::new(),
                usage: Some(usage),
                created_at: self.created_at,
            });
        }

        Ok(events)
    }

    pub fn finalize(mut self) -> (Option<StreamEvent>, UnifiedResponse) {
        let mut start_events = Vec::new();
        if !self.started {
            self.ensure_started(&mut start_events);
        }
        let blocks = if self.accumulated_text.trim().is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::text(self.accumulated_text.clone())]
        };
        let mut raw_meta = HashMap::new();
        raw_meta.insert("provider".into(), Value::String("gemini".into()));

        let unified = UnifiedResponse {
            response_id: self.response_id,
            protocol: self.protocol,
            provider: Provider::Gemini,
            model: self.model,
            message: UnifiedMessage {
                role: self.role,
                text: self.accumulated_text,
                blocks,
                tool_calls: self.tool_calls,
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
struct GeminiResponse {
    error: Option<Value>,
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(rename = "usageMetadata", default)]
    usage_metadata: GeminiUsageMetadata,
    #[serde(rename = "modelVersion", default)]
    model_version: String,
}

#[derive(Debug, Default, Deserialize)]
struct GeminiCandidate {
    #[serde(default)]
    content: GeminiContent,
    #[serde(rename = "finishReason", default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct GeminiContent {
    #[serde(default)]
    role: String,
    #[serde(default)]
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Default, Deserialize)]
struct GeminiPart {
    #[serde(default)]
    text: String,
    #[serde(rename = "functionCall", default)]
    function_call: Option<GeminiFunctionCall>,
}

#[derive(Debug, Default, Deserialize)]
struct GeminiFunctionCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, Default, Deserialize)]
struct GeminiUsageMetadata {
    #[serde(rename = "promptTokenCount", default)]
    prompt_token_count: i32,
    #[serde(rename = "candidatesTokenCount", default)]
    candidates_token_count: i32,
    #[serde(rename = "thoughtsTokenCount", default)]
    thoughts_token_count: i32,
    #[serde(rename = "totalTokenCount", default)]
    total_token_count: i32,
    #[serde(rename = "cachedContentTokenCount", default)]
    cached_content_token_count: i32,
}

impl GeminiUsageMetadata {
    fn into_usage_record(self) -> UsageRecord {
        let output = self
            .candidates_token_count
            .saturating_add(self.thoughts_token_count);
        let total = if self.total_token_count > 0 {
            self.total_token_count
        } else {
            self.prompt_token_count.saturating_add(output)
        };
        UsageRecord {
            input_tokens: self.prompt_token_count,
            output_tokens: output,
            total_tokens: total,
            cached_input_tokens: self.cached_content_token_count,
            cache_creation_tokens: 0,
        }
    }
}

impl GeminiResponse {
    fn extract_message(&self) -> (MessageRole, String, Vec<ToolCall>, String) {
        let Some(candidate) = self.candidates.first() else {
            return (
                MessageRole::Assistant,
                String::new(),
                Vec::new(),
                String::new(),
            );
        };
        let role = response_role(&candidate.content.role);
        let finish_reason = candidate.finish_reason.clone().unwrap_or_default();
        let mut parts = Vec::with_capacity(candidate.content.parts.len());
        let mut tool_calls = Vec::new();

        for (i, part) in candidate.content.parts.iter().enumerate() {
            if !part.text.is_empty() {
                parts.push(part.text.as_str());
            }
            if let Some(call) = &part.function_call {
                let id = if call.id.trim().is_empty() {
                    format!("gemini-call-{}", i + 1)
                } else {
                    call.id.clone()
                };
                tool_calls.push(ToolCall {
                    id,
                    name: call.name.clone(),
                    arguments: call.args.clone(),
                });
            }
        }

        (role, parts.join("\n"), tool_calls, finish_reason)
    }
}

// --- Payload builders ---

fn build_gemini_contents(messages: &[UnifiedMessage]) -> Vec<Value> {
    if messages.is_empty() {
        return vec![continue_user_content()];
    }

    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == MessageRole::Tool && !message.tool_results.is_empty() {
            let parts: Vec<Value> = message
                .tool_results
                .iter()
                .map(|result| {
                    json!({
                        "functionResponse": {
                            "id": result.tool_call_id,
                            "name": result.name,
                            "response": { "output": result.output },
                        }
                    })
                })
                .collect();
            out.push(json!({
                "role": "user",
                "parts": parts,
            }));
            continue;
        }

        if message.role == MessageRole::Assistant && !message.tool_calls.is_empty() {
            let mut parts = gemini_content_parts(message);
            for call in &message.tool_calls {
                let args = if call.arguments.is_null() {
                    json!({})
                } else {
                    call.arguments.clone()
                };
                parts.push(json!({
                    "functionCall": {
                        "id": call.id,
                        "name": call.name,
                        "args": args,
                    }
                }));
            }
            out.push(json!({
                "role": "model",
                "parts": parts,
            }));
            continue;
        }

        let parts = gemini_content_parts(message);
        if parts.is_empty() {
            continue;
        }
        let role = if message.role == MessageRole::Assistant {
            "model"
        } else {
            "user"
        };
        out.push(json!({
            "role": role,
            "parts": parts,
        }));
    }

    if out.is_empty() {
        vec![continue_user_content()]
    } else {
        out
    }
}

fn continue_user_content() -> Value {
    json!({
        "role": "user",
        "parts": [{ "text": "Continue." }],
    })
}

fn gemini_content_parts(message: &UnifiedMessage) -> Vec<Value> {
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
                    out.push(json!({ "text": text }));
                }
            }
            ContentBlockType::Image
            | ContentBlockType::Audio
            | ContentBlockType::Video
            | ContentBlockType::File => {
                if let Some((mime_type, data)) = inline_data(&block.source_url) {
                    out.push(json!({
                        "inlineData": {
                            "mimeType": mime_type,
                            "data": data,
                        }
                    }));
                } else if !block.source_url.is_empty() {
                    out.push(json!({
                        "fileData": {
                            "mimeType": block.mime_type,
                            "fileUri": block.source_url,
                        }
                    }));
                } else {
                    let text = block.text_proxy();
                    if !text.is_empty() {
                        out.push(json!({ "text": text }));
                    }
                }
            }
            _ => {
                let text = block.text_proxy();
                if !text.is_empty() {
                    out.push(json!({ "text": text }));
                }
            }
        }
    }
    out
}

fn build_gemini_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    let declarations: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "parametersJsonSchema": tool.input_schema,
            })
        })
        .collect();
    vec![json!({
        "functionDeclarations": declarations,
    })]
}

fn merge_tool_calls(existing: &mut Vec<ToolCall>, next: Vec<ToolCall>) {
    if next.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    for call in existing.iter() {
        let key = first_non_empty(&[&call.id, &call.name]);
        if !key.trim().is_empty() {
            seen.insert(key.to_string());
        }
    }
    for call in next {
        let key = first_non_empty(&[&call.id, &call.name]).to_string();
        if key.trim().is_empty() || seen.insert(key) {
            existing.push(call);
        }
    }
}

fn diff_text(previous: &str, current: &str) -> String {
    if previous.is_empty() {
        return current.to_string();
    }
    if current == previous {
        return String::new();
    }
    if let Some(suffix) = current.strip_prefix(previous) {
        return suffix.to_string();
    }
    current.to_string()
}

fn response_role(value: &str) -> MessageRole {
    match value {
        "model" => MessageRole::Assistant,
        "user" => MessageRole::User,
        _ => MessageRole::Assistant,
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
    fn gemini_payload_builds_system_generation_config_multimodal_and_tools() {
        let img_b64 = BASE64_STANDARD.encode(b"\xff\xd8\xff");
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::Gemini,
            model: "gemini-2.5-flash".into(),
            temperature: Some(0.4),
            max_output_tokens: 4096,
            json_output: true,
            messages: vec![
                UnifiedMessage {
                    role: MessageRole::System,
                    text: "Return valid JSON.".into(),
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::User,
                    blocks: vec![
                        ContentBlock::text("What is in these files?"),
                        ContentBlock {
                            block_type: ContentBlockType::Image,
                            source_url: format!("data:image/jpeg;base64,{img_b64}"),
                            ..Default::default()
                        },
                        ContentBlock {
                            block_type: ContentBlockType::Audio,
                            source_url:
                                "https://generativelanguage.googleapis.com/v1beta/files/abc".into(),
                            mime_type: "audio/mpeg".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![ToolCall {
                        id: "gcall_1".into(),
                        name: "recall_memory".into(),
                        arguments: json!({"query": "hiking"}),
                    }],
                    ..Default::default()
                },
                UnifiedMessage {
                    role: MessageRole::Tool,
                    tool_results: vec![ToolResult {
                        tool_call_id: "gcall_1".into(),
                        name: "recall_memory".into(),
                        output: json!({"items": ["Yosemite"]}),
                    }],
                    ..Default::default()
                },
            ],
            tools: vec![
                ToolDefinition {
                    name: "recall_memory".into(),
                    description: "Search memory".into(),
                    input_schema: HashMap::from([("type".into(), json!("object"))]),
                    read_only: true,
                },
                ToolDefinition {
                    name: "get_key_memory".into(),
                    description: "Read key memory".into(),
                    input_schema: HashMap::from([("type".into(), json!("object"))]),
                    read_only: true,
                },
            ],
            ..Default::default()
        };

        let payload = build_gemini_payload(&req);
        assert_eq!(
            payload["systemInstruction"]["parts"][0]["text"],
            "Return valid JSON."
        );
        assert_eq!(payload["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            payload["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(payload["generationConfig"]["temperature"], 0.4);

        let decls = payload["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(decls.len(), 2);
        assert_eq!(decls[0]["name"], "recall_memory");
        assert_eq!(decls[1]["name"], "get_key_memory");

        let user_parts = payload["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(user_parts[0]["text"], "What is in these files?");
        assert_eq!(user_parts[1]["inlineData"]["mimeType"], "image/jpeg");
        assert_eq!(user_parts[2]["fileData"]["mimeType"], "audio/mpeg");

        assert_eq!(payload["contents"][1]["role"], "model");
        assert_eq!(
            payload["contents"][1]["parts"][0]["functionCall"]["name"],
            "recall_memory"
        );
        assert_eq!(payload["contents"][2]["role"], "user");
        assert_eq!(
            payload["contents"][2]["parts"][0]["functionResponse"]["id"],
            "gcall_1"
        );
    }

    #[test]
    fn gemini_response_parses_cached_tokens_function_call_and_finish_reason() {
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::Gemini,
            model: "gemini-2.5-flash".into(),
            ..Default::default()
        };
        let raw = br#"{
            "modelVersion": "gemini-2.5-flash-001",
            "candidates": [{
                "finishReason": "STOP",
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "Looking that up."},
                        {"functionCall": {"name": "recall_memory", "args": {"query": "dogs"}}}
                    ]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 1200,
                "candidatesTokenCount": 35,
                "totalTokenCount": 1235,
                "cachedContentTokenCount": 900
            }
        }"#;

        let resp = parse_gemini_response(raw, &req).unwrap();
        assert_eq!(resp.model, "gemini-2.5-flash-001");
        assert_eq!(resp.finish_reason, "STOP");
        assert_eq!(resp.message.role, MessageRole::Assistant);
        assert_eq!(resp.message.text, "Looking that up.");
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].id, "gemini-call-2");
        assert_eq!(resp.message.tool_calls[0].name, "recall_memory");
        assert_eq!(
            resp.message.tool_calls[0].arguments,
            json!({"query": "dogs"})
        );
        assert_eq!(resp.usage.input_tokens, 1200);
        assert_eq!(resp.usage.output_tokens, 35);
        assert_eq!(resp.usage.total_tokens, 1235);
        assert_eq!(resp.usage.cached_input_tokens, 900);
    }

    #[test]
    fn gemini_stream_state_handles_incremental_deltas_and_cached_usage() {
        let mut state = GeminiStreamState::new(Protocol::OpenAIChat, "gemini-2.5-flash");
        let chunks = [
            r#"{"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"Hello "}]}}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Gemini!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":300,"candidatesTokenCount":10,"totalTokenCount":310,"cachedContentTokenCount":200}}"#,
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
        let (_, unified) = state.finalize();

        assert_eq!(unified.message.text, "Hello Gemini!");
        assert_eq!(unified.finish_reason, "STOP");
        assert_eq!(unified.usage.cached_input_tokens, 200);
        assert_eq!(unified.usage.total_tokens, 310);

        assert_eq!(emitted[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(emitted[1].delta, "Hello ");
        assert_eq!(emitted[2].delta, "Gemini!");
        assert_eq!(emitted[3].event_type, StreamEventType::Usage);
        assert_eq!(emitted[3].usage.as_ref().unwrap().cached_input_tokens, 200);
    }

    #[tokio::test]
    async fn gemini_adapter_streams_over_sse_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                raw_req.starts_with(
                    "POST /v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse&key=gkey-123 "
                ),
                "unexpected request line: {raw_req}"
            );

            let sse = concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Part 1 \"}]}}]}\n\n",
                "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Part 2\"}]}}],\"usageMetadata\":{\"promptTokenCount\":50,\"candidatesTokenCount\":8,\"totalTokenCount\":58,\"cachedContentTokenCount\":32}}\n\n"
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
            Provider::Gemini,
            RuntimeConfig::new(format!("http://{addr}/v1beta"), "gkey-123"),
        ));
        let adapter = GeminiAdapter::new(resolver, Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(16);

        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::Gemini,
            model: "gemini-2.5-flash".into(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Test stream".into(),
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

        assert_eq!(unified.message.text, "Part 1 Part 2");
        assert_eq!(unified.finish_reason, "STOP");
        assert_eq!(unified.usage.cached_input_tokens, 32);
        assert_eq!(received.len(), 4);
        assert_eq!(received[0].event_type, StreamEventType::ResponseStart);
        assert_eq!(received[1].delta, "Part 1 ");
        assert_eq!(received[2].delta, "Part 2");
        assert_eq!(received[3].event_type, StreamEventType::Usage);
    }

    #[test]
    fn gemini_stream_state_handles_cumulative_chunks_and_deduplicates_tool_calls() {
        let mut state = GeminiStreamState::new(Protocol::OpenAIChat, "gemini-2.5-flash");
        let chunks = [
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello "},{"functionCall":{"id":"fc-1","name":"lookup","args":{"k":"v"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello world"},{"functionCall":{"id":"fc-1","name":"lookup","args":{"k":"v"}}}]},"finishReason":"STOP"}]}"#,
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
        let (_, unified) = state.finalize();
        assert_eq!(unified.message.text, "Hello world");
        assert_eq!(unified.message.tool_calls.len(), 1);
        assert_eq!(emitted[1].delta, "Hello ");
        assert_eq!(emitted[2].delta, "world");
    }

    #[tokio::test]
    async fn gemini_adapter_completes_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                raw_req.starts_with(
                    "POST /v1beta/models/gemini-2.5-flash:generateContent?key=gkey-live "
                ),
                "unexpected request line: {raw_req}"
            );

            let body = r#"{"modelVersion":"gemini-2.5-flash","candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"text":"{\"ok\":true}"}]}}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":10,"totalTokenCount":110,"cachedContentTokenCount":80}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let resolver = Arc::new(StaticConfigResolver::single(
            Provider::Gemini,
            RuntimeConfig::new(format!("http://{addr}/v1beta"), "gkey-live"),
        ));
        let adapter = GeminiAdapter::new(resolver, Duration::from_secs(5));
        let req = UnifiedRequest {
            protocol: Protocol::OpenAIChat,
            provider: Provider::Gemini,
            model: "gemini-2.5-flash".into(),
            json_output: true,
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: "Return json".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let unified = adapter.complete(&req).await.unwrap();
        server.await.unwrap();
        assert_eq!(unified.message.text, "{\"ok\":true}");
        assert_eq!(unified.usage.cached_input_tokens, 80);
        assert_eq!(unified.finish_reason, "STOP");
    }

    #[test]
    fn gemini_usage_folds_thoughts_tokens_into_output_tokens() {
        let meta = GeminiUsageMetadata {
            prompt_token_count: 100,
            candidates_token_count: 40,
            thoughts_token_count: 60,
            total_token_count: 200,
            cached_content_token_count: 50,
        };
        let rec = meta.into_usage_record();
        assert_eq!(rec.input_tokens, 100);
        assert_eq!(rec.output_tokens, 100);
        assert_eq!(rec.total_tokens, 200);
        assert_eq!(rec.cached_input_tokens, 50);
    }
}
