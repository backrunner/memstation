use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ndarray::{Array2, Array3, ArrayViewD};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use parking_lot::Mutex;
use regex::Regex;
use serde::Deserialize;
use tokenizers::Tokenizer;

use crate::error::ExtractorError;
use crate::extractor::SpanExtractor;
use crate::normalize::{classification, is_valid_hf_revision, normalize_spans};
use crate::types::{
    ACTIONS, BACKEND_GLINER, ClassificationResult, ExtractionPurpose, ExtractorIdentity, LABELS,
    Observation, RawSpan, Span, Splitter,
};

/// Default maximum span width in words (matches standard GLiNER models).
pub const DEFAULT_MAX_WIDTH: usize = 12;

/// Default sigmoid score threshold for emitting entity spans.
pub const DEFAULT_ENTITY_THRESHOLD: f32 = 0.5;

/// Default maximum token sequence length fed to the ONNX encoder.
pub const DEFAULT_MAX_TOKEN_LENGTH: usize = 512;

/// Default GLiNER entity-label marker token.
pub const DEFAULT_ENT_TOKEN: &str = "<<ENT>>";

/// Default GLiNER prompt/text separator token.
pub const DEFAULT_SEP_TOKEN: &str = "<<SEP>>";

/// Candidate ONNX filenames probed when `onnx_filename` is omitted.
const DEFAULT_ONNX_CANDIDATES: [&str; 4] = [
    "onnx/model.onnx",
    "model.onnx",
    "onnx/model_quantized.onnx",
    "model_quantized.onnx",
];

fn shared_ort_env() -> Result<&'static Environment, ExtractorError> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        ort::init()
            .with_name("memstation-extractor")
            .with_telemetry(false)
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| ExtractorError::ModelLoad(format!("ONNX Runtime init failed: {e}")))
}

fn whitespace_word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\w+(?:[-_]\w+)*|\S").expect("valid whitespace word regex"))
}

fn char_word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9]+(?:[-_][A-Za-z0-9]+)*|[^\s]").expect("valid char splitter regex")
    })
}

/// Optional subset of `gliner_config.json` / `config.json` metadata.
#[derive(Debug, Default, Deserialize)]
struct GlinerModelMetadata {
    max_width: Option<usize>,
    max_len: Option<usize>,
    ent_token: Option<String>,
    sep_token: Option<String>,
}

/// Configuration for [`GlinerOnnxExtractor`].
#[derive(Debug, Clone)]
pub struct GlinerConfig {
    /// Configured model identifier (e.g., Hugging Face repo ID or local model identifier).
    pub model: String,
    /// Pinned immutable revision (must be a 40-hex commit SHA when fetching from HF Hub).
    pub revision: String,
    /// Word/character splitting strategy (`char` or `whitespace`).
    pub splitter: Splitter,
    /// Optional local directory containing `tokenizer.json` and ONNX weights.
    /// When `None`, downloads artifacts from Hugging Face Hub at `revision`.
    pub local_dir: Option<PathBuf>,
    /// Optional explicit ONNX filename inside the local directory or HF repository.
    pub onnx_filename: Option<String>,
    /// Optional dedicated sequence-classification ONNX model path for [`ACTIONS`] routing.
    pub classifier_onnx_path: Option<PathBuf>,
    /// Maximum span width in words.
    pub max_width: usize,
    /// Sigmoid confidence threshold in `(0.0, 1.0]`.
    pub threshold: f32,
    /// Whether to enforce non-overlapping (flat) entity spans during decoding.
    pub flat_ner: bool,
    /// Maximum subword token sequence length.
    pub max_length: usize,
    /// Optional intra-op thread count for ONNX Runtime.
    pub intra_threads: Option<usize>,
    /// GLiNER entity marker token (default `<<ENT>>`).
    pub ent_token: String,
    /// GLiNER separator token (default `<<SEP>>`).
    pub sep_token: String,
}

impl GlinerConfig {
    /// Constructs a [`GlinerConfig`] targeting a pinned Hugging Face commit revision.
    pub fn from_hf(
        model: impl Into<String>,
        revision: impl Into<String>,
        splitter: Splitter,
    ) -> Self {
        Self {
            model: model.into(),
            revision: revision.into(),
            splitter,
            local_dir: None,
            onnx_filename: None,
            classifier_onnx_path: None,
            max_width: DEFAULT_MAX_WIDTH,
            threshold: DEFAULT_ENTITY_THRESHOLD,
            flat_ner: true,
            max_length: DEFAULT_MAX_TOKEN_LENGTH,
            intra_threads: None,
            ent_token: DEFAULT_ENT_TOKEN.to_string(),
            sep_token: DEFAULT_SEP_TOKEN.to_string(),
        }
    }

