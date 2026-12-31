//! Unified AI proxy gateway (`GatewayService`) and bounded multi-round memory tool
//! execution runtime (`ToolRuntime`) supporting `recall_memory`, `get_key_memory`,
//! and whitelist-audited `write_key_memory`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::memory::visibility::SourceAccess;
use chrono::{DateTime, Utc};
use memstation_domain::{
    AccessContext, AuditEvent, CAPABILITY_FILES_READ, CAPABILITY_GATEWAY, CAPABILITY_MEMORY_EDIT,
    CAPABILITY_MEMORY_READ, ContentBlock, ContentBlockType, DomainError, DomainResult,
    InjectionResult, KeyMemory, MemoryType, MessageRole, Mode, Protocol, Provider, SearchInput,
    StreamEvent, StreamEventType, TimeTier, ToolCall, ToolResult, UnifiedMessage, UnifiedRequest,
    UnifiedResponse, UsageRecord, parse_model_reference,
};
use memstation_provider::ProviderRegistry;
use memstation_store::KeyMemoryQuery;
use parking_lot::RwLock;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::audit::AuditService;
use crate::conversation::ConversationService;
use crate::memory::{MemoryEngine, MemoryService};
use crate::settings::SettingsService;

pub const DEFAULT_TOOL_ROUNDS: usize = 3;

/// Executes MemStation built-in memory tools (`recall_memory`, `get_key_memory`,
/// and whitelist-protected `write_key_memory`) with capability enforcement and audit logging.
pub struct ToolRuntime {
    memory: Arc<MemoryService>,
    audit: Option<Arc<AuditService>>,
    allowed_write_keys: HashSet<String>,
    max_rounds: usize,
}

impl ToolRuntime {
    pub fn new(
        memory: Arc<MemoryService>,
        audit: Option<Arc<AuditService>>,
        allowed_write_keys: impl IntoIterator<Item = String>,
        max_rounds: usize,
    ) -> Self {
        let keys = allowed_write_keys
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        Self {
            memory,
            audit,
            allowed_write_keys: keys,
            max_rounds: if max_rounds == 0 {
                DEFAULT_TOOL_ROUNDS
            } else {
                max_rounds
            },
        }
    }

    pub fn max_rounds(&self) -> usize {
        self.max_rounds
    }

    pub fn can_handle_tool(&self, name: &str) -> bool {
        matches!(
            name.trim(),
            "recall_memory" | "get_key_memory" | "write_key_memory"
        )
    }

    pub fn should_manage_request(&self, req: &UnifiedRequest) -> bool {
        !req.tools.is_empty() && req.tools.iter().all(|t| self.can_handle_tool(&t.name))
    }

    pub fn can_handle(&self, calls: &[ToolCall]) -> bool {
        !calls.is_empty() && calls.iter().all(|c| self.can_handle_tool(&c.name))
    }

    /// Executes every tool call in `assistant_msg.tool_calls` and returns corresponding `Role::Tool` messages.
    pub async fn execute(
        &self,
        access: Option<&AccessContext>,
        req: &UnifiedRequest,
        assistant_msg: &UnifiedMessage,
    ) -> DomainResult<Vec<UnifiedMessage>> {
        if assistant_msg.tool_calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::with_capacity(assistant_msg.tool_calls.len());
        for call in &assistant_msg.tool_calls {
            let output = match self.execute_call(access, req, call).await {
                Ok(val) => val,
                Err(err) => json!({
                    "ok": false,
                    "error": err.to_string(),
                }),
            };
            let text = serde_json::to_string(&output)
                .unwrap_or_else(|_| r#"{"ok":false,"error":"tool serialization failed"}"#.into());
            let mut metadata = HashMap::new();
            metadata.insert("tool_name".into(), Value::String(call.name.clone()));
            results.push(UnifiedMessage {
                role: MessageRole::Tool,
                text: text.clone(),
                blocks: vec![ContentBlock {
                    block_type: ContentBlockType::Json,
                    raw: text,
                    ..Default::default()
                }],
                tool_results: vec![ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output,
                }],
                metadata,
                ..Default::default()
            });
        }
        Ok(results)
    }

