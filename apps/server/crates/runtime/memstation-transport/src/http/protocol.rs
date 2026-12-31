use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use memstation_domain::{
    ContentBlock, ContentBlockType, MessageRole, Mode, Protocol, Provider, StreamEvent,
    StreamEventType, ToolCall, ToolDefinition, ToolResult, UnifiedMessage, UnifiedRequest,
    UnifiedResponse, UsageRecord,
};
use memstation_provider::openai::{chat_thinking_type, validate_reasoning_controls};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::http::auth::{ApiError, ProxyAuth, insert_header, map_gateway_error};
use crate::state::AppState;

/// Gateway header options extracted from `X-MemStation-*` headers.
#[derive(Debug, Clone)]
pub struct HeaderOptions {
    pub conversation_id: String,
    pub mode: Mode,
    pub provider: Option<Provider>,
    pub end_conversation: bool,
    pub inject_context: bool,
    pub inject_tools: bool,
    pub tool_write_enabled: bool,
    pub memory_persist: bool,
    pub source_retain: Option<bool>,
}

pub fn parse_header_options(headers: &HeaderMap) -> HeaderOptions {
    let get = |name: &str| -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let memory_persist = parse_bool_header(&get("x-memstation-memory-persist"), true);
    let conversation_id = {
        let sess = get("x-memstation-session");
        if !sess.is_empty() {
            sess
        } else {
            get("x-memstation-conversation-id")
        }
    };
    let provider_raw = get("x-memstation-provider");
    let provider = if provider_raw.is_empty() {
        None
    } else {
        Provider::parse(&provider_raw)
    };
    let mode = Mode::parse(&get("x-memstation-mode"));
    let end_conversation = parse_bool_header(&get("x-memstation-end-conversation"), false);
    let inject_context = parse_bool_header(&get("x-memstation-inject-context"), false);
    let inject_tools = parse_bool_header(&get("x-memstation-inject-tools"), false);
    let tool_write_enabled =
        memory_persist && parse_bool_header(&get("x-memstation-tool-write"), false);
    let source_retain = parse_opt_bool_header(&get("x-memstation-source-retain"));

    HeaderOptions {
        conversation_id,
        mode,
        provider,
        end_conversation,
        inject_context,
        inject_tools,
        tool_write_enabled,
        memory_persist,
        source_retain,
    }
}

fn parse_bool_header(raw: &str, fallback: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn parse_opt_bool_header(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(parse_bool_header(trimmed, false))
    }
}

fn gateway_response_headers(req: &UnifiedRequest) -> HeaderMap {
    let mut headers = HeaderMap::new();
    insert_header(
        &mut headers,
        "x-memstation-conversation-id",
        &req.conversation_id,
    );
    insert_header(&mut headers, "x-memstation-request-id", &req.request_id);
    insert_header(
        &mut headers,
        "x-memstation-memory-persist",
        if req.persist_memory_enabled() {
            "true"
        } else {
            "false"
        },
    );
    insert_header(
        &mut headers,
        "x-memstation-source-retain",
        if req.source_retain_enabled(false) {
            "true"
        } else {
            "false"
        },
    );
    headers
}

struct UnifiedRequestBuild {
    protocol: Protocol,
    model: String,
    stream: bool,
    headers: HeaderOptions,
    messages: Vec<UnifiedMessage>,
    tools: Vec<ToolDefinition>,
    max_output_tokens: i32,
    temperature: Option<f64>,
    json_output: bool,
    reasoning_effort: String,
}

fn build_unified_request(params: UnifiedRequestBuild) -> UnifiedRequest {
    let UnifiedRequestBuild {
        protocol,
        model,
        stream,
        headers,
        messages,
        tools,
        max_output_tokens,
        temperature,
        json_output,
        reasoning_effort,
    } = params;
    let generated_conversation_id = headers.conversation_id.trim().is_empty();
    let conversation_id = if generated_conversation_id {
        Uuid::new_v4().to_string()
    } else {
        headers.conversation_id.trim().to_string()
    };
    let mut request_metadata = HashMap::new();
    if generated_conversation_id {
        request_metadata.insert("_generated_conversation_id".into(), Value::Bool(true));
    }
    let provider = match headers.provider {
        Some(p) => {
            request_metadata.insert("_explicit_provider".into(), Value::Bool(true));
            p
        }
        None => Provider::OpenAICompatible,
    };

    UnifiedRequest {
        request_id: Uuid::new_v4().to_string(),
        user_id: String::new(),
        workspace_id: String::new(),
        agent_id: String::new(),
        conversation_id: conversation_id.clone(),
        session_id: conversation_id,
        expected_conversation_revision: None,
        protocol,
        provider,
        mode: headers.mode,
        model,
        stream,
        end_conversation: headers.end_conversation,
        inject_context: headers.inject_context,
        inject_tools: headers.inject_tools,
        tool_write_enabled: headers.tool_write_enabled,
        max_injection_tokens: 0,
        max_output_tokens,
        temperature,
        json_output,
        reasoning_effort,
        memory_persist: Some(headers.memory_persist),
        source_retain: headers.source_retain,
        messages,
        tools,
        provider_metadata: HashMap::new(),
        request_metadata,
        received_at: Utc::now(),
    }
}

/// `GET /v1/models`
pub async fn list_models_handler(
    State(state): State<Arc<AppState>>,
    _auth: ProxyAuth,
) -> Json<Value> {
    let items = state.models.list();
    Json(json!({ "data": items }))
}

// ---------------------------------------------------------------------------
// OpenAI Chat Completions (`/v1/chat/completions`)
// ---------------------------------------------------------------------------

