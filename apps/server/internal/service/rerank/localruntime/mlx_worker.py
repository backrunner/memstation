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
  POST /rerank/cascade -> single-call two-stage MLX cascade:
                          {"stage1_model", "stage2_model", "query", "documents", "document_ids"?, "promote_k"}
                          -> {"stage1_model", "stage2_model", "stage1_results", "stage2_results", "meta"}
  POST /v1/rerank/cascade -> alias of /rerank/cascade
  POST /rerank/prepare -> non-blocking speculative query prefix KV cache warmup:
                          {"query", "models": [...]} -> 202 Accepted
  POST /v1/rerank/prepare -> alias of /rerank/prepare
  POST /v1/embeddings  -> {"model", "input": str | list[str], "dimensions"?, "input_type"?}
                          -> OpenAI-compatible {"object": "list", "model", "data": [...], "usage": {...}}
  POST /embeddings     -> alias of /v1/embeddings
  POST /admin/load     -> authenticated live model sync for rerank and/or embed models:
                          {"models": [...], "embed_model": "...", "embed_dimensions": 0}

Zero-loss / high-fidelity optimizations:
  1. Two-level KV prefix cache + thread-safe byte-budgeted (256 MB / 128-entry) Query Prefix LRU
     + non-blocking speculative /rerank/prepare prewarm overlapped with DB/entity recall.
  2. Automatic Metal 4 NAX W8A8 (INT8 x INT8 -> INT32 -> BF16, L2-swizzled 64x128 tiles) with
     exact full-row orthogonal Hadamard/DHT rotation (H = H^T, H @ H = I), fused SIMD
     Add+RMSNorm+Rot+Q8 / SDPA-Unpack+Rot+Q8 / SwiGLU+Rot+Q8 / RoPE-LUT Q/KV pack kernels,
     and shared-weight W8A16 prefix prefill + final-layer tail on Apple Silicon NAX GPUs (M5+).
     Automatically falls back to Packed Varlen Linear/MLP + 3-kernel Metal Gather/RoPE/PrefixPack
     + Apple Steel FlashAttention SDPA on earlier Apple Silicon GPUs (M1-M4).
  3. Last-layer last-token slicing on BOTH rerankers and causal embedding models
     (skips full-sequence q_proj + o_proj + MLP + norm on the final Transformer layer).
  4. Request-level exact-text deduplication + shared bounded Document Token-ID LRU cache
     across co-resident models sharing a tokenizer + Rust parallel `encode_batch` tokenization.
  5. Direct 2-row FP32 classifier head for rerankers (skips full vocabulary lm_head).
  6. Single-call native /rerank/cascade eliminating second HTTP/JSON round-trip and re-tokenization.
  7. 3-tier unified priority GPU scheduler (interactive > speculative prewarm > background bulk embed)
     with micro-batch preemption and cross-request coalescing.
"""
from __future__ import annotations

import argparse
import asyncio
import contextlib
import gc
import hashlib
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
ATTN_PAD_ALIGN_TOKENS = 4
DEFAULT_PASS_COST_TOKENS = 150
ATTN_BUCKET_PASS_COST_TOKENS = 600
PACK_MAX_TOKENS = 4096
QUERY_PREFIX_LRU_MAX = 128
QUERY_PREFIX_LRU_MAX_BYTES = 256 * 1024 * 1024
DOC_TOKEN_LRU_MAX = 8192
PRIORITY_INTERACTIVE = 0
PRIORITY_PREWARM = 1
PRIORITY_BACKGROUND = 2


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


def _tokenizer_fingerprint(tokenizer: Any) -> str:
    """Compute a fast deterministic identity fingerprint for tokenizer cache sharing."""
    probes = (
        "Hello, world! MemStation 2026.",
        " document passage with leading space",
        "中文检索与长期记忆测试",
        "<|im_start|>user\n<Query>: test\n<Document>: passage<|im_end|>",
    )
    h = hashlib.sha256()
    h.update(f"pad={getattr(tokenizer, 'pad_token_id', None)};eos={getattr(tokenizer, 'eos_token_id', None)};bos={getattr(tokenizer, 'bos_token_id', None)};".encode("utf-8"))
    for p in probes:
        ids = tokenizer.encode(p, add_special_tokens=False)
        h.update(",".join(str(int(x)) for x in ids).encode("utf-8"))
        h.update(b"|")
    return h.hexdigest()[:24]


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
    """Thread-safe LRU cache for query prefix KV tensors bounded by entry count and byte budget."""

    def __init__(self, max_entries: int = QUERY_PREFIX_LRU_MAX, max_bytes: int = QUERY_PREFIX_LRU_MAX_BYTES):
        self.max_entries = max(1, int(max_entries))
        self.max_bytes = max(16 * 1024 * 1024, int(max_bytes))
        self._lock = threading.Lock()
        self._entries: OrderedDict[str, tuple[list[tuple[mx.array, mx.array]], int]] = OrderedDict()
        self._bytes = 0

    def contains(self, key: str) -> bool:
        with self._lock:
            return key in self._entries

    def get(self, key: str) -> list[tuple[mx.array, mx.array]] | None:
        with self._lock:
            hit = self._entries.get(key)
            if hit is None:
                return None
            self._entries.move_to_end(key)
            return hit[0]

    def put(self, key: str, qkv: list[tuple[mx.array, mx.array]]) -> None:
        size = sum(int(k.nbytes) + int(v.nbytes) for k, v in qkv)
        with self._lock:
            old = self._entries.pop(key, None)
            if old is not None:
                self._bytes -= old[1]
            self._entries[key] = (qkv, size)
            self._bytes += size
            while len(self._entries) > self.max_entries or (len(self._entries) > 1 and self._bytes > self.max_bytes):
                _, (_, evicted_bytes) = self._entries.popitem(last=False)
                self._bytes -= evicted_bytes

    def clear(self) -> None:
        with self._lock:
            self._entries.clear()
            self._bytes = 0

    def __len__(self) -> int:
        with self._lock:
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


_FUSED_Q_PACK_SOURCE = """
    uint B = uint(g_idx_shape[0]);
    uint L = uint(g_idx_shape[1]);
    constexpr uint half_d = HEAD_DIM / 2;

    uint h_and_i = thread_position_in_grid.x;
    uint l = thread_position_in_grid.y;
    uint b = thread_position_in_grid.z;
    uint h = h_and_i / half_d;
    uint i = h_and_i - h * half_d;
    if (b >= B || l >= L || h >= H_Q) return;

    int tok = g_idx[b * L + l];
    uint out_base = ((b * H_Q + h) * L + l) * HEAD_DIM;
    if (tok < 0) {
        q_out[out_base + i]          = T(0);
        q_out[out_base + i + half_d] = T(0);
        return;
    }
    uint t = uint(tok);
    float angle = float(pos[t]) * inv_freq[i];
    float c = metal::cos(angle);
    float s = metal::sin(angle);
    uint in_base = (t * H_Q + h) * HEAD_DIM;
    float x1 = float(q_raw[in_base + i]);
    float x2 = float(q_raw[in_base + i + half_d]);
    q_out[out_base + i]          = T(x1 * c - x2 * s);
    q_out[out_base + i + half_d] = T(x2 * c + x1 * s);
"""

_FUSED_KV_PACK_SOURCE = """
    uint B = uint(g_idx_shape[0]);
    uint L = uint(g_idx_shape[1]);
    uint P = uint(k_pref_shape[2]);
    uint PL = P + L;
    constexpr uint half_d = HEAD_DIM / 2;

    uint h_and_i = thread_position_in_grid.x;
    uint pl = thread_position_in_grid.y;
    uint b = thread_position_in_grid.z;
    uint h = h_and_i / half_d;
    uint i = h_and_i - h * half_d;
    if (b >= B || pl >= PL || h >= H_KV) return;

    uint out_base = ((b * H_KV + h) * PL + pl) * HEAD_DIM;
    if (pl < P) {
        uint pref_base = (h * P + pl) * HEAD_DIM;
        k_out[out_base + i]          = k_pref[pref_base + i];
        k_out[out_base + i + half_d] = k_pref[pref_base + i + half_d];
        v_out[out_base + i]          = v_pref[pref_base + i];
        v_out[out_base + i + half_d] = v_pref[pref_base + i + half_d];
        return;
    }
    uint l = pl - P;
    int tok = g_idx[b * L + l];
    if (tok < 0) {
        k_out[out_base + i]          = T(0);
        k_out[out_base + i + half_d] = T(0);
        v_out[out_base + i]          = T(0);
        v_out[out_base + i + half_d] = T(0);
        return;
    }
    uint t = uint(tok);
    float angle = float(pos[t]) * inv_freq[i];
    float c = metal::cos(angle);
    float s = metal::sin(angle);
    uint in_base = (t * H_KV + h) * HEAD_DIM;
    float kx1 = float(k_raw[in_base + i]);
    float kx2 = float(k_raw[in_base + i + half_d]);
    k_out[out_base + i]          = T(kx1 * c - kx2 * s);
    k_out[out_base + i + half_d] = T(kx2 * c + kx1 * s);
    v_out[out_base + i]          = v_raw[in_base + i];
    v_out[out_base + i + half_d] = v_raw[in_base + i + half_d];
"""

_FUSED_UNPACK_SOURCE = """
    uint T_B = uint(map_bl_shape[0]);
    uint L = uint(ob_shape[2]);
    uint d_flat = thread_position_in_grid.x;
    uint t = thread_position_in_grid.y;
    constexpr uint TOTAL_D = H_Q * HEAD_DIM;
    if (t >= T_B || d_flat >= TOTAL_D) return;

    uint h = d_flat / HEAD_DIM;
    uint d = d_flat - h * HEAD_DIM;
    uint bl = uint(map_bl[t]);
    uint b = bl / L;
    uint l = bl - b * L;
    out[t * TOTAL_D + d_flat] = ob[((b * H_Q + h) * L + l) * HEAD_DIM + d];
