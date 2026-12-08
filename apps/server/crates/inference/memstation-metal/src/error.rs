//! Error types for the MemStation local Apple Silicon Metal & llama-server inference engine.

use thiserror::Error;

/// Unified error type returned by `memstation-metal`.
#[derive(Debug, Error)]
pub enum MetalError {
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("unsupported platform or device: {0}")]
    UnsupportedPlatform(String),

    #[error("model not found: {0}")]
    ModelNotFound(String),

    #[error("requested model is not loaded: {0}")]
    ModelNotLoaded(String),

    #[error("failed to read or parse safetensors weights: {0}")]
    Safetensors(String),

    #[error("tokenizer error: {0}")]
    Tokenizer(String),

    #[error("metal initialization error: {0}")]
    MetalInit(String),

    #[error("metal shader compilation error: {0}")]
    ShaderCompile(String),

    #[error("metal GPU execution error: {0}")]
    GpuExecution(String),

    #[error("llama-server backend error: {0}")]
    LlamaServer(String),

    #[error("GPU scheduler is shut down")]
    SchedulerShutdown,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
}

pub type Result<T> = std::result::Result<T, MetalError>;
