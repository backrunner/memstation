use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use memstation_config::constant_time_eq;
use memstation_domain::{DomainError, DomainResult};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::models::{DeletionEntry, DeletionIntent};
use crate::traits::DeletionJournal;

type HmacSha256 = Hmac<Sha256>;

const JOURNAL_DOMAIN_PREFIX: &[u8] = b"memstation/deletion-journal/v1\x00";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalHeader {
    version: u32,
    deployment_id: String,
    mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalLine {
    sequence: i64,
    previous: String,
    digest: String,
    intent: DeletionIntent,
}

/// Append-only HMAC-SHA256 hash-chained deletion journal stored as newline-delimited JSON.
pub struct FileDeletionJournal {
    path: PathBuf,
    key: [u8; 32],
    guard: Mutex<()>,
}

impl FileDeletionJournal {
    pub fn new(path: impl Into<PathBuf>, secret: &str) -> DomainResult<Self> {
        let path = path.into();
        if path.as_os_str().is_empty() || secret.trim().is_empty() {
            return Err(DomainError::Validation(
                "deletion journal path and secret are required".into(),
            ));
        }
        let mut hasher = Sha256::new();
        hasher.update(JOURNAL_DOMAIN_PREFIX);
        hasher.update(secret.as_bytes());
        let digest = hasher.finalize();
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        Ok(Self {
            path,
            key,
            guard: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn sign<T: Serialize>(&self, value: &T) -> DomainResult<String> {
        let raw = serde_json::to_vec(value)
            .map_err(|e| DomainError::Internal(format!("serialize journal record: {e}")))?;
        let mut mac = <HmacSha256 as HmacKeyInit>::new_from_slice(&self.key)
            .map_err(|e| DomainError::Internal(format!("init journal hmac: {e}")))?;
        mac.update(&raw);
        Ok(hex::encode(mac.finalize().into_bytes()))
    }

    fn write_header_locked(&self, file: &mut File) -> DomainResult<JournalHeader> {
        let mut header = JournalHeader {
            version: 1,
            deployment_id: Uuid::new_v4().to_string(),
            mac: String::new(),
        };
        header.mac = self.sign(&header)?;
        let mut raw = serde_json::to_vec(&header)
            .map_err(|e| DomainError::Internal(format!("marshal journal header: {e}")))?;
        raw.push(b'\n');
        file.write_all(&raw)
            .map_err(|e| DomainError::Internal(format!("write journal header: {e}")))?;
        file.sync_all()
            .map_err(|e| DomainError::Internal(format!("sync journal header: {e}")))?;
        Ok(header)
    }

    fn read_and_verify_locked(
        &self,
        file: &mut File,
    ) -> DomainResult<(JournalHeader, Vec<DeletionEntry>)> {
        let meta = file
            .metadata()
            .map_err(|e| DomainError::Internal(format!("stat deletion journal: {e}")))?;
        if meta.len() == 0 {
            return Err(DomainError::Validation("deletion journal is empty".into()));
        }

        // Verify last byte is newline to detect truncated writes.
        file.seek(SeekFrom::End(-1))
            .map_err(|e| DomainError::Internal(format!("seek deletion journal end: {e}")))?;
        let mut ending = [0u8; 1];
        file.read_exact(&mut ending)
            .map_err(|e| DomainError::Internal(format!("read deletion journal ending: {e}")))?;
        if ending[0] != b'\n' {
            return Err(DomainError::Validation(
                "deletion journal has an incomplete durable record".into(),
            ));
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|e| DomainError::Internal(format!("seek deletion journal start: {e}")))?;

        let reader = BufReader::new(file);
        let mut lines = reader.lines();

        let header_line = lines
            .next()
            .ok_or_else(|| DomainError::Validation("deletion journal header missing".into()))?
            .map_err(|e| DomainError::Internal(format!("read journal header line: {e}")))?;

        let header: JournalHeader = serde_json::from_str(&header_line).map_err(|e| {
            DomainError::Validation(format!("malformed deletion journal header: {e}"))
        })?;

        let mut unsigned_header = header.clone();
        unsigned_header.mac.clear();
        let expected_header_mac = self.sign(&unsigned_header)?;
        if header.version != 1
            || header.deployment_id.is_empty()
            || !constant_time_eq(header.mac.as_bytes(), expected_header_mac.as_bytes())
        {
            return Err(DomainError::Validation(
                "deletion journal header authentication failed".into(),
            ));
        }

        let mut previous = header.mac.clone();
        let mut entries = Vec::new();

        for line_res in lines {
            let line = line_res
                .map_err(|e| DomainError::Internal(format!("read journal entry line: {e}")))?;
            if line.is_empty() {
                return Err(DomainError::Validation(
                    "deletion journal contains unexpected blank line".into(),
                ));
            }
            let parsed: JournalLine = serde_json::from_str(&line).map_err(|e| {
                DomainError::Validation(format!("malformed deletion journal entry: {e}"))
            })?;

            let expected_seq = (entries.len() as i64) + 1;
            if parsed.sequence != expected_seq {
                return Err(DomainError::Validation(format!(
                    "deletion journal sequence gap: expected {expected_seq}, got {}",
                    parsed.sequence
                )));
            }
            if !constant_time_eq(parsed.previous.as_bytes(), previous.as_bytes()) {
                return Err(DomainError::Validation(format!(
                    "deletion journal chain broken at sequence {}",
                    parsed.sequence
                )));
            }

            let mut unsigned = parsed.clone();
            unsigned.digest.clear();
            let expected_digest = self.sign(&unsigned)?;
            if !constant_time_eq(parsed.digest.as_bytes(), expected_digest.as_bytes()) {
                return Err(DomainError::Validation(format!(
                    "deletion journal MAC mismatch at sequence {}",
                    parsed.sequence
                )));
            }

            previous = parsed.digest.clone();
            entries.push(DeletionEntry {
                sequence: parsed.sequence,
                previous: parsed.previous,
                digest: parsed.digest,
                intent: parsed.intent,
            });
        }

        Ok((header, entries))
    }

    fn open_file(&self, create: bool) -> DomainResult<File> {
        if create && let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                DomainError::Internal(format!(
                    "create deletion journal dir {}: {e}",
                    parent.display()
                ))
            })?;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .open(&self.path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    DomainError::NotFound(format!(
                        "deletion journal not found: {}",
                        self.path.display()
                    ))
                } else {
                    DomainError::Internal(format!("open deletion journal: {e}"))
                }
            })
    }
}

