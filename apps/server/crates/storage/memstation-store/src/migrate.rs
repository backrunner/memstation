use std::collections::HashMap;
use std::path::{Path, PathBuf};

use memstation_domain::{DomainError, DomainResult};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgAdvisoryLock;
use sqlx::{Connection, PgPool, Row};
use tracing::{debug, info};

use crate::models::MigrationReport;

/// A discovered SQL migration file ready to be applied in lexicographical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    pub version: String,
    pub filename: String,
    pub path: PathBuf,
    pub sql: String,
    pub checksum: String,
}

/// Resolve the default `apps/server/migrations` directory relative to this crate or CWD.
pub fn default_migrations_dir() -> PathBuf {
    let manifest_relative = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("migrations");
    if manifest_relative.is_dir() {
        manifest_relative
    } else {
        PathBuf::from("./migrations")
    }
}

/// Discover all `*.sql` migration files in `dir`, sorted deterministically by filename.
pub fn discover_migrations(dir: &Path) -> DomainResult<Vec<MigrationFile>> {
    if !dir.is_dir() {
        return Err(DomainError::NotFound(format!(
            "migrations directory not found: {}",
            dir.display()
        )));
    }

    let entries = std::fs::read_dir(dir).map_err(|e| {
        DomainError::Internal(format!(
            "failed to read migrations directory {}: {e}",
            dir.display()
        ))
    })?;

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| DomainError::Internal(format!("read_dir entry error: {e}")))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !filename.ends_with(".sql") {
            continue;
        }
        files.push((filename.to_string(), path));
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut migrations = Vec::with_capacity(files.len());
    for (filename, path) in files {
        let sql = std::fs::read_to_string(&path).map_err(|e| {
            DomainError::Internal(format!("failed to read migration {}: {e}", path.display()))
        })?;
        let version = filename.trim_end_matches(".sql").to_string();
        let checksum = hex::encode(Sha256::digest(sql.as_bytes()));
        migrations.push(MigrationFile {
            version,
            filename,
            path,
            sql,
            checksum,
        });
    }

    Ok(migrations)
}

/// Apply all pending SQL migrations from `migrations_dir` in filename order into `schema_migrations`.
///
/// Idempotent: already-applied versions with matching checksums are skipped; each pending
/// migration executes inside a PostgreSQL transaction using `sqlx::raw_sql` so multi-statement
/// DDL scripts (`DO $$ ... $$`, functions, triggers, etc.) run cleanly.
pub async fn run_migrations(pool: &PgPool, migrations_dir: &Path) -> DomainResult<MigrationReport> {
    let migrations = discover_migrations(migrations_dir)?;
    // Serialize discovery of applied versions and the entire per-file transaction series.
    // Use the guarded session for every statement, even with a one-connection pool.
    let session = pool
        .acquire()
        .await
        .map_err(|e| DomainError::Unavailable(format!("migration connection: {e}")))?;
    let mut conn = PgAdvisoryLock::new("memstation.schema_migrations")
        .acquire(session)
        .await
        .map_err(|e| DomainError::Unavailable(format!("migration lock: {e}")))?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS schema_migrations (
            version TEXT PRIMARY KEY,
            checksum TEXT NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(&mut *conn)
    .await
    .map_err(|e| DomainError::Internal(format!("create schema_migrations table: {e}")))?;

    let rows = sqlx::query("SELECT version, checksum FROM schema_migrations")
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| DomainError::Internal(format!("query schema_migrations: {e}")))?;

    let mut applied_map: HashMap<String, String> = HashMap::with_capacity(rows.len());
    for row in rows {
        let version: String = row
            .try_get("version")
            .map_err(|e| DomainError::Internal(format!("decode schema_migrations.version: {e}")))?;
        let checksum: String = row.try_get("checksum").map_err(|e| {
            DomainError::Internal(format!("decode schema_migrations.checksum: {e}"))
        })?;
        applied_map.insert(version, checksum);
    }

    let mut report = MigrationReport::default();

    for migration in migrations {
        if let Some(existing_checksum) = applied_map.get(&migration.version) {
            if existing_checksum != &migration.checksum {
                return Err(DomainError::Conflict(format!(
                    "migration checksum mismatch for {}: applied={} current={}",
                    migration.version, existing_checksum, migration.checksum
                )));
            }
            debug!(version = %migration.version, "skipping already applied migration");
            report.skipped.push(migration.version);
            continue;
        }

        info!(version = %migration.version, file = %migration.filename, "applying SQL migration");
        let mut tx = conn.begin().await.map_err(|e| {
            DomainError::Internal(format!("begin migration tx {}: {e}", migration.version))
        })?;

        sqlx::raw_sql(sqlx::AssertSqlSafe(migration.sql.clone()))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::Internal(format!(
                    "apply migration {} failed: {e}",
                    migration.filename
                ))
            })?;

        sqlx::query("INSERT INTO schema_migrations (version, checksum) VALUES ($1, $2)")
            .bind(&migration.version)
            .bind(&migration.checksum)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::Internal(format!(
                    "record migration {} in schema_migrations: {e}",
                    migration.version
                ))
            })?;

        tx.commit().await.map_err(|e| {
            DomainError::Internal(format!("commit migration {}: {e}", migration.version))
        })?;

        report.applied.push(migration.version);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_all_40_server_migrations_in_chronological_order() {
        let dir = default_migrations_dir();
        let migrations = discover_migrations(&dir).expect("discover server migrations");
        assert_eq!(
            migrations.len(),
            40,
            "expected exactly 40 SQL migration files"
        );

        assert_eq!(
            migrations.first().unwrap().filename,
            "202603160001_init.sql"
        );
        assert_eq!(
            migrations[37..]
                .iter()
                .map(|m| m.filename.as_str())
                .collect::<Vec<_>>(),
            [
                "202612100001_unified_fact_search_bm25_hnsw.sql",
                "202612180001_message_source.sql",
                "202612180002_ingestion_windows.sql"
            ]
        );

        // Strictly ascending lexicographical order and non-empty SQL + 64-char SHA-256 hex checksums.
        for pair in migrations.windows(2) {
            assert!(
                pair[0].filename < pair[1].filename,
                "migrations out of order: {} vs {}",
                pair[0].filename,
                pair[1].filename
            );
        }
        for m in &migrations {
            assert!(!m.sql.trim().is_empty(), "empty migration {}", m.filename);
            assert_eq!(m.checksum.len(), 64, "invalid checksum for {}", m.filename);
            assert!(!m.filename.ends_with(".sum"));
        }
    }

    #[test]
    fn discover_migrations_fails_on_missing_directory() {
        let missing = Path::new("/nonexistent/memstation/migrations/path");
        let err = discover_migrations(missing).unwrap_err();
        assert!(matches!(err, DomainError::NotFound(_)));
    }
}
