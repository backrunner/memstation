use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::DomainError;
use crate::memory::SearchResult;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    #[serde(rename = "openai_chat_completions")]
    OpenAIChat,
    #[serde(rename = "openai_responses")]
    OpenAIResponses,
    #[serde(rename = "anthropic_messages")]
    Anthropic,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAIChat => "openai_chat_completions",
            Self::OpenAIResponses => "openai_responses",
            Self::Anthropic => "anthropic_messages",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai_chat_completions" | "openai_chat" | "chat" => Some(Self::OpenAIChat),
            "openai_responses" | "responses" => Some(Self::OpenAIResponses),
            "anthropic_messages" | "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Provider {
    #[default]
    #[serde(rename = "openai_compatible")]
    OpenAICompatible,
    #[serde(rename = "openai_responses")]
    OpenAIResponses,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "cohere")]
    Cohere,
    #[serde(rename = "jina")]
    Jina,
    #[serde(rename = "openrouter")]
    OpenRouter,
    #[serde(rename = "mlx")]
    Mlx,
    #[serde(rename = "rerank_compatible")]
    RerankCompatible,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAICompatible => "openai_compatible",
            Self::OpenAIResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Cohere => "cohere",
            Self::Jina => "jina",
            Self::OpenRouter => "openrouter",
            Self::Mlx => "mlx",
            Self::RerankCompatible => "rerank_compatible",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai_compatible" | "openai-compatible" => Some(Self::OpenAICompatible),
            "openai_responses" | "openai-responses" => Some(Self::OpenAIResponses),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            "cohere" => Some(Self::Cohere),
            "jina" => Some(Self::Jina),
            "openrouter" => Some(Self::OpenRouter),
            "mlx" | "metal" => Some(Self::Mlx),
            "rerank_compatible" | "rerank-compatible" => Some(Self::RerankCompatible),
            _ => None,
        }
    }

    pub fn chat_providers() -> &'static [Provider] {
        &[
            Self::OpenAICompatible,
            Self::OpenAIResponses,
            Self::Anthropic,
            Self::Gemini,
        ]
    }

    pub fn rerank_providers() -> &'static [Provider] {
        &[
            Self::Cohere,
            Self::Jina,
            Self::OpenRouter,
            Self::Mlx,
            Self::RerankCompatible,
        ]
    }

    pub fn is_rerank_provider(&self) -> bool {
        Self::rerank_providers().contains(self)
    }

    pub fn rerank_api_key_optional(&self) -> bool {
        matches!(self, Self::Mlx | Self::RerankCompatible)
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parse a rerank model reference `<provider>:<model>` while preserving vendor namespaces and tags.
pub fn parse_rerank_model(value: &str) -> Result<(Provider, String), DomainError> {
    let trimmed = value.trim();
    let Some((prefix, model)) = trimmed.split_once(':') else {
        return Err(DomainError::Validation(
            "rerank model must use a supported provider prefix: cohere, jina, openrouter, mlx or rerank_compatible".into(),
        ));
    };
    let Some(provider) = Provider::parse(prefix) else {
        return Err(DomainError::Validation(
            "rerank model must use a supported provider prefix: cohere, jina, openrouter, mlx or rerank_compatible".into(),
        ));
    };
    if !provider.is_rerank_provider() {
        return Err(DomainError::Validation(
            "rerank model must use a supported provider prefix: cohere, jina, openrouter, mlx or rerank_compatible".into(),
        ));
    }
    let model = model.trim();
    if model.is_empty() {
        return Err(DomainError::Validation(
            "rerank model name is required".into(),
        ));
    }
    Ok((provider, model.to_string()))
}

/// Split an optional `<provider>:<model>` reference with fallback default provider.
pub fn parse_model_reference(value: &str, default_provider: Provider) -> (Provider, String) {
    let trimmed = value.trim();
    if let Some((prefix, rest)) = trimmed.split_once(':')
        && let Some(provider) = Provider::parse(prefix)
    {
        return (provider, rest.trim().to_string());
    }
    (default_provider, trimmed.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Transparent,
    Inject,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Transparent => "transparent",
            Self::Inject => "inject",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "inject" => Self::Inject,
            _ => Self::Transparent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "system" | "developer" => Self::System,
            "assistant" | "model" => Self::Assistant,
            "tool" | "function" => Self::Tool,
            _ => Self::User,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContentBlockType {
    #[default]
    Text,
    Image,
    Audio,
    Video,
    File,
    ToolUse,
    ToolResult,
    Json,
    Unknown,
}

impl ContentBlockType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::File => "file",
            Self::ToolUse => "tool_use",
            Self::ToolResult => "tool_result",
            Self::Json => "json",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryType {
    Summary,
    Segment,
    Impression,
    #[default]
    Fact,
    KeyMemory,
    Event,
    Episode,
    Task,
    Procedure,
    Artifact,
    Entity,
    AgentAction,
}

impl MemoryType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Segment => "segment",
            Self::Impression => "impression",
            Self::Fact => "fact",
            Self::KeyMemory => "key_memory",
            Self::Event => "event",
            Self::Episode => "episode",
            Self::Task => "task",
            Self::Procedure => "procedure",
            Self::Artifact => "artifact",
            Self::Entity => "entity",
            Self::AgentAction => "agent_action",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "summary" => Some(Self::Summary),
            "segment" => Some(Self::Segment),
            "impression" => Some(Self::Impression),
            "fact" => Some(Self::Fact),
            "key_memory" => Some(Self::KeyMemory),
            "event" => Some(Self::Event),
            "episode" => Some(Self::Episode),
            "task" => Some(Self::Task),
            "procedure" => Some(Self::Procedure),
            "artifact" => Some(Self::Artifact),
            "entity" => Some(Self::Entity),
            "agent_action" => Some(Self::AgentAction),
            _ => None,
        }
    }

    pub fn is_generic(&self) -> bool {
        matches!(
            self,
            Self::Episode
                | Self::Event
                | Self::Task
                | Self::Procedure
                | Self::Artifact
                | Self::Entity
                | Self::AgentAction
        )
    }

    pub fn default_search_types(include_segments: bool) -> Vec<Self> {
        let mut items = vec![Self::Summary];
        if include_segments {
            items.push(Self::Segment);
        }
        items.extend([
            Self::Impression,
            Self::Fact,
            Self::KeyMemory,
            Self::Event,
            Self::Episode,
            Self::Task,
            Self::Procedure,
            Self::Artifact,
            Self::Entity,
            Self::AgentAction,
        ]);
        items
    }

    pub fn default_admin_types() -> Vec<Self> {
        vec![
            Self::Summary,
            Self::Impression,
            Self::Fact,
            Self::Event,
            Self::Episode,
            Self::Task,
            Self::Procedure,
            Self::Artifact,
            Self::Entity,
            Self::AgentAction,
        ]
    }
}

