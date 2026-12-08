use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::error::ExtractorError;
use crate::gate::InferenceGate;
use crate::normalize::{extract_request, normalize_spans, validate_observation, validate_request};
use crate::types::{
    BACKEND_GLINER, DEFAULT_MAX_WAITERS, DEFAULT_SOURCE_WAIT_SECS, ExtractRequest, ExtractResponse,
    ExtractionPurpose, ExtractorIdentity, Observation, PROTOCOL_VERSION, RawSpan,
};

/// Object-safe boxed future alias used by [`AsyncSpanExtractor`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Synchronous span & routing extraction trait implemented by [`crate::GlinerOnnxExtractor`]
/// and [`MockSpanExtractor`].
pub trait SpanExtractor: Send + Sync {
    /// Returns the full pinned identity of this extractor.
    fn identity(&self) -> ExtractorIdentity {
        ExtractorIdentity {
            backend: self.backend().to_string(),
            model: self.model().to_string(),
            revision: self.revision().to_string(),
            splitter: self.splitter().to_string(),
        }
    }

    /// Configured backend identifier (always `"gliner"` for the production engine).
    fn backend(&self) -> &str {
        BACKEND_GLINER
    }

    /// Configured model identifier.
    fn model(&self) -> &str;

    /// Pinned immutable revision identifier.
    fn revision(&self) -> &str;

    /// Configured word/character splitter (`"char"` or `"whitespace"`).
    fn splitter(&self) -> &str;

    /// Extracts grounded spans (and routing score when `purpose == ExtractionPurpose::Source`)
    /// from a single text window.
    fn extract(
        &self,
        text: &str,
        purpose: ExtractionPurpose,
    ) -> Result<Observation, ExtractorError>;

    /// Extracts a batch of windows in order.
    fn extract_batch(
        &self,
        texts: &[String],
        purpose: ExtractionPurpose,
    ) -> Result<Vec<Observation>, ExtractorError> {
        let mut observations = Vec::with_capacity(texts.len());
        for text in texts {
            observations.push(self.extract(text, purpose)?);
        }
        Ok(observations)
    }
}

/// Async extraction interface for direct in-process invocation by `memstation-service`
/// without HTTP serialization or loopback networking overhead.
pub trait AsyncSpanExtractor: Send + Sync {
    /// Returns the full pinned identity of this extractor.
    fn identity(&self) -> ExtractorIdentity;

    /// Extracts grounded spans (and optional routing score) from one text window asynchronously.
    fn extract_async<'a>(
        &'a self,
        text: &'a str,
        purpose: ExtractionPurpose,
    ) -> BoxFuture<'a, Result<Observation, ExtractorError>>;

    /// Extracts a batch of windows asynchronously, preserving input order.
    fn extract_batch_async<'a>(
        &'a self,
        texts: &'a [String],
        purpose: ExtractionPurpose,
    ) -> BoxFuture<'a, Result<Vec<Observation>, ExtractorError>>;
}

/// In-process async wrapper around any [`SpanExtractor`] combining single-slot [`InferenceGate`]
/// serialization, query priority, bounded wait budgets, and `tokio::task::spawn_blocking`.
#[derive(Clone)]
pub struct InProcessExtractor {
    extractor: Arc<dyn SpanExtractor>,
    gate: Arc<InferenceGate>,
    source_wait: Duration,
    query_wait: Duration,
}

impl InProcessExtractor {
    /// Creates an in-process extractor with explicit gate and wait budgets.
    pub fn new(
        extractor: Arc<dyn SpanExtractor>,
        source_wait: Duration,
        query_wait: Duration,
        max_waiters: usize,
    ) -> Self {
        Self {
            extractor,
            gate: Arc::new(InferenceGate::new(max_waiters)),
            source_wait,
            query_wait,
        }
    }

    /// Creates an in-process extractor using MemStation's default budgets
    /// (10s source wait, 100ms query wait, 8 queued waiters).
    pub fn with_defaults(extractor: Arc<dyn SpanExtractor>) -> Self {
        Self::new(
            extractor,
            Duration::from_secs(DEFAULT_SOURCE_WAIT_SECS),
            Duration::from_millis(100),
            DEFAULT_MAX_WAITERS,
        )
    }

    /// Returns the underlying [`InferenceGate`].
    pub fn gate(&self) -> &Arc<InferenceGate> {
        &self.gate
    }

    /// Returns the underlying synchronous [`SpanExtractor`].
    pub fn extractor(&self) -> &Arc<dyn SpanExtractor> {
        &self.extractor
    }

    /// Executes a batch extraction with a caller-specified queue wait budget.
    pub async fn extract_with_wait(
        &self,
        texts: Vec<String>,
        purpose: ExtractionPurpose,
        wait: Duration,
    ) -> Result<Vec<Observation>, ExtractorError> {
        let identity = self.extractor.identity();
        let req = ExtractRequest {
            version: PROTOCOL_VERSION,
            model: identity.model,
            revision: identity.revision,
            splitter: identity.splitter,
            texts,
        };
        let resp = self.extract_request(req, purpose, Some(wait)).await?;
        Ok(resp.observations)
    }

    /// Validates and executes a full [`ExtractRequest`] through the gate on the blocking pool.
    pub async fn extract_request(
        &self,
        req: ExtractRequest,
        purpose: ExtractionPurpose,
        wait_override: Option<Duration>,
    ) -> Result<ExtractResponse, ExtractorError> {
        let identity = self.extractor.identity();
        validate_request(&req, &identity, purpose)?;

        let wait = wait_override.unwrap_or(match purpose {
            ExtractionPurpose::Source => self.source_wait,
            ExtractionPurpose::Query => self.query_wait,
        });
        let priority = purpose == ExtractionPurpose::Query;
        let Some(permit) = self.gate.acquire_async(wait, priority).await else {
            return Err(ExtractorError::Busy);
        };

        let extractor = Arc::clone(&self.extractor);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            extract_request(&req, extractor.as_ref(), purpose)
        })
        .await
        .map_err(|e| ExtractorError::Inference(format!("blocking task failed: {e}")))?
    }
}