"""

_FUSED_Q_PACK_KERNEL = (
    mx.fast.metal_kernel(
        name="fused_q_gather_rope_pack",
        input_names=["q_raw", "g_idx", "pos", "inv_freq"],
        output_names=["q_out"],
        source=_FUSED_Q_PACK_SOURCE,
    )
    if hasattr(mx.fast, "metal_kernel")
    else None
)
_FUSED_KV_PACK_KERNEL = (
    mx.fast.metal_kernel(
        name="fused_kv_gather_rope_prefix_pack",
        input_names=["k_raw", "v_raw", "k_pref", "v_pref", "g_idx", "pos", "inv_freq"],
        output_names=["k_out", "v_out"],
        source=_FUSED_KV_PACK_SOURCE,
    )
    if hasattr(mx.fast, "metal_kernel")
    else None
)
_FUSED_UNPACK_KERNEL = (
    mx.fast.metal_kernel(
        name="fused_sdpa_unpack",
        input_names=["ob", "map_bl"],
        output_names=["out"],
        source=_FUSED_UNPACK_SOURCE,
    )
    if hasattr(mx.fast, "metal_kernel")
    else None
)


def _fused_q_pack(q_raw: mx.array, g_idx: mx.array, pos: mx.array, inv_freq: mx.array) -> mx.array:
    B, L = g_idx.shape
    _, H_q, D = q_raw.shape
    total_x = H_q * (D // 2)
    return _FUSED_Q_PACK_KERNEL(
        inputs=[q_raw, g_idx, pos, inv_freq],
        template=[("T", q_raw.dtype), ("H_Q", H_q), ("HEAD_DIM", D)],
        grid=(total_x, L, B),
        threadgroup=(min(256, total_x), 1, 1),
        output_shapes=[(B, H_q, L, D)],
        output_dtypes=[q_raw.dtype],
    )[0]


def _fused_kv_pack(
    k_raw: mx.array,
    v_raw: mx.array,
    k_pref: mx.array,
    v_pref: mx.array,
    g_idx: mx.array,
    pos: mx.array,
    inv_freq: mx.array,
) -> tuple[mx.array, mx.array]:
    B, L = g_idx.shape
    P = k_pref.shape[2]
    _, H_kv, D = k_raw.shape
    total_x = H_kv * (D // 2)
    ko, vo = _FUSED_KV_PACK_KERNEL(
        inputs=[k_raw, v_raw, k_pref, v_pref, g_idx, pos, inv_freq],
        template=[("T", k_raw.dtype), ("H_KV", H_kv), ("HEAD_DIM", D)],
        grid=(total_x, P + L, B),
        threadgroup=(min(256, total_x), 1, 1),
        output_shapes=[(B, H_kv, P + L, D), (B, H_kv, P + L, D)],
        output_dtypes=[k_raw.dtype, v_raw.dtype],
    )
    return ko, vo


def _fused_sdpa_unpack(ob: mx.array, map_bl: mx.array) -> mx.array:
    _, H_q, _, D = ob.shape
    T_b = map_bl.shape[0]
    total_d = H_q * D
    return _FUSED_UNPACK_KERNEL(
        inputs=[ob, map_bl],
        template=[("T", ob.dtype), ("H_Q", H_q), ("HEAD_DIM", D)],
        grid=(total_d, T_b, 1),
        threadgroup=(min(256, total_d), 1, 1),
        output_shapes=[(T_b, total_d)],
        output_dtypes=[ob.dtype],
    )[0]


def _build_rope_inv_freq(rope: Any) -> mx.array:
    rope_freqs = getattr(rope, "_freqs", None)
    if rope_freqs is not None:
        inv_freq = float(rope.scale) / rope_freqs.astype(mx.float32)
    else:
        dims = int(rope.dims)
        base = float(rope.base)
        scale = float(rope.scale)
        idx = mx.arange(0, dims, 2, dtype=mx.float32)
        inv_freq = scale / (base ** (idx / dims))
    mx.eval(inv_freq)
    return inv_freq


def _supports_packed_sdpa(model_core: Any, model_args: Any) -> bool:
    """Verify every Transformer block matches standard pre-norm NeoX full-dim RoPE GQA
    so packed Linear/MLP + fused Steel SDPA is mathematically equivalent."""
    if _FUSED_Q_PACK_KERNEL is None or _FUSED_KV_PACK_KERNEL is None or _FUSED_UNPACK_KERNEL is None:
        return False
    if not _supports_last_layer_slice(model_core):
        return False
    if getattr(model_args, "sliding_window", None) is not None:
        return False
    if getattr(model_args, "attn_logit_softcapping", None) is not None:
        return False
    if getattr(model_args, "final_logit_softcapping", None) is not None:
        return False
    layers = getattr(model_core, "layers", None)
    if not layers:
        return False
    for layer in layers:
        if hasattr(layer, "pre_feedforward_layernorm") or hasattr(layer, "post_feedforward_layernorm"):
            return False
        if not all(hasattr(layer, a) for a in ("input_layernorm", "post_attention_layernorm", "mlp", "self_attn")):
            return False
        attn = layer.self_attn
        if getattr(attn, "sinks", None) is not None or getattr(attn, "use_sliding", False):
            return False
        if not all(hasattr(attn, a) for a in ("q_proj", "k_proj", "v_proj", "o_proj", "n_heads", "n_kv_heads", "scale", "rope")):
            return False
        rope = attn.rope
        if getattr(rope, "traditional", False) or not all(hasattr(rope, a) for a in ("dims", "base", "scale")):
            return False
        q_w = getattr(attn.q_proj, "weight", None)
        k_w = getattr(attn.k_proj, "weight", None)
        if q_w is None or k_w is None:
            return False
        n_heads = int(attn.n_heads)
        n_kv = int(attn.n_kv_heads)
        q_out = int(q_w.shape[0])
        k_out = int(k_w.shape[0])
        if n_heads <= 0 or n_kv <= 0 or q_out % n_heads != 0 or k_out % n_kv != 0:
            return False
        head_dim = q_out // n_heads
        if head_dim != k_out // n_kv or head_dim % 2 != 0 or head_dim != int(rope.dims):
            return False
    return True


def _build_attn_buckets(
    ordered_seqs: list[tuple[int, list[int]]],
    attn_pass_cost: int = ATTN_BUCKET_PASS_COST_TOKENS,
    max_bucket_docs: int = 128,
    max_bucket_tokens: int = 16384,
) -> list[list[tuple[int, list[int]]]]:
    """DP length bucketing for Attention-only padding inside a packed token chunk."""
    n = len(ordered_seqs)
    if n == 0:
        return []
    lens = [len(item[1]) for item in ordered_seqs]
    dp = [math.inf] * (n + 1)
    prev = [0] * (n + 1)
    dp[0] = 0.0
    for j in range(1, n + 1):
        aligned_max = ((lens[j - 1] + ATTN_PAD_ALIGN_TOKENS - 1) // ATTN_PAD_ALIGN_TOKENS) * ATTN_PAD_ALIGN_TOKENS
        start_min = max(0, j - max_bucket_docs)
        for i in range(j - 1, start_min - 1, -1):
            cnt = j - i
            area = cnt * aligned_max
            if cnt > 1 and area > max_bucket_tokens:
                break
            cost = dp[i] + attn_pass_cost + area
            if cost < dp[j]:
                dp[j] = cost
                prev[j] = i
    buckets: list[list[tuple[int, list[int]]]] = []
    cur = n
    while cur > 0:
        i = prev[cur]
        buckets.append(ordered_seqs[i:cur])
        cur = i
    buckets.reverse()
    return buckets


def _forward_packed_chunk_last_hidden(
    model_core: Any,
    chunk: list[tuple[int, list[int]]],
    query_kv: list[tuple[mx.array, mx.array]],
    prefix_len: int,
    layer_inv_freqs: list[mx.array],
    max_bucket_docs: int,
    max_bucket_tokens: int,
) -> tuple[list[int], mx.array]:
    """Run packed Linear/MLP (0% padding, 1x weight read) + 3-kernel fused Gather/RoPE/PrefixPack
    + Apple Steel SDPA over a sorted chunk of sequences, returning `(uids, last_hidden [N, D])`."""
    buckets = _build_attn_buckets(
        chunk,
        attn_pass_cost=ATTN_BUCKET_PASS_COST_TOKENS,
        max_bucket_docs=max_bucket_docs,
        max_bucket_tokens=max_bucket_tokens,
    )
    flat_ids: list[int] = []
    pos_list: list[int] = []
    bucket_meta: list[tuple[int, int, mx.array, mx.array, mx.array]] = []
    last_flat_indices: list[int] = []
    all_uids: list[int] = []

    offset = 0
    for bucket in buckets:
        lens = [len(seq) for _, seq in bucket]
        raw_max = max(lens)
        max_len = ((raw_max + ATTN_PAD_ALIGN_TOKENS - 1) // ATTN_PAD_ALIGN_TOKENS) * ATTN_PAD_ALIGN_TOKENS
        bsz = len(bucket)
        gather_rows: list[list[int]] = []
        map_bl: list[int] = []
        last_pos_list: list[int] = []
        for b_idx, (uid, seq) in enumerate(bucket):
            slen = len(seq)
            start = offset
            flat_ids.extend(seq)
            pos_list.extend(range(prefix_len, prefix_len + slen))
            gather_rows.append(list(range(start, start + slen)) + [-1] * (max_len - slen))
            base_b = b_idx * max_len
            map_bl.extend(range(base_b, base_b + slen))
            last_pos_list.append(slen - 1)
            last_flat_indices.append(start + slen - 1)
            all_uids.append(uid)
            offset += slen
        g_idx = mx.array(gather_rows, dtype=mx.int32)
        m_bl = mx.array(map_bl, dtype=mx.int32)
        lp = mx.array(last_pos_list, dtype=mx.int32)
        total_k = prefix_len + max_len
        k_idx = mx.arange(total_k)[None, :]
        m_last = (k_idx <= (lp + prefix_len)[:, None])[:, None, None, :]
        bucket_meta.append((bsz, max_len, g_idx, m_bl, m_last))

    T = len(flat_ids)
    tokens = mx.array(flat_ids, dtype=mx.int32)
    pos_arr = mx.array(pos_list, dtype=mx.int32)
    last_flat_arr = mx.array(last_flat_indices, dtype=mx.int32)
    pos_last = pos_arr[last_flat_arr]
    last_q_g_idx: list[mx.array] = []
    q_off = 0
    for bsz, _, _, _, _ in bucket_meta:
        last_q_g_idx.append(mx.arange(q_off, q_off + bsz, dtype=mx.int32)[:, None])
        q_off += bsz

    layers = model_core.layers
    h = model_core.embed_tokens(tokens)  # [T, D_model]

    for layer, (kp, vp), inv_freq in zip(layers[:-1], query_kv[:-1], layer_inv_freqs[:-1]):
        normed = layer.input_layernorm(h)
        attn = layer.self_attn
        q_raw = attn.q_proj(normed).reshape(T, attn.n_heads, -1)
        k_raw = attn.k_proj(normed).reshape(T, attn.n_kv_heads, -1)
        v_raw = attn.v_proj(normed).reshape(T, attn.n_kv_heads, -1)
        if hasattr(attn, "q_norm"):
            q_raw = attn.q_norm(q_raw)
        if hasattr(attn, "k_norm"):
            k_raw = attn.k_norm(k_raw)

        out_chunks: list[mx.array] = []
        for _, _, g_idx, m_bl, _ in bucket_meta:
            qb = _fused_q_pack(q_raw, g_idx, pos_arr, inv_freq)
            kb, vb = _fused_kv_pack(k_raw, v_raw, kp, vp, g_idx, pos_arr, inv_freq)
            ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=attn.scale, mask="causal")
            out_chunks.append(_fused_sdpa_unpack(ob, m_bl))
        out = mx.concatenate(out_chunks, axis=0) if len(out_chunks) > 1 else out_chunks[0]
        h = h + attn.o_proj(out)
        h = h + layer.mlp(layer.post_attention_layernorm(h))

    # Final layer: slice ONLY the N last tokens for q_proj, o_proj, MLP, and final RMSNorm.
    last_layer = layers[-1]
    kp_last, vp_last = query_kv[-1]
    inv_freq_last = layer_inv_freqs[-1]
    normed = last_layer.input_layernorm(h)
    attn = last_layer.self_attn
    k_raw = attn.k_proj(normed).reshape(T, attn.n_kv_heads, -1)
    if hasattr(attn, "k_norm"):
        k_raw = attn.k_norm(k_raw)
    v_raw = attn.v_proj(normed).reshape(T, attn.n_kv_heads, -1)

    normed_last = normed[last_flat_arr]
    h_last = h[last_flat_arr]
    q_last_raw = attn.q_proj(normed_last).reshape(len(all_uids), attn.n_heads, -1)
    if hasattr(attn, "q_norm"):
        q_last_raw = attn.q_norm(q_last_raw)

    out_last_chunks: list[mx.array] = []
    for (bsz, _, g_idx, _, m_last), q_g_idx in zip(bucket_meta, last_q_g_idx):
        qb = _fused_q_pack(q_last_raw, q_g_idx, pos_last, inv_freq_last)
        kb, vb = _fused_kv_pack(k_raw, v_raw, kp_last, vp_last, g_idx, pos_arr, inv_freq_last)
        ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=attn.scale, mask=m_last)
        out_last_chunks.append(ob.transpose(0, 2, 1, 3).reshape(bsz, -1))
    out_last = mx.concatenate(out_last_chunks, axis=0) if len(out_last_chunks) > 1 else out_last_chunks[0]
    h_last = h_last + attn.o_proj(out_last)
    h_last = h_last + last_layer.mlp(last_layer.post_attention_layernorm(h_last))
    return all_uids, model_core.norm(h_last)


# ---------------------------------------------------------------------------
# Metal 4 NAX W8A8 (INT8 x INT8 -> INT32 -> BF16) + Full-Row Orthogonal
# Hadamard/DHT Rotation + W8A16 Prefix Prefill Engine (Apple Silicon M5+ NAX)
# ---------------------------------------------------------------------------
# Zero calibration data: every projection uses an exact symmetric orthogonal
# transform H (H = H^T, H @ H = I) folded offline into W_i8 = round((W @ H)/sw)
# and applied online in fused SIMD Metal kernels so activation/weight outliers
# are uniformly spread across all K channels before single-scale INT8 matmul.
# Prefix/query KV prefill and final-layer tail reuse the exact same W_i8
# weights in W8A16 (bfloat x int8 -> float) for zero sink quantization loss
# and zero duplicate weight memory.
# ---------------------------------------------------------------------------

_NAX_MPP_HEADER = """
#include <metal_tensor>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>
using namespace metal;
using namespace mpp::tensor_ops;
"""

_NAX_INV_SQRT19 = 1.0 / math.sqrt(19.0)
_NAX_DHT19_COS = ", ".join(
    f"{math.cos(2.0 * math.pi * k / 19.0) * _NAX_INV_SQRT19:.9f}f" for k in range(19)
)
_NAX_DHT19_SIN = ", ".join(
    f"{math.sin(2.0 * math.pi * k / 19.0) * _NAX_INV_SQRT19:.9f}f" for k in range(19)
)

_NAX_FWHT_HEADER = f"""
inline void fwht128_simdgroup(thread float &v0, thread float &v1, thread float &v2, thread float &v3, uint lane) {{
    float a0 = v0 + v1, a1 = v0 - v1;
    float a2 = v2 + v3, a3 = v2 - v3;
    v0 = a0 + a2; v1 = a1 + a3;
    v2 = a0 - a2; v3 = a1 - a3;
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 16; mask <<= 1) {{
        float p0 = metal::simd_shuffle_xor(v0, mask);
        float p1 = metal::simd_shuffle_xor(v1, mask);
        float p2 = metal::simd_shuffle_xor(v2, mask);
        float p3 = metal::simd_shuffle_xor(v3, mask);
        bool hi = (lane & mask) != 0;
        v0 = hi ? (p0 - v0) : (v0 + p0);
        v1 = hi ? (p1 - v1) : (v1 + p1);
        v2 = hi ? (p2 - v2) : (v2 + p2);
        v3 = hi ? (p3 - v3) : (v3 + p3);
    }}
    constexpr float inv_sqrt128 = 0.08838834764831845f;
    v0 *= inv_sqrt128; v1 *= inv_sqrt128; v2 *= inv_sqrt128; v3 *= inv_sqrt128;
}}

inline void fwht32_lanes(thread float &v, uint lane) {{
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 16; mask <<= 1) {{
        float p = metal::simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }}
    v *= 0.1767766952966369f;
}}

inline void fwht16_sublanes(thread float &v, uint lane) {{
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 8; mask <<= 1) {{
        float p = metal::simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }}
    v *= 0.25f;
}}

inline void fwht8_sublanes(thread float &v, uint lane) {{
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 4; mask <<= 1) {{
        float p = metal::simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }}
    v *= 0.3535533905932738f;
}}

inline void fwht4_inplace(thread float &a, thread float &b, thread float &c, thread float &d) {{
    float s0 = a + b, d0 = a - b;
    float s1 = c + d, d1 = c - d;
    a = (s0 + s1) * 0.5f;
    b = (d0 + d1) * 0.5f;
    c = (s0 - s1) * 0.5f;
    d = (d0 - d1) * 0.5f;
}}

inline void dht5_inplace(thread float &x0, thread float &x1, thread float &x2, thread float &x3, thread float &x4) {{
    constexpr float c0 = 0.4472135955f;
    constexpr float c1 = 0.5635205212f;
    constexpr float c2 = -0.0991732964f;
    constexpr float c3 = -0.6244554229f;
    constexpr float c4 = -0.2871053974f;
    float y0 = c0 * (x0 + x1 + x2 + x3 + x4);
    float y1 = c0 * x0 + c1 * x1 + c2 * x2 + c3 * x3 + c4 * x4;
    float y2 = c0 * x0 + c2 * x1 + c4 * x2 + c1 * x3 + c3 * x4;
    float y3 = c0 * x0 + c3 * x1 + c1 * x2 + c4 * x3 + c2 * x4;
    float y4 = c0 * x0 + c4 * x1 + c3 * x2 + c2 * x3 + c1 * x4;
    x0 = y0; x1 = y1; x2 = y2; x3 = y3; x4 = y4;
}}

inline void dht3_inplace(thread float &x0, thread float &x1, thread float &x2) {{
    constexpr float c0 = 0.5773502692f;
    constexpr float c1 = 0.2113248654f;
    constexpr float c2 = -0.7886751346f;
    float y0 = c0 * (x0 + x1 + x2);
    float y1 = c0 * x0 + c1 * x1 + c2 * x2;
    float y2 = c0 * x0 + c2 * x1 + c1 * x2;
    x0 = y0; x1 = y1; x2 = y2;
}}

constant float DHT19_COS[19] = {{ {_NAX_DHT19_COS} }};
constant float DHT19_SIN[19] = {{ {_NAX_DHT19_SIN} }};
"""

_NAX_HADAMARD_CACHE: dict[int, mx.array] = {}
_NAX_DHT_CACHE: dict[int, mx.array] = {}
_NAX_KERNELS: dict[str, Any] | None = None
_NAX_PROBE_LOCK = threading.Lock()
_NAX_PROBE_RESULT: bool | None = None


def _nax_hadamard(size: int) -> mx.array:
    cached = _NAX_HADAMARD_CACHE.get(size)
    if cached is not None:
        return cached
    h = [[1.0]]
    while len(h) < size:
        h = [row + row for row in h] + [row + [-x for x in row] for row in h]
    arr = mx.array(h, dtype=mx.float32) / math.sqrt(size)
    mx.eval(arr)
    _NAX_HADAMARD_CACHE[size] = arr
    return arr


def _nax_dht(g: int) -> mx.array:
    cached = _NAX_DHT_CACHE.get(g)
    if cached is not None:
        return cached
    inv_sq = 1.0 / math.sqrt(g)
    rows = [
        [(math.cos(2.0 * math.pi * a * b / g) + math.sin(2.0 * math.pi * a * b / g)) * inv_sq for b in range(g)]
        for a in range(g)
    ]
    arr = mx.array(rows, dtype=mx.float32)
    mx.eval(arr)
    _NAX_DHT_CACHE[g] = arr
    return arr


def _nax_rotate_weight(w_f32: mx.array) -> mx.array:
    """Apply exact symmetric orthogonal full-row rotation along K (axis=1) matching our Metal kernels."""
    n_out, k_in = w_f32.shape
    if k_in in (1024, 2048, 4096):
        g = k_in // 128
        x = w_f32.reshape(n_out, g, 128) @ _nax_hadamard(128)
        x = (x.transpose(0, 2, 1) @ _nax_hadamard(g)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    if k_in == 2560:
        x = w_f32.reshape(n_out, 5, 512) @ _nax_hadamard(512)
        x = (x.transpose(0, 2, 1) @ _nax_dht(5)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    if k_in == 3072:
        x = w_f32.reshape(n_out, 3, 1024) @ _nax_hadamard(1024)
        x = (x.transpose(0, 2, 1) @ _nax_dht(3)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    if k_in == 6144:
        x = w_f32.reshape(n_out, 3, 2048) @ _nax_hadamard(2048)
        x = (x.transpose(0, 2, 1) @ _nax_dht(3)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    if k_in == 9728:
        x = w_f32.reshape(n_out, 19, 512) @ _nax_hadamard(512)
        x = (x.transpose(0, 2, 1) @ _nax_dht(19)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    if k_in == 12288:
        x = w_f32.reshape(n_out, 3, 4096) @ _nax_hadamard(4096)
        x = (x.transpose(0, 2, 1) @ _nax_dht(3)).transpose(0, 2, 1)
        return x.reshape(n_out, k_in)
    raise ValueError(f"unsupported NAX rotation width K={k_in}")


def _make_nax_w8a8_kernel(bm: int, bn: int, nsg: int, swizzle_m: int, name: str):
    if swizzle_m > 1:
        tile_idx = f"""
    int num_n = (N + {bn} - 1) / {bn};
    int num_m = (M + {bm} - 1) / {bm};
    int linear_tg = int(tgid.y) * num_n + int(tgid.x);
    int tiles_per_band = {swizzle_m} * num_n;
    int band = linear_tg / tiles_per_band;
    int first_m = band * {swizzle_m};
    int group_m = min(num_m - first_m, {swizzle_m});
    int rem = linear_tg - band * tiles_per_band;
    int m0 = (first_m + (rem % group_m)) * {bm};
    int n0 = (rem / group_m) * {bn};
"""
    else:
        tile_idx = f"""
    int m0 = int(tgid.y * {bm});
    int n0 = int(tgid.x * {bn});