    async fn execute_call(
        &self,
        access: Option<&AccessContext>,
        req: &UnifiedRequest,
        call: &ToolCall,
    ) -> DomainResult<Value> {
        let required_cap = if call.name == "write_key_memory" {
            CAPABILITY_MEMORY_EDIT
        } else {
            CAPABILITY_MEMORY_READ
        };
        if let Some(ctx) = access
            && !ctx.allows(required_cap)
        {
            return Err(DomainError::AccessDenied);
        }

        let args = call.arguments.as_object();
        match call.name.as_str() {
            "recall_memory" => self.recall_memory(access, req, args).await,
            "get_key_memory" => self.get_key_memory(req, args).await,
            "write_key_memory" => self.write_key_memory(req, args).await,
            other => Err(DomainError::Validation(format!(
                "unsupported tool: {other}"
            ))),
        }
    }

    async fn recall_memory(
        &self,
        access: Option<&AccessContext>,
        req: &UnifiedRequest,
        args: Option<&serde_json::Map<String, Value>>,
    ) -> DomainResult<Value> {
        let mut query = arg_str(args, "query");
        if query.is_empty() {
            query = last_user_text(&req.messages);
        }
        if query.is_empty() {
            return Err(DomainError::Validation("query is required".into()));
        }

        let as_of = parse_optional_rfc3339(args, "as_of")?;
        let known_at = parse_optional_rfc3339(args, "known_at")?;
        let date_from = parse_optional_rfc3339(args, "date_from")?;
        let date_to = parse_optional_rfc3339(args, "date_to")?;
        let top_n = arg_usize(args, "top_n", 5).clamp(1, 10);
        let memory_types = arg_memory_types(args, "types");
        let time_tiers = arg_time_tiers(args, "time_tiers");
        let categories = arg_string_list(args, "categories");
        let topics = arg_string_list(args, "topics");

        let input = SearchInput {
            workspace_id: req.workspace_id.clone(),
            user_id: req.user_id.clone(),
            query,
            top_n,
            include_conversation: false,
            include_segments: access
                .is_none_or(|ctx| ctx.allows(memstation_domain::CAPABILITY_SOURCES_READ)),
            memory_types,
            time_tiers,
            date_from,
            date_to,
            min_score: 0.0,
            as_of,
            known_at,
            relation_mode: arg_str(args, "relation_mode"),
            entity_scope: arg_str(args, "entity_scope"),
            categories,
            topics,
            ..Default::default()
        };
        let result = match access {
            Some(ctx) => self.memory.search_authorized(ctx, input).await?,
            None => self.memory.search(input).await?,
        };

        let items: Vec<Value> = result
            .memories
            .into_iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "node_id": m.node_id,
                    "type": m.memory_type.as_str(),
                    "content": m.content,
                    "score": m.score,
                    "effective_score": m.effective_score,
                    "activity_at": m.activity_at,
                    "time_tier": m.time_tier.as_str(),
                    "updated_at": m.updated_at,
                })
            })
            .collect();

        Ok(json!({
            "ok": true,
            "items": items,
            "total": items.len(),
        }))
    }

    async fn get_key_memory(
        &self,
        req: &UnifiedRequest,
        args: Option<&serde_json::Map<String, Value>>,
    ) -> DomainResult<Value> {
        let key = arg_str(args, "key");
        if !key.is_empty() {
            let found = self
                .memory
                .get_key_memory(&req.user_id, &req.workspace_id, &key)
                .await?;
            return Ok(match found {
                Some(km) => json!({
                    "ok": true,
                    "items": [key_memory_json(&km)],
                    "total": 1,
                }),
                None => json!({
                    "ok": true,
                    "items": [],
                    "total": 0,
                }),
            });
        }

        let limit = arg_usize(args, "limit", 10).clamp(1, 20);
        let query = arg_str(args, "query");
        let list = if !query.is_empty() {
            self.memory
                .search_key_memories(KeyMemoryQuery {
                    user_id: req.user_id.clone(),
                    workspace_id: req.workspace_id.clone(),
                    query,
                    limit,
                    ..Default::default()
                })
                .await?
        } else {
            self.memory
                .list_key_memories(&req.user_id, &req.workspace_id, limit)
                .await?
        };

        let items: Vec<Value> = list.iter().map(key_memory_json).collect();
        Ok(json!({
            "ok": true,
            "items": items,
            "total": items.len(),
        }))
    }

    async fn write_key_memory(
        &self,
        req: &UnifiedRequest,
        args: Option<&serde_json::Map<String, Value>>,
    ) -> DomainResult<Value> {
        if !req.persist_memory_enabled() {
            return Err(DomainError::Validation(
                "memory persistence is disabled for this request".into(),
            ));
        }
        if !req.tool_write_enabled {
            return Err(DomainError::AccessDenied);
        }
        let key = arg_str(args, "key");
        let value = arg_str(args, "value");
        let category = arg_str(args, "category");
        if key.is_empty() || value.is_empty() {
            return Err(DomainError::Validation("key and value are required".into()));
        }
        if !self.allowed_write_keys.contains(&key) {
            return Err(DomainError::Validation(format!(
                "key {key:?} is not in the write whitelist"
            )));
        }

        let saved = self
            .memory
            .upsert_key_memory(KeyMemory {
                user_id: req.user_id.clone(),
                workspace_id: req.workspace_id.clone(),
                key: key.clone(),
                value: value.clone(),
                category: category.clone(),
                source: "tool".into(),
                ..Default::default()
            })
            .await?;

        if let Some(audit) = &self.audit {
            let mut payload = HashMap::new();
            payload.insert("key".into(), Value::String(key));
            payload.insert("user_id".into(), Value::String(req.user_id.clone()));
            payload.insert("category".into(), Value::String(category));
            let _ = audit
                .record(AuditEvent {
                    id: Uuid::new_v4().to_string(),
                    actor_type: "tool".into(),
                    actor_id: "write_key_memory".into(),
                    action: "tool_write_key_memory".into(),
                    target_type: "key_memory".into(),
                    target_id: saved.id.clone(),
                    payload,
                    created_at: Utc::now(),
                })
                .await;
        }

        Ok(json!({
            "ok": true,
            "item": {
                "id": saved.id,
                "key": saved.key,
                "value": saved.value,
                "category": saved.category,
                "source": saved.source,
            }
        }))
    }
}