impl AsyncSpanExtractor for InProcessExtractor {
    fn identity(&self) -> ExtractorIdentity {
        self.extractor.identity()
    }

    fn extract_async<'a>(
        &'a self,
        text: &'a str,
        purpose: ExtractionPurpose,
    ) -> BoxFuture<'a, Result<Observation, ExtractorError>> {
        let text = text.to_string();
        Box::pin(async move {
            let mut observations = self
                .extract_with_wait(
                    vec![text],
                    purpose,
                    match purpose {
                        ExtractionPurpose::Source => self.source_wait,
                        ExtractionPurpose::Query => self.query_wait,
                    },
                )
                .await?;
            observations
                .pop()
                .ok_or_else(|| ExtractorError::Inference("missing observation".into()))
        })
    }

    fn extract_batch_async<'a>(
        &'a self,
        texts: &'a [String],
        purpose: ExtractionPurpose,
    ) -> BoxFuture<'a, Result<Vec<Observation>, ExtractorError>> {
        let texts = texts.to_vec();
        Box::pin(async move {
            self.extract_with_wait(
                texts,
                purpose,
                match purpose {
                    ExtractionPurpose::Source => self.source_wait,
                    ExtractionPurpose::Query => self.query_wait,
                },
            )
            .await
        })
    }
}

/// Rule entry used by [`MockSpanExtractor`] to emit deterministic grounded spans.
#[derive(Debug, Clone, PartialEq)]
pub struct MockEntityRule {
    pub label: String,
    pub needle: String,
    pub confidence: f64,
}

type MockHandlerFn =
    dyn Fn(&str, ExtractionPurpose) -> Result<Observation, ExtractorError> + Send + Sync;

/// Deterministic, zero-dependency [`SpanExtractor`] for unit, integration, and service tests.
pub struct MockSpanExtractor {
    identity: ExtractorIdentity,
    needs_semantic: f64,
    rules: Vec<MockEntityRule>,
    custom: Option<Arc<MockHandlerFn>>,
}

impl MockSpanExtractor {
    /// Creates a deterministic mock extractor returning empty spans and `needs_semantic = 0.9`
    /// for source requests (`0.0` for query requests).
    pub fn new(
        model: impl Into<String>,
        revision: impl Into<String>,
        splitter: impl Into<String>,
    ) -> Self {
        Self {
            identity: ExtractorIdentity {
                backend: BACKEND_GLINER.to_string(),
                model: model.into(),
                revision: revision.into(),
                splitter: splitter.into(),
            },
            needs_semantic: 0.9,
            rules: Vec::new(),
            custom: None,
        }
    }

    /// Sets the `needs_semantic` score emitted for [`ExtractionPurpose::Source`] requests.
    pub fn with_needs_semantic(mut self, score: f64) -> Self {
        self.needs_semantic = score;
        self
    }

    /// Adds a deterministic substring match rule emitting grounded char-offset spans.
    pub fn with_entity(
        mut self,
        label: impl Into<String>,
        needle: impl Into<String>,
        confidence: f64,
    ) -> Self {
        self.rules.push(MockEntityRule {
            label: label.into(),
            needle: needle.into(),
            confidence,
        });
        self
    }

    /// Installs a custom extraction closure for simulating contention, recording calls, or failures.
    pub fn with_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&str, ExtractionPurpose) -> Result<Observation, ExtractorError>
            + Send
            + Sync
            + 'static,
    {
        self.custom = Some(Arc::new(handler));
        self
    }
}

impl SpanExtractor for MockSpanExtractor {
    fn identity(&self) -> ExtractorIdentity {
        self.identity.clone()
    }

    fn backend(&self) -> &str {
        &self.identity.backend
    }

    fn model(&self) -> &str {
        &self.identity.model
    }

    fn revision(&self) -> &str {
        &self.identity.revision
    }

    fn splitter(&self) -> &str {
        &self.identity.splitter
    }

    fn extract(
        &self,
        text: &str,
        purpose: ExtractionPurpose,
    ) -> Result<Observation, ExtractorError> {
        if let Some(custom) = &self.custom {
            let obs = custom(text, purpose)?;
            validate_observation(text, &obs)?;
            return Ok(obs);
        }

        let mut grouped: BTreeMap<String, Vec<RawSpan>> = BTreeMap::new();
        for rule in &self.rules {
            if rule.needle.is_empty() {
                continue;
            }
            let needle_chars = rule.needle.chars().count();
            let mut search_from = 0usize;
            while let Some(rel) = text[search_from..].find(&rule.needle) {
                let byte_start = search_from + rel;
                let char_start = text[..byte_start].chars().count();
                let char_end = char_start + needle_chars;
                grouped
                    .entry(rule.label.clone())
                    .or_default()
                    .push(RawSpan::new(
                        char_start as i64,
                        char_end as i64,
                        rule.needle.clone(),
                        rule.confidence,
                    ));
                search_from = byte_start + rule.needle.len();
            }
        }

        let spans = normalize_spans(text, &grouped)?;
        let needs_semantic = match purpose {
            ExtractionPurpose::Source => self.needs_semantic,
            ExtractionPurpose::Query => 0.0,
        };
        let obs = Observation {
            spans,
            needs_semantic,
            supported: true,
        };
        validate_observation(text, &obs)?;
        Ok(obs)
    }
}