// Effort names are model-defined. Keep the supplied name intact and
// distinguish an omitted control from an explicitly empty or null one.
fn deserialize_effort<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let effort = String::deserialize(input)?;
    if effort.is_empty() {
        return Err(D::Error::custom("reasoning effort cannot be empty"));
    }
    Ok(effort)
}

fn deserialize_thinking<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let value = Value::deserialize(input)?;
    let mode = chat_thinking_type(&value).ok_or_else(|| {
        D::Error::custom("thinking must contain only type set to enabled or disabled")
    })?;
    Ok(Some(mode.to_owned()))
}

fn reject_responses_control<'de, D: Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(D::Error::custom(
        "Chat Completions accepts reasoning_effort",
    ))
}

async fn resolve_openai_request(
    state: &AppState,
    access: &memstation_domain::AccessContext,
    request: UnifiedRequest,
) -> Result<UnifiedRequest, ApiError> {
    let resolved = state
        .services
        .gateway
        .resolve_request_defaults(Some(access), request)
        .await
        .map_err(map_gateway_error)?;
    // Report an incompatible upstream before the client receives SSE headers.
    validate_reasoning_controls(&resolved, &resolved.provider)?;
    Ok(resolved)
}

#[derive(Debug, Deserialize)]
pub struct OpenAIChatCompletionsRequest {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub messages: Vec<OpenAIChatMessage>,
    #[serde(default)]
    pub tools: Vec<OpenAIToolSpec>,
    #[serde(default)]
    pub max_tokens: Option<i32>,
    #[serde(default)]
    pub max_completion_tokens: Option<i32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub response_format: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_effort")]
    pub reasoning_effort: String,
    #[serde(default, deserialize_with = "deserialize_thinking")]
    pub thinking: Option<String>,
    #[serde(
        default,
        rename = "reasoning",
        deserialize_with = "reject_responses_control"
    )]
    pub unsupported_responses_control: (),
}

#[derive(Debug, Deserialize)]
pub struct OpenAIChatMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub tool_call_id: String,
    #[serde(default)]
    pub tool_calls: Vec<OpenAIChatToolCall>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAIChatToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub function: OpenAIChatFunctionCall,
}

#[derive(Debug, Default, Deserialize)]
pub struct OpenAIChatFunctionCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Debug, Deserialize)]
pub struct OpenAIToolSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: HashMap<String, Value>,
    #[serde(default)]
    pub function: Option<OpenAIToolFunction>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAIToolFunction {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: HashMap<String, Value>,
}

pub fn normalize_chat_completion(
    req: OpenAIChatCompletionsRequest,
    headers: HeaderOptions,
) -> UnifiedRequest {
    let mut messages = Vec::with_capacity(req.messages.len());
    let mut tool_names: HashMap<String, String> = HashMap::new();

    for msg in req.messages {
        let blocks = value_to_blocks(&msg.content);
        let text = text_from_blocks(&blocks);
        let mut unified = UnifiedMessage {
            role: MessageRole::parse(&msg.role),
            text,
            blocks,
            ..Default::default()
        };
        if !msg.tool_calls.is_empty() {
            let calls: Vec<ToolCall> = msg
                .tool_calls
                .into_iter()
                .map(|tc| {
                    let call = ToolCall {
                        id: tc.id,
                        name: tc.function.name,
                        arguments: parse_tool_arguments(tc.function.arguments),
                    };
                    if !call.id.is_empty() && !call.name.is_empty() {
                        tool_names.insert(call.id.clone(), call.name.clone());
                    }
                    call
                })
                .collect();
            unified.tool_calls = calls;
        }
        if msg.role.eq_ignore_ascii_case("tool") {
            unified.role = MessageRole::Tool;
            unified.tool_results = vec![ToolResult {
                tool_call_id: msg.tool_call_id.clone(),
                name: tool_names
                    .get(&msg.tool_call_id)
                    .cloned()
                    .unwrap_or_default(),
                output: msg.content,
            }];
        }
        messages.push(unified);
    }

    let max_output_tokens = req
        .max_completion_tokens
        .or(req.max_tokens)
        .unwrap_or(0)
        .max(0);
    let json_output = req
        .response_format
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t == "json_object" || t == "json_schema");

    let mut unified = build_unified_request(UnifiedRequestBuild {
        protocol: Protocol::OpenAIChat,
        model: req.model,
        stream: req.stream,
        headers,
        messages,
        tools: normalize_openai_tools(req.tools),
        max_output_tokens,
        temperature: req.temperature,
        json_output,
        reasoning_effort: req.reasoning_effort,
    });
    if let Some(mode) = req.thinking {
        unified
            .provider_metadata
            .insert("thinking".into(), json!({"type":mode}));
    }
    unified
}

pub fn format_chat_completion(resp: &UnifiedResponse) -> Value {
    let mut message = Map::new();
    message.insert(
        "role".into(),
        Value::String(resp.message.role.as_str().to_string()),
    );
    let finish_reason = if !resp.message.tool_calls.is_empty() {
        message.insert("content".into(), Value::Null);
        message.insert(
            "tool_calls".into(),
            Value::Array(format_openai_tool_calls(&resp.message.tool_calls)),
        );
        "tool_calls"
    } else {
        message.insert(
            "content".into(),
            Value::String(resp.message.effective_text()),
        );
        if !resp.finish_reason.is_empty() {
            resp.finish_reason.as_str()
        } else {
            "stop"
        }
    };

    json!({
        "id": resp.response_id,
        "object": "chat.completion",
        "created": resp.created_at.timestamp(),
        "model": resp.model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
        "usage": openai_chat_usage_json(&resp.provider, &resp.usage),
    })
}