/// Unified AI proxy gateway orchestrating capability checks, request defaults, memory injection,
/// upstream provider execution, bounded tool rounds, conversation persistence, and finalization.
pub struct GatewayService {
    providers: Arc<ProviderRegistry>,
    memory_engine: Arc<MemoryEngine>,
    conversations: Arc<ConversationService>,
    settings: Option<Arc<SettingsService>>,
    tool_runtime: Option<Arc<ToolRuntime>>,
    default_provider: RwLock<Provider>,
    max_context_tokens: RwLock<i32>,
}

impl GatewayService {
    pub fn new(
        providers: Arc<ProviderRegistry>,
        memory_engine: Arc<MemoryEngine>,
        conversations: Arc<ConversationService>,
        settings: Option<Arc<SettingsService>>,
        default_provider: Provider,
    ) -> Self {
        Self {
            providers,
            memory_engine,
            conversations,
            settings,
            tool_runtime: None,
            default_provider: RwLock::new(default_provider),
            max_context_tokens: RwLock::new(0),
        }
    }

    pub fn with_tool_runtime(mut self, runtime: Arc<ToolRuntime>) -> Self {
        self.tool_runtime = Some(runtime);
        self
    }

    pub fn with_max_context_tokens(self, max_context_tokens: i32) -> Self {
        *self.max_context_tokens.write() = max_context_tokens.max(0);
        self
    }

    pub fn set_default_provider(&self, provider: Provider) {
        *self.default_provider.write() = provider.clone();
        self.providers.set_default_provider(provider);
    }

    pub fn set_max_context_tokens(&self, tokens: i32) {
        if tokens > 0 {
            *self.max_context_tokens.write() = tokens;
        }
    }

