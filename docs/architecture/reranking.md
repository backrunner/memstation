# Reranking

MemStation can score a bounded set of retrieved memories with a second model. Final ordering uses relevance with bounded importance and time adjustments. The model and candidate limits can be changed live in Manager. Generation, embeddings and reranking use separate provider scopes.

## Vector candidates

One injection resolves the active generation once. Its general, Key Memory
and optional segment searches share query embedding, entity lookup, alias
reads and reranker prefix warmup. This work belongs to one request and
includes any errors. Separate requests start independently. Each view runs
its own authorized lexical and vector searches, candidate selection,
reranking and source checks. A shared query does not imply shared results.

The PostgreSQL vector store checks the owner, workspace, partition, generation,
model, version, dimension and live node revision before applying the result
limit. The caller can restrict types, categories and topics. Key Memory keeps
its generation-independent scope. The in-memory store also excludes vectors
whose dimension differs from the query.

For indexed dimensions the current read transaction sets the HNSW search
breadth and requests strict iterative scans. A fresh connection may load
pgvector only when it first reads a vector. The same round trip probes up
to 1,001 active or current nodes of the requested types in the permitted
workspace and partitions. An empty type list includes all types. If no
matching node exists, the read ends at that snapshot without computing
distances. This observation is never cached. Other filters such as
generation or readiness can only reduce the eligible set at that snapshot.
Scopes within the maximum search breadth (1,000 nodes) use exact distance
and node ID ordering directly. Each search rechecks all filters, including
live permissions and revisions. If a larger scope's index search yields fewer
than requested, the same SQL statement sorts the eligible rows by exact
distance with the same precision, including `halfvec` for large dimensions.
An authorized scope containing fewer than K rows returns only those rows.
A full K from HNSW is still approximate. Measure the additional work for
small scopes and very restrictive filters when sizing an installation.

For scopes larger than 1,000 matching nodes, the read transaction asks
PostgreSQL to plan the vector query with the current parameters. This
allows the planner to consider the partial index for the actual dimension
and estimate the current filters. The setting ends with the transaction.
The query vector is a bound text parameter converted in an uncorrelated
scalar subquery. This allows generic plans to parse it outside the loop
over matching rows. Stored values, six-decimal input formatting and
dimension-specific distance precision remain the same.
A category or topic constraint can reduce a large workspace to a small
search. The bounded probe then requires a matching embedding version and
applies the same normalized category and topic filters as the distance
query. The count remains an upper bound. The distance query independently
checks the live generation, model, revision, access and dimensions.
A sufficiently large filtered set can still use approximate search.
For an exact scan the inner query returns the same distance key it
sorts on. The outer projection subtracts it from one for the score.
This avoids a second distance calculation and preserves the original
precision and node order, including ties at the limit.
Indexed nearest-neighbor searches use the full candidate list width of
1,000. This can increase time and memory consumption on large indexes.
It does not increase the number of results returned to the caller.

## Configure in Manager

1. Open **Settings → Models** or **Settings → System → Rerank**.
2. Choose the rerank provider:
   - **Local Apple Silicon (`mlx:<repo-or-local-path>`)**: pick a locally cached safetensors / MXFP8 reranker or enter any Hugging Face repo ID / local directory (`Qwen3-Reranker`, `mxbai-rerank-v2`, `BGE-Reranker-v2-Gemma`, or compatible causal rerankers). Powered directly by the in-process pure-Rust `memstation-metal` (`objc2-metal`) GPU engine — zero Python, zero C++, zero MLX runtime required. Saving loads or hot-swaps the model live without restarting `memstation serve`.
   - **Online cloud providers** (**Cohere**, **Jina**, **OpenRouter**) or **Local / compatible rerank API**: configure API root and credentials in **Settings → Providers → Rerank**, then select the provider and model ID. Switching away from `mlx` to an online provider or **Disabled** automatically releases local Metal weights to free unified memory.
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

## Built-in Managed Local Runtime (Pure-Rust Metal GPU / llama.cpp)