impl std::fmt::Display for MemoryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const MEMORY_RELATION_DERIVED_FROM: &str = "derived_from";
pub const MEMORY_RELATION_MENTIONS_ENTITY: &str = "mentions_entity";
pub const MEMORY_RELATION_USED_TOOL: &str = "used_tool";
pub const MEMORY_RELATION_PRODUCED_ARTIFACT: &str = "produced_artifact";
pub const MEMORY_RELATION_RESULTED_IN: &str = "resulted_in";
pub const MEMORY_RELATION_DEPENDS_ON: &str = "depends_on";
pub const MEMORY_RELATION_SUPPORTS: &str = "supports";
pub const MEMORY_RELATION_CONTRADICTS: &str = "contradicts";
pub const MEMORY_RELATION_REPLACES: &str = "replaces";
pub const MEMORY_RELATION_SUPERSEDES: &str = "supersedes";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamEventType {
    #[serde(rename = "response.start")]
    ResponseStart,
    #[serde(rename = "text.delta")]
    TextDelta,
    #[serde(rename = "usage")]
    Usage,
}

pub const MEMORY_CONTEXT_BLOCK_METADATA_KEY: &str = "_memstation_memory_context";
pub const MEMORY_SYNTHETIC_TURN_METADATA_KEY: &str = "_memstation_synthetic_memory_turn";

