//! Memory retrieval engine, scoring policy, bounded graph recall, cascade reranking,
//! evidence packing, and live-revalidated `MemoryService`.

mod admission;
mod aggregate;
mod calendar;
pub mod engine;
pub mod events;
pub mod evidence;
pub mod graph;
mod measurements;
mod receipts;
pub mod reranking;
mod salience;
pub mod scoring;
pub mod service;
mod source_turns;
mod timeline;
mod user_turns;
pub(crate) mod visibility;

pub use engine::{DebugSearchResult, MemoryEngine, SearchTimings, SeedAdmissionDiagnostics};
pub use evidence::{
    EvidenceConfig, EvidenceCoverage, EvidenceDiagnostics, EvidenceOptions, EvidencePacket,
    build_evidence_system_prompt, build_injection_system_prompt, build_memory_prompt,
    estimate_evidence_tokens, format_attributed_evidence_line, format_evidence_document,
    injection_eligible, measure_evidence_coverage, merge_injection_memories, pack_evidence,
    pack_injection_memories,
};
pub use graph::{
    ExpandedRelations, RelationRecallConfig, apply_entity_seeds, expand_relation_paths,
    is_temporal_relation_type, relation_boost_factor,
};
pub use reranking::{
    RerankAdmissionCounts, RerankAdmissionDiagnostics, RerankConfig, RerankDiagnostics,
    SearchCandidate, apply_cascade_rerank_scores, apply_single_stage_rerank,
    balance_rerank_channels, describe_rerank_admission, rerank_candidates, rerank_document_text,
    rerank_eligible, validate_and_sort_rerank_results,
};
pub use scoring::{
    ScoreComponents, SearchVariant, balance_seed_channels, combine_direct_signal,
    fuse_channel_ranks_rrf, score_document_at,
};
pub use service::MemoryService;
pub use user_turns::pack_supplemental_turns;