`memstation serve` embeds the pure-Rust `memstation-metal` (`objc2-metal`) GPU engine directly in-process so local Apple Silicon reranking and embeddings run out of the box with zero Python, zero C++, and zero MLX dependencies. On **macOS Apple Silicon (`aarch64-apple-darwin`)**, `auto` mode uses the in-process Metal engine:

- **Reranking**: 128-entry / 256 MB byte-budgeted delta-only Query Prefix KV LRU caching (zero `static_kv` duplication, two-level `kv_norm_rope_pack_2level` packing) with non-blocking speculative prewarm overlapped with DB/entity recall (including Stage-2 overlap on cold cascades), automatic Metal 4.0 NAX `matmul2d` W8A8 (`INT8 × INT8 → INT32 → BF16`) with exact full-row orthogonal Hadamard/DHT rotation and shared-weight W8A16 prefix prefill + final-layer tail on Apple Silicon NAX GPUs (M5+, automatically falling back to Metal 3.1+ SIMD kernels + pure-MSL tiled Causal GQA FlashAttention SDPA on earlier Apple Silicon GPUs), split-K final-layer last-token SDPA, request-level exact-text deduplication, shared bounded Document Token-ID LRU across co-resident models sharing a tokenizer (with crash-safe periodic background disk persistence under `MEMSTATION_RERANK_LOCAL_CACHE_DIR`), L1 + Redis L2 batch (`MGET`/`MSET`) score caching with partial-hit cascade reuse, cross-request same-query coalescing, a 2-row FP32 classifier head, and opt-in bounded RAM + NVMe INT8 group-64 Document-Side KV persistence for dedicated Document-First fine-tuned checkpoints (`qwen3_reranker_docfirst`, never auto-enabled on stock Query-First checkpoints) executing all heterogeneous-length cached documents in **one batched Metal command buffer** via GPU-native INT8→BF16 dequantization (`kv_dequant_i8_pack_varlen_doc`) and variable-prefix FlashAttention (`flash_attn_causal_varlen_*`) with parallel NVMe reads and Stage-2 prefetch overlap.
- In the shared Metal inference path, 128-wide causal attention skips padded query rows when a batch contains at least one entirely empty group of eight rows. The kernel uses the last valid key already available for each sequence. For dense batches and prefix prefill Metal specializes the same kernel without per-sequence bounds. Each retained row attends to the full prefix and its own causal history. The prompt, candidate budget, model precision and variable-prefix path for Document-First models are unchanged.
- **Cache Observability & Controls**: `GET /api/admin/cache` and Manager's **Operations → Cache** view report live L1/L2 Redis status, rerank/embedding score cache hit rates, resident local Metal KV memory (`static_kv`, delta query KV, `TokenIDCache`, and `Doc-KV` RAM/NVMe hit rates), plus `POST /api/admin/cache/flush` and `POST /api/admin/cache/clear`. `GET /api/admin/stats/tokens` and Manager's **Statistics → Tokens** view report upstream prompt cache hit rate, cached input tokens, and cache creation writes.
- **Embeddings (macOS Apple Silicon)**: Co-hosted local causal embedding inference (`mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8`, `4B`, `8B`, or local safetensors dirs), official asymmetric query instructions (`input_type=query` vs `document`) with BPE-verified static `query_prefix` KV caching, automatic Metal 4 NAX / Metal 3 SIMD acceleration with micro-batch preemption, last-layer last-token slicing, Matryoshka (`MEMSTATION_EMBEDDING_DIMENSIONS`) truncation before FP32 L2 normalization, and L1 + Redis L2 batch (`MGET`/`MSET`) vector caching.
- **Priority GPU Scheduling & Cross-Process Sharing**: Interactive rerank and online query embeddings preempt background bulk document embedding between micro-batches. Standalone mode (`memstation reranker`) publishes a `0600` loopback descriptor (`local-mlx-runtime.json` alongside `MEMSTATION_RUNTIME_STATE_PATH`) so sibling `memstation worker` processes can share one Metal process without duplicating weights or contending on the GPU.
- **Fallback**: Parallel **`llama-server` (`--parallel 8 -kvu -ctk q8_0 -ctv q8_0 --cache-ram 2048`)** for `.gguf` rerank models or non-Apple-Silicon platforms.

