//! Channel-balanced rerank admission, single-stage and two-stage cascade reranking
//! with `stage2_degraded` graceful fallback, and rerank diagnostics.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use memstation_domain::{
    MemoryDocument, MemoryType, RerankCascadeInput, RerankDocument, RerankInput, RerankResult,
    SearchInput, extract_doc_category, extract_doc_topics, metadata_string,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ports::Reranker;

/// Runtime configuration for memory candidate reranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankConfig {
    pub model: String,
    pub stage2_model: String,
    pub cascade_top_k: usize,
    pub candidate_selection: String,
    pub candidate_multiplier: usize,
    pub min_candidates: usize,
    pub max_candidates: usize,
}

impl Default for RerankConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            stage2_model: String::new(),
            cascade_top_k: 20,
            candidate_selection: "balanced".into(),
            candidate_multiplier: 6,
            min_candidates: 30,
            max_candidates: 100,
        }
    }
}

impl RerankConfig {
    pub fn normalized(&self) -> Self {
        let def = Self::default();
        let mut cfg = self.clone();
        cfg.model = cfg.model.trim().to_string();
        cfg.stage2_model = cfg.stage2_model.trim().to_string();
        if cfg.cascade_top_k == 0 {
            cfg.cascade_top_k = def.cascade_top_k;
        }
        cfg.cascade_top_k = cfg.cascade_top_k.min(200);
        if cfg.candidate_selection != "preliminary" {
            cfg.candidate_selection = "balanced".into();
        }
        if cfg.candidate_multiplier == 0 {
            cfg.candidate_multiplier = def.candidate_multiplier;
        }
        cfg.candidate_multiplier = cfg.candidate_multiplier.min(16);
        if cfg.min_candidates == 0 {
            cfg.min_candidates = def.min_candidates;
        }
        if cfg.max_candidates == 0 {
            cfg.max_candidates = def.max_candidates;
        }
        if cfg.max_candidates < cfg.min_candidates {
            cfg.max_candidates = cfg.min_candidates;
        }
        cfg.min_candidates = cfg.min_candidates.min(200);
        cfg.max_candidates = cfg.max_candidates.min(200);
        cfg
    }

    pub fn enabled(&self) -> bool {
        !self.model.trim().is_empty()
    }

    pub fn cascade_enabled(&self) -> bool {
        let cfg = self.normalized();
        !cfg.model.is_empty() && !cfg.stage2_model.is_empty() && cfg.stage2_model != cfg.model
    }

    pub fn candidate_limit(&self, top_n: usize) -> usize {
        let cfg = self.normalized();
        top_n
            .min(cfg.max_candidates)
            .saturating_mul(cfg.candidate_multiplier)
            .max(cfg.min_candidates)
            .min(cfg.max_candidates)
    }
}

/// Counts for a single candidate admission bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RerankAdmissionCounts {
    pub available: usize,
    pub submitted: usize,
}

/// Diagnostic breakdown of which candidates entered the rerank pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RerankAdmissionDiagnostics {
    pub query_scored: RerankAdmissionCounts,
    pub expansion_only: RerankAdmissionCounts,
    pub source_mention: RerankAdmissionCounts,
}

/// Full telemetry and status record for a reranking pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RerankDiagnostics {
    pub input_bytes: usize,
    pub max_document_bytes: usize,
    pub score_policy: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    pub candidates: usize,
    pub scored: usize,
    pub excluded: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub selection: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage1_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage2_model: String,
    #[serde(default)]
    pub stage2_candidates: usize,
    #[serde(default)]
    pub stage1_millis: f64,
    #[serde(default)]
    pub stage2_millis: f64,
    pub millis: f64,
    pub admission: RerankAdmissionDiagnostics,
}

