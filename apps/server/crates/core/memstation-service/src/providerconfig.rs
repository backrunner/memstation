//! Upstream provider endpoint & credential configuration with AES-256-GCM DB overrides,
//! scoped resolution (`gateway`, `internal`, `embedding`, `rerank`), live hot-updates,
//! and configuration diagnostics.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_config::{AesGcmEncryptor, Config};
use memstation_domain::{DomainError, DomainResult, Provider};
use memstation_provider::{ConfigResolver, RuntimeConfig};
use memstation_store::{ProviderConfigRepository, ProviderCredentialRecord};
use parking_lot::RwLock;
use reqwest::Url;
use serde::{Deserialize, Serialize};

/// Logical scope for upstream provider credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderScope {
    Gateway,
    Internal,
    Embedding,
    Rerank,
}

impl ProviderScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Internal => "internal",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
        }
    }

    pub fn parse(value: &str) -> DomainResult<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "gateway" => Ok(Self::Gateway),
            "internal" => Ok(Self::Internal),
            "embedding" => Ok(Self::Embedding),
            "rerank" => Ok(Self::Rerank),
            other => Err(DomainError::Validation(format!(
                "unknown provider scope: {other}"
            ))),
        }
    }

    pub const fn all() -> &'static [Self] {
        &[Self::Gateway, Self::Internal, Self::Embedding, Self::Rerank]
    }

    pub fn supported_providers(self) -> &'static [Provider] {
        match self {
            Self::Gateway | Self::Internal => Provider::chat_providers(),
            Self::Embedding => &[Provider::OpenAICompatible, Provider::Mlx],
            Self::Rerank => Provider::rerank_providers(),
        }
    }

    pub fn supports_provider(self, provider: &Provider) -> bool {
        self.supported_providers().contains(provider)
    }
}

impl std::fmt::Display for ProviderScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Redacted summary of one `(scope, provider)` configuration entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfigSummary {
    pub scope: ProviderScope,
    pub provider: Provider,
    pub base_url: String,
    pub has_api_key: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// Detailed diagnostic snapshot for one `(scope, provider)` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfigDiagnostic {
    pub scope: ProviderScope,
    pub provider: Provider,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scheme: String,
    pub has_api_key: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    pub is_desired_default: bool,
    pub is_live_default: bool,
    pub desired_timeout_seconds: u64,
    pub live_timeout_seconds: u64,
    pub restart_required: bool,
    pub status: String,
    pub issues: Vec<String>,
}

/// Partial update payload for a single provider credential override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderConfigUpdate {
    /// `Some("")` clears the override API key; `Some(k)` encrypts and stores `k`; `None` preserves existing.
    pub api_key: Option<String>,
    /// `Some("")` clears the override base URL; `Some(url)` updates it; `None` preserves existing.
    pub base_url: Option<String>,
}

#[derive(Debug, Clone)]
struct StoredOverride {
    encrypted_api_key: String,
    base_url: String,
    updated_at: DateTime<Utc>,
}

/// Resolves and manages upstream provider endpoints & encrypted credentials across all scopes.
pub struct ProviderConfigService {
    repo: Option<Arc<dyn ProviderConfigRepository>>,
    encryptor: Option<AesGcmEncryptor>,
    defaults: HashMap<(ProviderScope, Provider), RuntimeConfig>,
    records: RwLock<HashMap<(ProviderScope, Provider), StoredOverride>>,
}