### Enable managed local Metal reranking and/or embeddings

No Python virtual environment or external MLX installation is needed. Configure the model directly:

```dotenv
MEMSTATION_RERANK_LOCAL_RUNTIME=auto
MEMSTATION_RERANK_LOCAL_MODEL=mlx-community/Qwen3-Reranker-4B-mxfp8
MEMSTATION_RERANK_LOCAL_ALIAS=qwen3-reranker-4b-mxfp8

# Optional: co-host local Apple Silicon Metal embeddings in the same process
EMBEDDING_MODEL=mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8
# Align Matryoshka dimensions with pgvector HNSW partial indexes (768, 1024, 1536, 2048, 2560, 3072):
# Qwen3-Embedding-0.6B (1024d) and 4B (2560d halfvec) hit partial HNSW indexes natively without truncation;
# for 8B (4096d), set 2560 or 3072 to stay high-dimensional while hitting halfvec HNSW.
MEMSTATION_EMBEDDING_DIMENSIONS=0
```

For lower online latency on Apple Silicon, `MEMSTATION_RERANK_LOCAL_MODEL` can also point to a smaller safetensors/MXFP8 model such as `mlx-community/Qwen3-Reranker-0.6B-mxfp8`, or combine `0.6B` (Stage 1) with `4B` (Stage 2) via two-stage cascade reranking.

> [!NOTE]
> `Qwen3-Reranker-0.6B` and `Qwen3-Reranker-4B` tie `lm_head` to `embed_tokens`, so their `mlx-community/*-mxfp8` safetensors repos load directly via `memstation-metal`. `Qwen3-Reranker-8B` uses an untied `lm_head.weight`; ensure your local safetensors weights retain `lm_head.weight`. Changing `EMBEDDING_MODEL` or `MEMSTATION_EMBEDDING_DIMENSIONS` changes the vector space and requires a Memory Generation Rebuild.

| Environment variable | Default | Purpose |
| --- | --- | --- |
| `MEMSTATION_RERANK_LOCAL_RUNTIME` | `off` | `off`, `auto` (Apple Silicon prefers in-process `memstation-metal` for non-GGUF models, else `llama`), `mlx`, or `llama`. |
| `MEMSTATION_RERANK_LOCAL_MODEL` | *(optional if embed enabled)* | Hugging Face safetensors/MXFP8 repo ID / local directory for Metal, or ranking-capable `.gguf` path for `llama`. |
| `MEMSTATION_EMBEDDING_LOCAL_MODEL` | *(optional)* | Default local Metal embedding model when `EMBEDDING_MODEL` is unset (otherwise `EMBEDDING_MODEL=mlx:<repo>` activates it automatically). |
| `MEMSTATION_EMBEDDING_DIMENSIONS` | `0` (native) | Optional Matryoshka dimension cap (`768`, `1024`, `1536`, `2048`, `2560`, or `3072` to hit pgvector HNSW indexes; prefer high dimensions with `halfvec` over aggressive truncation). |
| `MEMSTATION_MLX_LOCAL_URL` | *(auto-discovered)* | Optional external shared `memstation reranker` loopback URL (e.g. `http://127.0.0.1:18082`) for standalone launcher mode. |
| `MEMSTATION_MLX_LOCAL_API_KEY` | *(empty)* | Bearer token for `MEMSTATION_MLX_LOCAL_URL` when externally managed. |
| `MEMSTATION_RERANK_LOCAL_ALIAS` | `local-ranker` | Model alias exposed as `rerank_compatible:<alias>` when `MEMSTATION_RERANK_MODEL` is unset. |
| `MEMSTATION_RERANK_LOCAL_LLAMA_BIN` | `llama-server` | Binary path for `llama` backend. |
| `MEMSTATION_RERANK_LOCAL_PORT` | `0` (auto) | Loopback port on `127.0.0.1`; `0` allocates a free ephemeral port automatically. |
| `MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS` | `64` | Maximum candidate documents packed per Metal micro-batch. |
| `MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS` | `16384` | Maximum padded token area per Metal micro-batch. |
| `MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS` | `24576` | Per-document token cap for Metal runtime safety. |
| `MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB` | `2048` | Upper bound for local Metal KV/buffer cache memory budget. |
| `MEMSTATION_RERANK_LOCAL_KV_CACHE_TYPE` | `q8_0` | KV quantization type for `llama-server` (`-ctk`/`-ctv`; set `f16` or empty to disable). |
| `MEMSTATION_RERANK_LOCAL_CACHE_RAM_MB` | `2048` | Prompt KV RAM cache budget in MiB for `llama-server` (`--cache-ram`). |
| `MEMSTATION_RERANK_LOCAL_CACHE_DIR` | *(empty)* | Optional local directory for persisting `TokenIDCache` snapshots and bounded Document-First INT8 KV files across restarts. |
| `MEMSTATION_RERANK_DOC_KV_RAM_MB` | `512` | Bounded L1 RAM budget in MiB for Document-First INT8 KV cache entries (active only on `qwen3_reranker_docfirst` models). |
| `MEMSTATION_RERANK_DOC_KV_DISK_MB` | `4096` | Bounded L2 NVMe disk budget in MiB for Document-First INT8 KV cache entries. |
| `MEMSTATION_RERANK_DOC_KV_MIN_TOKENS` | `256` | Minimum document token length eligible for Document-First INT8 KV caching (4B+ models). |
| `MEMSTATION_RERANK_LOCAL_PARALLEL` | `8` | Parallel slot count for `llama-server` (`--parallel N -kvu`). |
| `MEMSTATION_RERANK_LOCAL_CONTEXT` | `32768` | Context size for `llama-server`. |
| `MEMSTATION_RERANK_LOCAL_STARTUP_TIMEOUT_SECONDS` | `120` | Readiness timeout while loading and warming up the local model. |

