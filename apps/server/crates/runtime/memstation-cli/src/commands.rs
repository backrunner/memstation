//! Core operational CLI commands: `serve`, `worker`, `scheduler`, `migrate`, `seed`, and `extractor`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::Args;
use memstation_config::{AesGcmEncryptor, Config, init_tracing};
use memstation_extractor::{
    ExtractorState, GlinerConfig, GlinerOnnxExtractor, HttpConfig, Splitter, build_router,
};
use memstation_service::{CreateApiKeyOptions, UserSettingsUpdate, mask_database_url};
use memstation_store::{default_migrations_dir, run_migrations};
use memstation_transport::{build_grpc_router, build_router as build_http_router};
use memstation_worker::{
    SchedulerConfig, WorkerConfig, default_queue_names, verify_and_replay_deletion_journal,
};
use serde::Serialize;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::bootstrap::{AppRuntime, RuntimeOptions, shutdown_signal, spawn_shutdown_watcher};

// ============================================================================
// Command Arguments
// ============================================================================

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    /// Bind address for HTTP, GraphQL, and gRPC servers.
    #[arg(long, env = "MEMSTATION_HOST", default_value = "0.0.0.0")]
    pub host: String,

    /// Optional HTTP + GraphQL listen port override (defaults to MEMSTATION_PORT / 8080).
    #[arg(long)]
    pub port: Option<u16>,

    /// Optional gRPC listen port override (defaults to MEMSTATION_GRPC_PORT / 9090; 0 disables gRPC).
    #[arg(long)]
    pub grpc_port: Option<u16>,
}

#[derive(Debug, Clone, Args)]
pub struct WorkerArgs {
    /// Maximum number of concurrent background tasks executed by this worker.
    #[arg(long, env = "MEMSTATION_WORKER_CONCURRENCY", default_value_t = 4)]
    pub concurrency: usize,

    /// Queue polling interval in milliseconds when idle.
    #[arg(long, default_value_t = 100)]
    pub poll_interval_ms: u64,

    /// Optional comma-separated queue names in priority order (defaults to critical,default,low,bulk).
    #[arg(long)]
    pub queues: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct SchedulerArgs {
    /// Outbox relay flush interval in milliseconds.
    #[arg(long, default_value_t = 2000)]
    pub relay_interval_ms: u64,

    /// Due retry/scheduled promotion interval in milliseconds.
    #[arg(long, default_value_t = 1000)]
    pub retry_poll_interval_ms: u64,

    /// Idle conversation timeout scan interval in seconds.
    #[arg(long, default_value_t = 60)]
    pub timeout_scan_interval_secs: u64,

    /// Deletion journal verification & replay interval in seconds.
    #[arg(long, default_value_t = 60)]
    pub journal_verify_interval_secs: u64,

    /// Maximum conversations finalized per timeout scan tick.
    #[arg(long, default_value_t = 100)]
    pub timeout_scan_batch_size: usize,
}

#[derive(Debug, Clone, Args)]
pub struct MigrateArgs {
    /// PostgreSQL connection string (defaults to DATABASE_URL).
    #[arg(long, env = "DATABASE_URL")]
    pub database_url: Option<String>,

    /// Directory containing versioned `*.sql` migration scripts.
    #[arg(long)]
    pub migrations_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct SeedArgs {
    /// Verify and replay the latest independent deletion journal without creating seed data.
    #[arg(long, default_value_t = false)]
    pub verify_recovery: bool,

    /// Display name for the seeded default admin user.
    #[arg(long, default_value = "Admin")]
    pub admin_name: String,
}

#[derive(Debug, Clone, Args)]
pub struct ExtractorArgs {
    /// Bind host for the standalone ONNX GLiNER HTTP server.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Bind port for the standalone ONNX GLiNER HTTP server.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_PORT", default_value_t = 8092)]
    pub port: u16,

