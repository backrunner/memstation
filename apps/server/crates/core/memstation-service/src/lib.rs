//! MemStation business services layer.
//!
//! Integrates `memstation-domain`, `memstation-config`, `memstation-cache`,
//! `memstation-store`, `memstation-provider`, `memstation-metal` (in-process Apple Silicon GPU
//! reranking & causal embeddings), and `memstation-extractor` (in-process ONNX Runtime GLiNER).

pub mod admin;
pub mod aibroker;
pub mod analysis;
pub mod apikey;
pub mod audit;
pub mod connectionconfig;
pub mod conversation;
pub mod embedding;
pub mod gateway;
pub mod identity;
pub mod ingestion;
pub mod lifecycle;
pub mod memory;
pub mod memorycontrol;
pub mod memorygen;
pub mod memoryllm;
pub mod multimodal;
pub mod ports;
pub mod processing;
pub mod providerconfig;
pub mod rerank;
pub mod settings;
pub mod systemconfig;
pub mod usage;
pub mod user;

use std::sync::Arc;
use std::time::Duration;

use memstation_cache::JsonStore;
use memstation_config::{AesGcmEncryptor, Config, ModelRegistry, RateLimiter};
use memstation_domain::DomainResult;
use memstation_extractor::AsyncSpanExtractor;
use memstation_metal::LocalRuntimeManager;
use memstation_provider::{InputPreparedAdapter, ProviderAdapter, ProviderRegistry};
use memstation_store::{
    AICallRepository, APIKeyRepository, AuditRepository, BlobStore, ConversationRepository,
    DeletionJournal, IdentityRepository, IngestionRepository, LifecycleRepository, MediaRepository,
    MemoryGenerationRepository, MemoryRepository, ProviderConfigRepository, SettingsRepository,
    SystemConfigRepository, UserRepository, VectorStore,
};

pub use admin::{
    AdminOverview, AdminService, AdminUserDetail, AdminUserSummary, ConversationMemoryView,
    MemoryPreview,
};
pub use aibroker::{
    AiBrokerClient, AiBrokerConfig, AiUsageBucket, AiUsageReport, AiUsageService, BrokerScope,
};
pub use analysis::{
    AnalysisInput, AnalysisResult, AnalysisService, AnalysisSource, ExtractedEpisode,
    ExtractedFact, ExtractedGenericItem, ExtractedItem, ExtractedRelation, ExtractionBatch,
    MemoryScoreOutput, MemoryWritePolicy, QuoteRef, SummaryOutput, conversation_session_time,
};
pub use apikey::{ApiKeyService, CreateApiKeyOptions, CredentialAccess};
pub use audit::{AuditListOptions, AuditService};
pub use connectionconfig::{
    ConnectionConfigService, ConnectionConfigSnapshot, ConnectionUpdateInput,
    DatabaseConnectionSnapshot, mask_database_url,
};
pub use conversation::{
    ConversationService, EVENT_CONVERSATION_FINALIZED, build_conversation_segments,
};
pub use embedding::EmbeddingService;
pub use gateway::{DEFAULT_TOOL_ROUNDS, GatewayService, ToolRuntime};
pub use identity::{IdentityService, effective_capabilities, validate_capabilities, validate_name};
pub use ingestion::{IngestionService, validate_batch};
pub use lifecycle::{LifecycleService, ReadyCheckFn};
pub use memory::{
    DebugSearchResult, EvidenceConfig, EvidenceCoverage, EvidenceDiagnostics, EvidenceOptions,
    EvidencePacket, MemoryEngine, MemoryService, RelationRecallConfig, RerankAdmissionCounts,
    RerankAdmissionDiagnostics, RerankConfig, RerankDiagnostics, ScoreComponents, SearchCandidate,
    SearchTimings, SearchVariant, SeedAdmissionDiagnostics,
};
pub use memorycontrol::MemoryControlService;
pub use memorygen::{CreateRebuildInput, MemoryGenerationService};
pub use memoryllm::{
    DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MIN_OUTPUT_TOKENS, MAX_MEMORY_LLM_INPUT_BYTES,
    MemoryLlmClient, MemoryLlmGenerator, MemoryLlmOptions, MemoryLlmRequest, MemoryLlmRole,
    extract_json_object, generate_validated,
};
pub use multimodal::MultimodalService;
pub use ports::{
    Embedder, NoopTaskPublisher, QueryEntities, QueryEntityExtractor, RecallWatermarkReader,
    Reranker, SourceContextReader, SourceContextTurn, TaskPublisher,
};
pub use processing::{ProcessingService, processing_policy_from_config};
pub use providerconfig::{
    ProviderConfigDiagnostic, ProviderConfigService, ProviderConfigSummary, ProviderConfigUpdate,
    ProviderScope, validate_provider_base_url,
};
pub use rerank::{RerankService, ServiceCacheStats};
pub use settings::{
    EmbeddingRuntimeOverride, SettingsService, UserSettingsSnapshot, UserSettingsUpdate,
};
pub use systemconfig::{
    DEFAULT_SYSTEM_SETTING_ID, RelationRecallHook, RerankConfigHook, SystemConfigHooks,
    SystemConfigPatch, SystemConfigService, SystemConfigSnapshot, SystemFieldMeta,
};
pub use usage::UsageService;
pub use user::UserService;