impl ProviderConfigService {
    /// Constructs a `ProviderConfigService` populated with environment defaults from [`Config`].
    pub fn from_config(
        cfg: &Config,
        repo: Option<Arc<dyn ProviderConfigRepository>>,
        encryptor: Option<AesGcmEncryptor>,
    ) -> Self {
        let mut defaults = HashMap::new();
        for scope in [ProviderScope::Gateway, ProviderScope::Internal] {
            defaults.insert(
                (scope, Provider::OpenAICompatible),
                RuntimeConfig::new(cfg.openai_base_url.clone(), cfg.openai_api_key.clone()),
            );
            defaults.insert(
                (scope, Provider::OpenAIResponses),
                RuntimeConfig::new(cfg.openai_base_url.clone(), cfg.openai_api_key.clone()),
            );
            defaults.insert(
                (scope, Provider::Anthropic),
                RuntimeConfig::new(
                    cfg.anthropic_base_url.clone(),
                    cfg.anthropic_api_key.clone(),
                ),
            );
            defaults.insert(
                (scope, Provider::Gemini),
                RuntimeConfig::new(cfg.gemini_base_url.clone(), cfg.gemini_api_key.clone()),
            );
        }

        let embed_key = if !cfg.embedding_api_key.trim().is_empty() {
            cfg.embedding_api_key.clone()
        } else {
            cfg.openai_api_key.clone()
        };
        let embed_url = if !cfg.embedding_base_url.trim().is_empty() {
            cfg.embedding_base_url.clone()
        } else {
            cfg.openai_base_url.clone()
        };
        defaults.insert(
            (ProviderScope::Embedding, Provider::OpenAICompatible),
            RuntimeConfig::new(embed_url, embed_key),
        );
        defaults.insert(
            (ProviderScope::Embedding, Provider::Mlx),
            RuntimeConfig::new(cfg.mlx_local_url.clone(), cfg.mlx_local_api_key.clone()),
        );

        defaults.insert(
            (ProviderScope::Rerank, Provider::Cohere),
            RuntimeConfig::new(cfg.cohere_base_url.clone(), cfg.cohere_api_key.clone()),
        );
        defaults.insert(
            (ProviderScope::Rerank, Provider::Jina),
            RuntimeConfig::new(cfg.jina_base_url.clone(), cfg.jina_api_key.clone()),
        );
        defaults.insert(
            (ProviderScope::Rerank, Provider::OpenRouter),
            RuntimeConfig::new(
                cfg.openrouter_base_url.clone(),
                cfg.openrouter_api_key.clone(),
            ),
        );
        defaults.insert(
            (ProviderScope::Rerank, Provider::Mlx),
            RuntimeConfig::new(cfg.mlx_local_url.clone(), cfg.mlx_local_api_key.clone()),
        );
        defaults.insert(
            (ProviderScope::Rerank, Provider::RerankCompatible),
            RuntimeConfig::new(cfg.rerank_base_url.clone(), cfg.rerank_api_key.clone()),
        );

        Self {
            repo,
            encryptor,
            defaults,
            records: RwLock::new(HashMap::new()),
        }
    }

    /// Loads persisted encrypted credential overrides from the repository into memory.
    pub async fn bootstrap(&self) -> DomainResult<()> {
        let Some(repo) = &self.repo else {
            return Ok(());
        };
        let rows = repo.list_provider_credentials(None).await?;
        let mut next = HashMap::new();
        for row in rows {
            let Ok(scope) = ProviderScope::parse(&row.scope) else {
                continue;
            };
            let Some(provider) = Provider::parse(&row.provider) else {
                continue;
            };
            if !scope.supports_provider(&provider) {
                continue;
            }
            next.insert(
                (scope, provider),
                StoredOverride {
                    encrypted_api_key: row.encrypted_api_key.trim().to_string(),
                    base_url: row.base_url.trim().to_string(),
                    updated_at: row.updated_at,
                },
            );
        }
        *self.records.write() = next;
        Ok(())
    }

    /// Returns a [`ConfigResolver`] pinned to `scope` (e.g. for chat gateway, internal LLM, embedding, or rerank).
    pub fn resolver(self: &Arc<Self>, scope: ProviderScope) -> Arc<dyn ConfigResolver> {
        Arc::new(ScopedConfigResolver {
            service: Arc::clone(self),
            scope,
        })
    }

    /// Resolves effective `(base_url, api_key)` for `(scope, provider)`.
    pub fn resolve_scoped(
        &self,
        scope: ProviderScope,
        provider: &Provider,
    ) -> DomainResult<RuntimeConfig> {
        if !scope.supports_provider(provider) {
            return Err(DomainError::Validation(format!(
                "provider {provider} is not supported for scope {scope}"
            )));
        }
        let default_cfg = self
            .defaults
            .get(&(scope, provider.clone()))
            .cloned()
            .unwrap_or_default();

        let stored = self.records.read().get(&(scope, provider.clone())).cloned();
        let Some(record) = stored else {
            return Ok(default_cfg);
        };

        let base_url = if !record.base_url.is_empty() {
            record.base_url
        } else {
            default_cfg.base_url
        };
        let api_key = if !record.encrypted_api_key.is_empty() {
            self.decrypt_api_key(&record.encrypted_api_key)?
        } else {
            default_cfg.api_key
        };

        Ok(RuntimeConfig::new(base_url, api_key))
    }

