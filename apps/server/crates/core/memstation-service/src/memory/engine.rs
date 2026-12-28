//! Core hybrid memory retrieval, graph expansion, reranking, historical search,
//! evidence preparation, and gateway prompt/tool injection engine.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::visibility::SourceAccess;
use chrono::{DateTime, NaiveDate, Utc};
use memstation_domain::{
    ContentBlock, ContentBlockType, DomainError, DomainResult, EmbeddingInput,
    EntityRecallDiagnostics, FactLineage, InjectionResult, KeywordMatch,
    MEMORY_CONTEXT_BLOCK_METADATA_KEY, MEMORY_RELATION_MENTIONS_ENTITY,
    MEMORY_SYNTHETIC_TURN_METADATA_KEY, MemoryDocument, MemoryType, MessageRole, Mode, RecallPath,
    RelationQuery, SearchInput, SearchResult, ToolDefinition, UnifiedMessage, UnifiedRequest,
    extract_doc_category, extract_doc_topics, metadata_bool, metadata_string,
    normalize_category_filter, normalize_topics, personal_workspace_id, validate_relation_mode,
};
use memstation_store::{
    LexicalSearchInput, MemoryRepository, VectorSearchInput, VectorSearchResult, VectorStore,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::memorygen::MemoryGenerationService;
use crate::ports::{Embedder, QueryEntityExtractor, Reranker, SourceContextReader};

use super::evidence::{
    EvidenceConfig, EvidenceOptions, EvidencePacket, build_evidence_system_prompt,
    injection_eligible, measure_evidence_coverage, merge_injection_memories, pack_evidence,
};
use super::graph::{RelationRecallConfig, apply_entity_seeds, expand_relation_paths};
use super::reranking::{
    RerankConfig, RerankDiagnostics, SearchCandidate, rerank_candidates, rerank_eligible,
};
use super::scoring::{
    ScoreComponents, SearchVariant, balance_seed_channels, combine_direct_signal,
    fuse_channel_ranks_rrf, score_document_at,
};
use super::source_turns::{apply_turn_support, turn_support};
use super::timeline::{SourceKey, source_key};

pub(super) mod summary;

const MAX_RANKED_POOL: usize = 128;

// Repository traversal and the enclosing recall have separate deadlines.
// Discard partial results on either timeout. Other failures must propagate.
async fn recall_with_budget<T>(
    budget: Duration,
    read: impl Future<Output = DomainResult<T>>,
) -> DomainResult<Option<T>> {
    let deadline = tokio::time::Instant::now() + budget;
    match tokio::time::timeout_at(deadline, read).await {
        Err(_) | Ok(Err(DomainError::RelationTimeout)) => Ok(None),
        Ok(Ok(_)) if tokio::time::Instant::now() >= deadline => Ok(None),
        Ok(result) => result.map(Some),
    }
}

// Only the current traversal can supply edges, a winning path or a timeout.
fn apply_graph_evidence(doc: &mut MemoryDocument, path: Option<&RecallPath>, timed_out: bool) {
    doc.related.clear();
    doc.metadata.remove("recall_path");
    doc.metadata.remove("summary_support");
    doc.metadata.remove("graph_timeout");
    if timed_out {
        doc.metadata
            .insert("graph_timeout".into(), Value::Bool(true));
    } else if let Some(path) = path
        && let Ok(value) = serde_json::to_value(path)
    {
        doc.metadata.insert("recall_path".into(), value);
    }
}

// Keep the bounded, already-ranked pool available to the evidence packer.
// Move the tail instead of cloning potentially long source segments.
fn split_ranked_pool(
    mut ranked: Vec<MemoryDocument>,
    top_n: usize,
    query: &str,
    rerank_applied: bool,
) -> (Vec<MemoryDocument>, Vec<MemoryDocument>) {
    ranked.truncate(MAX_RANKED_POOL);
    let primary = if rerank_applied && top_n >= 10 && ranked.len() > top_n {
        select_sufficiency_top_n(&ranked, top_n, query)
    } else {
        ranked[..ranked.len().min(top_n)].to_vec()
    };
    (primary, ranked)
}

/// Extracts localized 1-based message sequence numbers for a memory document:
/// - `Segment`: contiguous `start_sequence..=end_sequence` range (capped to 64 turns).
/// - Derived items (`Fact`, `Event`, `Task`, `Episode`, `Artifact`, `Impression`):
///   `source_quotes[*].sequence_num` (or `msg-<seq>` parsed from `source_id`).
/// - `Summary`: empty (session-wide summary spans an entire conversation rather than specific anchor turns).
fn localized_doc_sequences(doc: &MemoryDocument) -> Vec<i64> {
    let mut seqs = Vec::new();
    if doc.memory_type == MemoryType::Segment {
        let start = doc.metadata.get("start_sequence").and_then(Value::as_i64);
        let end = doc.metadata.get("end_sequence").and_then(Value::as_i64);
        if let (Some(s), Some(e)) = (start, end)
            && s > 0
            && e >= s
        {
            for seq in s..=e.min(s + 63) {
                seqs.push(seq);
            }
        }
        return seqs;
    }
    if doc.memory_type == MemoryType::Summary {
        return seqs;
    }
    if let Some(Value::Array(quotes)) = doc.metadata.get("source_quotes") {
        for q in quotes {
            if let Some(seq) = q.get("sequence_num").and_then(Value::as_i64)
                && seq > 0
            {
                seqs.push(seq);
            } else if let Some(sid) = q.get("source_id").and_then(Value::as_str)
                && let Some(num_str) = sid.strip_prefix("msg-")
                && let Ok(seq) = num_str.parse::<i64>()
                && seq > 0
            {
                seqs.push(seq);
            }
        }
    }
    seqs.sort_unstable();
    seqs.dedup();
    seqs
}

/// Tokenizes a query into informative lowercase content terms for marginal aspect-coverage scoring.
fn extract_query_aspect_terms(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "about", "after", "again", "also", "are", "been", "before", "between", "both", "can",
        "could", "did", "does", "doing", "during", "each", "for", "from", "had", "has", "have",
        "having", "her", "here", "hers", "him", "his", "how", "into", "its", "just", "kind",
        "like", "make", "many", "more", "most", "much", "not", "only", "other", "our", "out",
        "over", "same", "she", "should", "some", "such", "than", "that", "the", "their", "them",
        "then", "there", "these", "they", "this", "those", "through", "under", "very", "was",
        "were", "what", "when", "where", "which", "while", "who", "whom", "whose", "why", "will",
        "with", "would", "you", "your",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.chars().count() < 3 || STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

/// Submodular sufficiency-guided selection over a cross-encoder-reranked candidate pool.
///
/// Preserves the top-5 highest-relevance records unconditionally (protecting `Hit@1`, `Recall@3`,
/// `MRR`, thematic `Summary` hits, and lead-summary reinforcement) and selects slots `6..=top_n`
/// without penalizing `Summary` records or distinct-turn sibling facts from the same session:
/// 1. Folds redundant verbatim `Segment` chunks whose full turn span is already covered by a
///    higher-ranked `Segment`,
/// 2. Discounts 3rd+ duplicate-quote restatements of the exact same message turn (`valid_from`
///    absent and non-superseding) once every cited `(conversation_id, sequence_num)` is already
///    covered at least twice, and
/// 3. Rewards confident (`>= 0.30`) candidates that cover uncovered query-aspect terms.
fn select_sufficiency_top_n(
    ranked: &[MemoryDocument],
    top_n: usize,
    query: &str,
) -> Vec<MemoryDocument> {
    let has_segments = ranked.iter().any(|d| d.memory_type == MemoryType::Segment);
    let has_derived = ranked
        .iter()
        .any(|d| d.memory_type != MemoryType::Segment && d.memory_type != MemoryType::KeyMemory);
    let has_convs = ranked.iter().any(|d| !d.conversation_id.trim().is_empty());
    if !has_segments || !has_derived || !has_convs || ranked.len() <= top_n {
        return ranked[..ranked.len().min(top_n)].to_vec();
    }

    let fixed_prefix = 5.min(top_n).min(ranked.len());
    let aspect_terms = extract_query_aspect_terms(query);

    struct SufficiencyState<'a> {
        picked: Vec<bool>,
        selected: Vec<MemoryDocument>,
        seq_cover_counts: HashMap<(&'a str, i64), usize>,
        seg_covered_seqs: HashSet<(&'a str, i64)>,
        covered_aspects: Vec<bool>,
    }

    impl<'a> SufficiencyState<'a> {
        fn record_pick(
            &mut self,
            idx: usize,
            ranked: &'a [MemoryDocument],
            doc_seqs: &[Vec<i64>],
            doc_texts_lower: &[String],
            aspect_terms: &[String],
        ) {
            self.picked[idx] = true;
            let doc = &ranked[idx];
            let conv = doc.conversation_id.trim();
            if !conv.is_empty() {
                for &seq in &doc_seqs[idx] {
                    *self.seq_cover_counts.entry((conv, seq)).or_insert(0) += 1;
                    if doc.memory_type == MemoryType::Segment {
                        self.seg_covered_seqs.insert((conv, seq));
                    }
                }
            }
            let lower = &doc_texts_lower[idx];
            for (t_idx, term) in aspect_terms.iter().enumerate() {
                if !self.covered_aspects[t_idx] && lower.contains(term.as_str()) {
                    self.covered_aspects[t_idx] = true;
                }
            }
            self.selected.push(doc.clone());
        }
    }

    let mut state = SufficiencyState {
        picked: vec![false; ranked.len()],
        selected: Vec::with_capacity(top_n),
        seq_cover_counts: HashMap::new(),
        seg_covered_seqs: HashSet::new(),
        covered_aspects: vec![false; aspect_terms.len()],
    };

    let doc_texts_lower: Vec<String> = ranked
        .iter()
        .map(|d| d.content.to_ascii_lowercase())
        .collect();
    let doc_seqs: Vec<Vec<i64>> = ranked.iter().map(localized_doc_sequences).collect();

    for idx in 0..fixed_prefix {
        state.record_pick(idx, ranked, &doc_seqs, &doc_texts_lower, &aspect_terms);
    }

    while state.selected.len() < top_n {
        let mut best_idx = None;
        let mut best_utility = f64::NEG_INFINITY;

        for (idx, doc) in ranked.iter().enumerate() {
            if state.picked[idx] {
                continue;
            }
            let base = doc.effective_score;
            if base <= 0.0 {
                if best_idx.is_none() {
                    best_idx = Some(idx);
                    best_utility = 0.0;
                }
                continue;
            }

            let conv = doc.conversation_id.trim();
            let is_superseding = doc
                .metadata
                .get("supersedes_fact_ids")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());

            let seqs = &doc_seqs[idx];
            let redundancy_factor =
                if !conv.is_empty() && !is_superseding && doc.memory_type != MemoryType::Summary {
                    if doc.memory_type == MemoryType::Segment {
                        if !seqs.is_empty()
                            && seqs
                                .iter()
                                .all(|&s| state.seg_covered_seqs.contains(&(conv, s)))
                        {
                            0.45
                        } else {
                            1.0
                        }
                    } else if !seqs.is_empty()
                        && doc.valid_from.is_none()
                        && seqs.iter().all(|&s| {
                            state.seq_cover_counts.get(&(conv, s)).copied().unwrap_or(0) >= 2
                        })
                    {
                        0.55
                    } else {
                        1.0
                    }
                } else {
                    1.0
                };

            let mut uncovered_hits = 0usize;
            if base >= 0.30 && !aspect_terms.is_empty() {
                let lower = &doc_texts_lower[idx];
                for (t_idx, term) in aspect_terms.iter().enumerate() {
                    if !state.covered_aspects[t_idx] && lower.contains(term.as_str()) {
                        uncovered_hits += 1;
                    }
                }
            }
            let aspect_factor = 1.0 + 0.12 * (uncovered_hits.min(2) as f64);

            let utility = base * redundancy_factor * aspect_factor;
            if utility > best_utility {
                best_utility = utility;
                best_idx = Some(idx);
            }
        }

        let Some(chosen) = best_idx else {
            break;
        };
        state.record_pick(chosen, ranked, &doc_seqs, &doc_texts_lower, &aspect_terms);
    }

    state.selected
}

/// Pre-graph seed admission diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SeedAdmissionDiagnostics {
    pub limit: usize,
    pub candidates: usize,
    pub retained: usize,
    pub entity_candidates: usize,
    pub entity_retained: usize,
    pub entity_only_candidates: usize,
    pub entity_only_retained: usize,
}

/// Wall-clock phase timings (milliseconds) for a search invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SearchTimings {
    pub total_millis: f64,
    pub scope_millis: f64,
    pub keyword_millis: f64,
    pub vector_millis: f64,
    pub graph_millis: f64,
    pub hydration_millis: f64,
    pub rerank_millis: f64,
    pub ranking_millis: f64,
    pub entity_millis: f64,
}