"""
    src = f"""
    int M = int(A_shape[0]);
    int K = int(A_shape[1]);
    int N = int(B_shape[0]);
    uint2 tgid = threadgroup_position_in_grid.xy;
    uint tid = thread_index_in_threadgroup;
    {tile_idx}

    threadgroup float sx_s[{bm}];
    threadgroup float sw_s[{bn}];
    for (uint i = tid; i < {bm}; i += {nsg * 32}) {{
        int r = m0 + int(i);
        sx_s[i] = (r < M) ? sx[r] : 0.0f;
    }}
    for (uint i = tid; i < {bn}; i += {nsg * 32}) {{
        int c = n0 + int(i);
        sw_s[i] = (c < N) ? sw[c] : 0.0f;
    }}

    auto tA = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(A), dextents<int32_t, 2>(K, M));
    auto tB = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(B), dextents<int32_t, 2>(K, N));

    constexpr auto desc = matmul2d_descriptor(
        {bm}, {bn}, static_cast<int>(dynamic_extent), false, true, true,
        matmul2d_descriptor::mode::multiply);
    matmul2d<desc, execution_simdgroups<{nsg}>> op;

    auto mA = tA.slice(0, m0);
    auto mB = tB.slice(0, n0);
    auto cT = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), int32_t>();
    op.run(mA, mB, cT);

    threadgroup_barrier(mem_flags::mem_threadgroup);

    auto tC = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(C, dextents<int32_t, 2>(N, M));
    auto mC = tC.slice(n0, m0);
    auto cOut = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), bfloat>();
    #pragma clang loop unroll(full)
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {{
        if (cT.is_valid_element(i)) {{
            auto coord = cT.get_multidimensional_index(i);
            cOut[i] = bfloat(float(cT[i]) * sx_s[coord[1]] * sw_s[coord[0]]);
        }}
    }}
    cOut.store(mC);
    """
    return mx.fast.metal_kernel(
        name=name,
        input_names=["A", "B", "sx", "sw"],
        output_names=["C"],
        source=src,
        header=_NAX_MPP_HEADER,
    )


def _make_nax_w8a16_kernel(bm: int, bn: int, nsg: int, name: str):
    src = f"""
    int M = int(A_shape[0]);
    int K = int(A_shape[1]);
    int N = int(B_shape[0]);
    uint2 tgid = threadgroup_position_in_grid.xy;
    uint tid = thread_index_in_threadgroup;
    int m0 = int(tgid.y * {bm});
    int n0 = int(tgid.x * {bn});

    threadgroup float sw_s[{bn}];
    for (uint i = tid; i < {bn}; i += {nsg * 32}) {{
        int c = n0 + int(i);
        sw_s[i] = (c < N) ? sw[c] : 0.0f;
    }}

    auto tA = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device bfloat*>(A), dextents<int32_t, 2>(K, M));
    auto tB = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(B), dextents<int32_t, 2>(K, N));

    constexpr auto desc = matmul2d_descriptor(
        {bm}, {bn}, static_cast<int>(dynamic_extent), false, true, false,
        matmul2d_descriptor::mode::multiply);
    matmul2d<desc, execution_simdgroups<{nsg}>> op;

    auto mA = tA.slice(0, m0);
    auto mB = tB.slice(0, n0);
    auto cT = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), float>();
    op.run(mA, mB, cT);

    threadgroup_barrier(mem_flags::mem_threadgroup);

    auto tC = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(C, dextents<int32_t, 2>(N, M));
    auto mC = tC.slice(n0, m0);
    auto cOut = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), bfloat>();
    #pragma clang loop unroll(full)
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {{
        if (cT.is_valid_element(i)) {{
            auto coord = cT.get_multidimensional_index(i);
            cOut[i] = bfloat(cT[i] * sw_s[coord[0]]);
        }}
    }}
    cOut.store(mC);
    """
    return mx.fast.metal_kernel(
        name=name,
        input_names=["A", "B", "sw"],
        output_names=["C"],
        source=src,
        header=_NAX_MPP_HEADER,
    )


_NAX_ADD_RMSNORM_ROT_Q8_SRC = """
    uint T_LEN = uint(x_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;

    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint N_SG = 8;
    constexpr uint N_B128 = D_MODEL / 128;
    threadgroup float sg_buf[8];
    threadgroup float rot_buf[D_MODEL];

    device bfloat4* h4 = reinterpret_cast<device bfloat4*>(h_out);
    uint row4 = t * (D_MODEL / 4);
    uint row_base = t * D_MODEL;
    float local_sq = 0.0f;

    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {
        uint i = i4 * 4;
        uint idx = row_base + i;
        float v0 = float(x[idx + 0]) + float(res[idx + 0]);
        float v1 = float(x[idx + 1]) + float(res[idx + 1]);
        float v2 = float(x[idx + 2]) + float(res[idx + 2]);
        float v3 = float(x[idx + 3]) + float(res[idx + 3]);
        h4[row4 + i4] = bfloat4(bfloat(v0), bfloat(v1), bfloat(v2), bfloat(v3));
        rot_buf[i + 0] = v0;
        rot_buf[i + 1] = v1;
        rot_buf[i + 2] = v2;
        rot_buf[i + 3] = v3;
        local_sq += v0 * v0 + v1 * v1 + v2 * v2 + v3 * v3;
    }
    float sg_val = metal::simd_sum(local_sq);
    if (lane == 0) sg_buf[sg] = sg_val;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = metal::simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);
    float inv_rms = metal::rsqrt(total_sq / float(D_MODEL) + eps_arr[0]);

    for (uint kb = sg; kb < N_B128; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float v0 = rot_buf[off + 0] * inv_rms * float(weight[off + 0]);
        float v1 = rot_buf[off + 1] * inv_rms * float(weight[off + 1]);
        float v2 = rot_buf[off + 2] * inv_rms * float(weight[off + 2]);
        float v3 = rot_buf[off + 3] * inv_rms * float(weight[off + 3]);
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off + 0] = v0;
        rot_buf[off + 1] = v1;
        rot_buf[off + 2] = v2;
        rot_buf[off + 3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    float local_max = 0.0f;
    if (D_MODEL == 1024) {
        for (uint i = tid; i < 128; i += 256) {
            float a0 = rot_buf[0*128+i], a1 = rot_buf[1*128+i], a2 = rot_buf[2*128+i], a3 = rot_buf[3*128+i];
            float a4 = rot_buf[4*128+i], a5 = rot_buf[5*128+i], a6 = rot_buf[6*128+i], a7 = rot_buf[7*128+i];
            fwht4_inplace(a0, a1, a2, a3);
            fwht4_inplace(a4, a5, a6, a7);
            constexpr float isq2 = 0.7071067811865475f;
            float b0 = (a0+a4)*isq2, b4 = (a0-a4)*isq2;
            float b1 = (a1+a5)*isq2, b5 = (a1-a5)*isq2;
            float b2 = (a2+a6)*isq2, b6 = (a2-a6)*isq2;
            float b3 = (a3+a7)*isq2, b7 = (a3-a7)*isq2;
            rot_buf[0*128+i] = b0; rot_buf[1*128+i] = b1; rot_buf[2*128+i] = b2; rot_buf[3*128+i] = b3;
            rot_buf[4*128+i] = b4; rot_buf[5*128+i] = b5; rot_buf[6*128+i] = b6; rot_buf[7*128+i] = b7;
            float m0 = metal::max(metal::max(metal::abs(b0), metal::abs(b1)), metal::max(metal::abs(b2), metal::abs(b3)));
            float m1 = metal::max(metal::max(metal::abs(b4), metal::abs(b5)), metal::max(metal::abs(b6), metal::abs(b7)));
            local_max = metal::max(local_max, metal::max(m0, m1));
        }
    } else if (D_MODEL == 2048) {
        uint half_id = lane >> 4;
        uint b16 = lane & 15;
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {
            uint j = j0 + half_id;
            float v = rot_buf[b16 * 128 + j];
            fwht16_sublanes(v, lane);
            rot_buf[b16 * 128 + j] = v;
            local_max = metal::max(local_max, metal::abs(v));
        }
    } else if (D_MODEL == 2560) {
        for (uint p = tid; p < 5 * 128; p += 256) {
            uint blk = p / 128; uint j = p - blk * 128; uint base = blk * 512 + j;
            float a0 = rot_buf[base+0*128], a1 = rot_buf[base+1*128];
            float a2 = rot_buf[base+2*128], a3 = rot_buf[base+3*128];
            fwht4_inplace(a0, a1, a2, a3);
            rot_buf[base+0*128] = a0; rot_buf[base+1*128] = a1;
            rot_buf[base+2*128] = a2; rot_buf[base+3*128] = a3;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint i = tid; i < 512; i += 256) {
            float x0 = rot_buf[0*512+i], x1 = rot_buf[1*512+i], x2 = rot_buf[2*512+i];
            float x3 = rot_buf[3*512+i], x4 = rot_buf[4*512+i];
            dht5_inplace(x0, x1, x2, x3, x4);
            rot_buf[0*512+i] = x0; rot_buf[1*512+i] = x1; rot_buf[2*512+i] = x2;
            rot_buf[3*512+i] = x3; rot_buf[4*512+i] = x4;
            float m = metal::max(metal::max(metal::abs(x0), metal::abs(x1)),
                      metal::max(metal::max(metal::abs(x2), metal::abs(x3)), metal::abs(x4)));
            local_max = metal::max(local_max, m);
        }
    } else if (D_MODEL == 4096) {
        for (uint j = sg; j < 128; j += 8) {
            float v = rot_buf[lane * 128 + j];
            fwht32_lanes(v, lane);
            rot_buf[lane * 128 + j] = v;
            local_max = metal::max(local_max, metal::abs(v));
        }
    }

    float sg_max = metal::simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = metal::simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = metal::max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;

    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {
        uint i = i4 * 4;
        q4[row4 + i4] = char4(
            int8_t(metal::clamp(metal::rint(rot_buf[i + 0] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 1] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 2] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 3] * inv_s), -127.0f, 127.0f))
        );
    }
"""

_NAX_ADD_RMSNORM_ROT_BF16_SRC = """
    uint T_LEN = uint(x_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint N_B128 = D_MODEL / 128;
    threadgroup float sg_buf[8];
    threadgroup float rot_buf[D_MODEL];

    device bfloat4* h4 = reinterpret_cast<device bfloat4*>(h_out);
    uint row4 = t * (D_MODEL / 4);
    uint row_base = t * D_MODEL;
    float local_sq = 0.0f;
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {
        uint i = i4 * 4;
        uint idx = row_base + i;
        float v0 = float(x[idx+0]) + float(res[idx+0]);
        float v1 = float(x[idx+1]) + float(res[idx+1]);
        float v2 = float(x[idx+2]) + float(res[idx+2]);
        float v3 = float(x[idx+3]) + float(res[idx+3]);
        h4[row4 + i4] = bfloat4(bfloat(v0), bfloat(v1), bfloat(v2), bfloat(v3));
        rot_buf[i+0] = v0; rot_buf[i+1] = v1; rot_buf[i+2] = v2; rot_buf[i+3] = v3;
        local_sq += v0*v0 + v1*v1 + v2*v2 + v3*v3;
    }
    float sg_val = metal::simd_sum(local_sq);
    if (lane == 0) sg_buf[sg] = sg_val;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = metal::simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);
    float inv_rms = metal::rsqrt(total_sq / float(D_MODEL) + eps_arr[0]);

    for (uint kb = sg; kb < N_B128; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float v0 = rot_buf[off+0] * inv_rms * float(weight[off+0]);
        float v1 = rot_buf[off+1] * inv_rms * float(weight[off+1]);
        float v2 = rot_buf[off+2] * inv_rms * float(weight[off+2]);
        float v3 = rot_buf[off+3] * inv_rms * float(weight[off+3]);
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (D_MODEL == 1024) {
        for (uint i = tid; i < 128; i += 256) {
            float a0 = rot_buf[0*128+i], a1 = rot_buf[1*128+i], a2 = rot_buf[2*128+i], a3 = rot_buf[3*128+i];
            float a4 = rot_buf[4*128+i], a5 = rot_buf[5*128+i], a6 = rot_buf[6*128+i], a7 = rot_buf[7*128+i];
            fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);
            constexpr float isq2 = 0.7071067811865475f;
            rot_buf[0*128+i] = (a0+a4)*isq2; rot_buf[4*128+i] = (a0-a4)*isq2;
            rot_buf[1*128+i] = (a1+a5)*isq2; rot_buf[5*128+i] = (a1-a5)*isq2;
            rot_buf[2*128+i] = (a2+a6)*isq2; rot_buf[6*128+i] = (a2-a6)*isq2;
            rot_buf[3*128+i] = (a3+a7)*isq2; rot_buf[7*128+i] = (a3-a7)*isq2;
        }
    } else if (D_MODEL == 2048) {
        uint half_id = lane >> 4;
        uint b16 = lane & 15;
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {
            uint j = j0 + half_id;
            float v = rot_buf[b16 * 128 + j];
            fwht16_sublanes(v, lane);
            rot_buf[b16 * 128 + j] = v;
        }
    } else if (D_MODEL == 2560) {
        for (uint p = tid; p < 5 * 128; p += 256) {
            uint blk = p / 128; uint j = p - blk * 128; uint base = blk * 512 + j;
            float a0 = rot_buf[base+0*128], a1 = rot_buf[base+1*128];
            float a2 = rot_buf[base+2*128], a3 = rot_buf[base+3*128];
            fwht4_inplace(a0, a1, a2, a3);
            rot_buf[base+0*128] = a0; rot_buf[base+1*128] = a1;
            rot_buf[base+2*128] = a2; rot_buf[base+3*128] = a3;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint i = tid; i < 512; i += 256) {
            float x0 = rot_buf[0*512+i], x1 = rot_buf[1*512+i], x2 = rot_buf[2*512+i];
            float x3 = rot_buf[3*512+i], x4 = rot_buf[4*512+i];
            dht5_inplace(x0, x1, x2, x3, x4);
            rot_buf[0*512+i] = x0; rot_buf[1*512+i] = x1; rot_buf[2*512+i] = x2;
            rot_buf[3*512+i] = x3; rot_buf[4*512+i] = x4;
        }
    } else if (D_MODEL == 4096) {
        for (uint j = sg; j < 128; j += 8) {
            float v = rot_buf[lane * 128 + j];
            fwht32_lanes(v, lane);
            rot_buf[lane * 128 + j] = v;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    device bfloat4* r4 = reinterpret_cast<device bfloat4*>(r_out);
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {
        uint i = i4 * 4;
        r4[row4 + i4] = bfloat4(bfloat(rot_buf[i+0]), bfloat(rot_buf[i+1]), bfloat(rot_buf[i+2]), bfloat(rot_buf[i+3]));
    }
"""

_NAX_SDPA_UNPACK_ROT_Q8_SRC = """
    uint T_B = uint(map_bl_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_B) return;

    uint L = uint(ob_shape[2]);
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint N_SG = 8;
    constexpr uint TOTAL_D = H_Q * 128;
    threadgroup float sg_buf[8];
    threadgroup float rot_buf[TOTAL_D];

    uint bl = uint(map_bl[t]);
    uint b = bl / L;
    uint l = bl - b * L;

    for (uint h = sg; h < H_Q; h += N_SG) {
        uint in_base = ((b * H_Q + h) * L + l) * 128 + lane * 4;
        float v0 = float(ob[in_base + 0]);
        float v1 = float(ob[in_base + 1]);
        float v2 = float(ob[in_base + 2]);
        float v3 = float(ob[in_base + 3]);
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        uint roff = h * 128 + lane * 4;
        rot_buf[roff + 0] = v0;
        rot_buf[roff + 1] = v1;
        rot_buf[roff + 2] = v2;
        rot_buf[roff + 3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    float local_max = 0.0f;
    if (H_Q == 32) {
        for (uint j = sg; j < 128; j += N_SG) {
            float v = rot_buf[lane * 128 + j];
            fwht32_lanes(v, lane);
            rot_buf[lane * 128 + j] = v;
            local_max = metal::max(local_max, metal::abs(v));
        }
    } else if (H_Q == 16) {
        uint half_id = lane >> 4;
        uint h = lane & 15;
        for (uint j0 = sg * 2; j0 < 128; j0 += N_SG * 2) {
            uint j = j0 + half_id;
            float v = rot_buf[h * 128 + j];
            fwht16_sublanes(v, lane);
            rot_buf[h * 128 + j] = v;
            local_max = metal::max(local_max, metal::abs(v));
        }
    } else if (H_Q == 8) {
        uint q_id = lane >> 3;
        uint h = lane & 7;
        for (uint j0 = sg * 4; j0 < 128; j0 += N_SG * 4) {
            uint j = j0 + q_id;
            float v = rot_buf[h * 128 + j];
            fwht8_sublanes(v, lane);
            rot_buf[h * 128 + j] = v;
            local_max = metal::max(local_max, metal::abs(v));
        }
    }

    float sg_max = metal::simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = metal::simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = metal::max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;

    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint out4_row = t * (TOTAL_D / 4);
    for (uint i4 = tid; i4 < TOTAL_D / 4; i4 += 256) {
        uint i = i4 * 4;
        q4[out4_row + i4] = char4(
            int8_t(metal::clamp(metal::rint(rot_buf[i + 0] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 1] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 2] * inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i + 3] * inv_s), -127.0f, 127.0f))
        );
    }
"""

_NAX_ROT_BF16_POW2_SRC = """
    uint T_LEN = uint(x_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint N_B128 = D_DIM / 128;
    threadgroup float rot_buf[D_DIM];
    uint row_base = t * D_DIM;
    for (uint kb = sg; kb < N_B128; kb += 8) {
        uint off = kb * 128 + lane * 4;
        uint idx = row_base + off;
        float v0 = float(x[idx+0]), v1 = float(x[idx+1]), v2 = float(x[idx+2]), v3 = float(x[idx+3]);
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (D_DIM == 4096) {
        for (uint j = sg; j < 128; j += 8) {
            float v = rot_buf[lane * 128 + j];
            fwht32_lanes(v, lane);
            rot_buf[lane * 128 + j] = v;
        }
    } else if (D_DIM == 2048) {
        uint half_id = lane >> 4;
        uint h = lane & 15;
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {
            uint j = j0 + half_id;
            float v = rot_buf[h * 128 + j];
            fwht16_sublanes(v, lane);
            rot_buf[h * 128 + j] = v;
        }
    } else if (D_DIM == 1024) {
        uint q_id = lane >> 3;
        uint h = lane & 7;
        for (uint j0 = sg * 4; j0 < 128; j0 += 32) {
            uint j = j0 + q_id;
            float v = rot_buf[h * 128 + j];
            fwht8_sublanes(v, lane);
            rot_buf[h * 128 + j] = v;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    device bfloat4* r4 = reinterpret_cast<device bfloat4*>(r_out);
    uint row4 = t * (D_DIM / 4);
    for (uint i4 = tid; i4 < D_DIM / 4; i4 += 256) {
        uint i = i4 * 4;
        r4[row4 + i4] = bfloat4(bfloat(rot_buf[i+0]), bfloat(rot_buf[i+1]), bfloat(rot_buf[i+2]), bfloat(rot_buf[i+3]));
    }
"""

_NAX_SWIGLU_3072_Q8_SRC = """
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    threadgroup float sg_buf[8];
    threadgroup float rot_buf[3072];

    uint g_row = t * 6144;
    uint u_row = g_row + 3072;
    for (uint kb = sg; kb < 24; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint p = tid; p < 3 * 128; p += 256) {
        uint blk = p / 128; uint i = p - blk * 128; uint base = blk * 1024;
        float a0 = rot_buf[base+0*128+i], a1 = rot_buf[base+1*128+i], a2 = rot_buf[base+2*128+i], a3 = rot_buf[base+3*128+i];
        float a4 = rot_buf[base+4*128+i], a5 = rot_buf[base+5*128+i], a6 = rot_buf[base+6*128+i], a7 = rot_buf[base+7*128+i];
        fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);
        constexpr float isq2 = 0.7071067811865475f;
        rot_buf[base+0*128+i] = (a0+a4)*isq2; rot_buf[base+4*128+i] = (a0-a4)*isq2;
        rot_buf[base+1*128+i] = (a1+a5)*isq2; rot_buf[base+5*128+i] = (a1-a5)*isq2;
        rot_buf[base+2*128+i] = (a2+a6)*isq2; rot_buf[base+6*128+i] = (a2-a6)*isq2;
        rot_buf[base+3*128+i] = (a3+a7)*isq2; rot_buf[base+7*128+i] = (a3-a7)*isq2;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float local_max = 0.0f;
    for (uint i = tid; i < 1024; i += 256) {
        float x0 = rot_buf[0*1024+i], x1 = rot_buf[1*1024+i], x2 = rot_buf[2*1024+i];
        dht3_inplace(x0, x1, x2);
        rot_buf[0*1024+i] = x0; rot_buf[1*1024+i] = x1; rot_buf[2*1024+i] = x2;
        local_max = metal::max(local_max, metal::max(metal::abs(x0), metal::max(metal::abs(x1), metal::abs(x2))));
    }
    float sg_max = metal::simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = metal::simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = metal::max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;
    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint o4_row = t * 768;
    for (uint i4 = tid; i4 < 768; i4 += 256) {
        uint i = i4 * 4;
        q4[o4_row + i4] = char4(
            int8_t(metal::clamp(metal::rint(rot_buf[i+0]*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i+1]*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i+2]*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(rot_buf[i+3]*inv_s), -127.0f, 127.0f))
        );
    }
"""

_NAX_SWIGLU_3072_BF16_SRC = """
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    threadgroup float rot_buf[3072];
    uint g_row = t * 6144; uint u_row = g_row + 3072; uint o_row = t * 3072;
    for (uint kb = sg; kb < 24; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint p = tid; p < 3 * 128; p += 256) {
        uint blk = p / 128; uint i = p - blk * 128; uint base = blk * 1024;
        float a0 = rot_buf[base+0*128+i], a1 = rot_buf[base+1*128+i], a2 = rot_buf[base+2*128+i], a3 = rot_buf[base+3*128+i];
        float a4 = rot_buf[base+4*128+i], a5 = rot_buf[base+5*128+i], a6 = rot_buf[base+6*128+i], a7 = rot_buf[base+7*128+i];
        fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);
        constexpr float isq2 = 0.7071067811865475f;
        rot_buf[base+0*128+i] = (a0+a4)*isq2; rot_buf[base+4*128+i] = (a0-a4)*isq2;
        rot_buf[base+1*128+i] = (a1+a5)*isq2; rot_buf[base+5*128+i] = (a1-a5)*isq2;
        rot_buf[base+2*128+i] = (a2+a6)*isq2; rot_buf[base+6*128+i] = (a2-a6)*isq2;
        rot_buf[base+3*128+i] = (a3+a7)*isq2; rot_buf[base+7*128+i] = (a3-a7)*isq2;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < 1024; i += 256) {
        float x0 = rot_buf[0*1024+i], x1 = rot_buf[1*1024+i], x2 = rot_buf[2*1024+i];
        dht3_inplace(x0, x1, x2);
        r_out[o_row+0*1024+i] = bfloat(x0); r_out[o_row+1*1024+i] = bfloat(x1); r_out[o_row+2*1024+i] = bfloat(x2);
    }
"""

_NAX_SWIGLU_9728_Q8_SRC = """
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    threadgroup float sg_buf[8];
    threadgroup bfloat rot_buf[9728];

    uint g_row = t * 19456;
    uint u_row = g_row + 9728;
    for (uint kb = sg; kb < 76; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint p = tid; p < 19 * 128; p += 256) {
        uint blk = p / 128; uint j = p - blk * 128; uint base = blk * 512 + j;
        float a0 = float(rot_buf[base+0*128]), a1 = float(rot_buf[base+1*128]);
        float a2 = float(rot_buf[base+2*128]), a3 = float(rot_buf[base+3*128]);
        fwht4_inplace(a0, a1, a2, a3);
        rot_buf[base+0*128] = bfloat(a0); rot_buf[base+1*128] = bfloat(a1);
        rot_buf[base+2*128] = bfloat(a2); rot_buf[base+3*128] = bfloat(a3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    // Even/odd symmetric exact DHT_19: 162 FMAs instead of 361 (2.23x less ALU, bit-exact).
    float local_max = 0.0f;
    for (uint j = tid; j < 512; j += 256) {
        float x0 = float(rot_buf[j]);
        float ev[9], od[9];
        float sum_e = x0;
        #pragma clang loop unroll(full)
        for (uint b = 1; b <= 9; ++b) {
            float xp = float(rot_buf[b * 512 + j]);
            float xm = float(rot_buf[(19 - b) * 512 + j]);
            float e = xp + xm;
            ev[b - 1] = e;
            od[b - 1] = xp - xm;
            sum_e += e;
        }
        float y0 = DHT19_COS[0] * sum_e;
        rot_buf[j] = bfloat(y0);
        local_max = metal::max(local_max, metal::abs(y0));
        float c0x0 = DHT19_COS[0] * x0;
        #pragma clang loop unroll(full)
        for (uint a = 1; a <= 9; ++a) {
            float cs = c0x0;
            float ss = 0.0f;
            uint idx = a;
            #pragma clang loop unroll(full)
            for (uint b = 0; b < 9; ++b) {
                cs += DHT19_COS[idx] * ev[b];
                ss += DHT19_SIN[idx] * od[b];
                idx += a;
                if (idx >= 19) idx -= 19;
            }
            float yp = cs + ss;
            float ym = cs - ss;
            rot_buf[a * 512 + j] = bfloat(yp);
            rot_buf[(19 - a) * 512 + j] = bfloat(ym);
            local_max = metal::max(local_max, metal::max(metal::abs(yp), metal::abs(ym)));
        }
    }
    float sg_max = metal::simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = metal::simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = metal::max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;
    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint o4_row = t * 2432;
    for (uint i4 = tid; i4 < 2432; i4 += 256) {
        uint i = i4 * 4;
        q4[o4_row + i4] = char4(
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+0])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+1])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+2])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+3])*inv_s), -127.0f, 127.0f))
        );
    }
