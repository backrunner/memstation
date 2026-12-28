//! Runtime wiring (`AppRuntime`) connecting configuration, storage, cache, queue,
//! local Metal/llama inference, ONNX GLiNER extractor, services, health checks,
//! worker runtime, scheduler, and transport `AppState`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use memstation_cache::{InvalidationHandle, JsonStore};
use memstation_config::{
    AdminSessionManager, Config, HealthRegistry, LocalRerankConfig, ModelRegistry, RateLimiter,
    init_tracing,
};
use memstation_domain::{ModelCapability, Provider, parse_model_reference, parse_rerank_model};
use memstation_extractor::{
    AsyncSpanExtractor, GlinerConfig, GlinerOnnxExtractor, InProcessExtractor, Splitter,
};
use memstation_metal::{BackendKind, LocalRuntimeConfig, LocalRuntimeManager, RuntimeMode};
use memstation_provider::sanitize_provider_error_body;
use memstation_service::{
    Embedder, ServiceDeps, Services, TaskPublisher, mask_database_url,
    processing_policy_from_config,
};
use memstation_store::{
    AICallRepository, APIKeyRepository, AuditRepository, BlobStore, ConversationRepository,
    DeletionJournal, FileDeletionJournal, IdentityRepository, InMemoryStore, InMemoryVectorStore,
    IngestionRepository, LifecycleRepository, LocalBlobStore, MediaRepository,
    MemoryGenerationRepository, MemoryRepository, MilvusVectorStore, OutboxRepository,
    PgVectorStore, PostgresStore, ProviderConfigRepository, QdrantVectorStore, SettingsRepository,
    SystemConfigRepository, UserRepository, VectorStore,
};
use memstation_transport::AppState;
use memstation_worker::{
    DeletionRecoveryDeps, InMemoryQueue, OutboxRelay, QueueBackend, QueueConfig, QueueInspector,
    RedisQueue, Scheduler, SchedulerConfig, StoreTaskAuthority, WorkerConfig, WorkerRuntime,
    WorkerServices,
};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::watch;

const DEFAULT_ADMIN_SESSION_TTL_SECS: u64 = 8 * 3600;
const DEFAULT_PG_MAX_CONNECTIONS: u32 = 20;

/// Boot options governing optional runtime subsystems per CLI role.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeOptions {
    pub manage_local_rerank: bool,
    pub start_cache_invalidation: bool,
    pub load_in_process_extractor: bool,
    pub initialize_deletion_journal: bool,
}

impl RuntimeOptions {
    pub const fn for_serve() -> Self {
        Self {
            manage_local_rerank: true,
            start_cache_invalidation: true,
            load_in_process_extractor: true,
            initialize_deletion_journal: true,
        }
    }

    pub const fn for_worker() -> Self {
        Self {
            manage_local_rerank: true,
            start_cache_invalidation: true,
            load_in_process_extractor: true,
            initialize_deletion_journal: true,
        }
    }

    pub const fn for_scheduler() -> Self {
        Self {
            manage_local_rerank: false,
            start_cache_invalidation: false,
            load_in_process_extractor: false,
            initialize_deletion_journal: true,
        }
    }

    pub const fn for_seed(verify_recovery: bool) -> Self {
        Self {
            manage_local_rerank: false,
            start_cache_invalidation: false,
            load_in_process_extractor: false,
            initialize_deletion_journal: !verify_recovery,
        }
    }
}

/// Unified repository trait handles produced identically from [`PostgresStore`] or [`InMemoryStore`].
#[derive(Clone)]
pub struct StoreHandles {
    pub memory: Arc<dyn MemoryRepository>,
    pub conversation: Arc<dyn ConversationRepository>,
    pub api_key: Arc<dyn APIKeyRepository>,
    pub user: Arc<dyn UserRepository>,
    pub settings: Arc<dyn SettingsRepository>,
    pub audit: Arc<dyn AuditRepository>,
    pub outbox: Arc<dyn OutboxRepository>,
    pub system_config: Arc<dyn SystemConfigRepository>,
    pub provider_config: Arc<dyn ProviderConfigRepository>,
    pub identity: Arc<dyn IdentityRepository>,
    pub ingestion: Arc<dyn IngestionRepository>,
    pub lifecycle: Arc<dyn LifecycleRepository>,
    pub generation: Arc<dyn MemoryGenerationRepository>,
    pub ai_call: Arc<dyn AICallRepository>,
    pub media: Arc<dyn MediaRepository>,
}