/// Internal candidate structure carrying all pre-rerank retrieval signals.
#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub document: MemoryDocument,
    pub preliminary_score: f64,
    pub base_semantic_score: f64,
    pub keyword_score: f64,
    pub entity_score: f64,
    pub relation_expansion: f64,
    pub supersession_boost: f64,
    pub conversation_boost: f64,
}

/// Formats a [`MemoryDocument`] for cross-encoder reranking.
///
/// Supplies concise structured disambiguation headers (`category`, `topics`, `subject`,
/// `fact_key`, validity window, `title`) for facts and typed memories while keeping raw
/// segments lean.
pub fn rerank_document_text(doc: &MemoryDocument) -> String {
    let content = doc.content.trim();
    if content.is_empty() {
        return String::new();
    }
    let recorded = metadata_string(&doc.metadata, "source_session_time");
    match doc.memory_type {
        MemoryType::Fact => {
            let mut tags = vec!["fact".to_string()];
            let cat = extract_doc_category(&doc.metadata);
            if !cat.is_empty() {
                tags.push(format!("category: {cat}"));
            }
            let topics = extract_doc_topics(&doc.metadata);
            if !topics.is_empty() {
                tags.push(format!("topics: {}", topics.join(", ")));
            }
            let subject = metadata_string(&doc.metadata, "subject");
            if !subject.is_empty() {
                tags.push(format!("subject: {subject}"));
            }
            let key = metadata_string(&doc.metadata, "fact_key");
            if !key.is_empty() {
                tags.push(format!("key: {key}"));
            }
            if !recorded.is_empty() {
                tags.push(format!("recorded: {recorded}"));
            }
            if let Some(from) = doc.valid_from {
                if let Some(to) = doc.valid_to {
                    tags.push(format!(
                        "valid: {}..{}",
                        from.format("%Y-%m-%d"),
                        to.format("%Y-%m-%d")
                    ));
                } else {
                    tags.push(format!("valid: {}..", from.format("%Y-%m-%d")));
                }
            }
            format!("[{}] {}", tags.join(" | "), content)
        }
        MemoryType::Impression => {
            let mut tags = vec!["impression".to_string()];
            let subject = metadata_string(&doc.metadata, "subject");
            if !subject.is_empty() {
                tags.push(format!("subject: {subject}"));
            }
            let sentiment = metadata_string(&doc.metadata, "sentiment");
            if !sentiment.is_empty() {
                tags.push(format!("sentiment: {sentiment}"));
            }
            if !recorded.is_empty() {
                tags.push(format!("recorded: {recorded}"));
            }
            format!("[{}] {}", tags.join(" | "), content)
        }
        MemoryType::Summary => format!("[summary] {content}"),
        MemoryType::Segment => format!("[segment] {content}"),
        ref other => {
            let mut tags = vec![other.as_str().to_string()];
            let title = metadata_string(&doc.metadata, "title");
            if !title.is_empty() {
                tags.push(format!("title: {title}"));
            }
            let topic_label = metadata_string(&doc.metadata, "topic_label");
            if !topic_label.is_empty() && topic_label != title {
                tags.push(format!("topic: {topic_label}"));
            }
            let subject = metadata_string(&doc.metadata, "subject");
            if !subject.is_empty() {
                tags.push(format!("subject: {subject}"));
            }
            let topics = extract_doc_topics(&doc.metadata);
            if !topics.is_empty() {
                tags.push(format!("topics: {}", topics.join(", ")));
            }
            if !recorded.is_empty() {
                tags.push(format!("recorded: {recorded}"));
            }
            if let Some(from) = doc.valid_from {
                if let Some(to) = doc.valid_to {
                    tags.push(format!(
                        "valid: {}..{}",
                        from.format("%Y-%m-%d"),
                        to.format("%Y-%m-%d")
                    ));
                } else {
                    tags.push(format!("valid: {}..", from.format("%Y-%m-%d")));
                }
            }
            let anchor = metadata_string(&doc.metadata, "time_anchor");
            if !anchor.is_empty() {
                tags.push(format!("time: {anchor}"));
            }
            format!("[{}] {}", tags.join(" | "), content)
        }
    }
}