    /// Shared Bearer authentication token required on `/extract` and `/entities`.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_TOKEN")]
    pub token: String,

    /// Hugging Face model repository ID or local model identifier.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_MODEL")]
    pub model: String,

    /// Pinned 40-hex commit SHA (or immutable local revision identifier).
    #[arg(long, env = "MEMSTATION_EXTRACTOR_REVISION")]
    pub revision: String,

    /// Word/character splitter strategy (`char` or `whitespace`).
    #[arg(long, env = "MEMSTATION_EXTRACTOR_SPLITTER", default_value = "char")]
    pub splitter: String,

    /// Optional local directory containing `tokenizer.json` and ONNX weights.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_MODEL_PATH")]
    pub model_path: Option<PathBuf>,

    /// Optional explicit ONNX filename inside the model directory or HF repo.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_ONNX_FILE")]
    pub onnx_file: Option<String>,

    /// Optional dedicated sequence-classification ONNX model path for routing actions.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_CLASSIFIER_PATH")]
    pub classifier_path: Option<PathBuf>,

    /// Optional entity confidence threshold in `(0, 1]`.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_THRESHOLD")]
    pub threshold: Option<f32>,

    /// Optional ONNX Runtime intra-op thread count.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_THREADS")]
    pub threads: Option<usize>,

    /// Queue wait budget in seconds for background `POST /extract` requests.
    #[arg(
        long,
        env = "MEMSTATION_EXTRACTOR_SOURCE_WAIT_SECS",
        default_value_t = 10
    )]
    pub source_wait_secs: u64,

    /// Maximum queued waiters in the extractor inference gate.
    #[arg(long, env = "MEMSTATION_EXTRACTOR_MAX_WAITERS", default_value_t = 8)]
    pub max_waiters: usize,
}

// ============================================================================
// 1. serve
// ============================================================================

pub async fn run_serve(args: ServeArgs) -> Result<()> {
    let mut cfg = Config::load().map_err(|e| anyhow!("load configuration: {e}"))?;
    if let Some(port) = args.port {
        cfg.port = port;
    }
    if let Some(grpc_port) = args.grpc_port {
        cfg.grpc_port = grpc_port;
    }

    let runtime = AppRuntime::build(cfg, RuntimeOptions::for_serve()).await?;
    let host = args.host.trim();
    let http_addr: SocketAddr = format!("{host}:{}", runtime.config.port)
        .parse()
        .with_context(|| format!("invalid HTTP bind address {host}:{}", runtime.config.port))?;
    let http_listener = TcpListener::bind(http_addr)
        .await
        .with_context(|| format!("bind HTTP listener on {http_addr}"))?;

    let grpc_listener = if runtime.config.grpc_port > 0 {
        let grpc_addr: SocketAddr = format!("{host}:{}", runtime.config.grpc_port)
            .parse()
            .with_context(|| {
                format!(
                    "invalid gRPC bind address {host}:{}",
                    runtime.config.grpc_port
                )
            })?;
        Some(
            TcpListener::bind(grpc_addr)
                .await
                .with_context(|| format!("bind gRPC listener on {grpc_addr}"))?,
        )
    } else {
        None
    };

    let (_shutdown_tx, shutdown_rx) = spawn_shutdown_watcher();
    let res = serve_with_listeners(&runtime, http_listener, grpc_listener, shutdown_rx).await;
    runtime.close().await;
    res
}