impl StoreHandles {
    fn from_store<S>(store: Arc<S>) -> Self
    where
        S: MemoryRepository
            + ConversationRepository
            + APIKeyRepository
            + UserRepository
            + SettingsRepository
            + AuditRepository
            + OutboxRepository
            + SystemConfigRepository
            + ProviderConfigRepository
            + IdentityRepository
            + IngestionRepository
            + LifecycleRepository
            + MemoryGenerationRepository
            + AICallRepository
            + MediaRepository
            + 'static,
    {
        Self {
            memory: store.clone(),
            conversation: store.clone(),
            api_key: store.clone(),
            user: store.clone(),
            settings: store.clone(),
            audit: store.clone(),
            outbox: store.clone(),
            system_config: store.clone(),
            provider_config: store.clone(),
            identity: store.clone(),
            ingestion: store.clone(),
            lifecycle: store.clone(),
            generation: store.clone(),
            ai_call: store.clone(),
            media: store,
        }
    }
}

/// Fully assembled MemStation runtime container shared across `serve`, `worker`, `scheduler`, and `seed`.
pub struct AppRuntime {
    pub config: Config,
    pub pg_pool: Option<PgPool>,
    pub stores: StoreHandles,
    pub vector_store: Arc<dyn VectorStore>,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub deletion_journal: Option<Arc<dyn DeletionJournal>>,
    pub expected_deployment_id: Option<String>,
    pub cache: JsonStore,
    pub invalidation_handle: Option<InvalidationHandle>,
    pub queue: Arc<dyn QueueBackend>,
    pub local_runtime: Option<Arc<LocalRuntimeManager>>,
    pub models: Arc<ModelRegistry>,
    pub services: Arc<Services>,
    pub app_state: Arc<AppState>,
}

impl AppRuntime {
    /// Loads [`Config`] from environment / `.env` and initializes the full runtime.
    pub async fn from_env(opts: RuntimeOptions) -> Result<Self> {
        let cfg = Config::load().map_err(|e| anyhow!("load configuration: {e}"))?;
        Self::build(cfg, opts).await
    }

    /// Initializes the full runtime from an explicit [`Config`].
    pub async fn build(mut cfg: Config, opts: RuntimeOptions) -> Result<Self> {
        init_tracing(&cfg.log_level, &cfg.otlp_http_endpoint);
        validate_ai_backend_config(&mut cfg)?;

        let health = Arc::new(HealthRegistry::new());

        // 1. Relational store & vector store (PostgreSQL when DATABASE_URL non-empty, else InMemoryStore).
        let (pg_pool, stores, vector_store) = init_storage(&cfg, &health).await?;

        // 2. Local blob storage for multimodal assets.
        let blob_store: Option<Arc<dyn BlobStore>> = if cfg.multimodal.enabled {
            let local = LocalBlobStore::from_config(&cfg.multimodal)
                .map_err(|e| anyhow!("initialize blob store: {e}"))?;
            Some(Arc::new(local) as Arc<dyn BlobStore>)
        } else {
            None
        };

        // 3. Independent HMAC-chained deletion journal.
        let (deletion_journal, expected_deployment_id) =
            init_deletion_journal(&cfg, opts.initialize_deletion_journal).await?;

        // 4. Optional in-process pure-Rust ONNX GLiNER extractor.
        let span_extractor = if opts.load_in_process_extractor {
            maybe_load_in_process_extractor(&cfg)?
        } else {
            None
        };
        let effective_policy_id = compute_effective_policy_id(&cfg, span_extractor.as_deref());

        // 5. Cache (L1 + optional Redis L2) & durable job queue (`RedisQueue` or `InMemoryQueue`).
        let (cache, invalidation_handle, queue) = init_cache_and_queue(
            &cfg,
            effective_policy_id,
            opts.start_cache_invalidation,
            &health,
        )
        .await?;

        // 6. Optional in-process Apple Silicon Metal / llama-server local inference runtime.
        let local_runtime = init_local_runtime(&mut cfg, opts.manage_local_rerank, &health).await?;

        // 7. Model registry, rate limiter, admin session manager, and wired Services bundle.
        let models = Arc::new(build_model_registry(&cfg));
        let rate_limiter = Arc::new(RateLimiter::new(
            cfg.rate_limit_rps as f64,
            cfg.rate_limit_burst,
        ));
        let session = Arc::new(AdminSessionManager::new(
            &cfg.admin_token,
            Duration::from_secs(DEFAULT_ADMIN_SESSION_TTL_SECS),
        ));

        let services = Arc::new(
            Services::build(ServiceDeps {
                config: cfg.clone(),
                memory_repo: Arc::clone(&stores.memory),
                conversation_repo: Arc::clone(&stores.conversation),
                vector_store: Some(Arc::clone(&vector_store)),
                api_key_repo: Arc::clone(&stores.api_key),
                user_repo: Arc::clone(&stores.user),
                settings_repo: Arc::clone(&stores.settings),
                audit_repo: Arc::clone(&stores.audit),
                ingestion_repo: Arc::clone(&stores.ingestion),
                lifecycle_repo: Arc::clone(&stores.lifecycle),
                identity_repo: Arc::clone(&stores.identity),
                generation_repo: Arc::clone(&stores.generation),
                ai_call_repo: Arc::clone(&stores.ai_call),
                media_repo: Arc::clone(&stores.media),
                system_config_repo: Some(Arc::clone(&stores.system_config)),
                provider_config_repo: Some(Arc::clone(&stores.provider_config)),
                blob_store: blob_store.clone(),
                deletion_journal: deletion_journal.clone(),
                cache: Some(cache.clone()),
                local_runtime: local_runtime.clone(),
                span_extractor,
                task_publisher: Some(Arc::clone(&queue) as Arc<dyn TaskPublisher>),
                model_registry: Some(Arc::clone(&models)),
                rate_limiter: Some(Arc::clone(&rate_limiter)),
            })
            .map_err(|e| anyhow!("build services: {e}"))?,
        );
        services
            .bootstrap()
            .await
            .map_err(|e| anyhow!("bootstrap services: {e}"))?;

        let app_state = Arc::new(
            AppState::new(
                Arc::clone(&services),
                Arc::clone(&queue) as Arc<dyn QueueInspector>,
                Arc::clone(&health),
                Arc::clone(&models),
                Arc::clone(&rate_limiter),
                Arc::clone(&session),
                cfg.clone(),
            )
            .with_task_publisher(Arc::clone(&queue) as Arc<dyn TaskPublisher>),
        );

        tracing::info!(
            version = %cfg.version,
            postgres = pg_pool.is_some(),
            redis = cache.is_redis_enabled(),
            vector_backend = %cfg.vector_store_backend,
            local_runtime = local_runtime.is_some(),
            providers = services.providers.registered_providers().len(),
            "memstation runtime initialized"
        );

        Ok(Self {
            config: cfg,
            pg_pool,
            stores,
            vector_store,
            blob_store,
            deletion_journal,
            expected_deployment_id,
            cache,
            invalidation_handle,
            queue,
            local_runtime,
            models,
            services,
            app_state,
        })
    }

