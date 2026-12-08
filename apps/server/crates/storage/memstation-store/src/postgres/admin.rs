use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memstation_domain::{
    AuditEvent, DomainError, DomainResult, OutboxEvent, UserRecord, UserSetting,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::{
    APIKeyRecord, ProviderCredentialRecord, SystemSettingRecord,
    retain_source_materials_from_setting,
};
use crate::postgres::{
    PostgresStore, decode_json, decode_json_map, get_col, map_sqlx_err, resolve_workspace,
};
use crate::traits::{
    APIKeyRepository, AuditRepository, OutboxRepository, ProviderConfigRepository,
    SettingsRepository, SystemConfigRepository, UserRepository,
};

// ============================================================================
// UserRepository
// ============================================================================

#[async_trait]
impl UserRepository for PostgresStore {
    async fn upsert_user(&self, user: UserRecord, is_admin: bool) -> DomainResult<UserRecord> {
        if user.id.trim().is_empty() {
            return Err(DomainError::Validation("user id is required".into()));
        }
        let email = if user.email.trim().is_empty() {
            None
        } else {
            Some(user.email.clone())
        };
        let row = sqlx::query(
            r#"
            INSERT INTO users (id, name, email, is_admin, created_at, updated_at)
            VALUES ($1, $2, $3, $4, NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                name = EXCLUDED.name,
                email = EXCLUDED.email,
                is_admin = EXCLUDED.is_admin,
                updated_at = NOW()
            RETURNING id, name, COALESCE(email, '') AS email, created_at, updated_at
            "#,
        )
        .bind(&user.id)
        .bind(&user.name)
        .bind(&email)
        .bind(is_admin)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_user", e))?;

        Ok(UserRecord {
            id: get_col(&row, "id")?,
            name: get_col(&row, "name")?,
            email: get_col(&row, "email")?,
            created_at: get_col(&row, "created_at")?,
            updated_at: get_col(&row, "updated_at")?,
        })
    }

    async fn get_user(&self, user_id: &str) -> DomainResult<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT id, name, COALESCE(email, '') AS email, created_at, updated_at FROM users WHERE id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_user", e))?;

        match row {
            Some(r) => Ok(Some(UserRecord {
                id: get_col(&r, "id")?,
                name: get_col(&r, "name")?,
                email: get_col(&r, "email")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            })),
            None => Ok(None),
        }
    }

    async fn list_users(&self, limit: usize) -> DomainResult<Vec<UserRecord>> {
        let limit = if limit == 0 { 100 } else { limit as i64 };
        let rows = sqlx::query(
            "SELECT id, name, COALESCE(email, '') AS email, created_at, updated_at FROM users ORDER BY created_at ASC, id ASC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_users", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(UserRecord {
                id: get_col(&r, "id")?,
                name: get_col(&r, "name")?,
                email: get_col(&r, "email")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }

    async fn delete_user(&self, user_id: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("delete_user", e))?;
        Ok(())
    }
}

// ============================================================================
// APIKeyRepository
// ============================================================================

fn decode_api_key(row: &sqlx::postgres::PgRow) -> DomainResult<APIKeyRecord> {
    let scopes_json: Value = get_col(row, "scopes")?;
    let ceiling_json: Value = get_col(row, "capability_ceiling")?;
    Ok(APIKeyRecord {
        id: get_col(row, "id")?,
        user_id: get_col(row, "user_id")?,
        agent_id: get_col(row, "agent_id")?,
        default_workspace_id: get_col(row, "default_workspace_id")?,
        name: get_col(row, "name")?,
        prefix: get_col(row, "prefix")?,
        hash: get_col(row, "hash")?,
        scopes: decode_json(scopes_json),
        capability_ceiling: decode_json(ceiling_json),
        expires_at: get_col(row, "expires_at")?,
        last_used_at: get_col(row, "last_used_at")?,
        revoked_at: get_col(row, "revoked_at")?,
        deleted_at: get_col(row, "deleted_at")?,
        created_at: get_col(row, "created_at")?,
        updated_at: get_col(row, "updated_at")?,
    })
}

#[async_trait]
impl APIKeyRepository for PostgresStore {
    async fn create_api_key(&self, mut record: APIKeyRecord) -> DomainResult<APIKeyRecord> {
        if record.id.is_empty() {
            record.id = Uuid::new_v4().to_string();
        }
        record.default_workspace_id =
            resolve_workspace(&record.user_id, &record.default_workspace_id);
        let scopes = serde_json::to_value(&record.scopes).unwrap_or_else(|_| json!([]));
        let ceiling =
            serde_json::to_value(&record.capability_ceiling).unwrap_or_else(|_| json!([]));

        let row = sqlx::query(
            r#"
            INSERT INTO api_keys (
                id, user_id, agent_id, default_workspace_id, name, prefix, hash,
                scopes, capability_ceiling, expires_at, last_used_at, revoked_at,
                deleted_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW(), NOW())
            RETURNING id, user_id, agent_id, default_workspace_id, name, prefix, hash,
                      scopes, capability_ceiling, expires_at, last_used_at, revoked_at,
                      deleted_at, created_at, updated_at
            "#,
        )
        .bind(&record.id)
        .bind(&record.user_id)
        .bind(&record.agent_id)
        .bind(&record.default_workspace_id)
        .bind(&record.name)
        .bind(&record.prefix)
        .bind(&record.hash)
        .bind(&scopes)
        .bind(&ceiling)
        .bind(record.expires_at)
        .bind(record.last_used_at)
        .bind(record.revoked_at)
        .bind(record.deleted_at)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_api_key", e))?;

        decode_api_key(&row)
    }

    async fn get_api_key_by_id(&self, id: &str) -> DomainResult<Option<APIKeyRecord>> {
        let row = sqlx::query(
            r#"
            SELECT id, user_id, agent_id, default_workspace_id, name, prefix, hash,
                   scopes, capability_ceiling, expires_at, last_used_at, revoked_at,
                   deleted_at, created_at, updated_at
            FROM api_keys WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_api_key_by_id", e))?;

        row.as_ref().map(decode_api_key).transpose()
    }

    async fn find_api_key_by_hash(
        &self,
        prefix: &str,
        hash: &str,
    ) -> DomainResult<Option<APIKeyRecord>> {
        let row = sqlx::query(
            r#"
            SELECT id, user_id, agent_id, default_workspace_id, name, prefix, hash,
                   scopes, capability_ceiling, expires_at, last_used_at, revoked_at,
                   deleted_at, created_at, updated_at
            FROM api_keys
            WHERE prefix = $1 AND hash = $2 AND revoked_at IS NULL AND deleted_at IS NULL
            LIMIT 1
            "#,
        )
        .bind(prefix)
        .bind(hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("find_api_key_by_hash", e))?;

        row.as_ref().map(decode_api_key).transpose()
    }

    async fn list_api_keys(&self, user_id: &str) -> DomainResult<Vec<APIKeyRecord>> {
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, agent_id, default_workspace_id, name, prefix, hash,
                   scopes, capability_ceiling, expires_at, last_used_at, revoked_at,
                   deleted_at, created_at, updated_at
            FROM api_keys
            WHERE user_id = $1 AND deleted_at IS NULL
            ORDER BY created_at DESC
            "#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_api_keys", e))?;

        rows.iter().map(decode_api_key).collect()
    }

    async fn touch_api_key(&self, id: &str, used_at: DateTime<Utc>) -> DomainResult<()> {
        sqlx::query("UPDATE api_keys SET last_used_at = $2, updated_at = $2 WHERE id = $1")
            .bind(id)
            .bind(used_at)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("touch_api_key", e))?;
        Ok(())
    }

    async fn revoke_api_key(
        &self,
        user_id: &str,
        id: &str,
        revoked_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let res = sqlx::query(
            "UPDATE api_keys SET revoked_at = $3, updated_at = $3 WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .bind(revoked_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("revoke_api_key", e))?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("api key {id} not found")));
        }
        Ok(())
    }

    async fn delete_api_key(
        &self,
        user_id: &str,
        id: &str,
        deleted_at: DateTime<Utc>,
    ) -> DomainResult<()> {
        let res = sqlx::query(
            "UPDATE api_keys SET deleted_at = $3, updated_at = $3 WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .bind(deleted_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("delete_api_key", e))?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("api key {id} not found")));
        }
        Ok(())
    }
}

// ============================================================================
// SettingsRepository
// ============================================================================

#[async_trait]
impl SettingsRepository for PostgresStore {
    async fn get_user_setting(&self, user_id: &str) -> DomainResult<Option<UserSetting>> {
        let row = sqlx::query(
            r#"
            SELECT user_id, COALESCE(chat_model, '') AS chat_model,
                   COALESCE(summary_model, '') AS summary_model,
                   COALESCE(analysis_model, '') AS analysis_model,
                   COALESCE(embedding_model, '') AS embedding_model,
                   COALESCE(embedding_base_url, '') AS embedding_base_url,
                   COALESCE(embedding_api_key_encrypted, '') AS embedding_api_key_encrypted,
                   retain_source_materials, tool_write_enabled, max_injection_tokens, updated_at
            FROM user_settings WHERE user_id = $1
            "#,
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_user_setting", e))?;

        let Some(r) = row else {
            return Ok(None);
        };
        let mut extra = HashMap::new();
        let emb_url: String = get_col(&r, "embedding_base_url")?;
        if !emb_url.is_empty() {
            extra.insert("embedding_base_url".into(), Value::String(emb_url));
        }
        let emb_key: String = get_col(&r, "embedding_api_key_encrypted")?;
        if !emb_key.is_empty() {
            extra.insert("embedding_api_key_encrypted".into(), Value::String(emb_key));
        }
        let retain: bool = get_col(&r, "retain_source_materials")?;
        extra.insert("retain_source_materials".into(), Value::Bool(retain));

        Ok(Some(UserSetting {
            user_id: get_col(&r, "user_id")?,
            chat_model: get_col(&r, "chat_model")?,
            summary_model: get_col(&r, "summary_model")?,
            analysis_model: get_col(&r, "analysis_model")?,
            embedding_model: get_col(&r, "embedding_model")?,
            tool_write_enabled: get_col(&r, "tool_write_enabled")?,
            max_injection_tokens: get_col(&r, "max_injection_tokens")?,
            extra,
            updated_at: get_col(&r, "updated_at")?,
        }))
    }

    async fn upsert_user_setting(&self, setting: UserSetting) -> DomainResult<UserSetting> {
        let id = format!("setting:{}", setting.user_id);
        let retain = retain_source_materials_from_setting(&setting);
        let emb_base_url = setting
            .extra
            .get("embedding_base_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let emb_key_enc = setting
            .extra
            .get("embedding_api_key_encrypted")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let row = sqlx::query(
            r#"
            INSERT INTO user_settings (
                id, user_id, chat_model, summary_model, analysis_model,
                embedding_model, embedding_base_url, embedding_api_key_encrypted,
                retain_source_materials, tool_write_enabled, max_injection_tokens,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
            ON CONFLICT (user_id) DO UPDATE SET
                chat_model = EXCLUDED.chat_model,
                summary_model = EXCLUDED.summary_model,
                analysis_model = EXCLUDED.analysis_model,
                embedding_model = EXCLUDED.embedding_model,
                embedding_base_url = EXCLUDED.embedding_base_url,
                embedding_api_key_encrypted = EXCLUDED.embedding_api_key_encrypted,
                retain_source_materials = EXCLUDED.retain_source_materials,
                tool_write_enabled = EXCLUDED.tool_write_enabled,
                max_injection_tokens = EXCLUDED.max_injection_tokens,
                updated_at = NOW()
            RETURNING updated_at
            "#,
        )
        .bind(&id)
        .bind(&setting.user_id)
        .bind(&setting.chat_model)
        .bind(&setting.summary_model)
        .bind(&setting.analysis_model)
        .bind(&setting.embedding_model)
        .bind(&emb_base_url)
        .bind(&emb_key_enc)
        .bind(retain)
        .bind(setting.tool_write_enabled)
        .bind(setting.max_injection_tokens)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_user_setting", e))?;

        let mut out = setting;
        out.updated_at = get_col(&row, "updated_at")?;
        Ok(out)
    }
}

// ============================================================================
// SystemConfigRepository
// ============================================================================

#[async_trait]
impl SystemConfigRepository for PostgresStore {
    async fn get_system_setting(&self, id: &str) -> DomainResult<Option<SystemSettingRecord>> {
        let id = if id.trim().is_empty() { "default" } else { id };
        let row = sqlx::query(
            r#"
            SELECT id, default_provider, internal_default_provider, vector_store_backend,
                   conversation_timeout_seconds, provider_timeout_seconds, message_threshold,
                   token_threshold, max_context_tokens, max_injection_tokens,
                   memory_relation_max_hops, memory_relation_hop_decay_lambda,
                   memory_relation_hop_decay_exponent, rerank_model,
                   rerank_candidate_multiplier, rerank_min_candidates, rerank_max_candidates,
                   rate_limit_rps, rate_limit_burst, cache_ttl_seconds,
                   cors_allowed_origins, session_cookie_cross_site,
                   multimodal_enabled, multimodal_storage_backend,
                   multimodal_storage_local_root, multimodal_storage_bucket,
                   multimodal_extract_image_model, multimodal_extract_audio_model,
                   multimodal_extract_video_model, multimodal_extract_file_model,
                   multimodal_audio_transcription_enabled, multimodal_video_frame_sampling_enabled,
                   multimodal_max_asset_bytes, multimodal_allowed_mime_types,
                   created_at, updated_at
            FROM system_settings WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_system_setting", e))?;

        let Some(r) = row else {
            return Ok(None);
        };
        let cors_raw: Option<Value> = get_col(&r, "cors_allowed_origins")?;
        let mimes_raw: Option<Value> = get_col(&r, "multimodal_allowed_mime_types")?;

        Ok(Some(SystemSettingRecord {
            id: get_col(&r, "id")?,
            default_provider: get_col(&r, "default_provider")?,
            internal_default_provider: get_col(&r, "internal_default_provider")?,
            vector_store_backend: get_col(&r, "vector_store_backend")?,
            conversation_timeout_seconds: get_col(&r, "conversation_timeout_seconds")?,
            provider_timeout_seconds: get_col(&r, "provider_timeout_seconds")?,
            message_threshold: get_col(&r, "message_threshold")?,
            token_threshold: get_col(&r, "token_threshold")?,
            max_context_tokens: get_col(&r, "max_context_tokens")?,
            max_injection_tokens: get_col(&r, "max_injection_tokens")?,
            memory_relation_max_hops: get_col(&r, "memory_relation_max_hops")?,
            memory_relation_hop_decay_lambda: get_col(&r, "memory_relation_hop_decay_lambda")?,
            memory_relation_hop_decay_exponent: get_col(&r, "memory_relation_hop_decay_exponent")?,
            rerank_model: get_col(&r, "rerank_model")?,
            rerank_candidate_multiplier: get_col(&r, "rerank_candidate_multiplier")?,
            rerank_min_candidates: get_col(&r, "rerank_min_candidates")?,
            rerank_max_candidates: get_col(&r, "rerank_max_candidates")?,
            rate_limit_rps: get_col(&r, "rate_limit_rps")?,
            rate_limit_burst: get_col(&r, "rate_limit_burst")?,
            cache_ttl_seconds: get_col(&r, "cache_ttl_seconds")?,
            cors_allowed_origins: cors_raw.map(decode_json),
            session_cookie_cross_site: get_col(&r, "session_cookie_cross_site")?,
            multimodal_enabled: get_col(&r, "multimodal_enabled")?,
            multimodal_storage_backend: get_col(&r, "multimodal_storage_backend")?,
            multimodal_storage_local_root: get_col(&r, "multimodal_storage_local_root")?,
            multimodal_storage_bucket: get_col(&r, "multimodal_storage_bucket")?,
            multimodal_extract_image_model: get_col(&r, "multimodal_extract_image_model")?,
            multimodal_extract_audio_model: get_col(&r, "multimodal_extract_audio_model")?,
            multimodal_extract_video_model: get_col(&r, "multimodal_extract_video_model")?,
            multimodal_extract_file_model: get_col(&r, "multimodal_extract_file_model")?,
            multimodal_audio_transcription_enabled: get_col(
                &r,
                "multimodal_audio_transcription_enabled",
            )?,
            multimodal_video_frame_sampling_enabled: get_col(
                &r,
                "multimodal_video_frame_sampling_enabled",
            )?,
            multimodal_max_asset_bytes: get_col(&r, "multimodal_max_asset_bytes")?,
            multimodal_allowed_mime_types: mimes_raw.map(decode_json),
            created_at: get_col(&r, "created_at")?,
            updated_at: get_col(&r, "updated_at")?,
        }))
    }

    async fn upsert_system_setting(
        &self,
        mut setting: SystemSettingRecord,
    ) -> DomainResult<SystemSettingRecord> {
        if setting.id.trim().is_empty() {
            setting.id = "default".into();
        }
        let cors_json = setting
            .cors_allowed_origins
            .as_ref()
            .and_then(|v| serde_json::to_value(v).ok());
        let mimes_json = setting
            .multimodal_allowed_mime_types
            .as_ref()
            .and_then(|v| serde_json::to_value(v).ok());

        let row = sqlx::query(
            r#"
            INSERT INTO system_settings (
                id, default_provider, internal_default_provider, vector_store_backend,
                conversation_timeout_seconds, provider_timeout_seconds, message_threshold,
                token_threshold, max_context_tokens, max_injection_tokens,
                memory_relation_max_hops, memory_relation_hop_decay_lambda,
                memory_relation_hop_decay_exponent, rerank_model,
                rerank_candidate_multiplier, rerank_min_candidates, rerank_max_candidates,
                rate_limit_rps, rate_limit_burst, cache_ttl_seconds,
                cors_allowed_origins, session_cookie_cross_site,
                multimodal_enabled, multimodal_storage_backend,
                multimodal_storage_local_root, multimodal_storage_bucket,
                multimodal_extract_image_model, multimodal_extract_audio_model,
                multimodal_extract_video_model, multimodal_extract_file_model,
                multimodal_audio_transcription_enabled, multimodal_video_frame_sampling_enabled,
                multimodal_max_asset_bytes, multimodal_allowed_mime_types,
                created_at, updated_at
            )
            VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32,
                $33, $34, NOW(), NOW()
            )
            ON CONFLICT (id) DO UPDATE SET
                default_provider = EXCLUDED.default_provider,
                internal_default_provider = EXCLUDED.internal_default_provider,
                vector_store_backend = EXCLUDED.vector_store_backend,
                conversation_timeout_seconds = EXCLUDED.conversation_timeout_seconds,
                provider_timeout_seconds = EXCLUDED.provider_timeout_seconds,
                message_threshold = EXCLUDED.message_threshold,
                token_threshold = EXCLUDED.token_threshold,
                max_context_tokens = EXCLUDED.max_context_tokens,
                max_injection_tokens = EXCLUDED.max_injection_tokens,
                memory_relation_max_hops = EXCLUDED.memory_relation_max_hops,
                memory_relation_hop_decay_lambda = EXCLUDED.memory_relation_hop_decay_lambda,
                memory_relation_hop_decay_exponent = EXCLUDED.memory_relation_hop_decay_exponent,
                rerank_model = EXCLUDED.rerank_model,
                rerank_candidate_multiplier = EXCLUDED.rerank_candidate_multiplier,
                rerank_min_candidates = EXCLUDED.rerank_min_candidates,
                rerank_max_candidates = EXCLUDED.rerank_max_candidates,
                rate_limit_rps = EXCLUDED.rate_limit_rps,
                rate_limit_burst = EXCLUDED.rate_limit_burst,
                cache_ttl_seconds = EXCLUDED.cache_ttl_seconds,
                cors_allowed_origins = EXCLUDED.cors_allowed_origins,
                session_cookie_cross_site = EXCLUDED.session_cookie_cross_site,
                multimodal_enabled = EXCLUDED.multimodal_enabled,
                multimodal_storage_backend = EXCLUDED.multimodal_storage_backend,
                multimodal_storage_local_root = EXCLUDED.multimodal_storage_local_root,
                multimodal_storage_bucket = EXCLUDED.multimodal_storage_bucket,
                multimodal_extract_image_model = EXCLUDED.multimodal_extract_image_model,
                multimodal_extract_audio_model = EXCLUDED.multimodal_extract_audio_model,
                multimodal_extract_video_model = EXCLUDED.multimodal_extract_video_model,
                multimodal_extract_file_model = EXCLUDED.multimodal_extract_file_model,
                multimodal_audio_transcription_enabled = EXCLUDED.multimodal_audio_transcription_enabled,
                multimodal_video_frame_sampling_enabled = EXCLUDED.multimodal_video_frame_sampling_enabled,
                multimodal_max_asset_bytes = EXCLUDED.multimodal_max_asset_bytes,
                multimodal_allowed_mime_types = EXCLUDED.multimodal_allowed_mime_types,
                updated_at = NOW()
            RETURNING created_at, updated_at
            "#,
        )
        .bind(&setting.id)
        .bind(&setting.default_provider)
        .bind(&setting.internal_default_provider)
        .bind(&setting.vector_store_backend)
        .bind(setting.conversation_timeout_seconds)
        .bind(setting.provider_timeout_seconds)
        .bind(setting.message_threshold)
        .bind(setting.token_threshold)
        .bind(setting.max_context_tokens)
        .bind(setting.max_injection_tokens)
        .bind(setting.memory_relation_max_hops)
        .bind(setting.memory_relation_hop_decay_lambda)
        .bind(setting.memory_relation_hop_decay_exponent)
        .bind(&setting.rerank_model)
        .bind(setting.rerank_candidate_multiplier)
        .bind(setting.rerank_min_candidates)
        .bind(setting.rerank_max_candidates)
        .bind(setting.rate_limit_rps)
        .bind(setting.rate_limit_burst)
        .bind(setting.cache_ttl_seconds)
        .bind(&cors_json)
        .bind(setting.session_cookie_cross_site)
        .bind(setting.multimodal_enabled)
        .bind(&setting.multimodal_storage_backend)
        .bind(&setting.multimodal_storage_local_root)
        .bind(&setting.multimodal_storage_bucket)
        .bind(&setting.multimodal_extract_image_model)
        .bind(&setting.multimodal_extract_audio_model)
        .bind(&setting.multimodal_extract_video_model)
        .bind(&setting.multimodal_extract_file_model)
        .bind(setting.multimodal_audio_transcription_enabled)
        .bind(setting.multimodal_video_frame_sampling_enabled)
        .bind(setting.multimodal_max_asset_bytes)
        .bind(&mimes_json)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_system_setting", e))?;

        setting.created_at = get_col(&row, "created_at")?;
        setting.updated_at = get_col(&row, "updated_at")?;
        Ok(setting)
    }
}

// ============================================================================
// ProviderConfigRepository (`provider_credentials` with `(scope, provider)` PK)
// ============================================================================

#[async_trait]
impl ProviderConfigRepository for PostgresStore {
    async fn get_provider_credential(
        &self,
        scope: &str,
        provider: &str,
    ) -> DomainResult<Option<ProviderCredentialRecord>> {
        let row = sqlx::query(
            r#"
            SELECT scope, provider, COALESCE(encrypted_api_key, '') AS encrypted_api_key,
                   COALESCE(base_url, '') AS base_url, created_at, updated_at
            FROM provider_credentials
            WHERE scope = $1 AND provider = $2
            "#,
        )
        .bind(scope)
        .bind(provider)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_provider_credential", e))?;

        match row {
            Some(r) => Ok(Some(ProviderCredentialRecord {
                scope: get_col(&r, "scope")?,
                provider: get_col(&r, "provider")?,
                encrypted_api_key: get_col(&r, "encrypted_api_key")?,
                base_url: get_col(&r, "base_url")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            })),
            None => Ok(None),
        }
    }

    async fn list_provider_credentials(
        &self,
        scope: Option<&str>,
    ) -> DomainResult<Vec<ProviderCredentialRecord>> {
        let rows = if let Some(scope) = scope {
            sqlx::query(
                r#"
                SELECT scope, provider, COALESCE(encrypted_api_key, '') AS encrypted_api_key,
                       COALESCE(base_url, '') AS base_url, created_at, updated_at
                FROM provider_credentials
                WHERE scope = $1
                ORDER BY scope ASC, provider ASC
                "#,
            )
            .bind(scope)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_provider_credentials", e))?
        } else {
            sqlx::query(
                r#"
                SELECT scope, provider, COALESCE(encrypted_api_key, '') AS encrypted_api_key,
                       COALESCE(base_url, '') AS base_url, created_at, updated_at
                FROM provider_credentials
                ORDER BY scope ASC, provider ASC
                "#,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_provider_credentials", e))?
        };

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(ProviderCredentialRecord {
                scope: get_col(&r, "scope")?,
                provider: get_col(&r, "provider")?,
                encrypted_api_key: get_col(&r, "encrypted_api_key")?,
                base_url: get_col(&r, "base_url")?,
                created_at: get_col(&r, "created_at")?,
                updated_at: get_col(&r, "updated_at")?,
            });
        }
        Ok(out)
    }

    async fn upsert_provider_credential(
        &self,
        mut record: ProviderCredentialRecord,
    ) -> DomainResult<ProviderCredentialRecord> {
        let row = sqlx::query(
            r#"
            INSERT INTO provider_credentials (scope, provider, encrypted_api_key, base_url, created_at, updated_at)
            VALUES ($1, $2, $3, $4, NOW(), NOW())
            ON CONFLICT (scope, provider) DO UPDATE SET
                encrypted_api_key = EXCLUDED.encrypted_api_key,
                base_url = EXCLUDED.base_url,
                updated_at = NOW()
            RETURNING created_at, updated_at
            "#,
        )
        .bind(&record.scope)
        .bind(&record.provider)
        .bind(&record.encrypted_api_key)
        .bind(&record.base_url)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_provider_credential", e))?;

        record.created_at = get_col(&row, "created_at")?;
        record.updated_at = get_col(&row, "updated_at")?;
        Ok(record)
    }

    async fn delete_provider_credential(&self, scope: &str, provider: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM provider_credentials WHERE scope = $1 AND provider = $2")
            .bind(scope)
            .bind(provider)
            .execute(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("delete_provider_credential", e))?;
        Ok(())
    }
}

// ============================================================================
// AuditRepository
// ============================================================================

#[async_trait]
impl AuditRepository for PostgresStore {
    async fn append_audit_event(&self, mut event: AuditEvent) -> DomainResult<()> {
        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        let payload = serde_json::to_value(&event.payload).unwrap_or_else(|_| json!({}));
        sqlx::query(
            r#"
            INSERT INTO audit_events (id, actor_type, actor_id, action, target_type, target_id, payload, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), NOW())
            "#,
        )
        .bind(&event.id)
        .bind(&event.actor_type)
        .bind(&event.actor_id)
        .bind(&event.action)
        .bind(&event.target_type)
        .bind(&event.target_id)
        .bind(&payload)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("append_audit_event", e))?;
        Ok(())
    }

    async fn list_audit_events(
        &self,
        actor_id: Option<&str>,
        limit: usize,
    ) -> DomainResult<Vec<AuditEvent>> {
        let limit = if limit == 0 { 100 } else { limit as i64 };
        let rows = if let Some(actor) = actor_id {
            sqlx::query(
                r#"
                SELECT id, actor_type, actor_id, action, target_type, target_id, payload, created_at
                FROM audit_events
                WHERE actor_id = $1
                ORDER BY created_at DESC
                LIMIT $2
                "#,
            )
            .bind(actor)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_audit_events", e))?
        } else {
            sqlx::query(
                r#"
                SELECT id, actor_type, actor_id, action, target_type, target_id, payload, created_at
                FROM audit_events
                ORDER BY created_at DESC
                LIMIT $1
                "#,
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_sqlx_err("list_audit_events", e))?
        };

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let payload: Value = get_col(&r, "payload")?;
            out.push(AuditEvent {
                id: get_col(&r, "id")?,
                actor_type: get_col(&r, "actor_type")?,
                actor_id: get_col(&r, "actor_id")?,
                action: get_col(&r, "action")?,
                target_type: get_col(&r, "target_type")?,
                target_id: get_col(&r, "target_id")?,
                payload: decode_json_map(payload),
                created_at: get_col(&r, "created_at")?,
            });
        }
        Ok(out)
    }
}