/// Returns `true` when `block` was injected dynamically by MemStation's memory context injector.
pub fn is_injected_memory_context_block(block: &ContentBlock) -> bool {
    block
        .metadata
        .get(MEMORY_CONTEXT_BLOCK_METADATA_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Returns a copy of `messages` with any MemStation-injected trailing `[Memory Context]`
/// content blocks and synthetic memory-only turns stripped so persisted conversation
/// history and downstream extraction record only the caller's actual turns.
pub fn strip_injected_memory_context(messages: &[UnifiedMessage]) -> Vec<UnifiedMessage> {
    let mut out = Vec::with_capacity(messages.len());
    for msg in messages {
        let is_synthetic = msg
            .metadata
            .get(MEMORY_SYNTHETIC_TURN_METADATA_KEY)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_synthetic {
            continue;
        }
        let has_injected = msg.blocks.iter().any(is_injected_memory_context_block);
        if !has_injected {
            out.push(msg.clone());
            continue;
        }
        let remaining_blocks: Vec<ContentBlock> = msg
            .blocks
            .iter()
            .filter(|b| !is_injected_memory_context_block(b))
            .cloned()
            .collect();
        let mut clean = msg.clone();
        clean.blocks = remaining_blocks;
        clean.text = clean
            .blocks
            .iter()
            .map(ContentBlock::text_proxy)
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        out.push(clean);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub block_type: ContentBlockType,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub blob_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_file_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filename: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size_bytes: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub page_index: i32,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub start_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub end_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw: String,
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        serialize_with = "serialize_metadata"
    )]
    pub metadata: HashMap<String, Value>,
}

// Event idempotency includes media bytes. HashMap iteration order must not
// change the serialized payload across processes.
fn serialize_metadata<S: serde::Serializer>(
    metadata: &HashMap<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(metadata).map_err(serde::ser::Error::custom)?;
    value.sort_all_objects();
    value.serialize(serializer)
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            block_type: ContentBlockType::Text,
            text: text.into(),
            ..Default::default()
        }
    }

    pub fn text_proxy(&self) -> String {
        if !self.text.trim().is_empty() {
            return self.text.trim().to_string();
        }
        for key in [
            "caption",
            "ocr_text",
            "transcript",
            "parsed_text",
            "summary",
        ] {
            if let Some(s) = self.metadata.get(key).and_then(|v| v.as_str())
                && !s.trim().is_empty()
            {
                return s.trim().to_string();
            }
        }
        String::new()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub input_schema: HashMap<String, Value>,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolResult {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default)]
    pub output: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UsageRecord {
    pub input_tokens: i32,
    pub output_tokens: i32,
    pub total_tokens: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub cached_input_tokens: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub cache_creation_tokens: i32,
}

impl UsageRecord {
    pub fn merge(&mut self, other: &UsageRecord) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MessageSource {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub speaker_actor_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub occurred_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UnifiedMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MessageSource>,
    pub role: MessageRole,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_results: Vec<ToolResult>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
}

impl UnifiedMessage {
    pub fn effective_text(&self) -> String {
        if !self.text.trim().is_empty() {
            return self.text.trim().to_string();
        }
        let parts: Vec<String> = self
            .blocks
            .iter()
            .map(ContentBlock::text_proxy)
            .filter(|s| !s.is_empty())
            .collect();
        parts.join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UnifiedRequest {
    #[serde(default)]
    pub request_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub expected_conversation_revision: Option<i64>,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub provider: Provider,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub end_conversation: bool,
    #[serde(default)]
    pub inject_context: bool,
    #[serde(default)]
    pub inject_tools: bool,
    #[serde(default)]
    pub tool_write_enabled: bool,
    #[serde(default)]
    pub max_injection_tokens: i32,
    #[serde(default)]
    pub max_output_tokens: i32,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub json_output: bool,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default)]
    pub memory_persist: Option<bool>,
    #[serde(default)]
    pub source_retain: Option<bool>,
    #[serde(default)]
    pub messages: Vec<UnifiedMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(default)]
    pub provider_metadata: HashMap<String, Value>,
    #[serde(default)]
    pub request_metadata: HashMap<String, Value>,
    #[serde(default = "Utc::now")]
    pub received_at: DateTime<Utc>,
}

impl UnifiedRequest {
    pub fn persist_memory_enabled(&self) -> bool {
        self.memory_persist.unwrap_or(true)
    }

    pub fn source_retain_enabled(&self, default_value: bool) -> bool {
        self.source_retain.unwrap_or(default_value)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UnifiedResponse {
    pub response_id: String,
    pub protocol: Protocol,
    pub provider: Provider,
    pub model: String,
    pub message: UnifiedMessage,
    pub usage: UsageRecord,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub finish_reason: String,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub raw: HashMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub event_type: StreamEventType,
    pub response_id: String,
    pub provider: Provider,
    pub model: String,
    pub role: MessageRole,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delta: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageRecord>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct InjectionResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub query: String,
    pub search: SearchResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapability {
    pub id: String,
    pub provider: Provider,
    pub role: String,
    pub supports_tools: bool,
    pub supports_stream: bool,
    #[serde(default)]
    pub input_modalities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankDocument {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankInput {
    pub user_id: String,
    pub query: String,
    pub model: String,
    pub top_n: usize,
    pub documents: Vec<RerankDocument>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankResult {
    pub document_id: String,
    pub index: usize,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankCascadeInput {
    pub user_id: String,
    pub query: String,
    pub stage1_model: String,
    pub stage2_model: String,
    pub promote_k: usize,
    pub documents: Vec<RerankDocument>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RerankCascadeOutput {
    pub stage1_results: Vec<RerankResult>,
    pub stage2_results: Vec<RerankResult>,
    pub stage1_millis: f64,
    pub stage2_millis: f64,
    pub stage2_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EmbeddingInput {
    pub user_id: String,
    pub text: String,
    pub model: String,
    pub input_type: String,
    pub dimensions: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EmbeddingResult {
    pub model: String,
    pub vector: Vec<f32>,
    pub tokens: i32,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