    /// Assembles a [`WorkerRuntime`] consuming from this runtime's [`QueueBackend`].
    pub fn build_worker_runtime(&self, worker_cfg: WorkerConfig) -> WorkerRuntime {
        let mut allowed_key_memory_keys: HashSet<String> = self
            .config
            .key_memory_write_keys
            .iter()
            .chain(self.config.key_memory_auto_keys.iter())
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if allowed_key_memory_keys.is_empty() {
            allowed_key_memory_keys.insert("recent_conversation".into());
        }

        let mut ws = WorkerServices::new(
            Arc::clone(&self.stores.conversation),
            Arc::clone(&self.stores.memory),
            Arc::clone(&self.queue) as Arc<dyn TaskPublisher>,
        );
        ws.vectors = Some(Arc::clone(&self.vector_store));
        ws.embedder = Some(Arc::clone(&self.services.embedding) as Arc<dyn Embedder>);
        ws.analysis = Some(Arc::clone(&self.services.analysis));
        ws.processing = Some(Arc::clone(&self.services.processing));
        ws.generations = Some(Arc::clone(&self.services.generations));
        ws.lifecycle = Some(Arc::clone(&self.stores.lifecycle));
        ws.ingestion = Some(Arc::clone(&self.stores.ingestion));
        ws.media = Some(Arc::clone(&self.stores.media));
        ws.blobs = self.blob_store.clone();
        ws.audit = Some(Arc::clone(&self.stores.audit));
        ws.deletion_journal = self.deletion_journal.clone();
        ws.expected_deployment_id = self.expected_deployment_id.clone();
        ws.cache = Some(self.cache.clone());
        ws.embedding_model = self.config.embedding_model.clone();
        ws.embedding_dimensions = self.config.embedding_dimensions;
        ws.allowed_key_memory_keys = allowed_key_memory_keys;
        ws.semantic_episodes_enabled = self.config.semantic_episodes_enabled;

        WorkerRuntime::new(Arc::clone(&self.queue), ws, worker_cfg)
    }

    /// Builds [`DeletionRecoveryDeps`] when a deletion journal is configured.
    pub fn deletion_recovery_deps(&self) -> Option<DeletionRecoveryDeps> {
        let journal = self.deletion_journal.clone()?;
        Some(DeletionRecoveryDeps {
            journal,
            expected_deployment_id: self.expected_deployment_id.clone(),
            memories: Arc::clone(&self.stores.memory),
            vectors: Some(Arc::clone(&self.vector_store)),
            lifecycle: Some(Arc::clone(&self.stores.lifecycle)),
            media: Some(Arc::clone(&self.stores.media)),
            blobs: self.blob_store.clone(),
        })
    }