/// Returns true if a candidate passed rerank admission (or if reranking was not applied).
pub fn rerank_eligible(
    node_id: &str,
    ranks: &HashMap<String, usize>,
    diagnostic: &RerankDiagnostics,
) -> bool {
    if diagnostic.status != "applied" {
        return true;
    }
    ranks.contains_key(node_id)
}

/// Reserves channel-balanced and stratum-diversified slots in the cross-encoder rerank pool.
///
/// For small pools (`limit < 12`) or single-stratum candidate sets (e.g., `Segment`-only or
/// derived-only searches), reserves `limit / 3` slots for each direct recall channel (dense
/// vector, lexical keyword, entity excluding `source_mention`).
///
/// For mixed-strata candidate pools (`limit >= 12` containing both verbatim `Segment` passages
/// and derived semantic records), guarantees a lightweight `12.5%` (`(limit / 8).max(2)`) passage
/// stratum floor across distinct conversations alongside a proportional `(limit / 5).max(4)`
/// per-session cap on derived records (`10` for `limit = 50`) so extreme single-session monopolies
/// are prevented without clipping multi-fact sessions or thematic summaries.
pub fn balance_rerank_channels(ordered: &[SearchCandidate], limit: usize) -> Vec<SearchCandidate> {
    let quota = limit / 3;
    if quota == 0 || ordered.len() <= limit {
        return ordered.to_vec();
    }

    let signals: [fn(&SearchCandidate) -> f64; 3] = [
        |c| c.base_semantic_score,
        |c| c.keyword_score,
        |c| {
            if is_source_mention(&c.document) {
                0.0
            } else {
                c.entity_score
            }
        },
    ];

    let has_segments = ordered
        .iter()
        .any(|c| c.document.memory_type == MemoryType::Segment);
    let has_derived = ordered
        .iter()
        .any(|c| c.document.memory_type != MemoryType::Segment && !is_source_mention(&c.document));

    if limit < 12 || !has_segments || !has_derived {
        let mut out = Vec::with_capacity(ordered.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(ordered.len());

        for signal in signals {
            let mut channel = ordered.to_vec();
            channel.sort_by(|a, b| signal(b).total_cmp(&signal(a)));
            let mut selected = 0usize;
            for c in &channel {
                if signal(c) <= 0.0 || selected >= quota {
                    break;
                }
                let id = c.document.node_id.as_str();
                if id.is_empty() || rerank_document_text(&c.document).is_empty() {
                    continue;
                }
                if seen.insert(id.to_string()) {
                    out.push(c.clone());
                }
                selected += 1;
            }
        }

        for c in ordered {
            let id = c.document.node_id.as_str();
            if !id.is_empty()
                && !rerank_document_text(&c.document).is_empty()
                && seen.insert(id.to_string())
            {
                out.push(c.clone());
            }
        }
        return out;
    }

    // Mixed-strata admission: lightweight verbatim passage floor + generous anti-monopoly cap.
    let mut out = Vec::with_capacity(ordered.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(ordered.len());
    let mut seg_per_conv: HashMap<&str, usize> = HashMap::new();
    let mut derived_per_conv: HashMap<&str, usize> = HashMap::new();

    let seg_quota = (limit / 8).max(2); // e.g., 6 of 50 slots reserved for distinct-session Segments
    let seg_chan_quota = (seg_quota / 2).max(1);
    let seg_signals: [fn(&SearchCandidate) -> f64; 2] =
        [|c| c.base_semantic_score, |c| c.keyword_score];

    for signal in seg_signals {
        let mut channel: Vec<&SearchCandidate> = ordered
            .iter()
            .filter(|c| c.document.memory_type == MemoryType::Segment)
            .collect();
        channel.sort_by(|a, b| signal(b).total_cmp(&signal(a)));
        let mut selected = 0usize;
        for c in channel {
            if out.len() >= seg_quota || selected >= seg_chan_quota || signal(c) <= 0.0 {
                break;
            }
            let id = c.document.node_id.as_str();
            if id.is_empty() || seen.contains(id) || rerank_document_text(&c.document).is_empty() {
                continue;
            }
            let conv = c.document.conversation_id.trim();
            if !conv.is_empty() && seg_per_conv.get(conv).copied().unwrap_or(0) >= 1 {
                continue;
            }
            seen.insert(id.to_string());
            if !conv.is_empty() {
                *seg_per_conv.entry(conv).or_insert(0) += 1;
            }
            out.push(c.clone());
            selected += 1;
        }
    }
    // Fill remaining segment floor from preliminary-score-ordered segments across distinct sessions.
    for c in ordered {
        if out.len() >= seg_quota {
            break;
        }
        if c.document.memory_type != MemoryType::Segment || c.preliminary_score <= 0.0 {
            continue;
        }
        let id = c.document.node_id.as_str();
        if id.is_empty() || seen.contains(id) || rerank_document_text(&c.document).is_empty() {
            continue;
        }
        let conv = c.document.conversation_id.trim();
        if !conv.is_empty() && seg_per_conv.get(conv).copied().unwrap_or(0) >= 1 {
            continue;
        }
        seen.insert(id.to_string());
        if !conv.is_empty() {
            *seg_per_conv.entry(conv).or_insert(0) += 1;
        }
        out.push(c.clone());
    }

    // Channel-balanced admission for remaining slots with proportional anti-monopoly cap (10 at limit=50).
    let max_derived_per_conv = (limit / 5).max(4);
    let remaining_for_channels = limit.saturating_sub(out.len());
    let chan_quota = (remaining_for_channels / 3).max(1);

    for signal in signals {
        let mut channel: Vec<&SearchCandidate> = ordered.iter().collect();
        channel.sort_by(|a, b| signal(b).total_cmp(&signal(a)));
        let mut selected = 0usize;
        for c in channel {
            if out.len() >= limit || selected >= chan_quota || signal(c) <= 0.0 {
                break;
            }
            let id = c.document.node_id.as_str();
            if id.is_empty() || seen.contains(id) || rerank_document_text(&c.document).is_empty() {
                continue;
            }
            let conv = c.document.conversation_id.trim();
            if c.document.memory_type != MemoryType::Segment
                && !conv.is_empty()
                && derived_per_conv.get(conv).copied().unwrap_or(0) >= max_derived_per_conv
            {
                continue;
            }
            seen.insert(id.to_string());
            if !conv.is_empty() && c.document.memory_type != MemoryType::Segment {
                *derived_per_conv.entry(conv).or_insert(0) += 1;
            }
            out.push(c.clone());
            selected += 1;
        }
    }

    // Fill up to `limit` respecting per-conversation anti-crowding first.
    for c in ordered {
        if out.len() >= limit {
            break;
        }
        let id = c.document.node_id.as_str();
        if id.is_empty()
            || seen.contains(id)
            || is_source_mention(&c.document)
            || rerank_document_text(&c.document).is_empty()
        {
            continue;
        }
        let conv = c.document.conversation_id.trim();
        if c.document.memory_type != MemoryType::Segment
            && !conv.is_empty()
            && derived_per_conv.get(conv).copied().unwrap_or(0) >= max_derived_per_conv
        {
            continue;
        }
        seen.insert(id.to_string());
        if !conv.is_empty() && c.document.memory_type != MemoryType::Segment {
            *derived_per_conv.entry(conv).or_insert(0) += 1;
        }
        out.push(c.clone());
    }

    // Append remaining valid candidates in preliminary-score order.
    for c in ordered {
        let id = c.document.node_id.as_str();
        if !id.is_empty()
            && !rerank_document_text(&c.document).is_empty()
            && seen.insert(id.to_string())
        {
            out.push(c.clone());
        }
    }
    out
}

pub fn describe_rerank_admission(
    candidates: &[SearchCandidate],
    submitted: &HashSet<String>,
) -> RerankAdmissionDiagnostics {
    let mut diag = RerankAdmissionDiagnostics::default();
    let mut seen = HashSet::new();
    for c in candidates {
        let id = c.document.node_id.as_str();
        if id.is_empty()
            || !seen.insert(id.to_string())
            || rerank_document_text(&c.document).is_empty()
        {
            continue;
        }
        let is_sub = submitted.contains(id);
        let scored = c.base_semantic_score > 0.0
            || c.keyword_score > 0.0
            || c.entity_score > 0.0
            || c.relation_expansion > 0.0;
        if scored {
            diag.query_scored.available += 1;
            if is_sub {
                diag.query_scored.submitted += 1;
            }
        } else if c.conversation_boost > 0.0 || c.supersession_boost > 0.0 {
            diag.expansion_only.available += 1;
            if is_sub {
                diag.expansion_only.submitted += 1;
            }
        }
        if is_source_mention(&c.document) {
            diag.source_mention.available += 1;
            if is_sub {
                diag.source_mention.submitted += 1;
            }
        }
    }
    diag
}

/// Atomically validates a rerank response batch and returns a deterministically sorted copy.
pub fn validate_and_sort_rerank_results(
    results: &[RerankResult],
    expected_count: usize,
    allowed: &HashSet<String>,
) -> Result<Vec<RerankResult>, &'static str> {
    if results.len() != expected_count {
        return Err("incomplete_response");
    }
    let mut seen = HashSet::with_capacity(results.len());
    for item in results {
        if !allowed.contains(&item.document_id)
            || !seen.insert(item.document_id.as_str())
            || !item.score.is_finite()
            || !(0.0..=1.0).contains(&item.score)
        {
            return Err("invalid_response");
        }
    }
    let mut sorted = results.to_vec();
    sorted.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.document_id.cmp(&b.document_id))
    });
    Ok(sorted)
}

