//! Pure-Rust GLiNER ONNX Runtime entity & semantic-routing extractor for MemStation.
//!
//! Eliminates Python and the Linux-only PaddleNLP UIE backend while preserving exact
//! wire, validation, concurrency, and Unicode char-offset parity with MemStation's
//! memory-processing contract.
//!
//! Provides both:
//! - In-process synchronous ([`SpanExtractor`]) and asynchronous ([`AsyncSpanExtractor`] /
//!   [`InProcessExtractor`]) interfaces for direct zero-HTTP invocation by `memstation-service`.
//! - An optional standalone Axum HTTP server ([`build_router`], [`serve`], [`serve_with_listener`])
//!   implementing `GET /health/ready`, `GET /health`, `POST /extract`, and `POST /entities`.

pub mod error;
pub mod extractor;
pub mod gate;
pub mod gliner;
pub mod http;
pub mod normalize;
pub mod types;

pub use error::ExtractorError;
pub use extractor::{
    AsyncSpanExtractor, BoxFuture, InProcessExtractor, MockEntityRule, MockSpanExtractor,
    SpanExtractor,
};
pub use gate::{GatePermit, InferenceGate};
pub use gliner::{
    DEFAULT_ENT_TOKEN, DEFAULT_ENTITY_THRESHOLD, DEFAULT_MAX_TOKEN_LENGTH, DEFAULT_MAX_WIDTH,
    DEFAULT_SEP_TOKEN, EncodedGlinerInput, GlinerConfig, GlinerOnnxExtractor, WordToken,
    decode_action_logits, decode_span_logits, encode_gliner_inputs, split_words,
};
pub use http::{
    ExtractorState, HEADER_TIMEOUT_MS, HttpConfig, build_router, code_sha256, compute_code_sha256,
    serve, serve_with_listener,
};
pub use normalize::{
    classification, classify_action, extract_request, is_valid_hf_revision, normalize_spans,
    validate_observation, validate_query_timeout_header, validate_request, validate_token,
    verify_bearer_token,
};
pub use types::{
    ACTIONS, BACKEND_GLINER, ClassificationResult, DEFAULT_MAX_WAITERS, DEFAULT_SOURCE_WAIT_SECS,
    ErrorResponse, ExtractRequest, ExtractResponse, ExtractionPurpose, ExtractorIdentity,
    HealthResponse, LABELS, MAX_BODY, MAX_QUERY_TIMEOUT_MS, MAX_SPANS, MAX_WINDOW_CHARS,
    MAX_WINDOWS, Observation, PROTOCOL_VERSION, RawSpan, Span, Splitter,
};
