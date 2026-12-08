use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use memstation_config::{MultimodalConfig, constant_time_eq};
use memstation_domain::{DomainError, DomainResult, access_id, personal_workspace_id};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::models::BlobObject;
use crate::traits::BlobStore;

/// Local filesystem blob store with strict path-traversal defense, atomic writes, and SHA-256 verification.
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> DomainResult<Self> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err(DomainError::Validation(
                "blob storage root directory is required".into(),
            ));
        }
        std::fs::create_dir_all(&root).map_err(|e| {
            DomainError::Internal(format!(
                "failed to create blob root {}: {e}",
                root.display()
            ))
        })?;
        let canonical = std::fs::canonicalize(&root).map_err(|e| {
            DomainError::Internal(format!(
                "failed to canonicalize blob root {}: {e}",
                root.display()
            ))
        })?;
        Ok(Self { root: canonical })
    }

    pub fn from_config(cfg: &MultimodalConfig) -> DomainResult<Self> {
        let backend = cfg.storage_backend.trim().to_ascii_lowercase();
        match backend.as_str() {
            "" | "local" => {
                let root = if cfg.storage_local_root.trim().is_empty() {
                    "./data/blobs"
                } else {
                    cfg.storage_local_root.trim()
                };
                Self::new(root)
            }
            other => Err(DomainError::Validation(format!(
                "unsupported blob storage backend: {other}"
            ))),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compute the deterministic scoped storage key for a `BlobObject` matching Go's `v3` layout.
    pub fn scoped_key(blob: &BlobObject) -> DomainResult<String> {
        if blob.blob_id.trim().is_empty() {
            return Err(DomainError::Validation("blob_id is required".into()));
        }
        let workspace = if blob.workspace_id.trim().is_empty() {
            if blob.user_id.trim().is_empty() {
                return Err(DomainError::Validation(
                    "blob workspace_id or user_id is required".into(),
                ));
            }
            personal_workspace_id(&blob.user_id)
        } else {
            blob.workspace_id.trim().to_string()
        };
        let ws_seg = sanitize_segment(&workspace)?;
        let part_seg = access_id("partition", &blob.partition_id);
        let blob_seg = access_id("blob", &blob.blob_id);
        Ok(format!("v3/{ws_seg}/{part_seg}/{blob_seg}/content"))
    }

    /// Validate a relative storage key and resolve it safely underneath `self.root`.
    fn resolve_safe_path(&self, key: &str) -> DomainResult<PathBuf> {
        validate_relative_key(key)?;
        let candidate = self.root.join(key);
        if !candidate.starts_with(&self.root) {
            return Err(DomainError::AccessDenied);
        }
        // Check that no existing ancestor within `root` is a symlink escaping `root`.
        let mut cursor = PathBuf::from(&self.root);
        for component in Path::new(key).components() {
            let Component::Normal(part) = component else {
                return Err(DomainError::AccessDenied);
            };
            cursor.push(part);
            if let Ok(meta) = std::fs::symlink_metadata(&cursor)
                && meta.file_type().is_symlink()
            {
                return Err(DomainError::AccessDenied);
            }
        }
        Ok(candidate)
    }

    fn effective_key(&self, blob: &BlobObject) -> DomainResult<String> {
        let expected = Self::scoped_key(blob)?;
        if blob.storage_key.is_empty() {
            Ok(expected)
        } else {
            validate_relative_key(&blob.storage_key)?;
            Ok(blob.storage_key.clone())
        }
    }
}

fn sanitize_segment(segment: &str) -> DomainResult<String> {
    let trimmed = segment.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
    {
        return Err(DomainError::AccessDenied);
    }
    Ok(trimmed.to_string())
}

/// Strictly validate that `key` is a normalized relative path with no traversal or escape components.
pub fn validate_relative_key(key: &str) -> DomainResult<()> {
    if key.is_empty() || key.contains('\0') || key.contains('\\') {
        return Err(DomainError::AccessDenied);
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(DomainError::AccessDenied);
    }
    let path = Path::new(key);
    let mut normalized_parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return Err(DomainError::AccessDenied);
                };
                if s.is_empty() || s == "." || s == ".." {
                    return Err(DomainError::AccessDenied);
                }
                normalized_parts.push(s);
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(DomainError::AccessDenied);
            }
        }
    }
    if normalized_parts.is_empty() || normalized_parts.join("/") != key {
        return Err(DomainError::AccessDenied);
    }
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn put(&self, mut blob: BlobObject, data: &[u8]) -> DomainResult<BlobObject> {
        if blob.deleted_at.is_some() {
            return Err(DomainError::AccessDenied);
        }
        if blob.workspace_id.trim().is_empty() && !blob.user_id.trim().is_empty() {
            blob.workspace_id = personal_workspace_id(&blob.user_id);
        }
        let key = self.effective_key(&blob)?;
        let target = self.resolve_safe_path(&key)?;

        let actual_sha = sha256_hex(data);
        if !blob.sha256.trim().is_empty() {
            let expected_sha = blob.sha256.trim().to_ascii_lowercase();
            if !constant_time_eq(expected_sha.as_bytes(), actual_sha.as_bytes()) {
                return Err(DomainError::Validation(format!(
                    "blob sha256 mismatch: expected {expected_sha}, got {actual_sha}"
                )));
            }
        }

        let parent = target.parent().ok_or(DomainError::AccessDenied)?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            DomainError::Internal(format!("create blob parent dir {}: {e}", parent.display()))
        })?;

        let temp_path = parent.join(format!(".upload-{}", Uuid::new_v4()));
        let write_result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await
                .map_err(|e| DomainError::Internal(format!("create temp blob file: {e}")))?;
            tokio::io::AsyncWriteExt::write_all(&mut file, data)
                .await
                .map_err(|e| DomainError::Internal(format!("write temp blob file: {e}")))?;
            file.sync_all()
                .await
                .map_err(|e| DomainError::Internal(format!("sync temp blob file: {e}")))?;
            drop(file);
            tokio::fs::rename(&temp_path, &target)
                .await
                .map_err(|e| DomainError::Internal(format!("publish blob file: {e}")))?;
            Ok::<(), DomainError>(())
        }
        .await;

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(err);
        }

        blob.storage_backend = "local".into();
        blob.storage_key = key;
        blob.sha256 = actual_sha;
        blob.size_bytes = data.len() as i64;
        Ok(blob)
    }

    async fn get(&self, blob: &BlobObject) -> DomainResult<Vec<u8>> {
        if blob.deleted_at.is_some() {
            return Err(DomainError::NotFound(format!(
                "blob {} has been deleted",
                blob.blob_id
            )));
        }
        let key = self.effective_key(blob)?;
        let target = self.resolve_safe_path(&key)?;

        let bytes = tokio::fs::read(&target).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(format!("blob not found: {}", blob.blob_id))
            } else {
                DomainError::Internal(format!("read blob {}: {e}", blob.blob_id))
            }
        })?;

        if !blob.sha256.trim().is_empty() {
            let actual = sha256_hex(&bytes);
            let expected = blob.sha256.trim().to_ascii_lowercase();
            if !constant_time_eq(expected.as_bytes(), actual.as_bytes()) {
                return Err(DomainError::Internal(format!(
                    "blob {} checksum verification failed",
                    blob.blob_id
                )));
            }
        }

        Ok(bytes)
    }

    async fn delete(&self, blob: &BlobObject) -> DomainResult<()> {
        let key = self.effective_key(blob)?;
        let target = self.resolve_safe_path(&key)?;

        match tokio::fs::remove_file(&target).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(DomainError::Internal(format!(
                "delete blob {}: {e}",
                blob.blob_id
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("memstation-blob-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn put_get_delete_roundtrip_and_sha256_verification() {
        let root = temp_dir("roundtrip");
        let store = LocalBlobStore::new(&root).unwrap();

        let blob = BlobObject {
            blob_id: "blob-1".into(),
            user_id: "u1".into(),
            workspace_id: "ws-1".into(),
            mime_type: "text/plain".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            ..Default::default()
        };
        let payload = b"hello memstation blob payload";
        let stored = store.put(blob, payload).await.unwrap();
        assert_eq!(stored.size_bytes, payload.len() as i64);
        assert_eq!(stored.sha256.len(), 64);
        assert!(stored.storage_key.starts_with("v3/ws-1/"));

        let loaded = store.get(&stored).await.unwrap();
        assert_eq!(loaded, payload);

        // Corrupt on-disk bytes and confirm SHA-256 check catches it.
        let disk_path = store.root().join(&stored.storage_key);
        std::fs::write(&disk_path, b"corrupted bytes").unwrap();
        let err = store.get(&stored).await.unwrap_err();
        assert!(matches!(err, DomainError::Internal(_)));

        // Delete removes file cleanly and is idempotent.
        store.delete(&stored).await.unwrap();
        store.delete(&stored).await.unwrap();
        let missing = store.get(&stored).await.unwrap_err();
        assert!(matches!(missing, DomainError::NotFound(_)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_bad_sha256() {
        let root = temp_dir("security");
        let store = LocalBlobStore::new(&root).unwrap();

        for bad_key in [
            "../escape.txt",
            "v3/../../etc/passwd",
            "/etc/passwd",
            "v3/./foo",
            "v3\\win\\path",
            "v3/foo//bar",
            "v3/bad\0key",
        ] {
            let bad_blob = BlobObject {
                blob_id: "b1".into(),
                user_id: "u1".into(),
                workspace_id: "ws1".into(),
                storage_key: bad_key.into(),
                ..Default::default()
            };
            assert!(
                matches!(
                    store.put(bad_blob.clone(), b"x").await,
                    Err(DomainError::AccessDenied)
                ),
                "expected AccessDenied for key {bad_key:?}"
            );
            assert!(
                matches!(store.get(&bad_blob).await, Err(DomainError::AccessDenied)),
                "expected AccessDenied on get for key {bad_key:?}"
            );
            assert!(
                matches!(
                    store.delete(&bad_blob).await,
                    Err(DomainError::AccessDenied)
                ),
                "expected AccessDenied on delete for key {bad_key:?}"
            );
        }

        // Bad workspace_id traversal.
        let bad_ws = BlobObject {
            blob_id: "b1".into(),
            user_id: "u1".into(),
            workspace_id: "../escape".into(),
            ..Default::default()
        };
        assert!(matches!(
            store.put(bad_ws, b"data").await,
            Err(DomainError::AccessDenied)
        ));

        // Mismatched caller sha256.
        let bad_sha = BlobObject {
            blob_id: "b2".into(),
            user_id: "u1".into(),
            workspace_id: "ws1".into(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".into(),
            ..Default::default()
        };
        assert!(matches!(
            store.put(bad_sha, b"actual content").await,
            Err(DomainError::Validation(_))
        ));

        // Symlink escape inside root is rejected.
        #[cfg(unix)]
        {
            let outside = temp_dir("outside");
            std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
            std::os::unix::fs::symlink(&outside, store.root().join("linkdir")).unwrap();
            let sym_blob = BlobObject {
                blob_id: "sym-1".into(),
                user_id: "u1".into(),
                workspace_id: "ws1".into(),
                storage_key: "linkdir/secret.txt".into(),
                ..Default::default()
            };
            assert!(matches!(
                store.get(&sym_blob).await,
                Err(DomainError::AccessDenied)
            ));
            let _ = std::fs::remove_dir_all(&outside);
        }

        // Deleted blob is rejected on put and get.
        let deleted = BlobObject {
            blob_id: "del-1".into(),
            user_id: "u1".into(),
            workspace_id: "ws1".into(),
            deleted_at: Some(Utc::now()),
            ..Default::default()
        };
        assert!(matches!(
            store.put(deleted.clone(), b"abc").await,
            Err(DomainError::AccessDenied)
        ));
        assert!(matches!(
            store.get(&deleted).await,
            Err(DomainError::NotFound(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