/// Detailed search result including per-document score breakdowns, diagnostics, and candidate pool.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DebugSearchResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<SearchTimings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_admission: Option<SeedAdmissionDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<MemoryDocument>,
    pub result: SearchResult,
    pub variant: SearchVariant,
    pub components: HashMap<String, ScoreComponents>,
    pub base_scores: HashMap<String, f64>,
    pub rerank: RerankDiagnostics,
}

#[derive(Default)]
struct EntityRecallOutput {
    scores: HashMap<String, f64>,
    sources: HashMap<String, f64>,
    names: Vec<String>,
    matched: HashMap<String, Vec<String>>,
    diagnostics: EntityRecallDiagnostics,
}

struct EngineRuntimeConfig {
    relation_recall: RelationRecallConfig,
    rerank: RerankConfig,
    evidence: EvidenceConfig,
    entity_timeout: Duration,
    clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
}

/// Core memory retrieval and prompt/tool injection engine.
pub struct MemoryEngine {
    repo: Arc<dyn MemoryRepository>,
    vectors: Option<Arc<dyn VectorStore>>,
    embedder: Option<Arc<dyn Embedder>>,
    reranker: Option<Arc<dyn Reranker>>,
    entity_extractor: Option<Arc<dyn QueryEntityExtractor>>,
    generations: Option<Arc<MemoryGenerationService>>,
    sources: Option<Arc<dyn SourceContextReader>>,
    config: RwLock<EngineRuntimeConfig>,
}