fn openai_chat_usage_json(provider: &Provider, usage: &UsageRecord) -> Value {
    let prompt_tokens = if *provider == Provider::Anthropic {
        usage
            .input_tokens
            .saturating_add(usage.cached_input_tokens)
            .saturating_add(usage.cache_creation_tokens)
    } else {
        usage.input_tokens
    };
    let mut obj = Map::new();
    obj.insert("prompt_tokens".into(), json!(prompt_tokens));
    obj.insert("completion_tokens".into(), json!(usage.output_tokens));
    obj.insert("total_tokens".into(), json!(usage.total_tokens));
    if usage.cached_input_tokens > 0 {
        obj.insert(
            "prompt_tokens_details".into(),
            json!({ "cached_tokens": usage.cached_input_tokens }),
        );
    }
    Value::Object(obj)
}

fn openai_responses_usage_json(provider: &Provider, usage: &UsageRecord) -> Value {
    let input_tokens = if *provider == Provider::Anthropic {
        usage
            .input_tokens
            .saturating_add(usage.cached_input_tokens)
            .saturating_add(usage.cache_creation_tokens)
    } else {
        usage.input_tokens
    };
    let mut obj = Map::new();
    obj.insert("input_tokens".into(), json!(input_tokens));
    obj.insert("output_tokens".into(), json!(usage.output_tokens));
    obj.insert("total_tokens".into(), json!(usage.total_tokens));
    if usage.cached_input_tokens > 0 {
        obj.insert(
            "input_tokens_details".into(),
            json!({ "cached_tokens": usage.cached_input_tokens }),
        );
    }
    Value::Object(obj)
}

fn anthropic_usage_json(provider: &Provider, usage: &UsageRecord) -> Value {
    let input_tokens = if *provider == Provider::Anthropic {
        usage.input_tokens
    } else {
        usage
            .input_tokens
            .saturating_sub(usage.cached_input_tokens)
            .max(0)
    };
    let mut obj = Map::new();
    obj.insert("input_tokens".into(), json!(input_tokens));
    obj.insert("output_tokens".into(), json!(usage.output_tokens));
    if usage.cached_input_tokens > 0 {
        obj.insert(
            "cache_read_input_tokens".into(),
            json!(usage.cached_input_tokens),
        );
    }
    if usage.cache_creation_tokens > 0 {
        obj.insert(
            "cache_creation_input_tokens".into(),
            json!(usage.cache_creation_tokens),
        );
    }
    Value::Object(obj)
}

/// `POST /v1/chat/completions`
pub async fn chat_completions_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<OpenAIChatCompletionsRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let stream = req.stream;
    let unified = normalize_chat_completion(req, parse_header_options(&headers));
    let unified = resolve_openai_request(&state, &access, unified).await?;
    let resp_headers = gateway_response_headers(&unified);

    if stream {
        return Ok(stream_chat_completion(state, access, unified, resp_headers));
    }

    let (response, _) = state
        .services
        .gateway
        .proxy(Some(&access), unified)
        .await
        .map_err(map_gateway_error)?;

    let mut out = (StatusCode::OK, Json(format_chat_completion(&response))).into_response();
    out.headers_mut().extend(resp_headers);
    Ok(out)
}

fn stream_chat_completion(
    state: Arc<AppState>,
    access: memstation_domain::AccessContext,
    unified: UnifiedRequest,
    extra_headers: HeaderMap,
) -> Response {
    let (sse_tx, sse_rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let (ev_tx, mut ev_rx) = mpsc::channel::<StreamEvent>(64);
        let gw = Arc::clone(&state.services.gateway);
        let access_clone = access.clone();
        let req_clone = unified.clone();
        let proxy_handle =
            tokio::spawn(
                async move { gw.proxy_stream(Some(&access_clone), req_clone, ev_tx).await },
            );

        let mut response_id = unified.request_id.clone();
        let mut model = unified.model.clone();
        let mut created = Utc::now().timestamp();
        let mut role_sent = false;
        let mut content_sent = false;

        while let Some(ev) = ev_rx.recv().await {
            if !ev.response_id.is_empty() {
                response_id = ev.response_id.clone();
            }
            if !ev.model.is_empty() {
                model = ev.model.clone();
            }
            if ev.created_at.timestamp() > 0 {
                created = ev.created_at.timestamp();
            }
            match ev.event_type {
                StreamEventType::ResponseStart => {
                    if !role_sent {
                        role_sent = true;
                        let chunk = chat_chunk(
                            &response_id,
                            &model,
                            created,
                            json!({ "role": ev.role.as_str() }),
                            Value::Null,
                        );
                        if sse_tx.send(sse_data_frame(&chunk)).await.is_err() {
                            return;
                        }
                    }
                }
                StreamEventType::TextDelta => {
                    if !role_sent {
                        role_sent = true;
                        let chunk = chat_chunk(
                            &response_id,
                            &model,
                            created,
                            json!({ "role": "assistant" }),
                            Value::Null,
                        );
                        if sse_tx.send(sse_data_frame(&chunk)).await.is_err() {
                            return;
                        }
                    }
                    if !ev.delta.is_empty() {
                        content_sent = true;
                        let chunk = chat_chunk(
                            &response_id,
                            &model,
                            created,
                            json!({ "content": ev.delta }),
                            Value::Null,
                        );
                        if sse_tx.send(sse_data_frame(&chunk)).await.is_err() {
                            return;
                        }
                    }
                }
                StreamEventType::Usage => {}
            }
        }

        match proxy_handle.await {
            Ok(Ok((resp, _))) => {
                if !resp.response_id.is_empty() {
                    response_id = resp.response_id.clone();
                }
                if !resp.model.is_empty() {
                    model = resp.model.clone();
                }
                if !role_sent {
                    let chunk = chat_chunk(
                        &response_id,
                        &model,
                        created,
                        json!({ "role": "assistant" }),
                        Value::Null,
                    );
                    let _ = sse_tx.send(sse_data_frame(&chunk)).await;
                }
                let text = resp.message.effective_text();
                if !content_sent && !text.is_empty() {
                    let chunk = chat_chunk(
                        &response_id,
                        &model,
                        created,
                        json!({ "content": text }),
                        Value::Null,
                    );
                    let _ = sse_tx.send(sse_data_frame(&chunk)).await;
                }
                if !resp.message.tool_calls.is_empty() {
                    let chunk = chat_chunk(
                        &response_id,
                        &model,
                        created,
                        json!({ "tool_calls": format_openai_stream_tool_calls(&resp.message.tool_calls) }),
                        Value::Null,
                    );
                    let _ = sse_tx.send(sse_data_frame(&chunk)).await;
                }
                if resp.usage.total_tokens > 0
                    || resp.usage.input_tokens > 0
                    || resp.usage.cached_input_tokens > 0
                {
                    let usage_chunk = json!({
                        "id": response_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [],
                        "usage": openai_chat_usage_json(&resp.provider, &resp.usage),
                    });
                    let _ = sse_tx.send(sse_data_frame(&usage_chunk)).await;
                }
                let finish = if !resp.message.tool_calls.is_empty() {
                    "tool_calls"
                } else {
                    "stop"
                };
                let end_chunk = chat_chunk(
                    &response_id,
                    &model,
                    created,
                    json!({}),
                    Value::String(finish.into()),
                );
                let _ = sse_tx.send(sse_data_frame(&end_chunk)).await;
                let _ = sse_tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
            }
            Ok(Err(err)) => {
                let _ = sse_tx
                    .send(sse_data_frame(
                        &json!({ "error": { "message": err.to_string() } }),
                    ))
                    .await;
            }
            Err(join_err) => {
                let _ = sse_tx
                    .send(sse_data_frame(
                        &json!({ "error": { "message": join_err.to_string() } }),
                    ))
                    .await;
            }
        }
    });

    sse_response(sse_rx, extra_headers)
}

