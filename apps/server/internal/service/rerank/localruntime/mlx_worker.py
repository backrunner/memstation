#!/usr/bin/env python3
"""Unified managed MLX inference HTTP worker for MemStation on Apple Silicon.

Hosts both causal MLX rerankers (0-2 resident models for single-stage or
two-stage cascade) and MLX embedding models (0-1 resident model) in one
Metal process with interactive-first priority GPU scheduling.

Protocol:
  GET  /health         -> readiness + loaded rerank/embed models, profiles, device metadata
  POST /rerank         -> {"model", "query", "documents", "top_n"}
                          -> {"model", "results": [{"index", "relevance_score"}], "meta": {...}}
  POST /v1/rerank      -> alias of /rerank
  POST /v1/embeddings  -> {"model", "input": str | list[str], "dimensions"?, "input_type"?}
                          -> OpenAI-compatible {"object": "list", "model", "data": [...], "usage": {...}}
  POST /embeddings     -> alias of /v1/embeddings
  POST /admin/load     -> authenticated live model sync for rerank and/or embed models:
                          {"models": [...], "embed_model": "...", "embed_dimensions": 0}

Zero-loss optimizations:
  1. Two-level KV prefix cache + byte-budgeted (256 MB / 128-entry) Query Prefix LRU cache.
  2. Globally optimal 1D DP length-bucketed batching with 8-token alignment,
     right-padding, native causal SDPA, and mx.async_eval pipelining.
  3. Last-layer last-token slicing on BOTH rerankers and causal embedding models
     (skips full-sequence q_proj + o_proj + MLP + norm on the final Transformer layer).
  4. Request-level exact-text deduplication + bounded Document Token-ID LRU cache
     + Rust parallel `encode_batch` tokenization.
  5. Direct 2-row FP32 classifier head for rerankers (skips full vocabulary lm_head).
  6. Fused native Metal `mx.fast.rope` per-row array offsets on the sliced last layer.
  7. Unified priority GPU scheduler: interactive rerank & query embedding preempt
     background bulk document embedding between micro-batches, plus cross-request
     coalescing for queued requests sharing the same model/query or embed parameters.
"""
from __future__ import annotations

import argparse
import asyncio
import contextlib
import gc
import heapq
import hmac
import math
import os
import signal
import threading
import time
from collections import OrderedDict
from concurrent.futures import Future, ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import mlx.core as mx
import mlx.nn as nn
import uvicorn
from mlx_lm import load as mlx_load
from mlx_lm.models.cache import KVCache
from mlx_lm.utils import hf_repo_to_path, load_model as mlx_load_model, load_tokenizer as mlx_load_tokenizer
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.routing import Route

os.environ.setdefault("TOKENIZERS_PARALLELISM", "true")

PAD_ALIGN_TOKENS = 8
DEFAULT_PASS_COST_TOKENS = 150
QUERY_PREFIX_LRU_MAX = 128
QUERY_PREFIX_LRU_MAX_BYTES = 256 * 1024 * 1024
DOC_TOKEN_LRU_MAX = 8192
PRIORITY_INTERACTIVE = 0
PRIORITY_BACKGROUND = 1


@dataclass(frozen=True)
class RerankerProfile:
    """Prompt layout and positive/negative scoring token candidates for a causal MLX reranker.

    All prefixes end BEFORE the separating space so BPE merges (' ' + first_word)
    stay identical to full-string tokenization when splitting prefix vs query/doc.
    """

    name: str
    system_prefix: str
    query_doc_sep: str
    doc_suffix: str
    label_pairs: tuple[tuple[str, str], ...]
    leading_space_query: bool = True
    leading_space_doc: bool = True


@dataclass(frozen=True)
class EmbeddingProfile:
    """Formatting and pooling contract for an MLX embedding model."""

    name: str
    pooling: str  # "last_token" | "mean" | "cls"
    query_prefix: str = ""
    doc_prefix: str = ""
    append_eos: bool = False


PROFILES: dict[str, RerankerProfile] = {
    "qwen3_reranker": RerankerProfile(
        name="qwen3_reranker",
        system_prefix=(
            '<|im_start|>system\nJudge whether the Document meets the requirements based on the Query and the Instruct provided. '
            'Note that the answer can only be "yes" or "no".<|im_end|>\n'
            '<|im_start|>user\n<Instruct>: Given a web search query, retrieve relevant passages that answer the query\n'
            '<Query>:'
        ),
        query_doc_sep="\n<Document>:",
        doc_suffix="<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n",
        label_pairs=(("yes", "no"), ("Yes", "No")),
    ),
    "mxbai_rerank_v2": RerankerProfile(
        name="mxbai_rerank_v2",
        system_prefix=(
            "<|im_start|>system\nYou are Qwen, created by Alibaba Cloud. You are a helpful assistant.<|im_end|>\n"
            "<|im_start|>user\nquery:"
        ),
        query_doc_sep="\ndocument:",
        doc_suffix=(
            "\nYou are a search relevance expert who can determine a ranking of the passages based on how relevant they are to the query. "
            "If the query is very relevant to the passage, please score it as 1, otherwise score it as 0.<|im_end|>\n"
            "<|im_start|>assistant\n"
        ),
        label_pairs=(("1", "0"), ("yes", "no")),
    ),
    "bge_reranker_gemma": RerankerProfile(
        name="bge_reranker_gemma",
        system_prefix=(
            "Given a query A and a passage B, determine whether the passage contains an answer to the query "
            "by providing a prediction of either 'Yes' or 'No'.\nA:"
        ),
        query_doc_sep="\nB:",
        doc_suffix="\nPrediction:",
        label_pairs=(("Yes", "No"), ("yes", "no")),
    ),
    "generic_causal": RerankerProfile(
        name="generic_causal",
        system_prefix=(
            'Judge whether the Document is relevant to the Query. Answer only "yes" or "no".\n'
            "Query:"
        ),
        query_doc_sep="\nDocument:",
        doc_suffix="\nRelevant:",
        label_pairs=(("yes", "no"), ("Yes", "No"), ("true", "false"), ("1", "0")),
    ),
}

EMBEDDING_PROFILES: dict[str, EmbeddingProfile] = {
    "qwen3_embedding": EmbeddingProfile(
        name="qwen3_embedding",
        pooling="last_token",
        query_prefix="Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ",
        doc_prefix="",
        append_eos=True,
    ),
    "e5_causal": EmbeddingProfile(
        name="e5_causal",
        pooling="last_token",
        query_prefix="Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ",
        doc_prefix="",
        append_eos=True,
    ),
    "generic_causal_embed": EmbeddingProfile(
        name="generic_causal_embed",
        pooling="last_token",
        query_prefix="",
        doc_prefix="",
        append_eos=True,
    ),
    "encoder_embed": EmbeddingProfile(
        name="encoder_embed",
        pooling="mean",
        query_prefix="",
        doc_prefix="",
        append_eos=False,
    ),
}

ENCODER_MODEL_TYPES = {
    "bert",
    "xlm-roberta",
    "roberta",
    "modernbert",
    "nomic_bert",
    "jina_bert",
    "mpnet",
    "distilbert",
    "electra",
    "deberta",
    "deberta-v2",
}


def detect_profile(model_id: str, model_args: Any, requested: str = "auto") -> RerankerProfile:
    req = (requested or "auto").strip().lower()
    if req and req != "auto":
        if req not in PROFILES:
            raise ValueError(f"unsupported reranker profile {requested!r}; expected auto or one of {sorted(PROFILES)}")
        return PROFILES[req]

    lower_id = model_id.lower()
    model_type = str(getattr(model_args, "model_type", "") or "").lower()

    if "mxbai-rerank" in lower_id or "mxbai_rerank" in lower_id:
        return PROFILES["mxbai_rerank_v2"]
    if "bge-reranker" in lower_id and ("gemma" in lower_id or "gemma" in model_type):
        return PROFILES["bge_reranker_gemma"]
    if "qwen3" in lower_id or model_type == "qwen3":
        return PROFILES["qwen3_reranker"]
    if "gemma" in model_type:
        return PROFILES["bge_reranker_gemma"]
    return PROFILES["generic_causal"]


def detect_embedding_profile(model_id: str, model_type: str) -> EmbeddingProfile:
    lower_id = model_id.lower()
    mt = (model_type or "").lower()
    if mt in ENCODER_MODEL_TYPES:
        return EMBEDDING_PROFILES["encoder_embed"]
    if "qwen3" in lower_id or mt == "qwen3":
        return EMBEDDING_PROFILES["qwen3_embedding"]
    if "e5-" in lower_id or "e5_" in lower_id:
        return EMBEDDING_PROFILES["e5_causal"]
    return EMBEDDING_PROFILES["generic_causal_embed"]