/// Runs HTTP+GraphQL and optional gRPC listeners concurrently until `shutdown_rx` signals `true`
/// or either server exits with an error.
pub async fn serve_with_listeners(
    runtime: &AppRuntime,
    http_listener: TcpListener,
    grpc_listener: Option<TcpListener>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let http_local = http_listener.local_addr()?;
    let http_router = build_http_router(Arc::clone(&runtime.app_state));
    tracing::info!(addr = %http_local, "starting HTTP + GraphQL server");

    let (stop_tx, stop_rx) = watch::channel(*shutdown_rx.borrow());
    let mut external_rx = shutdown_rx.clone();
    let forward_tx = stop_tx.clone();
    let forward_task = tokio::spawn(async move {
        if *external_rx.borrow() {
            let _ = forward_tx.send(true);
            return;
        }
        while external_rx.changed().await.is_ok() {
            if *external_rx.borrow() {
                let _ = forward_tx.send(true);
                break;
            }
        }
    });

    let http_stop = stop_rx.clone();
    let http_fut = async move {
        axum::serve(http_listener, http_router)
            .with_graceful_shutdown(wait_for_watch_true(http_stop))
            .await
            .context("HTTP server error")
    };

    let grpc_fut = async {
        if let Some(listener) = grpc_listener {
            let grpc_local = listener.local_addr()?;
            tracing::info!(addr = %grpc_local, "starting gRPC server");
            let routes = build_grpc_router(Arc::clone(&runtime.app_state));
            let incoming = tonic::transport::server::TcpIncoming::from(listener);
            let grpc_stop = stop_rx.clone();
            tonic::transport::Server::builder()
                .add_routes(routes)
                .serve_with_incoming_shutdown(incoming, wait_for_watch_true(grpc_stop))
                .await
                .context("gRPC server error")
        } else {
            Ok(())
        }
    };

    let result = tokio::try_join!(
        async {
            let r = http_fut.await;
            if r.is_err() {
                let _ = stop_tx.send(true);
            }
            r
        },
        async {
            let r = grpc_fut.await;
            if r.is_err() {
                let _ = stop_tx.send(true);
            }
            r
        }
    );

    let _ = stop_tx.send(true);
    forward_task.abort();
    result.map(|((), ())| ())
}

async fn wait_for_watch_true(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

// ============================================================================
// 2. worker
// ============================================================================

pub async fn run_worker(args: WorkerArgs) -> Result<()> {
    let runtime = AppRuntime::from_env(RuntimeOptions::for_worker()).await?;
    let queues: Vec<String> = match args.queues {
        Some(csv) => csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => default_queue_names()
            .into_iter()
            .map(str::to_string)
            .collect(),
    };

    let worker_cfg = WorkerConfig {
        concurrency: args.concurrency.max(1),
        queues,
        poll_interval: Duration::from_millis(args.poll_interval_ms.max(5)),
        shutdown_grace_period: runtime.config.shutdown_timeout(),
    };
    tracing::info!(
        concurrency = worker_cfg.concurrency,
        queues = ?worker_cfg.queues,
        "starting memstation background worker"
    );

    let worker = runtime.build_worker_runtime(worker_cfg);
    let (_shutdown_tx, shutdown_rx) = spawn_shutdown_watcher();
    let res = worker
        .run(shutdown_rx)
        .await
        .map_err(|e| anyhow!("worker runtime error: {e}"));
    runtime.close().await;
    res
}

// ============================================================================
// 3. scheduler
// ============================================================================

pub async fn run_scheduler(args: SchedulerArgs) -> Result<()> {
    let runtime = AppRuntime::from_env(RuntimeOptions::for_scheduler()).await?;
    let sched_cfg = SchedulerConfig {
        relay_interval: Duration::from_millis(args.relay_interval_ms.max(10)),
        retry_poll_interval: Duration::from_millis(args.retry_poll_interval_ms.max(10)),
        timeout_scan_interval: Duration::from_secs(args.timeout_scan_interval_secs.max(1)),
        journal_verify_interval: Duration::from_secs(args.journal_verify_interval_secs.max(1)),
        conversation_timeout: runtime.config.conversation_timeout(),
        timeout_scan_batch_size: args.timeout_scan_batch_size.max(1),
    };
    tracing::info!(
        relay_interval_ms = sched_cfg.relay_interval.as_millis() as u64,
        retry_poll_interval_ms = sched_cfg.retry_poll_interval.as_millis() as u64,
        conversation_timeout_secs = sched_cfg.conversation_timeout.as_secs(),
        "starting memstation scheduler"
    );

    let scheduler = runtime.build_scheduler(sched_cfg);
    let (_shutdown_tx, shutdown_rx) = spawn_shutdown_watcher();
    let res = scheduler
        .run(shutdown_rx)
        .await
        .map_err(|e| anyhow!("scheduler runtime error: {e}"));
    runtime.close().await;
    res
}

// ============================================================================
// 4. migrate
// ============================================================================

pub async fn run_migrate(args: MigrateArgs) -> Result<()> {
    let cfg = Config::load().map_err(|e| anyhow!("load configuration: {e}"))?;
    init_tracing(&cfg.log_level, &cfg.otlp_http_endpoint);

    let database_url = args
        .database_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.database_url);
    if database_url.trim().is_empty() {
        return Err(anyhow!(
            "DATABASE_URL (or --database-url) is required to execute SQL migrations"
        ));
    }

    let migrations_dir = args.migrations_dir.unwrap_or_else(default_migrations_dir);
    let masked = mask_database_url(&database_url);
    tracing::info!(
        database = %masked,
        migrations_dir = %migrations_dir.display(),
        "running versioned SQL migrations"
    );

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&database_url)
        .await
        .with_context(|| format!("connect postgres ({masked})"))?;

    let report = run_migrations(&pool, &migrations_dir)
        .await
        .map_err(|e| anyhow!("run migrations: {e}"));
    pool.close().await;
    let report = report?;

    println!(
        "{}",
        json!({
            "applied": report.applied,
            "skipped": report.skipped,
            "applied_count": report.applied.len(),
            "skipped_count": report.skipped.len(),
        })
    );
    Ok(())
}