fn chat_chunk(
    response_id: &str,
    model: &str,
    created: i64,
    delta: Value,
    finish_reason: Value,
) -> Value {
    json!({
        "id": response_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    })
}

// ---------------------------------------------------------------------------
// OpenAI Responses API (`/v1/responses`)
// ---------------------------------------------------------------------------

fn deserialize_responses_effort<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let reasoning = Value::deserialize(input)?;
    reasoning
        .get("effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| D::Error::custom("reasoning.effort must be a nonempty string"))
}

fn reject_chat_control<'de, D: Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(D::Error::custom("Responses accepts reasoning.effort"))
}

#[derive(Debug, Deserialize)]
pub struct OpenAIResponsesRequest {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub input: Value,
    #[serde(default)]
    pub tools: Vec<OpenAIToolSpec>,
    #[serde(default)]
    pub max_output_tokens: Option<i32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(
        default,
        rename = "reasoning",
        deserialize_with = "deserialize_responses_effort"
    )]
    pub reasoning_effort: String,
    #[serde(default, rename = "thinking", deserialize_with = "reject_chat_control")]
    pub unsupported_thinking: (),
    #[serde(
        default,
        rename = "reasoning_effort",
        deserialize_with = "reject_chat_control"
    )]
    pub unsupported_chat_effort: (),
}

pub fn normalize_responses(req: OpenAIResponsesRequest, headers: HeaderOptions) -> UnifiedRequest {
    let mut messages = normalize_responses_input(&req.input);
    if messages.is_empty() {
        let blocks = value_to_blocks(&req.input);
        let text = text_from_blocks(&blocks);
        messages.push(UnifiedMessage {
            role: MessageRole::User,
            text,
            blocks,
            ..Default::default()
        });
    }
    build_unified_request(UnifiedRequestBuild {
        protocol: Protocol::OpenAIResponses,
        model: req.model,
        stream: req.stream,
        headers,
        messages,
        tools: normalize_openai_tools(req.tools),
        max_output_tokens: req.max_output_tokens.unwrap_or(0).max(0),
        temperature: req.temperature,
        json_output: false,
        reasoning_effort: req.reasoning_effort,
    })
}

fn normalize_responses_input(input: &Value) -> Vec<UnifiedMessage> {
    let Some(items) = input.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "function_call" => {
                let id = obj
                    .get("call_id")
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let arguments = obj
                    .get("arguments")
                    .cloned()
                    .map(parse_tool_arguments)
                    .unwrap_or(Value::Null);
                out.push(UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![ToolCall {
                        id,
                        name,
                        arguments,
                    }],
                    ..Default::default()
                });
            }
            "function_call_output" => {
                let call_id = obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let output = obj.get("output").cloned().unwrap_or(Value::Null);
                let text = value_text(&output);
                out.push(UnifiedMessage {
                    role: MessageRole::Tool,
                    text,
                    tool_results: vec![ToolResult {
                        tool_call_id: call_id,
                        name: String::new(),
                        output,
                    }],
                    ..Default::default()
                });
            }
            "message" | "" if obj.contains_key("role") => {
                let role = obj
                    .get("role")
                    .and_then(Value::as_str)
                    .map(MessageRole::parse)
                    .unwrap_or(MessageRole::User);
                let content = obj.get("content").cloned().unwrap_or(Value::Null);
                let blocks = value_to_blocks(&content);
                let text = text_from_blocks(&blocks);
                out.push(UnifiedMessage {
                    role,
                    text,
                    blocks,
                    ..Default::default()
                });
            }
            _ => {}
        }
    }
    out
}

