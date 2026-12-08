//! Exact prompt layout profiles for causal rerankers and causal embedding models.
//!
//! All reranker prefixes end BEFORE the separating space so BPE merges (`' ' + first_word`)
//! stay identical to full-string tokenization when splitting prefix vs query/doc.

use crate::error::{MetalError, Result};

/// Prompt layout and positive/negative scoring label pairs for a causal reranker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RerankerProfile {
    pub name: &'static str,
    pub system_prefix: &'static str,
    pub query_doc_sep: &'static str,
    pub doc_suffix: &'static str,
    pub label_pairs: &'static [(&'static str, &'static str)],
    pub leading_space_query: bool,
    pub leading_space_doc: bool,
    /// When `true`, sequences are ordered `System -> Document -> Query -> Suffix`
    /// so document KV tensors are query-independent and reusable across queries.
    /// ONLY enable for explicitly fine-tuned Document-First models — never zero-shot
    /// on stock Query-First checkpoints.
    pub doc_first: bool,
}

/// Pooling strategy for an embedding model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolingMode {
    LastToken,
    Mean,
    Cls,
}

/// Formatting and pooling contract for a causal embedding model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingProfile {
    pub name: &'static str,
    pub pooling: PoolingMode,
    pub query_prefix: &'static str,
    pub doc_prefix: &'static str,
    pub append_eos: bool,
}

pub const QWEN3_RERANKER_PROFILE: RerankerProfile = RerankerProfile {
    name: "qwen3_reranker",
    system_prefix: "<|im_start|>system\nJudge whether the Document meets the requirements based on the Query and the Instruct provided. Note that the answer can only be \"yes\" or \"no\".<|im_end|>\n<|im_start|>user\n<Instruct>: Given a web search query, retrieve relevant passages that answer the query\n<Query>:",
    query_doc_sep: "\n<Document>:",
    doc_suffix: "<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n",
    label_pairs: &[("yes", "no"), ("Yes", "No")],
    leading_space_query: true,
    leading_space_doc: true,
    doc_first: false,
};

/// Document-First Qwen3 reranker profile for dedicated Doc-First fine-tuned / LoRA
/// weights (e.g. MarginKV-docfirst). Places `<Document>:` immediately after the static
/// system prompt so document KV prefixes can be quantized (INT8 g64) and cached in
/// bounded RAM + NVMe across queries.
pub const QWEN3_RERANKER_DOCFIRST_PROFILE: RerankerProfile = RerankerProfile {
    name: "qwen3_reranker_docfirst",
    system_prefix: "<|im_start|>system\nJudge whether the Document meets the requirements based on the Query and the Instruct provided. Note that the answer can only be \"yes\" or \"no\".<|im_end|>\n<|im_start|>user\n<Instruct>: Given a web search query, retrieve relevant passages that answer the query\n<Document>:",
    query_doc_sep: "\n<Query>:",
    doc_suffix: "<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n",
    label_pairs: &[("yes", "no"), ("Yes", "No")],
    leading_space_query: true,
    leading_space_doc: true,
    doc_first: true,
};

pub const MXBAI_RERANK_V2_PROFILE: RerankerProfile = RerankerProfile {
    name: "mxbai_rerank_v2",
    system_prefix: "<|im_start|>system\nYou are Qwen, created by Alibaba Cloud. You are a helpful assistant.<|im_end|>\n<|im_start|>user\nquery:",
    query_doc_sep: "\ndocument:",
    doc_suffix: "\nYou are a search relevance expert who can determine a ranking of the passages based on how relevant they are to the query. If the query is very relevant to the passage, please score it as 1, otherwise score it as 0.<|im_end|>\n<|im_start|>assistant\n",
    label_pairs: &[("1", "0"), ("yes", "no")],
    leading_space_query: true,
    leading_space_doc: true,
    doc_first: false,
};

pub const BGE_RERANKER_GEMMA_PROFILE: RerankerProfile = RerankerProfile {
    name: "bge_reranker_gemma",
    system_prefix: "Given a query A and a passage B, determine whether the passage contains an answer to the query by providing a prediction of either 'Yes' or 'No'.\nA:",
    query_doc_sep: "\nB:",
    doc_suffix: "\nPrediction:",
    label_pairs: &[("Yes", "No"), ("yes", "no")],
    leading_space_query: true,
    leading_space_doc: true,
    doc_first: false,
};

