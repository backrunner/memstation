//! Structured conversation summarization, fact/impression/generic/episode analysis
//! with verbatim quote grounding and supersession validation, and memory scoring.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_domain::{
    ConversationRecord, DomainError, DomainResult, MEMORY_RELATION_DEPENDS_ON,
    MEMORY_RELATION_MENTIONS_ENTITY, MEMORY_RELATION_PRODUCED_ARTIFACT,
    MEMORY_RELATION_RESULTED_IN, MEMORY_RELATION_SUPPORTS, MEMORY_RELATION_USED_TOOL,
    MemoryDocument, MemoryRelation, MemoryType, MessageRole, metadata_string, normalize_topics,
    parse_fact_category, personal_workspace_id,
};
use memstation_store::lexical::{canonical_fact_lineage_group_id, ensure_fact_lineage_metadata};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::memoryllm::{MemoryLlmGenerator, MemoryLlmRequest, MemoryLlmRole, generate_validated};

const MAX_SUMMARY_CHUNK_BYTES: usize = 16 * 1024;
const MAX_ANALYSIS_BATCH_BYTES: usize = 32 * 1024;

const SUMMARY_INSTRUCTION: &str = "Summarize the conversation sources into a concise JSON object with fields: summary (string), topic_label (string), keywords (array of strings), importance (number in [0.5, 2.0]), decay_factor (number in [0.5, 3.0]). Use only facts present in the sources. Respond with JSON only.";

const ANALYSIS_INSTRUCTION: &str = "Extract structured atomic long-term memories from the conversation sources. Return a single JSON object with fields: facts (array), impression (object or null), items (array), episodes (array), relations (array). Keep each fact strictly atomic (one focused proposition per fact; never bundle unrelated attributes into one fact). Each fact MUST set category to one of [identity, preference, relationship, work, health, schedule, location, travel, skill, finance, opinion, event, general] and MAY include topics (array of up to 6 concise lowercase topic tags covering cross-cutting themes). Every fact, impression, item, and episode MUST cite verbatim quotes from primary user or tool sources in evidence_source_ids (never assistant or system messages). Only supersede existing fact IDs that match the exact same key and subject. Respond with JSON only.";

const EXTRACTION_CORRECTION_HINT: &str = "Use only exact source IDs and verbatim spans from this batch's user or tool messages; assistant and system messages cannot support facts. Supply all required scores in their stated ranges (importance in [0.5, 2.0], decay_factor in [0.5, 3.0], confidence in [0.0, 1.0]). Set each fact's category to one of [identity, preference, relationship, work, health, schedule, location, travel, skill, finance, opinion, event, general] and keep optional topics to concise lowercase strings. Optional valid_from/valid_to must be RFC3339 timestamps with valid_to > valid_from. Supersede only exact matching existing fact IDs.";

const SCORE_INSTRUCTION: &str = "Score the long-term memory durability and significance. Return one JSON object with fields: importance (number in [0.5, 2.0]) and decay_factor (number in [0.5, 3.0]). Respond with JSON only.";

/// Write policy controlling optional generic memory items and semantic episodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryWritePolicy {
    pub enable_semantic_episodes: bool,
    pub enable_generic_items: bool,
    pub max_generic_items: usize,
}

impl Default for MemoryWritePolicy {
    fn default() -> Self {
        Self {
            enable_semantic_episodes: false,
            enable_generic_items: true,
            max_generic_items: 12,
        }
    }
}

/// Summary output produced by [`AnalysisService::summarize_conversation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryOutput {
    pub summary: String,
    pub topic_label: String,
    pub keywords: Vec<String>,
    pub importance: f64,
    pub decay_factor: f64,
    #[serde(skip)]
    pub generation_policy: String,
    #[serde(skip)]
    pub chunk_count: usize,
}

/// Verbatim quote referencing one primary source in the current batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteRef {
    pub source_id: String,
    pub text: String,
}

/// Common fields for extracted facts, impressions, and generic items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedItem {
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    #[serde(default)]
    pub subject_scope: String,
    pub content: String,
    pub importance: f64,
    pub decay_factor: f64,
    pub confidence: f64,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub quotes: Vec<QuoteRef>,
}

/// Extracted durable fact with optional bi-temporal validity, multi-label topics, and supersession links.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedFact {
    #[serde(flatten)]
    pub item: ExtractedItem,
    pub key: String,
    pub category: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub supersedes: Vec<String>,
    #[serde(default)]
    pub valid_from: String,
    #[serde(default)]
    pub valid_to: String,
}

