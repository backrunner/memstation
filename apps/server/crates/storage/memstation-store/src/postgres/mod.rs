pub mod admin;
pub mod aicall;
pub mod conversation;
pub mod generation;
pub mod identity;
pub mod ingestion;
pub mod lifecycle;
pub mod media;
pub mod memory;

use std::collections::HashMap;
use std::time::Duration;

use memstation_domain::{DomainError, DomainResult, personal_workspace_id};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};

/// Production PostgreSQL repository implementation backed by `sqlx::PgPool`.
///
/// Uses runtime `sqlx::query` calls matching all 36 SQL migrations in `apps/server/migrations/`.
#[derive(Debug, Clone)]
pub struct PostgresStore {
    pool: PgPool,
}

impl PostgresStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn connect(database_url: &str, max_connections: u32) -> DomainResult<Self> {
        if database_url.trim().is_empty() {
            return Err(DomainError::Validation("DATABASE_URL is required".into()));
        }
        let pool = PgPoolOptions::new()
            .max_connections(max_connections.max(1))
            .acquire_timeout(Duration::from_secs(10))
            .connect(database_url)
            .await
            .map_err(|e| DomainError::Unavailable(format!("connect postgres: {e}")))?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn ping(&self) -> DomainResult<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Unavailable(format!("postgres ping failed: {e}")))?;
        Ok(())
    }
}

pub(crate) fn map_sqlx_err(op: &str, err: sqlx::Error) -> DomainError {
    match err {
        sqlx::Error::RowNotFound => DomainError::NotFound(format!("{op}: record not found")),
        sqlx::Error::Database(db_err) => {
            if let Some(code) = db_err.code() {
                match code.as_ref() {
                    "23505" => return DomainError::Conflict(format!("{op}: {}", db_err.message())),
                    "23503" | "23514" => {
                        return DomainError::Validation(format!("{op}: {}", db_err.message()));
                    }
                    _ => {}
                }
            }
            DomainError::Internal(format!("{op}: {}", db_err.message()))
        }
        other => DomainError::Internal(format!("{op}: {other}")),
    }
}

pub(crate) fn resolve_workspace(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id)
    } else {
        String::new()
    }
}

pub(crate) fn decode_json<T: DeserializeOwned + Default>(value: Value) -> T {
    serde_json::from_value(value).unwrap_or_default()
}

pub(crate) fn decode_json_map(value: Value) -> HashMap<String, Value> {
    match value {
        Value::Object(map) => map.into_iter().collect(),
        _ => HashMap::new(),
    }
}

pub(crate) fn get_col<'r, T>(row: &'r sqlx::postgres::PgRow, col: &str) -> DomainResult<T>
where
    T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    row.try_get(col)
        .map_err(|e| DomainError::Internal(format!("decode column {col}: {e}")))
}