pub fn format_responses(resp: &UnifiedResponse) -> Value {
    let mut output = Vec::new();
    for call in &resp.message.tool_calls {
        output.push(json!({
            "id": call.id,
            "type": "function_call",
            "call_id": call.id,
            "name": call.name,
            "arguments": marshal_tool_arguments(&call.arguments),
        }));
    }
    let text = resp.message.effective_text();
    if !text.is_empty() || output.is_empty() {
        let content = format_responses_message_content(&resp.message);
        output.push(json!({
            "id": format!("{}_msg", resp.response_id),
            "type": "message",
            "role": "assistant",
            "content": content,
        }));
    }

    json!({
        "id": resp.response_id,
        "object": "response",
        "created_at": resp.created_at.to_rfc3339(),
        "status": "completed",
        "model": resp.model,
        "output": output,
        "usage": openai_responses_usage_json(&resp.provider, &resp.usage),
    })
}

/// `POST /v1/responses`
pub async fn responses_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<OpenAIResponsesRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let stream = req.stream;
    let unified = normalize_responses(req, parse_header_options(&headers));
    let unified = resolve_openai_request(&state, &access, unified).await?;
    let resp_headers = gateway_response_headers(&unified);

    if stream {
        return Ok(stream_responses(state, access, unified, resp_headers));
    }

    let (response, _) = state
        .services
        .gateway
        .proxy(Some(&access), unified)
        .await
        .map_err(map_gateway_error)?;

    let mut out = (StatusCode::OK, Json(format_responses(&response))).into_response();
    out.headers_mut().extend(resp_headers);
    Ok(out)
}

fn stream_responses(
    state: Arc<AppState>,
    access: memstation_domain::AccessContext,
    unified: UnifiedRequest,
    extra_headers: HeaderMap,
) -> Response {
    let (sse_tx, sse_rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let (ev_tx, mut ev_rx) = mpsc::channel::<StreamEvent>(64);
        let gw = Arc::clone(&state.services.gateway);
        let access_clone = access.clone();
        let req_clone = unified.clone();
        let proxy_handle =
            tokio::spawn(
                async move { gw.proxy_stream(Some(&access_clone), req_clone, ev_tx).await },
            );

        let mut response_id = unified.request_id.clone();
        let mut model = unified.model.clone();
        let mut started = false;
        let mut content_sent = false;
        let mut usage = UsageRecord::default();

        while let Some(ev) = ev_rx.recv().await {
            if !ev.response_id.is_empty() {
                response_id = ev.response_id.clone();
            }
            if !ev.model.is_empty() {
                model = ev.model.clone();
            }
            match ev.event_type {
                StreamEventType::ResponseStart => {
                    if !started {
                        started = true;
                        let frame = json!({
                            "type": "response.created",
                            "response": {
                                "id": response_id,
                                "model": model,
                                "status": "in_progress",
                            },
                        });
                        if sse_tx.send(sse_data_frame(&frame)).await.is_err() {
                            return;
                        }
                    }
                }
                StreamEventType::TextDelta => {
                    if !started {
                        started = true;
                        let frame = json!({
                            "type": "response.created",
                            "response": {
                                "id": response_id,
                                "model": model,
                                "status": "in_progress",
                            },
                        });
                        if sse_tx.send(sse_data_frame(&frame)).await.is_err() {
                            return;
                        }
                    }
                    if !ev.delta.is_empty() {
                        content_sent = true;
                        let frame = json!({
                            "type": "response.output_text.delta",
                            "delta": ev.delta,
                        });
                        if sse_tx.send(sse_data_frame(&frame)).await.is_err() {
                            return;
                        }
                    }
                }
                StreamEventType::Usage => {
                    if let Some(u) = ev.usage {
                        usage = u;
                    }
                }
            }
        }

        match proxy_handle.await {
            Ok(Ok((resp, _))) => {
                if !resp.response_id.is_empty() {
                    response_id = resp.response_id.clone();
                }
                if !resp.model.is_empty() {
                    model = resp.model.clone();
                }
                if resp.usage.total_tokens > 0 {
                    usage = resp.usage.clone();
                }
                if !started {
                    let frame = json!({
                        "type": "response.created",
                        "response": {
                            "id": response_id,
                            "model": model,
                            "status": "in_progress",
                        },
                    });
                    let _ = sse_tx.send(sse_data_frame(&frame)).await;
                }
                let text = resp.message.effective_text();
                if !content_sent && !text.is_empty() {
                    let frame = json!({
                        "type": "response.output_text.delta",
                        "delta": text,
                    });
                    let _ = sse_tx.send(sse_data_frame(&frame)).await;
                }
                for (index, call) in resp.message.tool_calls.iter().enumerate() {
                    let frame = json!({
                        "type": "response.output_item.done",
                        "output_index": index,
                        "item": {
                            "id": call.id,
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": marshal_tool_arguments(&call.arguments),
                        },
                    });
                    let _ = sse_tx.send(sse_data_frame(&frame)).await;
                }
                let done = json!({
                    "type": "response.completed",
                    "response": {
                        "id": response_id,
                        "model": model,
                        "status": "completed",
                        "usage": openai_responses_usage_json(&resp.provider, &usage),
                    },
                });
                let _ = sse_tx.send(sse_data_frame(&done)).await;
            }
            Ok(Err(err)) => {
                let _ = sse_tx
                    .send(sse_data_frame(&json!({
                        "type": "response.error",
                        "error": { "message": err.to_string() },
                    })))
                    .await;
            }
            Err(join_err) => {
                let _ = sse_tx
                    .send(sse_data_frame(&json!({
                        "type": "response.error",
                        "error": { "message": join_err.to_string() },
                    })))
                    .await;
            }
        }
    });

    sse_response(sse_rx, extra_headers)
}