/// Extracted generic typed memory (`task`, `procedure`, `event`, `artifact`, `entity`, `agent_action`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedGenericItem {
    #[serde(flatten)]
    pub item: ExtractedItem,
    pub key: String,
    #[serde(rename = "type")]
    pub memory_type: MemoryType,
    pub title: String,
    pub status: String,
    #[serde(default)]
    pub entity_kind: String,
    #[serde(default)]
    pub canonical_name: String,
    #[serde(default)]
    pub artifact_id: String,
}

/// Extracted semantic episode summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedEpisode {
    #[serde(flatten)]
    pub item: ExtractedItem,
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub time_anchor: String,
}

/// Extracted graph relation between two items produced in the same batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractedRelation {
    pub source_key: String,
    pub target_key: String,
    #[serde(rename = "type")]
    pub relation_type: String,
    pub weight: f64,
}

/// Validated LLM batch extraction output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ExtractionBatch {
    #[serde(default)]
    pub facts: Vec<ExtractedFact>,
    #[serde(default)]
    pub impression: Option<ExtractedItem>,
    #[serde(default)]
    pub items: Vec<ExtractedGenericItem>,
    #[serde(default)]
    pub episodes: Vec<ExtractedEpisode>,
    #[serde(default)]
    pub relations: Vec<ExtractedRelation>,
}

/// Individual message source prepared for LLM analysis.
#[derive(Debug, Clone, Serialize)]
pub struct AnalysisSource {
    pub id: String,
    pub role: MessageRole,
    pub sequence_num: i32,
    pub text: String,
    #[serde(skip_serializing_if = "is_false")]
    pub context_only: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Static existing fact representation serialized at the top of every batch prompt
/// for upstream prompt KV-cache prefix reuse.
#[derive(Debug, Clone, Serialize)]
struct ExistingFactPromptView {
    id: String,
    key: String,
    subject: String,
    content: String,
}

/// Deterministic prompt input struct: static prefix fields (`summary`, `existing_facts`)
/// precede per-batch fields (`evidence_source_ids`, `sources`) so consecutive batches
/// maximize upstream prompt KV-cache hits!
#[derive(Debug, Clone, Serialize)]
struct AnalysisPromptPayload {
    summary: String,
    existing_facts: Vec<ExistingFactPromptView>,
    evidence_source_ids: Vec<String>,
    sources: Vec<AnalysisSource>,
}

#[derive(Debug, Clone, Serialize)]
struct SummaryChunkPayload {
    chunk_index: usize,
    total_chunks: usize,
    sources: Vec<AnalysisSource>,
}

#[derive(Debug, Clone, Serialize)]
struct SummaryMergePayload {
    chunk_summaries: Vec<SummaryOutput>,
}

#[derive(Debug, Clone, Serialize)]
struct ScoreMemoryPayload<'a> {
    memory_type: &'a str,
    content: &'a str,
}

/// Score output produced by [`AnalysisService::score_memory`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryScoreOutput {
    pub importance: f64,
    pub decay_factor: f64,
}

/// Input for [`AnalysisService::analyze_conversation`].
#[derive(Debug, Clone, Default)]
pub struct AnalysisInput {
    pub user_id: String,
    pub workspace_id: String,
    pub generation_id: String,
    pub conversation_id: String,
    pub conversation: ConversationRecord,
    pub summary: Option<MemoryDocument>,
    pub existing_facts: Vec<MemoryDocument>,
    pub write_policy: MemoryWritePolicy,
}

/// Grounded, validated output of [`AnalysisService::analyze_conversation`].
#[derive(Debug, Clone, Default)]
pub struct AnalysisResult {
    pub fact: Option<MemoryDocument>,
    pub facts: Vec<MemoryDocument>,
    pub impression: Option<MemoryDocument>,
    pub generic_items: Vec<MemoryDocument>,
    pub relations: Vec<MemoryRelation>,
}

/// Structured conversation summarization, analysis, and scoring service.
pub struct AnalysisService {
    generator: Arc<dyn MemoryLlmGenerator>,
    semantic_episodes_enabled: bool,
}

impl AnalysisService {
    pub fn new(generator: Arc<dyn MemoryLlmGenerator>, semantic_episodes_enabled: bool) -> Self {
        Self {
            generator,
            semantic_episodes_enabled,
        }
    }

