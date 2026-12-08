//! Multimodal asset storage, MIME/size validation, message part indexing, and
//! [`InputPreparer`] hydration of stored `blob_id` media blocks for upstream providers.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::Utc;
use memstation_config::MultimodalConfig;
use memstation_domain::{
    ContentBlockType, DomainError, DomainResult, MessagePart, UnifiedRequest, personal_workspace_id,
};
use memstation_provider::InputPreparer;
use memstation_store::{BlobObject, BlobStore, MediaRepository};
use parking_lot::RwLock;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Manages multimodal uploads, blob lifecycle, and request media hydration.
pub struct MultimodalService {
    repo: Arc<dyn MediaRepository>,
    blobs: RwLock<Option<Arc<dyn BlobStore>>>,
    cfg: RwLock<MultimodalConfig>,
}

impl MultimodalService {
    pub fn new(
        repo: Arc<dyn MediaRepository>,
        blobs: Option<Arc<dyn BlobStore>>,
        cfg: MultimodalConfig,
    ) -> Self {
        Self {
            repo,
            blobs: RwLock::new(blobs),
            cfg: RwLock::new(cfg),
        }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.read().enabled
    }

    pub fn snapshot(&self) -> MultimodalConfig {
        self.cfg.read().clone()
    }

    pub fn update_runtime(&self, cfg: MultimodalConfig, blobs: Option<Arc<dyn BlobStore>>) {
        *self.cfg.write() = cfg;
        if blobs.is_some() {
            *self.blobs.write() = blobs;
        }
    }

    pub fn update_config(&self, cfg: MultimodalConfig) {
        *self.cfg.write() = cfg;
    }

    /// Validates MIME type and byte budget, writes payload to [`BlobStore`], and records metadata.
    pub async fn save_upload(
        &self,
        user_id: &str,
        workspace_id: &str,
        filename: &str,
        mime_type: &str,
        data: &[u8],
        metadata: HashMap<String, Value>,
    ) -> DomainResult<BlobObject> {
        let cfg = self.cfg.read().clone();
        if !cfg.enabled {
            return Err(DomainError::Unavailable(
                "multimodal storage is disabled".into(),
            ));
        }
        let blobs = self.blobs.read().clone().ok_or_else(|| {
            DomainError::Unavailable("multimodal blob store is not configured".into())
        })?;

        let filename = {
            let trimmed = filename.trim();
            if trimmed.is_empty() {
                "upload.bin".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let mime = normalize_mime_type(mime_type, &filename);
        if !mime_allowed(&cfg, &mime) {
            return Err(DomainError::Validation(format!(
                "mime type {mime:?} is not allowed"
            )));
        }
        if cfg.max_asset_bytes > 0 && data.len() as i64 > cfg.max_asset_bytes {
            return Err(DomainError::Validation(format!(
                "asset exceeds max size of {} bytes",
                cfg.max_asset_bytes
            )));
        }

        let ws = effective_ws(user_id, workspace_id);
        let now = Utc::now();
        let sha = hex::encode(Sha256::digest(data));
        let blob_id = format!("blob:{}", Uuid::new_v4());
        let storage_key = format!("{user_id}/{blob_id}");
        let backend = if cfg.storage_backend.trim().is_empty() {
            "local".to_string()
        } else {
            cfg.storage_backend.clone()
        };

        let blob = BlobObject {
            blob_id,
            user_id: user_id.to_string(),
            workspace_id: ws,
            partition_id: String::new(),
            source_kind: "upload".into(),
            storage_backend: backend,
            storage_key,
            mime_type: mime,
            sha256: sha,
            size_bytes: data.len() as i64,
            original_filename: filename,
            metadata,
            deleted_at: None,
            created_at: now,
            updated_at: now,
        };

        let stored = blobs.put(blob, data).await?;
        if let Err(err) = self.repo.put_blob_meta(stored.clone()).await {
            let _ = blobs.delete(&stored).await;
            return Err(err);
        }
        Ok(stored)
    }

    pub async fn get_blob(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<BlobObject> {
        let ws = effective_ws(user_id, workspace_id);
        let blob = self
            .repo
            .get_blob_meta(user_id, &ws, blob_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("blob not found: {blob_id}")))?;
        if blob.deleted_at.is_some() {
            return Err(DomainError::NotFound(format!("blob deleted: {blob_id}")));
        }
        Ok(blob)
    }

    pub async fn read_blob(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<(BlobObject, Vec<u8>)> {
        let blob = self.get_blob(user_id, workspace_id, blob_id).await?;
        let blobs = self.blobs.read().clone().ok_or_else(|| {
            DomainError::Unavailable("multimodal blob store is not configured".into())
        })?;
        let data = blobs.get(&blob).await?;
        Ok((blob, data))
    }

    pub async fn delete_blob(
        &self,
        user_id: &str,
        workspace_id: &str,
        blob_id: &str,
    ) -> DomainResult<()> {
        let ws = effective_ws(user_id, workspace_id);
        let blob = self
            .repo
            .get_blob_meta(user_id, &ws, blob_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("blob not found: {blob_id}")))?;
        self.repo
            .delete_blob_meta(user_id, &ws, blob_id, Utc::now())
            .await?;
        let blobs = self.blobs.read().clone();
        if let Some(blobs) = blobs {
            blobs.delete(&blob).await?;
        }
        Ok(())
    }

    pub async fn list_blobs(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<BlobObject>> {
        let ws = effective_ws(user_id, workspace_id);
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.repo.list_blobs(user_id, &ws, limit).await
    }

    pub async fn list_message_parts(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> DomainResult<Vec<MessagePart>> {
        let ws = effective_ws(user_id, workspace_id);
        self.repo
            .list_message_parts(user_id, &ws, conversation_id)
            .await
    }
}

#[async_trait]
impl InputPreparer for MultimodalService {
    async fn prepare(&self, mut req: UnifiedRequest) -> Result<UnifiedRequest, DomainError> {
        if !self.enabled() {
            return Ok(req);
        }
        let ws = effective_ws(&req.user_id, &req.workspace_id);
        for msg in &mut req.messages {
            for block in &mut msg.blocks {
                if block.blob_id.trim().is_empty() || !block.source_url.trim().is_empty() {
                    continue;
                }
                if matches!(
                    block.block_type,
                    ContentBlockType::Image
                        | ContentBlockType::Audio
                        | ContentBlockType::Video
                        | ContentBlockType::File
                ) {
                    let (blob, bytes) = self.read_blob(&req.user_id, &ws, &block.blob_id).await?;
                    let b64 = BASE64_STANDARD.encode(&bytes);
                    block.mime_type = blob.mime_type.clone();
                    block.size_bytes = blob.size_bytes;
                    block.sha256 = blob.sha256;
                    if block.filename.is_empty() {
                        block.filename = blob.original_filename;
                    }
                    block.source_url = format!("data:{};base64,{b64}", blob.mime_type);
                }
            }
        }
        Ok(req)
    }
}

fn effective_ws(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id.trim())
    } else {
        String::new()
    }
}

fn normalize_mime_type(raw: &str, filename: &str) -> String {
    let cleaned = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !cleaned.is_empty() {
        return cleaned;
    }
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn mime_allowed(cfg: &MultimodalConfig, mime: &str) -> bool {
    if cfg.allowed_mime_types.is_empty() {
        return true;
    }
    cfg.allowed_mime_types
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(mime))
}
