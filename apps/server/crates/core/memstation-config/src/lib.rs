//! MemStation configuration, runtime atomics, model capability registry, security, and observability.

pub mod config;
pub mod runtime;
pub mod security;

pub use config::*;
pub use runtime::*;
pub use security::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn aes_gcm_encrypt_decrypt_roundtrip() {
        let enc = AesGcmEncryptor::new("test-master-key").unwrap();
        let ct = enc.encrypt(b"sk-secret-value-123").unwrap();
        assert_ne!(ct, "sk-secret-value-123");
        let pt = enc.decrypt(&ct).unwrap();
        assert_eq!(pt, b"sk-secret-value-123");
    }

    #[test]
    fn admin_session_issue_and_verify() {
        let mgr = AdminSessionManager::new("secret-token", Duration::from_secs(3600));
        let cookie = mgr.issue("admin");
        assert!(mgr.verify(&cookie));
        assert!(!mgr.verify("corrupted-cookie"));
    }

    #[test]
    fn api_key_hash_and_verify() {
        let (prefix, hash) = hash_api_key("ms_live_1234567890abcdef").unwrap();
        assert_eq!(prefix, "ms_live_");
        assert_eq!(hash.len(), 64);
        assert!(verify_api_key("ms_live_1234567890abcdef", &hash));
        assert!(!verify_api_key("ms_live_wrong", &hash));
    }

    #[test]
    fn bearer_redaction_handles_short_and_multibyte_values() {
        assert_eq!(redact_bearer_token("短いトークン"), "[redacted]");
        assert_eq!(redact_bearer_token("abcdefgh"), "[redacted]");
        assert_eq!(redact_bearer_token("abcdefghij"), "abcd...ghij");
    }

    #[test]
    fn rate_limiter_enforces_burst() {
        let limiter = RateLimiter::new(1.0, 2);
        assert!(limiter.allow("u1:k1"));
        assert!(limiter.allow("u1:k1"));
        assert!(!limiter.allow("u1:k1"));
    }
}