    pub fn semantic_episodes_enabled(&self) -> bool {
        self.semantic_episodes_enabled
    }

    pub fn generation_policy_id(&self) -> String {
        self.generator.generation_policy_id()
    }

    /// Summarizes a conversation with deterministic chunking and optional merge pass.
    pub async fn summarize_conversation(
        &self,
        user_id: &str,
        conversation: &ConversationRecord,
    ) -> DomainResult<SummaryOutput> {
        let sources = build_sources(conversation);
        if sources.is_empty() {
            return Err(DomainError::Validation(
                "conversation has no textual content to summarize".into(),
            ));
        }
        let chunks = partition_sources(&sources, MAX_SUMMARY_CHUNK_BYTES);
        let total_chunks = chunks.len();
        let mut chunk_outputs = Vec::with_capacity(total_chunks);

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let payload = SummaryChunkPayload {
                chunk_index: idx + 1,
                total_chunks,
                sources: chunk,
            };
            let req = MemoryLlmRequest::from_struct(
                user_id,
                MemoryLlmRole::SummaryModel,
                "summary.chunk",
                SUMMARY_INSTRUCTION,
                &payload,
                0,
            )?;
            let out: SummaryOutput = generate_validated(
                self.generator.as_ref(),
                req,
                "Provide non-empty summary, topic_label, keywords array, importance in [0.5, 2.0], and decay_factor in [0.5, 3.0].",
                validate_summary_output,
            )
            .await?;
            chunk_outputs.push(out);
        }

        let mut final_summary = if chunk_outputs.len() == 1 {
            chunk_outputs.pop().expect("single chunk")
        } else {
            let merge_payload = SummaryMergePayload {
                chunk_summaries: chunk_outputs,
            };
            let req = MemoryLlmRequest::from_struct(
                user_id,
                MemoryLlmRole::SummaryModel,
                "summary.merge",
                "Merge the chunk summaries into one cohesive JSON summary object with fields: summary, topic_label, keywords, importance ([0.5, 2.0]), decay_factor ([0.5, 3.0]). Respond with JSON only.",
                &merge_payload,
                0,
            )?;
            generate_validated(
                self.generator.as_ref(),
                req,
                "Provide non-empty merged summary, topic_label, keywords array, importance in [0.5, 2.0], and decay_factor in [0.5, 3.0].",
                validate_summary_output,
            )
            .await?
        };

