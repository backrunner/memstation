use std::env;
use std::time::Duration;

use memstation_domain::{DomainError, Provider};
use serde::{Deserialize, Serialize};

pub const DEFAULT_DEV_ADMIN_TOKEN: &str = "memstation-local-admin-token";
pub const DEFAULT_DEV_MASTER_KEY: &str = "memstation-local-master-key";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessingConfig {
    pub strategy: String,
    pub extractor_url: String,
    pub extractor_api_key: String,
    pub model: String,
    pub revision: String,
    pub splitter: String,
    pub threshold: f64,
    pub audit_rate: f64,
    pub max_semantic_bytes: i64,
    pub entity_recall_timeout_ms: i64,
}

impl Default for ProcessingConfig {
    fn default() -> Self {
        Self {
            strategy: "generative".into(),
            extractor_url: String::new(),
            extractor_api_key: String::new(),
            model: String::new(),
            revision: String::new(),
            splitter: "char".into(),
            threshold: 0.75,
            audit_rate: 0.1,
            max_semantic_bytes: 128 * 1024,
            entity_recall_timeout_ms: 200,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalRerankConfig {
    pub mode: String,
    pub model: String,
    pub embed_model: String,
    pub embed_dimensions: usize,
    pub alias: String,
    pub llama_bin: String,
    pub port: u16,
    pub api_key: String,
    pub state_file: String,
    pub max_batch_docs: usize,
    pub max_batch_tokens: usize,
    pub max_doc_tokens: usize,
    pub cache_limit_mb: usize,
    pub parallel: usize,
    pub context_size: usize,
    pub batch_size: usize,
    pub ubatch_size: usize,
    pub startup_timeout_seconds: u64,
    pub disable_prefix_cache: bool,
    pub kv_cache_type: String,
    pub cache_ram_mb: usize,
    pub cache_dir: String,
    pub doc_kv_ram_mb: usize,
    pub doc_kv_disk_mb: usize,
    pub doc_kv_min_tokens: usize,
}

impl Default for LocalRerankConfig {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            model: String::new(),
            embed_model: String::new(),
            embed_dimensions: 0,
            alias: "local-ranker".into(),
            llama_bin: "llama-server".into(),
            port: 0,
            api_key: String::new(),
            state_file: String::new(),
            max_batch_docs: 64,
            max_batch_tokens: 16384,
            max_doc_tokens: 24576,
            cache_limit_mb: 2048,
            parallel: 8,
            context_size: 32768,
            batch_size: 8192,
            ubatch_size: 4096,
            startup_timeout_seconds: 120,
            disable_prefix_cache: false,
            kv_cache_type: "q8_0".into(),
            cache_ram_mb: 2048,
            cache_dir: String::new(),
            doc_kv_ram_mb: 512,
            doc_kv_disk_mb: 4096,
            doc_kv_min_tokens: 256,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultimodalConfig {
    pub enabled: bool,
    pub storage_backend: String,
    pub storage_local_root: String,
    pub storage_bucket: String,
    pub image_model: String,
    pub audio_model: String,
    pub video_model: String,
    pub file_model: String,
    pub audio_transcription_enabled: bool,
    pub video_frame_sampling_enabled: bool,
    pub max_asset_bytes: i64,
    pub allowed_mime_types: Vec<String>,
}

impl Default for MultimodalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            storage_backend: "local".into(),
            storage_local_root: "./data/blobs".into(),
            storage_bucket: String::new(),
            image_model: String::new(),
            audio_model: String::new(),
            video_model: String::new(),
            file_model: String::new(),
            audio_transcription_enabled: true,
            video_frame_sampling_enabled: true,
            max_asset_bytes: 104_857_600,
            allowed_mime_types: vec![
                "image/png".into(),
                "image/jpeg".into(),
                "image/webp".into(),
                "application/pdf".into(),
                "text/plain".into(),
                "text/markdown".into(),
                "audio/mpeg".into(),
                "audio/wav".into(),
                "video/mp4".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub app_name: String,
    pub version: String,
    pub port: u16,
    pub grpc_port: u16,
    pub public_base_url: String,
    pub default_provider: Provider,
    pub internal_default_provider: Provider,
    pub runtime_state_path: String,
    pub database_url: String,
    pub redis_url: String,
    pub vector_store_backend: String,
    pub qdrant_url: String,
    pub milvus_url: String,
    pub chat_model: String,
    pub summary_model: String,
    pub analysis_model: String,
    pub embedding_model: String,
    pub embedding_dimensions: usize,
    pub mlx_local_url: String,
    pub mlx_local_api_key: String,
    pub semantic_episodes_enabled: bool,
    pub memory_reasoning_effort: String,
    pub memory_min_output_tokens: i32,
    pub memory_max_output_tokens: i32,
    pub memory_llm_timeout_seconds: u64,
    pub memory_ai_backend: String,
    pub memory_broker_base_url: String,
    pub memory_broker_credential: String,
    pub memory_broker_summary_alias: String,
    pub memory_broker_analysis_alias: String,
    pub memory_broker_embedding_alias: String,
    pub memory_broker_rerank_alias: String,
    pub memory_broker_embedding_model: String,
    pub memory_broker_embedding_fingerprint: String,
    pub memory_broker_embedding_dimensions: i32,
    pub conversation_timeout_minutes: u64,
    pub max_context_tokens: i32,
    pub max_injection_tokens: i32,
    pub memory_relation_max_hops: usize,
    pub memory_relation_max_edges_per_node: usize,
    pub memory_relation_max_edges: usize,
    pub memory_relation_max_nodes: usize,
    pub memory_relation_timeout_ms: u64,
    pub memory_relation_hop_decay_lambda: f64,
    pub memory_relation_hop_decay_exponent: f64,
    pub message_threshold: i32,
    pub token_threshold: i32,
    pub shutdown_timeout_seconds: u64,
    pub admin_token: String,
    pub master_key: String,
    pub deletion_journal_path: String,
    pub deletion_journal_key: String,
    pub ingestion_window_budget: i32,
    pub openai_api_key: String,
    pub anthropic_api_key: String,
    pub gemini_api_key: String,
    pub cohere_api_key: String,
    pub jina_api_key: String,
    pub openrouter_api_key: String,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
    pub gemini_base_url: String,
    pub cohere_base_url: String,
    pub jina_base_url: String,
    pub openrouter_base_url: String,
    pub embedding_api_key: String,
    pub embedding_base_url: String,
    pub rerank_api_key: String,
    pub rerank_base_url: String,
    pub rerank_model: String,
    pub rerank_stage2_model: String,
    pub rerank_cascade_top_k: usize,
    pub rerank_candidate_multiplier: usize,
    pub rerank_min_candidates: usize,
    pub rerank_max_candidates: usize,
    pub rerank_local_runtime: LocalRerankConfig,
    pub provider_timeout_seconds: u64,
    pub key_memory_write_keys: Vec<String>,
    pub key_memory_auto_keys: Vec<String>,
    pub rate_limit_rps: u32,
    pub rate_limit_burst: u32,
    pub otlp_http_endpoint: String,
    pub log_level: String,
    pub cors_allowed_origins: Vec<String>,
    pub session_cookie_secure: bool,
    pub session_cookie_cross_site: bool,
    pub cache_ttl_seconds: u64,
    pub processing: ProcessingConfig,
    pub multimodal: MultimodalConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            app_name: "memstation".into(),
            version: "0.1.0".into(),
            port: 8080,
            grpc_port: 9090,
            public_base_url: String::new(),
            default_provider: Provider::OpenAICompatible,
            internal_default_provider: Provider::OpenAICompatible,
            runtime_state_path: "./data/runtime-state.json".into(),
            database_url: String::new(),
            redis_url: String::new(),
            vector_store_backend: "pgvector".into(),
            qdrant_url: String::new(),
            milvus_url: String::new(),
            chat_model: String::new(),
            summary_model: String::new(),
            analysis_model: String::new(),
            embedding_model: String::new(),
            embedding_dimensions: 0,
            mlx_local_url: String::new(),
            mlx_local_api_key: String::new(),
            semantic_episodes_enabled: false,
            memory_reasoning_effort: String::new(),
            memory_min_output_tokens: 16384,
            memory_max_output_tokens: 65536,
            memory_llm_timeout_seconds: 300,
            memory_ai_backend: "direct".into(),
            memory_broker_base_url: String::new(),
            memory_broker_credential: String::new(),
            memory_broker_summary_alias: "memory.summary".into(),
            memory_broker_analysis_alias: "memory.analysis".into(),
            memory_broker_embedding_alias: "memory.embedding".into(),
            memory_broker_rerank_alias: "memory.rerank".into(),
            memory_broker_embedding_model: String::new(),
            memory_broker_embedding_fingerprint: String::new(),
            memory_broker_embedding_dimensions: 0,
            conversation_timeout_minutes: 15,
            max_context_tokens: 8192,
            max_injection_tokens: 2048,
            memory_relation_max_hops: 2,
            memory_relation_max_edges_per_node: 24,
            memory_relation_max_edges: 256,
            memory_relation_max_nodes: 128,
            memory_relation_timeout_ms: 150,
            memory_relation_hop_decay_lambda: 0.35,
            memory_relation_hop_decay_exponent: 1.25,
            message_threshold: 32,
            token_threshold: 64000,
            shutdown_timeout_seconds: 20,
            admin_token: DEFAULT_DEV_ADMIN_TOKEN.into(),
            master_key: DEFAULT_DEV_MASTER_KEY.into(),
            deletion_journal_path: "./data/deletion-journal/history.jsonl".into(),
            deletion_journal_key: String::new(),
            ingestion_window_budget: 8192,
            openai_api_key: String::new(),
            anthropic_api_key: String::new(),
            gemini_api_key: String::new(),
            cohere_api_key: String::new(),
            jina_api_key: String::new(),
            openrouter_api_key: String::new(),
            openai_base_url: "https://api.openai.com/v1".into(),
            anthropic_base_url: "https://api.anthropic.com/v1".into(),
            gemini_base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            cohere_base_url: "https://api.cohere.com/v2".into(),
            jina_base_url: "https://api.jina.ai/v1".into(),
            openrouter_base_url: "https://openrouter.ai/api/v1".into(),
            embedding_api_key: String::new(),
            embedding_base_url: "https://api.openai.com/v1".into(),
            rerank_api_key: String::new(),
            rerank_base_url: String::new(),
            rerank_model: String::new(),
            rerank_stage2_model: String::new(),
            rerank_cascade_top_k: 20,
            rerank_candidate_multiplier: 6,
            rerank_min_candidates: 30,
            rerank_max_candidates: 100,
            rerank_local_runtime: LocalRerankConfig::default(),
            provider_timeout_seconds: 60,
            key_memory_write_keys: vec!["recent_conversation".into()],
            key_memory_auto_keys: vec!["identity".into(), "preferences".into(), "projects".into()],
            rate_limit_rps: 20,
            rate_limit_burst: 40,
            otlp_http_endpoint: String::new(),
            log_level: "info".into(),
            cors_allowed_origins: Vec::new(),
            session_cookie_secure: false,
            session_cookie_cross_site: false,
            cache_ttl_seconds: 120,
            processing: ProcessingConfig::default(),
            multimodal: MultimodalConfig::default(),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self, DomainError> {
        let _ = dotenvy::dotenv();
        if env::var_os("MEMSTATION_DEV_API_KEY").is_some() {
            return Err(DomainError::Validation(
                "MEMSTATION_DEV_API_KEY is unsupported; issue a credential for a registered agent"
                    .into(),
            ));
        }
        for deprecated in [
            "MEMSTATION_RERANK_SCORE_POLICY",
            "MEMSTATION_RERANK_BLEND_WEIGHT",
        ] {
            if env::var_os(deprecated).is_some() {
                return Err(DomainError::Validation(format!(
                    "unsupported environment variable: {deprecated}; configure RERANK_MODEL and candidate limits"
                )));
            }
        }

        if env::var_os("MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_ENABLED").is_some() {
            return Err(DomainError::Validation(
                "MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_ENABLED is unsupported; entity-assisted retrieval is always active".into(),
            ));
        }

        let mut cfg = Self::default();
        cfg.app_name = env_str("MEMSTATION_APP_NAME", &cfg.app_name);
        cfg.version = env_str("MEMSTATION_VERSION", &cfg.version);
        cfg.port = env_parse("MEMSTATION_PORT", cfg.port);
        cfg.grpc_port = env_parse("MEMSTATION_GRPC_PORT", cfg.grpc_port);
        cfg.public_base_url = env_str("MEMSTATION_PUBLIC_BASE_URL", &cfg.public_base_url);
        if let Some(p) = env_opt("MEMSTATION_DEFAULT_PROVIDER").and_then(|v| Provider::parse(&v)) {
            cfg.default_provider = p;
        }
        if let Some(p) =
            env_opt("MEMSTATION_INTERNAL_DEFAULT_PROVIDER").and_then(|v| Provider::parse(&v))
        {
            cfg.internal_default_provider = p;
        }
        cfg.runtime_state_path = env_str("MEMSTATION_RUNTIME_STATE_PATH", &cfg.runtime_state_path);
        cfg.database_url = env_str("DATABASE_URL", &cfg.database_url);
        cfg.redis_url = env_str("REDIS_URL", &cfg.redis_url);
        cfg.vector_store_backend = env_str("VECTOR_STORE_BACKEND", &cfg.vector_store_backend);
        cfg.qdrant_url = env_str("QDRANT_URL", &cfg.qdrant_url);
        cfg.milvus_url = env_str("MILVUS_URL", &cfg.milvus_url);
        cfg.chat_model = env_str("CHAT_MODEL", &cfg.chat_model);
        cfg.summary_model = env_str("SUMMARY_MODEL", &cfg.summary_model);
        cfg.analysis_model = env_str("ANALYSIS_MODEL", &cfg.analysis_model);
        cfg.embedding_model = env_str("EMBEDDING_MODEL", &cfg.embedding_model);
        cfg.embedding_dimensions =
            env_parse("MEMSTATION_EMBEDDING_DIMENSIONS", cfg.embedding_dimensions);
        cfg.mlx_local_url = env_str("MEMSTATION_MLX_LOCAL_URL", &cfg.mlx_local_url);
        cfg.mlx_local_api_key = env_str("MEMSTATION_MLX_LOCAL_API_KEY", &cfg.mlx_local_api_key);
        cfg.semantic_episodes_enabled = env_bool(
            "MEMSTATION_SEMANTIC_EPISODES_ENABLED",
            cfg.semantic_episodes_enabled,
        );
        cfg.memory_reasoning_effort = env_str(
            "MEMSTATION_MEMORY_REASONING_EFFORT",
            &cfg.memory_reasoning_effort,
        );
        cfg.memory_min_output_tokens = env_parse(
            "MEMSTATION_MEMORY_MIN_OUTPUT_TOKENS",
            cfg.memory_min_output_tokens,
        );
        cfg.memory_max_output_tokens = env_parse(
            "MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS",
            cfg.memory_max_output_tokens,
        );
        cfg.memory_llm_timeout_seconds = env_parse(
            "MEMSTATION_MEMORY_LLM_TIMEOUT_SECONDS",
            cfg.memory_llm_timeout_seconds,
        );
        cfg.memory_ai_backend = env_str("MEMSTATION_MEMORY_AI_BACKEND", &cfg.memory_ai_backend);
        cfg.memory_broker_base_url = env_str(
            "MEMSTATION_MEMORY_BROKER_BASE_URL",
            &cfg.memory_broker_base_url,
        );
        cfg.memory_broker_credential = env_str(
            "MEMSTATION_MEMORY_BROKER_CREDENTIAL",
            &cfg.memory_broker_credential,
        );
        cfg.memory_broker_summary_alias = env_str(
            "MEMSTATION_MEMORY_BROKER_SUMMARY_ALIAS",
            &cfg.memory_broker_summary_alias,
        );
        cfg.memory_broker_analysis_alias = env_str(
            "MEMSTATION_MEMORY_BROKER_ANALYSIS_ALIAS",
            &cfg.memory_broker_analysis_alias,
        );
        cfg.memory_broker_embedding_alias = env_str(
            "MEMSTATION_MEMORY_BROKER_EMBEDDING_ALIAS",
            &cfg.memory_broker_embedding_alias,
        );
        cfg.memory_broker_rerank_alias = env_str(
            "MEMSTATION_MEMORY_BROKER_RERANK_ALIAS",
            &cfg.memory_broker_rerank_alias,
        );
        cfg.memory_broker_embedding_model = env_str(
            "MEMSTATION_MEMORY_BROKER_EMBEDDING_MODEL",
            &cfg.memory_broker_embedding_model,
        );
        cfg.memory_broker_embedding_fingerprint = env_str(
            "MEMSTATION_MEMORY_BROKER_EMBEDDING_FINGERPRINT",
            &cfg.memory_broker_embedding_fingerprint,
        );
        cfg.memory_broker_embedding_dimensions = env_parse(
            "MEMSTATION_MEMORY_BROKER_EMBEDDING_DIMENSIONS",
            cfg.memory_broker_embedding_dimensions,
        );
        cfg.conversation_timeout_minutes = env_parse(
            "CONVERSATION_TIMEOUT_MINUTES",
            cfg.conversation_timeout_minutes,
        );
        cfg.max_context_tokens = env_parse("MAX_CONTEXT_TOKENS", cfg.max_context_tokens);
        cfg.max_injection_tokens = env_parse("MAX_INJECTION_TOKENS", cfg.max_injection_tokens);
        cfg.memory_relation_max_hops = env_parse(
            "MEMSTATION_MEMORY_RELATION_MAX_HOPS",
            cfg.memory_relation_max_hops,
        );
        cfg.memory_relation_max_edges_per_node = env_parse(
            "MEMSTATION_MEMORY_RELATION_MAX_EDGES_PER_NODE",
            cfg.memory_relation_max_edges_per_node,
        );
        cfg.memory_relation_max_edges = env_parse(
            "MEMSTATION_MEMORY_RELATION_MAX_EDGES",
            cfg.memory_relation_max_edges,
        );
        cfg.memory_relation_max_nodes = env_parse(
            "MEMSTATION_MEMORY_RELATION_MAX_NODES",
            cfg.memory_relation_max_nodes,
        );
        cfg.memory_relation_timeout_ms = env_parse(
            "MEMSTATION_MEMORY_RELATION_TIMEOUT_MS",
            cfg.memory_relation_timeout_ms,
        );
        cfg.memory_relation_hop_decay_lambda = env_parse(
            "MEMSTATION_MEMORY_RELATION_HOP_DECAY_LAMBDA",
            cfg.memory_relation_hop_decay_lambda,
        );
        cfg.memory_relation_hop_decay_exponent = env_parse(
            "MEMSTATION_MEMORY_RELATION_HOP_DECAY_EXPONENT",
            cfg.memory_relation_hop_decay_exponent,
        );
        cfg.message_threshold = env_parse("MESSAGE_THRESHOLD", cfg.message_threshold);
        cfg.token_threshold = env_parse("TOKEN_THRESHOLD", cfg.token_threshold);
        cfg.shutdown_timeout_seconds = env_parse(
            "MEMSTATION_SHUTDOWN_TIMEOUT_SECONDS",
            cfg.shutdown_timeout_seconds,
        );
        cfg.admin_token = env_str("MEMSTATION_ADMIN_TOKEN", &cfg.admin_token);
        cfg.master_key = env_str("MEMSTATION_MASTER_KEY", &cfg.master_key);
        cfg.deletion_journal_path = env_str(
            "MEMSTATION_DELETION_JOURNAL_PATH",
            &cfg.deletion_journal_path,
        );
        cfg.deletion_journal_key =
            env_str("MEMSTATION_DELETION_JOURNAL_KEY", &cfg.deletion_journal_key);
        cfg.ingestion_window_budget = env_parse(
            "MEMSTATION_INGESTION_WINDOW_BUDGET",
            cfg.ingestion_window_budget,
        );

        cfg.openai_api_key = env_str("OPENAI_API_KEY", &cfg.openai_api_key);
        cfg.anthropic_api_key = env_str("ANTHROPIC_API_KEY", &cfg.anthropic_api_key);
        cfg.gemini_api_key = env_str("GEMINI_API_KEY", &cfg.gemini_api_key);
        cfg.cohere_api_key = env_str("COHERE_API_KEY", &cfg.cohere_api_key);
        cfg.jina_api_key = env_str("JINA_API_KEY", &cfg.jina_api_key);
        cfg.openrouter_api_key = env_str("OPENROUTER_API_KEY", &cfg.openrouter_api_key);
        cfg.openai_base_url = env_str("OPENAI_BASE_URL", &cfg.openai_base_url);
        cfg.anthropic_base_url = env_str("ANTHROPIC_BASE_URL", &cfg.anthropic_base_url);
        cfg.gemini_base_url = env_str("GEMINI_BASE_URL", &cfg.gemini_base_url);
        cfg.cohere_base_url = env_str("COHERE_BASE_URL", &cfg.cohere_base_url);
        cfg.jina_base_url = env_str("JINA_BASE_URL", &cfg.jina_base_url);
        cfg.openrouter_base_url = env_str("OPENROUTER_BASE_URL", &cfg.openrouter_base_url);
        cfg.embedding_api_key = env_str("EMBEDDING_API_KEY", &cfg.embedding_api_key);
        cfg.embedding_base_url = env_str("EMBEDDING_BASE_URL", &cfg.embedding_base_url);
        cfg.rerank_api_key = env_str("MEMSTATION_RERANK_API_KEY", &cfg.rerank_api_key);
        cfg.rerank_base_url = env_str("MEMSTATION_RERANK_BASE_URL", &cfg.rerank_base_url);
        cfg.rerank_model = env_str("MEMSTATION_RERANK_MODEL", &cfg.rerank_model);
        cfg.rerank_stage2_model =
            env_str("MEMSTATION_RERANK_STAGE2_MODEL", &cfg.rerank_stage2_model);
        cfg.rerank_cascade_top_k =
            env_parse("MEMSTATION_RERANK_CASCADE_TOP_K", cfg.rerank_cascade_top_k);
        cfg.rerank_candidate_multiplier = env_parse(
            "MEMSTATION_RERANK_CANDIDATE_MULTIPLIER",
            cfg.rerank_candidate_multiplier,
        );
        cfg.rerank_min_candidates = env_parse(
            "MEMSTATION_RERANK_MIN_CANDIDATES",
            cfg.rerank_min_candidates,
        );
        cfg.rerank_max_candidates = env_parse(
            "MEMSTATION_RERANK_MAX_CANDIDATES",
            cfg.rerank_max_candidates,
        );

        cfg.rerank_local_runtime.mode = env_str(
            "MEMSTATION_RERANK_LOCAL_RUNTIME",
            &cfg.rerank_local_runtime.mode,
        );
        cfg.rerank_local_runtime.model = env_str(
            "MEMSTATION_RERANK_LOCAL_MODEL",
            &cfg.rerank_local_runtime.model,
        );
        cfg.rerank_local_runtime.embed_model = env_str(
            "MEMSTATION_EMBEDDING_LOCAL_MODEL",
            &cfg.rerank_local_runtime.embed_model,
        );
        cfg.rerank_local_runtime.embed_dimensions = cfg.embedding_dimensions;
        cfg.rerank_local_runtime.alias = env_str(
            "MEMSTATION_RERANK_LOCAL_ALIAS",
            &cfg.rerank_local_runtime.alias,
        );
        cfg.rerank_local_runtime.llama_bin = env_str(
            "MEMSTATION_RERANK_LOCAL_LLAMA_BIN",
            &cfg.rerank_local_runtime.llama_bin,
        );
        cfg.rerank_local_runtime.port = env_parse(
            "MEMSTATION_RERANK_LOCAL_PORT",
            cfg.rerank_local_runtime.port,
        );
        cfg.rerank_local_runtime.max_batch_docs = env_parse(
            "MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS",
            cfg.rerank_local_runtime.max_batch_docs,
        );
        cfg.rerank_local_runtime.max_batch_tokens = env_parse(
            "MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS",
            cfg.rerank_local_runtime.max_batch_tokens,
        );
        cfg.rerank_local_runtime.max_doc_tokens = env_parse(
            "MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS",
            cfg.rerank_local_runtime.max_doc_tokens,
        );
        cfg.rerank_local_runtime.cache_limit_mb = env_parse(
            "MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB",
            cfg.rerank_local_runtime.cache_limit_mb,
        );
        cfg.rerank_local_runtime.parallel = env_parse(
            "MEMSTATION_RERANK_LOCAL_PARALLEL",
            cfg.rerank_local_runtime.parallel,
        );
        cfg.rerank_local_runtime.context_size = env_parse(
            "MEMSTATION_RERANK_LOCAL_CONTEXT",
            cfg.rerank_local_runtime.context_size,
        );
        cfg.rerank_local_runtime.batch_size = env_parse(
            "MEMSTATION_RERANK_LOCAL_BATCH_SIZE",
            cfg.rerank_local_runtime.batch_size,
        );
        cfg.rerank_local_runtime.ubatch_size = env_parse(
            "MEMSTATION_RERANK_LOCAL_UBATCH_SIZE",
            cfg.rerank_local_runtime.ubatch_size,
        );
        cfg.rerank_local_runtime.startup_timeout_seconds = env_parse(
            "MEMSTATION_RERANK_LOCAL_STARTUP_TIMEOUT_SECONDS",
            cfg.rerank_local_runtime.startup_timeout_seconds,
        );
        cfg.rerank_local_runtime.disable_prefix_cache = env_bool(
            "MEMSTATION_RERANK_LOCAL_DISABLE_PREFIX_CACHE",
            cfg.rerank_local_runtime.disable_prefix_cache,
        );
        cfg.rerank_local_runtime.kv_cache_type = env_str(
            "MEMSTATION_RERANK_LOCAL_KV_CACHE_TYPE",
            &cfg.rerank_local_runtime.kv_cache_type,
        );
        cfg.rerank_local_runtime.cache_ram_mb = env_parse(
            "MEMSTATION_RERANK_LOCAL_CACHE_RAM_MB",
            cfg.rerank_local_runtime.cache_ram_mb,
        );
        cfg.rerank_local_runtime.cache_dir = env_str(
            "MEMSTATION_RERANK_LOCAL_CACHE_DIR",
            &cfg.rerank_local_runtime.cache_dir,
        );
        cfg.rerank_local_runtime.doc_kv_ram_mb = env_parse(
            "MEMSTATION_RERANK_DOC_KV_RAM_MB",
            cfg.rerank_local_runtime.doc_kv_ram_mb,
        );
        cfg.rerank_local_runtime.doc_kv_disk_mb = env_parse(
            "MEMSTATION_RERANK_DOC_KV_DISK_MB",
            cfg.rerank_local_runtime.doc_kv_disk_mb,
        );
        cfg.rerank_local_runtime.doc_kv_min_tokens = env_parse(
            "MEMSTATION_RERANK_DOC_KV_MIN_TOKENS",
            cfg.rerank_local_runtime.doc_kv_min_tokens,
        );

        cfg.provider_timeout_seconds = env_parse(
            "MEMSTATION_PROVIDER_TIMEOUT_SECONDS",
            cfg.provider_timeout_seconds,
        );
        if let Some(v) = env_opt("MEMSTATION_KEY_MEMORY_WRITE_KEYS") {
            cfg.key_memory_write_keys = split_csv(&v);
        }
        if let Some(v) = env_opt("MEMSTATION_KEY_MEMORY_AUTO_KEYS") {
            cfg.key_memory_auto_keys = split_csv(&v);
        }
        cfg.rate_limit_rps = env_parse("MEMSTATION_RATE_LIMIT_RPS", cfg.rate_limit_rps);
        cfg.rate_limit_burst = env_parse("MEMSTATION_RATE_LIMIT_BURST", cfg.rate_limit_burst);
        cfg.otlp_http_endpoint = env_str("OTEL_EXPORTER_OTLP_ENDPOINT", &cfg.otlp_http_endpoint);
        cfg.log_level = env_str("MEMSTATION_LOG_LEVEL", &cfg.log_level);
        if let Some(v) = env_opt("MEMSTATION_CORS_ALLOWED_ORIGINS") {
            cfg.cors_allowed_origins = split_csv(&v);
        }
        cfg.session_cookie_secure = env_bool(
            "MEMSTATION_SESSION_COOKIE_SECURE",
            cfg.session_cookie_secure,
        );
        cfg.session_cookie_cross_site = env_bool(
            "MEMSTATION_SESSION_COOKIE_CROSS_SITE",
            cfg.session_cookie_cross_site,
        );
        cfg.cache_ttl_seconds = env_parse("MEMSTATION_CACHE_TTL_SECONDS", cfg.cache_ttl_seconds);

        cfg.processing.strategy = env_str(
            "MEMSTATION_MEMORY_PROCESSING_STRATEGY",
            &cfg.processing.strategy,
        );
        cfg.processing.extractor_url = env_str(
            "MEMSTATION_MEMORY_PROCESSING_ENDPOINT",
            &cfg.processing.extractor_url,
        );
        cfg.processing.extractor_api_key = env_str(
            "MEMSTATION_MEMORY_PROCESSING_TOKEN",
            &cfg.processing.extractor_api_key,
        );
        cfg.processing.model = env_str("MEMSTATION_MEMORY_PROCESSING_MODEL", &cfg.processing.model);
        cfg.processing.revision = env_str(
            "MEMSTATION_MEMORY_PROCESSING_REVISION",
            &cfg.processing.revision,
        );
        cfg.processing.splitter = env_str(
            "MEMSTATION_MEMORY_PROCESSING_SPLITTER",
            &cfg.processing.splitter,
        );
        cfg.processing.threshold = env_parse(
            "MEMSTATION_MEMORY_PROCESSING_THRESHOLD",
            cfg.processing.threshold,
        );
        cfg.processing.audit_rate = env_parse(
            "MEMSTATION_MEMORY_PROCESSING_AUDIT_RATE",
            cfg.processing.audit_rate,
        );
        cfg.processing.max_semantic_bytes = env_parse(
            "MEMSTATION_MEMORY_PROCESSING_MAX_SEMANTIC_BYTES",
            cfg.processing.max_semantic_bytes,
        );
        cfg.processing.entity_recall_timeout_ms = env_parse(
            "MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_TIMEOUT_MS",
            cfg.processing.entity_recall_timeout_ms,
        );

        cfg.multimodal.enabled = env_bool("MEMSTATION_MULTIMODAL_ENABLED", cfg.multimodal.enabled);
        cfg.multimodal.storage_backend = env_str(
            "MEMSTATION_MULTIMODAL_STORAGE_BACKEND",
            &cfg.multimodal.storage_backend,
        );
        cfg.multimodal.storage_local_root = env_str(
            "MEMSTATION_MULTIMODAL_STORAGE_LOCAL_ROOT",
            &cfg.multimodal.storage_local_root,
        );
        cfg.multimodal.storage_bucket = env_str(
            "MEMSTATION_MULTIMODAL_STORAGE_BUCKET",
            &cfg.multimodal.storage_bucket,
        );
        cfg.multimodal.max_asset_bytes = env_parse(
            "MEMSTATION_MULTIMODAL_MAX_ASSET_BYTES",
            cfg.multimodal.max_asset_bytes,
        );
        if let Some(v) = env_opt("MEMSTATION_MULTIMODAL_ALLOWED_MIME_TYPES") {
            cfg.multimodal.allowed_mime_types = split_csv(&v);
        }

        Ok(cfg)
    }

    pub fn provider_timeout(&self) -> Duration {
        Duration::from_secs(self.provider_timeout_seconds.max(1))
    }

    pub fn memory_llm_timeout(&self) -> Duration {
        Duration::from_secs(self.memory_llm_timeout_seconds.max(1))
    }

    pub fn conversation_timeout(&self) -> Duration {
        Duration::from_secs(self.conversation_timeout_minutes.max(1) * 60)
    }

    pub fn cache_ttl(&self) -> Duration {
        Duration::from_secs(self.cache_ttl_seconds.max(1))
    }

    pub fn shutdown_timeout(&self) -> Duration {
        Duration::from_secs(self.shutdown_timeout_seconds.max(1))
    }
}

fn env_opt(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_str(name: &str, default: &str) -> String {
    env_opt(name).unwrap_or_else(|| default.to_string())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    env_opt(name)
        .and_then(|v| v.parse::<T>().ok())
        .unwrap_or(default)
}

fn env_bool(name: &str, default: bool) -> bool {
    env_opt(name)
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(default)
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}