impl MemoryEngine {
    pub fn new(
        repo: Arc<dyn MemoryRepository>,
        vectors: Option<Arc<dyn VectorStore>>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Self {
        Self {
            repo,
            vectors,
            embedder,
            reranker: None,
            entity_extractor: None,
            generations: None,
            sources: None,
            config: RwLock::new(EngineRuntimeConfig {
                relation_recall: RelationRecallConfig::default(),
                rerank: RerankConfig::default(),
                evidence: EvidenceConfig::default(),
                entity_timeout: Duration::from_millis(200),
                clock: None,
            }),
        }
    }

    pub fn with_reranker(mut self, reranker: Arc<dyn Reranker>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    pub fn with_entity_extractor(
        mut self,
        extractor: Arc<dyn QueryEntityExtractor>,
        timeout: Duration,
    ) -> Self {
        self.entity_extractor = Some(extractor);
        let bounded = if timeout.is_zero() || timeout > Duration::from_secs(5) {
            Duration::from_millis(200)
        } else {
            timeout
        };
        self.config.write().entity_timeout = bounded;
        self
    }

    pub fn with_generations(mut self, generations: Arc<MemoryGenerationService>) -> Self {
        self.generations = Some(generations);
        self
    }

    pub fn with_source_context_reader(mut self, reader: Arc<dyn SourceContextReader>) -> Self {
        self.sources = Some(reader);
        self
    }

    pub fn set_clock(&self, clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>) {
        self.config.write().clock = clock;
    }

    pub fn set_relation_recall_config(&self, cfg: RelationRecallConfig) {
        self.config.write().relation_recall = cfg.normalized();
    }

    pub fn relation_recall_config(&self) -> RelationRecallConfig {
        self.config.read().relation_recall.normalized()
    }

    pub fn set_rerank_config(&self, cfg: RerankConfig) {
        self.config.write().rerank = cfg.normalized();
    }

    pub fn rerank_config(&self) -> RerankConfig {
        self.config.read().rerank.normalized()
    }

    pub fn set_evidence_config(&self, cfg: EvidenceConfig) -> DomainResult<()> {
        if cfg.neighbor_turns > 2 {
            return Err(DomainError::Validation(
                "source neighbor radius must be between 0 and 2".into(),
            ));
        }
        self.config.write().evidence = cfg;
        Ok(())
    }

    pub fn evidence_config(&self) -> EvidenceConfig {
        self.config.read().evidence
    }

    pub fn now(&self) -> DateTime<Utc> {
        let clock = self.config.read().clock.clone();
        clock.map(|f| f()).unwrap_or_else(Utc::now)
    }

    fn candidate_recall_limit(&self, input: &SearchInput) -> usize {
        let top_n = input.top_n;
        let prefetch = top_n.min(50).saturating_mul(4);
        let config = self.rerank_config().normalized();
        // A segment match can come from either speaker. Take a wider window
        // from the existing lexical and vector requests so that matching
        // source turns can compete even after long replies are omitted.
        // Downstream graph, reranking and result limits remain independent.
        let segments = input.include_segments
            && !input.query.trim().is_empty()
            && (input.memory_types.is_empty() || input.memory_types.contains(&MemoryType::Segment));
        let window = if segments {
            top_n.saturating_mul(2)
        } else {
            top_n
        };
        prefetch.max(config.candidate_limit(window))
    }

    fn prewarm_rerank_query(&self, query: &str) {
        let Some(reranker) = &self.reranker else {
            return;
        };
        if query.trim().is_empty() {
            return;
        }
        let cfg = self.rerank_config();
        if !cfg.enabled() {
            return;
        }
        let mut models = vec![cfg.model.clone()];
        if cfg.cascade_enabled() {
            models.push(cfg.stage2_model.clone());
        }
        reranker.prepare_query(query, &models);
    }

    /// Standard full-variant hybrid search.
    pub async fn search(&self, input: SearchInput) -> DomainResult<SearchResult> {
        let debug = self.search_with_variant(input, SearchVariant::Full).await?;
        Ok(debug.result)
    }

    /// Full diagnostic search supporting ablation variants.
    pub async fn search_with_variant(
        &self,
        input: SearchInput,
        variant: SearchVariant,
    ) -> DomainResult<DebugSearchResult> {
        self.search_scoped(input, variant, SourceAccess::Granted)
            .await
    }

    pub(super) async fn search_scoped(
        &self,
        mut input: SearchInput,
        variant: SearchVariant,
        visibility: SourceAccess,
    ) -> DomainResult<DebugSearchResult> {
        if !visibility.granted()
            && (input.include_segments || input.memory_types.contains(&MemoryType::Segment))
        {
            return Err(DomainError::AccessDenied);
        }
        let started = Instant::now();
        let mut timings = SearchTimings::default();

        validate_relation_mode(&input.relation_mode)?;
        if input.workspace_id.trim().is_empty() && !input.user_id.trim().is_empty() {
            input.workspace_id = personal_workspace_id(&input.user_id);
        }
        input.top_n = if input.top_n == 0 {
            10
        } else {
            input.top_n.min(100)
        };

        let mut embedding_version = 1_i32;
        let mut embedding_model = String::new();
        if let Some(gens) = &self.generations
            && !input.user_id.trim().is_empty()
        {
            let generation = gens
                .resolve_generation(&input.user_id, &input.workspace_id, &input.generation_id)
                .await?;
            input.generation_id = generation.generation_id;
            if generation.embedding_version > 0 {
                embedding_version = generation.embedding_version;
            }
            embedding_model = generation.embedding_model;
        } else if input.generation_id.trim().is_empty() && !input.user_id.trim().is_empty() {
            input.generation_id =
                MemoryGenerationService::current_generation_id(&input.workspace_id);
        }

        timings.scope_millis = started.elapsed().as_secs_f64() * 1000.0;

        if input.as_of.is_some() || input.known_at.is_some() {
            let mut res = self
                .search_historical_facts(&input, variant, embedding_version, &embedding_model)
                .await?;
            timings.total_millis = started.elapsed().as_secs_f64() * 1000.0;
            res.timings = Some(timings);
            return Ok(res);
        }

        let query = input.query.trim().to_string();
        if query.is_empty() {
            let mut res = self.search_without_vectors(&input, variant).await?;
            timings.total_millis = started.elapsed().as_secs_f64() * 1000.0;
            res.timings = Some(timings);
            return Ok(res);
        }

        // Speculatively prewarm local Metal reranker query-prefix KV caches while
        // lexical, vector, entity, and alias lookups execute concurrently.
        self.prewarm_rerank_query(&query);

        let flags = variant.flags();
        let recall_limit = self.candidate_recall_limit(&input);
        let repo_types = repo_search_types(&input);
        let vec_types = if visibility.granted() {
            vector_allowed_types(&input)
        } else {
            repo_types.clone()
        };

        // Parallel cold-start recall across all 4 independent channels.
        let kw_fut = async {
            let t0 = Instant::now();
            let res = self
                .repo
                .search_keyword_matches(LexicalSearchInput {
                    user_id: input.user_id.clone(),
                    workspace_id: input.workspace_id.clone(),
                    partition_id: String::new(),
                    generation_id: input.generation_id.clone(),
                    query: query.clone(),
                    limit: recall_limit,
                    allowed_types: repo_types.clone(),
                    categories: input.categories.clone(),
                    topics: input.topics.clone(),
                })
                .await;
            (res, t0.elapsed().as_secs_f64() * 1000.0)
        };

        let vec_fut = async {
            let t0 = Instant::now();
            let res = self
                .recall_vectors(
                    &input,
                    &query,
                    recall_limit,
                    vec_types,
                    embedding_version,
                    &embedding_model,
                )
                .await;
            (res, t0.elapsed().as_secs_f64() * 1000.0)
        };

        let ent_fut = self.recall_entities_within_budget(&input, flags.use_entities);
        let alias_fut = self
            .repo
            .list_entity_aliases(&input.user_id, &input.generation_id);

        let ((kw_res, kw_ms), (vec_res, vec_ms), ent_res, alias_res) =
            tokio::join!(kw_fut, vec_fut, ent_fut, alias_fut);

        timings.keyword_millis = kw_ms;
        timings.vector_millis = vec_ms;

        let mut entities = ent_res?;
        timings.entity_millis = entities.diagnostics.latency_ms as f64;
        let keyword_results = kw_res?;
        let aliases = alias_res?;

        let (vector_results, query_embedding_tokens) = match vec_res {
            Ok(pair) => pair,
            Err(DomainError::AccessDenied) => return Err(DomainError::AccessDenied),
            Err(_) => (Vec::new(), 0),
        };

        let mut semantic_scores: HashMap<String, f64> = HashMap::new();
        let mut keyword_scores: HashMap<String, f64> = HashMap::new();
        let mut keyword_matches: HashMap<String, KeywordMatch> = HashMap::new();

        for item in keyword_results {
            let prev = keyword_scores.get(&item.node_id).copied().unwrap_or(0.0);
            if item.score > prev {
                keyword_scores.insert(item.node_id.clone(), item.score);
                keyword_matches.insert(item.node_id.clone(), item);
            }
        }
        for item in vector_results {
            let prev = semantic_scores.get(&item.node_id).copied().unwrap_or(0.0);
            if item.score > prev {
                semantic_scores.insert(item.node_id, item.score);
            }
        }

        let phase = Instant::now();
        let mut seed_scores: HashMap<String, f64> =
            HashMap::with_capacity(semantic_scores.len() + keyword_scores.len());
        for (node_id, &score) in &semantic_scores {
            let kw = keyword_scores.get(node_id).copied().unwrap_or(0.0);
            seed_scores.insert(node_id.clone(), combine_direct_signal(score, kw));
        }
        for (node_id, &score) in &keyword_scores {
            if seed_scores.contains_key(node_id) {
                continue;
            }
            let sem = semantic_scores.get(node_id).copied().unwrap_or(0.0);
            seed_scores.insert(node_id.clone(), combine_direct_signal(sem, score));
        }
        for (id, &score) in &entities.scores {
            let entry = seed_scores.entry(id.clone()).or_insert(0.0);
            *entry = entry.max(score);
        }

        let previous_seeds = seed_scores.clone();
        apply_entity_seeds(&input, &mut seed_scores, &entities.names, &aliases);
        for (id, &score) in &seed_scores {
            let prev = previous_seeds.get(id).copied().unwrap_or(0.0);
            if score > prev {
                let entry = entities.scores.entry(id.clone()).or_insert(0.0);
                *entry = entry.max(score);
            }
        }

        if seed_scores.is_empty() {
            let mut res = self.search_without_vectors(&input, variant).await?;
            res.result.entity_recall = Some(entities.diagnostics);
            timings.total_millis = started.elapsed().as_secs_f64() * 1000.0;
            res.timings = Some(timings);
            return Ok(res);
        }

        let rrf_scores =
            fuse_channel_ranks_rrf(&[&semantic_scores, &keyword_scores, &entities.scores], 60.0);
        let mut base_node_ids: Vec<String> = seed_scores.keys().cloned().collect();
        base_node_ids.sort_by(|a, b| {
            let ra = rrf_scores.get(a).copied().unwrap_or(0.0);
            let rb = rrf_scores.get(b).copied().unwrap_or(0.0);
            let sa = seed_scores.get(a).copied().unwrap_or(0.0);
            let sb = seed_scores.get(b).copied().unwrap_or(0.0);
            rb.total_cmp(&ra)
                .then_with(|| sb.total_cmp(&sa))
                .then_with(|| a.cmp(b))
        });

        let seed_budget = RelationQuery {
            max_nodes: self.relation_recall_config().max_nodes,
            ..Default::default()
        }
        .normalized()
        .max_nodes;

        base_node_ids = balance_seed_channels(
            &base_node_ids,
            seed_budget,
            &[&semantic_scores, &keyword_scores, &entities.sources],
        );

        let mut admission = SeedAdmissionDiagnostics {
            limit: seed_budget,
            candidates: base_node_ids.len(),
            ..Default::default()
        };
        for id in &base_node_ids {
            if entities.scores.get(id).copied().unwrap_or(0.0) > 0.0 {
                admission.entity_candidates += 1;
                if semantic_scores.get(id).copied().unwrap_or(0.0) <= 0.0
                    && keyword_scores.get(id).copied().unwrap_or(0.0) <= 0.0
                {
                    admission.entity_only_candidates += 1;
                }
            }
        }
        if base_node_ids.len() > seed_budget {
            for id in &base_node_ids[seed_budget..] {
                seed_scores.remove(id);
            }
            base_node_ids.truncate(seed_budget);
        }
        admission.retained = base_node_ids.len();
        for id in &base_node_ids {
            if entities.scores.get(id).copied().unwrap_or(0.0) > 0.0 {
                admission.entity_retained += 1;
                if semantic_scores.get(id).copied().unwrap_or(0.0) <= 0.0
                    && keyword_scores.get(id).copied().unwrap_or(0.0) <= 0.0
                {
                    admission.entity_only_retained += 1;
                }
            }
        }

        let mut score_map;
        let mut related_map = HashMap::new();
        let mut paths = HashMap::new();
        let mut graph_degraded = false;
        let mut summary_edges = None;

        if flags.use_relations {
            let mut rel_cfg = self.relation_recall_config();
            if !input.relation_mode.is_empty() {
                rel_cfg.mode = input.relation_mode.clone();
            }
            let rel_query = RelationQuery {
                workspace_id: input.workspace_id.clone(),
                user_id: input.user_id.clone(),
                generation_id: input.generation_id.clone(),
                node_ids: base_node_ids.clone(),
                max_hops: rel_cfg.max_hops,
                max_edges_per_node: rel_cfg.max_edges_per_node,
                max_edges: rel_cfg.max_edges,
                max_nodes: rel_cfg.max_nodes,
                timeout_ms: rel_cfg.timeout_ms,
                min_weight: 0.05,
                mode: rel_cfg.mode.clone(),
            }
            .normalized();

            let relations =
                recall_with_budget(rel_query.timeout(), self.repo.recall_relations(rel_query))
                    .await?;
            graph_degraded = relations.is_none();
            let expanded = expand_relation_paths(
                &seed_scores,
                relations.as_deref().unwrap_or_default(),
                &rel_cfg,
            );
            score_map = expanded.scores;
            related_map = expanded.related;
            paths = expanded.paths;
            if matches!(rel_cfg.mode.as_str(), "neighborhood" | "evidence") {
                summary_edges = relations;
            }
        } else {
            score_map = seed_scores.clone();
        }

        timings.graph_millis = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();

        let candidate_node_ids: Vec<String> = score_map.keys().cloned().collect();
        let projection = summary_edges
            .is_some()
            .then(|| summary::projection(&input.workspace_id));
        let batch = self
            .repo
            .load_documents(
                &input.user_id,
                &input.generation_id,
                &candidate_node_ids,
                projection,
            )
            .await?;
        let mut docs = batch.documents;
        docs.retain(|doc| in_workspace_scope(doc, &input.user_id, &input.workspace_id));

        let mut conversation_boosts = HashMap::new();
        if input.include_conversation {
            let (expanded_scores, boosts, expanded_docs) = self
                .expand_conversation_candidates(&input, &score_map, docs)
                .await?;
            score_map = expanded_scores;
            conversation_boosts = boosts;
            docs = expanded_docs;
        }

        let (canonical_scores, supersession_boosts, supersession_lineage) = self
            .canonicalize_superseded_scores(&input, &score_map, &docs)
            .await?;
        score_map = canonical_scores;

        // Carry entity-index relevance from superseded aliases onto the store-verified current head.
        for (head_node_id, lineage) in &supersession_lineage {
            for old_node_id in &lineage.superseded_alias_node_ids {
                let old_score = entities.scores.get(old_node_id).copied().unwrap_or(0.0);
                let head_score = entities.scores.get(head_node_id).copied().unwrap_or(0.0);
                if old_score > head_score {
                    entities.scores.insert(head_node_id.clone(), old_score);
                    if let Some(m) = entities.matched.get(old_node_id).cloned() {
                        entities.matched.insert(head_node_id.clone(), m);
                    }
                }
            }
        }

        // Reuse already-hydrated documents and fetch only newly introduced current head nodes.
        let mut hydrated = Vec::with_capacity(score_map.len());
        let mut hydrated_set: HashSet<String> = HashSet::with_capacity(docs.len());
        for doc in docs {
            if score_map.contains_key(&doc.node_id) && hydrated_set.insert(doc.node_id.clone()) {
                hydrated.push(doc);
            }
        }
        let missing_ids: Vec<String> = score_map
            .keys()
            .filter(|id| !hydrated_set.contains(id.as_str()))
            .cloned()
            .collect();
        if !missing_ids.is_empty() {
            let fetched = self
                .repo
                .list_documents_by_node_ids(&input.user_id, &input.generation_id, &missing_ids)
                .await?;
            for doc in fetched {
                if score_map.contains_key(&doc.node_id) && hydrated_set.insert(doc.node_id.clone())
                {
                    hydrated.push(doc);
                }
            }
        }

        let now = self.now();
        let mut candidates = Vec::with_capacity(hydrated.len());
        for doc in hydrated {
            if !matches_temporal_search_input(&doc, &input)
                || !matches_search_document(&doc, &input)
            {
                continue;
            }
            let sem_map_val = score_map.get(&doc.node_id).copied().unwrap_or(0.0);
            if sem_map_val == 0.0 {
                continue;
            }
            // Hybrid scoring takes the maximum of independent signals. A
            // winning path contributes its full score, even for a direct hit.
            let rel_exp = paths.get(&doc.node_id).map_or(0.0, |p| p.contribution);
            let sup_boost = supersession_boosts
                .get(&doc.node_id)
                .copied()
                .unwrap_or(0.0);
            let conv_boost = conversation_boosts
                .get(&doc.node_id)
                .copied()
                .unwrap_or(0.0);
            let base_sem = semantic_scores.get(&doc.node_id).copied().unwrap_or(0.0);
            let kw_score = keyword_scores.get(&doc.node_id).copied().unwrap_or(0.0);
            let ent_score = entities.scores.get(&doc.node_id).copied().unwrap_or(0.0);

            let comp = score_document_at(
                &doc, base_sem, kw_score, ent_score, rel_exp, sup_boost, conv_boost, 0.0, false,
                now, variant,
            );
            candidates.push(SearchCandidate {
                document: doc,
                preliminary_score: comp.effective_score,
                base_semantic_score: base_sem,
                keyword_score: kw_score,
                entity_score: ent_score,
                relation_expansion: rel_exp,
                supersession_boost: sup_boost,
                conversation_boost: conv_boost,
            });
        }

        timings.hydration_millis = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();

        let support = turn_support(&input.query, &candidates, variant);
        let rerank_cfg = self.rerank_config();
        let (rerank_scores, rerank_ranks, rerank_diag) =
            rerank_candidates(self.reranker.as_deref(), &rerank_cfg, &input, &candidates).await;

        timings.rerank_millis = phase.elapsed().as_secs_f64() * 1000.0;
        let phase = Instant::now();

        let mut memories = Vec::with_capacity(candidates.len());
        let mut components_by_id: HashMap<String, ScoreComponents> = HashMap::new();

        for candidate in candidates {
            let mut doc = candidate.document;
            if !rerank_eligible(&doc.node_id, &rerank_ranks, &rerank_diag) {
                continue;
            }
            let path = paths.get(&doc.node_id);
            apply_graph_evidence(&mut doc, path, graph_degraded);
            if let Some(related) = related_map.remove(&doc.node_id) {
                doc.related = related;
            }
            if input.relation_mode == "conflicts" {
                doc.metadata
                    .insert("conflict_query".into(), Value::Bool(true));
            }

            let rerank_score = rerank_scores.get(&doc.node_id).copied().unwrap_or(0.0);
            let rerank_applied = rerank_ranks.contains_key(&doc.node_id);
            let mut comp = score_document_at(
                &doc,
                candidate.base_semantic_score,
                candidate.keyword_score,
                candidate.entity_score,
                candidate.relation_expansion,
                candidate.supersession_boost,
                candidate.conversation_boost,
                rerank_score,
                rerank_applied,
                now,
                variant,
            );
            apply_turn_support(&mut comp, support.get(&doc.node_id));

            if let Some(names) = entities.matched.get(&doc.node_id)
                && !names.is_empty()
            {
                doc.metadata.insert("matched_entities".into(), json!(names));
            } else if let Some(path) = paths.get(&doc.node_id)
                && let Some(names) = entities.matched.get(&path.seed_node_id)
                && !names.is_empty()
            {
                doc.metadata.insert("matched_entities".into(), json!(names));
            }
            if let Some(km) = keyword_matches.get(&doc.node_id) {
                doc.metadata
                    .insert("matched_terms".into(), json!(km.matched_terms));
            }
            if let Some(lineage) = supersession_lineage.get(&doc.node_id) {
                apply_lineage_metadata(&mut doc, lineage);
                doc.metadata
                    .insert("supersession_canonicalized".into(), Value::Bool(true));
            } else if candidate.supersession_boost > 0.0 {
                doc.metadata
                    .insert("supersession_canonicalized".into(), Value::Bool(true));
            }
            if candidate.conversation_boost > 0.0 {
                doc.metadata
                    .insert("conversation_expanded".into(), Value::Bool(true));
            }
            if let Some(&rank) = rerank_ranks.get(&doc.node_id) {
                doc.metadata
                    .insert("rerank_applied".into(), Value::Bool(true));
                doc.metadata.insert("rerank_rank".into(), json!(rank));
                doc.metadata
                    .insert("rerank_score".into(), json!(rerank_score));
            }
            doc.metadata
                .insert("entity_score".into(), json!(comp.entity_score));
            doc.score = comp.semantic_score;
            doc.effective_score = comp.effective_score;

            if doc.effective_score >= input.min_score {
                components_by_id.insert(doc.id.clone(), comp);
                memories.push(doc);
            }
        }

        memories.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.node_id.cmp(&b.node_id))
        });