        final_summary.generation_policy = self.generation_policy_id();
        final_summary.chunk_count = total_chunks;
        Ok(final_summary)
    }

    /// Extracts grounded facts, impressions, generic memory items, optional semantic episodes,
    /// and graph relations across bounded batches of conversation sources.
    pub async fn analyze_conversation(
        &self,
        input: &AnalysisInput,
    ) -> DomainResult<AnalysisResult> {
        let user_id = if !input.user_id.trim().is_empty() {
            input.user_id.trim()
        } else {
            input.conversation.user_id.trim()
        };
        let conv_id = if !input.conversation_id.trim().is_empty() {
            input.conversation_id.trim()
        } else {
            input.conversation.conversation_id.trim()
        };
        if user_id.is_empty() || conv_id.is_empty() {
            return Err(DomainError::Validation(
                "analysis input requires user_id and conversation_id".into(),
            ));
        }
        if (!input.conversation.user_id.is_empty() && input.conversation.user_id != user_id)
            || (!input.conversation.conversation_id.is_empty()
                && input.conversation.conversation_id != conv_id)
            || (!input.workspace_id.trim().is_empty()
                && !input.conversation.workspace_id.trim().is_empty()
                && input.workspace_id.trim() != input.conversation.workspace_id.trim())
        {
            return Err(DomainError::Validation(
                "memory source scope mismatch".into(),
            ));
        }
        let workspace_id = if !input.workspace_id.trim().is_empty() {
            input.workspace_id.trim().to_string()
        } else if !input.conversation.workspace_id.trim().is_empty() {
            input.conversation.workspace_id.trim().to_string()
        } else {
            personal_workspace_id(user_id)
        };

        let scope = ExtractionScope {
            user_id,
            workspace_id: &workspace_id,
            generation_id: &input.generation_id,
            conversation_id: conv_id,
            observed: input
                .conversation
                .messages
                .iter()
                .any(|m| m.source.is_some()),
        };
        let all_sources = build_sources(&input.conversation);
        if all_sources.iter().all(|s| s.context_only) {
            return Ok(AnalysisResult::default());
        }

        let summary_text = input
            .summary
            .as_ref()
            .map(|d| d.content.trim().to_string())
            .unwrap_or_default();

        // Static prefix: active non-superseded existing facts sorted deterministically.
        let mut existing_views: Vec<ExistingFactPromptView> = input
            .existing_facts
            .iter()
            .filter(|f| {
                f.memory_type == MemoryType::Fact
                    && metadata_string(&f.metadata, "superseded_by_id").is_empty()
            })
            .map(|f| ExistingFactPromptView {
                id: f.id.clone(),
                key: metadata_string(&f.metadata, "fact_key"),
                subject: metadata_string(&f.metadata, "subject"),
                content: f.content.clone(),
            })
            .collect();
        existing_views.sort_by(|a, b| a.id.cmp(&b.id));

        let mut policy = input.write_policy.clone();
        if self.semantic_episodes_enabled {
            policy.enable_semantic_episodes = true;
        }

        let batches = partition_sources(&all_sources, MAX_ANALYSIS_BATCH_BYTES);
        let mut state = ExtractionState::default();

        for (batch_idx, batch_sources) in batches.into_iter().enumerate() {
            let evidence_source_ids: Vec<String> = batch_sources
                .iter()
                .filter(|s| !s.context_only)
                .map(|s| s.id.clone())
                .collect();
            if evidence_source_ids.is_empty() {
                continue;
            }

            // Deterministic field order: `summary` & `existing_facts` first for KV-cache prefix reuse.
            let payload = AnalysisPromptPayload {
                summary: summary_text.clone(),
                existing_facts: existing_views.clone(),
                evidence_source_ids,
                sources: batch_sources.clone(),
            };

            let req = MemoryLlmRequest::from_struct(
                user_id,
                MemoryLlmRole::AnalysisModel,
                format!("analysis.batch.{}", batch_idx + 1),
                ANALYSIS_INSTRUCTION,
                &payload,
                0,
            )?;

            let mut candidate_state = state.clone();
            let _validated: ExtractionBatch = generate_validated(
                self.generator.as_ref(),
                req,
                EXTRACTION_CORRECTION_HINT,
                |extracted| {
                    let mut trial = state.clone();
                    apply_extraction_batch(
                        scope,
                        &batch_sources,
                        &input.existing_facts,
                        &policy,
                        extracted,
                        &mut trial,
                    )?;
                    candidate_state = trial;
                    Ok(())
                },
            )
            .await?;

            state = candidate_state;
        }

        let mut res = state.result;
        res.fact = res.facts.first().cloned();
        Ok(res)
    }

    /// Scores a single memory item's `importance` (`[0.5, 2.0]`) and `decay_factor` (`[0.5, 3.0]`).
    pub async fn score_memory(
        &self,
        user_id: &str,
        memory_type: &MemoryType,
        content: &str,
    ) -> DomainResult<MemoryScoreOutput> {
        if content.trim().is_empty() {
            return Err(DomainError::Validation("content is required".into()));
        }
        let payload = ScoreMemoryPayload {
            memory_type: memory_type.as_str(),
            content: content.trim(),
        };
        let req = MemoryLlmRequest::from_struct(
            user_id,
            MemoryLlmRole::AnalysisModel,
            "memory.score",
            SCORE_INSTRUCTION,
            &payload,
            512,
        )?;
        generate_validated(
            self.generator.as_ref(),
            req,
            "Return importance in [0.5, 2.0] and decay_factor in [0.5, 3.0].",
            |s: &MemoryScoreOutput| {
                if valid_score(s.importance, s.decay_factor) {
                    Ok(())
                } else {
                    Err(DomainError::Validation(
                        "importance must be in [0.5, 2.0] and decay_factor in [0.5, 3.0]".into(),
                    ))
                }
            },
        )
        .await
    }
}

#[derive(Default, Clone)]
struct ExtractionState {
    result: AnalysisResult,
    seen: HashSet<String>,
    relation_count: usize,
    episode_count: usize,
    generic_count: usize,
}

#[derive(Clone, Copy)]
struct ExtractionScope<'a> {
    user_id: &'a str,
    workspace_id: &'a str,
    generation_id: &'a str,
    conversation_id: &'a str,
    observed: bool,
}