pub fn apply_single_stage_rerank(
    scores: &mut HashMap<String, f64>,
    ranks: &mut HashMap<String, usize>,
    results: &[RerankResult],
    total_candidates: usize,
    reason: &str,
    diagnostic: &mut RerankDiagnostics,
) {
    for (i, item) in results.iter().enumerate() {
        scores.insert(item.document_id.clone(), item.score);
        ranks.insert(item.document_id.clone(), i + 1);
    }
    diagnostic.status = "applied".into();
    diagnostic.reason = reason.to_string();
    diagnostic.scored = results.len();
    diagnostic.score_policy = "relevance_v1".into();
    diagnostic.excluded = total_candidates.saturating_sub(results.len());
}

/// Applies Stage-2 scores to top-K promoted candidates and caps Stage-1 tail scores strictly
/// below the lowest Stage-2 score (`min(min_stage2 * 0.5, 0.01)`).
pub fn apply_cascade_rerank_scores(
    scores: &mut HashMap<String, f64>,
    ranks: &mut HashMap<String, usize>,
    stage1_results: &[RerankResult],
    stage2_results: &[RerankResult],
    promote_k: usize,
    total_candidates: usize,
    diagnostic: &mut RerankDiagnostics,
) {
    let min_stage2 = stage2_results.last().map(|r| r.score).unwrap_or(0.0);
    let tail_cap = (min_stage2 * 0.5).clamp(0.0, 0.01);

    let mut rank = 1usize;
    for item in stage2_results {
        scores.insert(item.document_id.clone(), item.score);
        ranks.insert(item.document_id.clone(), rank);
        rank += 1;
    }
    for item in stage1_results.iter().skip(promote_k) {
        let tail_score = (item.score * tail_cap).min(tail_cap);
        scores.insert(item.document_id.clone(), tail_score);
        ranks.insert(item.document_id.clone(), rank);
        rank += 1;
    }
    diagnostic.status = "applied".into();
    diagnostic.reason.clear();
    diagnostic.scored = scores.len();
    diagnostic.score_policy = "relevance_v1".into();
    diagnostic.excluded = total_candidates.saturating_sub(scores.len());
}