// ---------------------------------------------------------------------------
// Anthropic Messages API (`/v1/messages`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct AnthropicMessagesRequest {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub system: Option<Value>,
    #[serde(default)]
    pub messages: Vec<AnthropicMessage>,
    #[serde(default)]
    pub tools: Vec<AnthropicToolSpec>,
    #[serde(default)]
    pub max_tokens: Option<i32>,
    #[serde(default)]
    pub temperature: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Value,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicToolSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: HashMap<String, Value>,
}

pub fn normalize_anthropic(
    req: AnthropicMessagesRequest,
    headers: HeaderOptions,
) -> UnifiedRequest {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if let Some(sys) = req.system {
        let blocks = value_to_blocks(&sys);
        let text = text_from_blocks(&blocks);
        if !text.trim().is_empty() {
            messages.push(UnifiedMessage {
                role: MessageRole::System,
                text,
                blocks,
                ..Default::default()
            });
        }
    }

    for msg in req.messages {
        let (text, tool_calls, tool_results) = parse_anthropic_content(&msg.content);
        let blocks = value_to_blocks(&msg.content);
        let mut role = MessageRole::parse(&msg.role);
        if !tool_results.is_empty() && role == MessageRole::User {
            role = MessageRole::Tool;
        }
        messages.push(UnifiedMessage {
            role,
            text,
            blocks,
            tool_calls,
            tool_results,
            ..Default::default()
        });
    }

    let tools = req
        .tools
        .into_iter()
        .filter(|t| !t.name.trim().is_empty())
        .map(|t| ToolDefinition {
            name: t.name,
            description: t.description,
            input_schema: t.input_schema,
            read_only: false,
        })
        .collect();

    build_unified_request(UnifiedRequestBuild {
        protocol: Protocol::Anthropic,
        model: req.model,
        stream: req.stream,
        headers,
        messages,
        tools,
        max_output_tokens: req.max_tokens.unwrap_or(0).max(0),
        temperature: req.temperature,
        json_output: false,
        reasoning_effort: String::new(),
    })
}

fn parse_anthropic_content(raw: &Value) -> (String, Vec<ToolCall>, Vec<ToolResult>) {
    if let Some(s) = raw.as_str() {
        return (s.to_string(), Vec::new(), Vec::new());
    }
    let Some(items) = raw.as_array() else {
        let blocks = value_to_blocks(raw);
        return (text_from_blocks(&blocks), Vec::new(), Vec::new());
    };
    let mut parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        match obj.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => {
                if let Some(t) = obj.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    parts.push(t.to_string());
                }
            }
            "tool_use" => {
                tool_calls.push(ToolCall {
                    id: obj
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: obj
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    arguments: obj.get("input").cloned().unwrap_or(Value::Null),
                });
            }
            "tool_result" => {
                tool_results.push(ToolResult {
                    tool_call_id: obj
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: String::new(),
                    output: obj.get("content").cloned().unwrap_or(Value::Null),
                });
            }
            _ => {}
        }
    }
    (parts.join("\n"), tool_calls, tool_results)
}

pub fn format_anthropic(resp: &UnifiedResponse) -> Value {
    let mut content = format_anthropic_message_content(&resp.message);
    for call in &resp.message.tool_calls {
        content.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": call.arguments,
        }));
    }
    let stop_reason = if !resp.message.tool_calls.is_empty() {
        "tool_use"
    } else {
        "end_turn"
    };

    json!({
        "id": resp.response_id,
        "type": "message",
        "role": "assistant",
        "model": resp.model,
        "stop_reason": stop_reason,
        "content": content,
        "usage": anthropic_usage_json(&resp.provider, &resp.usage),
    })
}

/// `POST /v1/messages`
pub async fn anthropic_messages_handler(
    State(state): State<Arc<AppState>>,
    ProxyAuth(access): ProxyAuth,
    headers: HeaderMap,
    payload: Result<Json<AnthropicMessagesRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = payload.map_err(|e| ApiError::bad_request("invalid_request", e.to_string()))?;
    let stream = req.stream;
    let mut unified = normalize_anthropic(req, parse_header_options(&headers));
    if let Ok(resolved) = state
        .services
        .gateway
        .resolve_request_defaults(Some(&access), unified.clone())
        .await
    {
        unified = resolved;
    }
    let resp_headers = gateway_response_headers(&unified);

    if stream {
        return Ok(stream_anthropic(state, access, unified, resp_headers));
    }

    let (response, _) = state
        .services
        .gateway
        .proxy(Some(&access), unified)
        .await
        .map_err(map_gateway_error)?;

    let mut out = (StatusCode::OK, Json(format_anthropic(&response))).into_response();
    out.headers_mut().extend(resp_headers);
    Ok(out)
}