    /// Constructs a [`GlinerConfig`] targeting a local model directory on disk.
    pub fn from_local_dir(
        model: impl Into<String>,
        revision: impl Into<String>,
        splitter: Splitter,
        local_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            local_dir: Some(local_dir.into()),
            ..Self::from_hf(model, revision, splitter)
        }
    }

    /// Validates configuration invariants prior to loading weights.
    pub fn validate(&self) -> Result<(), ExtractorError> {
        if self.model.trim().is_empty() {
            return Err(ExtractorError::ModelLoad(
                "model identifier must not be empty".into(),
            ));
        }
        if self.revision.trim().is_empty() {
            return Err(ExtractorError::InvalidRevision(
                "revision must not be empty".into(),
            ));
        }
        if self.local_dir.is_none() && !is_valid_hf_revision(&self.revision) {
            return Err(ExtractorError::InvalidRevision(self.revision.clone()));
        }
        if self.max_width == 0 {
            return Err(ExtractorError::ModelLoad("max_width must be >= 1".into()));
        }
        if self.max_length < 16 {
            return Err(ExtractorError::ModelLoad("max_length must be >= 16".into()));
        }
        if !self.threshold.is_finite() || self.threshold <= 0.0 || self.threshold > 1.0 {
            return Err(ExtractorError::ModelLoad(
                "threshold must be finite in (0, 1]".into(),
            ));
        }
        Ok(())
    }
}

/// A single word/character token with exact Unicode scalar value (char) offsets in the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordToken {
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
}

/// Splits `text` into [`WordToken`]s with exact Unicode scalar value offsets according to `splitter`.
pub fn split_words(text: &str, splitter: Splitter) -> Vec<WordToken> {
    if text.is_empty() {
        return Vec::new();
    }
    let regex = match splitter {
        Splitter::Char => char_word_regex(),
        Splitter::Whitespace => whitespace_word_regex(),
    };

    // Build byte-offset -> char-index lookup table in O(n) for exact multibyte UTF-8 mapping.
    let mut byte_to_char = vec![0usize; text.len() + 1];
    let mut char_idx = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        byte_to_char[byte_idx] = char_idx;
        char_idx += 1;
        let next_byte = byte_idx + ch.len_utf8();
        byte_to_char[next_byte] = char_idx;
    }

    regex
        .find_iter(text)
        .map(|m| WordToken {
            text: m.as_str().to_string(),
            char_start: byte_to_char[m.start()],
            char_end: byte_to_char[m.end()],
        })
        .collect()
}

/// Encoded GLiNER span-level tensor batch (`batch_size = 1`).
#[derive(Debug, Clone)]
pub struct EncodedGlinerInput {
    pub input_ids: Array2<i64>,
    pub attention_mask: Array2<i64>,
    pub words_mask: Array2<i64>,
    pub text_lengths: Array2<i64>,
    pub span_idx: Array3<i64>,
    pub span_mask: Array2<bool>,
    pub effective_words: usize,
    /// Exact [`WordToken`]s corresponding 1-to-1 with indices `0..effective_words`.
    pub words: Vec<WordToken>,
}