class TokenIDCache:
    """Thread-safe bounded LRU cache mapping raw text -> token IDs."""

    def __init__(self, max_entries: int = DOC_TOKEN_LRU_MAX):
        self.max_entries = max(64, int(max_entries))
        self._lock = threading.Lock()
        self._data: OrderedDict[str, list[int]] = OrderedDict()

    def get(self, key: str) -> list[int] | None:
        with self._lock:
            val = self._data.get(key)
            if val is not None:
                self._data.move_to_end(key)
            return val

    def put_many(self, pairs: list[tuple[str, list[int]]]) -> None:
        if not pairs:
            return
        with self._lock:
            for key, val in pairs:
                self._data[key] = val
                self._data.move_to_end(key)
            while len(self._data) > self.max_entries:
                self._data.popitem(last=False)

    def clear(self) -> None:
        with self._lock:
            self._data.clear()


def _extract_rust_tokenizer(tokenizer: Any) -> Any | None:
    inner = getattr(tokenizer, "_tokenizer", None)
    if inner is None:
        return None
    rust_tok = getattr(inner, "_tokenizer", None)
    if rust_tok is not None and hasattr(rust_tok, "encode_batch"):
        return rust_tok
    if hasattr(inner, "encode_batch"):
        return inner
    return None


def _batch_encode_texts(tokenizer: Any, rust_tok: Any | None, texts: list[str]) -> list[list[int]]:
    if not texts:
        return []
    if rust_tok is not None and len(texts) >= 4:
        try:
            encodings = rust_tok.encode_batch(texts, add_special_tokens=False)
            return [list(enc.ids) for enc in encodings]
        except Exception:
            pass
    return [list(tokenizer.encode(t, add_special_tokens=False)) for t in texts]