    /// Assembles a [`Scheduler`] wired with outbox relay, conversation timeout finalization,
    /// queue retry promotion, and periodic deletion journal verification.
    pub fn build_scheduler(&self, mut sched_cfg: SchedulerConfig) -> Scheduler {
        if sched_cfg.conversation_timeout.is_zero() {
            sched_cfg.conversation_timeout = self.config.conversation_timeout();
        }
        let authority = Arc::new(StoreTaskAuthority {
            conversations: Some(Arc::clone(&self.stores.conversation)),
            memories: Some(Arc::clone(&self.stores.memory)),
            generations: Some(Arc::clone(&self.stores.generation)),
            lifecycle: Some(Arc::clone(&self.stores.lifecycle)),
        });
        let relay = Arc::new(
            OutboxRelay::new(
                Arc::clone(&self.stores.outbox),
                Arc::clone(&self.queue) as Arc<dyn TaskPublisher>,
            )
            .with_authority(authority)
            .with_processing_policy(self.services.processing.policy().identity),
        );

        let mut scheduler = Scheduler::new(sched_cfg)
            .with_relay(relay)
            .with_conversations(Arc::clone(&self.services.conversations))
            .with_queue(Arc::clone(&self.queue));

        if let Some(recovery) = self.deletion_recovery_deps() {
            scheduler = scheduler.with_deletion_recovery(recovery);
        }
        scheduler
    }

    /// Gracefully closes background listeners, local GPU runtime, and database pools.
    pub async fn close(&self) {
        if let Some(handle) = &self.invalidation_handle {
            handle.shutdown().await;
        }
        self.cache.close().await;
        if let Some(rt) = &self.local_runtime {
            rt.close();
        }
        if let Some(pool) = &self.pg_pool {
            pool.close().await;
        }
    }
}

/// Async future that resolves cleanly upon `SIGINT` (Ctrl-C) or Unix `SIGTERM`.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %err, "failed to install Ctrl+C signal handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install SIGTERM signal handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("received SIGINT; initiating graceful shutdown");
        }
        _ = terminate => {
            tracing::info!("received SIGTERM; initiating graceful shutdown");
        }
    }
}

/// Spawns a signal listener publishing `true` onto a [`watch::Receiver<bool>`] on shutdown.
pub fn spawn_shutdown_watcher() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    let (tx, rx) = watch::channel(false);
    let signal_tx = tx.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = signal_tx.send(true);
    });
    (tx, rx)
}

fn validate_ai_backend_config(cfg: &mut Config) -> Result<()> {
    let backend = cfg.memory_ai_backend.trim().to_ascii_lowercase();
    match backend.as_str() {
        "" | "direct" => {
            cfg.memory_ai_backend = "direct".into();
        }
        "broker" => {
            cfg.memory_ai_backend = "broker".into();
            if cfg.memory_broker_credential.trim().is_empty()
                || cfg.memory_broker_credential == cfg.admin_token
                || cfg.memory_broker_credential == cfg.master_key
            {
                return Err(anyhow!(
                    "AI broker requires a dedicated MEMSTATION_MEMORY_BROKER_CREDENTIAL distinct from admin token and master key"
                ));
            }
            memstation_service::AiBrokerConfig::from_config(cfg)?;
            cfg.embedding_dimensions = cfg.memory_broker_embedding_dimensions as usize;
            cfg.rerank_stage2_model.clear();
            cfg.summary_model = format!("openai_compatible:{}", cfg.memory_broker_summary_alias);
            cfg.analysis_model = format!("openai_compatible:{}", cfg.memory_broker_analysis_alias);
            cfg.embedding_model =
                format!("openai_compatible:{}", cfg.memory_broker_embedding_alias);
            cfg.rerank_model = format!("rerank_compatible:{}", cfg.memory_broker_rerank_alias);
        }
        other => {
            return Err(anyhow!(
                "MEMSTATION_MEMORY_AI_BACKEND must be 'direct' or 'broker', got {other:?}"
            ));
        }
    }
    Ok(())
}