/// Storage and runtime dependencies required to assemble a complete [`Services`] bundle.
pub struct ServiceDeps {
    pub config: Config,
    pub memory_repo: Arc<dyn MemoryRepository>,
    pub conversation_repo: Arc<dyn ConversationRepository>,
    pub vector_store: Option<Arc<dyn VectorStore>>,
    pub api_key_repo: Arc<dyn APIKeyRepository>,
    pub user_repo: Arc<dyn UserRepository>,
    pub settings_repo: Arc<dyn SettingsRepository>,
    pub audit_repo: Arc<dyn AuditRepository>,
    pub ingestion_repo: Arc<dyn IngestionRepository>,
    pub lifecycle_repo: Arc<dyn LifecycleRepository>,
    pub identity_repo: Arc<dyn IdentityRepository>,
    pub generation_repo: Arc<dyn MemoryGenerationRepository>,
    pub ai_call_repo: Arc<dyn AICallRepository>,
    pub media_repo: Arc<dyn MediaRepository>,
    pub system_config_repo: Option<Arc<dyn SystemConfigRepository>>,
    pub provider_config_repo: Option<Arc<dyn ProviderConfigRepository>>,
    pub blob_store: Option<Arc<dyn BlobStore>>,
    pub deletion_journal: Option<Arc<dyn DeletionJournal>>,
    pub cache: Option<JsonStore>,
    pub local_runtime: Option<Arc<LocalRuntimeManager>>,
    pub span_extractor: Option<Arc<dyn AsyncSpanExtractor>>,
    pub task_publisher: Option<Arc<dyn TaskPublisher>>,
    pub model_registry: Option<Arc<ModelRegistry>>,
    pub rate_limiter: Option<Arc<RateLimiter>>,
}

/// Unified service container wired for `memstation-worker`, `memstation-transport`, and `memstation-cli`.
pub struct Services {
    pub provider_config: Arc<ProviderConfigService>,
    pub system_config: Arc<SystemConfigService>,
    pub connection_config: Arc<ConnectionConfigService>,
    pub settings: Arc<SettingsService>,
    pub audit: Arc<AuditService>,
    pub users: Arc<UserService>,
    pub usage: Arc<UsageService>,
    pub identity: Arc<IdentityService>,
    pub api_keys: Arc<ApiKeyService>,
    pub providers: Arc<ProviderRegistry>,
    pub internal_providers: Arc<ProviderRegistry>,
    pub rerank: Arc<RerankService>,
    pub embedding: Arc<EmbeddingService>,
    pub processing: Arc<ProcessingService>,
    pub generations: Arc<MemoryGenerationService>,
    pub multimodal: Arc<MultimodalService>,
    pub ingestion: Arc<IngestionService>,
    pub memory_engine: Arc<MemoryEngine>,
    pub memory: Arc<MemoryService>,
    pub conversations: Arc<ConversationService>,
    pub tool_runtime: Arc<ToolRuntime>,
    pub gateway: Arc<GatewayService>,
    pub memory_llm: Arc<MemoryLlmClient>,
    pub analysis: Arc<AnalysisService>,
    pub lifecycle: Arc<LifecycleService>,
    pub memory_control: Arc<MemoryControlService>,
    pub ai_usage: Arc<AiUsageService>,
    pub admin: Arc<AdminService>,
    pub models: Arc<ModelRegistry>,
    pub local_runtime: Option<Arc<LocalRuntimeManager>>,
}