/// Encodes `words` and candidate `labels` into GLiNER ONNX input tensors.
///
/// Tensor shapes (`B = 1`, `W = effective_words`, `K = max_width`, `S = W * K`):
/// - `input_ids`: `[1, seq_len]` (`i64`)
/// - `attention_mask`: `[1, seq_len]` (`i64`)
/// - `words_mask`: `[1, seq_len]` (`i64`, 1-based word index on first subword, 0 elsewhere)
/// - `text_lengths`: `[1, 1]` (`i64`)
/// - `span_idx`: `[1, S, 2]` (`i64`, `[start_word, end_word]` inclusive)
/// - `span_mask`: `[1, S]` (`bool`, `true` iff `start_word + width < W`)
pub fn encode_gliner_inputs(
    words: &[WordToken],
    labels: &[&str],
    tokenizer: &Tokenizer,
    max_width: usize,
    max_length: usize,
    ent_token: &str,
    sep_token: &str,
) -> Result<EncodedGlinerInput, ExtractorError> {
    let (cls_id, eos_id) = discover_special_boundary_ids(tokenizer)?;
    let ent_ids = encode_marker_token(tokenizer, ent_token)?;
    let sep_ids = encode_marker_token(tokenizer, sep_token)?;
    let unk_id = tokenizer
        .token_to_id("[UNK]")
        .or_else(|| tokenizer.token_to_id("<unk>"))
        .map(i64::from);

    let mut input_ids = Vec::with_capacity(max_length.min(256));
    let mut words_mask = Vec::with_capacity(max_length.min(256));

    if let Some(cls) = cls_id {
        input_ids.push(cls);
        words_mask.push(0);
    }

    for label in labels {
        for &id in &ent_ids {
            input_ids.push(id);
            words_mask.push(0);
        }
        let enc = tokenizer
            .encode(*label, false)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
        for &id in enc.get_ids() {
            input_ids.push(i64::from(id));
            words_mask.push(0);
        }
    }

    for &id in &sep_ids {
        input_ids.push(id);
        words_mask.push(0);
    }

    let reserve_eos = usize::from(eos_id.is_some());
    let mut kept_words = Vec::with_capacity(words.len());

    for word in words {
        let enc = tokenizer
            .encode(word.text.as_str(), false)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
        let raw_ids = enc.get_ids();
        let word_subwords: Vec<i64> = if raw_ids.is_empty() {
            match unk_id {
                Some(u) => vec![u],
                None => continue,
            }
        } else {
            raw_ids.iter().copied().map(i64::from).collect()
        };

        if input_ids.len() + word_subwords.len() + reserve_eos > max_length {
            break;
        }

        let one_based_word = (kept_words.len() + 1) as i64;
        for (sub_idx, token_id) in word_subwords.into_iter().enumerate() {
            input_ids.push(token_id);
            if sub_idx == 0 {
                words_mask.push(one_based_word);
            } else {
                words_mask.push(0);
            }
        }
        kept_words.push(word.clone());
    }

    let effective_words = kept_words.len();

    if let Some(eos) = eos_id {
        input_ids.push(eos);
        words_mask.push(0);
    }

    let seq_len = input_ids.len();
    let attention_mask = Array2::from_elem((1, seq_len), 1_i64);
    let input_ids = Array2::from_shape_vec((1, seq_len), input_ids)
        .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
    let words_mask = Array2::from_shape_vec((1, seq_len), words_mask)
        .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
    let text_lengths = Array2::from_elem((1, 1), effective_words as i64);

    let total_spans = effective_words * max_width;
    let mut span_idx = Array3::<i64>::zeros((1, total_spans, 2));
    let mut span_mask = Array2::<bool>::from_elem((1, total_spans), false);

    for start in 0..effective_words {
        for width in 0..max_width {
            let flat = start * max_width + width;
            let end = start + width;
            if end < effective_words {
                span_idx[[0, flat, 0]] = start as i64;
                span_idx[[0, flat, 1]] = end as i64;
                span_mask[[0, flat]] = true;
            }
        }
    }

    Ok(EncodedGlinerInput {
        input_ids,
        attention_mask,
        words_mask,
        text_lengths,
        span_idx,
        span_mask,
        effective_words,
        words: kept_words,
    })
}

fn discover_special_boundary_ids(
    tokenizer: &Tokenizer,
) -> Result<(Option<i64>, Option<i64>), ExtractorError> {
    let empty_enc = tokenizer
        .encode("", true)
        .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
    let ids = empty_enc.get_ids();
    if ids.len() >= 2 {
        return Ok((Some(i64::from(ids[0])), Some(i64::from(ids[ids.len() - 1]))));
    }
    let cls = tokenizer
        .token_to_id("[CLS]")
        .or_else(|| tokenizer.token_to_id("<s>"))
        .map(i64::from);
    let sep = tokenizer
        .token_to_id("[SEP]")
        .or_else(|| tokenizer.token_to_id("</s>"))
        .map(i64::from);
    Ok((cls, sep))
}

fn encode_marker_token(tokenizer: &Tokenizer, token: &str) -> Result<Vec<i64>, ExtractorError> {
    if let Some(id) = tokenizer.token_to_id(token) {
        return Ok(vec![i64::from(id)]);
    }
    let enc = tokenizer
        .encode(token, false)
        .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
    Ok(enc.get_ids().iter().copied().map(i64::from).collect())
}

