use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit as AeadKeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL};
use chrono::Utc;
use dashmap::DashMap;
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use memstation_domain::DomainError;
use parking_lot::RwLock;
use rand::RngExt;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const ADMIN_SESSION_COOKIE_NAME: &str = "memstation_admin_session";
const API_KEY_PREFIX_LEN: usize = 8;

/// Byte-compatible AES-256-GCM encryptor matching Go's `AESGCMEncryptor`.
#[derive(Clone)]
pub struct AesGcmEncryptor {
    key: [u8; 32],
}

impl AesGcmEncryptor {
    pub fn new(master_key: &str) -> Result<Self, DomainError> {
        if master_key.is_empty() {
            return Err(DomainError::Validation("master key is required".into()));
        }
        let digest = Sha256::digest(master_key.as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        Ok(Self { key })
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Result<String, DomainError> {
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|e| DomainError::Internal(format!("aes-gcm init: {e}")))?;
        let mut nonce_bytes = [0u8; 12];
        rand::rng().fill(&mut nonce_bytes);
        let nonce = Nonce::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext)
            .map_err(|e| DomainError::Internal(format!("aes-gcm encrypt: {e}")))?;
        let mut combined = Vec::with_capacity(12 + ciphertext.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ciphertext);
        Ok(BASE64_STD.encode(combined))
    }

    pub fn decrypt(&self, encoded: &str) -> Result<Vec<u8>, DomainError> {
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|e| DomainError::Internal(format!("aes-gcm init: {e}")))?;
        let raw = BASE64_STD
            .decode(encoded)
            .map_err(|e| DomainError::Validation(format!("invalid base64 ciphertext: {e}")))?;
        if raw.len() < 12 {
            return Err(DomainError::Validation("ciphertext too short".into()));
        }
        let (nonce_slice, payload) = raw.split_at(12);
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(nonce_slice);
        let nonce = Nonce::from(nonce_arr);
        cipher
            .decrypt(&nonce, payload)
            .map_err(|_| DomainError::Validation("decryption failed".into()))
    }
}

pub fn hash_api_key(raw: &str) -> Result<(String, String), DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::Validation("api key is required".into()));
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let prefix: String = trimmed.chars().take(API_KEY_PREFIX_LEN).collect();
    Ok((prefix, hex::encode(digest)))
}

pub fn verify_api_key(raw: &str, expected_hash: &str) -> bool {
    let Ok((_, hashed)) = hash_api_key(raw) else {
        return false;
    };
    constant_time_eq(hashed.as_bytes(), expected_hash.as_bytes())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

pub fn derive_user_id_from_api_key(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    format!("user_{}", hex::encode(&digest[..8]))
}

pub fn redact_bearer_token(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !trimmed.is_ascii() || trimmed.len() <= 8 {
        return "[redacted]".into();
    }
    format!("{}...{}", &trimmed[..4], &trimmed[trimmed.len() - 4..])
}

/// Byte-compatible signed admin session cookie manager matching Go's `AdminSessionManager`.
#[derive(Clone)]
pub struct AdminSessionManager {
    secret: [u8; 32],
    ttl: Duration,
}

impl AdminSessionManager {
    pub fn new(secret: &str, ttl: Duration) -> Self {
        let digest = Sha256::digest(secret.as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        let ttl = if ttl.is_zero() {
            Duration::from_secs(8 * 3600)
        } else {
            ttl
        };
        Self { secret: key, ttl }
    }

    pub fn issue(&self, subject: &str) -> String {
        let subject = if subject.is_empty() { "admin" } else { subject };
        let expires_at = Utc::now().timestamp() + self.ttl.as_secs() as i64;
        let payload = format!("{subject}|{expires_at}");
        let sig = self.sign(&payload);
        BASE64_URL.encode(format!("{payload}|{sig}").as_bytes())
    }

    pub fn verify(&self, token: &str) -> bool {
        let Ok(raw) = BASE64_URL.decode(token.trim()) else {
            return false;
        };
        let Ok(decoded) = String::from_utf8(raw) else {
            return false;
        };
        let parts: Vec<&str> = decoded.split('|').collect();
        if parts.len() != 3 {
            return false;
        }
        let payload = format!("{}|{}", parts[0], parts[1]);
        let expected = self.sign(&payload);
        if !constant_time_eq(parts[2].as_bytes(), expected.as_bytes()) {
            return false;
        }
        let Ok(expires_at) = parts[1].parse::<i64>() else {
            return false;
        };
        Utc::now().timestamp() <= expires_at
    }

    pub fn max_age_secs(&self) -> i64 {
        self.ttl.as_secs() as i64
    }

    fn sign(&self, payload: &str) -> String {
        let mut mac =
            <HmacSha256 as HmacKeyInit>::new_from_slice(&self.secret).expect("valid hmac key");
        mac.update(payload.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }
}

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

pub struct RateLimiter {
    params: RwLock<(f64, f64)>,
    buckets: DashMap<String, Bucket>,
}

impl RateLimiter {
    pub fn new(rate_per_sec: f64, burst: u32) -> Self {
        Self {
            params: RwLock::new((rate_per_sec, burst as f64)),
            buckets: DashMap::new(),
        }
    }

    pub fn allow(&self, key: &str) -> bool {
        if key.is_empty() {
            return true;
        }
        let (rate, burst) = *self.params.read();
        if rate <= 0.0 || burst <= 0.0 {
            return true;
        }
        let now = Instant::now();
        let mut entry = self
            .buckets
            .entry(key.to_string())
            .or_insert_with(|| Bucket {
                tokens: burst,
                last_refill: now,
            });
        let elapsed = now.duration_since(entry.last_refill).as_secs_f64();
        entry.tokens = (entry.tokens + elapsed * rate).min(burst);
        entry.last_refill = now;
        if entry.tokens < 1.0 {
            return false;
        }
        entry.tokens -= 1.0;
        true
    }

    pub fn update(&self, rate_per_sec: f64, burst: u32) {
        *self.params.write() = (rate_per_sec, burst as f64);
        self.buckets.clear();
    }
}

pub fn rate_limit_key(user_id: &str, token: &str, scope: &str) -> String {
    if user_id.is_empty() {
        return String::new();
    }
    let token = token.trim();
    if token.is_empty() {
        return if scope.is_empty() {
            user_id.to_string()
        } else {
            format!("{user_id}:{scope}")
        };
    }
    let digest = Sha256::digest(token.as_bytes());
    let base = format!("{user_id}:{}", hex::encode(&digest[..8]));
    if scope.is_empty() {
        base
    } else {
        format!("{base}:{scope}")
    }
}