// ============================================================================
// 5. seed (and --verify-recovery)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct SeedSummary {
    pub admin_user_id: String,
    pub workspace_id: String,
    pub agent_id: String,
    pub bootstrap_api_key_prefix: String,
    pub bootstrap_api_key_issued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bootstrap_api_key: Option<String>,
    pub active_generation_id: String,
    pub model_count: usize,
}

pub async fn run_seed(args: SeedArgs) -> Result<()> {
    let runtime = AppRuntime::from_env(RuntimeOptions::for_seed(args.verify_recovery)).await?;

    let outcome = if args.verify_recovery {
        run_recovery_check(&runtime).await
    } else {
        let summary = seed_runtime(&runtime, &args.admin_name).await?;
        println!("{}", serde_json::to_string_pretty(&summary)?);
        Ok(())
    };

    runtime.close().await;
    outcome
}

pub async fn run_recovery_check(runtime: &AppRuntime) -> Result<()> {
    let deps = runtime.deletion_recovery_deps().ok_or_else(|| {
        anyhow!("deletion journal is not configured (set MEMSTATION_DELETION_JOURNAL_PATH)")
    })?;
    let report = verify_and_replay_deletion_journal(&deps)
        .await
        .map_err(|e| anyhow!("deletion journal verification failed: {e}"))?;
    tracing::info!(
        deployment_id = %report.deployment_id,
        entries_verified = report.entries_verified,
        nodes_deleted = report.nodes_deleted,
        vectors_deleted = report.vectors_deleted,
        key_memories_deleted = report.key_memories_deleted,
        blobs_deleted = report.blobs_deleted,
        tombstones_ensured = report.tombstones_ensured,
        "memory recovery verified"
    );
    println!(
        "{}",
        json!({
            "status": "verified",
            "deployment_id": report.deployment_id,
            "entries_verified": report.entries_verified,
            "nodes_deleted": report.nodes_deleted,
            "vectors_deleted": report.vectors_deleted,
            "key_memories_deleted": report.key_memories_deleted,
            "blobs_deleted": report.blobs_deleted,
            "tombstones_ensured": report.tombstones_ensured,
        })
    );
    Ok(())
}