    /// Resolves effective identity fields, upstream provider/model defaults, and injection limits.
    pub async fn resolve_request_defaults(
        &self,
        access: Option<&AccessContext>,
        mut req: UnifiedRequest,
    ) -> DomainResult<UnifiedRequest> {
        if let Some(ctx) = access {
            req.user_id = ctx.user_id.clone();
            req.workspace_id = ctx.effective_workspace();
            req.agent_id = ctx.agent_id.clone();
        }
        if req.request_id.trim().is_empty() {
            req.request_id = Uuid::new_v4().to_string();
        }
        if req.received_at.timestamp() == 0 {
            req.received_at = Utc::now();
        }

        let user_snap = if let Some(settings) = &self.settings
            && !req.user_id.trim().is_empty()
        {
            Some(settings.get_for_user(&req.user_id).await?)
        } else {
            None
        };

        let (req_prov, req_model) = split_optional_provider(&req.model);
        let (set_prov, set_model) = user_snap
            .as_ref()
            .map(|s| split_optional_provider(&s.chat_model))
            .unwrap_or((None, String::new()));

        let default_prov = self.default_provider.read().clone();
        let explicit_provider = req.request_metadata.contains_key("_explicit_provider");

        if !explicit_provider {
            if let Some(p) = req_prov {
                req.provider = p;
                // HTTP preflight consumes the explicit prefix. Keep that choice
                // through the final resolution, just like an explicit header.
                req.request_metadata
                    .insert("_explicit_provider".into(), Value::Bool(true));
            } else if let Some(p) = set_prov.clone() {
                req.provider = p;
            } else if req.provider == Provider::OpenAICompatible {
                req.provider = protocol_default_provider(&req.protocol, &default_prov);
            }
        }

        if !req_model.is_empty() {
            req.model = req_model;
        } else if !set_model.is_empty() && set_prov.as_ref().is_none_or(|sp| *sp == req.provider) {
            req.model = set_model;
        }

        if !req.persist_memory_enabled() {
            req.tool_write_enabled = false;
        } else if !req.tool_write_enabled
            && let Some(ref snap) = user_snap
        {
            req.tool_write_enabled = snap.tool_write_enabled;
        }

        if req.max_injection_tokens <= 0 {
            req.max_injection_tokens = user_snap
                .as_ref()
                .map(|s| s.max_injection_tokens)
                .filter(|&v| v > 0)
                .unwrap_or(2048);
        }
        let max_ctx = *self.max_context_tokens.read();
        if max_ctx > 0 && req.max_injection_tokens > max_ctx {
            req.max_injection_tokens = max_ctx;
        }
        if req.source_retain.is_none()
            && let Some(ref snap) = user_snap
        {
            req.source_retain = Some(snap.retain_source_materials);
        }

        Ok(req)
    }

    async fn prepare_request(
        &self,
        access: Option<&AccessContext>,
        req: UnifiedRequest,
    ) -> DomainResult<(UnifiedRequest, InjectionResult)> {
        let mut req = self.resolve_request_defaults(access, req).await?;

        if let Some(ctx) = access {
            if !ctx.allows(CAPABILITY_GATEWAY) {
                return Err(DomainError::AccessDenied);
            }
            for msg in &req.messages {
                for block in &msg.blocks {
                    if !block.blob_id.is_empty() && !ctx.allows(CAPABILITY_FILES_READ) {
                        return Err(DomainError::AccessDenied);
                    }
                }
            }
            if req.mode == Mode::Inject && !ctx.allows(CAPABILITY_MEMORY_READ) {
                return Err(DomainError::AccessDenied);
            }
        }

        memstation_provider::openai::validate_reasoning_controls(&req, &req.provider)?;
        let injection = if req.mode == Mode::Inject {
            let visibility = match access {
                Some(ctx) => SourceAccess::for_search(ctx, &req.user_id, &req.workspace_id)?,
                None => SourceAccess::Granted,
            };
            let (injected_req, inj) = self.memory_engine.inject_scoped(req, visibility).await?;
            req = injected_req;
            inj
        } else {
            InjectionResult::default()
        };

        apply_gateway_prompt_cache_hints(&mut req);

        Ok((req, injection))
    }

    /// Executes a non-streaming proxy request with memory injection, bounded multi-round
    /// memory tool calls, conversation persistence, and finalization checks.
    pub async fn proxy(
        &self,
        access: Option<&AccessContext>,
        req: UnifiedRequest,
    ) -> DomainResult<(UnifiedResponse, InjectionResult)> {
        let (req, injection) = self.prepare_request(access, req).await?;
        let (updated_req, response) = self.complete_with_tools(access, req).await?;
        self.finish_request(updated_req, response, injection).await
    }

