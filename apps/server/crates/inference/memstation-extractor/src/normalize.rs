use std::borrow::Borrow;
use std::sync::OnceLock;

use regex::Regex;
use subtle::ConstantTimeEq;

use crate::error::ExtractorError;
use crate::extractor::SpanExtractor;
use crate::types::{
    ACTIONS, ClassificationResult, ExtractRequest, ExtractResponse, ExtractionPurpose,
    ExtractorIdentity, LABELS, MAX_QUERY_TIMEOUT_MS, MAX_SPANS, MAX_WINDOW_CHARS, MAX_WINDOWS,
    Observation, PROTOCOL_VERSION, RawSpan, Span,
};

fn hf_revision_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{40}$").expect("valid HF revision regex"))
}

fn query_timeout_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]{1,4}$").expect("valid query timeout regex"))
}

/// Returns `true` when `revision` is an immutable 40-character lowercase hexadecimal commit hash.
pub fn is_valid_hf_revision(revision: &str) -> bool {
    hf_revision_regex().is_match(revision)
}

/// Validates and normalizes raw model spans against exact Unicode scalar offsets in `text`.
///
/// Exact parity with the MemStation reference extractor contract:
/// - Unknown labels (not in [`LABELS`]) are ignored.
/// - Handles GLiNER's trailing `.` appended to unpunctuated inputs when `end == text.chars().count() + 1`.
/// - Requires `0 <= start < end <= text.chars().count()` and `text[start..end] == value` (in char offsets).
/// - Requires finite confidence/probability in `[0.0, 1.0]`.
/// - Strips trailing sentence punctuation (`.,;:!?`) when non-empty remainder exists.
/// - Rejects outputs exceeding [`MAX_SPANS`] (64).
pub fn normalize_spans<I, K, V, R>(text: &str, values: I) -> Result<Vec<Span>, ExtractorError>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: IntoIterator<Item = R>,
    R: Borrow<RawSpan>,
{
    let chars: Vec<char> = text.chars().collect();
    let text_len = chars.len();
    let mut spans = Vec::new();

    for (label_key, items) in values {
        let label = label_key.as_ref();
        if !LABELS.contains(&label) {
            continue;
        }
        for raw_item in items {
            let item = raw_item.borrow();
            let Some(start) = item.start else {
                return Err(ExtractorError::InvalidSpan("missing start offset".into()));
            };
            let Some(mut end) = item.end else {
                return Err(ExtractorError::InvalidSpan("missing end offset".into()));
            };
            let Some(raw_text) = item.text.as_deref() else {
                return Err(ExtractorError::InvalidSpan("missing span text".into()));
            };
            let Some(confidence) = item.confidence.or(item.probability) else {
                return Err(ExtractorError::InvalidSpan(
                    "missing span confidence".into(),
                ));
            };

            let mut value = raw_text.to_string();

            // GLiNER appends sentence punctuation to its input, so an entity at the
            // end of unpunctuated text can report one character beyond the source.
            if end == (text_len as i64) + 1 && value.ends_with('.') {
                end -= 1;
                value.pop();
            }

            if start < 0 || end <= start || (end as usize) > text_len {
                return Err(ExtractorError::InvalidSpan("offsets out of bounds".into()));
            }
            let start_u = start as usize;
            let end_u = end as usize;
            let expected: String = chars[start_u..end_u].iter().collect();
            if expected != value {
                return Err(ExtractorError::InvalidSpan("span text mismatch".into()));
            }
            if !is_unit_probability(confidence) {
                return Err(ExtractorError::InvalidSpan(
                    "confidence must be finite in [0, 1]".into(),
                ));
            }

            // Sentence punctuation is not part of a name; "Sam." and "Sam" are one key.
            let trimmed = value.trim_end_matches(['.', ',', ';', ':', '!', '?']);
            let (final_end, final_text) = if !trimmed.is_empty() {
                (start_u + trimmed.chars().count(), trimmed.to_string())
            } else {
                (end_u, value)
            };

            spans.push(Span {
                start: start_u,
                end: final_end,
                text: final_text,
                label: label.to_string(),
                confidence,
            });
        }
    }

    if spans.len() > MAX_SPANS {
        return Err(ExtractorError::SpanBudgetExceeded {
            count: spans.len(),
            max: MAX_SPANS,
        });
    }

    Ok(spans)
}

/// Validates an action routing classification output and maps it to a `needs_semantic` score in `[0.0, 1.0]`.
pub fn classification(result: &ClassificationResult) -> Result<f64, ExtractorError> {
    classify_action(&result.label, result.confidence)
}

/// Validates `(label, confidence)` against [`ACTIONS`] and returns `confidence` for
/// `"requires semantic interpretation"` or `1.0 - confidence` for `"direct source mentions only"`.
pub fn classify_action(label: &str, confidence: f64) -> Result<f64, ExtractorError> {
    if !ACTIONS.contains(&label) || !is_unit_probability(confidence) {
        return Err(ExtractorError::InvalidClassification(
            "label must be in ACTIONS and confidence must be finite in [0, 1]".into(),
        ));
    }
    if label == ACTIONS[0] {
        Ok(confidence)
    } else {
        Ok(1.0 - confidence)
    }
}