"""

_NAX_SWIGLU_9728_BF16_SRC = """
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    threadgroup bfloat rot_buf[9728];
    uint g_row = t * 19456; uint u_row = g_row + 9728; uint o_row = t * 9728;
    for (uint kb = sg; kb < 76; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint p = tid; p < 19 * 128; p += 256) {
        uint blk = p / 128; uint j = p - blk * 128; uint base = blk * 512 + j;
        float a0 = float(rot_buf[base+0*128]), a1 = float(rot_buf[base+1*128]);
        float a2 = float(rot_buf[base+2*128]), a3 = float(rot_buf[base+3*128]);
        fwht4_inplace(a0, a1, a2, a3);
        rot_buf[base+0*128] = bfloat(a0); rot_buf[base+1*128] = bfloat(a1);
        rot_buf[base+2*128] = bfloat(a2); rot_buf[base+3*128] = bfloat(a3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint j = tid; j < 512; j += 256) {
        float x0 = float(rot_buf[j]);
        float ev[9], od[9];
        float sum_e = x0;
        #pragma clang loop unroll(full)
        for (uint b = 1; b <= 9; ++b) {
            float xp = float(rot_buf[b * 512 + j]);
            float xm = float(rot_buf[(19 - b) * 512 + j]);
            float e = xp + xm;
            ev[b - 1] = e;
            od[b - 1] = xp - xm;
            sum_e += e;
        }
        r_out[o_row + j] = bfloat(DHT19_COS[0] * sum_e);
        float c0x0 = DHT19_COS[0] * x0;
        #pragma clang loop unroll(full)
        for (uint a = 1; a <= 9; ++a) {
            float cs = c0x0;
            float ss = 0.0f;
            uint idx = a;
            #pragma clang loop unroll(full)
            for (uint b = 0; b < 9; ++b) {
                cs += DHT19_COS[idx] * ev[b];
                ss += DHT19_SIN[idx] * od[b];
                idx += a;
                if (idx >= 19) idx -= 19;
            }
            r_out[o_row + a * 512 + j] = bfloat(cs + ss);
            r_out[o_row + (19 - a) * 512 + j] = bfloat(cs - ss);
        }
    }
"""

_NAX_SWIGLU_3X_Q8_SRC = """
    // Supports INTER_DIM = 6144 (3 * 2048) and 12288 (3 * 4096) via exact H_{BLK} (x) DHT_3!
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint BLK = INTER_DIM / 3;
    constexpr uint N_B128 = INTER_DIM / 128;
    threadgroup float sg_buf[8];
    threadgroup bfloat rot_buf[INTER_DIM];

    uint g_row = t * (INTER_DIM * 2);
    uint u_row = g_row + INTER_DIM;
    for (uint kb = sg; kb < N_B128; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (BLK == 2048) {
        uint half_id = lane >> 4; uint h = lane & 15;
        for (uint blk = 0; blk < 3; ++blk) {
            uint base = blk * 2048;
            for (uint j0 = sg * 2; j0 < 128; j0 += 16) {
                uint j = j0 + half_id;
                float v = float(rot_buf[base + h * 128 + j]);
                fwht16_sublanes(v, lane);
                rot_buf[base + h * 128 + j] = bfloat(v);
            }
        }
    } else if (BLK == 4096) {
        for (uint blk = 0; blk < 3; ++blk) {
            uint base = blk * 4096;
            for (uint j = sg; j < 128; j += 8) {
                float v = float(rot_buf[base + lane * 128 + j]);
                fwht32_lanes(v, lane);
                rot_buf[base + lane * 128 + j] = bfloat(v);
            }
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float local_max = 0.0f;
    for (uint i = tid; i < BLK; i += 256) {
        float x0 = float(rot_buf[0*BLK+i]), x1 = float(rot_buf[1*BLK+i]), x2 = float(rot_buf[2*BLK+i]);
        dht3_inplace(x0, x1, x2);
        rot_buf[0*BLK+i] = bfloat(x0); rot_buf[1*BLK+i] = bfloat(x1); rot_buf[2*BLK+i] = bfloat(x2);
        local_max = metal::max(local_max, metal::max(metal::abs(x0), metal::max(metal::abs(x1), metal::abs(x2))));
    }
    float sg_max = metal::simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = metal::simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = metal::max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;
    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint o4_row = t * (INTER_DIM / 4);
    for (uint i4 = tid; i4 < INTER_DIM / 4; i4 += 256) {
        uint i = i4 * 4;
        q4[o4_row + i4] = char4(
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+0])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+1])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+2])*inv_s), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(rot_buf[i+3])*inv_s), -127.0f, 127.0f))
        );
    }