    /// Executes a streaming proxy request. When managed built-in memory tools are enabled,
    /// intermediate tool rounds execute via `complete` before emitting the final response
    /// events over `tx`.
    pub async fn proxy_stream(
        &self,
        access: Option<&AccessContext>,
        mut req: UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> DomainResult<(UnifiedResponse, InjectionResult)> {
        req.stream = true;
        let (req, injection) = self.prepare_request(access, req).await?;

        let managed_tools = self
            .tool_runtime
            .as_ref()
            .is_some_and(|rt| rt.should_manage_request(&req));

        let (updated_req, response) = if managed_tools {
            let (final_req, resp) = self.complete_with_tools(access, req).await?;
            // Emit normalized stream events for the completed tool-assisted turn.
            let _ = tx
                .send(StreamEvent {
                    event_type: StreamEventType::ResponseStart,
                    response_id: resp.response_id.clone(),
                    provider: resp.provider.clone(),
                    model: resp.model.clone(),
                    role: MessageRole::Assistant,
                    delta: String::new(),
                    usage: None,
                    created_at: resp.created_at,
                })
                .await;
            let text = resp.message.effective_text();
            if !text.is_empty() {
                let _ = tx
                    .send(StreamEvent {
                        event_type: StreamEventType::TextDelta,
                        response_id: resp.response_id.clone(),
                        provider: resp.provider.clone(),
                        model: resp.model.clone(),
                        role: MessageRole::Assistant,
                        delta: text,
                        usage: None,
                        created_at: resp.created_at,
                    })
                    .await;
            }
            let _ = tx
                .send(StreamEvent {
                    event_type: StreamEventType::Usage,
                    response_id: resp.response_id.clone(),
                    provider: resp.provider.clone(),
                    model: resp.model.clone(),
                    role: MessageRole::Assistant,
                    delta: String::new(),
                    usage: Some(resp.usage.clone()),
                    created_at: resp.created_at,
                })
                .await;
            (final_req, resp)
        } else {
            let adapter = self.providers.resolve(&req.provider)?;
            let resp = adapter.stream(&req, tx).await?;
            (req, resp)
        };

        self.finish_request(updated_req, response, injection).await
    }

    async fn complete_with_tools(
        &self,
        access: Option<&AccessContext>,
        mut req: UnifiedRequest,
    ) -> DomainResult<(UnifiedRequest, UnifiedResponse)> {
        let adapter = self.providers.resolve(&req.provider)?;
        let max_rounds = self
            .tool_runtime
            .as_ref()
            .map(|rt| rt.max_rounds())
            .unwrap_or(0);

        let mut total_usage = UsageRecord::default();
        let mut round = 0usize;

        loop {
            let mut resp = adapter.complete(&req).await?;
            total_usage.merge(&resp.usage);

            let Some(rt) = &self.tool_runtime else {
                resp.usage = total_usage;
                return Ok((req, resp));
            };
            if resp.message.tool_calls.is_empty()
                || !rt.can_handle(&resp.message.tool_calls)
                || round >= max_rounds
            {
                resp.usage = total_usage;
                return Ok((req, resp));
            }

            let tool_messages = rt.execute(access, &req, &resp.message).await?;
            req.messages.push(resp.message);
            req.messages.extend(tool_messages);
            round += 1;
        }
    }

    async fn finish_request(
        &self,
        mut req: UnifiedRequest,
        resp: UnifiedResponse,
        injection: InjectionResult,
    ) -> DomainResult<(UnifiedResponse, InjectionResult)> {
        if let Some(meta) = injection_metadata(&injection) {
            req.request_metadata.insert("memory_injection".into(), meta);
        }

        if req.persist_memory_enabled() || req.source_retain_enabled(false) {
            let conv_id = self
                .conversations
                .persist_exchange(&req, Some(&resp))
                .await?;
            req.conversation_id = conv_id;
            let _ = self
                .conversations
                .finalize_if_needed(&req, Some(&resp))
                .await?;
        }

        Ok((resp, injection))
    }
}

fn split_optional_provider(raw: &str) -> (Option<Provider>, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }
    if let Some((prefix, rest)) = trimmed.split_once(':')
        && let Some(prov) = Provider::parse(prefix)
    {
        return (Some(prov), rest.trim().to_string());
    }
    let (_, model) = parse_model_reference(trimmed, Provider::OpenAICompatible);
    (None, model)
}

fn protocol_default_provider(protocol: &Protocol, fallback: &Provider) -> Provider {
    match fallback {
        Provider::OpenAICompatible | Provider::OpenAIResponses => match protocol {
            Protocol::OpenAIResponses => Provider::OpenAIResponses,
            Protocol::OpenAIChat => Provider::OpenAICompatible,
            Protocol::Anthropic => fallback.clone(),
        },
        _ => fallback.clone(),
    }
}

fn injection_metadata(injection: &InjectionResult) -> Option<Value> {
    if injection.query.is_empty() && injection.search.total == 0 {
        return None;
    }
    let items: Vec<Value> = injection
        .search
        .memories
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "node_id": m.node_id,
                "type": m.memory_type.as_str(),
                "content": m.content,
                "score": m.score,
                "effective_score": m.effective_score,
                "conversation_id": m.conversation_id,
                "importance": m.importance,
                "decay_factor": m.decay_factor,
                "activity_at": m.activity_at,
                "time_tier": m.time_tier.as_str(),
            })
        })
        .collect();
    Some(json!({
        "query": injection.query,
        "items": items,
        "total": injection.search.total,
        "query_embedding_tokens": injection.search.query_embedding_tokens,
    }))
}