impl ExtractionScope<'_> {
    fn entity_id(self, kind: &str, name: &str) -> String {
        // Matching by canonical name is a retrieval operation. An observed
        // window must own its evidence so a later edit can retire just that
        // occurrence. Use an unambiguous tuple even for names containing '|'.
        let key = json!([
            self.user_id,
            self.workspace_id,
            kind.trim().to_lowercase(),
            name,
            self.observed.then_some(self.conversation_id),
        ]);
        let digest = Sha256::digest(key.to_string().as_bytes());
        memstation_domain::MemoryGeneration::scoped_id(
            self.generation_id,
            format!("entity:{}", hex::encode(&digest[..16])),
        )
    }
}

fn apply_extraction_batch(
    scope: ExtractionScope<'_>,
    batch: &[AnalysisSource],
    existing_facts: &[MemoryDocument],
    policy: &MemoryWritePolicy,
    extracted: &ExtractionBatch,
    state: &mut ExtractionState,
) -> DomainResult<()> {
    let ExtractionScope {
        user_id,
        workspace_id,
        generation_id,
        conversation_id,
        ..
    } = scope;
    let mut node_by_key: HashMap<String, String> = HashMap::new();
    let mut omitted_keys: HashSet<String> = HashSet::new();

    state.relation_count += extracted.relations.len();
    if state.relation_count > 64 {
        return Err(DomainError::Validation("too many LLM relations".into()));
    }
    if extracted.facts.len() > 16 || extracted.items.len() > 12 {
        return Err(DomainError::Validation(
            "invalid LLM analysis collections".into(),
        ));
    }

    for fact in &extracted.facts {
        let Some(canonical_category) = parse_fact_category(&fact.category) else {
            return Err(DomainError::Validation(format!(
                "invalid LLM fact category {:?}: must be one of the canonical fact facets",
                fact.category
            )));
        };
        if !valid_key(&fact.key) {
            return Err(DomainError::Validation("invalid LLM fact identity".into()));
        }
        let topics = normalize_topics(fact.topics.iter());
        let mut doc = document_from_item(
            &fact.item,
            MemoryType::Fact,
            user_id,
            workspace_id,
            generation_id,
            conversation_id,
            batch,
        )?;
        doc.metadata.insert(
            "category".into(),
            Value::String(canonical_category.to_string()),
        );
        if !topics.is_empty() {
            doc.metadata.insert("topics".into(), json!(topics));
        }
        doc.metadata
            .insert("fact_key".into(), Value::String(fact.key.clone()));
        doc.metadata
            .insert("supersedes_fact_ids".into(), json!(fact.supersedes));

        let valid_from = parse_optional_validity(&fact.valid_from)?;
        let valid_to = parse_optional_validity(&fact.valid_to)?;
        if let (Some(f), Some(t)) = (valid_from, valid_to)
            && t <= f
        {
            return Err(DomainError::Validation(
                "invalid LLM fact validity interval: valid_to must be after valid_from".into(),
            ));
        }
        doc.valid_from = valid_from;
        doc.valid_to = valid_to;
        if let Some(f) = valid_from {
            doc.metadata
                .insert("valid_from".into(), Value::String(f.to_rfc3339()));
        }
        if let Some(t) = valid_to {
            doc.metadata
                .insert("valid_to".into(), Value::String(t.to_rfc3339()));
        }

        validate_supersedes(fact, existing_facts)?;

        let rev_hash = short_hash(&format!(
            "{conversation_id}|{}|{}",
            fact.key, fact.item.content
        ));
        doc.id = memstation_domain::MemoryGeneration::scoped_id(
            generation_id,
            format!("fact:{conversation_id}:{}:{rev_hash}", fact.key),
        );
        doc.node_id = format!("node:{}", doc.id);
        let group_id = canonical_fact_lineage_group_id(user_id, &fact.key);
        doc.metadata
            .insert("lineage_group_id".into(), Value::String(group_id));
        doc = ensure_fact_lineage_metadata(doc);

        if let Some(prev) = node_by_key.get(&fact.key)
            && prev != &doc.node_id
        {
            return Err(DomainError::Validation("duplicate LLM fact key".into()));
        }
        node_by_key.insert(fact.key.clone(), doc.node_id.clone());
        if state.seen.insert(doc.id.clone()) {
            state.result.facts.push(doc);
        }
    }

    if let Some(ref imp) = extracted.impression {
        let mut doc = document_from_item(
            imp,
            MemoryType::Impression,
            user_id,
            workspace_id,
            generation_id,
            conversation_id,
            batch,
        )?;
        if state.result.impression.is_none() {
            doc.id = memstation_domain::MemoryGeneration::scoped_id(
                generation_id,
                format!("impression:{conversation_id}"),
            );
            doc.node_id = format!("node:{}", doc.id);
            node_by_key.insert("impression".into(), doc.node_id.clone());
            state.result.impression = Some(doc);
        } else {
            omitted_keys.insert("impression".into());
        }
    }

    for item in &extracted.items {
        if !item.memory_type.is_generic()
            || item.memory_type == MemoryType::Episode
            || !valid_key(&item.key)
            || !valid_text(&item.title, 240)
            || !valid_text(&item.status, 40)
        {
            return Err(DomainError::Validation(
                "invalid LLM generic memory fields".into(),
            ));
        }
        let mut doc = document_from_item(
            &item.item,
            item.memory_type.clone(),
            user_id,
            workspace_id,
            generation_id,
            conversation_id,
            batch,
        )?;
        doc.metadata
            .insert("title".into(), Value::String(item.title.clone()));
        doc.metadata
            .insert("status".into(), Value::String(item.status.clone()));
        doc.metadata.insert(
            "item_type".into(),
            Value::String(item.memory_type.as_str().to_string()),
        );
        doc.metadata
            .insert("review_status".into(), Value::String("auto".into()));

        if item.memory_type == MemoryType::Entity {
            if !valid_text(&item.canonical_name, 240) || !valid_text(&item.entity_kind, 80) {
                return Err(DomainError::Validation(
                    "invalid LLM entity identity".into(),
                ));
            }
            let canonical_key = item.canonical_name.trim().to_lowercase();
            doc.id = scope.entity_id(&item.entity_kind, &canonical_key);
            doc.metadata
                .insert("title".into(), Value::String(item.canonical_name.clone()));
            doc.metadata.insert(
                "canonical_name".into(),
                Value::String(item.canonical_name.clone()),
            );
            doc.metadata.insert(
                "entity_kind".into(),
                Value::String(item.entity_kind.clone()),
            );
            doc.metadata
                .insert("canonical_key".into(), Value::String(canonical_key));
            doc.node_id = format!("node:{}", doc.id);
        } else {
            let item_hash = short_hash(&format!(
                "{user_id}|{}|{conversation_id}|{}",
                item.memory_type.as_str(),
                item.item.content
            ));
            doc.id = memstation_domain::MemoryGeneration::scoped_id(
                generation_id,
                format!("{}:{item_hash}", item.memory_type.as_str()),
            );
            doc.node_id = format!("node:{}", doc.id);
        }

        if !policy.enable_generic_items || state.generic_count >= policy.max_generic_items {
            omitted_keys.insert(item.key.clone());
            continue;
        }
        if let Some(prev) = node_by_key.get(&item.key)
            && prev != &doc.node_id
        {
            return Err(DomainError::Validation("duplicate LLM document key".into()));
        }
        node_by_key.insert(item.key.clone(), doc.node_id.clone());
        if state.seen.insert(doc.id.clone()) {
            state.generic_count += 1;
            state.result.generic_items.push(doc);
        }
    }

    if (!policy.enable_semantic_episodes && !extracted.episodes.is_empty())
        || extracted.episodes.len() > 4
    {
        return Err(DomainError::Validation(
            "invalid semantic episode collection".into(),
        ));
    }

    for ep in &extracted.episodes {
        if !valid_key(&ep.key) || !valid_text(&ep.title, 240) {
            return Err(DomainError::Validation("invalid semantic episode".into()));
        }
        let mut doc = document_from_item(
            &ep.item,
            MemoryType::Episode,
            user_id,
            workspace_id,
            generation_id,
            conversation_id,
            batch,
        )?;
        doc.metadata
            .insert("title".into(), Value::String(ep.title.clone()));
        if !ep.time_anchor.trim().is_empty() {
            doc.metadata
                .insert("time_anchor".into(), Value::String(ep.time_anchor.clone()));
        }
        let ep_hash = short_hash(&format!("{conversation_id}|{}|{}", ep.key, ep.item.content));
        doc.id = memstation_domain::MemoryGeneration::scoped_id(
            generation_id,
            format!("episode:{ep_hash}"),
        );
        doc.node_id = format!("node:{}", doc.id);

        if let Some(prev) = node_by_key.get(&ep.key)
            && prev != &doc.node_id
        {
            return Err(DomainError::Validation("duplicate LLM episode key".into()));
        }
        node_by_key.insert(ep.key.clone(), doc.node_id.clone());
        if state.seen.insert(doc.id.clone()) {
            state.episode_count += 1;
            if state.episode_count > 24 {
                return Err(DomainError::Validation(
                    "semantic episode processing budget exceeded".into(),
                ));
            }
            state.result.generic_items.push(doc);
        }
    }

    for rel in &extracted.relations {
        if omitted_keys.contains(&rel.source_key) || omitted_keys.contains(&rel.target_key) {
            continue;
        }
        let (Some(src), Some(dst)) = (
            node_by_key.get(&rel.source_key),
            node_by_key.get(&rel.target_key),
        ) else {
            return Err(DomainError::Validation(
                "invalid LLM relation endpoints".into(),
            ));
        };
        if src == dst || !finite_range(rel.weight, 0.0, 1.0) {
            return Err(DomainError::Validation(
                "invalid LLM relation endpoints or weight".into(),
            ));
        }
        if !matches!(
            rel.relation_type.as_str(),
            MEMORY_RELATION_USED_TOOL
                | MEMORY_RELATION_PRODUCED_ARTIFACT
                | MEMORY_RELATION_MENTIONS_ENTITY
                | MEMORY_RELATION_DEPENDS_ON
                | MEMORY_RELATION_RESULTED_IN
                | MEMORY_RELATION_SUPPORTS
        ) {
            return Err(DomainError::Validation(format!(
                "invalid LLM relation type: {}",
                rel.relation_type
            )));
        }
        let mut metadata = HashMap::new();
        metadata.insert(
            "conversation_id".into(),
            Value::String(conversation_id.to_string()),
        );
        state.result.relations.push(MemoryRelation {
            id: format!(
                "rel:{}",
                short_hash(&format!("{src}|{}|{dst}", rel.relation_type))
            ),
            generation_id: generation_id.to_string(),
            user_id: user_id.to_string(),
            workspace_id: workspace_id.to_string(),
            src_node_id: src.clone(),
            dst_node_id: dst.clone(),
            relation_type: rel.relation_type.clone(),
            weight: rel.weight,
            source: "llm".into(),
            metadata,
            created_at: Utc::now(),
        });
    }

    Ok(())
}

