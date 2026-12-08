//! Per-user model, memory injection, and source-retention settings service with
//! L1+L2 `JsonStore` caching and encrypted user embedding API key support.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use memstation_cache::JsonStore;
use memstation_config::{AesGcmEncryptor, Config};
use memstation_domain::{DomainError, DomainResult, UserSetting};
use memstation_store::{SettingsRepository, retain_source_materials_from_setting};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SETTINGS_CACHE_PREFIX: &str = "settings:user:";

/// Effective per-user settings snapshot exposed to APIs and internal services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSettingsSnapshot {
    pub user_id: String,
    pub chat_model: String,
    pub summary_model: String,
    pub analysis_model: String,
    pub embedding_model: String,
    pub embedding_base_url: String,
    pub embedding_api_key_configured: bool,
    pub retain_source_materials: bool,
    pub tool_write_enabled: bool,
    pub max_injection_tokens: i32,
}

/// Partial update payload for per-user settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserSettingsUpdate {
    pub chat_model: Option<String>,
    pub summary_model: Option<String>,
    pub analysis_model: Option<String>,
    pub embedding_model: Option<String>,
    pub embedding_base_url: Option<String>,
    pub embedding_api_key: Option<String>,
    #[serde(default)]
    pub clear_embedding_api_key: bool,
    pub retain_source_materials: Option<bool>,
    pub tool_write_enabled: Option<bool>,
    pub max_injection_tokens: Option<i32>,
}

/// Resolved user-level embedding override credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddingRuntimeOverride {
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub has_user_api_key: bool,
}

/// Manages per-user settings backed by [`SettingsRepository`] with optional [`JsonStore`] caching.
pub struct SettingsService {
    repo: Arc<dyn SettingsRepository>,
    encryptor: Option<AesGcmEncryptor>,
    cache: Option<JsonStore>,
    defaults: RwLock<UserSettingsSnapshot>,
}

impl SettingsService {
    pub fn new(
        repo: Arc<dyn SettingsRepository>,
        cfg: &Config,
        encryptor: Option<AesGcmEncryptor>,
        cache: Option<JsonStore>,
    ) -> Self {
        let defaults = UserSettingsSnapshot {
            user_id: String::new(),
            chat_model: cfg.chat_model.clone(),
            summary_model: cfg.summary_model.clone(),
            analysis_model: cfg.analysis_model.clone(),
            embedding_model: cfg.embedding_model.clone(),
            embedding_base_url: String::new(),
            embedding_api_key_configured: false,
            retain_source_materials: true,
            tool_write_enabled: false,
            max_injection_tokens: cfg.max_injection_tokens.max(64),
        };
        Self {
            repo,
            encryptor,
            cache,
            defaults: RwLock::new(defaults),
        }
    }

    pub fn update_default_max_injection_tokens(&self, tokens: i32) {
        if tokens <= 0 {
            return;
        }
        self.defaults.write().max_injection_tokens = tokens;
        if let Some(cache) = &self.cache {
            cache.clear_l1();
        }
    }

    pub fn defaults(&self) -> UserSettingsSnapshot {
        self.defaults.read().clone()
    }

    /// Loads effective settings for `user_id` (checking cache, then repository, merged with defaults).
    pub async fn get_for_user(&self, user_id: &str) -> DomainResult<UserSettingsSnapshot> {
        let user_id = user_id.trim();
        let mut defaults = self.defaults.read().clone();
        defaults.user_id = user_id.to_string();
        if user_id.is_empty() {
            return Ok(defaults);
        }

        let cache_key = settings_cache_key(user_id);
        if let Some(cache) = &self.cache
            && let Ok(Some(cached)) = cache.get_json::<UserSettingsSnapshot>(&cache_key).await
        {
            return Ok(cached);
        }

        let stored = self.repo.get_user_setting(user_id).await?;
        let snapshot = match stored {
            Some(row) => merge_setting_with_defaults(&defaults, &row),
            None => defaults,
        };

        if let Some(cache) = &self.cache {
            let _ = cache.set_json(&cache_key, &snapshot).await;
        }
        Ok(snapshot)
    }

    /// Updates persisted settings for `user_id` and invalidates its cached snapshot.
    pub async fn update_for_user(
        &self,
        user_id: &str,
        update: UserSettingsUpdate,
    ) -> DomainResult<UserSettingsSnapshot> {
        let user_id = user_id.trim();
        if user_id.is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }

        let defaults = self.defaults.read().clone();
        let existing = self.repo.get_user_setting(user_id).await?;
        let mut current = match &existing {
            Some(row) => merge_setting_with_defaults(&defaults, row),
            None => {
                let mut d = defaults.clone();
                d.user_id = user_id.to_string();
                d
            }
        };

        if let Some(v) = update.chat_model {
            current.chat_model = v.trim().to_string();
        }
        if let Some(v) = update.summary_model {
            current.summary_model = v.trim().to_string();
        }
        if let Some(v) = update.analysis_model {
            current.analysis_model = v.trim().to_string();
        }
        if let Some(v) = update.embedding_model {
            current.embedding_model = v.trim().to_string();
        }
        if let Some(v) = update.embedding_base_url {
            current.embedding_base_url = v.trim().to_string();
        }
        if let Some(v) = update.retain_source_materials {
            current.retain_source_materials = v;
        }
        if let Some(v) = update.tool_write_enabled {
            current.tool_write_enabled = v;
        }
        if let Some(v) = update.max_injection_tokens {
            if v < 64 {
                return Err(DomainError::Validation(
                    "max_injection_tokens must be >= 64".into(),
                ));
            }
            current.max_injection_tokens = v;
        }

