use thiserror::Error;

/// Operational errors returned by the MemStation extractor crate.
///
/// Error messages never echo raw source text, bearer credentials, or model outputs.
#[derive(Debug, Error)]
pub enum ExtractorError {
    #[error("unsupported extractor backend: {0}")]
    UnsupportedBackend(String),

    #[error("GLiNER requires an immutable 40-hex Hugging Face revision: {0}")]
    InvalidRevision(String),

    #[error("invalid extractor splitter: {0}")]
    InvalidSplitter(String),

    #[error("extractor token required without CR/LF characters")]
    InvalidToken,

    #[error("invalid extraction purpose: {0}")]
    InvalidPurpose(String),

    #[error("extractor identity mismatch: {0}")]
    IdentityMismatch(String),

    #[error("invalid source windows: {0}")]
    InvalidSourceWindows(String),

    #[error("invalid model source span: {0}")]
    InvalidSpan(String),

    #[error("model span budget exceeded: {count} > {max}")]
    SpanBudgetExceeded { count: usize, max: usize },

    #[error("invalid model classification: {0}")]
    InvalidClassification(String),

    #[error("bounded query timeout required: {0}")]
    InvalidTimeoutHeader(String),

    #[error("body budget exceeded (max {max} bytes)")]
    BodyBudgetExceeded { max: usize },

    #[error("extractor busy")]
    Busy,

    #[error("failed to load extractor model: {0}")]
    ModelLoad(String),

    #[error("tokenization failed: {0}")]
    Tokenization(String),

    #[error("model inference failed: {0}")]
    Inference(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl ExtractorError {
    /// Returns `true` if this error represents an invalid client request (`400 Bad Request`).
    pub fn is_client_error(&self) -> bool {
        matches!(
            self,
            Self::InvalidPurpose(_)
                | Self::IdentityMismatch(_)
                | Self::InvalidSourceWindows(_)
                | Self::InvalidTimeoutHeader(_)
                | Self::BodyBudgetExceeded { .. }
                | Self::InvalidSpan(_)
                | Self::SpanBudgetExceeded { .. }
                | Self::InvalidClassification(_)
                | Self::Json(_)
        )
    }
}
