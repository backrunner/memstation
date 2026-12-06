# Reranking

MemStation can score a bounded set of retrieved memories with a second model. Final ordering uses relevance with bounded importance and time adjustments. The model and candidate limits can be changed live in Manager. Generation, embeddings and reranking use separate provider scopes.

## Configure in Manager

1. Open **Settings → Models** or **Settings → System → Rerank**.
2. Choose the rerank provider:
   - **Local MLX (Apple Silicon)** (`mlx:<repo-or-local-path>`): pick a locally cached MLX reranker or enter any Hugging Face MLX reranker repo ID / local directory (`Qwen3-Reranker`, `mxbai-rerank-v2`, `BGE-Reranker-v2-Gemma`, or custom causal MLX rerankers). Saving loads or hot-swaps the MLX model live without restarting `memstation serve`.
   - **Online cloud providers** (**Cohere**, **Jina**, **OpenRouter**) or **Local / compatible rerank API**: configure API root and credentials in **Settings → Providers → Rerank**, then select the provider and model ID. Switching away from `mlx` to an online provider or **Disabled** automatically releases the local MLX worker to free unified memory.
3. *(Optional)* Enable **Two-stage cascade rerank**:
   - **Stage-1 rerank model** (`rerank_model` / `MEMSTATION_RERANK_MODEL`) quickly filters the full candidate pool (e.g. `mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8`).
   - **Stage-2 rerank model** (`rerank_stage2_model` / `MEMSTATION_RERANK_STAGE2_MODEL`) refines the top `K` Stage-1 survivors (`rerank_cascade_top_k` / `MEMSTATION_RERANK_CASCADE_TOP_K`, default `20`, range `1–200`) with a higher-precision model (e.g. `mlx:mlx-community/Qwen3-Reranker-4B-mxfp8` or an online model like `cohere:rerank-v3.5`).
   - Any provider combination is supported (`mlx` → `mlx` with both models resident simultaneously in one worker, `mlx` → cloud, or cloud → cloud). When the candidate pool is already `<= max(K, TopN)`, Stage 1 is skipped and Stage 2 scores directly. If Stage 2 fails transiently, validated Stage-1 scores are preserved (`reason: stage2_degraded`).
4. Inspect memory search results: successful reranking adds `rerank_applied`, `rerank_rank` and `rerank_score` metadata. Debug score components record the actual `score_policy`, stage models, and per-stage latency. Final order can differ from pure reranker order within the policy's adjustments.

Select **Disabled** to turn off reranking. Model IDs are free text and preserve vendor namespaces and tags.

| Service | Model reference | API root | Credential environment |
| --- | --- | --- | --- |
| Local MLX (Apple Silicon) | `mlx:<repo-or-local-path>` | *(managed loopback)* | *(ephemeral automatic)* |
| Cohere | `cohere:<model-id>` | `https://api.cohere.com/v2` | `COHERE_API_KEY` |
| Jina | `jina:<model-id>` | `https://api.jina.ai/v1` | `JINA_API_KEY` |
| OpenRouter | `openrouter:<vendor/model-id>` | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| Local / compatible | `rerank_compatible:<model-id>` | e.g. `http://127.0.0.1:18082` | optional `MEMSTATION_RERANK_API_KEY` |