/// Validates a normalized [`Observation`] against `text` before emitting it on the wire or in-process.
pub fn validate_observation(text: &str, observation: &Observation) -> Result<(), ExtractorError> {
    if !is_unit_probability(observation.needs_semantic) {
        return Err(ExtractorError::InvalidClassification(
            "needs_semantic must be finite in [0, 1]".into(),
        ));
    }
    if observation.spans.len() > MAX_SPANS {
        return Err(ExtractorError::SpanBudgetExceeded {
            count: observation.spans.len(),
            max: MAX_SPANS,
        });
    }
    let chars: Vec<char> = text.chars().collect();
    for span in &observation.spans {
        if span.end <= span.start || span.end > chars.len() {
            return Err(ExtractorError::InvalidSpan("offsets out of bounds".into()));
        }
        let expected: String = chars[span.start..span.end].iter().collect();
        if expected != span.text {
            return Err(ExtractorError::InvalidSpan("span text mismatch".into()));
        }
        if !is_unit_probability(span.confidence) {
            return Err(ExtractorError::InvalidSpan(
                "confidence must be finite in [0, 1]".into(),
            ));
        }
        if !LABELS.contains(&span.label.as_str()) {
            return Err(ExtractorError::InvalidSpan("unsupported span label".into()));
        }
    }
    Ok(())
}

/// Validates an [`ExtractRequest`] against the configured extractor identity and window budgets.
pub fn validate_request(
    req: &ExtractRequest,
    identity: &ExtractorIdentity,
    _purpose: ExtractionPurpose,
) -> Result<(), ExtractorError> {
    if req.version != PROTOCOL_VERSION
        || req.model != identity.model
        || req.revision != identity.revision
        || req.splitter != identity.splitter
    {
        return Err(ExtractorError::IdentityMismatch(
            "version, model, revision, or splitter does not match extractor".into(),
        ));
    }
    if req.texts.len() > MAX_WINDOWS {
        return Err(ExtractorError::InvalidSourceWindows(format!(
            "window count {} exceeds max {MAX_WINDOWS}",
            req.texts.len()
        )));
    }
    for text in &req.texts {
        let char_len = text.chars().count();
        if char_len == 0 || char_len > MAX_WINDOW_CHARS {
            return Err(ExtractorError::InvalidSourceWindows(format!(
                "window length {char_len} must be in 1..={MAX_WINDOW_CHARS}"
            )));
        }
    }
    Ok(())
}

/// Validates and executes a full version-1 [`ExtractRequest`] synchronously against `extractor`.
pub fn extract_request(
    req: &ExtractRequest,
    extractor: &dyn SpanExtractor,
    purpose: ExtractionPurpose,
) -> Result<ExtractResponse, ExtractorError> {
    let identity = extractor.identity();
    validate_request(req, &identity, purpose)?;
    let observations = extractor.extract_batch(&req.texts, purpose)?;
    if observations.len() != req.texts.len() {
        return Err(ExtractorError::Inference(
            "extractor returned wrong observation count".into(),
        ));
    }
    for (text, obs) in req.texts.iter().zip(observations.iter()) {
        validate_observation(text, obs)?;
    }
    Ok(ExtractResponse {
        version: PROTOCOL_VERSION,
        model: identity.model,
        revision: identity.revision,
        splitter: identity.splitter,
        observations,
    })
}

/// Validates the `X-Memstation-Timeout-Ms` header value (`^[0-9]{1,4}$` and in `1..=5000`).
pub fn validate_query_timeout_header(raw: &str) -> Result<u64, ExtractorError> {
    if !query_timeout_regex().is_match(raw) {
        return Err(ExtractorError::InvalidTimeoutHeader(
            "must be 1 to 4 ASCII digits".into(),
        ));
    }
    let ms = raw
        .parse::<u64>()
        .map_err(|_| ExtractorError::InvalidTimeoutHeader("invalid integer".into()))?;
    if ms == 0 || ms > MAX_QUERY_TIMEOUT_MS {
        return Err(ExtractorError::InvalidTimeoutHeader(format!(
            "must be in 1..={MAX_QUERY_TIMEOUT_MS}"
        )));
    }
    Ok(ms)
}

/// Validates a configured shared bearer token (non-empty and free of CR/LF).
pub fn validate_token(token: &str) -> Result<(), ExtractorError> {
    if token.is_empty() || token.contains('\r') || token.contains('\n') {
        return Err(ExtractorError::InvalidToken);
    }
    Ok(())
}

/// Constant-time verification of `Authorization: Bearer <expected_token>`.
pub fn verify_bearer_token(auth_header: Option<&str>, expected_token: &str) -> bool {
    let Some(actual) = auth_header else {
        return false;
    };
    let expected = format!("Bearer {expected_token}");
    bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
}

#[inline]
pub(crate) fn is_unit_probability(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}