        if let Some(edges) = summary_edges {
            summary::reinforce(
                &mut memories,
                &mut components_by_id,
                &keyword_matches,
                &edges,
                &batch.links,
                &input,
                now,
            );
        }
        let (memories, pool) = split_ranked_pool(
            memories,
            input.top_n,
            &query,
            rerank_diag.status == "applied",
        );

        timings.ranking_millis = phase.elapsed().as_secs_f64() * 1000.0;
        timings.total_millis = started.elapsed().as_secs_f64() * 1000.0;

        let est_tokens = if query_embedding_tokens > 0 {
            query_embedding_tokens
        } else {
            (query.split_whitespace().count() * 3).max(query.len() / 4) as i32
        };

        let rerank_val = serde_json::to_value(&rerank_diag).ok();
        let total = memories.len();
        Ok(DebugSearchResult {
            timings: Some(timings),
            seed_admission: Some(admission),
            candidates: pool,
            result: SearchResult {
                memories,
                total,
                query_embedding_tokens: est_tokens,
                trace: None,
                rerank: rerank_val,
                recall_trace: None,
                entity_recall: Some(entities.diagnostics),
            },
            variant,
            components: components_by_id,
            base_scores: seed_scores,
            rerank: rerank_diag,
        })
    }

    async fn recall_vectors(
        &self,
        input: &SearchInput,
        query: &str,
        top_k: usize,
        allowed_types: Vec<MemoryType>,
        embedding_version: i32,
        embedding_model: &str,
    ) -> DomainResult<(Vec<VectorSearchResult>, i32)> {
        let (Some(vectors), Some(embedder)) = (&self.vectors, &self.embedder) else {
            return Ok((Vec::new(), 0));
        };
        let emb = crate::BrokerScope::search(input, embedding_version)
            .run(embedder.embed(EmbeddingInput {
                user_id: input.user_id.clone(),
                text: query.to_string(),
                model: embedding_model.to_string(),
                input_type: "query".into(),
                dimensions: 0,
            }))
            .await?;
        if emb.vector.is_empty() {
            return Ok((Vec::new(), emb.tokens));
        }
        let hits = vectors
            .search_similar(VectorSearchInput {
                user_id: input.user_id.clone(),
                workspace_id: input.workspace_id.clone(),
                partition_id: String::new(),
                generation_id: input.generation_id.clone(),
                embedding_version,
                embedding_model: emb.model,
                allowed_types,
                categories: input.categories.clone(),
                topics: input.topics.clone(),
                query_vector: emb.vector,
                top_k,
            })
            .await?;
        Ok((hits, emb.tokens))
    }

    async fn recall_entities_within_budget(
        &self,
        input: &SearchInput,
        include_entities: bool,
    ) -> DomainResult<EntityRecallOutput> {
        let mut out = EntityRecallOutput {
            diagnostics: EntityRecallDiagnostics {
                status: "unavailable".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        if !include_entities {
            out.diagnostics.status = "ablation".into();
            return Ok(out);
        }
        let Some(extractor) = &self.entity_extractor else {
            return Ok(out);
        };
        let timeout = self.config.read().entity_timeout;
        let started = Instant::now();

        let fut = async {
            let query_entities = match extractor
                .extract_query_entities(&input.user_id, &input.workspace_id, &input.query)
                .await
            {
                Ok(qe) => qe,
                Err(DomainError::AccessDenied) => return Err(DomainError::AccessDenied),
                Err(DomainError::Validation(_)) => {
                    out.diagnostics.status = "budget_exceeded".into();
                    return Ok(());
                }
                Err(_) => {
                    out.diagnostics.status = "unavailable".into();
                    return Ok(());
                }
            };

            out.diagnostics.query_entities = query_entities.names.len() as i32;
            out.diagnostics.cache_hit = query_entities.cache_hit;
            out.names = query_entities.names;
            if out.names.is_empty() {
                out.diagnostics.status = "no_entities".into();
                return Ok(());
            }

            let matches = self
                .repo
                .match_entity_names(
                    &input.user_id,
                    &input.generation_id,
                    &input.entity_scope,
                    &out.names,
                )
                .await?;

            // Count occurrences per matched name to attenuate high-frequency entity names.
            let mut occurrences: HashMap<String, usize> = HashMap::new();
            for m in &matches {
                *occurrences
                    .entry(m.matched_name.to_lowercase())
                    .or_insert(0) += 1;
            }
            for m in matches {
                let occ = occurrences
                    .get(&m.matched_name.to_lowercase())
                    .copied()
                    .unwrap_or(1);
                let score = 0.65 / (1.0 + ((occ.saturating_sub(1)) as f64).ln_1p()).sqrt();
                let entry = out.scores.entry(m.node_id.clone()).or_insert(0.0);
                *entry = entry.max(score);
                out.matched
                    .entry(m.node_id)
                    .or_default()
                    .push(m.matched_name);
            }

            let mut ids: Vec<String> = out.scores.keys().cloned().collect();
            ids.sort();
            if !ids.is_empty() {
                let edges = self
                    .repo
                    .recall_relations(RelationQuery {
                        workspace_id: input.workspace_id.clone(),
                        user_id: input.user_id.clone(),
                        generation_id: input.generation_id.clone(),
                        node_ids: ids,
                        max_hops: 1,
                        max_edges_per_node: 16,
                        max_edges: 256,
                        max_nodes: 256,
                        timeout_ms: timeout.as_millis() as u64,
                        min_weight: 0.05,
                        mode: "entity_mentions".into(),
                    })
                    .await?;

                let roots = out.scores.clone();
                let mut degrees: HashMap<String, usize> = HashMap::new();
                for edge in &edges {
                    if roots.get(&edge.src_node_id).copied().unwrap_or(0.0) > 0.0 {
                        *degrees.entry(edge.src_node_id.clone()).or_insert(0) += 1;
                    }
                    if roots.get(&edge.dst_node_id).copied().unwrap_or(0.0) > 0.0 {
                        *degrees.entry(edge.dst_node_id.clone()).or_insert(0) += 1;
                    }
                }
                for edge in &edges {
                    if edge.relation_type != MEMORY_RELATION_MENTIONS_ENTITY {
                        continue;
                    }
                    for id in [&edge.src_node_id, &edge.dst_node_id] {
                        let root_score = roots.get(id).copied().unwrap_or(0.0);
                        if root_score <= 0.0 {
                            continue;
                        }
                        let Some(dst) = edge.destination(id, "entity_mentions") else {
                            continue;
                        };
                        let deg = degrees.get(id).copied().unwrap_or(1) as f64;
                        let relevance = root_score * edge.weight.min(1.0) * edge.confidence()
                            / (deg / 4.0).max(1.0).sqrt();
                        let cur = out.scores.get(dst).copied().unwrap_or(0.0);
                        if relevance > cur {
                            out.scores.insert(dst.to_string(), relevance);
                            if let Some(m) = out.matched.get(id).cloned() {
                                out.matched.insert(dst.to_string(), m);
                            }
                        }
                        if !roots.contains_key(dst) {
                            let src_entry = out.sources.entry(dst.to_string()).or_insert(0.0);
                            *src_entry = src_entry.max(relevance);
                        }
                    }
                }
            }

            out.diagnostics.status = "complete".into();
            out.diagnostics.matched_nodes = out.scores.len() as i32;
            Ok(())
        };

        match recall_with_budget(timeout, fut).await? {
            Some(()) => {
                out.diagnostics.latency_ms = started.elapsed().as_millis() as i64;
                Ok(out)
            }
            None => Ok(EntityRecallOutput {
                diagnostics: EntityRecallDiagnostics {
                    status: "timed_out".into(),
                    latency_ms: started.elapsed().as_millis() as i64,
                    ..Default::default()
                },
                ..Default::default()
            }),
        }
    }

    async fn search_without_vectors(
        &self,
        input: &SearchInput,
        variant: SearchVariant,
    ) -> DomainResult<DebugSearchResult> {
        let mut repo_input = input.clone();
        repo_input.memory_types = repo_search_types(input);
        repo_input.min_score = 0.0;
        repo_input.top_n = if repo_input.top_n > 0 {
            self.candidate_recall_limit(&repo_input)
        } else {
            200
        };

        let mut result = self.repo.search(repo_input).await?;
        result
            .memories
            .retain(|doc| in_workspace_scope(doc, &input.user_id, &input.workspace_id));
        let mut base_scores: HashMap<String, f64> = HashMap::with_capacity(result.memories.len());
        for doc in &result.memories {
            base_scores.insert(doc.node_id.clone(), doc.score);
        }

        let mut score_map = base_scores.clone();
        let mut docs = result.memories;
        let mut conversation_boosts = HashMap::new();
        if input.include_conversation {
            let (expanded_scores, boosts, expanded_docs) = self
                .expand_conversation_candidates(input, &base_scores, docs)
                .await?;
            score_map = expanded_scores;
            conversation_boosts = boosts;
            docs = expanded_docs;
        }

        let (canonical_scores, supersession_boosts, supersession_lineage) = self
            .canonicalize_superseded_scores(input, &score_map, &docs)
            .await?;
        score_map = canonical_scores;

        let node_ids: Vec<String> = score_map.keys().cloned().collect();
        let hydrated = self
            .repo
            .list_documents_by_node_ids(&input.user_id, &input.generation_id, &node_ids)
            .await?;

        let now = self.now();
        let mut candidates = Vec::with_capacity(hydrated.len());
        let mut component_base_scores = HashMap::with_capacity(hydrated.len());
        for doc in hydrated {
            if doc.id.is_empty()
                || !matches_temporal_search_input(&doc, input)
                || !matches_search_document(&doc, input)
            {
                continue;
            }
            let base = base_scores.get(&doc.node_id).copied().unwrap_or(0.0);
            let sup = supersession_boosts
                .get(&doc.node_id)
                .copied()
                .unwrap_or(0.0);
            let conv = conversation_boosts
                .get(&doc.node_id)
                .copied()
                .unwrap_or(0.0);
            let comp = score_document_at(
                &doc, base, 0.0, 0.0, 0.0, sup, conv, 0.0, false, now, variant,
            );
            component_base_scores.insert(doc.node_id.clone(), comp.base_semantic_score);
            candidates.push(SearchCandidate {
                document: doc,
                preliminary_score: comp.effective_score,
                base_semantic_score: base,
                keyword_score: 0.0,
                entity_score: 0.0,
                relation_expansion: 0.0,
                supersession_boost: sup,
                conversation_boost: conv,
            });
        }

        let support = turn_support(&input.query, &candidates, variant);
        let rerank_cfg = self.rerank_config();
        let (rerank_scores, rerank_ranks, rerank_diag) =
            rerank_candidates(self.reranker.as_deref(), &rerank_cfg, input, &candidates).await;

        let mut filtered = Vec::with_capacity(candidates.len());
        let mut components_by_id = HashMap::new();
        for candidate in candidates {
            let mut doc = candidate.document;
            apply_graph_evidence(&mut doc, None, false);
            if !rerank_eligible(&doc.node_id, &rerank_ranks, &rerank_diag) {
                continue;
            }
            let rerank_score = rerank_scores.get(&doc.node_id).copied().unwrap_or(0.0);
            let rerank_applied = rerank_ranks.contains_key(&doc.node_id);
            let mut comp = score_document_at(
                &doc,
                candidate.base_semantic_score,
                0.0,
                0.0,
                0.0,
                candidate.supersession_boost,
                candidate.conversation_boost,
                rerank_score,
                rerank_applied,
                now,
                variant,
            );
            apply_turn_support(&mut comp, support.get(&doc.node_id));
            if let Some(lineage) = supersession_lineage.get(&doc.node_id) {
                apply_lineage_metadata(&mut doc, lineage);
            }
            if candidate.supersession_boost > 0.0 {
                doc.metadata
                    .insert("supersession_canonicalized".into(), Value::Bool(true));
            }
            if candidate.conversation_boost > 0.0 {
                doc.metadata
                    .insert("conversation_expanded".into(), Value::Bool(true));
            }
            if let Some(&rank) = rerank_ranks.get(&doc.node_id) {
                doc.metadata
                    .insert("rerank_applied".into(), Value::Bool(true));
                doc.metadata.insert("rerank_rank".into(), json!(rank));
                doc.metadata
                    .insert("rerank_score".into(), json!(rerank_score));
            }
            doc.score = comp.semantic_score;
            doc.effective_score = comp.effective_score;
            components_by_id.insert(doc.id.clone(), comp);
            if doc.effective_score >= input.min_score {
                filtered.push(doc);
            }
        }

        filtered.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.node_id.cmp(&b.node_id))
        });

        let (filtered, pool) = split_ranked_pool(
            filtered,
            input.top_n,
            &input.query,
            rerank_diag.status == "applied",
        );
        let total = filtered.len();
        let rerank_val = serde_json::to_value(&rerank_diag).ok();
        Ok(DebugSearchResult {
            timings: None,
            seed_admission: None,
            candidates: pool,
            result: SearchResult {
                memories: filtered,
                total,
                query_embedding_tokens: result.query_embedding_tokens,
                trace: None,
                rerank: rerank_val,
                recall_trace: None,
                entity_recall: None,
            },
            variant,
            components: components_by_id,
            base_scores: component_base_scores,
            rerank: rerank_diag,
        })
    }

    async fn search_historical_facts(
        &self,
        input: &SearchInput,
        variant: SearchVariant,
        embedding_version: i32,
        embedding_model: &str,
    ) -> DomainResult<DebugSearchResult> {
        let docs = self.repo.search_facts_at(input.clone()).await?;
        let now = input.as_of.unwrap_or_else(|| self.now());

        let mut vec_scores: HashMap<String, f64> = HashMap::new();
        if input.known_at.is_none()
            && !input.query.trim().is_empty()
            && let Ok((hits, _)) = self
                .recall_vectors(
                    input,
                    input.query.trim(),
                    100,
                    vec![MemoryType::Fact],
                    embedding_version,
                    embedding_model,
                )
                .await
        {
            for hit in hits {
                vec_scores.insert(hit.node_id, hit.score);
            }
        }

        let mut candidates = Vec::new();
        for d in docs {
            if !matches_search_document(&d, input) || !matches_temporal_search_input(&d, input) {
                continue;
            }
            let scored_doc = strip_current_staleness(&d);
            let base = vec_scores.get(&d.node_id).copied().unwrap_or(0.0);
            let kw = if d.score > 0.0 { d.score } else { 0.5 };
            let comp = score_document_at(
                &scored_doc,
                base,
                kw,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                false,
                now,
                variant,
            );
            candidates.push(SearchCandidate {
                document: d,
                preliminary_score: comp.effective_score,
                base_semantic_score: base,
                keyword_score: kw,
                entity_score: 0.0,
                relation_expansion: 0.0,
                supersession_boost: 0.0,
                conversation_boost: 0.0,
            });
        }

        let rerank_cfg = self.rerank_config();
        let (rerank_scores, rerank_ranks, rerank_diag) =
            rerank_candidates(self.reranker.as_deref(), &rerank_cfg, input, &candidates).await;

        let mut out = Vec::new();
        let mut components = HashMap::new();
        for candidate in candidates {
            let mut d = candidate.document;
            apply_graph_evidence(&mut d, None, false);
            if !rerank_eligible(&d.node_id, &rerank_ranks, &rerank_diag) {
                continue;
            }
            let scored_doc = strip_current_staleness(&d);
            let rerank_score = rerank_scores.get(&d.node_id).copied().unwrap_or(0.0);
            let rerank_applied = rerank_ranks.contains_key(&d.node_id);
            let comp = score_document_at(
                &scored_doc,
                candidate.base_semantic_score,
                candidate.keyword_score,
                0.0,
                0.0,
                0.0,
                0.0,
                rerank_score,
                rerank_applied,
                now,
                variant,
            );
            d.score = comp.semantic_score;
            d.effective_score = comp.effective_score;
            d.metadata
                .insert("historical_snapshot".into(), Value::Bool(true));
            if let Some(as_of) = input.as_of {
                d.metadata
                    .insert("as_of".into(), Value::String(as_of.to_rfc3339()));
            }
            if let Some(known_at) = input.known_at {
                d.metadata
                    .insert("known_at".into(), Value::String(known_at.to_rfc3339()));
            }
            if d.effective_score >= input.min_score {
                components.insert(d.id.clone(), comp);
                out.push(d);
            }
        }

        out.sort_by(|a, b| {
            b.effective_score
                .total_cmp(&a.effective_score)
                .then_with(|| a.id.cmp(&b.id))
        });
        out.truncate(input.top_n);

        let total = out.len();
        let rerank_val = serde_json::to_value(&rerank_diag).ok();
        Ok(DebugSearchResult {
            timings: None,
            seed_admission: None,
            candidates: out.clone(),
            result: SearchResult {
                memories: out,
                total,
                query_embedding_tokens: 0,
                trace: None,
                rerank: rerank_val,
                recall_trace: None,
                entity_recall: None,
            },
            variant,
            components,
            base_scores: vec_scores,
            rerank: rerank_diag,
        })
    }

    async fn expand_conversation_candidates(
        &self,
        input: &SearchInput,
        score_map: &HashMap<String, f64>,
        mut docs: Vec<MemoryDocument>,
    ) -> DomainResult<(
        HashMap<String, f64>,
        HashMap<String, f64>,
        Vec<MemoryDocument>,
    )> {
        let mut conv_seeds: HashMap<String, f64> = HashMap::new();
        let mut seq_anchors: HashMap<(String, i64), f64> = HashMap::new();
        let mut seen_nodes: HashSet<String> = HashSet::with_capacity(docs.len());
        for doc in &docs {
            seen_nodes.insert(doc.node_id.clone());
            if doc.conversation_id.trim().is_empty() {
                continue;
            }
            let s = score_map.get(&doc.node_id).copied().unwrap_or(0.0);
            if s > 0.0 {
                let entry = conv_seeds.entry(doc.conversation_id.clone()).or_insert(0.0);
                *entry = entry.max(s);
                for seq in localized_doc_sequences(doc) {
                    let a_entry = seq_anchors
                        .entry((doc.conversation_id.clone(), seq))
                        .or_insert(0.0);
                    *a_entry = a_entry.max(s);
                }
            }
        }
        if conv_seeds.is_empty() {
            return Ok((score_map.clone(), HashMap::new(), docs));
        }

        let mut active_convs: Vec<(String, f64)> = conv_seeds.into_iter().collect();
        active_convs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut expanded_scores = score_map.clone();
        let mut boosts = HashMap::new();
        let mut extra_docs = Vec::new();

        for (conv_id, seed_score) in active_convs {
            let companions = self
                .repo
                .list_documents_by_conversation(
                    &input.user_id,
                    &input.generation_id,
                    &conv_id,
                    input.include_segments,
                )
                .await?;
            for companion in companions {
                if companion.node_id.is_empty()
                    || companion.conversation_id != conv_id
                    || !in_workspace_scope(&companion, &input.user_id, &input.workspace_id)
                    || expanded_scores.contains_key(&companion.node_id)
                {
                    continue;
                }
                let comp_seqs = localized_doc_sequences(&companion);
                let grounded_anchor = comp_seqs
                    .iter()
                    .filter_map(|&seq| seq_anchors.get(&(conv_id.clone(), seq)).copied())
                    .fold(0.0_f64, f64::max);

                let base_factor = conversation_companion_factor(&companion.memory_type);
                let boost = if grounded_anchor > 0.0 {
                    // Passage <-> derived co-activation: directly grounded verbatim segments
                    // and co-located derived records receive preferential coupling without penalizing siblings.
                    let co_factor = if companion.memory_type == MemoryType::Segment {
                        0.66
                    } else {
                        0.64
                    };
                    (grounded_anchor * co_factor).max(seed_score * base_factor)
                } else {
                    seed_score * base_factor
                };
                if boost <= 0.0 {
                    continue;
                }
                expanded_scores.insert(companion.node_id.clone(), boost);
                boosts.insert(companion.node_id.clone(), boost);
                if seen_nodes.insert(companion.node_id.clone()) {
                    extra_docs.push(companion);
                }
            }
        }

        docs.extend(extra_docs);
        Ok((expanded_scores, boosts, docs))
    }

    async fn canonicalize_superseded_scores(
        &self,
        input: &SearchInput,
        score_map: &HashMap<String, f64>,
        docs: &[MemoryDocument],
    ) -> DomainResult<(
        HashMap<String, f64>,
        HashMap<String, f64>,
        HashMap<String, FactLineage>,
    )> {
        if score_map.is_empty() {
            return Ok((score_map.clone(), HashMap::new(), HashMap::new()));
        }

        let mut canonical = score_map.clone();
        let mut inherited: HashMap<String, f64> = HashMap::new();
        let mut lineage_meta: HashMap<String, FactLineage> = HashMap::new();
        let mut lineage_cache: HashMap<String, FactLineage> = HashMap::new();

        for doc in docs {
            if doc.memory_type != MemoryType::Fact || doc.node_id.is_empty() {
                continue;
            }
            let Some(&score) = score_map.get(&doc.node_id) else {
                continue;
            };
            let fact_key = metadata_string(&doc.metadata, "fact_key");
            let cache_key = if !fact_key.is_empty() {
                format!("key:{fact_key}")
            } else {
                format!("id:{}", doc.id)
            };

            let lineage = if let Some(cached) = lineage_cache.get(&cache_key) {
                cached.clone()
            } else {
                let fetched = if !fact_key.is_empty() {
                    self.repo
                        .list_fact_lineage_by_key(&input.user_id, &doc.generation_id, &fact_key)
                        .await
                        .ok()
                } else {
                    self.repo
                        .list_fact_lineage(&input.user_id, &doc.generation_id, &doc.id)
                        .await
                        .ok()
                };
                match fetched {
                    Some(l) if l.revision_depth >= 2 && !l.current_head_id.is_empty() => {
                        lineage_cache.insert(cache_key, l.clone());
                        l
                    }
                    _ => continue,
                }
            };

            if lineage.current_head_id == doc.id {
                continue;
            }

            // Look up current head document to discover its `node_id`.
            let head_doc = match self
                .repo
                .get_document_in_generation(
                    &input.user_id,
                    &doc.generation_id,
                    &lineage.current_head_id,
                    MemoryType::Fact,
                )
                .await
            {
                Ok(h) if !h.node_id.is_empty() && h.node_id != doc.node_id => h,
                _ => continue,
            };

            let entry = inherited.entry(head_doc.node_id.clone()).or_insert(0.0);
            *entry = entry.max(score);
            lineage_meta.insert(head_doc.node_id, lineage);
            canonical.remove(&doc.node_id);
        }

        let mut boosts = HashMap::new();
        for (node_id, inh) in inherited {
            let orig = score_map.get(&node_id).copied().unwrap_or(0.0);
            let cur = canonical.get(&node_id).copied().unwrap_or(0.0);
            if inh > cur {
                canonical.insert(node_id.clone(), inh);
            }
            if inh > orig {
                boosts.insert(node_id, inh - orig);
            }
        }
        Ok((canonical, boosts, lineage_meta))
    }

    /// Hydrates optional original conversation turns around evidence anchors and packs
    /// everything cleanly within byte and estimated token budgets.
    pub async fn prepare_evidence(
        &self,
        input: &SearchInput,
        docs: &[MemoryDocument],
        opts: &EvidenceOptions,
    ) -> DomainResult<EvidencePacket> {
        self.prepare_with_sources(input, docs, opts)
            .await
            .map(|(packet, _)| packet)
    }

    /// Retain the already-authorized source turns while growing a packet.
    /// Different context budgets must not cause another hydration request.
    pub(super) async fn prepare_with_sources(
        &self,
        input: &SearchInput,
        docs: &[MemoryDocument],
        opts: &EvidenceOptions,
    ) -> DomainResult<(EvidencePacket, Vec<MemoryDocument>)> {
        Self::assemble_evidence(input, docs, opts, self.sources.as_deref()).await
    }

    /// Pack a verified retrieval against a caller-owned, authorized source
    /// projection. The held reader cannot trigger a second retrieval.
    pub async fn prepare_evidence_from_reader(
        input: &SearchInput,
        docs: &[MemoryDocument],
        opts: &EvidenceOptions,
        reader: &dyn SourceContextReader,
    ) -> DomainResult<EvidencePacket> {
        Self::assemble_evidence(input, docs, opts, Some(reader))
            .await
            .map(|(packet, _)| packet)
    }

    async fn assemble_evidence(
        input: &SearchInput,
        docs: &[MemoryDocument],
        opts: &EvidenceOptions,
        reader: Option<&dyn SourceContextReader>,
    ) -> DomainResult<(EvidencePacket, Vec<MemoryDocument>)> {
        if opts.neighbor_turns > 2 {
            return Err(DomainError::Validation(
                "source radius exceeds two turns".into(),
            ));
        }
        if docs.iter().any(|doc| {
            input.user_id.trim().is_empty()
                || input.workspace_id.trim().is_empty()
                || doc.user_id != input.user_id
                || doc.workspace_id != input.workspace_id
                || (!input.generation_id.is_empty() && doc.generation_id != input.generation_id)
        }) {
            return Err(DomainError::AccessDenied);
        }
        let mut packet = EvidencePacket::default();
        let mut source_docs: Vec<MemoryDocument> = Vec::new();

        if let Some(reader) = reader {
            let max_anchors = if opts.max_anchors == 0 {
                16
            } else {
                opts.max_anchors
            };
            // Preserve first anchor rank when several conversations compete
            // for the same space. A hash map's iteration order is randomized.
            let mut conv_seqs: Vec<(SourceKey<'_>, Vec<i32>)> = Vec::new();
            let mut anchor_count = 0usize;

            for doc in docs {
                if anchor_count >= max_anchors {
                    break;
                }
                if doc.conversation_id.is_empty() {
                    continue;
                }
                let seqs = source_anchor_sequences(doc);
                if seqs.is_empty() {
                    continue;
                }
                anchor_count += 1;
                let source = source_key(doc);
                if let Some((_, group)) = conv_seqs.iter_mut().find(|(key, _)| *key == source) {
                    group.extend(seqs);
                } else {
                    conv_seqs.push((source, seqs));
                }
            }
            packet.diagnostics.anchors = anchor_count;

            // A reader addresses a conversation by user, workspace and
            // conversation ID. Skip ambiguous revisions instead of guessing
            // which source owns an otherwise identical sequence number.
            for (source, mut seqs) in conv_seqs {
                let conv_id = source.conversation;
                if docs
                    .iter()
                    .any(|doc| doc.conversation_id == conv_id && source_key(doc) != source)
                {
                    packet.diagnostics.unavailable += 1;
                    continue;
                }
                seqs.sort_unstable();
                seqs.dedup();
                match reader
                    .read_turns(
                        &input.user_id,
                        &input.workspace_id,
                        conv_id,
                        &seqs,
                        opts.neighbor_turns,
                    )
                    .await
                {
                    Ok(turns) => {
                        for turn in turns {
                            if turn.conversation_id != conv_id
                                || turn.sequence_num < 0
                                || turn
                                    .metadata
                                    .get("source_conversation_revision")
                                    .is_some_and(|raw| {
                                        source.revision.is_some_and(|rev| raw.as_i64() != Some(rev))
                                    })
                                || !seqs.iter().any(|seq| {
                                    seq.abs_diff(turn.sequence_num) as usize <= opts.neighbor_turns
                                })
                            {
                                packet.diagnostics.unavailable += 1;
                                continue;
                            }
                            let anchor = seqs.binary_search(&turn.sequence_num).is_ok();
                            let mut meta = turn.metadata;
                            if let Some(revision) = source.revision {
                                meta.insert("source_conversation_revision".into(), json!(revision));
                            }
                            meta.insert("source_context".into(), Value::Bool(true));
                            meta.insert("source_anchor".into(), Value::Bool(anchor));
                            meta.insert("start_sequence".into(), json!(turn.sequence_num));
                            meta.insert("end_sequence".into(), json!(turn.sequence_num));
                            if !turn.speaker.is_empty() {
                                meta.insert("speaker".into(), Value::String(turn.speaker));
                            }
                            if !turn.role.is_empty() {
                                meta.insert("role".into(), Value::String(turn.role));
                            }
                            source_docs.push(MemoryDocument {
                                id: format!("turn:{}:{}", turn.conversation_id, turn.sequence_num),
                                node_id: format!(
                                    "turn:{}:{}",
                                    turn.conversation_id, turn.sequence_num
                                ),
                                user_id: input.user_id.clone(),
                                workspace_id: input.workspace_id.clone(),
                                generation_id: source.generation.into(),
                                partition_id: source.partition.into(),
                                conversation_id: turn.conversation_id,
                                memory_type: MemoryType::Segment,
                                content: turn.text,
                                source_refs: turn.refs,
                                metadata: meta,
                                ..Default::default()
                            });
                        }
                    }
                    Err(_) => {
                        packet.diagnostics.unavailable += 1;
                    }
                }
            }
            // Anchors precede neighboring context turns so a neighbor cannot crowd out a direct citation.
            source_docs.sort_by(|a, b| {
                let aa = a.metadata.get("source_anchor") == Some(&Value::Bool(true));
                let ba = b.metadata.get("source_anchor") == Some(&Value::Bool(true));
                ba.cmp(&aa)
            });
        } else {
            packet.diagnostics.sources_disabled = true;
        }

        packet.diagnostics.source_turns = source_docs.len();
        packet.memories = pack_evidence(docs, &source_docs, opts);
        if !opts.required_ids.is_empty() {
            packet.diagnostics.core = Some(measure_evidence_coverage(
                &opts.required_ids,
                &packet.memories,
            ));
        }
        for doc in &packet.memories {
            if doc.metadata.get("source_context") == Some(&Value::Bool(true)) {
                packet.diagnostics.packed_source_turns += 1;
                if doc.metadata.get("source_anchor") == Some(&Value::Bool(true)) {
                    packet.diagnostics.packed_anchor_turns += 1;
                }
            }
        }
        if !packet.memories.is_empty() {
            packet.text = build_evidence_system_prompt(&packet.memories);
        }
        for (i, doc) in packet.memories.iter().enumerate() {
            packet
                .source_ids
                .insert(format!("memory-{}", i + 1), doc.id.clone());
        }
        Ok((packet, source_docs))
    }

    /// Runs memory retrieval and injects `[Memory Context]` system prompt and/or memory tools
    /// (`recall_memory`, `get_key_memory`, optional `write_key_memory`) when `req.mode == Mode::Inject`.
    pub async fn inject(
        &self,
        req: UnifiedRequest,
    ) -> DomainResult<(UnifiedRequest, InjectionResult)> {
        self.inject_scoped(req, SourceAccess::Granted).await
    }

    pub(crate) async fn inject_scoped(
        &self,
        mut req: UnifiedRequest,
        visibility: SourceAccess,
    ) -> DomainResult<(UnifiedRequest, InjectionResult)> {
        if req.mode != Mode::Inject {
            return Ok((req, InjectionResult::default()));
        }

        let (query, recorded) = last_user_message(&req.messages);
        let question_date = recorded.unwrap_or_else(|| self.now().date_naive());
        let ws = if req.workspace_id.trim().is_empty() && !req.user_id.trim().is_empty() {
            personal_workspace_id(&req.user_id)
        } else {
            req.workspace_id.clone()
        };

        let general_input = SearchInput {
            workspace_id: ws.clone(),
            user_id: req.user_id.clone(),
            query: query.clone(),
            top_n: 8,
            include_conversation: false,
            include_segments: visibility.granted(),
            min_score: 0.0,
            ..Default::default()
        };
        let key_input = SearchInput {
            workspace_id: ws.clone(),
            user_id: req.user_id.clone(),
            query: query.clone(),
            top_n: 3,
            include_conversation: false,
            include_segments: visibility.granted(),
            memory_types: vec![MemoryType::KeyMemory],
            min_score: 0.0,
            ..Default::default()
        };

        let (general_res, key_res) = tokio::join!(
            self.search_scoped(general_input.clone(), SearchVariant::Full, visibility),
            self.search_scoped(key_input, SearchVariant::Full, visibility)
        );
        let mut general_debug = general_res?;
        let mut key_result = key_res?.result;
        let mut general_result = general_debug.result;
        visibility.filter(&mut general_debug.candidates);
        visibility.filter(&mut general_result.memories);
        visibility.filter(&mut key_result.memories);

        let mut query_embedding_tokens = general_result
            .query_embedding_tokens
            .max(key_result.query_embedding_tokens);
        let mut candidate_pool = general_debug.candidates;
        let mut primary_memories = general_result.memories;

        // When derived records coexist with raw segments, keep an un-crowded
        // segment candidate pool so derived scores never starve verbatim turns.
        if visibility.granted()
            && candidate_pool
                .iter()
                .any(|doc| doc.memory_type != MemoryType::Segment)
        {
            let mut seg_input = general_input.clone();
            seg_input.memory_types = vec![MemoryType::Segment];
            let mut seg_debug = self
                .search_scoped(seg_input, SearchVariant::Full, visibility)
                .await?;
            query_embedding_tokens =
                query_embedding_tokens.max(seg_debug.result.query_embedding_tokens);
            let mut seg_memories = seg_debug.result.memories;
            visibility.filter(&mut seg_debug.candidates);
            visibility.filter(&mut seg_memories);

            if !seg_debug.candidates.is_empty() {
                let tight_window = req.max_injection_tokens <= 2048;
                let vector_mode = self.vectors.is_some() && self.embedder.is_some();
                let top_n = general_input.top_n.max(8);
                let lead_score = candidate_pool
                    .first()
                    .map(|d| d.effective_score)
                    .unwrap_or(0.0)
                    .max(
                        seg_debug
                            .candidates
                            .first()
                            .map(|d| d.effective_score)
                            .unwrap_or(0.0),
                    );
                let seg_convs: HashSet<String> = seg_debug
                    .candidates
                    .iter()
                    .filter(|d| !d.conversation_id.is_empty())
                    .map(|d| d.conversation_id.clone())
                    .collect();

                let mut combined_primary: Vec<MemoryDocument> = candidate_pool
                    .iter()
                    .enumerate()
                    .filter(|(rank, doc)| {
                        is_complementary_derived_candidate(
                            *rank,
                            doc,
                            general_debug.components.get(&doc.id),
                            lead_score,
                            vector_mode,
                            top_n,
                            tight_window,
                            &seg_convs,
                        )
                    })
                    .map(|(_, doc)| doc.clone())
                    .take(top_n.saturating_mul(3))
                    .collect();
                combined_primary.extend(seg_memories);
                primary_memories = combined_primary;

                let mut seen_nodes: HashSet<String> = seg_debug
                    .candidates
                    .iter()
                    .map(|d| {
                        if !d.node_id.is_empty() {
                            d.node_id.clone()
                        } else {
                            d.id.clone()
                        }
                    })
                    .collect();
                let mut uncrowded = seg_debug.candidates;
                for doc in candidate_pool {
                    let key = if !doc.node_id.is_empty() {
                        doc.node_id.clone()
                    } else {
                        doc.id.clone()
                    };
                    if seen_nodes.insert(key) {
                        uncrowded.push(doc);
                    }
                }
                candidate_pool = uncrowded;
            }
        }

        let eligible = merge_injection_memories(&primary_memories, &key_result.memories)
            .into_iter()
            .filter(injection_eligible)
            .collect();
        let (injected_memories, system_prompt) = self
            .pack_injection(
                &general_input,
                question_date,
                candidate_pool,
                eligible,
                req.max_injection_tokens,
                req.inject_context,
            )
            .await?;

        let result = SearchResult {
            total: injected_memories.len(),
            memories: injected_memories,
            query_embedding_tokens,
            ..Default::default()
        };

        if req.inject_context && !result.memories.is_empty() {
            // Prefix-preserving trailing injection: attach per-turn dynamic `[Memory Context]`
            // ONLY when the trailing message is a User turn (otherwise append a tagged synthetic
            // User turn) so System prompt, Tools, and conversation history turns 1..N-1 stay
            // byte-identical for upstream LLM Prefix KV Cache reuse.
            let mut ctx_block = ContentBlock::text(system_prompt.clone());
            ctx_block
                .metadata
                .insert(MEMORY_CONTEXT_BLOCK_METADATA_KEY.into(), Value::Bool(true));

            if let Some(msg) = req
                .messages
                .last_mut()
                .filter(|m| m.role == MessageRole::User)
            {
                let has_non_empty_text_block = msg
                    .blocks
                    .iter()
                    .any(|b| b.block_type == ContentBlockType::Text && !b.text.trim().is_empty());
                if !msg.text.trim().is_empty() && !has_non_empty_text_block {
                    msg.blocks.push(ContentBlock::text(msg.text.clone()));
                }
                msg.blocks.insert(0, ctx_block);
                msg.text = msg
                    .blocks
                    .iter()
                    .map(ContentBlock::text_proxy)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
            } else {
                let mut metadata = HashMap::new();
                metadata.insert(MEMORY_SYNTHETIC_TURN_METADATA_KEY.into(), Value::Bool(true));
                req.messages.push(UnifiedMessage {
                    role: MessageRole::User,
                    text: system_prompt,
                    blocks: vec![ctx_block],
                    metadata,
                    ..Default::default()
                });
            }
        }

        if req.inject_tools {
            append_memory_tools(&mut req.tools, req.tool_write_enabled);
        }

        Ok((
            req,
            InjectionResult {
                query,
                search: result,
            },
        ))
    }
}

