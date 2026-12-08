//! Unified upstream LLM provider abstractions, HTTP client with retries/timeouts,
//! SSE streaming, and protocol adapters for OpenAI (Chat & Responses), Anthropic, and Gemini.

pub mod anthropic;
pub mod client;
pub mod gemini;
pub mod openai;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use memstation_config::Config;
use memstation_domain::{
    DomainError, MessageRole, Provider, StreamEvent, ToolResult, UnifiedMessage, UnifiedRequest,
    UnifiedResponse,
};
use parking_lot::RwLock;
use serde_json::{Map, Value};
use tokio::sync::mpsc;

pub use anthropic::{AnthropicAdapter, build_anthropic_payload};
pub use client::{
    DEFAULT_PROVIDER_TIMEOUT, HttpClient, MAX_PROVIDER_ATTEMPTS, MAX_PROVIDER_BACKOFF,
    ProviderHttpError, SseEvent, SseParser, do_json_request, do_stream_request, effective_timeout,
    new_http_client, sanitize_provider_error_body, should_retry_status,
};
pub use gemini::{GeminiAdapter, build_gemini_payload};
pub use memstation_config::AtomicDuration;
pub use openai::{OpenAIAdapter, build_chat_payload, build_responses_payload, chat_content};

/// Runtime endpoint and credential configuration for an upstream provider.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct RuntimeConfig {
    pub base_url: String,
    pub api_key: String,
}

impl RuntimeConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }
}

impl fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_preview = if self.api_key.is_empty() {
            ""
        } else {
            "[redacted]"
        };
        f.debug_struct("RuntimeConfig")
            .field("base_url", &client::sanitize_url_for_log(&self.base_url))
            .field("api_key", &key_preview)
            .finish()
    }
}

/// Resolves upstream provider endpoint and API credentials at request time.
#[async_trait]
pub trait ConfigResolver: Send + Sync {
    async fn resolve(&self, provider: &Provider) -> Result<RuntimeConfig, DomainError>;
}

/// Static in-memory [`ConfigResolver`] backed by a map of provider configs.
#[derive(Debug, Clone, Default)]
pub struct StaticConfigResolver {
    configs: HashMap<Provider, RuntimeConfig>,
}

impl StaticConfigResolver {
    pub fn new(configs: HashMap<Provider, RuntimeConfig>) -> Self {
        Self { configs }
    }

    pub fn single(provider: Provider, config: RuntimeConfig) -> Self {
        let mut configs = HashMap::new();
        configs.insert(provider, config);
        Self { configs }
    }

    pub fn with_provider(mut self, provider: Provider, config: RuntimeConfig) -> Self {
        self.configs.insert(provider, config);
        self
    }

    /// Construct a resolver populated from a MemStation [`Config`].
    pub fn from_config(cfg: &Config) -> Self {
        let mut configs = HashMap::new();
        configs.insert(
            Provider::OpenAICompatible,
            RuntimeConfig::new(cfg.openai_base_url.clone(), cfg.openai_api_key.clone()),
        );
        configs.insert(
            Provider::OpenAIResponses,
            RuntimeConfig::new(cfg.openai_base_url.clone(), cfg.openai_api_key.clone()),
        );
        configs.insert(
            Provider::Anthropic,
            RuntimeConfig::new(
                cfg.anthropic_base_url.clone(),
                cfg.anthropic_api_key.clone(),
            ),
        );
        configs.insert(
            Provider::Gemini,
            RuntimeConfig::new(cfg.gemini_base_url.clone(), cfg.gemini_api_key.clone()),
        );
        configs.insert(
            Provider::Cohere,
            RuntimeConfig::new(cfg.cohere_base_url.clone(), cfg.cohere_api_key.clone()),
        );
        configs.insert(
            Provider::Jina,
            RuntimeConfig::new(cfg.jina_base_url.clone(), cfg.jina_api_key.clone()),
        );
        configs.insert(
            Provider::OpenRouter,
            RuntimeConfig::new(
                cfg.openrouter_base_url.clone(),
                cfg.openrouter_api_key.clone(),
            ),
        );
        configs.insert(
            Provider::Mlx,
            RuntimeConfig::new(cfg.mlx_local_url.clone(), cfg.mlx_local_api_key.clone()),
        );
        configs.insert(
            Provider::RerankCompatible,
            RuntimeConfig::new(cfg.rerank_base_url.clone(), cfg.rerank_api_key.clone()),
        );
        Self { configs }
    }
}

#[async_trait]
impl ConfigResolver for StaticConfigResolver {
    async fn resolve(&self, provider: &Provider) -> Result<RuntimeConfig, DomainError> {
        self.configs.get(provider).cloned().ok_or_else(|| {
            DomainError::Unavailable(format!("provider config unavailable: {provider}"))
        })
    }
}