def _build_dp_batches(
    indexed_seqs: list[tuple[int, list[int]]],
    max_batch_docs: int,
    max_batch_tokens: int,
    pass_cost_tokens: int = DEFAULT_PASS_COST_TOKENS,
) -> list[list[tuple[int, list[int]]]]:
    """Globally optimal 1D DP partitioning over sorted sequence lengths."""
    ordered = sorted(indexed_seqs, key=lambda item: len(item[1]))
    n = len(ordered)
    if n == 0:
        return []
    lens = [len(item[1]) for item in ordered]
    max_docs = max(1, max_batch_docs)
    max_tokens = max(256, max_batch_tokens)

    dp = [math.inf] * (n + 1)
    prev = [0] * (n + 1)
    dp[0] = 0.0
    for j in range(1, n + 1):
        aligned_max = ((lens[j - 1] + PAD_ALIGN_TOKENS - 1) // PAD_ALIGN_TOKENS) * PAD_ALIGN_TOKENS
        start_min = max(0, j - max_docs)
        for i in range(j - 1, start_min - 1, -1):
            cnt = j - i
            area = cnt * aligned_max
            if cnt > 1 and area > max_tokens:
                break
            cost = dp[i] + pass_cost_tokens + area
            if cost < dp[j]:
                dp[j] = cost
                prev[j] = i

    batches: list[list[tuple[int, list[int]]]] = []
    cur = n
    while cur > 0:
        i = prev[cur]
        batches.append(ordered[i:cur])
        cur = i
    batches.reverse()
    return batches


class SharedPrefixCache:
    """Read-only KV cache for a shared prompt prefix reused across a batch."""

    __slots__ = ("prefix_k", "prefix_v", "offset")

    def __init__(self, prefix_k: mx.array, prefix_v: mx.array):
        self.prefix_k = prefix_k
        self.prefix_v = prefix_v
        self.offset = int(prefix_k.shape[2])

    def update_and_fetch(self, keys: mx.array, values: mx.array):
        bsz = keys.shape[0]
        pk = mx.broadcast_to(self.prefix_k, (bsz, *self.prefix_k.shape[1:]))
        pv = mx.broadcast_to(self.prefix_v, (bsz, *self.prefix_v.shape[1:]))
        return mx.concatenate([pk, keys], axis=2), mx.concatenate([pv, values], axis=2)


class QueryPrefixKVCache:
    """LRU cache for query prefix KV tensors bounded by both entry count and byte budget."""

    def __init__(self, max_entries: int = QUERY_PREFIX_LRU_MAX, max_bytes: int = QUERY_PREFIX_LRU_MAX_BYTES):
        self.max_entries = max(1, int(max_entries))
        self.max_bytes = max(16 * 1024 * 1024, int(max_bytes))
        self._entries: OrderedDict[str, tuple[list[tuple[mx.array, mx.array]], int]] = OrderedDict()
        self._bytes = 0

    def get(self, key: str) -> list[tuple[mx.array, mx.array]] | None:
        hit = self._entries.get(key)
        if hit is None:
            return None
        self._entries.move_to_end(key)
        return hit[0]

    def put(self, key: str, qkv: list[tuple[mx.array, mx.array]]) -> None:
        size = sum(int(k.nbytes) + int(v.nbytes) for k, v in qkv)
        old = self._entries.pop(key, None)
        if old is not None:
            self._bytes -= old[1]
        self._entries[key] = (qkv, size)
        self._bytes += size
        while len(self._entries) > self.max_entries or (len(self._entries) > 1 and self._bytes > self.max_bytes):
            _, (_, evicted_bytes) = self._entries.popitem(last=False)
            self._bytes -= evicted_bytes

    def clear(self) -> None:
        self._entries.clear()
        self._bytes = 0

    def __len__(self) -> int:
        return len(self._entries)


def _extract_binary_head(model: Any, pos_id: int, neg_id: int) -> mx.array:
    """Extract 2-row FP32 classifier weight [w_pos, w_neg] of shape (2, hidden_size)."""
    if getattr(model.args, "tie_word_embeddings", False):
        layer = model.model.embed_tokens
    else:
        layer = getattr(model, "lm_head", None)
        if layer is None:
            raise ValueError(
                "model declares untied embeddings (tie_word_embeddings=false) but has no lm_head layer; "
                "convert the model with mlx_lm.convert to preserve lm_head.weight"
            )

    idx = mx.array([pos_id, neg_id], dtype=mx.int32)
    if isinstance(layer, (nn.QuantizedEmbedding, nn.QuantizedLinear)):
        w = mx.dequantize(
            layer.weight[idx],
            layer.scales[idx],
            layer.biases[idx] if layer.biases is not None else None,
            group_size=layer.group_size,
            bits=layer.bits,
            mode=layer.mode,
        )
    else:
        w = layer.weight[idx]
    w = w.astype(mx.float32)
    mx.eval(w)
    return w


def _supports_last_layer_slice(model_core: Any) -> bool:
    """Check whether the final Transformer block matches standard RoPE + GQA layout."""
    layers = getattr(model_core, "layers", None)
    if not layers:
        return False
    last = layers[-1]
    attn = getattr(last, "self_attn", None)
    if attn is None:
        return False
    rope = getattr(attn, "rope", None)
    required_layer = ("input_layernorm", "post_attention_layernorm", "mlp")
    required_attn = ("q_proj", "k_proj", "v_proj", "o_proj", "n_heads", "n_kv_heads", "scale")
    if not all(hasattr(last, a) for a in required_layer):
        return False
    if not all(hasattr(attn, a) for a in required_attn):
        return False
    if rope is None or not all(hasattr(rope, a) for a in ("dims", "base", "scale")):
        return False
    # Only enable for standard non-traditional (NeoX) full-dim RoPE (Qwen2/Qwen3/Llama/Gemma).
    if getattr(rope, "traditional", False):
        return False
    return True


def _forward_last_hidden_sliced(
    model_core: Any,
    tokens: mx.array,
    last_pos: mx.array,
    shared_caches: list[SharedPrefixCache] | None,
) -> mx.array:
    """Run layers[:-1] normally, then slice the final Transformer block to only
    compute q_proj, fused per-row RoPE, attention output, o_proj, MLP, and final
    RMSNorm at `last_pos`."""
    bsz = tokens.shape[0]
    h = model_core.embed_tokens(tokens)
    mask = "causal" if tokens.shape[1] > 1 else None
    layers = model_core.layers
    if shared_caches is not None:
        for layer, cache in zip(layers[:-1], shared_caches[:-1]):
            h = layer(h, mask, cache)
        last_cache = shared_caches[-1]
        cache_offset = last_cache.offset
    else:
        for layer in layers[:-1]:
            h = layer(h, mask, None)
        last_cache = None
        cache_offset = 0

    last_layer = layers[-1]
    normed = last_layer.input_layernorm(h)
    attn = last_layer.self_attn
    B, L, _ = normed.shape

    k = attn.k_proj(normed).reshape(B, L, attn.n_kv_heads, -1)
    if hasattr(attn, "k_norm"):
        k = attn.k_norm(k)
    k = k.transpose(0, 2, 1, 3)
    v = attn.v_proj(normed).reshape(B, L, attn.n_kv_heads, -1).transpose(0, 2, 1, 3)
    k = attn.rope(k, offset=cache_offset)
    if last_cache is not None:
        k, v = last_cache.update_and_fetch(k, v)

    row_idx = mx.arange(bsz)
    normed_last = normed[row_idx, last_pos, :][:, None, :]
    h_last = h[row_idx, last_pos, :][:, None, :]
    q_last = attn.q_proj(normed_last).reshape(B, 1, attn.n_heads, -1)
    if hasattr(attn, "q_norm"):
        q_last = attn.q_norm(q_last)
    q_last = q_last.transpose(0, 2, 1, 3)

    rope = attn.rope
    rope_freqs = getattr(rope, "_freqs", None)
    q_last = mx.fast.rope(
        q_last,
        rope.dims,
        traditional=bool(getattr(rope, "traditional", False)),
        base=None if rope_freqs is not None else rope.base,
        scale=rope.scale,
        offset=last_pos + cache_offset,
        freqs=rope_freqs,
    )

    total_k = k.shape[2]
    k_idx = mx.arange(total_k)[None, :]
    max_k = (last_pos + cache_offset)[:, None]
    m_last = (k_idx <= max_k)[:, None, None, :]
    out = mx.fast.scaled_dot_product_attention(q_last, k, v, scale=attn.scale, mask=m_last)
    out = attn.o_proj(out.transpose(0, 2, 1, 3).reshape(B, 1, -1))
    h_last = h_last + out
    h_last = h_last + last_layer.mlp(last_layer.post_attention_layernorm(h_last))
    return model_core.norm(h_last)[:, 0, :]


@dataclass(frozen=True)
class EngineConfig:
    model_id: str
    alias: str
    profile: str = "auto"
    max_batch_docs: int = 64
    max_batch_tokens: int = 16384
    max_doc_tokens: int = 24576
    cache_limit_mb: int = 2048
    use_prefix_cache: bool = True


@dataclass(frozen=True)
class EmbedEngineConfig:
    model_id: str
    default_dimensions: int = 0
    max_batch_docs: int = 64
    max_batch_tokens: int = 16384
    max_doc_tokens: int = 8192
    cache_limit_mb: int = 2048


class MLXRerankEngine:
    def __init__(self, cfg: EngineConfig):
        self.cfg = cfg
        self.cache_limit_bytes = max(256, int(cfg.cache_limit_mb)) * 1024 * 1024
        mx.set_cache_limit(self.cache_limit_bytes)

        t0 = time.perf_counter()
        self.model, self.tokenizer = mlx_load(cfg.model_id)
        self.model.eval()
        self._rust_tok = _extract_rust_tokenizer(self.tokenizer)
        self._doc_tok_lru = TokenIDCache(DOC_TOKEN_LRU_MAX)

        self.profile = detect_profile(cfg.model_id, self.model.args, cfg.profile)
        self.pos_id, self.neg_id = self._resolve_label_tokens(self.profile.label_pairs)
        self.pad_id = (
            int(self.tokenizer.pad_token_id)
            if self.tokenizer.pad_token_id is not None
            else int(self.tokenizer.eos_token_id or 0)
        )
        self.cls_weight = _extract_binary_head(self.model, self.pos_id, self.neg_id)
        self.system_prefix_ids = list(self.tokenizer.encode(self.profile.system_prefix, add_special_tokens=False))
        self.doc_suffix_ids = list(self.tokenizer.encode(self.profile.doc_suffix, add_special_tokens=False))
        self.num_layers = len(self.model.model.layers)
        self.can_slice_last = _supports_last_layer_slice(self.model.model)

        self.static_kv: list[tuple[mx.array, mx.array]] = []
        self._query_kv_lru = QueryPrefixKVCache(QUERY_PREFIX_LRU_MAX, QUERY_PREFIX_LRU_MAX_BYTES)
        if cfg.use_prefix_cache and self.system_prefix_ids:
            self.static_kv = self._prefill_prefix(self.system_prefix_ids)

        # Warm up Metal shaders before reporting healthy.
        prepared = self.prepare("warmup query", ["warmup document one", "warmup document two"])
        self.score_prepared(prepared)
        self._query_kv_lru.clear()
        self._doc_tok_lru.clear()
        self.load_ms = (time.perf_counter() - t0) * 1000.0
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    def _resolve_label_tokens(self, pairs: tuple[tuple[str, str], ...]) -> tuple[int, int]:
        for pos_text, neg_text in pairs:
            pos_ids = self.tokenizer.encode(pos_text, add_special_tokens=False)
            neg_ids = self.tokenizer.encode(neg_text, add_special_tokens=False)
            if len(pos_ids) == 1 and len(neg_ids) == 1 and pos_ids[0] != neg_ids[0]:
                return int(pos_ids[0]), int(neg_ids[0])
        raise ValueError(f"tokenizer for {self.cfg.model_id!r} has no single-token scoring pair in {pairs}")

    def _prefill_prefix(
        self,
        token_ids: list[int],
        base_kv: list[tuple[mx.array, mx.array]] | None = None,
    ) -> list[tuple[mx.array, mx.array]]:
        tokens = mx.array([token_ids], dtype=mx.int32)
        if not base_kv:
            caches = [KVCache() for _ in range(self.num_layers)]
            self.model.model(tokens, cache=caches)
            out = [(c.state[0][:, :, : c.offset, :], c.state[1][:, :, : c.offset, :]) for c in caches]
        else:
            captured: list[tuple[mx.array, mx.array]] = []

            class _CaptureCache(SharedPrefixCache):
                def update_and_fetch(self, keys: mx.array, values: mx.array):
                    ck, cv = super().update_and_fetch(keys, values)
                    captured.append((ck, cv))
                    return ck, cv

            caches = [_CaptureCache(k, v) for k, v in base_kv]
            self.model.model(tokens, cache=caches)
            out = captured
        mx.eval(*[arr for pair in out for arr in pair])
        return out

    def _get_query_kv(self, query_key: str, q_tail_ids: list[int]) -> list[tuple[mx.array, mx.array]]:
        cached = self._query_kv_lru.get(query_key)
        if cached is not None:
            return cached
        qkv = self._prefill_prefix(q_tail_ids, base_kv=self.static_kv)
        self._query_kv_lru.put(query_key, qkv)
        return qkv

    def _forward_last_hidden(
        self,
        tokens: mx.array,
        last_pos: mx.array,
        shared_caches: list[SharedPrefixCache] | None,
    ) -> mx.array:
        bsz = tokens.shape[0]
        if not self.can_slice_last or shared_caches is None:
            hidden = self.model.model(tokens, cache=shared_caches)
            return hidden[mx.arange(bsz), last_pos, :]
        return _forward_last_hidden_sliced(self.model.model, tokens, last_pos, shared_caches)

    def prepare(self, query: str, documents: list[str]) -> dict[str, Any]:
        """CPU-side deduplication, LRU + Rust batch tokenization & DP length-bucketing."""
        if not documents:
            return {
                "count": 0,
                "unique_count": 0,
                "query": query,
                "q_tail_ids": [],
                "prefix_len": 0,
                "unique_seqs": [],
                "batches": [],
                "dup_groups": [],
                "doc_tokens": 0,
            }

        text_to_unique: dict[str, int] = {}
        unique_docs: list[str] = []
        dup_groups: list[list[int]] = []
        for idx, doc in enumerate(documents):
            uid = text_to_unique.get(doc)
            if uid is None:
                uid = len(unique_docs)
                text_to_unique[doc] = uid
                unique_docs.append(doc)
                dup_groups.append([idx])
            else:
                dup_groups[uid].append(idx)

        q_text = (" " + query if self.profile.leading_space_query else query) + self.profile.query_doc_sep
        q_tail_ids = list(self.tokenizer.encode(q_text, add_special_tokens=False))
        prefix_ids = self.system_prefix_ids + q_tail_ids

        doc_ids_all: list[list[int] | None] = [None] * len(unique_docs)
        miss_uids: list[int] = []
        miss_texts: list[str] = []
        for uid, doc in enumerate(unique_docs):
            cached_ids = self._doc_tok_lru.get(doc)
            if cached_ids is not None:
                doc_ids_all[uid] = cached_ids
            else:
                miss_uids.append(uid)
                miss_texts.append((" " + doc) if self.profile.leading_space_doc else doc)

        if miss_texts:
            encoded = _batch_encode_texts(self.tokenizer, self._rust_tok, miss_texts)
            to_cache: list[tuple[str, list[int]]] = []
            for uid, ids in zip(miss_uids, encoded):
                if self.cfg.max_doc_tokens > 0 and len(ids) > self.cfg.max_doc_tokens:
                    ids = ids[: self.cfg.max_doc_tokens]
                doc_ids_all[uid] = ids
                to_cache.append((unique_docs[uid], ids))
            self._doc_tok_lru.put_many(to_cache)

        indexed_seqs: list[tuple[int, list[int]]] = []
        total_doc_tokens = 0
        for uid, doc_ids in enumerate(doc_ids_all):
            assert doc_ids is not None
            if self.cfg.use_prefix_cache:
                seq = doc_ids + self.doc_suffix_ids
            else:
                seq = prefix_ids + doc_ids + self.doc_suffix_ids
            total_doc_tokens += len(seq)
            indexed_seqs.append((uid, seq))

        batches = _build_dp_batches(indexed_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
        return {
            "count": len(documents),
            "unique_count": len(unique_docs),
            "query": query,
            "q_tail_ids": q_tail_ids,
            "prefix_len": len(prefix_ids),
            "unique_seqs": indexed_seqs,
            "batches": batches,
            "dup_groups": dup_groups,
            "doc_tokens": total_doc_tokens,
        }

    def score_prepared(self, prepared: dict[str, Any]) -> tuple[list[float], dict[str, Any]]:
        """GPU-side batched forward pass (must run on the dedicated GPU thread)."""
        t0 = time.perf_counter()
        count = int(prepared["count"])
        if count == 0:
            return [], {"batches": 0, "prefix_tokens": 0, "doc_tokens": 0, "dedup_saved": 0, "gpu_ms": 0.0}

        if self.cfg.use_prefix_cache:
            query_kv = self._get_query_kv(str(prepared["query"]), prepared["q_tail_ids"])
            shared_caches = [SharedPrefixCache(k, v) for k, v in query_kv]
        else:
            shared_caches = None

        batches = prepared["batches"]
        dup_groups: list[list[int]] = prepared["dup_groups"]
        scores = [0.0] * count
        pending: list[tuple[list[tuple[int, list[int]]], mx.array]] = []

        for batch in batches:
            lens = [len(seq) for _, seq in batch]
            raw_max = max(lens)
            max_len = ((raw_max + PAD_ALIGN_TOKENS - 1) // PAD_ALIGN_TOKENS) * PAD_ALIGN_TOKENS
            padded = [seq + [self.pad_id] * (max_len - len(seq)) for _, seq in batch]
            tokens = mx.array(padded, dtype=mx.int32)
            last_pos = mx.array([length - 1 for length in lens], dtype=mx.int32)

            last_h = self._forward_last_hidden(tokens, last_pos, shared_caches).astype(mx.float32)
            logits = last_h @ self.cls_weight.T
            probs = mx.sigmoid(logits[:, 0] - logits[:, 1])
            mx.async_eval(probs)
            pending.append((batch, probs))

        if pending:
            mx.eval(*[probs for _, probs in pending])
            for batch, probs in pending:
                for (uid, _), raw_prob in zip(batch, probs.tolist()):
                    val = float(raw_prob)
                    if not math.isfinite(val):
                        val = 0.0
                    clamped = min(1.0, max(0.0, val))
                    for orig_idx in dup_groups[uid]:
                        scores[orig_idx] = clamped

        shared_caches = None
        if mx.get_cache_memory() > self.cache_limit_bytes:
            mx.clear_cache()

        gpu_ms = (time.perf_counter() - t0) * 1000.0
        return scores, {
            "batches": len(batches),
            "prefix_tokens": int(prepared["prefix_len"]),
            "doc_tokens": int(prepared["doc_tokens"]),
            "dedup_saved": count - int(prepared["unique_count"]),
            "gpu_ms": round(gpu_ms, 2),
        }

    def score_coalesced_same_query(self, prepared_list: list[dict[str, Any]]) -> list[tuple[list[float], dict[str, Any]]]:
        """Score multiple queued requests sharing the exact same query in ONE joint DP pass."""
        if len(prepared_list) == 1:
            return [self.score_prepared(prepared_list[0])]

        t0 = time.perf_counter()
        first = prepared_list[0]
        if self.cfg.use_prefix_cache:
            query_kv = self._get_query_kv(str(first["query"]), first["q_tail_ids"])
            shared_caches = [SharedPrefixCache(k, v) for k, v in query_kv]
        else:
            shared_caches = None

        # Flatten all unique sequences across coalesced requests with (req_idx, uid) tracking.
        flat_seqs: list[tuple[int, list[int]]] = []
        flat_meta: list[tuple[int, int]] = []
        for req_idx, prep in enumerate(prepared_list):
            for uid, seq in prep["unique_seqs"]:
                flat_id = len(flat_seqs)
                flat_seqs.append((flat_id, seq))
                flat_meta.append((req_idx, uid))

        batches = _build_dp_batches(flat_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
        per_req_scores = [[0.0] * int(prep["count"]) for prep in prepared_list]
        pending: list[tuple[list[tuple[int, list[int]]], mx.array]] = []

        for batch in batches:
            lens = [len(seq) for _, seq in batch]
            raw_max = max(lens)
            max_len = ((raw_max + PAD_ALIGN_TOKENS - 1) // PAD_ALIGN_TOKENS) * PAD_ALIGN_TOKENS
            padded = [seq + [self.pad_id] * (max_len - len(seq)) for _, seq in batch]
            tokens = mx.array(padded, dtype=mx.int32)
            last_pos = mx.array([length - 1 for length in lens], dtype=mx.int32)

            last_h = self._forward_last_hidden(tokens, last_pos, shared_caches).astype(mx.float32)
            logits = last_h @ self.cls_weight.T
            probs = mx.sigmoid(logits[:, 0] - logits[:, 1])
            mx.async_eval(probs)
            pending.append((batch, probs))

        if pending:
            mx.eval(*[probs for _, probs in pending])
            for batch, probs in pending:
                for (flat_id, _), raw_prob in zip(batch, probs.tolist()):
                    val = float(raw_prob)
                    if not math.isfinite(val):
                        val = 0.0
                    clamped = min(1.0, max(0.0, val))
                    req_idx, uid = flat_meta[flat_id]
                    for orig_idx in prepared_list[req_idx]["dup_groups"][uid]:
                        per_req_scores[req_idx][orig_idx] = clamped

        shared_caches = None
        if mx.get_cache_memory() > self.cache_limit_bytes:
            mx.clear_cache()

        gpu_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        outputs: list[tuple[list[float], dict[str, Any]]] = []
        for req_idx, prep in enumerate(prepared_list):
            outputs.append(
                (
                    per_req_scores[req_idx],
                    {
                        "batches": len(batches),
                        "coalesced_requests": len(prepared_list),
                        "prefix_tokens": int(prep["prefix_len"]),
                        "doc_tokens": int(prep["doc_tokens"]),
                        "dedup_saved": int(prep["count"]) - int(prep["unique_count"]),
                        "gpu_ms": gpu_ms,
                    },
                )
            )
        return outputs


class MLXEmbeddingEngine:
    """Native Apple Silicon MLX embedding engine supporting causal decoder
    embeddings (Qwen3-Embedding, E5-Mistral, etc. via mlx-lm with strict=False)
    and optional bidirectional encoders via mlx-embeddings."""

    def __init__(self, cfg: EmbedEngineConfig):
        self.cfg = cfg
        self.cache_limit_bytes = max(256, int(cfg.cache_limit_mb)) * 1024 * 1024
        mx.set_cache_limit(self.cache_limit_bytes)

        t0 = time.perf_counter()
        self.backend_kind = "causal"
        self.model: Any = None
        self.tokenizer: Any = None
        self.native_dimensions = 0
        self.can_slice_last = False
        self._encoder_runner: Any = None

        model_path = self._resolve_model_path(cfg.model_id)
        model_type = self._peek_model_type(model_path)
        self.profile = detect_embedding_profile(cfg.model_id, model_type)

        if self.profile.name == "encoder_embed":
            self._init_encoder_backend(cfg.model_id)
        else:
            self._init_causal_backend(model_path)

        self._rust_tok = _extract_rust_tokenizer(self.tokenizer)
        self._tok_lru = TokenIDCache(DOC_TOKEN_LRU_MAX)

        # Warm up Metal shaders and verify output dimensions.
        warm_prep = self.prepare(["warmup embedding text"], input_type="document")
        warm_vecs, _ = self.embed_prepared(warm_prep, dimensions=cfg.default_dimensions)
        if warm_vecs and self.native_dimensions == 0:
            self.native_dimensions = len(warm_vecs[0])
        self._tok_lru.clear()
        self.load_ms = (time.perf_counter() - t0) * 1000.0
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    @staticmethod
    def _resolve_model_path(model_id: str) -> Path:
        p = Path(model_id)
        if p.exists():
            return p
        return hf_repo_to_path(model_id)

    @staticmethod
    def _peek_model_type(model_path: Path) -> str:
        cfg_file = model_path / "config.json"
        if cfg_file.exists():
            try:
                import json

                data = json.loads(cfg_file.read_text(encoding="utf-8"))
                return str(data.get("model_type") or "").lower()
            except Exception:
                return ""
        return ""

    def _init_causal_backend(self, model_path: Path) -> None:
        self.backend_kind = "causal"
        self.model, config = mlx_load_model(model_path, strict=False)
        self.model.eval()
        self.tokenizer = mlx_load_tokenizer(model_path)
        self.native_dimensions = int(
            getattr(self.model.args, "hidden_size", 0) or config.get("hidden_size") or 0
        )
        self.pad_id = (
            int(self.tokenizer.pad_token_id)
            if self.tokenizer.pad_token_id is not None
            else int(self.tokenizer.eos_token_id or 0)
        )
        self.eos_id = int(self.tokenizer.eos_token_id) if self.tokenizer.eos_token_id is not None else None
        self.can_slice_last = _supports_last_layer_slice(self.model.model)

    def _init_encoder_backend(self, model_id: str) -> None:
        self.backend_kind = "encoder"
        try:
            from mlx_embeddings import load as mlx_embed_load  # type: ignore
        except ImportError as exc:
            raise RuntimeError(
                f"encoder embedding model {model_id!r} requires optional package 'mlx-embeddings'; "
                "install mlx-embeddings or use a Qwen3-Embedding MLX model (e.g. mlx-community/Qwen3-Embedding-0.6B-mxfp8)"
            ) from exc
        self.model, self.tokenizer = mlx_embed_load(model_id)
        self.model.eval()
        self.pad_id = (
            int(self.tokenizer.pad_token_id)
            if getattr(self.tokenizer, "pad_token_id", None) is not None
            else 0
        )
        self.eos_id = None

    def effective_dimensions(self, requested: int | None = None) -> int:
        dims = int(requested or 0)
        if dims <= 0:
            dims = int(self.cfg.default_dimensions or 0)
        if dims > 0 and self.native_dimensions > 0:
            return min(dims, self.native_dimensions)
        return dims if dims > 0 else self.native_dimensions

    def _format_text(self, text: str, input_type: str) -> str:
        itype = (input_type or "").strip().lower()
        if itype == "query" and self.profile.query_prefix:
            if not text.startswith("Instruct:"):
                return self.profile.query_prefix + text
        elif itype == "document" and self.profile.doc_prefix:
            return self.profile.doc_prefix + text
        return text

    def prepare(self, texts: list[str], input_type: str = "") -> dict[str, Any]:
        if not texts:
            return {
                "count": 0,
                "unique_count": 0,
                "input_type": input_type,
                "unique_seqs": [],
                "batches": [],
                "dup_groups": [],
                "prompt_tokens": 0,
            }

        formatted = [self._format_text(t, input_type) for t in texts]
        text_to_unique: dict[str, int] = {}
        unique_texts: list[str] = []
        dup_groups: list[list[int]] = []
        for idx, text in enumerate(formatted):
            uid = text_to_unique.get(text)
            if uid is None:
                uid = len(unique_texts)
                text_to_unique[text] = uid
                unique_texts.append(text)
                dup_groups.append([idx])
            else:
                dup_groups[uid].append(idx)

        tok_lists: list[list[int] | None] = [None] * len(unique_texts)
        miss_uids: list[int] = []
        miss_texts: list[str] = []
        for uid, text in enumerate(unique_texts):
            cached = self._tok_lru.get(text)
            if cached is not None:
                tok_lists[uid] = cached
            else:
                miss_uids.append(uid)
                miss_texts.append(text)

        if miss_texts:
            encoded = _batch_encode_texts(self.tokenizer, self._rust_tok, miss_texts)
            to_cache: list[tuple[str, list[int]]] = []
            for uid, ids in zip(miss_uids, encoded):
                if not ids:
                    ids = [self.pad_id]
                if self.cfg.max_doc_tokens > 0 and len(ids) > self.cfg.max_doc_tokens:
                    ids = ids[: self.cfg.max_doc_tokens]
                if self.profile.append_eos and self.eos_id is not None and ids[-1] != self.eos_id:
                    if self.cfg.max_doc_tokens > 0 and len(ids) >= self.cfg.max_doc_tokens:
                        ids = ids[:-1] + [self.eos_id]
                    else:
                        ids = ids + [self.eos_id]
                tok_lists[uid] = ids
                to_cache.append((unique_texts[uid], ids))
            self._tok_lru.put_many(to_cache)

        indexed_seqs: list[tuple[int, list[int]]] = []
        prompt_tokens = 0
        for uid, ids in enumerate(tok_lists):
            assert ids is not None
            indexed_seqs.append((uid, ids))
            prompt_tokens += len(ids) * len(dup_groups[uid])

        batches = _build_dp_batches(indexed_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
        return {
            "count": len(texts),
            "unique_count": len(unique_texts),
            "input_type": input_type,
            "unique_seqs": indexed_seqs,
            "batches": batches,
            "dup_groups": dup_groups,
            "prompt_tokens": prompt_tokens,
        }

    def _embed_batch_tensor(self, batch: list[tuple[int, list[int]]], target_dims: int) -> mx.array:
        lens = [len(seq) for _, seq in batch]
        raw_max = max(lens)
        max_len = ((raw_max + PAD_ALIGN_TOKENS - 1) // PAD_ALIGN_TOKENS) * PAD_ALIGN_TOKENS
        padded = [seq + [self.pad_id] * (max_len - len(seq)) for _, seq in batch]
        tokens = mx.array(padded, dtype=mx.int32)
        last_pos = mx.array([length - 1 for length in lens], dtype=mx.int32)

        if self.backend_kind == "causal":
            if self.can_slice_last:
                pooled = _forward_last_hidden_sliced(self.model.model, tokens, last_pos, None)
            else:
                hidden = self.model.model(tokens)
                pooled = hidden[mx.arange(len(batch)), last_pos, :]
        else:
            attn_mask = (mx.arange(max_len)[None, :] < mx.array(lens, dtype=mx.int32)[:, None]).astype(mx.int32)
            out = self.model(tokens, attention_mask=attn_mask)
            if hasattr(out, "text_embeds") and out.text_embeds is not None:
                pooled = out.text_embeds
            elif isinstance(out, tuple):
                pooled = out[0]
            else:
                pooled = out
            if pooled.ndim == 3:
                mask_f = attn_mask[:, :, None].astype(mx.float32)
                pooled = mx.sum(pooled.astype(mx.float32) * mask_f, axis=1) / mx.maximum(mx.sum(mask_f, axis=1), 1.0)

        vecs = pooled.astype(mx.float32)
        if target_dims > 0 and target_dims < vecs.shape[-1]:
            vecs = vecs[:, :target_dims]
        norms = mx.sqrt(mx.maximum(mx.sum(vecs * vecs, axis=-1, keepdims=True), 1e-24))
        return vecs / norms

    def embed_prepared(
        self,
        prepared: dict[str, Any],
        dimensions: int | None = None,
        should_yield: Any | None = None,
        start_batch_idx: int = 0,
        partial_vectors: list[list[float] | None] | None = None,
    ) -> tuple[list[list[float]] | None, dict[str, Any]]:
        """Run embedding forward pass. When `should_yield` returns True between
        micro-batches, returns `(None, {"next_batch_idx": ..., "partial_vectors": ...})`
        so the priority scheduler can run interactive requests first without stalling."""
        t0 = time.perf_counter()
        count = int(prepared["count"])
        if count == 0:
            return [], {"batches": 0, "prompt_tokens": 0, "dedup_saved": 0, "gpu_ms": 0.0}

        target_dims = self.effective_dimensions(dimensions)
        batches = prepared["batches"]
        dup_groups: list[list[int]] = prepared["dup_groups"]
        vectors: list[list[float] | None] = partial_vectors if partial_vectors is not None else [None] * count

        idx = start_batch_idx
        while idx < len(batches):
            if idx > start_batch_idx and should_yield is not None and should_yield():
                return None, {
                    "yielded": True,
                    "next_batch_idx": idx,
                    "partial_vectors": vectors,
                }
            # Pipeline up to 2 micro-batches unless a yield check is requested.
            window_end = len(batches) if should_yield is None else min(idx + 1, len(batches))
            pending: list[tuple[list[tuple[int, list[int]]], mx.array]] = []
            for b_idx in range(idx, window_end):
                batch = batches[b_idx]
                arr = self._embed_batch_tensor(batch, target_dims)
                mx.async_eval(arr)
                pending.append((batch, arr))
            mx.eval(*[arr for _, arr in pending])
            for batch, arr in pending:
                rows = arr.tolist()
                for (uid, _), vec in zip(batch, rows):
                    for orig_idx in dup_groups[uid]:
                        vectors[orig_idx] = vec
            idx = window_end

        if mx.get_cache_memory() > self.cache_limit_bytes:
            mx.clear_cache()

        gpu_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        final_vectors: list[list[float]] = [v if v is not None else [] for v in vectors]
        return final_vectors, {
            "batches": len(batches),
            "prompt_tokens": int(prepared["prompt_tokens"]),
            "dedup_saved": count - int(prepared["unique_count"]),
            "dimensions": len(final_vectors[0]) if final_vectors else target_dims,
            "gpu_ms": gpu_ms,
        }

    def embed_coalesced(
        self,
        prepared_list: list[dict[str, Any]],
        dimensions: int | None = None,
    ) -> list[tuple[list[list[float]], dict[str, Any]]]:
        """Embed multiple queued requests sharing (model, input_type, dimensions) in one DP pass."""
        if len(prepared_list) == 1:
            vecs, meta = self.embed_prepared(prepared_list[0], dimensions=dimensions)
            assert vecs is not None
            return [(vecs, meta)]

        t0 = time.perf_counter()
        target_dims = self.effective_dimensions(dimensions)
        flat_seqs: list[tuple[int, list[int]]] = []
        flat_meta: list[tuple[int, int]] = []
        for req_idx, prep in enumerate(prepared_list):
            for uid, seq in prep["unique_seqs"]:
                flat_id = len(flat_seqs)
                flat_seqs.append((flat_id, seq))
                flat_meta.append((req_idx, uid))

        batches = _build_dp_batches(flat_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
        per_req_vecs: list[list[list[float]]] = [
            [[] for _ in range(int(prep["count"]))] for prep in prepared_list
        ]
        pending: list[tuple[list[tuple[int, list[int]]], mx.array]] = []
        for batch in batches:
            arr = self._embed_batch_tensor(batch, target_dims)
            mx.async_eval(arr)
            pending.append((batch, arr))
        if pending:
            mx.eval(*[arr for _, arr in pending])
            for batch, arr in pending:
                for (flat_id, _), vec in zip(batch, arr.tolist()):
                    req_idx, uid = flat_meta[flat_id]
                    for orig_idx in prepared_list[req_idx]["dup_groups"][uid]:
                        per_req_vecs[req_idx][orig_idx] = vec

        if mx.get_cache_memory() > self.cache_limit_bytes:
            mx.clear_cache()

        gpu_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        outputs: list[tuple[list[list[float]], dict[str, Any]]] = []
        for req_idx, prep in enumerate(prepared_list):
            vecs = per_req_vecs[req_idx]
            outputs.append(
                (
                    vecs,
                    {
                        "batches": len(batches),
                        "coalesced_requests": len(prepared_list),
                        "prompt_tokens": int(prep["prompt_tokens"]),
                        "dedup_saved": int(prep["count"]) - int(prep["unique_count"]),
                        "dimensions": len(vecs[0]) if vecs else target_dims,
                        "gpu_ms": gpu_ms,
                    },
                )
            )
        return outputs


class EngineHolder:
    """Thread-safe multi-model holder supporting 0-2 resident MLX rerankers
    and 0-1 resident MLX embedding model in one Apple Silicon process."""

    def __init__(
        self,
        defaults: EngineConfig,
        initial_rerank: list[MLXRerankEngine],
        initial_embed: MLXEmbeddingEngine | None = None,
    ):
        self.defaults = defaults
        self.engines: OrderedDict[str, MLXRerankEngine] = OrderedDict()
        self.alias_map: dict[str, str] = {}
        for eng in initial_rerank:
            self.engines[eng.cfg.model_id] = eng
            self.alias_map[eng.cfg.alias] = eng.cfg.model_id
        self.embed_engine: MLXEmbeddingEngine | None = initial_embed
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    def resolve_engine(self, requested: str) -> MLXRerankEngine | None:
        key = (requested or "").strip()
        if key in self.engines:
            return self.engines[key]
        mapped = self.alias_map.get(key)
        if mapped and mapped in self.engines:
            return self.engines[mapped]
        if len(self.engines) == 1:
            return next(iter(self.engines.values()))
        return None

    def resolve_embed_engine(self, requested: str) -> MLXEmbeddingEngine | None:
        eng = self.embed_engine
        if eng is None:
            return None
        key = (requested or "").strip()
        if not key or key == eng.cfg.model_id or key == f"mlx:{eng.cfg.model_id}":
            return eng
        # Single resident embedding engine serves aliases cleanly unless another explicit mlx model was requested.
        return eng

    def primary(self) -> MLXRerankEngine | None:
        if not self.engines:
            return None
        return next(iter(self.engines.values()))

    def sync_models(
        self,
        specs: list[tuple[str, str, str]] | None,
        embed_spec: tuple[str, int] | None = None,
        update_embed: bool = False,
    ) -> dict[str, Any]:
        """Atomically reconcile rerank models (when specs is not None) and/or
        embedding model (when update_embed is True)."""
        t0 = time.perf_counter()
        next_engines = self.engines
        next_aliases = self.alias_map
        newly_loaded_rerank: list[MLXRerankEngine] = []
        removed_rerank: list[MLXRerankEngine] = []

        if specs is not None:
            deduped: list[tuple[str, str, str]] = []
            seen: set[str] = set()
            for model_id, alias, profile in specs:
                mid = model_id.strip()
                if not mid or mid in seen:
                    continue
                seen.add(mid)
                deduped.append((mid, (alias or mid).strip(), (profile or "auto").strip().lower()))
            if len(deduped) > 2:
                raise ValueError("at most two resident MLX reranker models are supported simultaneously")
            next_engines = OrderedDict()
            next_aliases = {}

        next_embed = self.embed_engine
        newly_loaded_embed: MLXEmbeddingEngine | None = None
        removed_embed: MLXEmbeddingEngine | None = None

        try:
            if specs is not None:
                for mid, alias, profile in deduped:
                    existing = self.engines.get(mid)
                    if existing is not None and (profile == "auto" or existing.profile.name == profile):
                        next_engines[mid] = existing
                        next_aliases[alias] = mid
                        next_aliases[existing.cfg.alias] = mid
                        continue
                    cfg = EngineConfig(
                        model_id=mid,
                        alias=alias,
                        profile=profile,
                        max_batch_docs=self.defaults.max_batch_docs,
                        max_batch_tokens=self.defaults.max_batch_tokens,
                        max_doc_tokens=self.defaults.max_doc_tokens,
                        cache_limit_mb=self.defaults.cache_limit_mb,
                        use_prefix_cache=self.defaults.use_prefix_cache,
                    )
                    eng = MLXRerankEngine(cfg)
                    newly_loaded_rerank.append(eng)
                    next_engines[mid] = eng
                    next_aliases[alias] = mid

            if update_embed:
                embed_id = embed_spec[0].strip() if embed_spec else ""
                embed_dims = int(embed_spec[1]) if embed_spec else 0
                if not embed_id:
                    if self.embed_engine is not None:
                        removed_embed = self.embed_engine
                    next_embed = None
                elif (
                    self.embed_engine is not None
                    and self.embed_engine.cfg.model_id == embed_id
                    and self.embed_engine.cfg.default_dimensions == embed_dims
                ):
                    next_embed = self.embed_engine
                else:
                    ecfg = EmbedEngineConfig(
                        model_id=embed_id,
                        default_dimensions=embed_dims,
                        max_batch_docs=self.defaults.max_batch_docs,
                        max_batch_tokens=self.defaults.max_batch_tokens,
                        max_doc_tokens=min(self.defaults.max_doc_tokens, 8192),
                        cache_limit_mb=self.defaults.cache_limit_mb,
                    )
                    newly_loaded_embed = MLXEmbeddingEngine(ecfg)
                    if self.embed_engine is not None:
                        removed_embed = self.embed_engine
                    next_embed = newly_loaded_embed
        except Exception:
            for eng in newly_loaded_rerank:
                del eng
            if newly_loaded_embed is not None:
                del newly_loaded_embed
            gc.collect()
            mx.clear_cache()
            raise

        if specs is not None:
            removed_rerank = [eng for mid, eng in self.engines.items() if mid not in next_engines]
            self.engines = next_engines
            self.alias_map = next_aliases
        if update_embed:
            self.embed_engine = next_embed

        if removed_rerank or removed_embed is not None:
            for eng in removed_rerank:
                eng._query_kv_lru.clear()
                eng._doc_tok_lru.clear()
            if removed_embed is not None:
                removed_embed._tok_lru.clear()
            del removed_rerank
            del removed_embed
            gc.collect()
            mx.clear_cache()

        prim = self.primary()
        emb = self.embed_engine
        profiles = {mid: eng.profile.name for mid, eng in self.engines.items()}
        return {
            "status": "ok",
            "model": prim.cfg.model_id if prim else "",
            "alias": prim.cfg.alias if prim else (emb.cfg.model_id if emb else ""),
            "models": list(self.engines.keys()),
            "profile": prim.profile.name if prim else "",
            "profiles": profiles,
            "embed_model": emb.cfg.model_id if emb else "",
            "embed_dimensions": emb.effective_dimensions() if emb else 0,
            "embed_profile": emb.profile.name if emb else "",
            "device": self.device_name,
            "load_ms": round((time.perf_counter() - t0) * 1000.0, 1),
        }


@dataclass(order=True)
class _GPUJob:
    priority: int
    seq: int
    kind: str = field(compare=False)
    coalesce_key: tuple[Any, ...] | None = field(compare=False)
    payload: Any = field(compare=False)
    future: Future = field(compare=False)


class PriorityGPUScheduler:
    """Single-Metal-queue priority scheduler with:
    1. Interactive preemption: Priority 0 (rerank, query embed, admin) runs ahead
       of Priority 1 (background bulk doc embedding) even between micro-batches.
    2. Cross-request coalescing: queued rerank jobs for the same (model, query)
       or embed jobs for the same (model, input_type, dimensions) execute jointly."""

    def __init__(self) -> None:
        self._cond = threading.Condition()
        self._heap: list[_GPUJob] = []
        self._seq = 0
        self._closed = False
        self._thread = threading.Thread(target=self._run_loop, name="mlx-gpu-sched", daemon=True)
        self._thread.start()

    def submit(
        self,
        priority: int,
        kind: str,
        payload: Any,
        coalesce_key: tuple[Any, ...] | None = None,
    ) -> Future:
        fut: Future = Future()
        with self._cond:
            if self._closed:
                fut.set_exception(RuntimeError("MLX GPU scheduler is shut down"))
                return fut
            self._seq += 1
            heapq.heappush(self._heap, _GPUJob(priority, self._seq, kind, coalesce_key, payload, fut))
            self._cond.notify()
        return fut

    def _has_interactive_waiting(self) -> bool:
        with self._cond:
            return bool(self._heap and self._heap[0].priority == PRIORITY_INTERACTIVE)

    def _drain_matching(self, kind: str, priority: int, coalesce_key: tuple[Any, ...] | None, max_extra: int = 7) -> list[_GPUJob]:
        if coalesce_key is None:
            return []
        matched: list[_GPUJob] = []
        remaining: list[_GPUJob] = []
        with self._cond:
            while self._heap:
                item = heapq.heappop(self._heap)
                if (
                    len(matched) < max_extra
                    and item.kind == kind
                    and item.priority == priority
                    and item.coalesce_key == coalesce_key
                    and not item.future.cancelled()
                ):
                    matched.append(item)
                else:
                    remaining.append(item)
            for item in remaining:
                heapq.heappush(self._heap, item)
        return matched

    def _run_loop(self) -> None:
        while True:
            with self._cond:
                while not self._heap and not self._closed:
                    self._cond.wait()
                if self._closed and not self._heap:
                    return
                job = heapq.heappop(self._heap)

            if job.future.cancelled():
                continue

            try:
                if job.kind == "callable":
                    result = job.payload()
                    job.future.set_result(result)
                elif job.kind == "rerank":
                    peers = self._drain_matching("rerank", job.priority, job.coalesce_key)
                    all_jobs = [job] + peers
                    eng: MLXRerankEngine = job.payload[0]
                    prepared_list = [j.payload[1] for j in all_jobs]
                    outputs = eng.score_coalesced_same_query(prepared_list)
                    for j, out in zip(all_jobs, outputs):
                        if not j.future.cancelled():
                            j.future.set_result(out)
                elif job.kind == "embed":
                    eng_e, prep, dims, next_idx, partial = job.payload
                    if next_idx == 0 and job.coalesce_key is not None and job.priority == PRIORITY_INTERACTIVE:
                        peers = self._drain_matching("embed", job.priority, job.coalesce_key)
                        if peers:
                            all_jobs = [job] + peers
                            outputs = eng_e.embed_coalesced([j.payload[1] for j in all_jobs], dimensions=dims)
                            for j, out in zip(all_jobs, outputs):
                                if not j.future.cancelled():
                                    j.future.set_result(out)
                            continue
                    should_yield = self._has_interactive_waiting if job.priority == PRIORITY_BACKGROUND else None
                    vecs, meta = eng_e.embed_prepared(
                        prep,
                        dimensions=dims,
                        should_yield=should_yield,
                        start_batch_idx=next_idx,
                        partial_vectors=partial,
                    )
                    if vecs is None and meta.get("yielded"):
                        # Re-enqueue continuation with original sequence so interactive jobs run immediately.
                        with self._cond:
                            heapq.heappush(
                                self._heap,
                                _GPUJob(
                                    job.priority,
                                    job.seq,
                                    "embed",
                                    None,
                                    (eng_e, prep, dims, int(meta["next_batch_idx"]), meta["partial_vectors"]),
                                    job.future,
                                ),
                            )
                            self._cond.notify()
                        continue
                    job.future.set_result((vecs, meta))
                else:
                    raise RuntimeError(f"unknown GPU job kind {job.kind!r}")
            except Exception as exc:
                if not job.future.done():
                    job.future.set_exception(exc)

    def shutdown(self) -> None:
        with self._cond:
            self._closed = True
            self._cond.notify_all()
        self._thread.join(timeout=2.0)


def _authorized(request: Request, expected_key: str) -> bool:
    if not expected_key:
        return True
    header = request.headers.get("authorization", "")
    prefix = "Bearer "
    if not header.startswith(prefix):
        return False
    token = header[len(prefix) :].strip()
    return hmac.compare_digest(token, expected_key)


def build_app(holder: EngineHolder, api_key: str = "") -> Starlette:
    tok_pool = ThreadPoolExecutor(max_workers=4, thread_name_prefix="mlx-tok")
    gpu_sched = PriorityGPUScheduler()

    async def health(_: Request) -> JSONResponse:
        prim = holder.primary()
        emb = holder.embed_engine
        if prim is None and emb is None:
            return JSONResponse(
                {
                    "status": "idle",
                    "backend": "mlx",
                    "model": "",
                    "models": [],
                    "embed_model": "",
                    "embed_dimensions": 0,
                    "embed_profile": "",
                    "alias": "",
                    "profile": "",
                    "profiles": {},
                    "device": holder.device_name,
                }
            )
        return JSONResponse(
            {
                "status": "ok",
                "backend": "mlx",
                "model": prim.cfg.model_id if prim else "",
                "models": list(holder.engines.keys()),
                "embed_model": emb.cfg.model_id if emb else "",
                "embed_dimensions": emb.effective_dimensions() if emb else 0,
                "embed_profile": emb.profile.name if emb else "",
                "alias": prim.cfg.alias if prim else (emb.cfg.model_id if emb else ""),
                "profile": prim.profile.name if prim else "",
                "profiles": {mid: eng.profile.name for mid, eng in holder.engines.items()},
                "device": holder.device_name,
                "prefix_cache": prim.cfg.use_prefix_cache if prim else False,
                "max_batch_docs": holder.defaults.max_batch_docs,
                "max_batch_tokens": holder.defaults.max_batch_tokens,
            }
        )

    async def admin_load_endpoint(request: Request) -> JSONResponse:
        if not _authorized(request, api_key):
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        try:
            body = await request.json()
        except Exception:
            return JSONResponse({"error": "invalid json payload"}, status_code=400)
        if not isinstance(body, dict):
            return JSONResponse({"error": "request body must be an object"}, status_code=400)

        profile = str(body.get("profile") or "auto").strip()
        specs: list[tuple[str, str, str]] | None = None
        if "models" in body or "model" in body:
            specs = []
            raw_models = body.get("models")
            if isinstance(raw_models, list):
                for item in raw_models:
                    if isinstance(item, dict):
                        mid = str(item.get("model") or "").strip()
                        alias = str(item.get("alias") or mid).strip()
                        prof = str(item.get("profile") or profile).strip()
                        if mid:
                            specs.append((mid, alias, prof))
                    else:
                        mid = str(item or "").strip()
                        if mid:
                            specs.append((mid, mid, profile))
            elif body.get("model"):
                mid = str(body.get("model") or "").strip()
                alias = str(body.get("alias") or mid).strip()
                if mid:
                    specs.append((mid, alias, profile))

        update_embed = "embed_model" in body
        embed_spec: tuple[str, int] | None = None
        if update_embed:
            emid = str(body.get("embed_model") or "").strip()
            edims = int(body.get("embed_dimensions") or 0)
            embed_spec = (emid, edims)

        if specs is None and not update_embed:
            return JSONResponse({"error": "model, models, or embed_model is required"}, status_code=400)

        fut = gpu_sched.submit(
            PRIORITY_INTERACTIVE,
            "callable",
            lambda: holder.sync_models(specs, embed_spec=embed_spec, update_embed=update_embed),
        )
        try:
            info = await asyncio.wrap_future(fut)
            return JSONResponse(info)
        except Exception as exc:
            return JSONResponse({"error": str(exc)}, status_code=400)

    async def rerank_endpoint(request: Request) -> JSONResponse:
        if not _authorized(request, api_key):
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        try:
            body = await request.json()
        except Exception:
            return JSONResponse({"error": "invalid json payload"}, status_code=400)
        if not isinstance(body, dict):
            return JSONResponse({"error": "request body must be an object"}, status_code=400)

        requested_model = str(body.get("model") or "").strip()
        eng = holder.resolve_engine(requested_model)
        if eng is None:
            return JSONResponse(
                {"error": f"requested MLX reranker model {requested_model!r} is not loaded"},
                status_code=503,
            )

        query = str(body.get("query") or "").strip()
        documents = body.get("documents")
        if not isinstance(documents, list):
            return JSONResponse({"error": "documents must be a list"}, status_code=400)
        docs = [str(item) for item in documents]

        raw_top_n = body.get("top_n")
        if raw_top_n is None:
            top_n = len(docs)
        else:
            try:
                top_n = int(raw_top_n)
            except (TypeError, ValueError):
                return JSONResponse({"error": "top_n must be an integer"}, status_code=400)
            if top_n <= 0 or top_n > len(docs):
                top_n = len(docs)

        loop = asyncio.get_running_loop()
        prepared = await loop.run_in_executor(tok_pool, eng.prepare, query, docs)
        fut = gpu_sched.submit(
            PRIORITY_INTERACTIVE,
            "rerank",
            (eng, prepared),
            coalesce_key=(eng.cfg.model_id, query),
        )
        scores, meta = await asyncio.wrap_future(fut)
        ranked = sorted(range(len(scores)), key=lambda i: (-scores[i], i))[:top_n]
        results = [{"index": i, "relevance_score": scores[i]} for i in ranked]
        return JSONResponse({"model": eng.cfg.alias, "results": results, "meta": meta})

    async def embeddings_endpoint(request: Request) -> JSONResponse:
        if not _authorized(request, api_key):
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        try:
            body = await request.json()
        except Exception:
            return JSONResponse({"error": "invalid json payload"}, status_code=400)
        if not isinstance(body, dict):
            return JSONResponse({"error": "request body must be an object"}, status_code=400)

        requested_model = str(body.get("model") or "").strip()
        eng = holder.resolve_embed_engine(requested_model)
        if eng is None:
            return JSONResponse(
                {"error": f"requested MLX embedding model {requested_model!r} is not loaded"},
                status_code=503,
            )

        raw_input = body.get("input")
        if isinstance(raw_input, str):
            texts = [raw_input]
        elif isinstance(raw_input, list):
            texts = [str(item) for item in raw_input]
        else:
            return JSONResponse({"error": "input must be a string or list of strings"}, status_code=400)

        raw_dims = body.get("dimensions")
        dimensions: int | None = None
        if raw_dims is not None:
            try:
                dimensions = int(raw_dims)
            except (TypeError, ValueError):
                return JSONResponse({"error": "dimensions must be an integer"}, status_code=400)
            if dimensions < 0:
                return JSONResponse({"error": "dimensions must be non-negative"}, status_code=400)

        input_type = str(body.get("input_type") or "").strip().lower()
        priority = (
            PRIORITY_INTERACTIVE
            if input_type == "query" or (input_type != "document" and len(texts) <= 2)
            else PRIORITY_BACKGROUND
        )

        loop = asyncio.get_running_loop()
        prepared = await loop.run_in_executor(tok_pool, eng.prepare, texts, input_type)
        fut = gpu_sched.submit(
            priority,
            "embed",
            (eng, prepared, dimensions, 0, None),
            coalesce_key=(eng.cfg.model_id, input_type, eng.effective_dimensions(dimensions))
            if priority == PRIORITY_INTERACTIVE
            else None,
        )
        vectors, meta = await asyncio.wrap_future(fut)
        data = [{"object": "embedding", "index": i, "embedding": vec} for i, vec in enumerate(vectors)]
        prompt_tokens = int(meta.get("prompt_tokens", 0))
        return JSONResponse(
            {
                "object": "list",
                "model": eng.cfg.model_id,
                "data": data,
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "total_tokens": prompt_tokens,
                },
                "meta": meta,
            }
        )

    @contextlib.asynccontextmanager
    async def lifespan(_app: Starlette):
        try:
            yield
        finally:
            gpu_sched.shutdown()
            tok_pool.shutdown(wait=False, cancel_futures=True)

    return Starlette(
        routes=[
            Route("/health", health, methods=["GET"]),
            Route("/admin/load", admin_load_endpoint, methods=["POST"]),
            Route("/rerank", rerank_endpoint, methods=["POST"]),
            Route("/v1/rerank", rerank_endpoint, methods=["POST"]),
            Route("/embeddings", embeddings_endpoint, methods=["POST"]),
            Route("/v1/embeddings", embeddings_endpoint, methods=["POST"]),
        ],
        lifespan=lifespan,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description="MemStation unified managed MLX inference worker")
    parser.add_argument("--model", default="", help="Optional primary MLX reranker Hugging Face repo ID or local dir")
    parser.add_argument("--extra-model", action="append", default=[], help="Optional additional resident MLX reranker")
    parser.add_argument("--embed-model", default="", help="Optional MLX embedding Hugging Face repo ID or local dir")
    parser.add_argument("--embed-dimensions", type=int, default=0, help="Optional Matryoshka truncation dimensions (0=native)")
    parser.add_argument("--alias", default="local-ranker", help="Primary model alias exposed in responses")
    parser.add_argument("--profile", default="auto", help="Reranker prompt profile: auto, qwen3_reranker, mxbai_rerank_v2, bge_reranker_gemma, generic_causal")
    parser.add_argument("--host", default="127.0.0.1", help="Bind host (loopback recommended)")
    parser.add_argument("--port", type=int, default=18082, help="Bind port")
    parser.add_argument("--max-batch-docs", type=int, default=64)
    parser.add_argument("--max-batch-tokens", type=int, default=16384)
    parser.add_argument("--max-doc-tokens", type=int, default=24576)
    parser.add_argument("--cache-limit-mb", type=int, default=2048)
    parser.add_argument("--no-prefix-cache", action="store_true")
    args = parser.parse_args()

    rerank_primary = args.model.strip()
    embed_model = args.embed_model.strip()
    if not rerank_primary and not embed_model:
        parser.error("at least one of --model or --embed-model is required")

    api_key = os.environ.get("MEMSTATION_RERANK_API_KEY", "").strip()
    primary_cfg = EngineConfig(
        model_id=rerank_primary,
        alias=args.alias,
        profile=args.profile,
        max_batch_docs=max(1, args.max_batch_docs),
        max_batch_tokens=max(256, args.max_batch_tokens),
        max_doc_tokens=max(256, args.max_doc_tokens),
        cache_limit_mb=max(256, args.cache_limit_mb),
        use_prefix_cache=not args.no_prefix_cache,
    )
    engines: list[MLXRerankEngine] = []
    seen: set[str] = set()
    if rerank_primary:
        engines.append(MLXRerankEngine(primary_cfg))
        seen.add(rerank_primary)
    for extra in args.extra_model:
        extra = extra.strip()
        if not extra or extra in seen:
            continue
        seen.add(extra)
        extra_cfg = EngineConfig(
            model_id=extra,
            alias=extra,
            profile="auto",
            max_batch_docs=primary_cfg.max_batch_docs,
            max_batch_tokens=primary_cfg.max_batch_tokens,
            max_doc_tokens=primary_cfg.max_doc_tokens,
            cache_limit_mb=primary_cfg.cache_limit_mb,
            use_prefix_cache=primary_cfg.use_prefix_cache,
        )
        engines.append(MLXRerankEngine(extra_cfg))

    embed_engine: MLXEmbeddingEngine | None = None
    if embed_model:
        embed_engine = MLXEmbeddingEngine(
            EmbedEngineConfig(
                model_id=embed_model,
                default_dimensions=max(0, args.embed_dimensions),
                max_batch_docs=primary_cfg.max_batch_docs,
                max_batch_tokens=primary_cfg.max_batch_tokens,
                max_doc_tokens=min(primary_cfg.max_doc_tokens, 8192),
                cache_limit_mb=primary_cfg.cache_limit_mb,
            )
        )

    loaded_desc = ",".join(f"{e.cfg.model_id}({e.profile.name})" for e in engines)
    embed_desc = (
        f"{embed_engine.cfg.model_id}({embed_engine.profile.name},{embed_engine.effective_dimensions()}d)"
        if embed_engine
        else "none"
    )
    total_load_ms = sum(e.load_ms for e in engines) + (embed_engine.load_ms if embed_engine else 0.0)
    dev_name = engines[0].device_name if engines else (embed_engine.device_name if embed_engine else "apple-silicon")
    print(
        f"mlx-worker ready rerank=[{loaded_desc}] embed={embed_desc} device={dev_name} "
        f"load_ms={total_load_ms:.1f} prefix_cache={primary_cfg.use_prefix_cache} "
        f"max_batch_docs={primary_cfg.max_batch_docs} max_batch_tokens={primary_cfg.max_batch_tokens}",
        flush=True,
    )

    holder = EngineHolder(primary_cfg, engines, initial_embed=embed_engine)
    app = build_app(holder, api_key=api_key)
    config = uvicorn.Config(app, host=args.host, port=args.port, log_level="warning", access_log=False)
    server = uvicorn.Server(config)

    def _handle_signal(_signum: int, _frame: Any) -> None:
        server.should_exit = True

    signal.signal(signal.SIGTERM, _handle_signal)
    signal.signal(signal.SIGINT, _handle_signal)
    server.run()


if __name__ == "__main__":
    main()