/// Idempotently seeds the default `admin` user, personal workspace, bootstrap agent,
/// bootstrap API key, default settings, and active memory generation.
pub async fn seed_runtime(runtime: &AppRuntime, admin_name: &str) -> Result<SeedSummary> {
    let admin_user = runtime
        .services
        .users
        .ensure_default_admin(admin_name)
        .await
        .map_err(|e| anyhow!("ensure default admin user: {e}"))?;

    let workspace = runtime
        .services
        .identity
        .ensure_personal_workspace(&admin_user.id, &admin_user.name)
        .await
        .map_err(|e| anyhow!("ensure personal workspace: {e}"))?;

    let _settings = runtime
        .services
        .settings
        .update_for_user(&admin_user.id, UserSettingsUpdate::default())
        .await
        .map_err(|e| anyhow!("seed default admin settings: {e}"))?;

    let existing_keys = runtime
        .services
        .api_keys
        .list_for_user(&admin_user.id)
        .await
        .map_err(|e| anyhow!("list admin api keys: {e}"))?;

    let active_bootstrap = existing_keys
        .into_iter()
        .find(|k| k.name == "bootstrap" && k.status == "active");

    let (agent_id, key_prefix, issued_plaintext) = if let Some(existing) = active_bootstrap {
        (existing.agent_id, existing.prefix, None)
    } else {
        let existing_agents = runtime
            .services
            .identity
            .list_agents(&admin_user.id, Some(&workspace.id))
            .await
            .map_err(|e| anyhow!("list admin agents: {e}"))?;
        let agent_id = match existing_agents
            .into_iter()
            .find(|a| a.agent.name == "Bootstrap agent" && a.agent.status == "active")
        {
            Some(existing) => existing.agent.id,
            None => {
                let created = runtime
                    .services
                    .identity
                    .create_agent(&admin_user.id, "Bootstrap agent", Some(&workspace.id), None)
                    .await
                    .map_err(|e| anyhow!("create bootstrap agent: {e}"))?;
                created.agent.id
            }
        };
        let (cred, raw_key) = runtime
            .services
            .api_keys
            .create(
                &admin_user.id,
                CreateApiKeyOptions {
                    workspace_id: workspace.id.clone(),
                    agent_id: agent_id.clone(),
                    name: "bootstrap".into(),
                    capabilities: None,
                    expires_at: None,
                },
            )
            .await
            .map_err(|e| anyhow!("create bootstrap api key: {e}"))?;
        (agent_id, cred.prefix, Some(raw_key))
    };

    let generation = runtime
        .services
        .generations
        .ensure_active(&admin_user.id, &workspace.id)
        .await
        .map_err(|e| anyhow!("ensure active memory generation: {e}"))?;

    let encryptor = AesGcmEncryptor::new(&runtime.config.master_key)
        .map_err(|e| anyhow!("initialize master key encryptor: {e}"))?;
    let admin_token_ciphertext = encryptor
        .encrypt(runtime.config.admin_token.as_bytes())
        .map_err(|e| anyhow!("encrypt admin token check: {e}"))?;
    let model_count = runtime.models.list().len();

    tracing::info!(
        admin_user_id = %admin_user.id,
        workspace_id = %workspace.id,
        agent_id = %agent_id,
        bootstrap_api_key_prefix = %key_prefix,
        bootstrap_api_key_issued = issued_plaintext.is_some(),
        active_generation_id = %generation.generation_id,
        models_count = model_count,
        admin_token_ciphertext_len = admin_token_ciphertext.len(),
        "admin bootstrap seed complete"
    );

    Ok(SeedSummary {
        admin_user_id: admin_user.id,
        workspace_id: workspace.id,
        agent_id,
        bootstrap_api_key_prefix: key_prefix,
        bootstrap_api_key_issued: issued_plaintext.is_some(),
        bootstrap_api_key: issued_plaintext,
        active_generation_id: generation.generation_id,
        model_count,
    })
}