fn stream_anthropic(
    state: Arc<AppState>,
    access: memstation_domain::AccessContext,
    unified: UnifiedRequest,
    extra_headers: HeaderMap,
) -> Response {
    let (sse_tx, sse_rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let (ev_tx, mut ev_rx) = mpsc::channel::<StreamEvent>(64);
        let gw = Arc::clone(&state.services.gateway);
        let access_clone = access.clone();
        let req_clone = unified.clone();
        let proxy_handle =
            tokio::spawn(
                async move { gw.proxy_stream(Some(&access_clone), req_clone, ev_tx).await },
            );

        let mut response_id = unified.request_id.clone();
        let mut model = unified.model.clone();
        let mut message_started = false;
        let mut content_opened = false;
        let mut content_sent = false;
        let mut usage = UsageRecord::default();

        while let Some(ev) = ev_rx.recv().await {
            if !ev.response_id.is_empty() {
                response_id = ev.response_id.clone();
            }
            if !ev.model.is_empty() {
                model = ev.model.clone();
            }
            match ev.event_type {
                StreamEventType::ResponseStart => {
                    if !message_started {
                        message_started = true;
                        let frame = json!({
                            "type": "message_start",
                            "message": {
                                "id": response_id,
                                "model": model,
                                "role": "assistant",
                            },
                        });
                        if sse_tx
                            .send(sse_named_frame("message_start", &frame))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                StreamEventType::TextDelta => {
                    if !message_started {
                        message_started = true;
                        let frame = json!({
                            "type": "message_start",
                            "message": {
                                "id": response_id,
                                "model": model,
                                "role": "assistant",
                            },
                        });
                        if sse_tx
                            .send(sse_named_frame("message_start", &frame))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if !content_opened {
                        content_opened = true;
                        let frame = json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": { "type": "text", "text": "" },
                        });
                        if sse_tx
                            .send(sse_named_frame("content_block_start", &frame))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if !ev.delta.is_empty() {
                        content_sent = true;
                        let frame = json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": { "type": "text_delta", "text": ev.delta },
                        });
                        if sse_tx
                            .send(sse_named_frame("content_block_delta", &frame))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                StreamEventType::Usage => {
                    if let Some(u) = ev.usage {
                        usage = u;
                    }
                }
            }
        }

        match proxy_handle.await {
            Ok(Ok((resp, _))) => {
                if !resp.response_id.is_empty() {
                    response_id = resp.response_id.clone();
                }
                if !resp.model.is_empty() {
                    model = resp.model.clone();
                }
                if resp.usage.total_tokens > 0 {
                    usage = resp.usage.clone();
                }
                let text = resp.message.effective_text();
                let has_text = !text.is_empty();
                if !message_started {
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "message_start",
                            &json!({
                                "type": "message_start",
                                "message": {
                                    "id": response_id,
                                    "model": model,
                                    "role": "assistant",
                                    "usage": anthropic_usage_json(&resp.provider, &usage),
                                },
                            }),
                        ))
                        .await;
                }
                if (has_text || resp.message.tool_calls.is_empty()) && !content_opened {
                    content_opened = true;
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": 0,
                                "content_block": { "type": "text", "text": "" },
                            }),
                        ))
                        .await;
                }
                if !content_sent && has_text {
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": 0,
                                "delta": { "type": "text_delta", "text": text },
                            }),
                        ))
                        .await;
                }
                if content_opened {
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "content_block_stop",
                            &json!({ "type": "content_block_stop", "index": 0 }),
                        ))
                        .await;
                }
                for (index, call) in resp.message.tool_calls.iter().enumerate() {
                    let tool_index = if content_opened { index + 1 } else { index };
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": tool_index,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": call.id,
                                    "name": call.name,
                                    "input": call.arguments,
                                },
                            }),
                        ))
                        .await;
                    let _ = sse_tx
                        .send(sse_named_frame(
                            "content_block_stop",
                            &json!({ "type": "content_block_stop", "index": tool_index }),
                        ))
                        .await;
                }
                let stop_reason = if !resp.message.tool_calls.is_empty() {
                    "tool_use"
                } else {
                    "end_turn"
                };
                let _ = sse_tx
                    .send(sse_named_frame(
                        "message_delta",
                        &json!({
                            "type": "message_delta",
                            "usage": anthropic_usage_json(&resp.provider, &usage),
                            "delta": { "stop_reason": stop_reason },
                        }),
                    ))
                    .await;
                let _ = sse_tx
                    .send(sse_named_frame(
                        "message_stop",
                        &json!({ "type": "message_stop" }),
                    ))
                    .await;
            }
            Ok(Err(err)) => {
                let _ = sse_tx
                    .send(sse_named_frame(
                        "error",
                        &json!({ "type": "error", "message": err.to_string() }),
                    ))
                    .await;
            }
            Err(join_err) => {
                let _ = sse_tx
                    .send(sse_named_frame(
                        "error",
                        &json!({ "type": "error", "message": join_err.to_string() }),
                    ))
                    .await;
            }
        }
    });

    sse_response(sse_rx, extra_headers)
}

// ---------------------------------------------------------------------------
// Shared SSE & Content Block Helpers
// ---------------------------------------------------------------------------

fn sse_data_frame(payload: &Value) -> Bytes {
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
    Bytes::from(format!("data: {encoded}\n\n"))
}

fn sse_named_frame(event: &str, payload: &Value) -> Bytes {
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
    Bytes::from(format!("event: {event}\ndata: {encoded}\n\n"))
}

fn sse_response(rx: mpsc::Receiver<Bytes>, extra_headers: HeaderMap) -> Response {
    let stream = ReceiverStream::new(rx).map(Ok::<Bytes, Infallible>);
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    insert_header(headers, "x-accel-buffering", "no");
    headers.extend(extra_headers);
    resp
}

fn normalize_openai_tools(items: Vec<OpenAIToolSpec>) -> Vec<ToolDefinition> {
    items
        .into_iter()
        .filter_map(|item| {
            let (name, description, parameters) = if let Some(func) = item.function {
                (func.name, func.description, func.parameters)
            } else {
                (item.name, item.description, item.parameters)
            };
            if name.trim().is_empty() {
                return None;
            }
            Some(ToolDefinition {
                name,
                description,
                input_schema: parameters,
                read_only: false,
            })
        })
        .collect()
}