fn append_memory_tools(tools: &mut Vec<ToolDefinition>, tool_write_enabled: bool) {
    let existing: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();

    if !existing.contains("recall_memory") {
        tools.push(ToolDefinition {
            name: "recall_memory".into(),
            description: "Read relevant memories for the active user.".into(),
            read_only: true,
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Semantic query used to search memory."},
                    "top_n": {"type": "integer", "minimum": 1, "maximum": 10},
                    "as_of": {"type": "string", "format": "date-time"},
                    "known_at": {"type": "string", "format": "date-time"},
                    "relation_mode": {"type": "string", "enum": ["neighborhood", "evidence", "dependencies", "dependents", "conflicts"]},
                    "entity_scope": {"type": "string"},
                    "types": {"type": "array", "items": {"type": "string", "enum": ["summary", "segment", "impression", "fact", "key_memory"]}},
                    "categories": {"type": "array", "items": {"type": "string"}, "description": "Optional explicit fact/memory facet filters (e.g. preference, health, work). Leave empty for open recall."},
                    "topics": {"type": "array", "items": {"type": "string"}, "description": "Optional explicit multi-label topic filters. Leave empty for open recall."},
                    "date_from": {"type": "string"},
                    "date_to": {"type": "string"},
                    "time_tiers": {"type": "array", "items": {"type": "string", "enum": ["active", "short_term", "long_term", "archived"]}}
                },
                "required": ["query"]
            }))
            .unwrap_or_default(),
        });
    }

    if !existing.contains("get_key_memory") {
        tools.push(ToolDefinition {
            name: "get_key_memory".into(),
            description: "Return stable user facts from key memory.".into(),
            read_only: true,
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20},
                    "query": {"type": "string"},
                    "date_from": {"type": "string"},
                    "date_to": {"type": "string"},
                    "time_tiers": {"type": "array", "items": {"type": "string", "enum": ["active", "short_term", "long_term", "archived"]}}
                }
            }))
            .unwrap_or_default(),
        });
    }

    if tool_write_enabled && !existing.contains("write_key_memory") {
        tools.push(ToolDefinition {
            name: "write_key_memory".into(),
            description: "Write a whitelisted key memory value for the active user.".into(),
            read_only: false,
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "value": {"type": "string"},
                    "category": {"type": "string"}
                },
                "required": ["key", "value"]
            }))
            .unwrap_or_default(),
        });
    }
}