async fn init_storage(
    cfg: &Config,
    health: &HealthRegistry,
) -> Result<(Option<PgPool>, StoreHandles, Arc<dyn VectorStore>)> {
    let db_url = cfg.database_url.trim();
    let vector_backend = cfg.vector_store_backend.trim().to_ascii_lowercase();

    if !db_url.is_empty() {
        let masked = mask_database_url(db_url);
        let pool = PgPoolOptions::new()
            .max_connections(DEFAULT_PG_MAX_CONNECTIONS)
            .acquire_timeout(Duration::from_secs(10))
            .connect(db_url)
            .await
            .map_err(|e| {
                anyhow!(
                    "connect postgres ({masked}): {}",
                    sanitize_provider_error_body(&e.to_string())
                )
            })?;

        let pg_store = Arc::new(PostgresStore::new(pool.clone()));
        let ping_store = Arc::clone(&pg_store);
        health.register("postgres", move || {
            let store = Arc::clone(&ping_store);
            async move { store.ping().await.map_err(|e| e.to_string()) }
        });

        let vector_store = build_vector_store(&vector_backend, cfg, Some(pool.clone()))?;
        register_vector_health(health, Arc::clone(&vector_store));

        Ok((Some(pool), StoreHandles::from_store(pg_store), vector_store))
    } else {
        tracing::info!("DATABASE_URL is empty; running with InMemoryStore + InMemoryVectorStore");
        let mem_store = Arc::new(InMemoryStore::new());
        health.register("postgres", || async { Ok(()) });

        let vector_store = build_vector_store(&vector_backend, cfg, None)?;
        register_vector_health(health, Arc::clone(&vector_store));

        Ok((None, StoreHandles::from_store(mem_store), vector_store))
    }
}

fn build_vector_store(
    backend: &str,
    cfg: &Config,
    pg_pool: Option<PgPool>,
) -> Result<Arc<dyn VectorStore>> {
    match backend {
        "qdrant" => {
            let api_key = env_opt("QDRANT_API_KEY");
            let store = QdrantVectorStore::new(&cfg.qdrant_url, "memstation_memories", api_key)
                .map_err(|e| anyhow!("configure QdrantVectorStore: {e}"))?;
            Ok(Arc::new(store))
        }
        "milvus" => {
            let token = env_opt("MILVUS_TOKEN");
            let store = MilvusVectorStore::new(&cfg.milvus_url, "memstation_memories", token)
                .map_err(|e| anyhow!("configure MilvusVectorStore: {e}"))?;
            Ok(Arc::new(store))
        }
        "" | "pgvector" => match pg_pool {
            Some(pool) => Ok(Arc::new(PgVectorStore::new(pool))),
            None => Ok(Arc::new(InMemoryVectorStore::new())),
        },
        "memory" | "inmemory" => Ok(Arc::new(InMemoryVectorStore::new())),
        other => Err(anyhow!("unsupported VECTOR_STORE_BACKEND: {other}")),
    }
}

fn register_vector_health(health: &HealthRegistry, vector_store: Arc<dyn VectorStore>) {
    health.register("vector_store", move || {
        let vs = Arc::clone(&vector_store);
        async move { vs.health().await.map_err(|e| e.to_string()) }
    });
}

async fn init_deletion_journal(
    cfg: &Config,
    initialize: bool,
) -> Result<(Option<Arc<dyn DeletionJournal>>, Option<String>)> {
    let path = cfg.deletion_journal_path.trim();
    if path.is_empty() {
        return Ok((None, None));
    }
    let secret = if !cfg.deletion_journal_key.trim().is_empty() {
        cfg.deletion_journal_key.trim()
    } else {
        cfg.master_key.trim()
    };
    if secret.is_empty() {
        return Ok((None, None));
    }

    let journal = Arc::new(
        FileDeletionJournal::new(path, secret)
            .map_err(|e| anyhow!("configure deletion journal: {e}"))?,
    );
    let deployment_id = if initialize {
        let dep = journal
            .initialize(None)
            .await
            .map_err(|e| anyhow!("initialize deletion journal ({path}): {e}"))?;
        Some(dep)
    } else {
        None
    };

    Ok((Some(journal as Arc<dyn DeletionJournal>), deployment_id))
}