fn document_from_item(
    item: &ExtractedItem,
    memory_type: MemoryType,
    user_id: &str,
    workspace_id: &str,
    generation_id: &str,
    conversation_id: &str,
    batch: &[AnalysisSource],
) -> DomainResult<MemoryDocument> {
    if !valid_text(&item.content, 4096)
        || !valid_score(item.importance, item.decay_factor)
        || !finite_range(item.confidence, 0.0, 1.0)
    {
        return Err(DomainError::Validation(
            "invalid LLM memory text or score ranges".into(),
        ));
    }
    if item.quotes.is_empty() {
        return Err(DomainError::Validation(
            "LLM memory requires verbatim quote evidence".into(),
        ));
    }

    let mut quotes_meta = Vec::with_capacity(item.quotes.len());
    let mut primary_evidence = false;
    let mut support_kind = "model_inference";

    for q in &item.quotes {
        if q.text.trim().is_empty() {
            return Err(DomainError::Validation("empty LLM quote".into()));
        }
        let Some(src) = batch.iter().find(|s| s.id == q.source_id) else {
            return Err(DomainError::Validation(
                "LLM quote references unknown source".into(),
            ));
        };
        if src.context_only {
            return Err(DomainError::Validation(
                "assistant and system messages cannot support extracted facts".into(),
            ));
        }
        let Some(start_byte) = src.text.find(&q.text) else {
            return Err(DomainError::Validation(
                "LLM quote is not a verbatim span of the referenced source".into(),
            ));
        };
        primary_evidence = true;
        if item.content.trim() == q.text.trim() {
            support_kind = if src.role == MessageRole::Tool {
                "tool_observation"
            } else {
                "user_statement"
            };
        }
        quotes_meta.push(json!({
            "source_id": src.id,
            "sequence_num": src.sequence_num,
            "quote": q.text,
            "start_byte": start_byte,
            "end_byte": start_byte + q.text.len(),
            "support_kind": support_kind,
        }));
    }

    if !primary_evidence {
        return Err(DomainError::Validation(
            "LLM memory requires primary user or tool source evidence".into(),
        ));
    }

    let now = Utc::now();
    let mut metadata = HashMap::new();
    metadata.insert("confidence".into(), json!(item.confidence));
    metadata.insert("support_kind".into(), Value::String(support_kind.into()));
    metadata.insert("source_quotes".into(), Value::Array(quotes_meta));
    if !item.subject.trim().is_empty() {
        metadata.insert(
            "subject".into(),
            Value::String(item.subject.trim().to_string()),
        );
    }
    if !item.subject_scope.trim().is_empty() {
        metadata.insert(
            "subject_scope".into(),
            Value::String(item.subject_scope.trim().to_string()),
        );
    }

    Ok(MemoryDocument {
        id: String::new(),
        node_id: String::new(),
        generation_id: generation_id.to_string(),
        user_id: user_id.to_string(),
        workspace_id: workspace_id.to_string(),
        conversation_id: conversation_id.to_string(),
        memory_type,
        content: item.content.trim().to_string(),
        importance: item.importance,
        decay_factor: item.decay_factor,
        activity_at: Some(now),
        metadata,
        subject_actor_ids: item.subject_actor_ids.clone(),
        revision: 1,
        status: "active".into(),
        created_at: now,
        updated_at: now,
        ..Default::default()
    })
}