fn last_user_message(messages: &[UnifiedMessage]) -> (String, Option<NaiveDate>) {
    for msg in messages.iter().rev() {
        if msg.role == MessageRole::User {
            let text = msg.effective_text();
            if !text.is_empty() {
                let recorded = msg
                    .source
                    .as_ref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s.occurred_at.trim()).ok())
                    .map(|date| date.date_naive());
                return (text, recorded);
            }
        }
    }
    (String::new(), None)
}

fn repo_search_types(input: &SearchInput) -> Vec<MemoryType> {
    if input.memory_types.is_empty() {
        MemoryType::default_search_types(input.include_segments)
    } else {
        input.memory_types.clone()
    }
}

fn vector_allowed_types(input: &SearchInput) -> Vec<MemoryType> {
    if input.memory_types.is_empty() {
        return Vec::new();
    }
    let mut allowed = input.memory_types.clone();
    if allowed.contains(&MemoryType::Segment) {
        return allowed;
    }
    if input
        .memory_types
        .iter()
        .any(|t| *t != MemoryType::KeyMemory)
    {
        allowed.push(MemoryType::Segment);
    }
    allowed
}

/// SearchInput carries a workspace audience and no grant for a private partition.
pub(super) fn in_workspace_scope(doc: &MemoryDocument, user_id: &str, workspace_id: &str) -> bool {
    doc.user_id == user_id
        && doc.workspace_id == workspace_id
        && doc.partition_id.is_empty()
        && matches!(doc.status.as_str(), "" | "active" | "current")
}