/// Unified upstream LLM provider adapter interface.
#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn name(&self) -> Provider;

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError>;

    async fn stream(
        &self,
        req: &UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError>;

    /// Dynamically update the per-request timeout on adapters that support it.
    fn set_timeout(&self, _timeout: Duration) {}
}

/// Optional preprocessing hook that prepares requests (e.g., multimodal asset hydration)
/// before dispatch to an underlying [`ProviderAdapter`].
#[async_trait]
pub trait InputPreparer: Send + Sync {
    async fn prepare(&self, req: UnifiedRequest) -> Result<UnifiedRequest, DomainError>;
}

/// Adapter decorator that runs an [`InputPreparer`] prior to calling the inner adapter.
pub struct InputPreparedAdapter {
    inner: Arc<dyn ProviderAdapter>,
    preparer: Arc<dyn InputPreparer>,
}

impl InputPreparedAdapter {
    pub fn new(inner: Arc<dyn ProviderAdapter>, preparer: Arc<dyn InputPreparer>) -> Self {
        Self { inner, preparer }
    }
}

#[async_trait]
impl ProviderAdapter for InputPreparedAdapter {
    fn name(&self) -> Provider {
        self.inner.name()
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        let mut owned = req.clone();
        owned.provider = self.inner.name();
        let prepared = self.preparer.prepare(owned).await?;
        self.inner.complete(&prepared).await
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let mut owned = req.clone();
        owned.provider = self.inner.name();
        let prepared = self.preparer.prepare(owned).await?;
        self.inner.stream(&prepared, tx).await
    }

    fn set_timeout(&self, timeout: Duration) {
        self.inner.set_timeout(timeout);
    }
}

/// Thread-safe registry mapping [`Provider`] variants to their [`ProviderAdapter`] implementations.
pub struct ProviderRegistry {
    adapters: RwLock<HashMap<Provider, Arc<dyn ProviderAdapter>>>,
    default_provider: RwLock<Provider>,
}

impl ProviderRegistry {
    pub fn new(
        default_provider: Provider,
        adapters: impl IntoIterator<Item = Arc<dyn ProviderAdapter>>,
    ) -> Self {
        let mut map = HashMap::new();
        for adapter in adapters {
            map.insert(adapter.name(), adapter);
        }
        Self {
            adapters: RwLock::new(map),
            default_provider: RwLock::new(default_provider),
        }
    }

    /// Build a registry pre-populated with OpenAI Compatible, OpenAI Responses, Anthropic, and Gemini adapters.
    pub fn with_default_adapters(
        default_provider: Provider,
        resolver: Arc<dyn ConfigResolver>,
        timeout: Duration,
    ) -> Self {
        let adapters: Vec<Arc<dyn ProviderAdapter>> = vec![
            Arc::new(OpenAIAdapter::new_compatible(
                Arc::clone(&resolver),
                timeout,
            )),
            Arc::new(OpenAIAdapter::new_responses(Arc::clone(&resolver), timeout)),
            Arc::new(AnthropicAdapter::new(Arc::clone(&resolver), timeout)),
            Arc::new(GeminiAdapter::new(resolver, timeout)),
        ];
        Self::new(default_provider, adapters)
    }

    pub fn register(&self, adapter: Arc<dyn ProviderAdapter>) {
        self.adapters.write().insert(adapter.name(), adapter);
    }

    /// Resolve a specific [`Provider`] to its registered adapter.
    pub fn resolve(&self, provider: &Provider) -> Result<Arc<dyn ProviderAdapter>, DomainError> {
        self.adapters.read().get(provider).cloned().ok_or_else(|| {
            DomainError::Unavailable(format!("provider adapter unavailable: {provider}"))
        })
    }

    /// Resolve an explicit provider, or fall back to the registry's default provider when `None`.
    pub fn resolve_or_default(
        &self,
        explicit: Option<&Provider>,
    ) -> Result<Arc<dyn ProviderAdapter>, DomainError> {
        let target = match explicit {
            Some(provider) => provider.clone(),
            None => self.default_provider(),
        };
        self.resolve(&target)
    }

    pub fn default_provider(&self) -> Provider {
        self.default_provider.read().clone()
    }

    pub fn set_default_provider(&self, provider: Provider) {
        *self.default_provider.write() = provider;
    }

    pub fn set_timeout_all(&self, timeout: Duration) {
        let adapters: Vec<Arc<dyn ProviderAdapter>> =
            self.adapters.read().values().cloned().collect();
        for adapter in adapters {
            adapter.set_timeout(timeout);
        }
    }