#[inline]
fn sigmoid(logit: f32) -> f64 {
    let x = f64::from(logit);
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// Decodes GLiNER span logits (`[1, W, K, L]` or `[1, W*K, L]`) into validated MemStation [`Span`]s.
pub fn decode_span_logits(
    text: &str,
    words: &[WordToken],
    labels: &[&str],
    logits: ArrayViewD<'_, f32>,
    max_width: usize,
    threshold: f32,
    flat_ner: bool,
) -> Result<Vec<Span>, ExtractorError> {
    let num_words = words.len();
    let num_labels = labels.len();
    if num_words == 0 || num_labels == 0 {
        return Ok(Vec::new());
    }

    let shape = logits.shape();
    let is_4d = match shape {
        [1, w, k, l] if *w == num_words && *k == max_width && *l == num_labels => true,
        [1, s, l] if *s == num_words * max_width && *l == num_labels => false,
        other => {
            return Err(ExtractorError::Inference(format!(
                "unexpected span logits shape {other:?}; expected [1, {num_words}, {max_width}, {num_labels}] or [1, {}, {num_labels}]",
                num_words * max_width
            )));
        }
    };

    let chars: Vec<char> = text.chars().collect();
    let threshold_f64 = f64::from(threshold);
    let mut candidates: Vec<(usize, usize, usize, String, f64)> = Vec::new();

    for start_word in 0..num_words {
        for width in 0..max_width {
            let end_word = start_word + width;
            if end_word >= num_words {
                break;
            }
            let flat = start_word * max_width + width;
            for label_idx in 0..num_labels {
                let raw_logit = if is_4d {
                    logits[[0, start_word, width, label_idx]]
                } else {
                    logits[[0, flat, label_idx]]
                };
                if !raw_logit.is_finite() {
                    return Err(ExtractorError::Inference(
                        "non-finite span logit from ONNX session".into(),
                    ));
                }
                let prob = sigmoid(raw_logit);
                if prob >= threshold_f64 {
                    let char_start = words[start_word].char_start;
                    let char_end = words[end_word].char_end;
                    if char_end <= chars.len() && char_start < char_end {
                        let snippet: String = chars[char_start..char_end].iter().collect();
                        candidates.push((char_start, char_end, label_idx, snippet, prob));
                    }
                }
            }
        }
    }

    // Deterministic descending confidence ordering for greedy flat-NER selection.
    candidates.sort_by(|a, b| {
        b.4.total_cmp(&a.4)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut selected: Vec<(usize, usize, usize, String, f64)> = Vec::new();
    for cand in candidates {
        if flat_ner
            && selected
                .iter()
                .any(|kept| cand.0 < kept.1 && kept.0 < cand.1)
        {
            continue;
        }
        selected.push(cand);
    }

    let mut grouped: BTreeMap<String, Vec<RawSpan>> = BTreeMap::new();
    for (char_start, char_end, label_idx, snippet, prob) in selected {
        grouped
            .entry(labels[label_idx].to_string())
            .or_default()
            .push(RawSpan::new(
                char_start as i64,
                char_end as i64,
                snippet,
                prob,
            ));
    }

    let mut spans = normalize_spans(text, &grouped)?;
    spans.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.label.cmp(&b.label))
    });
    Ok(spans)
}

/// Decodes action classification logits (`[1, 2]`, `[1, W*K, 2]`, or `[1, W, K, 2]`)
/// into a validated `needs_semantic` probability in `[0.0, 1.0]` via [`classification`].
pub fn decode_action_logits(
    logits: ArrayViewD<'_, f32>,
    num_words: usize,
    max_width: usize,
) -> Result<f64, ExtractorError> {
    let shape = logits.shape();
    let (s0, s1) = match shape {
        [1, 2] => (f64::from(logits[[0, 0]]), f64::from(logits[[0, 1]])),
        [1, w, k, 2] if *w == num_words && *k == max_width => {
            let mut max_scores = [f64::NEG_INFINITY; 2];
            for start in 0..num_words {
                for width in 0..max_width {
                    if start + width >= num_words {
                        break;
                    }
                    for (action_idx, slot) in max_scores.iter_mut().enumerate() {
                        let v = f64::from(logits[[0, start, width, action_idx]]);
                        if !v.is_finite() {
                            return Err(ExtractorError::Inference(
                                "non-finite action logit from ONNX session".into(),
                            ));
                        }
                        if v > *slot {
                            *slot = v;
                        }
                    }
                }
            }
            (max_scores[0], max_scores[1])
        }
        [1, s, 2] if *s == num_words * max_width => {
            let mut max_scores = [f64::NEG_INFINITY; 2];
            for start in 0..num_words {
                for width in 0..max_width {
                    if start + width >= num_words {
                        break;
                    }
                    let flat = start * max_width + width;
                    for (action_idx, slot) in max_scores.iter_mut().enumerate() {
                        let v = f64::from(logits[[0, flat, action_idx]]);
                        if !v.is_finite() {
                            return Err(ExtractorError::Inference(
                                "non-finite action logit from ONNX session".into(),
                            ));
                        }
                        if v > *slot {
                            *slot = v;
                        }
                    }
                }
            }
            (max_scores[0], max_scores[1])
        }
        other => {
            return Err(ExtractorError::Inference(format!(
                "unexpected action logits shape {other:?}; expected [1, 2], [1, {num_words}, {max_width}, 2], or [1, {}, 2]",
                num_words * max_width
            )));
        }
    };

    if !s0.is_finite() || !s1.is_finite() {
        return Err(ExtractorError::Inference(
            "non-finite action classification logits".into(),
        ));
    }

    let max_val = s0.max(s1);
    let exp0 = (s0 - max_val).exp();
    let exp1 = (s1 - max_val).exp();
    let denom = exp0 + exp1;
    let p0 = (exp0 / denom).clamp(0.0, 1.0);
    let p1 = (exp1 / denom).clamp(0.0, 1.0);

    let result = if p0 >= p1 {
        ClassificationResult::new(ACTIONS[0], p0)
    } else {
        ClassificationResult::new(ACTIONS[1], p1)
    };
    classification(&result)
}