fn matches_search_document(doc: &MemoryDocument, input: &SearchInput) -> bool {
    if !in_workspace_scope(doc, &input.user_id, &input.workspace_id) {
        return false;
    }
    if !input.memory_types.is_empty() && !input.memory_types.contains(&doc.memory_type) {
        return false;
    }
    if doc.memory_type == MemoryType::Segment
        && !input.include_segments
        && !input.memory_types.contains(&MemoryType::Segment)
    {
        return false;
    }
    if !input.subject_actor_ids.is_empty()
        && !doc
            .subject_actor_ids
            .iter()
            .any(|a| input.subject_actor_ids.contains(a))
    {
        return false;
    }
    if !input.categories.is_empty() {
        let doc_cat = extract_doc_category(&doc.metadata);
        if !input
            .categories
            .iter()
            .any(|c| normalize_category_filter(c) == doc_cat)
        {
            return false;
        }
    }
    if !input.topics.is_empty() {
        let wanted_topics = normalize_topics(input.topics.iter());
        let doc_topics = extract_doc_topics(&doc.metadata);
        if !wanted_topics.is_empty() && !doc_topics.iter().any(|t| wanted_topics.contains(t)) {
            return false;
        }
    }
    true
}

fn matches_temporal_search_input(doc: &MemoryDocument, input: &SearchInput) -> bool {
    if !input.time_tiers.is_empty() && !input.time_tiers.contains(&doc.time_tier) {
        return false;
    }
    let activity = doc.activity_at.unwrap_or(doc.updated_at);
    if let Some(from) = input.date_from
        && activity < from
    {
        return false;
    }
    if let Some(to) = input.date_to
        && activity > to
    {
        return false;
    }
    true
}