// ============================================================================
// 6. extractor
// ============================================================================

pub async fn run_extractor(args: ExtractorArgs) -> Result<()> {
    let cfg = Config::load().unwrap_or_default();
    init_tracing(&cfg.log_level, &cfg.otlp_http_endpoint);

    let splitter = Splitter::from_str(&args.splitter)
        .map_err(|e| anyhow!("invalid --splitter {:?}: {e}", args.splitter))?;

    let mut gliner_cfg = match args.model_path {
        Some(dir) => GlinerConfig::from_local_dir(args.model, args.revision, splitter, dir),
        None => GlinerConfig::from_hf(args.model, args.revision, splitter),
    };
    gliner_cfg.onnx_filename = args.onnx_file;
    gliner_cfg.classifier_onnx_path = args.classifier_path;
    if let Some(threshold) = args.threshold {
        gliner_cfg.threshold = threshold;
    }
    if let Some(threads) = args.threads.filter(|&n| n > 0) {
        gliner_cfg.intra_threads = Some(threads);
    }

    let extractor = GlinerOnnxExtractor::load(gliner_cfg)
        .map_err(|e| anyhow!("load GLiNER ONNX extractor: {e}"))?;
    let http_cfg = HttpConfig::new(args.token)
        .map_err(|e| anyhow!("invalid extractor HTTP config: {e}"))?
        .with_source_wait(Duration::from_secs(args.source_wait_secs.max(1)))
        .with_max_waiters(args.max_waiters.max(1));
    let state = ExtractorState::new(Arc::new(extractor), http_cfg)
        .map_err(|e| anyhow!("initialize extractor HTTP state: {e}"))?;

    let addr: SocketAddr = format!("{}:{}", args.host.trim(), args.port)
        .parse()
        .with_context(|| format!("invalid extractor bind address {}:{}", args.host, args.port))?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind extractor HTTP listener on {addr}"))?;

    tracing::info!(
        addr = %listener.local_addr()?,
        code_sha256 = state.code_sha256(),
        "starting standalone pure-Rust ONNX GLiNER extractor server"
    );

    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("extractor HTTP server exited with error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use memstation_transport::pb::health_service_client::HealthServiceClient;
    use serde_json::Value;
    use uuid::Uuid;

    fn test_config(tmp: &std::path::Path) -> Config {
        Config {
            deletion_journal_path: tmp.join("deletion.jsonl").to_string_lossy().into_owned(),
            multimodal: memstation_config::MultimodalConfig {
                storage_local_root: tmp.join("blobs").to_string_lossy().into_owned(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn seed_is_idempotent_and_creates_admin_workspace_agent_key_and_settings() {
        let tmp = std::env::temp_dir().join(format!("memstation-seed-test-{}", Uuid::new_v4()));
        let runtime = AppRuntime::build(test_config(&tmp), RuntimeOptions::for_seed(false))
            .await
            .unwrap();

        let first = seed_runtime(&runtime, "Admin").await.unwrap();
        assert_eq!(first.admin_user_id, "admin");
        assert!(first.bootstrap_api_key_issued);
        assert!(first.bootstrap_api_key.is_some());
        assert!(!first.active_generation_id.is_empty());
        assert!(first.model_count >= 3);

        // Second seed call must be idempotent and NOT mint another bootstrap API key.
        let second = seed_runtime(&runtime, "Admin").await.unwrap();
        assert_eq!(second.admin_user_id, first.admin_user_id);
        assert_eq!(second.workspace_id, first.workspace_id);
        assert_eq!(second.agent_id, first.agent_id);
        assert_eq!(
            second.bootstrap_api_key_prefix,
            first.bootstrap_api_key_prefix
        );
        assert!(!second.bootstrap_api_key_issued);
        assert!(second.bootstrap_api_key.is_none());

        runtime.close().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn seed_verify_recovery_validates_and_fails_closed_on_tampered_journal() {
        let tmp = std::env::temp_dir().join(format!("memstation-rec-cli-{}", Uuid::new_v4()));
        let cfg = test_config(&tmp);

        // Initialize a clean journal first via normal runtime boot.
        let init_rt = AppRuntime::build(cfg.clone(), RuntimeOptions::for_seed(false))
            .await
            .unwrap();
        init_rt.close().await;

        // Verify-recovery succeeds on untouched journal and creates NO users.
        let check_rt = AppRuntime::build(cfg.clone(), RuntimeOptions::for_seed(true))
            .await
            .unwrap();
        run_recovery_check(&check_rt).await.unwrap();
        assert!(check_rt.services.users.list(10).await.unwrap().is_empty());
        check_rt.close().await;

        // Tamper with the journal file -> verify-recovery MUST fail closed.
        let jpath = tmp.join("deletion.jsonl");
        let content = std::fs::read_to_string(&jpath).unwrap();
        std::fs::write(&jpath, content.replace("\"version\":1", "\"version\":9")).unwrap();

        let bad_rt = AppRuntime::build(cfg, RuntimeOptions::for_seed(true))
            .await
            .unwrap();
        assert!(run_recovery_check(&bad_rt).await.is_err());
        bad_rt.close().await;

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn seed_and_in_memory_serve_smoke_test_http_health_and_grpc_health() {
        let tmp = std::env::temp_dir().join(format!("memstation-serve-smoke-{}", Uuid::new_v4()));
        let runtime = AppRuntime::build(test_config(&tmp), RuntimeOptions::for_serve())
            .await
            .unwrap();
        let seeded = seed_runtime(&runtime, "Admin").await.unwrap();
        let api_key = seeded
            .bootstrap_api_key
            .expect("bootstrap API key should be issued");

        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let grpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let grpc_addr = grpc_listener.local_addr().unwrap();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runtime = Arc::new(runtime);
        let rt_for_task = Arc::clone(&runtime);
        let server_task = tokio::spawn(async move {
            serve_with_listeners(
                &rt_for_task,
                http_listener,
                Some(grpc_listener),
                shutdown_rx,
            )
            .await
        });

        let client = reqwest::Client::new();

        // 1. GET /health/live
        let live: Value = client
            .get(format!("http://{http_addr}/health/live"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(live["status"], "live");
        assert_eq!(live["mode"], "gateway");

        // 2. GET /health/ready
        let ready: Value = client
            .get(format!("http://{http_addr}/health/ready"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["services"]["postgres"], "ok");
        assert_eq!(ready["services"]["redis"], "ok");
        assert_eq!(ready["services"]["vector_store"], "ok");
        assert_eq!(ready["services"]["local_reranker"], "ok");

        // 3. GET /v1/models authenticated with seeded bootstrap API key
        let models_resp: Value = client
            .get(format!("http://{http_addr}/v1/models"))
            .header("Authorization", format!("Bearer {api_key}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            models_resp["data"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty())
        );

        // 4. POST /api/admin/login with configured admin token
        let login_resp: Value = client
            .post(format!("http://{http_addr}/api/admin/login"))
            .json(&json!({ "token": runtime.config.admin_token }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(login_resp["authenticated"], true);

        // 5. gRPC HealthService::get_status
        let mut grpc_client = HealthServiceClient::connect(format!("http://{grpc_addr}"))
            .await
            .unwrap();
        let grpc_health = grpc_client.get_status(()).await.unwrap().into_inner();
        assert_eq!(grpc_health.status, "ready");
        assert_eq!(grpc_health.components.len(), 4);

        // 6. Clean graceful shutdown
        let _ = shutdown_tx.send(true);
        server_task.await.unwrap().unwrap();
        runtime.close().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