/// Pure-Rust GLiNER ONNX Runtime entity & routing extractor.
pub struct GlinerOnnxExtractor {
    identity: ExtractorIdentity,
    splitter: Splitter,
    tokenizer: Tokenizer,
    session: Mutex<Session>,
    classifier_session: Option<Mutex<Session>>,
    max_width: usize,
    threshold: f32,
    flat_ner: bool,
    max_length: usize,
    ent_token: String,
    sep_token: String,
}

impl GlinerOnnxExtractor {
    /// Loads a [`GlinerOnnxExtractor`] from a local directory or a pinned 40-hex HF commit revision.
    pub fn load(mut config: GlinerConfig) -> Result<Self, ExtractorError> {
        config.validate()?;

        let (onnx_path, tokenizer_path, metadata, classifier_path) =
            if let Some(dir) = config.local_dir.clone() {
                resolve_local_artifacts(&dir, &config)?
            } else {
                resolve_hf_artifacts(&config)?
            };

        if let Some(meta) = metadata {
            if let Some(w) = meta.max_width
                && w > 0
            {
                config.max_width = w;
            }
            if let Some(l) = meta.max_len
                && l >= 16
            {
                config.max_length = l;
            }
            if let Some(ent) = meta.ent_token
                && !ent.is_empty()
            {
                config.ent_token = ent;
            }
            if let Some(sep) = meta.sep_token
                && !sep.is_empty()
            {
                config.sep_token = sep;
            }
        }

        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| ExtractorError::ModelLoad(format!("failed to load tokenizer: {e}")))?;

        let session = build_session_from_file(&onnx_path, config.intra_threads)?;
        let classifier_session = match classifier_path {
            Some(path) => Some(Mutex::new(build_session_from_file(
                &path,
                config.intra_threads,
            )?)),
            None => None,
        };

        tracing::info!(
            backend = BACKEND_GLINER,
            model = %config.model,
            revision = %config.revision,
            splitter = %config.splitter,
            max_width = config.max_width,
            has_dedicated_classifier = classifier_session.is_some(),
            "loaded GLiNER ONNX extractor"
        );