fn maybe_load_in_process_extractor(cfg: &Config) -> Result<Option<Arc<dyn AsyncSpanExtractor>>> {
    if !cfg.processing.extractor_url.trim().is_empty() {
        return Ok(None);
    }

    let explicit_in_process = env_bool("MEMSTATION_EXTRACTOR_IN_PROCESS", false);
    let model_path = env_opt("MEMSTATION_EXTRACTOR_MODEL_PATH");
    let strategy = cfg.processing.strategy.trim().to_ascii_lowercase();
    let needs_local_extractor = explicit_in_process
        || model_path.is_some()
        || (matches!(strategy.as_str(), "lightweight" | "hybrid")
            && !cfg.processing.model.trim().is_empty()
            && !cfg.processing.revision.trim().is_empty());

    if !needs_local_extractor {
        return Ok(None);
    }

    let extractor = if explicit_in_process && cfg.processing.model.trim().is_empty() {
        GlinerOnnxExtractor::from_env()
            .map_err(|e| anyhow!("load in-process GLiNER ONNX extractor from env: {e}"))?
    } else {
        let model = if !cfg.processing.model.trim().is_empty() {
            cfg.processing.model.clone()
        } else {
            env_opt("MEMSTATION_EXTRACTOR_MODEL").ok_or_else(|| {
                anyhow!("MEMSTATION_MEMORY_PROCESSING_MODEL or MEMSTATION_EXTRACTOR_MODEL is required for in-process extraction")
            })?
        };
        let revision = if !cfg.processing.revision.trim().is_empty() {
            cfg.processing.revision.clone()
        } else {
            env_opt("MEMSTATION_EXTRACTOR_REVISION").ok_or_else(|| {
                anyhow!("MEMSTATION_MEMORY_PROCESSING_REVISION or MEMSTATION_EXTRACTOR_REVISION is required for in-process extraction")
            })?
        };
        let splitter_raw = if !cfg.processing.splitter.trim().is_empty() {
            cfg.processing.splitter.as_str()
        } else {
            "char"
        };
        let splitter = Splitter::from_str(splitter_raw)
            .map_err(|e| anyhow!("invalid extractor splitter {splitter_raw:?}: {e}"))?;

        let mut gliner_cfg = match model_path {
            Some(dir) => {
                GlinerConfig::from_local_dir(model, revision, splitter, PathBuf::from(dir))
            }
            None => GlinerConfig::from_hf(model, revision, splitter),
        };
        if let Some(onnx) = env_opt("MEMSTATION_EXTRACTOR_ONNX_FILE") {
            gliner_cfg.onnx_filename = Some(onnx);
        }
        if let Some(cls) = env_opt("MEMSTATION_EXTRACTOR_CLASSIFIER_PATH") {
            gliner_cfg.classifier_onnx_path = Some(PathBuf::from(cls));
        }
        if let Some(thresh) =
            env_opt("MEMSTATION_EXTRACTOR_THRESHOLD").and_then(|v| v.parse::<f32>().ok())
        {
            gliner_cfg.threshold = thresh;
        }
        if let Some(threads) = env_opt("MEMSTATION_EXTRACTOR_THREADS")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
        {
            gliner_cfg.intra_threads = Some(threads);
        }
        GlinerOnnxExtractor::load(gliner_cfg)
            .map_err(|e| anyhow!("load in-process GLiNER ONNX extractor: {e}"))?
    };

    Ok(Some(
        Arc::new(InProcessExtractor::with_defaults(Arc::new(extractor)))
            as Arc<dyn AsyncSpanExtractor>,
    ))
}

fn compute_effective_policy_id(
    cfg: &Config,
    span_extractor: Option<&dyn AsyncSpanExtractor>,
) -> String {
    let mut proc_cfg = cfg.processing.clone();
    if let Some(ext) = span_extractor {
        let ident = ext.identity();
        if proc_cfg.model.trim().is_empty() {
            proc_cfg.model = ident.model;
        }
        if proc_cfg.revision.trim().is_empty() {
            proc_cfg.revision = ident.revision;
        }
        if proc_cfg.splitter.trim().is_empty() {
            proc_cfg.splitter = ident.splitter;
        }
    }
    processing_policy_from_config(&proc_cfg).identity
}

async fn init_cache_and_queue(
    cfg: &Config,
    processing_policy_id: String,
    start_invalidation: bool,
    health: &HealthRegistry,
) -> Result<(JsonStore, Option<InvalidationHandle>, Arc<dyn QueueBackend>)> {
    let redis_url = cfg.redis_url.trim();
    let queue_cfg = QueueConfig {
        processing_policy_id,
        ..QueueConfig::default()
    };

    if !redis_url.is_empty() {
        let cache = JsonStore::from_redis_url(Some(redis_url), cfg.cache_ttl())
            .context("initialize Redis JsonStore")?;
        let invalidation_handle = if start_invalidation {
            Some(cache.start_invalidation_listener().await)
        } else {
            None
        };
        let queue: Arc<dyn QueueBackend> = Arc::new(
            RedisQueue::from_url(redis_url, queue_cfg)
                .map_err(|e| anyhow!("initialize RedisQueue: {e}"))?,
        );
        let health_queue = Arc::clone(&queue);
        health.register("redis", move || {
            let q = Arc::clone(&health_queue);
            async move { q.health().await.map_err(|e| e.to_string()) }
        });
        Ok((cache, invalidation_handle, queue))
    } else {
        tracing::info!("REDIS_URL is empty; running with L1-only JsonStore + InMemoryQueue");
        let cache = JsonStore::in_memory(cfg.cache_ttl());
        let queue: Arc<dyn QueueBackend> = Arc::new(InMemoryQueue::with_config(queue_cfg));
        health.register("redis", || async { Ok(()) });
        Ok((cache, None, queue))
    }
}