    /// Live-updates an override for `(scope, provider)` and persists it encrypted to the repository.
    pub async fn update(
        &self,
        scope: ProviderScope,
        provider: Provider,
        input: ProviderConfigUpdate,
    ) -> DomainResult<ProviderConfigSummary> {
        if !scope.supports_provider(&provider) {
            return Err(DomainError::Validation(format!(
                "provider {provider} is not supported for scope {scope}"
            )));
        }

        let existing = self.records.read().get(&(scope, provider.clone())).cloned();
        let mut encrypted_api_key = existing
            .as_ref()
            .map(|r| r.encrypted_api_key.clone())
            .unwrap_or_default();
        let mut base_url = existing
            .as_ref()
            .map(|r| r.base_url.clone())
            .unwrap_or_default();

        if let Some(raw_url) = input.base_url {
            let trimmed = raw_url.trim();
            if trimmed.is_empty() {
                base_url.clear();
            } else {
                validate_provider_base_url(trimmed)?;
                base_url = trimmed.to_string();
            }
        }

        if let Some(raw_key) = input.api_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                encrypted_api_key.clear();
            } else {
                if trimmed.contains('\r') || trimmed.contains('\n') {
                    return Err(DomainError::Validation(
                        "provider api_key must not contain newlines".into(),
                    ));
                }
                encrypted_api_key = self.encrypt_api_key(trimmed)?;
            }
        }

        let now = Utc::now();
        if encrypted_api_key.is_empty() && base_url.is_empty() {
            if let Some(repo) = &self.repo {
                repo.delete_provider_credential(scope.as_str(), provider.as_str())
                    .await?;
            }
            self.records.write().remove(&(scope, provider.clone()));
        } else {
            if let Some(repo) = &self.repo {
                repo.upsert_provider_credential(ProviderCredentialRecord {
                    scope: scope.as_str().to_string(),
                    provider: provider.as_str().to_string(),
                    encrypted_api_key: encrypted_api_key.clone(),
                    base_url: base_url.clone(),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            }
            self.records.write().insert(
                (scope, provider.clone()),
                StoredOverride {
                    encrypted_api_key,
                    base_url,
                    updated_at: now,
                },
            );
        }

        self.summary(scope, &provider)
    }

    /// Removes any DB override for `(scope, provider)` so resolution reverts to env defaults.
    pub async fn delete_override(
        &self,
        scope: ProviderScope,
        provider: &Provider,
    ) -> DomainResult<()> {
        if !scope.supports_provider(provider) {
            return Err(DomainError::Validation(format!(
                "provider {provider} is not supported for scope {scope}"
            )));
        }
        if let Some(repo) = &self.repo {
            repo.delete_provider_credential(scope.as_str(), provider.as_str())
                .await?;
        }
        self.records.write().remove(&(scope, provider.clone()));
        Ok(())
    }

    /// Returns a redacted summary for a single `(scope, provider)`.
    pub fn summary(
        &self,
        scope: ProviderScope,
        provider: &Provider,
    ) -> DomainResult<ProviderConfigSummary> {
        if !scope.supports_provider(provider) {
            return Err(DomainError::Validation(format!(
                "provider {provider} is not supported for scope {scope}"
            )));
        }
        let default_cfg = self
            .defaults
            .get(&(scope, provider.clone()))
            .cloned()
            .unwrap_or_default();
        let stored = self.records.read().get(&(scope, provider.clone())).cloned();

        let (base_url, has_api_key, source, updated_at) = match stored {
            Some(rec) => {
                let url = if !rec.base_url.is_empty() {
                    rec.base_url
                } else {
                    default_cfg.base_url
                };
                let has_key =
                    !rec.encrypted_api_key.is_empty() || !default_cfg.api_key.trim().is_empty();
                (url, has_key, "override".to_string(), Some(rec.updated_at))
            }
            None => {
                let has_key = !default_cfg.api_key.trim().is_empty();
                let source = if has_key || !default_cfg.base_url.trim().is_empty() {
                    "env"
                } else {
                    "unset"
                };
                (default_cfg.base_url, has_key, source.to_string(), None)
            }
        };

        Ok(ProviderConfigSummary {
            scope,
            provider: provider.clone(),
            base_url,
            has_api_key,
            source,
            updated_at,
        })
    }

    /// Lists summaries for one scope or all scopes.
    pub fn list_summaries(&self, scope: Option<ProviderScope>) -> Vec<ProviderConfigSummary> {
        let scopes: &[ProviderScope] = match &scope {
            Some(s) => std::slice::from_ref(s),
            None => ProviderScope::all(),
        };
        let mut out = Vec::new();
        for &sc in scopes {
            for provider in sc.supported_providers() {
                if let Ok(summary) = self.summary(sc, provider) {
                    out.push(summary);
                }
            }
        }
        out
    }

    /// Evaluates full endpoint/credential diagnostics across all scopes and providers.
    pub fn diagnostics(
        &self,
        desired_default: &Provider,
        live_default: &Provider,
        desired_timeout_seconds: u64,
        live_timeout_seconds: u64,
    ) -> Vec<ProviderConfigDiagnostic> {
        let mut out = Vec::new();
        for &scope in ProviderScope::all() {
            for provider in scope.supported_providers() {
                let Ok(summary) = self.summary(scope, provider) else {
                    continue;
                };
                let mut issues = Vec::new();
                let mut host = String::new();
                let mut scheme = String::new();

                if summary.base_url.trim().is_empty() {
                    if *provider != Provider::Mlx {
                        issues.push("base_url is not configured".to_string());
                    }
                } else {
                    match Url::parse(&summary.base_url) {
                        Ok(parsed) => {
                            scheme = parsed.scheme().to_string();
                            host = parsed.host_str().unwrap_or_default().to_string();
                            if scheme != "https" && !is_local_host(&host) {
                                issues.push("non-local provider endpoint should use https".into());
                            }
                        }
                        Err(_) => {
                            issues.push("base_url is not a valid URL".to_string());
                        }
                    }
                }

                let key_optional = provider.rerank_api_key_optional() || *provider == Provider::Mlx;
                if !summary.has_api_key && !key_optional {
                    issues.push("api_key is not configured".to_string());
                }

                let is_desired_default =
                    scope == ProviderScope::Gateway && provider == desired_default;
                let is_live_default = scope == ProviderScope::Gateway && provider == live_default;
                let restart_required = desired_timeout_seconds != live_timeout_seconds;

                let status = if issues.is_empty() {
                    "ready".to_string()
                } else if !summary.has_api_key && summary.base_url.trim().is_empty() {
                    "unconfigured".to_string()
                } else {
                    "degraded".to_string()
                };

                out.push(ProviderConfigDiagnostic {
                    scope,
                    provider: provider.clone(),
                    base_url: summary.base_url,
                    host,
                    scheme,
                    has_api_key: summary.has_api_key,
                    source: summary.source,
                    updated_at: summary.updated_at,
                    is_desired_default,
                    is_live_default,
                    desired_timeout_seconds,
                    live_timeout_seconds,
                    restart_required,
                    status,
                    issues,
                });
            }
        }
        out
    }

    fn encrypt_api_key(&self, plaintext: &str) -> DomainResult<String> {
        let encryptor = self.encryptor.as_ref().ok_or_else(|| {
            DomainError::Unavailable("provider credential encryptor is not configured".into())
        })?;
        encryptor.encrypt(plaintext.as_bytes())
    }

    fn decrypt_api_key(&self, ciphertext: &str) -> DomainResult<String> {
        let encryptor = self.encryptor.as_ref().ok_or_else(|| {
            DomainError::Unavailable("provider credential encryptor is not configured".into())
        })?;
        let bytes = encryptor.decrypt(ciphertext)?;
        String::from_utf8(bytes).map_err(|e| {
            DomainError::Internal(format!("decrypted provider api key invalid utf8: {e}"))
        })
    }
}