        Ok(Self {
            identity: ExtractorIdentity {
                backend: BACKEND_GLINER.to_string(),
                model: config.model,
                revision: config.revision,
                splitter: config.splitter.as_str().to_string(),
            },
            splitter: config.splitter,
            tokenizer,
            session: Mutex::new(session),
            classifier_session,
            max_width: config.max_width,
            threshold: config.threshold,
            flat_ner: config.flat_ner,
            max_length: config.max_length,
            ent_token: config.ent_token,
            sep_token: config.sep_token,
        })
    }

    /// Loads a [`GlinerOnnxExtractor`] directly from in-memory ONNX and tokenizer bytes.
    pub fn from_in_memory(
        config: GlinerConfig,
        onnx_bytes: &[u8],
        tokenizer_bytes: &[u8],
        classifier_onnx_bytes: Option<&[u8]>,
    ) -> Result<Self, ExtractorError> {
        config.validate()?;
        let tokenizer = Tokenizer::from_bytes(tokenizer_bytes)
            .map_err(|e| ExtractorError::ModelLoad(format!("invalid tokenizer bytes: {e}")))?;
        let session = build_session_from_memory(onnx_bytes, config.intra_threads)?;
        let classifier_session = match classifier_onnx_bytes {
            Some(bytes) => Some(Mutex::new(build_session_from_memory(
                bytes,
                config.intra_threads,
            )?)),
            None => None,
        };

        Ok(Self {
            identity: ExtractorIdentity {
                backend: BACKEND_GLINER.to_string(),
                model: config.model,
                revision: config.revision,
                splitter: config.splitter.as_str().to_string(),
            },
            splitter: config.splitter,
            tokenizer,
            session: Mutex::new(session),
            classifier_session,
            max_width: config.max_width,
            threshold: config.threshold,
            flat_ner: config.flat_ner,
            max_length: config.max_length,
            ent_token: config.ent_token,
            sep_token: config.sep_token,
        })
    }

    /// Loads a [`GlinerOnnxExtractor`] from standard `MEMSTATION_EXTRACTOR_*` environment variables.
    pub fn from_env() -> Result<Self, ExtractorError> {
        let backend = std::env::var("MEMSTATION_EXTRACTOR_BACKEND")
            .unwrap_or_else(|_| BACKEND_GLINER.to_string());
        if backend != BACKEND_GLINER {
            return Err(ExtractorError::UnsupportedBackend(backend));
        }
        let model = std::env::var("MEMSTATION_EXTRACTOR_MODEL").map_err(|_| {
            ExtractorError::ModelLoad("MEMSTATION_EXTRACTOR_MODEL is required".into())
        })?;
        let revision = std::env::var("MEMSTATION_EXTRACTOR_REVISION").map_err(|_| {
            ExtractorError::InvalidRevision("MEMSTATION_EXTRACTOR_REVISION is required".into())
        })?;
        let splitter_str = std::env::var("MEMSTATION_EXTRACTOR_SPLITTER")
            .unwrap_or_else(|_| Splitter::Char.as_str().to_string());
        let splitter: Splitter = splitter_str.parse()?;

        let mut cfg = match std::env::var("MEMSTATION_EXTRACTOR_MODEL_PATH") {
            Ok(path) if !path.trim().is_empty() => {
                GlinerConfig::from_local_dir(model, revision, splitter, PathBuf::from(path))
            }
            _ => GlinerConfig::from_hf(model, revision, splitter),
        };
        if let Ok(onnx_file) = std::env::var("MEMSTATION_EXTRACTOR_ONNX_FILE")
            && !onnx_file.trim().is_empty()
        {
            cfg.onnx_filename = Some(onnx_file);
        }
        if let Ok(cls_path) = std::env::var("MEMSTATION_EXTRACTOR_CLASSIFIER_PATH")
            && !cls_path.trim().is_empty()
        {
            cfg.classifier_onnx_path = Some(PathBuf::from(cls_path));
        }
        if let Ok(thresh) = std::env::var("MEMSTATION_EXTRACTOR_THRESHOLD")
            && let Ok(parsed) = thresh.parse::<f32>()
        {
            cfg.threshold = parsed;
        }
        if let Ok(threads) = std::env::var("MEMSTATION_EXTRACTOR_THREADS")
            && let Ok(parsed) = threads.parse::<usize>()
            && parsed > 0
        {
            cfg.intra_threads = Some(parsed);
        }
        Self::load(cfg)
    }

    fn run_gliner_pass(
        &self,
        encoded: &EncodedGlinerInput,
    ) -> Result<ndarray::ArrayD<f32>, ExtractorError> {
        let mut session = self.session.lock();
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|outlet| outlet.name().to_string())
            .collect();

        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(input_names.len());
        for name in &input_names {
            let value: SessionInputValue<'_> = match name.as_str() {
                "input_ids" => Tensor::from_array(encoded.input_ids.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "attention_mask" => Tensor::from_array(encoded.attention_mask.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "token_type_ids" => {
                    Tensor::from_array(Array2::<i64>::zeros(encoded.input_ids.raw_dim()))
                        .map_err(|e| ExtractorError::Inference(e.to_string()))?
                        .into()
                }
                "words_mask" => Tensor::from_array(encoded.words_mask.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "text_lengths" => Tensor::from_array(encoded.text_lengths.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "span_idx" => Tensor::from_array(encoded.span_idx.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "span_mask" => Tensor::from_array(encoded.span_mask.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                unknown => {
                    return Err(ExtractorError::Inference(format!(
                        "unsupported GLiNER ONNX input tensor: {unknown}"
                    )));
                }
            };
            inputs.push((Cow::Borrowed(name.as_str()), value));
        }

        let outputs = session
            .run(inputs)
            .map_err(|e| ExtractorError::Inference(format!("ONNX execution failed: {e}")))?;
        let out_val = outputs.get("logits").unwrap_or(&outputs[0]);
        let view = out_val
            .try_extract_array::<f32>()
            .map_err(|e| ExtractorError::Inference(format!("failed to extract f32 logits: {e}")))?;
        Ok(view.to_owned())
    }

    fn run_dedicated_classifier(&self, text: &str) -> Result<f64, ExtractorError> {
        let Some(cls_mutex) = &self.classifier_session else {
            return Err(ExtractorError::Inference(
                "dedicated classifier session not loaded".into(),
            ));
        };
        let enc = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
        let len = enc.get_ids().len().min(self.max_length);
        if len == 0 {
            return Ok(0.0);
        }
        let ids: Vec<i64> = enc.get_ids()[..len]
            .iter()
            .copied()
            .map(i64::from)
            .collect();
        let mask: Vec<i64> = enc.get_attention_mask()[..len]
            .iter()
            .copied()
            .map(i64::from)
            .collect();
        let type_ids: Vec<i64> = enc.get_type_ids()[..len]
            .iter()
            .copied()
            .map(i64::from)
            .collect();

        let input_ids = Array2::from_shape_vec((1, len), ids)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
        let attention_mask = Array2::from_shape_vec((1, len), mask)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;
        let token_type_ids = Array2::from_shape_vec((1, len), type_ids)
            .map_err(|e| ExtractorError::Tokenization(e.to_string()))?;

        let mut session = cls_mutex.lock();
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|outlet| outlet.name().to_string())
            .collect();

        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(input_names.len());
        for name in &input_names {
            let value: SessionInputValue<'_> = match name.as_str() {
                "input_ids" => Tensor::from_array(input_ids.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "attention_mask" => Tensor::from_array(attention_mask.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                "token_type_ids" => Tensor::from_array(token_type_ids.clone())
                    .map_err(|e| ExtractorError::Inference(e.to_string()))?
                    .into(),
                unknown => {
                    return Err(ExtractorError::Inference(format!(
                        "unsupported classifier ONNX input tensor: {unknown}"
                    )));
                }
            };
            inputs.push((Cow::Borrowed(name.as_str()), value));
        }

        let outputs = session
            .run(inputs)
            .map_err(|e| ExtractorError::Inference(format!("classifier ONNX failed: {e}")))?;
        let out_val = outputs.get("logits").unwrap_or(&outputs[0]);
        let view = out_val
            .try_extract_array::<f32>()
            .map_err(|e| ExtractorError::Inference(format!("classifier logits error: {e}")))?;
        decode_action_logits(view, 1, 1)
    }

    fn classify_routing(&self, text: &str, words: &[WordToken]) -> Result<f64, ExtractorError> {
        if self.classifier_session.is_some() {
            return self.run_dedicated_classifier(text);
        }
        let encoded = encode_gliner_inputs(
            words,
            &ACTIONS,
            &self.tokenizer,
            self.max_width,
            self.max_length,
            &self.ent_token,
            &self.sep_token,
        )?;
        if encoded.effective_words == 0 {
            return Ok(0.0);
        }
        let logits = self.run_gliner_pass(&encoded)?;
        decode_action_logits(logits.view(), encoded.effective_words, self.max_width)
    }
}

impl SpanExtractor for GlinerOnnxExtractor {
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
        let words = split_words(text, self.splitter);
        if words.is_empty() {
            return Ok(Observation {
                spans: Vec::new(),
                needs_semantic: 0.0,
                supported: true,
            });
        }

        let encoded = encode_gliner_inputs(
            &words,
            &LABELS,
            &self.tokenizer,
            self.max_width,
            self.max_length,
            &self.ent_token,
            &self.sep_token,
        )?;
        if encoded.effective_words == 0 {
            return Ok(Observation {
                spans: Vec::new(),
                needs_semantic: 0.0,
                supported: true,
            });
        }

        let logits = self.run_gliner_pass(&encoded)?;
        let spans = decode_span_logits(
            text,
            &encoded.words,
            &LABELS,
            logits.view(),
            self.max_width,
            self.threshold,
            self.flat_ner,
        )?;

        // Query extraction skips semantic-routing classification completely.
        let needs_semantic = match purpose {
            ExtractionPurpose::Source => self.classify_routing(text, &words)?,
            ExtractionPurpose::Query => 0.0,
        };

        Ok(Observation {
            spans,
            needs_semantic,
            supported: true,
        })
    }
}

fn build_session_from_file(
    path: &Path,
    intra_threads: Option<usize>,
) -> Result<Session, ExtractorError> {
    let env = shared_ort_env()?;
    let mut builder = Session::builder(env)
        .map_err(|e| ExtractorError::ModelLoad(format!("session builder failed: {e}")))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| ExtractorError::ModelLoad(format!("optimization level failed: {e}")))?;
    if let Some(threads) = intra_threads {
        builder = builder
            .with_intra_threads(threads)
            .map_err(|e| ExtractorError::ModelLoad(format!("intra_threads failed: {e}")))?;
    }
    builder
        .commit_from_file(path)
        .map_err(|e| ExtractorError::ModelLoad(format!("failed to load ONNX model: {e}")))
}

fn build_session_from_memory(
    bytes: &[u8],
    intra_threads: Option<usize>,
) -> Result<Session, ExtractorError> {
    let env = shared_ort_env()?;
    let mut builder = Session::builder(env)
        .map_err(|e| ExtractorError::ModelLoad(format!("session builder failed: {e}")))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| ExtractorError::ModelLoad(format!("optimization level failed: {e}")))?;
    if let Some(threads) = intra_threads {
        builder = builder
            .with_intra_threads(threads)
            .map_err(|e| ExtractorError::ModelLoad(format!("intra_threads failed: {e}")))?;
    }
    builder
        .commit_from_memory(bytes)
        .map_err(|e| ExtractorError::ModelLoad(format!("failed to load in-memory ONNX: {e}")))
}