// ============================================================================
// OutboxRepository
// ============================================================================

#[async_trait]
impl OutboxRepository for PostgresStore {
    async fn enqueue(&self, mut event: OutboxEvent) -> DomainResult<()> {
        if event.id.is_empty() {
            event.id = Uuid::new_v4().to_string();
        }
        if event.status.is_empty() {
            event.status = "pending".into();
        }
        let available = if event.available_at.timestamp() == 0 {
            Utc::now()
        } else {
            event.available_at
        };
        let payload = serde_json::to_value(&event.payload).unwrap_or_else(|_| json!({}));

        sqlx::query(
            r#"
            INSERT INTO outbox_events (
                id, user_id, event_type, aggregate_type, aggregate_id, payload,
                status, available_at, processed_at, retry_count, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW())
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(&event.id)
        .bind(&event.user_id)
        .bind(&event.event_type)
        .bind(&event.aggregate_type)
        .bind(&event.aggregate_id)
        .bind(&payload)
        .bind(&event.status)
        .bind(available)
        .bind(event.processed_at)
        .bind(event.retry_count)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("outbox enqueue", e))?;
        Ok(())
    }

    async fn pending(&self, now: DateTime<Utc>, limit: usize) -> DomainResult<Vec<OutboxEvent>> {
        let limit = if limit == 0 { 50 } else { limit as i64 };
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, event_type, aggregate_type, aggregate_id, payload,
                   status, available_at, processed_at, retry_count, created_at
            FROM outbox_events
            WHERE status = 'pending' AND processed_at IS NULL AND available_at <= $1
            ORDER BY available_at ASC, id ASC
            LIMIT $2
            "#,
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("outbox pending", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let payload: Value = get_col(&r, "payload")?;
            out.push(OutboxEvent {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                event_type: get_col(&r, "event_type")?,
                aggregate_type: get_col(&r, "aggregate_type")?,
                aggregate_id: get_col(&r, "aggregate_id")?,
                payload: decode_json_map(payload),
                status: get_col(&r, "status")?,
                available_at: get_col(&r, "available_at")?,
                processed_at: get_col(&r, "processed_at")?,
                retry_count: get_col(&r, "retry_count")?,
                created_at: get_col(&r, "created_at")?,
            });
        }
        Ok(out)
    }

    async fn mark_processed(&self, id: &str, processed_at: DateTime<Utc>) -> DomainResult<()> {
        sqlx::query(
            "UPDATE outbox_events SET status = 'processed', processed_at = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(processed_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("outbox mark_processed", e))?;
        Ok(())
    }

    async fn mark_failed(&self, id: &str, next_available_at: DateTime<Utc>) -> DomainResult<()> {
        sqlx::query(
            "UPDATE outbox_events SET retry_count = retry_count + 1, available_at = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(next_available_at)
        .execute(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("outbox mark_failed", e))?;
        Ok(())
    }
}