    pub fn registered_providers(&self) -> Vec<Provider> {
        self.adapters.read().keys().cloned().collect()
    }
}

/// Convert an `anyhow::Error` from a downstream adapter/preparer into a credential-safe [`DomainError`].
pub fn domain_error_from_anyhow(err: anyhow::Error) -> DomainError {
    DomainError::Internal(sanitize_provider_error_body(&err.to_string()))
}

/// Separate system messages from conversational turns.
pub fn split_system_messages(messages: &[UnifiedMessage]) -> (Vec<String>, Vec<UnifiedMessage>) {
    let mut system = Vec::new();
    let mut chat = Vec::with_capacity(messages.len());
    for message in messages {
        if message.role == MessageRole::System {
            let text = message_text(message);
            if !text.is_empty() {
                system.push(text);
            }
            continue;
        }
        chat.push(message.clone());
    }
    (system, chat)
}

/// Join non-empty system prompt segments separated by blank lines.
pub fn join_system(system: &[String]) -> String {
    let non_empty: Vec<&str> = system
        .iter()
        .map(String::as_str)
        .filter(|part| !part.trim().is_empty())
        .collect();
    non_empty.join("\n\n").trim().to_string()
}

/// Extract the best plain-text representation of a [`UnifiedMessage`].
pub fn message_text(message: &UnifiedMessage) -> String {
    if !message.text.is_empty() {
        return message.text.clone();
    }
    let parts: Vec<String> = message
        .blocks
        .iter()
        .map(|b| b.text_proxy())
        .filter(|t| !t.is_empty())
        .collect();
    if !parts.is_empty() {
        return parts.join("\n");
    }
    if !message.tool_results.is_empty() {
        return serde_json::to_string(&message.tool_results).unwrap_or_default();
    }
    String::new()
}

/// Flatten messages into `"role: text"` lines.
pub fn flatten_messages(messages: &[UnifiedMessage]) -> String {
    let parts: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            let text = message_text(message);
            if text.is_empty() {
                None
            } else {
                Some(format!("{}: {}", message.role.as_str(), text))
            }
        })
        .collect();
    parts.join("\n")
}

/// Recognize base64 `data:<mime>;base64,<payload>` URLs without performing network I/O.
pub fn inline_data(value: &str) -> Option<(String, String)> {
    let rest = value.strip_prefix("data:")?;
    let (header, data) = rest.split_once(',')?;
    let mime_type = header.strip_suffix(";base64")?;
    if data.is_empty() {
        return None;
    }
    BASE64_STANDARD.decode(data).ok()?;
    Some((mime_type.to_string(), data.to_string()))
}

/// Normalize native Chat/Responses/Anthropic media source structures into `(source_url, file_id, mime_type)`.
pub fn native_source_fields(
    item: &Map<String, Value>,
    kind: &str,
) -> Option<(String, String, String)> {
    if let Some(source) = item.get("source").and_then(Value::as_object) {
        let mime_type = json_string(source, "media_type");
        match json_string(source, "type").as_str() {
            "base64" => {
                let data = json_string(source, "data");
                return Some((
                    format!("data:{mime_type};base64,{data}"),
                    String::new(),
                    mime_type,
                ));
            }
            "url" => return Some((json_string(source, "url"), String::new(), mime_type)),
            "file" => return Some((String::new(), json_string(source, "file_id"), mime_type)),
            _ => {}
        }
    }
    if kind == "audio"
        && let Some(audio) = item.get("input_audio").and_then(Value::as_object)
    {
        let format = json_string(audio, "format");
        let mime_type = if format == "mp3" {
            "audio/mpeg".to_string()
        } else {
            format!("audio/{format}")
        };
        let data = json_string(audio, "data");
        return Some((
            format!("data:{mime_type};base64,{data}"),
            String::new(),
            mime_type,
        ));
    }
    if kind == "file" {
        let file = item.get("file").and_then(Value::as_object).unwrap_or(item);
        let file_data = json_string(file, "file_data");
        if !file_data.is_empty() {
            return Some((file_data, String::new(), json_string(file, "mime_type")));
        }
        let file_url = json_string(file, "file_url");
        if !file_url.is_empty() {
            return Some((file_url, String::new(), json_string(file, "mime_type")));
        }
    }
    None
}

/// Extract a filename from a native media content block if present.
pub fn native_source_filename(item: &Map<String, Value>) -> String {
    let top = json_string(item, "filename");
    if !top.is_empty() {
        return top;
    }
    if let Some(file) = item.get("file").and_then(Value::as_object) {
        return json_string(file, "filename");
    }
    String::new()
}

