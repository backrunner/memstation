use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ExtractorError;

/// Canonical entity mention labels emitted by the local encoder.
pub const LABELS: [&str; 9] = [
    "person",
    "organization",
    "location",
    "project",
    "date",
    "time",
    "preference",
    "task",
    "event",
];

/// Canonical routing classification labels for source windows.
pub const ACTIONS: [&str; 2] = [
    "requires semantic interpretation",
    "direct source mentions only",
];

/// Maximum HTTP request body size (1 MiB).
pub const MAX_BODY: usize = 1 << 20;

/// Maximum normalized spans permitted per source window.
pub const MAX_SPANS: usize = 64;

/// Maximum source windows permitted per extraction request.
pub const MAX_WINDOWS: usize = 256;

/// Maximum Unicode scalar values (chars) permitted per source window.
pub const MAX_WINDOW_CHARS: usize = 512;

/// Maximum caller-specified query timeout header value in milliseconds.
pub const MAX_QUERY_TIMEOUT_MS: u64 = 5_000;

/// Wire protocol version expected by MemStation processing service.
pub const PROTOCOL_VERSION: u32 = 1;

/// Canonical backend identifier for the pure-Rust GLiNER ONNX Runtime engine.
pub const BACKEND_GLINER: &str = "gliner";

/// Default maximum wait duration for background source extraction requests.
pub const DEFAULT_SOURCE_WAIT_SECS: u64 = 10;

/// Default maximum queued waiters in `InferenceGate`.
pub const DEFAULT_MAX_WAITERS: usize = 8;

/// Purpose of an extraction call: background source indexing vs interactive query recall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtractionPurpose {
    /// Background source indexing (`POST /extract`): runs entity spans AND routing classification.
    Source,
    /// Interactive query entity recall (`POST /entities`): runs entity spans ONLY (`needs_semantic = 0.0`).
    Query,
}

impl ExtractionPurpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Query => "query",
        }
    }
}

impl fmt::Display for ExtractionPurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExtractionPurpose {
    type Err = ExtractorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "source" => Ok(Self::Source),
            "query" => Ok(Self::Query),
            other => Err(ExtractorError::InvalidPurpose(other.to_string())),
        }
    }
}

/// Supported word/character splitting modes matching MemStation processing config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Splitter {
    /// Splits CJK/Unicode symbols at character boundaries while preserving Latin/numeric words.
    Char,
    /// Splits on whitespace and punctuation boundaries.
    Whitespace,
}

impl Splitter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Char => "char",
            Self::Whitespace => "whitespace",
        }
    }
}

impl fmt::Display for Splitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Splitter {
    type Err = ExtractorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "char" => Ok(Self::Char),
            "whitespace" => Ok(Self::Whitespace),
            other => Err(ExtractorError::InvalidSplitter(other.to_string())),
        }
    }
}

/// Configured identity of an extractor instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractorIdentity {
    pub backend: String,
    pub model: String,
    pub revision: String,
    pub splitter: String,
}

/// Unvalidated raw model span before `normalize_spans` verification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawSpan {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub text: Option<String>,
    pub confidence: Option<f64>,
    pub probability: Option<f64>,
}

impl RawSpan {
    /// Creates a raw span with explicit char offsets, text, and confidence score.
    pub fn new(start: i64, end: i64, text: impl Into<String>, confidence: f64) -> Self {
        Self {
            start: Some(start),
            end: Some(end),
            text: Some(text.into()),
            confidence: Some(confidence),
            probability: None,
        }
    }

    /// Creates a raw span using the `probability` score field.
    pub fn with_probability(
        start: i64,
        end: i64,
        text: impl Into<String>,
        probability: f64,
    ) -> Self {
        Self {
            start: Some(start),
            end: Some(end),
            text: Some(text.into()),
            confidence: None,
            probability: Some(probability),
        }
    }
}

/// Validated, grounded entity mention span using Unicode scalar value (char) offsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub label: String,
    pub confidence: f64,
}

/// Raw action routing classification output prior to `classification` validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassificationResult {
    pub label: String,
    pub confidence: f64,
}

impl ClassificationResult {
    pub fn new(label: impl Into<String>, confidence: f64) -> Self {
        Self {
            label: label.into(),
            confidence,
        }
    }
}

/// Grounded observation returned for one source or query text window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub spans: Vec<Span>,
    pub needs_semantic: f64,
    pub supported: bool,
}

/// Version-1 HTTP extraction request body (`POST /extract` and `POST /entities`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractRequest {
    pub version: u32,
    pub model: String,
    pub revision: String,
    pub splitter: String,
    pub texts: Vec<String>,
}

/// Version-1 HTTP extraction response body (`POST /extract` and `POST /entities`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractResponse {
    pub version: u32,
    pub model: String,
    pub revision: String,
    pub splitter: String,
    pub observations: Vec<Observation>,
}

/// Readiness / health payload returned by `GET /health/ready` and `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ready: bool,
    pub status: String,
    pub backend: String,
    pub model: String,
    pub revision: String,
    pub splitter: String,
    pub code_sha256: String,
}

/// Structured JSON error response returned by HTTP endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}