fn strip_current_staleness(doc: &MemoryDocument) -> MemoryDocument {
    let mut cloned = doc.clone();
    cloned.valid_to = None;
    cloned
        .metadata
        .insert("is_superseded".into(), Value::Bool(false));
    cloned
        .metadata
        .insert("superseded_by_id".into(), Value::String(String::new()));
    cloned.metadata.remove("valid_to");
    cloned
}

fn apply_lineage_metadata(doc: &mut MemoryDocument, lineage: &FactLineage) {
    if !lineage.superseded_alias_node_ids.is_empty() {
        doc.metadata.insert(
            "superseded_alias_node_ids".into(),
            json!(lineage.superseded_alias_node_ids),
        );
    }
    if !lineage.lineage_path.is_empty() {
        doc.metadata
            .insert("lineage_path".into(), json!(lineage.lineage_path));
    }
    if lineage.revision_depth > 0 {
        doc.metadata
            .insert("revision_depth".into(), json!(lineage.revision_depth));
    }
    if !lineage.current_head_id.is_empty() {
        doc.metadata.insert(
            "current_head_id".into(),
            Value::String(lineage.current_head_id.clone()),
        );
    }
    doc.lineage = Some(lineage.clone());
}

#[allow(clippy::too_many_arguments)]
fn is_complementary_derived_candidate(
    rank: usize,
    doc: &MemoryDocument,
    comp: Option<&ScoreComponents>,
    lead_score: f64,
    vector_mode: bool,
    top_n: usize,
    tight_window: bool,
    seg_convs: &HashSet<String>,
) -> bool {
    if matches!(
        doc.memory_type,
        MemoryType::Segment | MemoryType::Entity | MemoryType::KeyMemory
    ) {
        return false;
    }
    if tight_window
        && matches!(
            doc.memory_type,
            MemoryType::Summary | MemoryType::Impression
        )
        && !doc.conversation_id.is_empty()
        && seg_convs.contains(&doc.conversation_id)
    {
        return false;
    }

    let has_supersession = metadata_bool(&doc.metadata, "supersession_canonicalized")
        || doc
            .metadata
            .get("supersedes_fact_ids")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());

    if !vector_mode {
        return doc.effective_score > 0.0;
    }

    let has_anchored_signal = has_supersession
        || comp.is_some_and(|c| {
            c.keyword_score > 0.0
                || c.entity_score > 0.0
                || c.relation_expansion > 0.0
                || c.supersession_boost > 0.0
                || (c.rerank_applied && c.rerank_score >= 0.35)
        });
    if metadata_bool(&doc.metadata, "conversation_expanded") && !has_anchored_signal {
        return false;
    }
    if has_anchored_signal {
        lead_score <= 0.0 || doc.effective_score >= lead_score * 0.60
    } else {
        rank < top_n && (lead_score <= 0.0 || doc.effective_score >= lead_score * 0.80)
    }
}

fn conversation_companion_factor(memory_type: &MemoryType) -> f64 {
    match memory_type {
        MemoryType::Fact => 0.62,
        MemoryType::Summary => 0.56,
        MemoryType::Impression => 0.48,
        MemoryType::Segment => 0.42,
        MemoryType::Task => 0.60,
        MemoryType::Procedure => 0.58,
        MemoryType::Event => 0.54,
        MemoryType::AgentAction => 0.50,
        MemoryType::Artifact | MemoryType::Entity => 0.46,
        _ => 0.40,
    }
}

fn source_anchor_sequences(doc: &MemoryDocument) -> Vec<i32> {
    let mut out = Vec::new();
    let sequence = |v: &Value| i32::try_from(v.as_u64()?).ok();
    if let Some(start) = doc.metadata.get("start_sequence").and_then(sequence) {
        out.push(start);
        if let Some(end) = doc.metadata.get("end_sequence").and_then(sequence)
            && end > start
        {
            out.push(end);
        }
    }
    if let Some(Value::Array(quotes)) = doc.metadata.get("source_quotes") {
        for q in quotes {
            if let Some(seq) = q.get("sequence_num").and_then(sequence) {
                out.push(seq);
                if out.len() == 32 {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use memstation_domain::MessageSource;

    #[tokio::test]
    async fn graph_deadlines_preserve_the_direct_signal_without_partial_paths() {
        let cases: Value = serde_json::from_str(include_str!(
            "../../../../../tests/eval/testdata/graph_evidence.json"
        ))
        .unwrap();
        for case in cases["deadline_cases"].as_array().unwrap() {
            let expires = case["expires"].as_str().unwrap();
            let timeout = Duration::from_millis(2);
            let query = RelationQuery {
                node_ids: vec!["seed".into()],
                timeout_ms: if expires == "store" { 2 } else { 1000 },
                ..Default::default()
            };
            let read = memstation_store::walk_relations(query, |_| async {
                if expires != "neither" {
                    std::future::pending::<()>().await;
                }
                Ok(Vec::new())
            });
            let budget = if expires == "engine" {
                timeout
            } else {
                Duration::from_secs(1)
            };
            let edges = recall_with_budget(budget, read).await.unwrap();
            assert_eq!(edges.is_none(), case["graph_timeout"].as_bool().unwrap());
            let seeds = HashMap::from([("seed".into(), case["direct_score"].as_f64().unwrap())]);
            let expanded = expand_relation_paths(
                &seeds,
                edges.as_deref().unwrap_or_default(),
                &RelationRecallConfig::default(),
            );
            assert_eq!(expanded.scores, seeds);
            assert!(expanded.related.is_empty());
            assert!(expanded.paths.is_empty());
            let mut doc = MemoryDocument::default();
            doc.metadata.insert("graph_timeout".into(), json!(true));
            doc.metadata.insert("recall_path".into(), json!("stale"));
            doc.related
                .push(memstation_domain::RelatedMemory::default());
            apply_graph_evidence(&mut doc, expanded.paths.get("seed"), edges.is_none());
            assert!(doc.related.is_empty());
            assert_eq!(
                doc.metadata.get("graph_timeout"),
                case["graph_timeout"]
                    .as_bool()
                    .unwrap()
                    .then_some(&Value::Bool(true))
            );
            assert!(!doc.metadata.contains_key("recall_path"));
        }
    }

    #[tokio::test]
    async fn recall_deadlines_do_not_mask_repository_or_permission_errors() {
        let ready = std::future::ready(Ok(()));
        assert_eq!(recall_with_budget(Duration::ZERO, ready).await, Ok(None));
        for error in [
            DomainError::AccessDenied,
            DomainError::Unavailable("relation traversal timed out".into()),
            DomainError::Internal("read failure".into()),
        ] {
            let read = std::future::ready(Err::<(), _>(error.clone()));
            assert_eq!(
                recall_with_budget(Duration::from_secs(1), read).await,
                Err(error)
            );
        }
    }

    #[tokio::test]
    async fn cancelling_the_parent_also_drops_the_relation_read() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        let read = async move {
            std::future::pending::<()>().await;
            let _ = sender.send(());
            Ok(())
        };
        let request = recall_with_budget(Duration::from_secs(10), read);
        assert!(
            tokio::time::timeout(Duration::from_millis(2), request)
                .await
                .is_err()
        );
        assert_eq!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }

    #[test]
    fn the_clock_and_text_come_from_the_same_user_message() {
        let message = |role, text: &str, time: &str| UnifiedMessage {
            role,
            text: text.to_owned(),
            source: Some(MessageSource {
                occurred_at: time.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut messages = vec![
            message(MessageRole::User, "old", "2025-12-30T23:50:00Z"),
            message(MessageRole::User, "new", " 2026-01-01T00:05:00+09:00 "),
            message(MessageRole::Assistant, "ignored", "2026-01-02T00:00:00Z"),
            message(MessageRole::User, "  ", "2026-01-03T00:00:00Z"),
        ];
        assert_eq!(
            last_user_message(&messages),
            ("new".into(), NaiveDate::from_ymd_opt(2026, 1, 1))
        );
        messages.push(message(MessageRole::User, "untimed", "invalid"));
        assert_eq!(last_user_message(&messages), ("untimed".into(), None));
    }
}