API roots can also be set with `COHERE_BASE_URL`, `JINA_BASE_URL`, `OPENROUTER_BASE_URL`, and `MEMSTATION_RERANK_BASE_URL`. Do not append `/rerank`: the adapter appends it. The adapter sends `model`, `query`, string `documents`, and `top_n`, and accepts indexed `results` with finite `relevance_score` in `[0,1]`. Arbitrary chat or embedding models are not rerank models. OpenRouter must use a model offered by its [rerank endpoint](https://openrouter.ai/docs/api/api-reference/rerank/submit-a-rerank-request).

Persisted Manager provider overrides take precedence over environment defaults. Secrets are encrypted in runtime state and are never returned to the browser. Rerank-only services are not added to the gateway's chat-provider enum.

## Built-in Managed Local Runtime (MLX Rerank + MLX Embeddings / llama.cpp)

`memstation serve` can supervise a single local loopback inference process directly so local reranking and Apple Silicon MLX embeddings run out of the box without managing separate daemons. On **macOS Apple Silicon (`darwin/arm64`)**, `auto` mode prioritizes the embedded unified **MLX** worker with:

- **Reranking**: 128-entry / 256 MB byte-budgeted Query Prefix KV LRU caching with non-blocking speculative `/rerank/prepare` prewarm overlapped with DB/entity recall, automatic Metal 4 NAX W8A8 (`INT8 × INT8 → INT32 → BF16`, L2-swizzled `64×128` tiles) with exact full-row orthogonal Hadamard/DHT rotation, fused SIMD Add+RMSNorm/SDPA-Unpack/SwiGLU/RoPE-LUT Metal kernels, and shared-weight W8A16 prefix prefill + final-layer tail on Apple Silicon NAX GPUs (M5+, automatically falling back to Packed Varlen Linear/MLP + 3-kernel Metal Gather/RoPE/PrefixPack + Apple Steel FlashAttention SDPA on earlier Apple Silicon GPUs), last-layer last-token slicing, request-level exact-text deduplication, shared bounded Document Token-ID LRU across co-resident models sharing a tokenizer + Rust parallel `encode_batch`, single-call `/rerank/cascade`, cross-request same-query coalescing, and a 2-row FP32 classifier head.
- **Embeddings (macOS Apple Silicon)**: Co-hosted `/v1/embeddings` endpoint supporting causal MLX embedding models (`mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8`, `4B`, `8B`, or local MLX dirs via `mlx-lm` with `strict=False`, plus optional `mlx-embeddings` for encoder architectures), official asymmetric query instructions (`input_type=query` vs `document`), automatic Metal 4 NAX W8A8/W8A16 + Packed Varlen Steel SDPA acceleration (matching the reranker engine with micro-batch preemption), last-layer last-token slicing, Matryoshka (`MEMSTATION_EMBEDDING_DIMENSIONS`) truncation before FP32 L2 normalization, and DP length-bucketed fallback.
- **Priority GPU Scheduling & Cross-Process Sharing**: Interactive rerank and online query embeddings preempt background bulk document embedding between micro-batches. `memstation serve` publishes a `0600` loopback descriptor (`local-mlx-runtime.json` alongside `MEMSTATION_RUNTIME_STATE_PATH`) so sibling `memstation worker` processes share the single Metal process without duplicating weights or contending on the GPU.
- **Fallback**: Parallel **`llama-server` (`--parallel 8 -kvu`)** for `.gguf` rerank models or non-Apple-Silicon platforms.

### 1. Prepare the MLX Python environment (macOS Apple Silicon)

```bash
uv venv --python 3.13 .artifacts/mlx-rerank-venv
uv pip install --python .artifacts/mlx-rerank-venv/bin/python \
  -r apps/server/internal/service/rerank/localruntime/requirements-mlx.txt
```

### 2. Enable managed local MLX reranking and/or embeddings

```dotenv
MEMSTATION_RERANK_LOCAL_RUNTIME=auto
MEMSTATION_RERANK_LOCAL_MODEL=mlx-community/Qwen3-Reranker-4B-mxfp8
MEMSTATION_RERANK_LOCAL_ALIAS=qwen3-reranker-4b-mxfp8

# Optional: co-host local Apple Silicon MLX embeddings in the same process
EMBEDDING_MODEL=mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8
# Align Matryoshka dimensions with pgvector HNSW partial indexes (768, 1024, 1536, 3072):
# Qwen3-Embedding-0.6B is natively 1024d; for 4B (2560d) or 8B (4096d), set 1024 or 1536.
MEMSTATION_EMBEDDING_DIMENSIONS=0
```

For lower online latency on Apple Silicon, `MEMSTATION_RERANK_LOCAL_MODEL` can also point to a smaller MLX model such as `mlx-community/Qwen3-Reranker-0.6B-mxfp8`, or combine `0.6B` (Stage 1) with `4B` (Stage 2) via two-stage cascade reranking.

> [!NOTE]
> `Qwen3-Reranker-0.6B` and `Qwen3-Reranker-4B` tie `lm_head` to `embed_tokens`, so their `mlx-community/*-mxfp8` repos work directly. `Qwen3-Reranker-8B` uses an untied `lm_head.weight`; if running 8B locally with MLX, convert from the upstream Hugging Face weights with `mlx_lm.convert --hf-path Qwen/Qwen3-Reranker-8B -q --q-bits 8 --q-mode mxfp8` rather than using an `mlx-embeddings` conversion that strips `lm_head.weight`. Changing `EMBEDDING_MODEL` or `MEMSTATION_EMBEDDING_DIMENSIONS` changes the vector space and requires a Memory Generation Rebuild.

| Environment variable | Default | Purpose |
| --- | --- | --- |
| `MEMSTATION_RERANK_LOCAL_RUNTIME` | `off` | `off`, `auto` (Apple Silicon prefers MLX for non-GGUF models, else `llama`), `mlx`, or `llama`. |
| `MEMSTATION_RERANK_LOCAL_MODEL` | *(optional if embed enabled)* | Hugging Face MLX repo ID / local directory for `mlx`, or ranking-capable `.gguf` path for `llama`. |
| `MEMSTATION_EMBEDDING_LOCAL_MODEL` | *(optional)* | Default local MLX embedding model when `EMBEDDING_MODEL` is unset (otherwise `EMBEDDING_MODEL=mlx:<repo>` activates it automatically). |
| `MEMSTATION_EMBEDDING_DIMENSIONS` | `0` (native) | Optional Matryoshka dimension cap (`768`, `1024`, `1536`, or `3072` to hit pgvector HNSW indexes). |
| `MEMSTATION_MLX_LOCAL_URL` | *(auto-discovered)* | Optional external shared MLX worker URL (e.g. `http://127.0.0.1:18082`) for standalone launcher mode. |
| `MEMSTATION_MLX_LOCAL_API_KEY` | *(empty)* | Bearer token for `MEMSTATION_MLX_LOCAL_URL` when externally managed. |
| `MEMSTATION_RERANK_LOCAL_ALIAS` | `local-ranker` | Model alias exposed as `rerank_compatible:<alias>` when `MEMSTATION_RERANK_MODEL` is unset. |
| `MEMSTATION_RERANK_LOCAL_PYTHON` | auto-detected | Python binary for MLX (`./.artifacts/mlx-rerank-venv/bin/python`, then `python3`). |
| `MEMSTATION_RERANK_LOCAL_LLAMA_BIN` | `llama-server` | Binary path for `llama` backend. |
| `MEMSTATION_RERANK_LOCAL_PORT` | `0` (auto) | Loopback port on `127.0.0.1`; `0` allocates a free ephemeral port automatically. |
| `MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS` | `64` | Maximum candidate documents packed per MLX micro-batch. |
| `MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS` | `16384` | Maximum padded token area per MLX micro-batch. |
| `MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS` | `24576` | Per-document token cap for MLX worker safety. |
| `MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB` | `2048` | Upper bound for MLX Metal allocator cache to avoid memory-compression thrashing. |
| `MEMSTATION_RERANK_LOCAL_PARALLEL` | `8` | Parallel slot count for `llama-server` (`--parallel N -kvu`). |
| `MEMSTATION_RERANK_LOCAL_CONTEXT` | `32768` | Context size for `llama-server`. |
| `MEMSTATION_RERANK_LOCAL_STARTUP_TIMEOUT_SECONDS` | `120` | Readiness timeout while loading and warming up the local model. |

The managed runtime binds strictly to `127.0.0.1`, protects `/rerank`, `/rerank/cascade`, `/rerank/prepare`, `/v1/embeddings`, and `/admin/load` with an ephemeral per-process bearer token (unless `MEMSTATION_RERANK_API_KEY` is explicitly provided), registers a `local_reranker` readiness check, automatically restarts on unexpected exit with bounded backoff, and terminates cleanly when `memstation serve` shuts down. Cloud rerank providers (Cohere, Jina, OpenRouter) and OpenAI-compatible embedding providers remain independently selectable in Manager.

## Standalone Local Launcher (MLX or llama.cpp)

You can also run the local reranker as an external process via `scripts/dev/run-reranker.sh`.

For **MLX on Apple Silicon**:

```bash
MEMSTATION_RERANK_BACKEND=auto \
MEMSTATION_RERANK_LOCAL_MODEL=mlx-community/Qwen3-Reranker-4B-mxfp8 \
MEMSTATION_RERANK_ALIAS=local-ranker \
bash scripts/dev/run-reranker.sh
```

For **llama.cpp (GGUF)**, use a GGUF converted for ranking with a dedicated classifier head. A GGUF with
only a language-model head cannot be treated as a reliable reranker probability API.
`scripts/dev/prepare-qwen-reranker.py` prepares the yes/no head from compatible Qwen
weights, following [llama.cpp's conversion](https://github.com/ggml-org/llama.cpp/blob/620d2225c/conversion/qwen.py).
A GGUF already converted for ranking can be used directly. Generation and embedding
providers remain independent of the local reranker.

```bash
python3 -m venv .artifacts/rerank-venv
.artifacts/rerank-venv/bin/pip install gguf==0.19.0 numpy==2.5.4
.artifacts/rerank-venv/bin/python scripts/dev/prepare-qwen-reranker.py \
  /path/to/source-reranker.gguf /path/to/ranking-reranker.gguf

MEMSTATION_RERANK_BACKEND=llama \
MEMSTATION_RERANK_LOCAL_MODEL=/path/to/ranking-reranker.gguf \
MEMSTATION_RERANK_ALIAS=local-ranker \
bash scripts/dev/run-reranker.sh
```

Then set the MemStation deployment:

```dotenv
MEMSTATION_RERANK_MODEL=rerank_compatible:local-ranker
MEMSTATION_RERANK_BASE_URL=http://127.0.0.1:18082
MEMSTATION_RERANK_API_KEY=
```

The `llama.cpp` launcher binds loopback and uses a 32768-token context (the model's native window) with `--parallel 8 -kvu` (unified KV cache with shared query-prefix evaluation across parallel slots). The context must hold the query plus the longest submitted document: llama.cpp rejects the whole request when one document overflows, and MemStation then keeps the first-stage order for that search (`degraded`, `provider_error`). Byte length is not a reliable token bound, so size the window for the longest records you index; short segment records fit easily, while whole-session records can exceed 8,192 tokens. Context, parallel slots, port, bind address and binary path are configurable in the script. Start the reranker before MemStation when testing externally. The [llama.cpp endpoint](https://github.com/ggml-org/llama.cpp/blob/620d2225c/tools/server/README.md#post-reranking-rerank-documents-according-to-a-given-query) supplies the Jina-compatible wrapper when `documents` is used.

## Bounds and failures

The default candidate multiplier is 6, minimum 20, maximum 50. A wider pool raises recall at no generation-token cost, but each rerank takes proportionally longer on a local model. Change these in System settings or `MEMSTATION_RERANK_CANDIDATE_MULTIPLIER`, `MEMSTATION_RERANK_MIN_CANDIDATES`, `MEMSTATION_RERANK_MAX_CANDIDATES`.

Calls use the existing provider timeout, retry and telemetry path. Unknown/duplicate indexes, missing fields, nonfinite/out-of-range scores and incomplete batches cannot partially modify ranking. Provider failures fall back to the original candidate scores. Cancellation of the caller remains cancellation. Engine diagnostics and trace attributes distinguish `disabled`, `skipped`, `applied`, and `degraded`; they contain fixed error codes, not upstream response bodies or credentials.

## Scoring

There is one scoring contract. A complete, validated reranker batch supplies query
relevance. Final score is relevance multiplied by importance clamped to
`[0.9, 1.1]`, time adjustment `0.9 + 0.1 × time_decay`, and the stale-fact penalty.
A true zero relevance stays zero. Conversation and supersession signals remain
visible for explaining candidate admission, but are not late relevance bonuses.
Historical validity, explicit time filters and authorization still run before ranking.

Without a configured model, or when inference fails validation, bounded hybrid
relevance is `clamp(max(dense, lexical, graph), 0, 1)` with the same bounded
secondary factors. Invalid batches apply atomically: they never partly overwrite
scores. Components identify `relevance_v1` or `hybrid_v2` according to the signal
actually used. These are diagnostic labels, not configurable alternate policies.
Clear the model reference to disable reranking. Removed settings are rejected.

## Candidate selection and evaluation

Candidate collection, model admission and final Top N are separate. Successful
inference admits only the fully scored pool; invalid batches preserve first-stage
results. Dense and lexical channels each reserve a third of the bounded model pool
before preliminary-score filling. The `preliminary` selection remains available
for ablation. This is channel reservation, not RRF or BM25.

After constructing a model batch, debug `rerank.admission` reports `available`
and `submitted` counts for three groups: `query_scored` has at least one positive
dense, lexical, entity or relation signal; `expansion_only` has only conversation
or supersession inheritance; `source_mention` is an entity record explicitly
marked as a source mention. Counts use distinct valid node identities. Source
mentions can also be query-scored, so the groups are not additive. These counters
describe model admission, not evidence support, successful inference or answer
quality. They do not alter selection, inference text, scores or source hydration.

Identical document text does not make separate memories interchangeable. Admitted
nodes retain their own source paths, authors and times through ranking and source
hydration. Evidence additions must fit the remaining budget after explicitly
protected facts and complete source passages; they cannot evict or clip that
protected evidence.

Relevance scores are not calibrated probabilities of answer correctness. Validate
candidate coverage, final ranking, evidence packing, answer quality and latency
separately, keeping failed/degraded requests in the expected denominator. See the
[evaluation guide](../apps/server/tests/eval/README.md). Per-run measurements and
verification records belong in local ignored archives.

To reproduce against a private pipeline artifact, run from `apps/server`:

```bash
MEMSTATION_RERANK_PILOT_SOURCE=/absolute/path/to/pipeline.json \
MEMSTATION_RERANK_TEST_URL=http://127.0.0.1:18082 \
MEMSTATION_RERANK_TEST_MODEL=local-ranker \
MEMSTATION_RERANK_TEST_OUTPUT=/absolute/path/to/frozen-rerank.json \
go test ./tests/eval -run '^TestLiveRerankFrozenCandidates$' -v -count=1
```

The test skips unless explicitly configured. It exports per-question results, scores, latency and the parent artifact hash; it does not enforce benchmark quality thresholds in CI. Keep original LOCOMO data and full artifacts outside version control.