fn validate_supersedes(fact: &ExtractedFact, existing: &[MemoryDocument]) -> DomainResult<()> {
    for old_id in &fact.supersedes {
        let matched = existing.iter().any(|old| {
            old.id == *old_id
                && old.memory_type == MemoryType::Fact
                && metadata_string(&old.metadata, "fact_key") == fact.key
                && metadata_string(&old.metadata, "subject") == fact.item.subject.trim()
                && metadata_string(&old.metadata, "superseded_by_id").is_empty()
        });
        if !matched {
            return Err(DomainError::Validation(format!(
                "LLM supersedes references an unrelated, missing, or already-superseded fact: {old_id}"
            )));
        }
    }
    Ok(())
}

fn validate_summary_output(out: &SummaryOutput) -> DomainResult<()> {
    if !valid_text(&out.summary, 8192) || !valid_text(&out.topic_label, 120) {
        return Err(DomainError::Validation(
            "summary and topic_label must be non-empty".into(),
        ));
    }
    if !valid_score(out.importance, out.decay_factor) {
        return Err(DomainError::Validation(
            "summary importance must be in [0.5, 2.0] and decay_factor in [0.5, 3.0]".into(),
        ));
    }
    if out.keywords.len() > 24 {
        return Err(DomainError::Validation("too many summary keywords".into()));
    }
    Ok(())
}