pub const GENERIC_CAUSAL_PROFILE: RerankerProfile = RerankerProfile {
    name: "generic_causal",
    system_prefix: "Judge whether the Document is relevant to the Query. Answer only \"yes\" or \"no\".\nQuery:",
    query_doc_sep: "\nDocument:",
    doc_suffix: "\nRelevant:",
    label_pairs: &[("yes", "no"), ("Yes", "No"), ("true", "false"), ("1", "0")],
    leading_space_query: true,
    leading_space_doc: true,
    doc_first: false,
};

pub const QWEN3_EMBEDDING_PROFILE: EmbeddingProfile = EmbeddingProfile {
    name: "qwen3_embedding",
    pooling: PoolingMode::LastToken,
    query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ",
    doc_prefix: "",
    append_eos: true,
};

pub const E5_CAUSAL_PROFILE: EmbeddingProfile = EmbeddingProfile {
    name: "e5_causal",
    pooling: PoolingMode::LastToken,
    query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ",
    doc_prefix: "",
    append_eos: true,
};

pub const GENERIC_CAUSAL_EMBED_PROFILE: EmbeddingProfile = EmbeddingProfile {
    name: "generic_causal_embed",
    pooling: PoolingMode::LastToken,
    query_prefix: "",
    doc_prefix: "",
    append_eos: true,
};

/// Detect the appropriate reranker prompt profile from explicit override, model ID, or `model_type`.
pub fn detect_reranker_profile(
    model_id: &str,
    model_type: &str,
    requested: &str,
) -> Result<RerankerProfile> {
    let req = requested.trim().to_ascii_lowercase();
    if !req.is_empty() && req != "auto" {
        return match req.as_str() {
            "qwen3_reranker" => Ok(QWEN3_RERANKER_PROFILE),
            "qwen3_reranker_docfirst" => Ok(QWEN3_RERANKER_DOCFIRST_PROFILE),
            "mxbai_rerank_v2" => Ok(MXBAI_RERANK_V2_PROFILE),
            "bge_reranker_gemma" => Ok(BGE_RERANKER_GEMMA_PROFILE),
            "generic_causal" => Ok(GENERIC_CAUSAL_PROFILE),
            _ => Err(MetalError::InvalidConfig(format!(
                "unsupported reranker profile {requested:?}; expected auto, qwen3_reranker, qwen3_reranker_docfirst, mxbai_rerank_v2, bge_reranker_gemma, or generic_causal"
            ))),
        };
    }

    let lower_id = model_id.to_ascii_lowercase();
    let mt = model_type.trim().to_ascii_lowercase();

    if (lower_id.contains("docfirst") || lower_id.contains("doc-first"))
        && (lower_id.contains("qwen3") || mt == "qwen3")
    {
        return Ok(QWEN3_RERANKER_DOCFIRST_PROFILE);
    }

    if lower_id.contains("mxbai-rerank") || lower_id.contains("mxbai_rerank") {
        return Ok(MXBAI_RERANK_V2_PROFILE);
    }
    if lower_id.contains("bge-reranker") && (lower_id.contains("gemma") || mt.contains("gemma")) {
        return Ok(BGE_RERANKER_GEMMA_PROFILE);
    }
    if lower_id.contains("qwen3") || mt == "qwen3" {
        return Ok(QWEN3_RERANKER_PROFILE);
    }
    if mt.contains("gemma") {
        return Ok(BGE_RERANKER_GEMMA_PROFILE);
    }
    Ok(GENERIC_CAUSAL_PROFILE)
}

/// Detect the appropriate causal embedding profile from model ID and `model_type`.
pub fn detect_embedding_profile(model_id: &str, model_type: &str) -> EmbeddingProfile {
    let lower_id = model_id.to_ascii_lowercase();
    let mt = model_type.trim().to_ascii_lowercase();

    if lower_id.contains("qwen3") || mt == "qwen3" {
        return QWEN3_EMBEDDING_PROFILE;
    }
    if lower_id.contains("e5-") || lower_id.contains("e5_") {
        return E5_CAUSAL_PROFILE;
    }
    GENERIC_CAUSAL_EMBED_PROFILE
}