/// Runs the complete single-stage or two-stage cascade reranking pipeline over candidates.
pub async fn rerank_candidates(
    reranker: Option<&dyn Reranker>,
    cfg: &RerankConfig,
    input: &SearchInput,
    candidates: &[SearchCandidate],
) -> (
    HashMap<String, f64>,
    HashMap<String, usize>,
    RerankDiagnostics,
) {
    crate::BrokerScope::search(input, 0)
        .run(rerank_scoped(reranker, cfg, input, candidates))
        .await
}
async fn rerank_scoped(
    reranker: Option<&dyn Reranker>,
    cfg: &RerankConfig,
    input: &SearchInput,
    candidates: &[SearchCandidate],
) -> (
    HashMap<String, f64>,
    HashMap<String, usize>,
    RerankDiagnostics,
) {
    let start = Instant::now();
    let cfg = cfg.normalized();
    let mut scores = HashMap::new();
    let mut ranks = HashMap::new();
    let mut diagnostic = RerankDiagnostics {
        status: "disabled".into(),
        score_policy: "hybrid_v2".into(),
        selection: cfg.candidate_selection.clone(),
        ..Default::default()
    };

    let finalize = |diag: &mut RerankDiagnostics| {
        diag.millis = start.elapsed().as_secs_f64() * 1000.0;
    };

    if !cfg.enabled() {
        diagnostic.reason = "configuration".into();
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }
    let Some(reranker) = reranker else {
        diagnostic.status = "degraded".into();
        diagnostic.reason = "unavailable".into();
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    };
    diagnostic.status = "skipped".into();
    if input.query.trim().is_empty() {
        diagnostic.reason = "empty_query".into();
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }
    if input.top_n > cfg.max_candidates {
        diagnostic.reason = "candidate_budget_below_top_n".into();
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }

    let mut ordered = candidates.to_vec();
    ordered.sort_by(|a, b| {
        b.preliminary_score
            .total_cmp(&a.preliminary_score)
            .then_with(|| b.document.updated_at.cmp(&a.document.updated_at))
            .then_with(|| a.document.node_id.cmp(&b.document.node_id))
    });

    let limit = cfg.candidate_limit(input.top_n).min(ordered.len());
    if cfg.candidate_selection == "balanced" {
        ordered = balance_rerank_channels(&ordered, limit);
    }

    let mut documents = Vec::with_capacity(limit);
    let mut allowed = HashSet::with_capacity(limit);
    for candidate in &ordered {
        if documents.len() >= limit {
            break;
        }
        let id = candidate.document.node_id.as_str();
        let text = rerank_document_text(&candidate.document);
        if id.is_empty() || text.is_empty() || !allowed.insert(id.to_string()) {
            continue;
        }
        diagnostic.input_bytes += text.len();
        diagnostic.max_document_bytes = diagnostic.max_document_bytes.max(text.len());
        documents.push(RerankDocument {
            id: id.to_string(),
            text,
        });
    }

    diagnostic.candidates = documents.len();
    diagnostic.admission = describe_rerank_admission(candidates, &allowed);
    if documents.len() < 2 {
        diagnostic.reason = "insufficient_candidates".into();
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }

    diagnostic.status = "degraded".into();

    // Single-stage path.
    if !cfg.cascade_enabled() {
        let s1_start = Instant::now();
        diagnostic.stage1_model = cfg.model.clone();
        match run_stage(
            reranker,
            &input.user_id,
            &input.query,
            &cfg.model,
            &documents,
            &allowed,
        )
        .await
        {
            Ok(results) => {
                diagnostic.stage1_millis = s1_start.elapsed().as_secs_f64() * 1000.0;
                apply_single_stage_rerank(
                    &mut scores,
                    &mut ranks,
                    &results,
                    candidates.len(),
                    "",
                    &mut diagnostic,
                );
            }
            Err(reason) => {
                diagnostic.stage1_millis = s1_start.elapsed().as_secs_f64() * 1000.0;
                diagnostic.reason = reason.into();
            }
        }
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }

    // Two-stage cascade path.
    diagnostic.stage1_model = cfg.model.clone();
    diagnostic.stage2_model = cfg.stage2_model.clone();
    let promote_k = cfg.cascade_top_k.max(input.top_n).min(documents.len());

    // When the entire candidate pool already fits inside Stage-2 promotion budget,
    // skip Stage 1 and score directly with Stage 2.
    if documents.len() <= promote_k {
        let s2_start = Instant::now();
        diagnostic.stage2_candidates = documents.len();
        match run_stage(
            reranker,
            &input.user_id,
            &input.query,
            &cfg.stage2_model,
            &documents,
            &allowed,
        )
        .await
        {
            Ok(results) => {
                diagnostic.stage2_millis = s2_start.elapsed().as_secs_f64() * 1000.0;
                apply_single_stage_rerank(
                    &mut scores,
                    &mut ranks,
                    &results,
                    candidates.len(),
                    "",
                    &mut diagnostic,
                );
            }
            Err(reason) => {
                diagnostic.stage2_millis = s2_start.elapsed().as_secs_f64() * 1000.0;
                diagnostic.reason = reason.into();
            }
        }
        finalize(&mut diagnostic);
        return (scores, ranks, diagnostic);
    }

    // Try native single-call local Metal cascade fast path first.
    let cascade_start = Instant::now();
    match reranker
        .rerank_cascade(RerankCascadeInput {
            user_id: input.user_id.clone(),
            query: input.query.clone(),
            stage1_model: cfg.model.clone(),
            stage2_model: cfg.stage2_model.clone(),
            promote_k,
            documents: documents.clone(),
        })
        .await
    {
        Ok(Some(cascade_out)) => {
            let total_ms = cascade_start.elapsed().as_secs_f64() * 1000.0;
            diagnostic.stage1_millis = if cascade_out.stage1_millis > 0.0 {
                cascade_out.stage1_millis
            } else {
                total_ms
            };
            diagnostic.stage2_millis = cascade_out.stage2_millis;

            let stage1_results = match validate_and_sort_rerank_results(
                &cascade_out.stage1_results,
                documents.len(),
                &allowed,
            ) {
                Ok(r) => r,
                Err(reason) => {
                    diagnostic.reason = reason.into();
                    finalize(&mut diagnostic);
                    return (scores, ranks, diagnostic);
                }
            };
            let stage2_allowed: HashSet<String> = stage1_results
                .iter()
                .take(promote_k)
                .map(|r| r.document_id.clone())
                .collect();
            diagnostic.stage2_candidates = stage2_allowed.len();

            if cascade_out.stage2_error.is_some() {
                apply_single_stage_rerank(
                    &mut scores,
                    &mut ranks,
                    &stage1_results,
                    candidates.len(),
                    "stage2_degraded",
                    &mut diagnostic,
                );
                finalize(&mut diagnostic);
                return (scores, ranks, diagnostic);
            }

            match validate_and_sort_rerank_results(
                &cascade_out.stage2_results,
                stage2_allowed.len(),
                &stage2_allowed,
            ) {
                Ok(stage2_results) => {
                    apply_cascade_rerank_scores(
                        &mut scores,
                        &mut ranks,
                        &stage1_results,
                        &stage2_results,
                        promote_k,
                        candidates.len(),
                        &mut diagnostic,
                    );
                }
                Err(_) => {
                    apply_single_stage_rerank(
                        &mut scores,
                        &mut ranks,
                        &stage1_results,
                        candidates.len(),
                        "stage2_degraded",
                        &mut diagnostic,
                    );
                }
            }
            finalize(&mut diagnostic);
            return (scores, ranks, diagnostic);
        }
        Ok(None) => {
            // Backend does not support native cascade; fall through to sequential 2-stage calls.
        }
        Err(_) => {
            diagnostic.stage1_millis = cascade_start.elapsed().as_secs_f64() * 1000.0;
            diagnostic.reason = "provider_error".into();
            finalize(&mut diagnostic);
            return (scores, ranks, diagnostic);
        }
    }

    // Sequential 2-stage cascade: Stage 1 over full pool -> Stage 2 over top promote_k.
    let s1_start = Instant::now();
    let stage1_results = match run_stage(
        reranker,
        &input.user_id,
        &input.query,
        &cfg.model,
        &documents,
        &allowed,
    )
    .await
    {
        Ok(res) => {
            diagnostic.stage1_millis = s1_start.elapsed().as_secs_f64() * 1000.0;
            res
        }
        Err(reason) => {
            diagnostic.stage1_millis = s1_start.elapsed().as_secs_f64() * 1000.0;
            diagnostic.reason = reason.into();
            finalize(&mut diagnostic);
            return (scores, ranks, diagnostic);
        }
    };

    let doc_by_id: HashMap<&str, &RerankDocument> =
        documents.iter().map(|d| (d.id.as_str(), d)).collect();
    let mut stage2_docs = Vec::with_capacity(promote_k);
    let mut stage2_allowed = HashSet::with_capacity(promote_k);
    for item in stage1_results.iter().take(promote_k) {
        if let Some(d) = doc_by_id.get(item.document_id.as_str()) {
            stage2_docs.push((*d).clone());
            stage2_allowed.insert(d.id.clone());
        }
    }

    let s2_start = Instant::now();
    diagnostic.stage2_candidates = stage2_docs.len();
    match run_stage(
        reranker,
        &input.user_id,
        &input.query,
        &cfg.stage2_model,
        &stage2_docs,
        &stage2_allowed,
    )
    .await
    {
        Ok(stage2_results) => {
            diagnostic.stage2_millis = s2_start.elapsed().as_secs_f64() * 1000.0;
            apply_cascade_rerank_scores(
                &mut scores,
                &mut ranks,
                &stage1_results,
                &stage2_results,
                promote_k,
                candidates.len(),
                &mut diagnostic,
            );
        }
        Err(_) => {
            diagnostic.stage2_millis = s2_start.elapsed().as_secs_f64() * 1000.0;
            apply_single_stage_rerank(
                &mut scores,
                &mut ranks,
                &stage1_results,
                candidates.len(),
                "stage2_degraded",
                &mut diagnostic,
            );
        }
    }

    finalize(&mut diagnostic);
    (scores, ranks, diagnostic)
}

async fn run_stage(
    reranker: &dyn Reranker,
    user_id: &str,
    query: &str,
    model: &str,
    documents: &[RerankDocument],
    allowed: &HashSet<String>,
) -> Result<Vec<RerankResult>, &'static str> {
    let results = reranker
        .rerank(RerankInput {
            user_id: user_id.to_string(),
            query: query.to_string(),
            model: model.to_string(),
            top_n: documents.len(),
            documents: documents.to_vec(),
        })
        .await
        .map_err(|_| "provider_error")?;
    validate_and_sort_rerank_results(&results, documents.len(), allowed)
}

pub(crate) fn is_source_mention(doc: &MemoryDocument) -> bool {
    doc.memory_type == MemoryType::Entity
        && doc.metadata.get("interpretation") == Some(&Value::String("source_mention".into()))
}