/// Serialize a [`ToolResult`] into a text payload suitable for upstream tool result messages.
pub fn tool_result_content(result: &ToolResult) -> String {
    match &result.output {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(content) = map.get("content").and_then(Value::as_str)
                && !content.trim().is_empty()
            {
                return content.to_string();
            }
            serde_json::to_string(&result.output).unwrap_or_else(|_| {
                r#"{"ok":false,"error":"tool result serialization failed"}"#.into()
            })
        }
        _ => serde_json::to_string(&result.output).unwrap_or_else(|_| {
            r#"{"ok":false,"error":"tool result serialization failed"}"#.into()
        }),
    }
}

pub(crate) fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    for value in values {
        if !value.trim().is_empty() {
            return value;
        }
    }
    ""
}

pub(crate) fn json_string(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub(crate) fn json_i32(value: Option<&Value>) -> i32 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|v| v as i32)
            .or_else(|| n.as_f64().map(|v| v as i32))
            .unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn json_i64(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|v| v as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn raw_json_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

pub(crate) fn metadata_without(
    map: &Map<String, Value>,
    excluded: &[&str],
) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for (k, v) in map {
        if !excluded.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub(crate) fn metadata_string(map: &HashMap<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use memstation_domain::{ContentBlock, ContentBlockType};

    #[test]
    fn split_and_join_system_messages() {
        let messages = vec![
            UnifiedMessage {
                role: MessageRole::System,
                text: "You are helpful.".into(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::User,
                text: "Hello!".into(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::System,
                blocks: vec![ContentBlock::text("Be concise.")],
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: "Hi there.".into(),
                ..Default::default()
            },
        ];

        let (system, chat) = split_system_messages(&messages);
        assert_eq!(system, vec!["You are helpful.", "Be concise."]);
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[0].role, MessageRole::User);
        assert_eq!(chat[1].role, MessageRole::Assistant);
        assert_eq!(join_system(&system), "You are helpful.\n\nBe concise.");
    }

    #[test]
    fn inline_data_validates_base64_data_urls() {
        let encoded = BASE64_STANDARD.encode(b"hello image");
        let url = format!("data:image/png;base64,{encoded}");
        let (mime, data) = inline_data(&url).expect("expected valid data url");
        assert_eq!(mime, "image/png");
        assert_eq!(data, encoded);

        assert!(inline_data("https://example.com/a.png").is_none());
        assert!(inline_data("data:image/png;base64,!!!not-valid-base64!!!").is_none());
        assert!(inline_data("data:image/png;base64,").is_none());
    }

    #[test]
    fn runtime_config_debug_redacts_api_key() {
        let cfg = RuntimeConfig::new(
            "https://api.example.com/v1?key=secret",
            "sk-top-secret-123456",
        );
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("sk-top-secret-123456"));
        assert!(!debug.contains("secret"));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn provider_registry_resolves_registered_and_default_adapters() {
        let resolver = Arc::new(StaticConfigResolver::from_config(&Config::default()));
        let registry = ProviderRegistry::with_default_adapters(
            Provider::Anthropic,
            resolver,
            Duration::from_secs(30),
        );

        assert_eq!(registry.default_provider(), Provider::Anthropic);
        assert_eq!(
            registry
                .resolve(&Provider::OpenAICompatible)
                .unwrap()
                .name(),
            Provider::OpenAICompatible
        );
        assert_eq!(
            registry.resolve(&Provider::OpenAIResponses).unwrap().name(),
            Provider::OpenAIResponses
        );
        assert_eq!(
            registry.resolve(&Provider::Gemini).unwrap().name(),
            Provider::Gemini
        );
        assert_eq!(
            registry.resolve_or_default(None).unwrap().name(),
            Provider::Anthropic
        );
        assert!(registry.resolve(&Provider::Cohere).is_err());

        registry.set_default_provider(Provider::Gemini);
        assert_eq!(
            registry.resolve_or_default(None).unwrap().name(),
            Provider::Gemini
        );
    }

    #[test]
    fn message_text_falls_back_to_blocks_and_tool_results() {
        let block_msg = UnifiedMessage {
            role: MessageRole::User,
            blocks: vec![ContentBlock {
                block_type: ContentBlockType::Image,
                metadata: HashMap::from([("caption".into(), Value::String("a red fox".into()))]),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(message_text(&block_msg), "a red fox");

        let tool_msg = UnifiedMessage {
            role: MessageRole::Tool,
            tool_results: vec![ToolResult {
                tool_call_id: "call_1".into(),
                name: "lookup".into(),
                output: serde_json::json!({"ok": true}),
            }],
            ..Default::default()
        };
        assert!(message_text(&tool_msg).contains("call_1"));
    }
}
