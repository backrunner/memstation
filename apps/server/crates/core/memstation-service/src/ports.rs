//! Service-layer port traits abstracting task publishing, reranking, embedding,
//! query entity extraction, memory LLM generation, recall watermarks, and source context reading.

use std::collections::HashMap;

use async_trait::async_trait;
use memstation_domain::{
    DomainResult, EmbeddingInput, EmbeddingResult, RerankCascadeInput, RerankCascadeOutput,
    RerankInput, RerankResult, SourceRef, StreamWatermark, TaskMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Publishes asynchronous background jobs (summary, analysis, embedding, rebuild, lifecycle).
#[async_trait]
pub trait TaskPublisher: Send + Sync {
    async fn publish(&self, task: TaskMessage) -> DomainResult<()>;
}

/// No-op [`TaskPublisher`] used in standalone/embedded tests or when background workers are disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTaskPublisher;

#[async_trait]
impl TaskPublisher for NoopTaskPublisher {
    async fn publish(&self, _task: TaskMessage) -> DomainResult<()> {
        Ok(())
    }
}

/// Reranks candidate memory documents against a query, with optional two-stage cascade
/// and non-blocking query-prefix KV warmup on local Metal engines.
#[async_trait]
pub trait Reranker: Send + Sync {
    async fn rerank(&self, input: RerankInput) -> DomainResult<Vec<RerankResult>>;

    /// Optional native single-call two-stage cascade fast path.
    /// Returns `Ok(None)` when the backend does not support native cascading
    /// (caller falls back to two sequential `rerank()` calls).
    async fn rerank_cascade(
        &self,
        _input: RerankCascadeInput,
    ) -> DomainResult<Option<RerankCascadeOutput>> {
        Ok(None)
    }

    /// Non-blocking speculative query-prefix KV warmup (local Metal engine only).
    fn prepare_query(&self, _query: &str, _models: &[String]) {}
}

/// Generates dense vector embeddings for queries and memory documents.
#[async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, input: EmbeddingInput) -> DomainResult<EmbeddingResult>;

    async fn embed_batch(&self, inputs: Vec<EmbeddingInput>) -> DomainResult<Vec<EmbeddingResult>> {
        let mut out = Vec::with_capacity(inputs.len());
        for input in inputs {
            out.push(self.embed(input).await?);
        }
        Ok(out)
    }
}

/// Extracted query entity names returned by [`QueryEntityExtractor`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QueryEntities {
    pub names: Vec<String>,
    pub cache_hit: bool,
}

/// Extracts grounded entity mentions from interactive search queries within a tight latency budget.
#[async_trait]
pub trait QueryEntityExtractor: Send + Sync {
    async fn extract_query_entities(
        &self,
        user_id: &str,
        workspace_id: &str,
        query: &str,
    ) -> DomainResult<QueryEntities>;
}

/// Reads current ingestion stream watermarks for recall provenance tracing.
#[async_trait]
pub trait RecallWatermarkReader: Send + Sync {
    /// Returns `(watermarks, partial)` for the given user & workspace scope.
    async fn watermarks(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<(Vec<StreamWatermark>, bool)>;
}

/// Original conversation turn hydrated for evidence packets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SourceContextTurn {
    pub conversation_id: String,
    pub sequence_num: i32,
    pub role: String,
    pub speaker: String,
    pub text: String,
    pub is_anchor: bool,
    #[serde(default)]
    pub refs: Vec<SourceRef>,
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
}

/// Reads the authorized original window around evidence anchors. Supply
/// one-based positions, role-prefixed text, the source conversation revision
/// and complete message references in part order. An anchor does not grant access.
#[async_trait]
pub trait SourceContextReader: Send + Sync {
    async fn read_turns(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        sequences: &[i32],
        radius: usize,
    ) -> DomainResult<Vec<SourceContextTurn>>;
}