fn parse_tool_arguments(raw: Value) -> Value {
    if let Value::String(s) = &raw
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return parsed;
    }
    raw
}

fn marshal_tool_arguments(args: &Value) -> String {
    if args.is_null() {
        return "{}".into();
    }
    if let Value::String(s) = args {
        return s.clone();
    }
    serde_json::to_string(args).unwrap_or_else(|_| "{}".into())
}

fn format_openai_tool_calls(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": marshal_tool_arguments(&call.arguments),
                },
            })
        })
        .collect()
}

fn format_openai_stream_tool_calls(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            json!({
                "index": index,
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": marshal_tool_arguments(&call.arguments),
                },
            })
        })
        .collect()
}

fn value_to_blocks(val: &Value) -> Vec<ContentBlock> {
    match val {
        Value::Null => Vec::new(),
        Value::String(s) => vec![ContentBlock::text(s.clone())],
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => ContentBlock::text(s.clone()),
                Value::Object(map) => block_from_object(map),
                other => ContentBlock {
                    block_type: ContentBlockType::Json,
                    raw: other.to_string(),
                    ..Default::default()
                },
            })
            .collect(),
        Value::Object(map) => vec![block_from_object(map)],
        other => vec![ContentBlock {
            block_type: ContentBlockType::Json,
            raw: other.to_string(),
            ..Default::default()
        }],
    }
}

fn block_from_object(map: &Map<String, Value>) -> ContentBlock {
    let kind = map
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let get_str = |k: &str| -> String {
        map.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let get_i64 = |k: &str| -> i64 { map.get(k).and_then(Value::as_i64).unwrap_or(0) };

    match kind.as_str() {
        "" | "text" | "input_text" | "output_text" => ContentBlock {
            block_type: ContentBlockType::Text,
            text: {
                let t = get_str("text");
                if !t.is_empty() {
                    t
                } else {
                    get_str("output_text")
                }
            },
            ..Default::default()
        },
        "image" | "image_url" | "input_image" => {
            let source_url = match map.get("image_url") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(obj)) => obj
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                _ => get_str("source_url"),
            };
            ContentBlock {
                block_type: ContentBlockType::Image,
                mime_type: get_str("mime_type"),
                blob_id: get_str("blob_id"),
                source_url,
                provider_file_id: get_str("file_id"),
                filename: get_str("filename"),
                ..Default::default()
            }
        }
        "audio" | "input_audio" => {
            let audio = map.get("audio").and_then(Value::as_object);
            let source_url = audio
                .and_then(|a| a.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| get_str("source_url"));
            let mime_type = audio
                .and_then(|a| a.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| get_str("mime_type"));
            ContentBlock {
                block_type: ContentBlockType::Audio,
                mime_type,
                blob_id: get_str("blob_id"),
                source_url,
                provider_file_id: get_str("file_id"),
                start_ms: get_i64("start_ms"),
                end_ms: get_i64("end_ms"),
                duration_ms: get_i64("duration_ms"),
                ..Default::default()
            }
        }
        "video" | "input_video" => {
            let video = map.get("video").and_then(Value::as_object);
            let source_url = video
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| get_str("source_url"));
            let mime_type = video
                .and_then(|v| v.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| get_str("mime_type"));
            ContentBlock {
                block_type: ContentBlockType::Video,
                mime_type,
                blob_id: get_str("blob_id"),
                source_url,
                provider_file_id: get_str("file_id"),
                start_ms: get_i64("start_ms"),
                end_ms: get_i64("end_ms"),
                duration_ms: get_i64("duration_ms"),
                ..Default::default()
            }
        }
        "file" | "document" => ContentBlock {
            block_type: ContentBlockType::File,
            mime_type: get_str("mime_type"),
            blob_id: get_str("blob_id"),
            source_url: get_str("source_url"),
            provider_file_id: get_str("file_id"),
            filename: get_str("filename"),
            page_index: get_i64("page_index") as i32,
            start_ms: get_i64("start_ms"),
            end_ms: get_i64("end_ms"),
            ..Default::default()
        },
        "tool_use" => ContentBlock {
            block_type: ContentBlockType::ToolUse,
            raw: Value::Object(map.clone()).to_string(),
            ..Default::default()
        },
        "tool_result" => ContentBlock {
            block_type: ContentBlockType::ToolResult,
            raw: Value::Object(map.clone()).to_string(),
            ..Default::default()
        },
        _ => ContentBlock {
            block_type: ContentBlockType::Json,
            raw: Value::Object(map.clone()).to_string(),
            ..Default::default()
        },
    }
}

fn text_from_blocks(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .map(ContentBlock::text_proxy)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn format_responses_message_content(msg: &UnifiedMessage) -> Vec<Value> {
    if !msg.blocks.is_empty() {
        let mut out = Vec::with_capacity(msg.blocks.len());
        for block in &msg.blocks {
            if block.block_type == ContentBlockType::Text {
                out.push(json!({ "type": "output_text", "text": block.text_proxy() }));
            } else {
                let text = block.text_proxy();
                if !text.is_empty() {
                    out.push(json!({ "type": "output_text", "text": text }));
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    vec![json!({ "type": "output_text", "text": msg.effective_text() })]
}

fn format_anthropic_message_content(msg: &UnifiedMessage) -> Vec<Value> {
    let text = msg.effective_text();
    if text.is_empty() && !msg.tool_calls.is_empty() {
        return Vec::new();
    }
    vec![json!({ "type": "text", "text": text })]
}