The managed runtime binds strictly to `127.0.0.1` when exposing loopback HTTP (`memstation reranker` or `llama-server`), protects `/rerank`, `/rerank/cascade`, `/rerank/prepare`, `/v1/embeddings`, and `/admin/load` with an ephemeral per-process bearer token (unless `MEMSTATION_RERANK_API_KEY` is explicitly provided), registers a `local_reranker` readiness check, and shuts down cleanly with `memstation serve`. Cloud rerank providers (Cohere, Jina, OpenRouter) and OpenAI-compatible embedding providers remain independently selectable in Manager.

## Standalone Local Launcher (Pure-Rust Metal or llama.cpp)

You can also run the local reranker as an external process via `scripts/dev/local/run-reranker.sh` (or `memstation reranker` directly).

For **Pure-Rust Metal on Apple Silicon**:

```bash
MEMSTATION_RERANK_BACKEND=auto \
MEMSTATION_RERANK_LOCAL_MODEL=mlx-community/Qwen3-Reranker-4B-mxfp8 \
MEMSTATION_RERANK_ALIAS=local-ranker \
bash scripts/dev/local/run-reranker.sh
```

For **llama.cpp (GGUF)**, use a GGUF converted for ranking with a dedicated classifier head. A GGUF with
only a language-model head cannot be treated as a reliable reranker probability API.
`memstation prepare-reranker` (pure Rust, zero Python) prepares the yes/no head from compatible Qwen
weights, following [llama.cpp's conversion](https://github.com/ggml-org/llama.cpp/blob/620d2225c/conversion/qwen.py).
A GGUF already converted for ranking can be used directly. Generation and embedding
providers remain independent of the local reranker.

```bash
cargo run --release --manifest-path apps/server/Cargo.toml -p memstation-cli --bin memstation -- \
  prepare-reranker /path/to/source-reranker.gguf /path/to/ranking-reranker.gguf

MEMSTATION_RERANK_BACKEND=llama \
MEMSTATION_RERANK_LOCAL_MODEL=/path/to/ranking-reranker.gguf \
MEMSTATION_RERANK_ALIAS=local-ranker \
bash scripts/dev/local/run-reranker.sh
```

Then set the MemStation deployment:

```dotenv
MEMSTATION_RERANK_MODEL=rerank_compatible:local-ranker
MEMSTATION_RERANK_BASE_URL=http://127.0.0.1:18082
MEMSTATION_RERANK_API_KEY=
```

The `llama.cpp` launcher binds loopback and uses a 32768-token context (the model's native window) with `--parallel 8 -kvu` (unified KV cache with shared query-prefix evaluation across parallel slots). The context must hold the query plus the longest submitted document: llama.cpp rejects the whole request when one document overflows, and MemStation then keeps the first-stage order for that search (`degraded`, `provider_error`). Byte length is not a reliable token bound, so size the window for the longest records you index; short segment records fit easily, while whole-session records can exceed 8,192 tokens. Context, parallel slots, port, bind address and binary path are configurable in the script. Start the reranker before MemStation when testing externally. The [llama.cpp endpoint](https://github.com/ggml-org/llama.cpp/blob/620d2225c/tools/server/README.md#post-reranking-rerank-documents-according-to-a-given-query) supplies the Jina-compatible wrapper when `documents` is used.

## Bounds and failures

The default candidate multiplier is 6 with a pool of 30 to 100 candidates.
System settings and the server accept integer multipliers from 1 to 16 and
pool sizes satisfying `1 ≤ minimum ≤ maximum ≤ 200`. Configure these in
System settings or with `MEMSTATION_RERANK_CANDIDATE_MULTIPLIER`,
`MEMSTATION_RERANK_MIN_CANDIDATES` and `MEMSTATION_RERANK_MAX_CANDIDATES`.
A wider pool can improve recall and increases Stage-1 scoring work. With
cascade reranking enabled, Stage 2 refines up to 20 candidates by default.

For nonempty queries that include conversation segments, the lexical and dense
requests use the configured candidate formula with twice the requested result
count. The independent prefetch floor remains `4 × min(top_n, 50)`. At the
default gateway limit of eight, each request can collect 96 candidates. A
Key Memory-only lookup uses the ordinary window. Graph expansion, model
admission and final result limits remain separate. The additional candidates
can increase retrieval work without adding another retrieval request.

For quantitative queries, the inverted index can also seek common English
spellings, symbols and Chinese names for the same unit of distance, mass,
volume or time. For example, a question in kilometers can find a distance
recorded as km or with the Chinese word for kilometers. A unit contributes
at most half a query term's weight across its alternative spellings.
The whole query adds at most
12 terms. Alternatives with no visible posting do not affect normalization.
The in-memory and PostgreSQL indexes use the same vocabulary, weights and scope.

PostgreSQL computes corpus size, average length and term frequencies over
the same active documents. Workspace, partition, generation, type and facet
filters apply before scoring or limiting results. This prevents private or
invalidated postings from changing visible scores or crowding out matches.
The partial-word fallback uses the same access checks.

The postings query sums per-term contributions in a fixed order so rounding
preserves ties between documents with identical term weights, frequencies
and length. The final order uses score, matched term count and node ID.

This lookup uses existing word and CJK postings. It does not convert
quantities, split arbitrary product codes, or use single-character symbols
as alternatives. A compact expression such as `20km` may be indexed only
as a single word. Embeddings, literal overlap tests, historical filters and
the source text sent to the reader retain their original inputs.

Calls use the existing provider timeout, retry and telemetry path. Unknown/duplicate indexes, missing fields, nonfinite/out-of-range scores and incomplete batches cannot partially modify ranking. Provider failures fall back to the original candidate scores. Cancellation of the caller remains cancellation. Engine diagnostics and trace attributes distinguish `disabled`, `skipped`, `applied`, and `degraded`; they contain fixed error codes, not upstream response bodies or credentials.

## Scoring

There is one scoring contract. A complete, validated reranker batch supplies query
relevance. Final score is relevance multiplied by importance clamped to
`[0.9, 1.1]`, time adjustment `0.9 + 0.1 × time_decay`, and the stale-fact penalty.
A true zero relevance stays zero. Conversation and supersession signals remain
visible for explaining candidate admission, but are not late relevance bonuses.
Historical validity, explicit time filters and authorization still run before ranking.

Without a configured model, or when inference fails validation, bounded hybrid
relevance combines dense and BM25 lexical agreement (`primary + (1 - primary) * secondary * 0.50`
when both channels fire, preserving single-channel scores when only one fires) then takes
`clamp(max(direct, entity, graph, source_turn_score, summary_score), 0, 1)` with the same bounded
secondary factors. Invalid batches preserve the first-stage scores.
Components identify `relevance_v1` or `hybrid_v2` according to the signal
actually used.
Clear the model reference to disable reranking. Removed settings are rejected.

For an attributed single source turn with positive direct relevance `d`, a
speaker name mentioned in the query contributes `s = 0.25` when entity
signals are active. This text match has no effect on identity or permissions.
With relation signals active, either immediate neighbor can supply context.
For each neighbor let `n` be its direct score and `m` the smaller of its
dense and lexical scores. The adjacent contribution `a` is the maximum of
`0.25 × n × (n + m) / 2` across eligible neighbors. Missing signals contribute
zero. Debug components report `source_turn_score = d + d × (1 - d) × (s + a)`
only when it improves hybrid relevance.

Both turns must already be authorized positive matches in the same user,
workspace, partition, generation, conversation and positive source revision.
Superseded records and ambiguous positions are excluded. The calculation
uses original direct scores for one hop. It performs no additional reads
and leaves validated model scores, including zero, unchanged.

### Summary support

In a current neighborhood or evidence search, a summary must lead by both
direct relevance and final score, match at least two query terms and have
[unambiguous live support](graph-memory.md#summary-support). Only an already
eligible fact with positive direct relevance can benefit. The check runs
after the minimum score filter and before the final result limit.

Let `d` be the fact's direct relevance. Let `s` be the smaller of the
summary's direct relevance and its final score divided by the fact's
importance, decay and freshness multiplier. For a unique citation, `r`
is edge weight times confidence. For a unique conversation match, `r`
is the existing fact companion factor. Only one applies. The component
`summary_score = d + d × (s − d) × r` is recorded only if it raises relevance.
The fact stays behind the summary. A validated reranker result takes
precedence, including a score of zero.

The same-conversation test requires a content term in the question, summary
and fact. When another current lexical fact hit uses that term, it must share
an adjacent content term with the proposed fact, or that cue is discarded.
The auxiliary comparison reads at most 12 KiB across these texts. If they
exceed the budget, the original order stands. This check establishes topic
overlap. It cannot establish that two claims are true or describe one event.

## Candidate selection and evaluation

The service orders borrowed candidates across channels. It formats each admitted record once, after checking for a nonempty node ID, nonblank content and a unique submission. Sorting keeps the full metadata and source references on the original document. The provider receives owned text for the bounded batch. Sequential promotion retains an input copy for the second stage. Provider calls, tie order, scoring and permissions are unchanged.

Candidate collection, model admission and final Top N are separate. Successful
inference admits only the fully scored pool; invalid batches preserve first-stage
results. Dense and lexical channels each reserve a third of the bounded model pool
before preliminary-score filling; when mixed pools (`>= 12` slots) contain both
verbatim conversation segments and derived records, admission reserves a lightweight
`12.5%` (`max(2, limit / 8)`) segment passage floor across distinct conversations alongside
a proportional `max(4, limit / 5)` per-conversation derived anti-monopoly cap, and post-rerank
`top_n >= 10` selection preserves the top five hits while folding redundant duplicate-quote
restatements and rewarding confident uncovered query terms without penalizing summaries or
distinct-turn facts from the same session. The `preliminary` selection remains available for
ablation. This is channel and stratum reservation, not RRF or BM25.

Position-based boosts and duplicate discounts apply within one revision of the same conversation, user, workspace, partition and generation. A continuous passage is compared by its full inclusive range. The redundancy discount requires coverage of every position. A partial message cannot establish full coverage. The session-level relevance signal is independent of position matches.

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
[evaluation guide](../../apps/server/tests/eval/README.md). Per-run measurements and
verification records belong in local ignored archives.

To run the live Apple Silicon Metal parity & cascade test against cached local weights:

```bash
cd apps/server
cargo test --release -p memstation-metal -- --ignored --nocapture
```

The test is marked `#[ignore]` so it skips in default CI. Keep original LOCOMO data and full evaluation artifacts outside version control.