fn build_sources(conv: &ConversationRecord) -> Vec<AnalysisSource> {
    let mut sources = Vec::new();
    for (idx, msg) in conv.messages.iter().enumerate() {
        let text = msg.effective_text();
        if text.is_empty() {
            continue;
        }
        let seq = (idx + 1) as i32;
        let context_only = matches!(msg.role, MessageRole::Assistant | MessageRole::System);
        sources.push(AnalysisSource {
            id: format!("msg-{seq}"),
            role: msg.role.clone(),
            sequence_num: seq,
            text,
            context_only,
        });
    }
    sources
}

fn partition_sources(sources: &[AnalysisSource], max_bytes: usize) -> Vec<Vec<AnalysisSource>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;

    for src in sources {
        let size = src.text.len() + 64;
        if !current.is_empty() && current_bytes + size > max_bytes {
            batches.push(current);
            current = Vec::new();
            current_bytes = 0;
        }
        current_bytes += size;
        current.push(src.clone());
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn parse_optional_validity(raw: &str) -> DomainResult<Option<DateTime<Utc>>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| DomainError::Validation("invalid LLM fact validity timestamp".into()))
}

fn valid_score(importance: f64, decay: f64) -> bool {
    finite_range(importance, 0.5, 2.0) && finite_range(decay, 0.5, 3.0)
}

fn finite_range(v: f64, min: f64, max: f64) -> bool {
    v.is_finite() && v >= min && v <= max
}

fn valid_text(s: &str, max_bytes: usize) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && trimmed.len() <= max_bytes
}

fn valid_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 120
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn short_hash(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..8])
}
