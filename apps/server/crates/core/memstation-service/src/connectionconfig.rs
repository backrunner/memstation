//! Database connection status & masked URL management service.

use chrono::{DateTime, Utc};
use memstation_domain::{DomainError, DomainResult};
use parking_lot::RwLock;
use reqwest::Url;
use serde::{Deserialize, Serialize};

/// Masked database connection snapshot exposed to admin surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DatabaseConnectionSnapshot {
    pub configured: bool,
    pub source: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// Top-level connection config snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConnectionConfigSnapshot {
    pub database: DatabaseConnectionSnapshot,
}

/// Input for updating or clearing the database URL override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionUpdateInput {
    pub url: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

struct State {
    override_url: String,
    updated_at: Option<DateTime<Utc>>,
    last_error: String,
}

/// Tracks effective database connection status with credential-masked display URLs.
pub struct ConnectionConfigService {
    default_url: String,
    state: RwLock<State>,
}

impl ConnectionConfigService {
    pub fn new(default_url: impl Into<String>) -> Self {
        Self {
            default_url: default_url.into().trim().to_string(),
            state: RwLock::new(State {
                override_url: String::new(),
                updated_at: None,
                last_error: String::new(),
            }),
        }
    }

    pub fn effective_url(&self) -> String {
        let state = self.state.read();
        if !state.override_url.is_empty() {
            state.override_url.clone()
        } else {
            self.default_url.clone()
        }
    }

    pub fn set_last_error(&self, error: impl Into<String>) {
        self.state.write().last_error = error.into().trim().to_string();
    }

    pub fn snapshot(&self) -> ConnectionConfigSnapshot {
        let state = self.state.read();
        let effective = if !state.override_url.is_empty() {
            state.override_url.as_str()
        } else {
            self.default_url.as_str()
        };
        let source = if !state.override_url.is_empty() {
            "override"
        } else if !self.default_url.is_empty() {
            "env"
        } else {
            "unset"
        };
        let status = if !state.last_error.is_empty() {
            "degraded"
        } else if !effective.is_empty() {
            "ready"
        } else {
            "inactive"
        };
        ConnectionConfigSnapshot {
            database: DatabaseConnectionSnapshot {
                configured: !effective.is_empty(),
                source: source.to_string(),
                status: status.to_string(),
                display: mask_database_url(effective),
                last_error: state.last_error.clone(),
                updated_at: state.updated_at,
            },
        }
    }

    pub fn update(&self, input: ConnectionUpdateInput) -> DomainResult<ConnectionConfigSnapshot> {
        let mut state = self.state.write();
        if input.clear {
            state.override_url.clear();
            state.updated_at = None;
            state.last_error.clear();
        } else if let Some(url) = input.url {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                return Err(DomainError::Validation("database url is required".into()));
            }
            Url::parse(trimmed)
                .map_err(|_| DomainError::Validation("database url is invalid".into()))?;
            state.override_url = trimmed.to_string();
            state.updated_at = Some(Utc::now());
            state.last_error.clear();
        }
        drop(state);
        Ok(self.snapshot())
    }
}

/// Masks any password present in a database connection URL for safe logging/UI display.
pub fn mask_database_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match Url::parse(trimmed) {
        Ok(mut parsed) => {
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some("****"));
            }
            parsed.to_string()
        }
        Err(_) => "[configured]".to_string(),
    }
}