type ResolvedArtifacts = (
    PathBuf,
    PathBuf,
    Option<GlinerModelMetadata>,
    Option<PathBuf>,
);

fn resolve_local_artifacts(
    dir: &Path,
    config: &GlinerConfig,
) -> Result<ResolvedArtifacts, ExtractorError> {
    let tokenizer_path = dir.join("tokenizer.json");
    if !tokenizer_path.is_file() {
        return Err(ExtractorError::ModelLoad(
            "local model directory is missing tokenizer.json".into(),
        ));
    }

    let onnx_path = if let Some(explicit) = &config.onnx_filename {
        let candidate = dir.join(explicit);
        if !candidate.is_file() {
            return Err(ExtractorError::ModelLoad(format!(
                "configured ONNX artifact not found: {explicit}"
            )));
        }
        candidate
    } else {
        DEFAULT_ONNX_CANDIDATES
            .iter()
            .map(|rel| dir.join(rel))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                ExtractorError::ModelLoad(
                    "local model directory is missing model.onnx / onnx/model.onnx".into(),
                )
            })?
    };

    let metadata = read_optional_metadata(dir);
    let classifier_path = match &config.classifier_onnx_path {
        Some(p) => {
            if !p.is_file() {
                return Err(ExtractorError::ModelLoad(
                    "configured classifier_onnx_path does not exist".into(),
                ));
            }
            Some(p.clone())
        }
        None => {
            let default_cls = dir.join("classifier.onnx");
            if default_cls.is_file() {
                Some(default_cls)
            } else {
                None
            }
        }
    };

    Ok((onnx_path, tokenizer_path, metadata, classifier_path))
}