        let mut extra = existing.map(|r| r.extra).unwrap_or_else(HashMap::new);
        extra.insert(
            "retain_source_materials".into(),
            Value::Bool(current.retain_source_materials),
        );
        if current.embedding_base_url.is_empty() {
            extra.remove("embedding_base_url");
        } else {
            extra.insert(
                "embedding_base_url".into(),
                Value::String(current.embedding_base_url.clone()),
            );
        }

        if update.clear_embedding_api_key {
            extra.remove("embedding_api_key_encrypted");
            current.embedding_api_key_configured = false;
        } else if let Some(raw_key) = update.embedding_api_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                extra.remove("embedding_api_key_encrypted");
                current.embedding_api_key_configured = false;
            } else {
                let enc = self.encryptor.as_ref().ok_or_else(|| {
                    DomainError::Unavailable("settings encryptor is not configured".into())
                })?;
                let ciphertext = enc.encrypt(trimmed.as_bytes())?;
                extra.insert(
                    "embedding_api_key_encrypted".into(),
                    Value::String(ciphertext),
                );
                current.embedding_api_key_configured = true;
            }
        }

        let record = UserSetting {
            user_id: user_id.to_string(),
            chat_model: current.chat_model.clone(),
            summary_model: current.summary_model.clone(),
            analysis_model: current.analysis_model.clone(),
            embedding_model: current.embedding_model.clone(),
            tool_write_enabled: current.tool_write_enabled,
            max_injection_tokens: current.max_injection_tokens,
            extra,
            updated_at: Utc::now(),
        };
        let saved = self.repo.upsert_user_setting(record).await?;
        let final_snapshot = merge_setting_with_defaults(&defaults, &saved);

        if let Some(cache) = &self.cache {
            let _ = cache.delete(&settings_cache_key(user_id)).await;
        }
        Ok(final_snapshot)
    }

    /// Resolves any decrypted user-specific embedding runtime overrides.
    pub async fn resolve_embedding_runtime(
        &self,
        user_id: &str,
    ) -> DomainResult<EmbeddingRuntimeOverride> {
        let user_id = user_id.trim();
        let snap = self.get_for_user(user_id).await?;
        let mut runtime = EmbeddingRuntimeOverride {
            model: snap.embedding_model,
            base_url: snap.embedding_base_url,
            api_key: String::new(),
            has_user_api_key: false,
        };
        if user_id.is_empty() {
            return Ok(runtime);
        }
        if let Some(row) = self.repo.get_user_setting(user_id).await?
            && let Some(ct) = row
                .extra
                .get("embedding_api_key_encrypted")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && let Some(enc) = &self.encryptor
        {
            let plain = enc.decrypt(ct)?;
            let key = String::from_utf8(plain).map_err(|e| {
                DomainError::Internal(format!("invalid decrypted embedding key: {e}"))
            })?;
            if !key.trim().is_empty() {
                runtime.api_key = key.trim().to_string();
                runtime.has_user_api_key = true;
            }
        }
        Ok(runtime)
    }

    /// Invalidates all cached per-user settings snapshots.
    pub async fn invalidate_all(&self) {
        if let Some(cache) = &self.cache {
            let _ = cache.delete_prefix(SETTINGS_CACHE_PREFIX).await;
        }
    }
}

fn settings_cache_key(user_id: &str) -> String {
    format!("{SETTINGS_CACHE_PREFIX}{user_id}")
}

fn merge_setting_with_defaults(
    defaults: &UserSettingsSnapshot,
    row: &UserSetting,
) -> UserSettingsSnapshot {
    let embedding_base_url = row
        .extra
        .get("embedding_base_url")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let embedding_api_key_configured = row
        .extra
        .get("embedding_api_key_encrypted")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    UserSettingsSnapshot {
        user_id: row.user_id.clone(),
        chat_model: if !row.chat_model.trim().is_empty() {
            row.chat_model.clone()
        } else {
            defaults.chat_model.clone()
        },
        summary_model: if !row.summary_model.trim().is_empty() {
            row.summary_model.clone()
        } else {
            defaults.summary_model.clone()
        },
        analysis_model: if !row.analysis_model.trim().is_empty() {
            row.analysis_model.clone()
        } else {
            defaults.analysis_model.clone()
        },
        embedding_model: if !row.embedding_model.trim().is_empty() {
            row.embedding_model.clone()
        } else {
            defaults.embedding_model.clone()
        },
        embedding_base_url,
        embedding_api_key_configured,
        retain_source_materials: retain_source_materials_from_setting(row),
        tool_write_enabled: row.tool_write_enabled,
        max_injection_tokens: if row.max_injection_tokens > 0 {
            row.max_injection_tokens
        } else {
            defaults.max_injection_tokens
        },
    }
}