async fn init_local_runtime(
    cfg: &mut Config,
    manage_local_rerank: bool,
    health: &HealthRegistry,
) -> Result<Option<Arc<LocalRuntimeManager>>> {
    if !manage_local_rerank
        || cfg.memory_ai_backend == "broker"
        || !cfg.mlx_local_url.trim().is_empty()
    {
        health.register("local_reranker", || async { Ok(()) });
        return Ok(None);
    }

    let mlx_rerank_models =
        collect_mlx_rerank_models(&[cfg.rerank_model.as_str(), cfg.rerank_stage2_model.as_str()])?;
    let mlx_embed_model =
        extract_mlx_embedding_model(&cfg.embedding_model, &cfg.rerank_local_runtime.embed_model)?;

    let mut local_cfg = map_local_runtime_config(&cfg.rerank_local_runtime)?;
    let has_mlx_models = !mlx_rerank_models.is_empty() || mlx_embed_model.is_some();

    if !has_mlx_models && !local_cfg.enabled() {
        health.register("local_reranker", || async { Ok(()) });
        return Ok(None);
    }

    if !local_cfg.enabled() && has_mlx_models {
        local_cfg.mode = RuntimeMode::Auto;
    }
    if !mlx_rerank_models.is_empty() {
        local_cfg.model = mlx_rerank_models[0].clone();
        local_cfg.extra_models = mlx_rerank_models[1..].to_vec();
    }
    if let Some(ref embed_model) = mlx_embed_model {
        local_cfg.embed_model = embed_model.clone();
    }
    if local_cfg.embed_dimensions == 0 {
        local_cfg.embed_dimensions = cfg.embedding_dimensions;
    }

    let manager = Arc::new(LocalRuntimeManager::new(local_cfg.clone()));

    if has_mlx_models {
        manager
            .ensure_models(
                &mlx_rerank_models,
                mlx_embed_model.as_deref(),
                cfg.embedding_dimensions,
            )
            .await
            .map_err(|e| anyhow!("start in-process Metal runtime: {e}"))?;
        if cfg.embedding_model.trim().is_empty()
            && let Some(ref em) = mlx_embed_model
        {
            cfg.embedding_model = format!("mlx:{em}");
        }
    } else if local_cfg.enabled() {
        let rt_health = manager
            .start()
            .await
            .map_err(|e| anyhow!("start local inference runtime: {e}"))?;
        if cfg.rerank_model.trim().is_empty()
            && let Some(active) = rt_health.active_model.as_deref()
        {
            cfg.rerank_model = match rt_health.backend {
                Some(BackendKind::Llama) => format!("rerank_compatible:{}", local_cfg.alias),
                _ => format!("mlx:{active}"),
            };
        }
        if cfg.embedding_model.trim().is_empty()
            && let Some(active_emb) = rt_health.active_embed_model.as_deref()
        {
            cfg.embedding_model = format!("mlx:{active_emb}");
        }
    }

    let check_mgr = Arc::clone(&manager);
    health.register("local_reranker", move || {
        let mgr = Arc::clone(&check_mgr);
        async move {
            let h = mgr.health();
            if h.state == "error" || h.state == "stopped" {
                Err(h
                    .error
                    .unwrap_or_else(|| format!("local_reranker state={}", h.state)))
            } else {
                Ok(())
            }
        }
    });

    Ok(Some(manager))
}

pub fn map_local_runtime_config(cfg: &LocalRerankConfig) -> Result<LocalRuntimeConfig> {
    let mode = RuntimeMode::from_str(&cfg.mode)
        .map_err(|e| anyhow!("invalid MEMSTATION_RERANK_LOCAL_RUNTIME: {e}"))?;
    Ok(LocalRuntimeConfig {
        mode,
        model: cfg.model.clone(),
        extra_models: Vec::new(),
        embed_model: cfg.embed_model.clone(),
        embed_dimensions: cfg.embed_dimensions,
        alias: cfg.alias.clone(),
        profile: "auto".into(),
        llama_bin: cfg.llama_bin.clone(),
        port: cfg.port,
        api_key: cfg.api_key.clone(),
        max_batch_docs: cfg.max_batch_docs,
        max_batch_tokens: cfg.max_batch_tokens,
        max_doc_tokens: cfg.max_doc_tokens,
        cache_limit_mb: cfg.cache_limit_mb,
        parallel: cfg.parallel,
        context_size: cfg.context_size,
        batch_size: cfg.batch_size,
        ubatch_size: cfg.ubatch_size,
        startup_timeout: Duration::from_secs(cfg.startup_timeout_seconds.max(1)),
        use_prefix_cache: !cfg.disable_prefix_cache,
        kv_cache_type: cfg.kv_cache_type.clone(),
        cache_ram_mb: cfg.cache_ram_mb,
        cache_dir: (!cfg.cache_dir.trim().is_empty())
            .then(|| std::path::PathBuf::from(cfg.cache_dir.trim())),
        doc_kv_ram_bytes: cfg.doc_kv_ram_mb.saturating_mul(1024 * 1024),
        doc_kv_disk_bytes: cfg.doc_kv_disk_mb.saturating_mul(1024 * 1024),
        doc_kv_min_tokens: cfg.doc_kv_min_tokens,
        ..LocalRuntimeConfig::default()
    }
    .normalized())
}