fn read_optional_metadata(dir: &Path) -> Option<GlinerModelMetadata> {
    for name in ["gliner_config.json", "config.json"] {
        let path = dir.join(name);
        if let Ok(raw) = std::fs::read(&path)
            && let Ok(parsed) = serde_json::from_slice::<GlinerModelMetadata>(&raw)
        {
            return Some(parsed);
        }
    }
    None
}

fn resolve_hf_artifacts(config: &GlinerConfig) -> Result<ResolvedArtifacts, ExtractorError> {
    let client = hf_hub::HFClientSync::new()
        .map_err(|e| ExtractorError::ModelLoad(format!("hf-hub client init failed: {e}")))?;
    let (owner, name) = hf_hub::split_id(&config.model);
    let repo = client.model(owner, name);

    let tokenizer_path = repo
        .download_file()
        .filename("tokenizer.json")
        .revision(config.revision.clone())
        .send()
        .map_err(|e| ExtractorError::ModelLoad(format!("failed to fetch tokenizer.json: {e}")))?;

    let onnx_path = if let Some(explicit) = &config.onnx_filename {
        repo.download_file()
            .filename(explicit.clone())
            .revision(config.revision.clone())
            .send()
            .map_err(|e| ExtractorError::ModelLoad(format!("failed to fetch {explicit}: {e}")))?
    } else {
        let mut found = None;
        let mut last_err = String::new();
        for candidate in DEFAULT_ONNX_CANDIDATES {
            match repo
                .download_file()
                .filename(candidate)
                .revision(config.revision.clone())
                .send()
            {
                Ok(path) => {
                    found = Some(path);
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }
        found.ok_or_else(|| {
            ExtractorError::ModelLoad(format!(
                "failed to fetch ONNX weights at pinned revision: {last_err}"
            ))
        })?
    };

    let metadata = ["gliner_config.json", "config.json"]
        .into_iter()
        .find_map(|filename| {
            let path = repo
                .download_file()
                .filename(filename)
                .revision(config.revision.clone())
                .send()
                .ok()?;
            let raw = std::fs::read(path).ok()?;
            serde_json::from_slice::<GlinerModelMetadata>(&raw).ok()
        });

    let classifier_path = match &config.classifier_onnx_path {
        Some(p) => {
            if !p.is_file() {
                return Err(ExtractorError::ModelLoad(
                    "configured classifier_onnx_path does not exist".into(),
                ));
            }
            Some(p.clone())
        }
        None => None,
    };

    Ok((onnx_path, tokenizer_path, metadata, classifier_path))
}