"""

_NAX_SWIGLU_3X_BF16_SRC = """
    uint T_LEN = uint(gu_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    constexpr uint BLK = INTER_DIM / 3;
    constexpr uint N_B128 = INTER_DIM / 128;
    threadgroup bfloat rot_buf[INTER_DIM];

    uint g_row = t * (INTER_DIM * 2);
    uint u_row = g_row + INTER_DIM;
    uint o_row = t * INTER_DIM;
    for (uint kb = sg; kb < N_B128; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + metal::exp(metal::clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + metal::exp(metal::clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + metal::exp(metal::clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + metal::exp(metal::clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (BLK == 2048) {
        uint half_id = lane >> 4; uint h = lane & 15;
        for (uint blk = 0; blk < 3; ++blk) {
            uint base = blk * 2048;
            for (uint j0 = sg * 2; j0 < 128; j0 += 16) {
                uint j = j0 + half_id;
                float v = float(rot_buf[base + h * 128 + j]);
                fwht16_sublanes(v, lane);
                rot_buf[base + h * 128 + j] = bfloat(v);
            }
        }
    } else if (BLK == 4096) {
        for (uint blk = 0; blk < 3; ++blk) {
            uint base = blk * 4096;
            for (uint j = sg; j < 128; j += 8) {
                float v = float(rot_buf[base + lane * 128 + j]);
                fwht32_lanes(v, lane);
                rot_buf[base + lane * 128 + j] = bfloat(v);
            }
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < BLK; i += 256) {
        float x0 = float(rot_buf[0*BLK+i]), x1 = float(rot_buf[1*BLK+i]), x2 = float(rot_buf[2*BLK+i]);
        dht3_inplace(x0, x1, x2);
        r_out[o_row+0*BLK+i] = bfloat(x0); r_out[o_row+1*BLK+i] = bfloat(x1); r_out[o_row+2*BLK+i] = bfloat(x2);
    }
"""

_NAX_Q_NORM_ROPE_PACK_SRC = """
    uint B = uint(g_idx_shape[0]);
    uint L = uint(g_idx_shape[1]);
    constexpr uint HALF_D = HEAD_DIM / 2;
    constexpr uint PAIRS_PER_LANE = HALF_D / 32;

    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    uint h = threadgroup_position_in_grid.x * SG_PER_TG + sg;
    uint l = threadgroup_position_in_grid.y;
    uint b = threadgroup_position_in_grid.z;
    if (b >= B || l >= L || h >= H_Q) return;

    int tok = g_idx[b * L + l];
    uint out_base = ((b * H_Q + h) * L + l) * HEAD_DIM;
    if (tok < 0) {
        device bfloat4* qo4 = reinterpret_cast<device bfloat4*>(q_out + out_base);
        qo4[lane] = bfloat4(bfloat(0));
        return;
    }

    uint t = uint(tok);
    uint in_base = t * IN_STRIDE + h * HEAD_DIM;
    float x1[PAIRS_PER_LANE];
    float x2[PAIRS_PER_LANE];
    float sq = 0.0f;
    #pragma clang loop unroll(full)
    for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
        uint i = lane + p * 32;
        float a = float(qkv[in_base + i]);
        float c_v = float(qkv[in_base + i + HALF_D]);
        x1[p] = a; x2[p] = c_v;
        sq += a * a + c_v * c_v;
    }
    if (HAS_NORM) {
        float total_sq = metal::simd_sum(sq);
        float inv_rms = metal::rsqrt(total_sq / float(HEAD_DIM) + eps_arr[0]);
        #pragma clang loop unroll(full)
        for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
            uint i = lane + p * 32;
            x1[p] = x1[p] * inv_rms * float(q_norm_w[i]);
            x2[p] = x2[p] * inv_rms * float(q_norm_w[i + HALF_D]);
        }
    }
    uint pos_off = uint(pos[t]) * HALF_D;
    #pragma clang loop unroll(full)
    for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
        uint i = lane + p * 32;
        float c = cos_tab[pos_off + i];
        float s = sin_tab[pos_off + i];
        q_out[out_base + i]          = bfloat(x1[p] * c - x2[p] * s);
        q_out[out_base + i + HALF_D] = bfloat(x2[p] * c + x1[p] * s);
    }
"""

_NAX_KV_NORM_ROPE_PACK_SRC = """
    uint B = uint(g_idx_shape[0]);
    uint L = uint(g_idx_shape[1]);
    uint P = uint(k_pref_shape[2]);
    uint PL = P + L;
    constexpr uint HALF_D = HEAD_DIM / 2;
    constexpr uint PAIRS_PER_LANE = HALF_D / 32;

    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    uint h = threadgroup_position_in_grid.x * SG_PER_TG + sg;
    uint pl = threadgroup_position_in_grid.y;
    uint b = threadgroup_position_in_grid.z;
    if (b >= B || pl >= PL || h >= H_KV) return;

    uint out_base = ((b * H_KV + h) * PL + pl) * HEAD_DIM;
    if (pl < P) {
        uint pref_base = (h * P + pl) * HEAD_DIM + lane * 4;
        device bfloat4* ko4 = reinterpret_cast<device bfloat4*>(k_out + out_base);
        device bfloat4* vo4 = reinterpret_cast<device bfloat4*>(v_out + out_base);
        ko4[lane] = bfloat4(k_pref[pref_base+0], k_pref[pref_base+1], k_pref[pref_base+2], k_pref[pref_base+3]);
        vo4[lane] = bfloat4(v_pref[pref_base+0], v_pref[pref_base+1], v_pref[pref_base+2], v_pref[pref_base+3]);
        return;
    }

    uint l = pl - P;
    int tok = g_idx[b * L + l];
    if (tok < 0) {
        device bfloat4* ko4 = reinterpret_cast<device bfloat4*>(k_out + out_base);
        device bfloat4* vo4 = reinterpret_cast<device bfloat4*>(v_out + out_base);
        ko4[lane] = bfloat4(bfloat(0));
        vo4[lane] = bfloat4(bfloat(0));
        return;
    }

    uint t = uint(tok);
    uint k_base = t * IN_STRIDE + K_OFF + h * HEAD_DIM;
    uint v_base = t * IN_STRIDE + V_OFF + h * HEAD_DIM;
    float kx1[PAIRS_PER_LANE];
    float kx2[PAIRS_PER_LANE];
    float sq = 0.0f;
    #pragma clang loop unroll(full)
    for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
        uint i = lane + p * 32;
        float a = float(qkv[k_base + i]);
        float c_v = float(qkv[k_base + i + HALF_D]);
        kx1[p] = a; kx2[p] = c_v;
        sq += a * a + c_v * c_v;
    }
    if (HAS_NORM) {
        float total_sq = metal::simd_sum(sq);
        float inv_rms = metal::rsqrt(total_sq / float(HEAD_DIM) + eps_arr[0]);
        #pragma clang loop unroll(full)
        for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
            uint i = lane + p * 32;
            kx1[p] = kx1[p] * inv_rms * float(k_norm_w[i]);
            kx2[p] = kx2[p] * inv_rms * float(k_norm_w[i + HALF_D]);
        }
    }
    uint pos_off = uint(pos[t]) * HALF_D;
    #pragma clang loop unroll(full)
    for (uint p = 0; p < PAIRS_PER_LANE; ++p) {
        uint i = lane + p * 32;
        float c = cos_tab[pos_off + i];
        float s = sin_tab[pos_off + i];
        k_out[out_base + i]          = bfloat(kx1[p] * c - kx2[p] * s);
        k_out[out_base + i + HALF_D] = bfloat(kx2[p] * c + kx1[p] * s);
    }
    uint v_off4 = v_base + lane * 4;
    device bfloat4* vo4 = reinterpret_cast<device bfloat4*>(v_out + out_base);
    vo4[lane] = bfloat4(qkv[v_off4+0], qkv[v_off4+1], qkv[v_off4+2], qkv[v_off4+3]);
"""

_NAX_ADD_RMSNORM_FINAL_SRC = """
    uint T_LEN = uint(x_shape[0]);
    uint t = threadgroup_position_in_grid.x;
    if (t >= T_LEN) return;
    uint tid = thread_index_in_threadgroup;
    uint lane = thread_index_in_simdgroup;
    uint sg = simdgroup_index_in_threadgroup;
    threadgroup float sg_buf[8];
    threadgroup float h_buf[D_MODEL];

    uint row_base = t * D_MODEL;
    float local_sq = 0.0f;
    for (uint i = tid * 4; i < D_MODEL; i += 1024) {
        uint idx = row_base + i;
        float v0 = float(x[idx+0]) + float(res[idx+0]);
        float v1 = float(x[idx+1]) + float(res[idx+1]);
        float v2 = float(x[idx+2]) + float(res[idx+2]);
        float v3 = float(x[idx+3]) + float(res[idx+3]);
        h_buf[i+0] = v0; h_buf[i+1] = v1; h_buf[i+2] = v2; h_buf[i+3] = v3;
        local_sq += v0*v0 + v1*v1 + v2*v2 + v3*v3;
    }
    float sg_val = metal::simd_sum(local_sq);
    if (lane == 0) sg_buf[sg] = sg_val;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = metal::simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);
    float inv_rms = metal::rsqrt(total_sq / float(D_MODEL) + eps_arr[0]);

    for (uint i = tid * 4; i < D_MODEL; i += 1024) {
        uint idx = row_base + i;
        norm_out[idx+0] = bfloat(h_buf[i+0] * inv_rms * float(weight[i+0]));
        norm_out[idx+1] = bfloat(h_buf[i+1] * inv_rms * float(weight[i+1]));
        norm_out[idx+2] = bfloat(h_buf[i+2] * inv_rms * float(weight[i+2]));
        norm_out[idx+3] = bfloat(h_buf[i+3] * inv_rms * float(weight[i+3]));
    }
"""

_NAX_UNPACK_VEC4_SRC = """
    uint T_B = uint(map_bl_shape[0]);
    uint L = uint(ob_shape[2]);
    uint d4 = thread_position_in_grid.x;
    uint t = thread_position_in_grid.y;
    constexpr uint TOTAL_D = H_Q * HEAD_DIM;
    uint d_flat = d4 * 4;
    if (t >= T_B || d_flat >= TOTAL_D) return;
    uint h = d_flat / HEAD_DIM;
    uint d = d_flat - h * HEAD_DIM;
    uint bl = uint(map_bl[t]);
    uint b = bl / L;
    uint l = bl - b * L;
    uint in_base = ((b * H_Q + h) * L + l) * HEAD_DIM + d;
    device bfloat4* o4 = reinterpret_cast<device bfloat4*>(out);
    o4[t * (TOTAL_D / 4) + d4] = bfloat4(ob[in_base+0], ob[in_base+1], ob[in_base+2], ob[in_base+3]);
"""


def _get_nax_kernels() -> dict[str, Any]:
    global _NAX_KERNELS
    if _NAX_KERNELS is not None:
        return _NAX_KERNELS
    _NAX_KERNELS = {
        "w8a8_64x128_4": _make_nax_w8a8_kernel(64, 128, 4, 8, "memstation_nax_w8a8_sw8_64x128_4"),
        "w8a8_32x128_4": _make_nax_w8a8_kernel(32, 128, 4, 1, "memstation_nax_w8a8_32x128_4"),
        "w8a8_32x32_1": _make_nax_w8a8_kernel(32, 32, 1, 1, "memstation_nax_w8a8_32x32_1"),
        "w8a16_64x128_4": _make_nax_w8a16_kernel(64, 128, 4, "memstation_nax_w8a16_64x128_4"),
        "w8a16_32x128_4": _make_nax_w8a16_kernel(32, 128, 4, "memstation_nax_w8a16_32x128_4"),
        "add_rmsnorm_rot_q8": mx.fast.metal_kernel(
            name="memstation_nax_add_rmsnorm_rot_q8",
            input_names=["x", "res", "weight", "eps_arr"],
            output_names=["h_out", "q_out", "sx"],
            source=_NAX_ADD_RMSNORM_ROT_Q8_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "add_rmsnorm_rot_bf16": mx.fast.metal_kernel(
            name="memstation_nax_add_rmsnorm_rot_bf16",
            input_names=["x", "res", "weight", "eps_arr"],
            output_names=["h_out", "r_out"],
            source=_NAX_ADD_RMSNORM_ROT_BF16_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "sdpa_unpack_rot_q8": mx.fast.metal_kernel(
            name="memstation_nax_sdpa_unpack_rot_q8",
            input_names=["ob", "map_bl"],
            output_names=["q_out", "sx"],
            source=_NAX_SDPA_UNPACK_ROT_Q8_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "rot_bf16_pow2": mx.fast.metal_kernel(
            name="memstation_nax_rot_bf16_pow2",
            input_names=["x"],
            output_names=["r_out"],
            source=_NAX_ROT_BF16_POW2_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_3072_q8": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_3072_q8",
            input_names=["gu"],
            output_names=["q_out", "sx"],
            source=_NAX_SWIGLU_3072_Q8_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_3072_bf16": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_3072_bf16",
            input_names=["gu"],
            output_names=["r_out"],
            source=_NAX_SWIGLU_3072_BF16_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_9728_q8": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_9728_q8",
            input_names=["gu"],
            output_names=["q_out", "sx"],
            source=_NAX_SWIGLU_9728_Q8_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_9728_bf16": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_9728_bf16",
            input_names=["gu"],
            output_names=["r_out"],
            source=_NAX_SWIGLU_9728_BF16_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_3x_q8": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_3x_q8",
            input_names=["gu"],
            output_names=["q_out", "sx"],
            source=_NAX_SWIGLU_3X_Q8_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "swiglu_3x_bf16": mx.fast.metal_kernel(
            name="memstation_nax_swiglu_3x_bf16",
            input_names=["gu"],
            output_names=["r_out"],
            source=_NAX_SWIGLU_3X_BF16_SRC,
            header=_NAX_FWHT_HEADER,
        ),
        "q_norm_rope_pack": mx.fast.metal_kernel(
            name="memstation_nax_q_norm_rope_pack",
            input_names=["qkv", "q_norm_w", "g_idx", "pos", "cos_tab", "sin_tab", "eps_arr"],
            output_names=["q_out"],
            source=_NAX_Q_NORM_ROPE_PACK_SRC,
        ),
        "kv_norm_rope_pack": mx.fast.metal_kernel(
            name="memstation_nax_kv_norm_rope_pack",
            input_names=["qkv", "k_norm_w", "k_pref", "v_pref", "g_idx", "pos", "cos_tab", "sin_tab", "eps_arr"],
            output_names=["k_out", "v_out"],
            source=_NAX_KV_NORM_ROPE_PACK_SRC,
        ),
        "add_rmsnorm_final": mx.fast.metal_kernel(
            name="memstation_nax_add_rmsnorm_final",
            input_names=["x", "res", "weight", "eps_arr"],
            output_names=["norm_out"],
            source=_NAX_ADD_RMSNORM_FINAL_SRC,
        ),
        "unpack_vec4": mx.fast.metal_kernel(
            name="memstation_nax_unpack_vec4",
            input_names=["ob", "map_bl"],
            output_names=["out"],
            source=_NAX_UNPACK_VEC4_SRC,
        ),
    }
    return _NAX_KERNELS


def _nax_w8a8_linear(x_i8: mx.array, sx: mx.array, w_i8: mx.array, sw: mx.array) -> mx.array:
    kerns = _get_nax_kernels()
    m_rows, n_cols = int(x_i8.shape[0]), int(w_i8.shape[0])
    if m_rows >= 64 and n_cols >= 128:
        bm, bn, nsg, kern = 64, 128, 4, kerns["w8a8_64x128_4"]
    elif m_rows >= 32 and n_cols >= 128:
        bm, bn, nsg, kern = 32, 128, 4, kerns["w8a8_32x128_4"]
    else:
        bm, bn, nsg, kern = 32, 32, 1, kerns["w8a8_32x32_1"]
    grid = (((n_cols + bn - 1) // bn) * (nsg * 32), (m_rows + bm - 1) // bm, 1)
    return kern(
        inputs=[x_i8, w_i8, sx, sw],
        grid=grid,
        threadgroup=(nsg * 32, 1, 1),
        output_shapes=[(m_rows, n_cols)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_w8a16_linear(x_rot_bf16: mx.array, w_i8: mx.array, sw: mx.array) -> mx.array:
    kerns = _get_nax_kernels()
    m_rows, n_cols = int(x_rot_bf16.shape[0]), int(w_i8.shape[0])
    if m_rows >= 48:
        bm, bn, nsg, kern = 64, 128, 4, kerns["w8a16_64x128_4"]
    else:
        bm, bn, nsg, kern = 32, 128, 4, kerns["w8a16_32x128_4"]
    grid = (((n_cols + bn - 1) // bn) * (nsg * 32), (m_rows + bm - 1) // bm, 1)
    return kern(
        inputs=[x_rot_bf16, w_i8, sw],
        grid=grid,
        threadgroup=(nsg * 32, 1, 1),
        output_shapes=[(m_rows, n_cols)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_add_rmsnorm_rot_q8(x: mx.array, res: mx.array, weight: mx.array, eps_arr: mx.array):
    t_len, d_model = int(x.shape[0]), int(x.shape[1])
    return _get_nax_kernels()["add_rmsnorm_rot_q8"](
        inputs=[x, res, weight, eps_arr],
        template=[("D_MODEL", d_model)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, d_model), (t_len, d_model), (t_len,)],
        output_dtypes=[mx.bfloat16, mx.int8, mx.float32],
    )


def _nax_add_rmsnorm_rot_bf16(x: mx.array, res: mx.array, weight: mx.array, eps_arr: mx.array):
    t_len, d_model = int(x.shape[0]), int(x.shape[1])
    return _get_nax_kernels()["add_rmsnorm_rot_bf16"](
        inputs=[x, res, weight, eps_arr],
        template=[("D_MODEL", d_model)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, d_model), (t_len, d_model)],
        output_dtypes=[mx.bfloat16, mx.bfloat16],
    )


def _nax_sdpa_unpack_rot_q8(ob: mx.array, map_bl: mx.array):
    _, h_q, _, _ = ob.shape
    t_b = int(map_bl.shape[0])
    return _get_nax_kernels()["sdpa_unpack_rot_q8"](
        inputs=[ob, map_bl],
        template=[("H_Q", int(h_q))],
        grid=(t_b * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_b, int(h_q) * 128), (t_b,)],
        output_dtypes=[mx.int8, mx.float32],
    )


def _nax_rot_bf16_pow2(x: mx.array) -> mx.array:
    t_len, d_dim = int(x.shape[0]), int(x.shape[1])
    return _get_nax_kernels()["rot_bf16_pow2"](
        inputs=[x],
        template=[("D_DIM", d_dim)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, d_dim)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_swiglu_rot_q8(gu: mx.array):
    kerns = _get_nax_kernels()
    t_len, two_i = int(gu.shape[0]), int(gu.shape[1])
    inter = two_i // 2
    if inter == 3072:
        return kerns["swiglu_3072_q8"](
            inputs=[gu],
            grid=(t_len * 256, 1, 1),
            threadgroup=(256, 1, 1),
            output_shapes=[(t_len, 3072), (t_len,)],
            output_dtypes=[mx.int8, mx.float32],
        )
    if inter == 9728:
        return kerns["swiglu_9728_q8"](
            inputs=[gu],
            grid=(t_len * 256, 1, 1),
            threadgroup=(256, 1, 1),
            output_shapes=[(t_len, 9728), (t_len,)],
            output_dtypes=[mx.int8, mx.float32],
        )
    return kerns["swiglu_3x_q8"](
        inputs=[gu],
        template=[("INTER_DIM", inter)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, inter), (t_len,)],
        output_dtypes=[mx.int8, mx.float32],
    )


def _nax_swiglu_rot_bf16(gu: mx.array) -> mx.array:
    kerns = _get_nax_kernels()
    t_len, two_i = int(gu.shape[0]), int(gu.shape[1])
    inter = two_i // 2
    if inter == 3072:
        return kerns["swiglu_3072_bf16"](
            inputs=[gu],
            grid=(t_len * 256, 1, 1),
            threadgroup=(256, 1, 1),
            output_shapes=[(t_len, 3072)],
            output_dtypes=[mx.bfloat16],
        )[0]
    if inter == 9728:
        return kerns["swiglu_9728_bf16"](
            inputs=[gu],
            grid=(t_len * 256, 1, 1),
            threadgroup=(256, 1, 1),
            output_shapes=[(t_len, 9728)],
            output_dtypes=[mx.bfloat16],
        )[0]
    return kerns["swiglu_3x_bf16"](
        inputs=[gu],
        template=[("INTER_DIM", inter)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, inter)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_q_norm_rope_pack(
    qkv: mx.array,
    q_norm_w: mx.array,
    g_idx: mx.array,
    pos: mx.array,
    cos_tab: mx.array,
    sin_tab: mx.array,
    eps_arr: mx.array,
    h_q: int,
    head_dim: int,
    has_norm: bool,
) -> mx.array:
    bsz, seq_l = int(g_idx.shape[0]), int(g_idx.shape[1])
    in_stride = int(qkv.shape[-1])
    sg_per_tg = min(8, h_q)
    tg_x = sg_per_tg * 32
    groups_x = (h_q + sg_per_tg - 1) // sg_per_tg
    return _get_nax_kernels()["q_norm_rope_pack"](
        inputs=[qkv, q_norm_w, g_idx, pos, cos_tab, sin_tab, eps_arr],
        template=[
            ("H_Q", h_q),
            ("HEAD_DIM", head_dim),
            ("IN_STRIDE", in_stride),
            ("HAS_NORM", bool(has_norm)),
            ("SG_PER_TG", sg_per_tg),
        ],
        grid=(groups_x * tg_x, seq_l, bsz),
        threadgroup=(tg_x, 1, 1),
        output_shapes=[(bsz, h_q, seq_l, head_dim)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_kv_norm_rope_pack(
    qkv: mx.array,
    k_norm_w: mx.array,
    k_pref: mx.array,
    v_pref: mx.array,
    g_idx: mx.array,
    pos: mx.array,
    cos_tab: mx.array,
    sin_tab: mx.array,
    eps_arr: mx.array,
    h_kv: int,
    head_dim: int,
    k_off: int,
    v_off: int,
    has_norm: bool,
) -> tuple[mx.array, mx.array]:
    bsz, seq_l = int(g_idx.shape[0]), int(g_idx.shape[1])
    p_len = int(k_pref.shape[2])
    in_stride = int(qkv.shape[-1])
    sg_per_tg = min(4, h_kv)
    tg_x = sg_per_tg * 32
    groups_x = (h_kv + sg_per_tg - 1) // sg_per_tg
    ko, vo = _get_nax_kernels()["kv_norm_rope_pack"](
        inputs=[qkv, k_norm_w, k_pref, v_pref, g_idx, pos, cos_tab, sin_tab, eps_arr],
        template=[
            ("H_KV", h_kv),
            ("HEAD_DIM", head_dim),
            ("IN_STRIDE", in_stride),
            ("K_OFF", k_off),
            ("V_OFF", v_off),
            ("HAS_NORM", bool(has_norm)),
            ("SG_PER_TG", sg_per_tg),
        ],
        grid=(groups_x * tg_x, p_len + seq_l, bsz),
        threadgroup=(tg_x, 1, 1),
        output_shapes=[(bsz, h_kv, p_len + seq_l, head_dim), (bsz, h_kv, p_len + seq_l, head_dim)],
        output_dtypes=[mx.bfloat16, mx.bfloat16],
    )
    return ko, vo


def _nax_add_rmsnorm_final(x: mx.array, res: mx.array, weight: mx.array, eps_arr: mx.array) -> mx.array:
    t_len, d_model = int(x.shape[0]), int(x.shape[1])
    return _get_nax_kernels()["add_rmsnorm_final"](
        inputs=[x, res, weight, eps_arr],
        template=[("D_MODEL", d_model)],
        grid=(t_len * 256, 1, 1),
        threadgroup=(256, 1, 1),
        output_shapes=[(t_len, d_model)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _nax_unpack_vec4(ob: mx.array, map_bl: mx.array) -> mx.array:
    _, h_q, _, head_dim = ob.shape
    t_b = int(map_bl.shape[0])
    total_d = int(h_q) * int(head_dim)
    gx = total_d // 4
    return _get_nax_kernels()["unpack_vec4"](
        inputs=[ob, map_bl],
        template=[("H_Q", int(h_q)), ("HEAD_DIM", int(head_dim))],
        grid=(gx, t_b, 1),
        threadgroup=(min(256, gx), 1, 1),
        output_shapes=[(t_b, total_d)],
        output_dtypes=[mx.bfloat16],
    )[0]


def _probe_metal4_nax() -> bool:
    """Detect whether the current Apple Silicon GPU supports fast Metal 4 NAX
    INT8xINT8->INT32 tensor ops and verify both numerical correctness and a
    real >=1.15x throughput advantage over MLX mxfp8 quantized_matmul."""
    global _NAX_PROBE_RESULT
    if _NAX_PROBE_RESULT is not None:
        return _NAX_PROBE_RESULT
    with _NAX_PROBE_LOCK:
        if _NAX_PROBE_RESULT is not None:
            return _NAX_PROBE_RESULT
        if not hasattr(mx.fast, "metal_kernel"):
            _NAX_PROBE_RESULT = False
            return False
        try:
            # 1. Numerical self-check on W8A8 and W8A16 Metal 4 matmul2d kernels.
            a_i8 = mx.random.randint(-64, 65, (64, 128)).astype(mx.int8)
            b_i8 = mx.random.randint(-64, 65, (128, 128)).astype(mx.int8)
            sx = mx.full((64,), 0.01, dtype=mx.float32)
            sw = mx.full((128,), 0.02, dtype=mx.float32)
            out_i8 = _nax_w8a8_linear(a_i8, sx, b_i8, sw)
            ref_i8 = (a_i8.astype(mx.float32) @ b_i8.astype(mx.float32).T) * (0.01 * 0.02)
            a_bf = (a_i8.astype(mx.float32) * 0.01).astype(mx.bfloat16)
            out_16 = _nax_w8a16_linear(a_bf, b_i8, sw)
            mx.eval(out_i8, ref_i8, out_16)
            ref_rms = mx.maximum(mx.sqrt(mx.mean(ref_i8 * ref_i8)), 1e-6)
            rel_i8 = float(mx.sqrt(mx.mean((out_i8.astype(mx.float32) - ref_i8) ** 2)) / ref_rms)
            rel_16 = float(mx.sqrt(mx.mean((out_16.astype(mx.float32) - ref_i8) ** 2)) / ref_rms)
            if not (math.isfinite(rel_i8) and math.isfinite(rel_16)) or rel_i8 > 0.02 or rel_16 > 0.02:
                _NAX_PROBE_RESULT = False
                return False

            # 2. Pipelined single-sync micro-benchmark against mxfp8 to ensure NAX hardware
            #    acceleration is actually present without host-sync or cold-clock noise
            #    (avoids enabling software-emulated INT8 matmul2d on non-NAX GPUs).
            m_b, k_b, n_b = 2048, 2560, 4096
            pa = mx.random.randint(-127, 128, (m_b, k_b)).astype(mx.int8)
            pb = mx.random.randint(-127, 128, (n_b, k_b)).astype(mx.int8)
            psx = mx.full((m_b,), 0.01, dtype=mx.float32)
            psw = mx.full((n_b,), 0.01, dtype=mx.float32)
            x_bf = mx.random.normal((m_b, k_b)).astype(mx.bfloat16)
            w_bf = mx.random.normal((n_b, k_b)).astype(mx.bfloat16)
            wq, ws = mx.quantize(w_bf, group_size=32, bits=8, mode="mxfp8")
            mx.eval(pa, pb, psx, psw, x_bf, wq, ws)

            for _ in range(2):
                mx.eval(
                    _nax_w8a8_linear(pa, psx, pb, psw),
                    mx.quantized_matmul(x_bf, wq, ws, None, transpose=True, group_size=32, bits=8, mode="mxfp8"),
                )

            best_mx = float("inf")
            best_nax = float("inf")
            for _ in range(2):
                t0 = time.perf_counter()
                mx.eval(
                    *[
                        mx.quantized_matmul(x_bf, wq, ws, None, transpose=True, group_size=32, bits=8, mode="mxfp8")
                        for _ in range(6)
                    ]
                )
                best_mx = min(best_mx, time.perf_counter() - t0)

                t0 = time.perf_counter()
                mx.eval(*[_nax_w8a8_linear(pa, psx, pb, psw) for _ in range(6)])
                best_nax = min(best_nax, time.perf_counter() - t0)

            _NAX_PROBE_RESULT = best_nax > 0.0 and (best_mx / best_nax) >= 1.15
            return _NAX_PROBE_RESULT
        except Exception:
            _NAX_PROBE_RESULT = False
            return False


def _supports_nax_int8(model_core: Any, model_args: Any) -> bool:
    """Verify every Transformer layer matches exact dimensions and bias-free SwiGLU/GQA
    supported by our full-row orthogonal Metal 4 NAX W8A8 kernels."""
    if not _supports_packed_sdpa(model_core, model_args):
        return False
    layers = getattr(model_core, "layers", None)
    if not layers:
        return False
    ref_rope: tuple[int, float, float] | None = None
    for layer in layers:
        attn = layer.self_attn
        mlp = layer.mlp
        if not all(hasattr(mlp, a) for a in ("gate_proj", "up_proj", "down_proj")):
            return False
        for proj in (attn.q_proj, attn.k_proj, attn.v_proj, attn.o_proj, mlp.gate_proj, mlp.up_proj, mlp.down_proj):
            if getattr(proj, "bias", None) is not None:
                return False
        n_heads = int(attn.n_heads)
        n_kv = int(attn.n_kv_heads)
        q_out = int(attn.q_proj.weight.shape[0])
        head_dim = q_out // n_heads
        if head_dim != 128 or n_heads not in (8, 16, 32) or n_kv <= 0:
            return False
        d_model = int(layer.input_layernorm.weight.shape[0])
        if d_model not in (1024, 2048, 2560, 4096):
            return False
        inter_dim = int(mlp.gate_proj.weight.shape[0])
        if inter_dim not in (3072, 6144, 9728, 12288):
            return False
        rope = attn.rope
        if getattr(rope, "_freqs", None) is not None:
            return False
        sig = (int(rope.dims), float(rope.base), float(rope.scale))
        if ref_rope is None:
            ref_rope = sig
        elif sig != ref_rope:
            return False
    return True


def _dequant_concat_f32(projs: list[Any]) -> mx.array:
    dense: list[mx.array] = []
    for proj in projs:
        if isinstance(proj, nn.QuantizedLinear):
            dm = mx.dequantize(
                proj.weight,
                proj.scales,
                proj.biases,
                group_size=proj.group_size,
                bits=proj.bits,
                mode=proj.mode,
            ).astype(mx.float32)
        else:
            dm = proj.weight.astype(mx.float32)
        dense.append(dm)
    return mx.concatenate(dense, axis=0)


def _quantize_rotated_weight_i8(projs: list[Any]) -> tuple[mx.array, mx.array]:
    w_rot = _nax_rotate_weight(_dequant_concat_f32(projs))
    sw = mx.maximum(mx.max(mx.abs(w_rot), axis=1) / 127.0, 1e-8).astype(mx.float32)
    w_i8 = mx.clip(mx.round(w_rot / sw[:, None]), -127.0, 127.0).astype(mx.int8)
    mx.eval(w_i8, sw)
    return w_i8, sw


class _NAXLayerPlan:
    __slots__ = (
        "n_heads",
        "n_kv",
        "head_dim",
        "scale",
        "k_off",
        "v_off",
        "qkv_w",
        "qkv_s",
        "o_w",
        "o_s",
        "gu_w",
        "gu_s",
        "down_w",
        "down_s",
        "in_ln_w",
        "post_ln_w",
        "has_qn",
        "has_kn",
        "q_norm_w",
        "k_norm_w",
    )

    def __init__(self, layer: Any):
        attn = layer.self_attn
        mlp = layer.mlp
        self.n_heads = int(attn.n_heads)
        self.n_kv = int(attn.n_kv_heads)
        self.head_dim = int(attn.q_proj.weight.shape[0]) // self.n_heads
        self.scale = float(attn.scale)
        self.k_off = self.n_heads * self.head_dim
        self.v_off = (self.n_heads + self.n_kv) * self.head_dim

        self.qkv_w, self.qkv_s = _quantize_rotated_weight_i8([attn.q_proj, attn.k_proj, attn.v_proj])
        self.o_w, self.o_s = _quantize_rotated_weight_i8([attn.o_proj])
        self.gu_w, self.gu_s = _quantize_rotated_weight_i8([mlp.gate_proj, mlp.up_proj])
        self.down_w, self.down_s = _quantize_rotated_weight_i8([mlp.down_proj])

        self.in_ln_w = layer.input_layernorm.weight.astype(mx.bfloat16)
        self.post_ln_w = layer.post_attention_layernorm.weight.astype(mx.bfloat16)
        self.has_qn = hasattr(attn, "q_norm")
        self.has_kn = hasattr(attn, "k_norm")
        self.q_norm_w = (
            attn.q_norm.weight.astype(mx.bfloat16)
            if self.has_qn
            else mx.ones((self.head_dim,), dtype=mx.bfloat16)
        )
        self.k_norm_w = (
            attn.k_norm.weight.astype(mx.bfloat16)
            if self.has_kn
            else mx.ones((self.head_dim,), dtype=mx.bfloat16)
        )
        mx.eval(self.in_ln_w, self.post_ln_w, self.q_norm_w, self.k_norm_w)

        # Free original layer linear weights immediately so resident RAM stays ~1 byte/param.
        for attr in ("q_proj", "k_proj", "v_proj", "o_proj"):
            setattr(attn, attr, None)
        for attr in ("gate_proj", "up_proj", "down_proj"):
            setattr(mlp, attr, None)


def _pack_token_chunks(
    indexed_seqs: list[tuple[int, list[int]]],
    pack_limit: int,
) -> list[list[tuple[int, list[int]]]]:
    """Sort sequences by length and pack into token-budgeted chunks with 0% Linear/MLP padding."""
    ordered = sorted(indexed_seqs, key=lambda item: len(item[1]))
    chunks: list[list[tuple[int, list[int]]]] = []
    cur_chunk: list[tuple[int, list[int]]] = []
    cur_toks = 0
    for item in ordered:
        slen = len(item[1])
        if cur_chunk and cur_toks + slen > pack_limit:
            chunks.append(cur_chunk)
            cur_chunk = []
            cur_toks = 0
        cur_chunk.append(item)
        cur_toks += slen
    if cur_chunk:
        chunks.append(cur_chunk)
    return chunks


class _NAXCausalRunner:
    """Shared Metal 4 NAX W8A8/W8A16 + full-row orthogonal Hadamard/DHT runner
    for both causal rerankers (with shared prefix KV) and causal embeddings
    (prefix_len=0, W8A16 for short single queries and W8A8 for packed batches)."""

    def __init__(self, model_core: Any, rope_inv_freq: mx.array):
        self.model_core = model_core
        layers = model_core.layers
        self.hidden_size = int(layers[0].input_layernorm.weight.shape[0])
        eps_val = float(getattr(layers[0].input_layernorm, "eps", 1e-6))
        self.eps_arr = mx.array([eps_val], dtype=mx.float32)
        self.final_norm_w = model_core.norm.weight.astype(mx.bfloat16)
        self.rope_inv_freq = rope_inv_freq
        self.cos_tab: mx.array | None = None
        self.sin_tab: mx.array | None = None
        self.ensure_rope_lut(8192)
        mx.eval(self.eps_arr, self.final_norm_w)

        plans: list[_NAXLayerPlan] = [_NAXLayerPlan(layer) for layer in layers]
        last_pl = plans[-1]
        self.plans = plans
        self.last_q_w = last_pl.qkv_w[: last_pl.k_off]
        self.last_q_s = last_pl.qkv_s[: last_pl.k_off]
        self.last_kv_w = last_pl.qkv_w[last_pl.k_off :]
        self.last_kv_s = last_pl.qkv_s[last_pl.k_off :]
        self.empty_pref = mx.zeros((1, plans[0].n_kv, 0, plans[0].head_dim), dtype=mx.bfloat16)
        mx.eval(self.last_q_w, self.last_q_s, self.last_kv_w, self.last_kv_s, self.empty_pref)
        gc.collect()
        mx.clear_cache()

    def recommended_pack_limit(self, max_batch_tokens: int) -> int:
        cap = 8192 if self.hidden_size <= 1536 else 6144
        return min(cap, max(512, max_batch_tokens))

    def ensure_rope_lut(self, min_positions: int) -> None:
        if self.cos_tab is not None and int(self.cos_tab.shape[0]) >= min_positions:
            return
        cap = 8192
        while cap < min_positions:
            cap *= 2
        pos = mx.arange(cap, dtype=mx.float32)[:, None]
        ang = pos * self.rope_inv_freq[None, :]
        self.cos_tab = mx.cos(ang).astype(mx.float32)
        self.sin_tab = mx.sin(ang).astype(mx.float32)
        mx.eval(self.cos_tab, self.sin_tab)

    def prefill_w8a16(
        self,
        token_ids: list[int],
        base_kv: list[tuple[mx.array, mx.array]] | None = None,
    ) -> list[tuple[mx.array, mx.array]]:
        p_len = len(token_ids)
        if p_len == 0:
            return list(base_kv) if base_kv else []
        base_len = int(base_kv[0][0].shape[2]) if base_kv else 0
        self.ensure_rope_lut(base_len + p_len + 1)
        assert self.cos_tab is not None and self.sin_tab is not None

        tokens = mx.array(token_ids, dtype=mx.int32)
        pos_arr = mx.arange(base_len, base_len + p_len, dtype=mx.int32)
        g_idx = mx.arange(p_len, dtype=mx.int32)[None, :]
        m_bl = mx.arange(p_len, dtype=mx.int32)

        h = self.model_core.embed_tokens(tokens).astype(mx.bfloat16)
        zeros = mx.zeros_like(h)
        _, r_in = _nax_add_rmsnorm_rot_bf16(h, zeros, self.plans[0].in_ln_w, self.eps_arr)

        out_kv: list[tuple[mx.array, mx.array]] = []
        last_idx = len(self.plans) - 1
        for idx, pl in enumerate(self.plans):
            kp_base, vp_base = base_kv[idx] if base_kv else (self.empty_pref, self.empty_pref)
            qkv = _nax_w8a16_linear(r_in, pl.qkv_w, pl.qkv_s)
            qb = _nax_q_norm_rope_pack(
                qkv, pl.q_norm_w, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                self.eps_arr, pl.n_heads, pl.head_dim, pl.has_qn,
            )
            kb, vb = _nax_kv_norm_rope_pack(
                qkv, pl.k_norm_w, kp_base, vp_base, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                self.eps_arr, pl.n_kv, pl.head_dim, pl.k_off, pl.v_off, pl.has_kn,
            )
            out_kv.append((kb, vb))
            if idx == last_idx:
                break
            ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=pl.scale, mask="causal")
            out = _nax_unpack_vec4(ob, m_bl)
            attn_out = _nax_w8a16_linear(_nax_rot_bf16_pow2(out), pl.o_w, pl.o_s)
            h, gu_in = _nax_add_rmsnorm_rot_bf16(h, attn_out, pl.post_ln_w, self.eps_arr)
            gu = _nax_w8a16_linear(gu_in, pl.gu_w, pl.gu_s)
            mlp_out = _nax_w8a16_linear(_nax_swiglu_rot_bf16(gu), pl.down_w, pl.down_s)
            h, r_in = _nax_add_rmsnorm_rot_bf16(h, mlp_out, self.plans[idx + 1].in_ln_w, self.eps_arr)
        mx.eval(*[arr for pair in out_kv for arr in pair])
        return out_kv

    def forward_chunk_last_hidden(
        self,
        chunk: list[tuple[int, list[int]]],
        query_kv: list[tuple[mx.array, mx.array]] | None,
        prefix_len: int,
        max_bucket_docs: int,
        max_bucket_tokens: int,
        use_w8a16: bool = False,
    ) -> tuple[list[int], mx.array]:
        buckets = _build_attn_buckets(
            chunk,
            attn_pass_cost=ATTN_BUCKET_PASS_COST_TOKENS,
            max_bucket_docs=max_bucket_docs,
            max_bucket_tokens=max_bucket_tokens,
        )
        flat_ids: list[int] = []
        pos_list: list[int] = []
        bucket_meta: list[tuple[int, int, mx.array, mx.array, mx.array]] = []
        last_flat_indices: list[int] = []
        all_uids: list[int] = []

        offset = 0
        max_pos_seen = prefix_len
        for bucket in buckets:
            lens = [len(seq) for _, seq in bucket]
            raw_max = max(lens)
            max_len = ((raw_max + ATTN_PAD_ALIGN_TOKENS - 1) // ATTN_PAD_ALIGN_TOKENS) * ATTN_PAD_ALIGN_TOKENS
            bsz = len(bucket)
            gather_rows: list[list[int]] = []
            map_bl: list[int] = []
            last_pos_list: list[int] = []
            for b_idx, (uid, seq) in enumerate(bucket):
                slen = len(seq)
                start = offset
                flat_ids.extend(seq)
                pos_list.extend(range(prefix_len, prefix_len + slen))
                if prefix_len + slen > max_pos_seen:
                    max_pos_seen = prefix_len + slen
                gather_rows.append(list(range(start, start + slen)) + [-1] * (max_len - slen))
                base_b = b_idx * max_len
                map_bl.extend(range(base_b, base_b + slen))
                last_pos_list.append(slen - 1)
                last_flat_indices.append(start + slen - 1)
                all_uids.append(uid)
                offset += slen
            g_idx = mx.array(gather_rows, dtype=mx.int32)
            m_bl = mx.array(map_bl, dtype=mx.int32)
            lp = mx.array(last_pos_list, dtype=mx.int32)
            total_k = prefix_len + max_len
            k_idx = mx.arange(total_k)[None, :]
            m_last = (k_idx <= (lp + prefix_len)[:, None])[:, None, None, :]
            bucket_meta.append((bsz, max_len, g_idx, m_bl, m_last))

        self.ensure_rope_lut(max_pos_seen + 1)
        assert self.cos_tab is not None and self.sin_tab is not None

        tokens = mx.array(flat_ids, dtype=mx.int32)
        pos_arr = mx.array(pos_list, dtype=mx.int32)
        last_flat_arr = mx.array(last_flat_indices, dtype=mx.int32)
        pos_last = pos_arr[last_flat_arr]
        last_q_g_idx: list[mx.array] = []
        q_off = 0
        for bsz, _, _, _, _ in bucket_meta:
            last_q_g_idx.append(mx.arange(q_off, q_off + bsz, dtype=mx.int32)[:, None])
            q_off += bsz

        h = self.model_core.embed_tokens(tokens).astype(mx.bfloat16)
        zeros = mx.zeros_like(h)

        if use_w8a16:
            _, r_in = _nax_add_rmsnorm_rot_bf16(h, zeros, self.plans[0].in_ln_w, self.eps_arr)
            for idx in range(len(self.plans) - 1):
                pl = self.plans[idx]
                kp, vp = query_kv[idx] if query_kv is not None else (self.empty_pref, self.empty_pref)
                qkv = _nax_w8a16_linear(r_in, pl.qkv_w, pl.qkv_s)
                out_chunks: list[mx.array] = []
                for _, _, g_idx, m_bl, _ in bucket_meta:
                    qb = _nax_q_norm_rope_pack(
                        qkv, pl.q_norm_w, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                        self.eps_arr, pl.n_heads, pl.head_dim, pl.has_qn,
                    )
                    kb, vb = _nax_kv_norm_rope_pack(
                        qkv, pl.k_norm_w, kp, vp, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                        self.eps_arr, pl.n_kv, pl.head_dim, pl.k_off, pl.v_off, pl.has_kn,
                    )
                    ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=pl.scale, mask="causal")
                    out_chunks.append(_nax_unpack_vec4(ob, m_bl))
                out = mx.concatenate(out_chunks, axis=0) if len(out_chunks) > 1 else out_chunks[0]
                attn_out = _nax_w8a16_linear(_nax_rot_bf16_pow2(out), pl.o_w, pl.o_s)
                h, gu_in = _nax_add_rmsnorm_rot_bf16(h, attn_out, pl.post_ln_w, self.eps_arr)
                gu = _nax_w8a16_linear(gu_in, pl.gu_w, pl.gu_s)
                mlp_out = _nax_w8a16_linear(_nax_swiglu_rot_bf16(gu), pl.down_w, pl.down_s)
                h, r_in = _nax_add_rmsnorm_rot_bf16(h, mlp_out, self.plans[idx + 1].in_ln_w, self.eps_arr)
            pl = self.plans[-1]
            kp_last, vp_last = query_kv[-1] if query_kv is not None else (self.empty_pref, self.empty_pref)
            kv_full = _nax_w8a16_linear(r_in, self.last_kv_w, self.last_kv_s)
            h_last = h[last_flat_arr]
            q_last_in = _nax_w8a16_linear(r_in[last_flat_arr], self.last_q_w, self.last_q_s)
        else:
            _, q_in, sx = _nax_add_rmsnorm_rot_q8(h, zeros, self.plans[0].in_ln_w, self.eps_arr)
            for idx in range(len(self.plans) - 1):
                pl = self.plans[idx]
                kp, vp = query_kv[idx] if query_kv is not None else (self.empty_pref, self.empty_pref)
                qkv = _nax_w8a8_linear(q_in, sx, pl.qkv_w, pl.qkv_s)
                q8_chunks: list[mx.array] = []
                sx_chunks: list[mx.array] = []
                for _, _, g_idx, m_bl, _ in bucket_meta:
                    qb = _nax_q_norm_rope_pack(
                        qkv, pl.q_norm_w, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                        self.eps_arr, pl.n_heads, pl.head_dim, pl.has_qn,
                    )
                    kb, vb = _nax_kv_norm_rope_pack(
                        qkv, pl.k_norm_w, kp, vp, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                        self.eps_arr, pl.n_kv, pl.head_dim, pl.k_off, pl.v_off, pl.has_kn,
                    )
                    ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=pl.scale, mask="causal")
                    oq, os_ = _nax_sdpa_unpack_rot_q8(ob, m_bl)
                    q8_chunks.append(oq)
                    sx_chunks.append(os_)
                o_q8 = mx.concatenate(q8_chunks, axis=0) if len(q8_chunks) > 1 else q8_chunks[0]
                o_sx = mx.concatenate(sx_chunks, axis=0) if len(sx_chunks) > 1 else sx_chunks[0]

                attn_out = _nax_w8a8_linear(o_q8, o_sx, pl.o_w, pl.o_s)
                h, gu_in, gu_sx = _nax_add_rmsnorm_rot_q8(h, attn_out, pl.post_ln_w, self.eps_arr)
                gu = _nax_w8a8_linear(gu_in, gu_sx, pl.gu_w, pl.gu_s)
                d_q8, d_sx = _nax_swiglu_rot_q8(gu)
                mlp_out = _nax_w8a8_linear(d_q8, d_sx, pl.down_w, pl.down_s)
                h, q_in, sx = _nax_add_rmsnorm_rot_q8(h, mlp_out, self.plans[idx + 1].in_ln_w, self.eps_arr)
            pl = self.plans[-1]
            kp_last, vp_last = query_kv[-1] if query_kv is not None else (self.empty_pref, self.empty_pref)
            kv_full = _nax_w8a8_linear(q_in, sx, self.last_kv_w, self.last_kv_s)
            h_last = h[last_flat_arr]
            q_last_in = _nax_w8a8_linear(q_in[last_flat_arr], sx[last_flat_arr], self.last_q_w, self.last_q_s)

        out_last_chunks: list[mx.array] = []
        kv_v_off = pl.n_kv * pl.head_dim
        for (bsz, _, g_idx, _, m_last), q_g_idx in zip(bucket_meta, last_q_g_idx):
            qb = _nax_q_norm_rope_pack(
                q_last_in, pl.q_norm_w, q_g_idx, pos_last, self.cos_tab, self.sin_tab,
                self.eps_arr, pl.n_heads, pl.head_dim, pl.has_qn,
            )
            kb, vb = _nax_kv_norm_rope_pack(
                kv_full, pl.k_norm_w, kp_last, vp_last, g_idx, pos_arr, self.cos_tab, self.sin_tab,
                self.eps_arr, pl.n_kv, pl.head_dim, 0, kv_v_off, pl.has_kn,
            )
            ob = mx.fast.scaled_dot_product_attention(qb, kb, vb, scale=pl.scale, mask=m_last)
            out_last_chunks.append(ob.transpose(0, 2, 1, 3).reshape(bsz, -1))
        out_last = mx.concatenate(out_last_chunks, axis=0) if len(out_last_chunks) > 1 else out_last_chunks[0]
        attn_last = _nax_w8a16_linear(_nax_rot_bf16_pow2(out_last), pl.o_w, pl.o_s)
        h_last, gu_last_r = _nax_add_rmsnorm_rot_bf16(h_last, attn_last, pl.post_ln_w, self.eps_arr)
        gu_last = _nax_w8a16_linear(gu_last_r, pl.gu_w, pl.gu_s)
        mlp_last = _nax_w8a16_linear(_nax_swiglu_rot_bf16(gu_last), pl.down_w, pl.down_s)
        final_normed = _nax_add_rmsnorm_final(h_last, mlp_last, self.final_norm_w, self.eps_arr)
        return all_uids, final_normed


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
        self.tokenizer_fp = _tokenizer_fingerprint(self.tokenizer)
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
        self.can_pack_sdpa = _supports_packed_sdpa(self.model.model, self.model.args)
        self._layer_inv_freqs: list[mx.array] = (
            [_build_rope_inv_freq(layer.self_attn.rope) for layer in self.model.model.layers]
            if self.can_pack_sdpa
            else []
        )

        # Auto-enable Metal 4 NAX W8A8 + Full-Row Orthogonal Hadamard/DHT engine on
        # supported Apple Silicon NAX GPUs (M5+) when model shapes match exactly.
        self._nax_runner: _NAXCausalRunner | None = None
        if (
            cfg.use_prefix_cache
            and self.can_pack_sdpa
            and _supports_nax_int8(self.model.model, self.model.args)
            and _probe_metal4_nax()
        ):
            self._nax_runner = _NAXCausalRunner(self.model.model, self._layer_inv_freqs[0])
        self.use_nax_int8 = self._nax_runner is not None

        self.static_kv: list[tuple[mx.array, mx.array]] = []
        self._query_kv_lru = QueryPrefixKVCache(QUERY_PREFIX_LRU_MAX, QUERY_PREFIX_LRU_MAX_BYTES)
        if cfg.use_prefix_cache and self.system_prefix_ids:
            self.static_kv = self._prefill_prefix(self.system_prefix_ids)

        # Warm up Metal shaders across tile & SDPA regimes (multi-doc multi-length bucketed
        # M>=64, medium 32<=M<64, and 1-doc M<32) before reporting healthy so the first cold
        # user query incurs zero Metal JIT / SDPA pipeline stall.
        warm_multi_docs = [
            f"warmup doc {i} " + ("passage tokens for metal steel sdpa compilation " * (1 + (i % 4)))
            for i in range(8)
        ]
        self.score_prepared(self.prepare("warmup query", warm_multi_docs))
        self.score_prepared(
            self.prepare(
                "warmup query",
                ["warmup medium document alpha beta gamma delta", "warmup medium document epsilon zeta eta theta"],
            )
        )
        self.score_prepared(self.prepare("warmup query", ["warmup document one"]))
        self._query_kv_lru.clear()
        self._doc_tok_lru.clear()
        self.load_ms = (time.perf_counter() - t0) * 1000.0
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    @property
    def kernel_mode(self) -> str:
        if self._nax_runner is not None:
            return "metal4_nax_w8a8"
        if self.can_pack_sdpa:
            return "packed_steel_sdpa"
        return "dp_batch"

    def doc_cache_signature(self) -> tuple[str, bool, int]:
        return (self.tokenizer_fp, bool(self.profile.leading_space_doc), int(self.cfg.max_doc_tokens))

    def attach_shared_doc_tok_cache(self, shared: TokenIDCache) -> None:
        self._doc_tok_lru = shared

    def has_cached_query_kv(self, query: str) -> bool:
        return bool(self.cfg.use_prefix_cache and self._query_kv_lru.contains(query))

    def encode_query_tail(self, query: str) -> list[int]:
        q_text = (" " + query if self.profile.leading_space_query else query) + self.profile.query_doc_sep
        return list(self.tokenizer.encode(q_text, add_special_tokens=False))

    def prewarm_query_kv(self, query: str, q_tail_ids: list[int] | None = None) -> bool:
        if not self.cfg.use_prefix_cache or not query:
            return False
        if self._query_kv_lru.get(query) is not None:
            return False
        tail = q_tail_ids if q_tail_ids is not None else self.encode_query_tail(query)
        self._get_query_kv(query, tail)
        return True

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
        if self._nax_runner is not None:
            return self._nax_runner.prefill_w8a16(token_ids, base_kv=base_kv)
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

        q_tail_ids = self.encode_query_tail(query)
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

        use_packed = self.cfg.use_prefix_cache and (self.use_nax_int8 or (self.can_pack_sdpa and len(indexed_seqs) >= 2))
        batches = (
            []
            if use_packed
            else _build_dp_batches(indexed_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
        )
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

    def _score_unique_sequences(
        self,
        unique_seqs: list[tuple[int, list[int]]],
        query: str,
        q_tail_ids: list[int],
        prefix_len: int,
        precomputed_batches: list[list[tuple[int, list[int]]]] | None = None,
    ) -> tuple[dict[int, float], int]:
        """Run GPU forward pass over unique sequences using packed Steel SDPA when supported,
        otherwise falling back to DP length-bucketed batching."""
        if not unique_seqs:
            return {}, 0

        if self.cfg.use_prefix_cache:
            query_kv = self._get_query_kv(query, q_tail_ids)
            shared_caches: list[SharedPrefixCache] | None = (
                None if self.use_nax_int8 else [SharedPrefixCache(k, v) for k, v in query_kv]
            )
        else:
            query_kv = None
            shared_caches = None

        scores_by_uid: dict[int, float] = {}
        pending: list[tuple[list[int], mx.array]] = []
        batch_count = 0

        if self.cfg.use_prefix_cache and query_kv is not None and (self._nax_runner is not None or (self.can_pack_sdpa and len(unique_seqs) >= 2)):
            if self._nax_runner is not None:
                pack_limit = self._nax_runner.recommended_pack_limit(self.cfg.max_batch_tokens)
            else:
                pack_limit = min(PACK_MAX_TOKENS, max(512, self.cfg.max_batch_tokens))
            chunks = _pack_token_chunks(unique_seqs, pack_limit)

            batch_count = len(chunks)
            for chunk in chunks:
                if self._nax_runner is not None:
                    uids, last_h_raw = self._nax_runner.forward_chunk_last_hidden(
                        chunk,
                        query_kv,
                        prefix_len,
                        max_bucket_docs=max(64, self.cfg.max_batch_docs),
                        max_bucket_tokens=self.cfg.max_batch_tokens,
                    )
                    last_h = last_h_raw.astype(mx.float32)
                elif len(chunk) == 1:
                    uid, seq = chunk[0]
                    tokens = mx.array([seq], dtype=mx.int32)
                    last_pos = mx.array([len(seq) - 1], dtype=mx.int32)
                    last_h = self._forward_last_hidden(tokens, last_pos, shared_caches).astype(mx.float32)
                    uids = [uid]
                else:
                    uids, last_h_raw = _forward_packed_chunk_last_hidden(
                        self.model.model,
                        chunk,
                        query_kv,
                        prefix_len,
                        self._layer_inv_freqs,
                        max_bucket_docs=max(64, self.cfg.max_batch_docs),
                        max_bucket_tokens=self.cfg.max_batch_tokens,
                    )
                    last_h = last_h_raw.astype(mx.float32)
                logits = last_h @ self.cls_weight.T
                probs = mx.sigmoid(logits[:, 0] - logits[:, 1])
                mx.async_eval(probs)
                pending.append((uids, probs))
        else:
            batches = (
                precomputed_batches
                if precomputed_batches
                else _build_dp_batches(unique_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)
            )
            batch_count = len(batches)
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
                pending.append(([uid for uid, _ in batch], probs))

        if pending:
            mx.eval(*[probs for _, probs in pending])
            for uids, probs in pending:
                for uid, raw_prob in zip(uids, probs.tolist()):
                    val = float(raw_prob)
                    if not math.isfinite(val):
                        val = 0.0
                    scores_by_uid[uid] = min(1.0, max(0.0, val))

        shared_caches = None
        return scores_by_uid, batch_count

    def score_prepared(self, prepared: dict[str, Any]) -> tuple[list[float], dict[str, Any]]:
        """GPU-side forward pass (must run on the dedicated GPU thread)."""
        t0 = time.perf_counter()
        count = int(prepared["count"])
        if count == 0:
            return [], {"batches": 0, "prefix_tokens": 0, "doc_tokens": 0, "dedup_saved": 0, "gpu_ms": 0.0}

        scores_by_uid, batch_count = self._score_unique_sequences(
            prepared["unique_seqs"],
            str(prepared["query"]),
            prepared["q_tail_ids"],
            int(prepared["prefix_len"]),
            precomputed_batches=prepared["batches"],
        )
        dup_groups: list[list[int]] = prepared["dup_groups"]
        scores = [0.0] * count
        for uid, clamped in scores_by_uid.items():
            for orig_idx in dup_groups[uid]:
                scores[orig_idx] = clamped

        gpu_ms = (time.perf_counter() - t0) * 1000.0
        return scores, {
            "batches": batch_count,
            "prefix_tokens": int(prepared["prefix_len"]),
            "doc_tokens": int(prepared["doc_tokens"]),
            "dedup_saved": count - int(prepared["unique_count"]),
            "gpu_ms": round(gpu_ms, 2),
            "kernel": self.kernel_mode,
        }

    def score_coalesced_same_query(self, prepared_list: list[dict[str, Any]]) -> list[tuple[list[float], dict[str, Any]]]:
        """Score multiple queued requests sharing the exact same query in ONE joint pass."""
        if len(prepared_list) == 1:
            return [self.score_prepared(prepared_list[0])]

        t0 = time.perf_counter()
        first = prepared_list[0]
        flat_seqs: list[tuple[int, list[int]]] = []
        flat_meta: list[tuple[int, int]] = []
        for req_idx, prep in enumerate(prepared_list):
            for uid, seq in prep["unique_seqs"]:
                flat_id = len(flat_seqs)
                flat_seqs.append((flat_id, seq))
                flat_meta.append((req_idx, uid))

        scores_by_flat, batch_count = self._score_unique_sequences(
            flat_seqs,
            str(first["query"]),
            first["q_tail_ids"],
            int(first["prefix_len"]),
        )
        per_req_scores = [[0.0] * int(prep["count"]) for prep in prepared_list]
        for flat_id, clamped in scores_by_flat.items():
            req_idx, uid = flat_meta[flat_id]
            for orig_idx in prepared_list[req_idx]["dup_groups"][uid]:
                per_req_scores[req_idx][orig_idx] = clamped

        gpu_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        outputs: list[tuple[list[float], dict[str, Any]]] = []
        for req_idx, prep in enumerate(prepared_list):
            outputs.append(
                (
                    per_req_scores[req_idx],
                    {
                        "batches": batch_count,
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
        self.can_pack_sdpa = False
        self._layer_inv_freqs: list[mx.array] = []
        self._empty_packed_kv: list[tuple[mx.array, mx.array]] = []
        self._nax_runner: _NAXCausalRunner | None = None
        self.use_nax_int8 = False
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

        # Warm up Metal shaders (both single-query W8A16 and multi-doc packed W8A8/SDPA)
        # and verify output dimensions before reporting healthy.
        warm_single = self.prepare(["warmup embedding query"], input_type="query")
        warm_vecs, _ = self.embed_prepared(warm_single, dimensions=cfg.default_dimensions)
        if warm_vecs and self.native_dimensions == 0:
            self.native_dimensions = len(warm_vecs[0])
        warm_batch_docs = [
            f"warmup embedding doc {i} " + ("passage tokens for metal pipeline compilation " * (1 + (i % 4)))
            for i in range(8)
        ]
        self.embed_prepared(self.prepare(warm_batch_docs, input_type="document"), dimensions=cfg.default_dimensions)
        self._tok_lru.clear()
        self.load_ms = (time.perf_counter() - t0) * 1000.0
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    @property
    def kernel_mode(self) -> str:
        if self.backend_kind == "encoder":
            return "encoder"
        if self._nax_runner is not None:
            return "metal4_nax_w8a8"
        if self.can_pack_sdpa:
            return "packed_steel_sdpa"
        return "dp_batch"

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
        self.can_pack_sdpa = _supports_packed_sdpa(self.model.model, self.model.args)
        if self.can_pack_sdpa:
            self._layer_inv_freqs = [_build_rope_inv_freq(layer.self_attn.rope) for layer in self.model.model.layers]
            if _supports_nax_int8(self.model.model, self.model.args) and _probe_metal4_nax():
                self._nax_runner = _NAXCausalRunner(self.model.model, self._layer_inv_freqs[0])
                self.use_nax_int8 = True
            else:
                attn0 = self.model.model.layers[0].self_attn
                n_kv = int(attn0.n_kv_heads)
                head_dim = int(attn0.q_proj.weight.shape[0]) // int(attn0.n_heads)
                act_dtype = self.model.model.layers[0].input_layernorm.weight.dtype
                empty_pref = mx.zeros((1, n_kv, 0, head_dim), dtype=act_dtype)
                mx.eval(empty_pref)
                self._empty_packed_kv = [(empty_pref, empty_pref) for _ in self.model.model.layers]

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

        batches = self._build_embed_batches(indexed_seqs)
        return {
            "count": len(texts),
            "unique_count": len(unique_texts),
            "input_type": input_type,
            "unique_seqs": indexed_seqs,
            "batches": batches,
            "dup_groups": dup_groups,
            "prompt_tokens": prompt_tokens,
        }

    def _build_embed_batches(self, indexed_seqs: list[tuple[int, list[int]]]) -> list[list[tuple[int, list[int]]]]:
        if self._nax_runner is not None:
            pack_limit = self._nax_runner.recommended_pack_limit(self.cfg.max_batch_tokens)
            return _pack_token_chunks(indexed_seqs, pack_limit)
        if self.backend_kind == "causal" and self.can_pack_sdpa and len(indexed_seqs) >= 2:
            pack_limit = min(PACK_MAX_TOKENS, max(512, self.cfg.max_batch_tokens))
            return _pack_token_chunks(indexed_seqs, pack_limit)
        return _build_dp_batches(indexed_seqs, self.cfg.max_batch_docs, self.cfg.max_batch_tokens)

    def _embed_batch_tensor(self, batch: list[tuple[int, list[int]]], target_dims: int) -> tuple[list[int], mx.array]:
        if self._nax_runner is not None:
            total_toks = sum(len(seq) for _, seq in batch)
            uids, pooled = self._nax_runner.forward_chunk_last_hidden(
                batch,
                query_kv=None,
                prefix_len=0,
                max_bucket_docs=max(64, self.cfg.max_batch_docs),
                max_bucket_tokens=self.cfg.max_batch_tokens,
                use_w8a16=total_toks < 64,
            )
        elif self.backend_kind == "causal" and self.can_pack_sdpa and len(batch) >= 2:
            uids, pooled = _forward_packed_chunk_last_hidden(
                self.model.model,
                batch,
                self._empty_packed_kv,
                0,
                self._layer_inv_freqs,
                max_bucket_docs=max(64, self.cfg.max_batch_docs),
                max_bucket_tokens=self.cfg.max_batch_tokens,
            )
        else:
            lens = [len(seq) for _, seq in batch]
            raw_max = max(lens)
            max_len = ((raw_max + PAD_ALIGN_TOKENS - 1) // PAD_ALIGN_TOKENS) * PAD_ALIGN_TOKENS
            padded = [seq + [self.pad_id] * (max_len - len(seq)) for _, seq in batch]
            tokens = mx.array(padded, dtype=mx.int32)
            last_pos = mx.array([length - 1 for length in lens], dtype=mx.int32)
            uids = [uid for uid, _ in batch]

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
        return uids, vecs / norms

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
            pending: list[tuple[list[int], mx.array]] = []
            for b_idx in range(idx, window_end):
                batch = batches[b_idx]
                uids, arr = self._embed_batch_tensor(batch, target_dims)
                mx.async_eval(arr)
                pending.append((uids, arr))
            mx.eval(*[arr for _, arr in pending])
            for uids, arr in pending:
                rows = arr.tolist()
                for uid, vec in zip(uids, rows):
                    for orig_idx in dup_groups[uid]:
                        vectors[orig_idx] = vec
            idx = window_end

        gpu_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        final_vectors: list[list[float]] = [v if v is not None else [] for v in vectors]
        return final_vectors, {
            "batches": len(batches),
            "prompt_tokens": int(prepared["prompt_tokens"]),
            "dedup_saved": count - int(prepared["unique_count"]),
            "dimensions": len(final_vectors[0]) if final_vectors else target_dims,
            "gpu_ms": gpu_ms,
            "kernel": self.kernel_mode,
        }

    def embed_coalesced(
        self,
        prepared_list: list[dict[str, Any]],
        dimensions: int | None = None,
    ) -> list[tuple[list[list[float]], dict[str, Any]]]:
        """Embed multiple queued requests sharing (model, input_type, dimensions) in one pass."""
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

        batches = self._build_embed_batches(flat_seqs)
        per_req_vecs: list[list[list[float]]] = [
            [[] for _ in range(int(prep["count"]))] for prep in prepared_list
        ]
        pending: list[tuple[list[int], mx.array]] = []
        for batch in batches:
            uids, arr = self._embed_batch_tensor(batch, target_dims)
            mx.async_eval(arr)
            pending.append((uids, arr))
        if pending:
            mx.eval(*[arr for _, arr in pending])
            for uids, arr in pending:
                for flat_id, vec in zip(uids, arr.tolist()):
                    req_idx, uid = flat_meta[flat_id]
                    for orig_idx in prepared_list[req_idx]["dup_groups"][uid]:
                        per_req_vecs[req_idx][orig_idx] = vec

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
                        "kernel": self.kernel_mode,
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
        self._shared_doc_caches: dict[tuple[str, bool, int], TokenIDCache] = {}
        for eng in initial_rerank:
            self.engines[eng.cfg.model_id] = eng
            self.alias_map[eng.cfg.alias] = eng.cfg.model_id
        self._reconcile_shared_doc_caches()
        self.embed_engine: MLXEmbeddingEngine | None = initial_embed
        dev = mx.device_info()
        self.device_name = str(dev.get("device_name", "apple-silicon"))

    def _reconcile_shared_doc_caches(self) -> None:
        """Share a single TokenIDCache across co-resident rerankers with identical
        tokenizer identity and doc formatting so Stage-2 reuses Stage-1 tokenization."""
        active_sigs: set[tuple[str, bool, int]] = set()
        for eng in self.engines.values():
            sig = eng.doc_cache_signature()
            active_sigs.add(sig)
            shared = self._shared_doc_caches.get(sig)
            if shared is None:
                shared = eng._doc_tok_lru
                self._shared_doc_caches[sig] = shared
            elif eng._doc_tok_lru is not shared:
                eng.attach_shared_doc_tok_cache(shared)
        stale_sigs = [sig for sig in self._shared_doc_caches if sig not in active_sigs]
        for sig in stale_sigs:
            cache = self._shared_doc_caches.pop(sig)
            cache.clear()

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
            self._reconcile_shared_doc_caches()
        if update_embed:
            self.embed_engine = next_embed

        if removed_rerank or removed_embed is not None:
            active_doc_caches = {id(eng._doc_tok_lru) for eng in self.engines.values()}
            for eng in removed_rerank:
                eng._query_kv_lru.clear()
                if id(eng._doc_tok_lru) not in active_doc_caches:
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
    """Single-Metal-queue 3-tier priority scheduler with:
    1. Interactive preemption: Priority 0 (rerank, cascade, query embed, admin) runs ahead
       of Priority 1 (speculative query-prefix KV prewarm) and Priority 2 (background bulk
       document embedding), preempting background work between micro-batches.
    2. Cross-request coalescing: queued rerank jobs for the same (model, query)
       or embed jobs for the same (model, input_type, dimensions) execute jointly.
    3. Deduplicated speculative prewarm for (model, query) prefix KV caches."""

    def __init__(self) -> None:
        self._cond = threading.Condition()
        self._heap: list[_GPUJob] = []
        self._pending_prewarms: set[tuple[str, str]] = set()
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

    def submit_prewarm(
        self,
        eng: MLXRerankEngine,
        query: str,
        q_tail_ids: list[int],
        priority: int = PRIORITY_PREWARM,
    ) -> Future | None:
        if not query or not eng.cfg.use_prefix_cache or eng.has_cached_query_kv(query):
            return None
        key = (eng.cfg.model_id, query)
        fut: Future = Future()
        with self._cond:
            if self._closed or key in self._pending_prewarms:
                return None
            self._pending_prewarms.add(key)
            self._seq += 1
            heapq.heappush(self._heap, _GPUJob(priority, self._seq, "prewarm", key, (eng, query, q_tail_ids), fut))
            self._cond.notify()
        return fut

    def _has_higher_priority_waiting(self, priority: int) -> bool:
        with self._cond:
            return bool(self._heap and self._heap[0].priority < priority)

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
                if job.kind == "prewarm" and job.coalesce_key is not None:
                    with self._cond:
                        self._pending_prewarms.discard(job.coalesce_key)
                continue

            try:
                if job.kind == "callable":
                    result = job.payload()
                    job.future.set_result(result)
                elif job.kind == "prewarm":
                    eng_p, query_p, q_tail_p = job.payload
                    try:
                        warmed = eng_p.prewarm_query_kv(query_p, q_tail_p)
                        if not job.future.done():
                            job.future.set_result(warmed)
                    finally:
                        if job.coalesce_key is not None:
                            with self._cond:
                                self._pending_prewarms.discard(job.coalesce_key)
                elif job.kind == "rerank":
                    peers = self._drain_matching("rerank", job.priority, job.coalesce_key)
                    all_jobs = [job] + peers
                    eng: MLXRerankEngine = job.payload[0]
                    prepared_list = [j.payload[1] for j in all_jobs]
                    outputs = eng.score_coalesced_same_query(prepared_list)
                    for j, out in zip(all_jobs, outputs):
                        if not j.future.cancelled():
                            j.future.set_result(out)
                elif job.kind == "rerank_cascade":
                    eng1, eng2, prep1, docs, doc_ids, promote_k = job.payload
                    s1_scores, s1_meta = eng1.score_prepared(prep1)
                    if doc_ids and len(doc_ids) == len(s1_scores):
                        s1_order = sorted(range(len(s1_scores)), key=lambda i: (-s1_scores[i], doc_ids[i]))
                    else:
                        s1_order = sorted(range(len(s1_scores)), key=lambda i: (-s1_scores[i], i))
                    k = min(max(1, int(promote_k)), len(s1_order)) if s1_order else 0
                    promoted_indices = s1_order[:k]
                    s2_results: list[dict[str, Any]] = []
                    s2_meta: dict[str, Any] = {}
                    stage2_error = ""
                    if eng2 is None:
                        stage2_error = "stage2 model is not loaded"
                    elif promoted_indices:
                        try:
                            promoted_docs = [docs[i] for i in promoted_indices]
                            prep2 = eng2.prepare(str(prep1["query"]), promoted_docs)
                            s2_scores, s2_meta = eng2.score_prepared(prep2)
                            s2_order = sorted(range(len(s2_scores)), key=lambda j: (-s2_scores[j], promoted_indices[j]))
                            s2_results = [
                                {"index": promoted_indices[j], "relevance_score": s2_scores[j]}
                                for j in s2_order
                            ]
                        except Exception as exc:
                            stage2_error = str(exc)
                    s1_results = [{"index": i, "relevance_score": s1_scores[i]} for i in s1_order]
                    payload_out: dict[str, Any] = {
                        "stage1_model": eng1.cfg.alias,
                        "stage2_model": eng2.cfg.alias if eng2 is not None else "",
                        "stage1_results": s1_results,
                        "stage2_results": s2_results,
                        "meta": {
                            "stage1_ms": s1_meta.get("gpu_ms", 0.0),
                            "stage2_ms": s2_meta.get("gpu_ms", 0.0),
                            "stage1_batches": s1_meta.get("batches", 0),
                            "stage2_batches": s2_meta.get("batches", 0),
                            "stage2_candidates": len(promoted_indices),
                            "prefix_tokens": s1_meta.get("prefix_tokens", 0),
                            "doc_tokens": s1_meta.get("doc_tokens", 0),
                        },
                    }
                    if stage2_error:
                        payload_out["stage2_error"] = stage2_error
                    if not job.future.cancelled():
                        job.future.set_result(payload_out)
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
                    should_yield = (
                        (lambda p=job.priority: self._has_higher_priority_waiting(p))
                        if job.priority == PRIORITY_BACKGROUND
                        else None
                    )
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
    bg_tasks: set[asyncio.Task[Any]] = set()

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
                "kernels": {mid: eng.kernel_mode for mid, eng in holder.engines.items()},
                "embed_kernel": emb.kernel_mode if emb else "",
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
        if query and len(docs) >= 4 and eng.cfg.use_prefix_cache and not eng.has_cached_query_kv(query):
            # Overlap cold query KV prefill on GPU with CPU document tokenization.
            q_tail = eng.encode_query_tail(query)
            gpu_sched.submit_prewarm(eng, query, q_tail, priority=PRIORITY_INTERACTIVE)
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

    async def rerank_prepare_endpoint(request: Request) -> JSONResponse:
        if not _authorized(request, api_key):
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        try:
            body = await request.json()
        except Exception:
            return JSONResponse({"error": "invalid json payload"}, status_code=400)
        if not isinstance(body, dict):
            return JSONResponse({"error": "request body must be an object"}, status_code=400)

        query = str(body.get("query") or "").strip()
        if not query:
            return JSONResponse({"status": "skipped", "scheduled": []})

        raw_models = body.get("models")
        requested_models: list[str] = []
        if isinstance(raw_models, list):
            for item in raw_models:
                m = str(item or "").strip()
                if m and m not in requested_models:
                    requested_models.append(m)
        elif body.get("model"):
            m = str(body.get("model") or "").strip()
            if m:
                requested_models.append(m)

        targets: list[MLXRerankEngine] = []
        seen_ids: set[str] = set()
        if requested_models:
            for req_m in requested_models:
                eng = holder.resolve_engine(req_m)
                if eng is not None and eng.cfg.model_id not in seen_ids and eng.cfg.use_prefix_cache and not eng.has_cached_query_kv(query):
                    seen_ids.add(eng.cfg.model_id)
                    targets.append(eng)
        else:
            for eng in holder.engines.values():
                if eng.cfg.use_prefix_cache and not eng.has_cached_query_kv(query):
                    targets.append(eng)

        if not targets:
            return JSONResponse({"status": "cached", "scheduled": []})

        # Encode short query tails immediately on CPU (~0.05ms) and defer GPU enqueue by 2ms
        # when an embedding engine is co-hosted so concurrent interactive Embed(query) runs first.
        work = [(eng, eng.encode_query_tail(query)) for eng in targets]
        scheduled = [eng.cfg.model_id for eng, _ in work]

        async def _enqueue_prewarms() -> None:
            if holder.embed_engine is not None:
                await asyncio.sleep(0.002)
            for eng, q_tail in work:
                gpu_sched.submit_prewarm(eng, query, q_tail, priority=PRIORITY_PREWARM)

        task = asyncio.create_task(_enqueue_prewarms())
        bg_tasks.add(task)
        task.add_done_callback(bg_tasks.discard)
        return JSONResponse({"status": "accepted", "scheduled": scheduled}, status_code=202)

    async def rerank_cascade_endpoint(request: Request) -> JSONResponse:
        if not _authorized(request, api_key):
            return JSONResponse({"error": "unauthorized"}, status_code=401)
        try:
            body = await request.json()
        except Exception:
            return JSONResponse({"error": "invalid json payload"}, status_code=400)
        if not isinstance(body, dict):
            return JSONResponse({"error": "request body must be an object"}, status_code=400)

        s1_model = str(body.get("stage1_model") or "").strip()
        s2_model = str(body.get("stage2_model") or "").strip()
        eng1 = holder.resolve_engine(s1_model)
        if eng1 is None:
            return JSONResponse(
                {"error": f"requested MLX stage1 reranker model {s1_model!r} is not loaded"},
                status_code=503,
            )
        eng2 = holder.resolve_engine(s2_model) if s2_model else None

        query = str(body.get("query") or "").strip()
        documents = body.get("documents")
        if not isinstance(documents, list):
            return JSONResponse({"error": "documents must be a list"}, status_code=400)
        docs = [str(item) for item in documents]

        raw_doc_ids = body.get("document_ids")
        doc_ids: list[str] | None = None
        if isinstance(raw_doc_ids, list) and len(raw_doc_ids) == len(docs):
            doc_ids = [str(item) for item in raw_doc_ids]

        raw_promote_k = body.get("promote_k")
        if raw_promote_k is None:
            promote_k = len(docs)
        else:
            try:
                promote_k = int(raw_promote_k)
            except (TypeError, ValueError):
                return JSONResponse({"error": "promote_k must be an integer"}, status_code=400)
            if promote_k <= 0 or promote_k > len(docs):
                promote_k = len(docs)

        loop = asyncio.get_running_loop()
        if query and len(docs) >= 4 and eng1.cfg.use_prefix_cache and not eng1.has_cached_query_kv(query):
            q_tail = eng1.encode_query_tail(query)
            gpu_sched.submit_prewarm(eng1, query, q_tail, priority=PRIORITY_INTERACTIVE)
        prep1 = await loop.run_in_executor(tok_pool, eng1.prepare, query, docs)
        fut = gpu_sched.submit(
            PRIORITY_INTERACTIVE,
            "rerank_cascade",
            (eng1, eng2, prep1, docs, doc_ids, promote_k),
        )
        result_payload = await asyncio.wrap_future(fut)
        return JSONResponse(result_payload)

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
            for t in list(bg_tasks):
                t.cancel()
            gpu_sched.shutdown()
            tok_pool.shutdown(wait=False, cancel_futures=True)

    return Starlette(
        routes=[
            Route("/health", health, methods=["GET"]),
            Route("/admin/load", admin_load_endpoint, methods=["POST"]),
            Route("/rerank", rerank_endpoint, methods=["POST"]),
            Route("/v1/rerank", rerank_endpoint, methods=["POST"]),
            Route("/rerank/prepare", rerank_prepare_endpoint, methods=["POST"]),
            Route("/v1/rerank/prepare", rerank_prepare_endpoint, methods=["POST"]),
            Route("/rerank/cascade", rerank_cascade_endpoint, methods=["POST"]),
            Route("/v1/rerank/cascade", rerank_cascade_endpoint, methods=["POST"]),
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