pub fn collect_mlx_rerank_models(models: &[&str]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in models {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (provider, model_name) = parse_rerank_model(trimmed)
            .map_err(|e| anyhow!("invalid rerank model reference {trimmed:?}: {e}"))?;
        if provider == Provider::Mlx && !out.contains(&model_name) {
            out.push(model_name);
        }
    }
    Ok(out)
}

pub fn extract_mlx_embedding_model(
    configured_model: &str,
    local_fallback: &str,
) -> Result<Option<String>> {
    let trimmed = configured_model.trim();
    if !trimmed.is_empty() {
        let (provider, model_name) = parse_model_reference(trimmed, Provider::OpenAICompatible);
        if provider == Provider::Mlx {
            if model_name.trim().is_empty() {
                return Err(anyhow!("embedding model name is required for mlx:"));
            }
            return Ok(Some(model_name));
        }
        return Ok(None);
    }
    let fallback = local_fallback.trim();
    if fallback.is_empty() {
        Ok(None)
    } else {
        Ok(Some(fallback.to_string()))
    }
}

fn build_model_registry(cfg: &Config) -> ModelRegistry {
    let registry = ModelRegistry::default_registry();
    for (raw, role, default_provider) in [
        (&cfg.chat_model, "chat", cfg.default_provider.clone()),
        (
            &cfg.summary_model,
            "summary",
            cfg.internal_default_provider.clone(),
        ),
        (
            &cfg.analysis_model,
            "analysis",
            cfg.internal_default_provider.clone(),
        ),
        (
            &cfg.embedding_model,
            "embedding",
            Provider::OpenAICompatible,
        ),
    ] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (provider, model_id) = parse_model_reference(trimmed, default_provider);
        if model_id.trim().is_empty() {
            continue;
        }
        registry.upsert(ModelCapability {
            id: model_id,
            provider,
            role: role.into(),
            supports_tools: role == "chat",
            supports_stream: role == "chat",
            input_modalities: vec!["text".into()],
        });
    }
    registry
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_bool(name: &str, default: bool) -> bool {
    env_opt(name)
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_mlx_models_and_skips_remote_providers() {
        let models = collect_mlx_rerank_models(&[
            "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8",
            "mlx:mlx-community/Qwen3-Reranker-4B-mxfp8",
            "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8",
            "cohere:rerank-v3.5",
        ])
        .unwrap();
        assert_eq!(
            models,
            vec![
                "mlx-community/Qwen3-Reranker-0.6B-mxfp8",
                "mlx-community/Qwen3-Reranker-4B-mxfp8"
            ]
        );

        assert_eq!(
            extract_mlx_embedding_model("mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8", "")
                .unwrap(),
            Some("mlx-community/Qwen3-Embedding-0.6B-mxfp8".into())
        );
        assert_eq!(
            extract_mlx_embedding_model("openai_compatible:text-embedding-3-small", "fallback")
                .unwrap(),
            None
        );
        assert_eq!(
            extract_mlx_embedding_model("", "mlx-community/Qwen3-Embedding-0.6B-mxfp8").unwrap(),
            Some("mlx-community/Qwen3-Embedding-0.6B-mxfp8".into())
        );
    }

    #[tokio::test]
    async fn in_memory_runtime_registers_all_four_health_checks() {
        let tmp = std::env::temp_dir().join(format!("memstation-rt-test-{}", uuid::Uuid::new_v4()));
        let cfg = Config {
            deletion_journal_path: tmp.join("journal.jsonl").to_string_lossy().into_owned(),
            multimodal: memstation_config::MultimodalConfig {
                storage_local_root: tmp.join("blobs").to_string_lossy().into_owned(),
                ..Default::default()
            },
            ..Default::default()
        };

        let runtime = AppRuntime::build(cfg, RuntimeOptions::for_serve())
            .await
            .expect("build in-memory runtime");

        let (all_ok, components) = runtime.app_state.health.evaluate().await;
        assert!(all_ok, "expected healthy in-memory runtime: {components:?}");
        let names: Vec<&str> = components.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["local_reranker", "postgres", "redis", "vector_store"]
        );

        runtime.close().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