#[async_trait]
impl DeletionJournal for FileDeletionJournal {
    async fn initialize(&self, expected_deployment_id: Option<&str>) -> DomainResult<String> {
        let _lock = self.guard.lock();
        let expected = expected_deployment_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut file = self.open_file(expected.is_none())?;
        let meta = file
            .metadata()
            .map_err(|e| DomainError::Internal(format!("stat deletion journal: {e}")))?;

        if meta.len() == 0 {
            if expected.is_some() {
                return Err(DomainError::NotFound(
                    "required deletion journal missing or empty".into(),
                ));
            }
            self.write_header_locked(&mut file)?;
        }

        let (header, _) = self.read_and_verify_locked(&mut file)?;
        if let Some(exp) = expected
            && header.deployment_id != exp
        {
            return Err(DomainError::Conflict(
                "deletion journal belongs to another deployment".into(),
            ));
        }
        Ok(header.deployment_id)
    }

    async fn append(&self, intent: DeletionIntent) -> DomainResult<DeletionEntry> {
        if intent.operation_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "deletion intent operation_id is required".into(),
            ));
        }
        let _lock = self.guard.lock();

        let existed = self.path.exists();
        let mut file = self.open_file(!existed)?;
        let meta = file
            .metadata()
            .map_err(|e| DomainError::Internal(format!("stat deletion journal: {e}")))?;
        if !existed && meta.len() == 0 {
            self.write_header_locked(&mut file)?;
        }

        let (header, entries) = self.read_and_verify_locked(&mut file)?;

        for prior in &entries {
            if prior.intent.operation_id == intent.operation_id {
                let same_req = !intent.request_hash.is_empty()
                    && prior.intent.request_hash == intent.request_hash
                    && prior.intent.user_id == intent.user_id
                    && prior.intent.workspace_id == intent.workspace_id
                    && prior.intent.partition_id == intent.partition_id;
                if same_req || self.sign(&prior.intent)? == self.sign(&intent)? {
                    return Ok(prior.clone());
                }
                return Err(DomainError::Conflict(
                    "deletion intent conflicts with durable journal".into(),
                ));
            }
        }

        let previous = entries
            .last()
            .map(|e| e.digest.clone())
            .unwrap_or(header.mac);
        let sequence = (entries.len() as i64) + 1;

        let mut line = JournalLine {
            sequence,
            previous: previous.clone(),
            digest: String::new(),
            intent: intent.clone(),
        };
        line.digest = self.sign(&line)?;

        let mut raw = serde_json::to_vec(&line)
            .map_err(|e| DomainError::Internal(format!("marshal journal entry: {e}")))?;
        raw.push(b'\n');

        file.seek(SeekFrom::End(0))
            .map_err(|e| DomainError::Internal(format!("seek deletion journal end: {e}")))?;
        file.write_all(&raw)
            .map_err(|e| DomainError::Internal(format!("append deletion journal: {e}")))?;
        file.sync_all()
            .map_err(|e| DomainError::Internal(format!("sync deletion journal: {e}")))?;

        Ok(DeletionEntry {
            sequence: line.sequence,
            previous: line.previous,
            digest: line.digest,
            intent: line.intent,
        })
    }

    async fn verify_chain(&self) -> DomainResult<String> {
        let _lock = self.guard.lock();
        let mut file = self.open_file(false)?;
        let (header, _) = self.read_and_verify_locked(&mut file)?;
        Ok(header.deployment_id)
    }

    async fn list_entries(&self) -> DomainResult<Vec<DeletionEntry>> {
        let _lock = self.guard.lock();
        let mut file = self.open_file(false)?;
        let (_, entries) = self.read_and_verify_locked(&mut file)?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn temp_journal_path(label: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("memstation-journal-{label}-{}", Uuid::new_v4()))
            .join("history.jsonl")
    }

    fn sample_intent(op_id: &str, node_id: &str) -> DeletionIntent {
        DeletionIntent {
            request_hash: format!("hash-{op_id}"),
            operation_id: op_id.into(),
            user_id: "user-1".into(),
            workspace_id: "ws-1".into(),
            partition_id: String::new(),
            node_ids: vec![node_id.into()],
            cutoff: Utc::now(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn append_idempotency_and_chain_verification() {
        let path = temp_journal_path("valid");
        let journal = FileDeletionJournal::new(&path, "super-secret-journal-key").unwrap();

        let dep_id = journal.initialize(None).await.unwrap();
        assert!(!dep_id.is_empty());
        assert_eq!(journal.initialize(Some(&dep_id)).await.unwrap(), dep_id);

        let e1 = journal
            .append(sample_intent("op-1", "node-1"))
            .await
            .unwrap();
        let e2 = journal
            .append(sample_intent("op-2", "node-2"))
            .await
            .unwrap();
        assert_eq!(e1.sequence, 1);
        assert_eq!(e2.sequence, 2);
        assert_eq!(e2.previous, e1.digest);

        // Idempotent replay of op-1 returns identical entry.
        let e1_again = journal
            .append(sample_intent("op-1", "node-1"))
            .await
            .unwrap();
        assert_eq!(e1_again, e1);

        // Conflicting replay of op-1 with different request hash fails.
        let mut conflict = sample_intent("op-1", "node-999");
        conflict.request_hash = "different-hash".into();
        assert!(matches!(
            journal.append(conflict).await,
            Err(DomainError::Conflict(_))
        ));

        assert_eq!(journal.verify_chain().await.unwrap(), dep_id);
        let listed = journal.list_entries().await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], e1);
        assert_eq!(listed[1], e2);

        // Wrong secret must reject the chain.
        let wrong_secret = FileDeletionJournal::new(&path, "wrong-secret").unwrap();
        assert!(matches!(
            wrong_secret.verify_chain().await,
            Err(DomainError::Validation(_))
        ));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn detects_entry_tampering_and_truncation() {
        let path = temp_journal_path("tamper");
        let journal = FileDeletionJournal::new(&path, "secret-key").unwrap();
        journal.initialize(None).await.unwrap();
        journal
            .append(sample_intent("op-1", "node-1"))
            .await
            .unwrap();
        journal
            .append(sample_intent("op-2", "node-2"))
            .await
            .unwrap();

        // Tamper with a single byte inside entry 1.
        let original = std::fs::read_to_string(&path).unwrap();
        let tampered = original.replace("node-1", "node-X");
        std::fs::write(&path, tampered).unwrap();
        assert!(matches!(
            journal.verify_chain().await,
            Err(DomainError::Validation(_))
        ));

        // Restore original, then delete line 2 (entry 1) so sequence skips from header to seq 2.
        let lines: Vec<&str> = original.lines().collect();
        let skipped = format!("{}\n{}\n", lines[0], lines[2]);
        std::fs::write(&path, skipped).unwrap();
        assert!(matches!(
            journal.verify_chain().await,
            Err(DomainError::Validation(_))
        ));

        // Truncated last line (no trailing newline).
        let truncated = original.trim_end_matches('\n');
        std::fs::write(&path, truncated).unwrap();
        assert!(matches!(
            journal.verify_chain().await,
            Err(DomainError::Validation(_))
        ));

        // Tampered header deployment_id fails MAC check.
        let bad_header = original.replacen("\"version\":1", "\"version\":2", 1);
        std::fs::write(&path, bad_header).unwrap();
        assert!(matches!(
            journal.verify_chain().await,
            Err(DomainError::Validation(_))
        ));

        // Restore valid journal and verify wrong expected_deployment_id returns Conflict.
        std::fs::write(&path, &original).unwrap();
        assert!(matches!(
            journal.initialize(Some("wrong-deployment-id")).await,
            Err(DomainError::Conflict(_))
        ));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