#[async_trait]
impl ConfigResolver for ProviderConfigService {
    async fn resolve(&self, provider: &Provider) -> Result<RuntimeConfig, DomainError> {
        let scope = if provider.is_rerank_provider() {
            ProviderScope::Rerank
        } else {
            ProviderScope::Gateway
        };
        self.resolve_scoped(scope, provider)
    }
}

struct ScopedConfigResolver {
    service: Arc<ProviderConfigService>,
    scope: ProviderScope,
}

#[async_trait]
impl ConfigResolver for ScopedConfigResolver {
    async fn resolve(&self, provider: &Provider) -> Result<RuntimeConfig, DomainError> {
        self.service.resolve_scoped(self.scope, provider)
    }
}

pub fn validate_provider_base_url(raw: &str) -> DomainResult<()> {
    let parsed = Url::parse(raw)
        .map_err(|_| DomainError::Validation(format!("invalid provider base_url: {raw}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(DomainError::Validation(
            "provider base_url must use http or https".into(),
        ));
    }
    if parsed.host_str().unwrap_or_default().is_empty() {
        return Err(DomainError::Validation(
            "provider base_url must include a host".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DomainError::Validation(
            "provider base_url must not contain embedded credentials".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(DomainError::Validation(
            "provider base_url must not contain query parameters or fragments".into(),
        ));
    }
    Ok(())
}

fn is_local_host(host: &str) -> bool {
    let lowered = host.trim().to_ascii_lowercase();
    matches!(
        lowered.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    ) || lowered.ends_with(".local")
}