impl Services {
    /// Constructs and cross-wires all MemStation services, including live `SystemConfigHooks`.
    pub fn build(deps: ServiceDeps) -> DomainResult<Self> {
        let cfg = &deps.config;
        let broker = AiBrokerConfig::from_config(cfg)?
            .map(|config| AiBrokerClient::new(config, Arc::clone(&deps.ai_call_repo)).map(Arc::new))
            .transpose()?;
        let encryptor = AesGcmEncryptor::new(&cfg.master_key).ok();

        let provider_config = Arc::new(ProviderConfigService::from_config(
            cfg,
            deps.provider_config_repo.clone(),
            encryptor.clone(),
        ));
        let connection_config = Arc::new(ConnectionConfigService::new(cfg.database_url.clone()));
        let settings = Arc::new(SettingsService::new(
            Arc::clone(&deps.settings_repo),
            cfg,
            encryptor,
            deps.cache.clone(),
        ));
        let audit = Arc::new(AuditService::new(Arc::clone(&deps.audit_repo)));
        let users = Arc::new(UserService::new(Arc::clone(&deps.user_repo)));
        let usage = Arc::new(UsageService::new(Arc::clone(&deps.conversation_repo)));
        let identity = Arc::new(IdentityService::new(Arc::clone(&deps.identity_repo)));
        let api_keys = Arc::new(ApiKeyService::new(
            Arc::clone(&deps.api_key_repo),
            Arc::clone(&identity),
        ));

        let multimodal = Arc::new(MultimodalService::new(
            Arc::clone(&deps.media_repo),
            deps.blob_store.clone(),
            cfg.multimodal.clone(),
        ));

        let gateway_resolver = provider_config.resolver(ProviderScope::Gateway);
        let internal_resolver = provider_config.resolver(ProviderScope::Internal);
        let embedding_resolver = provider_config.resolver(ProviderScope::Embedding);
        let rerank_resolver = provider_config.resolver(ProviderScope::Rerank);

        let base_providers = ProviderRegistry::with_default_adapters(
            cfg.default_provider.clone(),
            gateway_resolver,
            cfg.provider_timeout(),
        );
        // Decorate gateway chat adapters with multimodal blob hydration.
        let mut prepared_adapters: Vec<Arc<dyn ProviderAdapter>> = Vec::new();
        for p in base_providers.registered_providers() {
            if let Ok(adapter) = base_providers.resolve(&p) {
                prepared_adapters.push(Arc::new(InputPreparedAdapter::new(
                    adapter,
                    Arc::clone(&multimodal) as Arc<dyn memstation_provider::InputPreparer>,
                )));
            }
        }
        let providers = Arc::new(ProviderRegistry::new(
            cfg.default_provider.clone(),
            prepared_adapters,
        ));
        let internal_providers = Arc::new(ProviderRegistry::with_default_adapters(
            cfg.internal_default_provider.clone(),
            internal_resolver,
            cfg.memory_llm_timeout(),
        ));

        let mut rerank_svc =
            RerankService::new(rerank_resolver, &cfg.rerank_model, cfg.provider_timeout())
                .with_ledger(Arc::clone(&deps.ai_call_repo))
                .with_broker(broker.clone());
        if let Some(ref rt) = deps.local_runtime {
            rerank_svc = rerank_svc.with_local_runtime(Arc::clone(rt));
        }
        if let Some(ref cache) = deps.cache
            && cache.is_redis_enabled()
        {
            rerank_svc = rerank_svc.with_l2_cache(cache.clone());
        }
        rerank_svc.set_processing_strategy(&cfg.processing.strategy);
        let rerank = Arc::new(rerank_svc);

        let mut embedding_svc = EmbeddingService::new(
            embedding_resolver,
            &cfg.embedding_model,
            cfg.provider_timeout(),
        )
        .with_settings(Arc::clone(&settings))
        .with_default_dimensions(cfg.embedding_dimensions)
        .with_ledger(Arc::clone(&deps.ai_call_repo))
        .with_broker(broker.clone());
        if let Some(ref rt) = deps.local_runtime {
            embedding_svc = embedding_svc.with_local_runtime(Arc::clone(rt));
        }
        if let Some(ref cache) = deps.cache
            && cache.is_redis_enabled()
        {
            embedding_svc = embedding_svc.with_l2_cache(cache.clone());
        }
        embedding_svc.set_processing_strategy(&cfg.processing.strategy);
        let embedding = Arc::new(embedding_svc);

        let processing = Arc::new(match deps.span_extractor {
            Some(ext) => ProcessingService::with_in_process(
                cfg.processing.clone(),
                ext,
                Some(Arc::clone(&deps.ai_call_repo)),
            )?,
            None => ProcessingService::new(
                cfg.processing.clone(),
                Some(Arc::clone(&deps.ai_call_repo)),
            )?,
        });

        let generations = Arc::new(MemoryGenerationService::new(
            Arc::clone(&deps.generation_repo),
            &cfg.embedding_model,
            deps.task_publisher.clone(),
        ));

        let ingestion = Arc::new(IngestionService::new(
            Arc::clone(&deps.ingestion_repo),
            Some(Arc::clone(&deps.media_repo)),
            cfg.ingestion_window_budget,
        ));

        let mut engine = MemoryEngine::new(
            Arc::clone(&deps.memory_repo),
            deps.vector_store.clone(),
            Some(Arc::clone(&embedding) as Arc<dyn Embedder>),
        )
        .with_reranker(Arc::clone(&rerank) as Arc<dyn Reranker>)
        .with_generations(Arc::clone(&generations));

        if processing.has_extractor() {
            engine =
                engine.with_entity_extractor(
                    Arc::clone(&processing) as Arc<dyn QueryEntityExtractor>,
                    Duration::from_millis(
                        cfg.processing.entity_recall_timeout_ms.clamp(1, 5000) as u64
                    ),
                );
        }
        engine.set_rerank_config(RerankConfig {
            model: cfg.rerank_model.clone(),
            stage2_model: cfg.rerank_stage2_model.clone(),
            cascade_top_k: cfg.rerank_cascade_top_k,
            candidate_selection: "balanced".into(),
            candidate_multiplier: cfg.rerank_candidate_multiplier,
            min_candidates: cfg.rerank_min_candidates,
            max_candidates: cfg.rerank_max_candidates,
        });
        engine.set_relation_recall_config(RelationRecallConfig {
            max_hops: cfg.memory_relation_max_hops,
            max_edges_per_node: cfg.memory_relation_max_edges_per_node,
            max_edges: cfg.memory_relation_max_edges,
            max_nodes: cfg.memory_relation_max_nodes,
            timeout_ms: cfg.memory_relation_timeout_ms,
            mode: "neighborhood".into(),
            hop_decay_lambda: cfg.memory_relation_hop_decay_lambda,
            hop_decay_exponent: cfg.memory_relation_hop_decay_exponent,
        });
        let memory_engine = Arc::new(engine);

        let mut mem_svc =
            MemoryService::new(Arc::clone(&memory_engine), Arc::clone(&deps.memory_repo))
                .with_generations(Arc::clone(&generations))
                .with_watermarks(Arc::clone(&ingestion) as Arc<dyn RecallWatermarkReader>);
        if let Some(ref cache) = deps.cache {
            mem_svc = mem_svc.with_cache(cache.clone());
        }
        if let Some(ref vs) = deps.vector_store {
            mem_svc = mem_svc.with_vectors(Arc::clone(vs));
        }
        let memory = Arc::new(mem_svc);

        let conversations = Arc::new(ConversationService::new(
            Arc::clone(&deps.conversation_repo),
            cfg.message_threshold,
            cfg.token_threshold,
        ));

        let tool_runtime = Arc::new(ToolRuntime::new(
            Arc::clone(&memory),
            Some(Arc::clone(&audit)),
            cfg.key_memory_write_keys.clone(),
            DEFAULT_TOOL_ROUNDS,
        ));

        let gateway = Arc::new(
            GatewayService::new(
                Arc::clone(&providers),
                Arc::clone(&memory_engine),
                Arc::clone(&conversations),
                Some(Arc::clone(&settings)),
                cfg.default_provider.clone(),
            )
            .with_tool_runtime(Arc::clone(&tool_runtime))
            .with_max_context_tokens(cfg.max_context_tokens),
        );

        let memory_llm = Arc::new(
            MemoryLlmClient::new(
                Arc::clone(&internal_providers),
                Some(Arc::clone(&settings)),
                MemoryLlmOptions {
                    strategy: cfg.processing.strategy.clone(),
                    reasoning_effort: cfg.memory_reasoning_effort.clone(),
                    temperature: None,
                    min_output_tokens: cfg.memory_min_output_tokens,
                    max_output_tokens: cfg.memory_max_output_tokens,
                    timeout: cfg.memory_llm_timeout(),
                    default_provider: cfg.internal_default_provider.clone(),
                    default_summary_model: cfg.summary_model.clone(),
                    default_analysis_model: cfg.analysis_model.clone(),
                },
            )
            .with_ledger(Arc::clone(&deps.ai_call_repo))
            .with_broker(broker.clone()),
        );

        let analysis = Arc::new(AnalysisService::new(
            Arc::clone(&memory_llm) as Arc<dyn MemoryLlmGenerator>,
            cfg.semantic_episodes_enabled,
        ));

        let lifecycle = Arc::new(LifecycleService::new(
            Arc::clone(&deps.lifecycle_repo),
            Arc::clone(&deps.memory_repo),
            deps.vector_store.clone(),
            deps.deletion_journal.clone(),
            deps.task_publisher.clone(),
        ));

        let memory_control = Arc::new(MemoryControlService::new(
            Arc::clone(&deps.lifecycle_repo),
            Arc::clone(&deps.ingestion_repo),
            deps.task_publisher.clone(),
        ));

        if let Some(client) = &broker {
            lifecycle.set_runtime(memstation_domain::MemoryRuntime {
                ai_backend: "broker".into(),
                usage_authority: "broker".into(),
                role_aliases: client.config().roles.clone(),
                embedding: client.config().embedding.clone(),
                processing: processing.policy(),
            });
        }
        let ai_usage = Arc::new(AiUsageService::new(Arc::clone(&deps.ai_call_repo), broker));

        let models = deps
            .model_registry
            .unwrap_or_else(|| Arc::new(ModelRegistry::default_registry()));

        let admin = Arc::new(
            AdminService::new(
                Arc::clone(&deps.conversation_repo),
                Arc::clone(&deps.memory_repo),
            )
            .with_settings(Arc::clone(&settings))
            .with_audit(Arc::clone(&audit))
            .with_models(Arc::clone(&models))
            .with_users(Arc::clone(&users))
            .with_api_keys(Arc::clone(&api_keys))
            .with_usage(Arc::clone(&usage))
            .with_analysis(Arc::clone(&analysis))
            .with_processing(Arc::clone(&processing))
            .with_generations(Arc::clone(&generations)),
        );

        let system_config = Arc::new(SystemConfigService::new(
            cfg,
            processing.policy(),
            deps.system_config_repo.clone(),
        ));

        // Wire live reload hooks from SystemConfigService into all runtime subsystems.
        let gw_hook = Arc::clone(&gateway);
        let ip_hook = Arc::clone(&internal_providers);
        let prov_hook = Arc::clone(&providers);
        let rerank_hook_t = Arc::clone(&rerank);
        let embed_hook_t = Arc::clone(&embedding);
        let conv_hook = Arc::clone(&conversations);
        let gw_ctx_hook = Arc::clone(&gateway);
        let set_inj_hook = Arc::clone(&settings);
        let eng_rerank_hook = Arc::clone(&memory_engine);
        let rerank_model_hook = Arc::clone(&rerank);
        let eng_rel_hook = Arc::clone(&memory_engine);
        let mm_hook = Arc::clone(&multimodal);
        let cache_hook = deps.cache.clone();
        let rl_hook = deps.rate_limiter.clone();

        system_config.set_hooks(SystemConfigHooks {
            on_default_provider: Some(Arc::new(move |p| gw_hook.set_default_provider(p))),
            on_internal_default_provider: Some(Arc::new(move |p| ip_hook.set_default_provider(p))),
            on_provider_timeout: Some(Arc::new(move |d| {
                prov_hook.set_timeout_all(d);
                rerank_hook_t.set_timeout(d);
                embed_hook_t.set_timeout(d);
            })),
            on_conversation_timeout: None,
            on_thresholds: Some(Arc::new(move |m, t| conv_hook.update_thresholds(m, t))),
            on_max_context_tokens: Some(Arc::new(move |t| gw_ctx_hook.set_max_context_tokens(t))),
            on_max_injection_tokens: Some(Arc::new(move |t| {
                set_inj_hook.update_default_max_injection_tokens(t);
            })),
            on_rerank_config: Some(Arc::new(move |m1, m2, k, mult, min_c, max_c| {
                rerank_model_hook.set_default_model(m1.clone());
                eng_rerank_hook.set_rerank_config(RerankConfig {
                    model: m1,
                    stage2_model: m2,
                    cascade_top_k: k,
                    candidate_selection: "balanced".into(),
                    candidate_multiplier: mult,
                    min_candidates: min_c,
                    max_candidates: max_c,
                });
            })),
            on_relation_recall: Some(Arc::new(move |hops, lambda, exp| {
                let mut cur = eng_rel_hook.relation_recall_config();
                cur.max_hops = hops;
                cur.hop_decay_lambda = lambda;
                cur.hop_decay_exponent = exp;
                eng_rel_hook.set_relation_recall_config(cur);
            })),
            on_rate_limit: rl_hook.map(|rl| {
                Arc::new(move |rps: u32, burst: u32| rl.update(rps as f64, burst))
                    as Arc<dyn Fn(u32, u32) + Send + Sync>
            }),
            on_cache_ttl: cache_hook.map(|c| {
                Arc::new(move |ttl: Duration| c.update_ttl(ttl))
                    as Arc<dyn Fn(Duration) + Send + Sync>
            }),
            on_cors_origins: None,
            on_multimodal: Some(Arc::new(move |mm| mm_hook.update_config(mm))),
        });

        Ok(Self {
            provider_config,
            system_config,
            connection_config,
            settings,
            audit,
            users,
            usage,
            identity,
            api_keys,
            providers,
            internal_providers,
            rerank,
            embedding,
            processing,
            generations,
            multimodal,
            ingestion,
            memory_engine,
            memory,
            conversations,
            tool_runtime,
            gateway,
            memory_llm,
            analysis,
            lifecycle,
            memory_control,
            ai_usage,
            admin,
            models,
            local_runtime: deps.local_runtime,
        })
    }

    /// Loads persisted DB overrides for provider & system configurations on startup.
    pub async fn bootstrap(&self) -> DomainResult<()> {
        self.provider_config.bootstrap().await?;
        let _ = self.system_config.bootstrap().await?;
        Ok(())
    }
}