fn key_memory_json(km: &KeyMemory) -> Value {
    json!({
        "id": km.id,
        "key": km.key,
        "value": km.value,
        "category": km.category,
        "source": km.source,
        "importance": km.importance,
        "decay_factor": km.decay_factor,
        "activity_at": km.activity_at,
        "time_tier": km.time_tier.as_str(),
        "effective_score": km.effective_score,
        "updated_at": km.updated_at,
    })
}

fn last_user_text(messages: &[UnifiedMessage]) -> String {
    let cleaned = memstation_domain::strip_injected_memory_context(messages);
    for msg in cleaned.iter().rev() {
        if msg.role == MessageRole::User {
            let text = msg.effective_text();
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

fn arg_str(args: Option<&serde_json::Map<String, Value>>, key: &str) -> String {
    args.and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn arg_usize(args: Option<&serde_json::Map<String, Value>>, key: &str, default: usize) -> usize {
    args.and_then(|m| m.get(key))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn parse_optional_rfc3339(
    args: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> DomainResult<Option<DateTime<Utc>>> {
    let Some(val) = args.and_then(|m| m.get(key)) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err(DomainError::Validation(format!(
            "{key} must be an RFC3339 timestamp"
        )));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| DomainError::Validation(format!("{key} must be an RFC3339 timestamp")))
}

fn arg_memory_types(args: Option<&serde_json::Map<String, Value>>, key: &str) -> Vec<MemoryType> {
    let Some(Value::Array(items)) = args.and_then(|m| m.get(key)) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| v.as_str().and_then(MemoryType::parse))
        .collect()
}

fn arg_time_tiers(args: Option<&serde_json::Map<String, Value>>, key: &str) -> Vec<TimeTier> {
    let Some(Value::Array(items)) = args.and_then(|m| m.get(key)) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| v.as_str().and_then(TimeTier::parse))
        .collect()
}

fn arg_string_list(args: Option<&serde_json::Map<String, Value>>, key: &str) -> Vec<String> {
    let Some(Value::Array(items)) = args.and_then(|m| m.get(key)) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Populates deterministic upstream prompt-caching hints (`prompt_cache_key` for OpenAI
/// routing affinity and `cache_control` ephemeral breakpoints for Anthropic) unless the
/// caller explicitly supplied or disabled them in `provider_metadata`.
fn apply_gateway_prompt_cache_hints(req: &mut UnifiedRequest) {
    let is_openai = matches!(
        req.provider,
        Provider::OpenAICompatible | Provider::OpenAIResponses
    );
    if is_openai && !req.provider_metadata.contains_key("prompt_cache_key") {
        let generated_conv = req
            .request_metadata
            .get("_generated_conversation_id")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut h = Sha256::new();
        h.update(b"memstation:gw:cache:v1:");
        h.update(req.workspace_id.as_bytes());
        h.update(b"|");
        h.update(req.user_id.as_bytes());
        h.update(b"|");
        if !generated_conv && !req.conversation_id.trim().is_empty() {
            h.update(b"conv:");
            h.update(req.conversation_id.trim().as_bytes());
        } else if !generated_conv && !req.session_id.trim().is_empty() {
            h.update(b"sess:");
            h.update(req.session_id.trim().as_bytes());
        } else {
            // Fall back to static system-prompt fingerprint so stateless clients with
            // identical system instructions still share the same cache shard.
            h.update(b"sys:");
            for msg in &req.messages {
                if msg.role == MessageRole::System {
                    h.update(msg.effective_text().as_bytes());
                    h.update(b"\n");
                }
            }
        }
        h.update(b"|");
        h.update(req.model.as_bytes());
        let digest = hex::encode(h.finalize());
        req.provider_metadata.insert(
            "prompt_cache_key".into(),
            Value::String(format!("ms:gw:{}", &digest[..24])),
        );
        req.provider_metadata
            .insert("_auto_prompt_cache_key".into(), Value::Bool(true));
    }

    let has_explicit_cc = req.provider_metadata.contains_key("cache_control")
        || req.provider_metadata.contains_key("system_cache_control")
        || req.provider_metadata.contains_key("prompt_cache")
        || req.provider_metadata.contains_key("enable_prompt_cache");
    if req.provider == Provider::Anthropic && !has_explicit_cc {
        req.provider_metadata
            .insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }
}
