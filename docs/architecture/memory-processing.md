# Memory processing and usage

MemStation supports two extraction engines under one source, scope and storage
contract. The deployment policy is explicitly `generative` (default),
`lightweight`, or `hybrid`. Server and worker roles must use the same configuration.
An unavailable encoder or LLM fails its task; neither silently switches engines.

## Processing policies

All policies index retained original text before narrative summarization and
semantic analysis. Source indexing materializes message parts without calling a
generation, media-extraction or scoring model. Embedding tasks run independently.
Raw segments use explicit neutral importance/decay values of 1, with
`score_reason=neutral_source_policy`; these are ranking defaults, not semantic
importance judgments. LLM-derived records retain their validated model scores.

| Policy | Local encoder | Generative processing |
| --- | --- | --- |
| `generative` | Always used for source entity indexing | Existing summary, direct-original-source analysis and Key Memory consolidation |
| `lightweight` | Exact entity mentions and a routing classification | Not requested |
| `hybrid` | Same grounded observations | Model signal, unsupported attachment input or a reproducible audit sample promotes the original conversation |

Lightweight records are `entity` observations whose `interpretation` is
`source_mention`. They preserve the exact source quote, code-point SourceRef and
UTF-8 evidence offsets. They do not assert user preferences, completed events,
actor identity, canonical entity equivalence or fact supersession. Assistant
messages are not admitted as user evidence. Relations and durable semantic facts
remain in the validated generative path; no keyword/template fact fallback is
restored. Recognized names never become Actor IDs through string matching. In lightweight
mode, explicit Key Memory writes preserve supplied/default scores and do not
invoke the scoring LLM; this does not create inferred facts.

The encoder receives only source text windows and the configured inference
identity, not persistent user/workspace IDs, benchmark IDs, answers or labels.
Windows have at most 512 code points with 64-code-point overlap, at most 256
windows per request. Overflow fails explicitly after original indexing. Responses
are limited to 1 MiB, and checkpoints to 4 MiB. Returned model revision,
splitter, spans, confidence ranges and record counts are validated before writes.
Overlap mentions are deduplicated by exact original source position.

The hybrid signal threshold is configurable and **not a calibrated probability
of semantic correctness**. An empty entity list alone never suppresses promotion.
Audit sampling is deterministic and scope/source/policy bound. The semantic text
budget applies to the promoted original conversation, retaining neighboring
speaker turns and dates rather than sending only extracted names. A budget block
is `deferred_budget`; a nonselected hybrid conversation is `deferred`.
Lightweight mode is `not_requested`. These states are distinct from successful
semantic processing. The default stays generative until a workload-specific
paired evaluation justifies another policy.

Original indexing records `source_index_status=stored`; this means relational
source records exist, not that every asynchronous vector has completed. Model
calls, indexing jobs and semantic progress are separate. Operational task replay
can retry failures after correcting configuration. Explicit generation rebuilds
also use the configured policy and immutable retained snapshots; historical data
is not automatically deleted or rebuilt when changing policy.

Validated local extraction checkpoints are persisted with first-writer-wins
semantics. Their identity includes the exact source revision/content, generation,
model/weight revision, splitter, schema version, threshold and audit/budget policy.
Replay validates persisted spans again. Source checkpoints are storage internals,
excluded from public conversation and memory metadata. Source deletion and
generation disposal continue through existing lifecycle controls.

## User turns in injected context

New conversation segments record the sequence number and UTF-8 byte range of
each user message from its structured role. During context injection, primary
records take priority. If space remains, the gateway can add reading guidance
and quote complete user messages from the same authorized search, up to rank
128. It checks the segment hash and message boundaries, skips duplicate turns
across overlapping segments and counts timestamps and headers against the
injection budget. Segments without verified ranges remain eligible as whole
records. Excerpts carry `excerpt_sequences` in the injection result. Search
ordering and the requested result count are unchanged.

When primary records are present, supplementary messages use at most 12 KiB
of the remaining budget, including formatting. Selection combines segment rank
with query terms in the user's own words. Terms shared by many candidate
messages carry less weight. A strong match can promote the preceding user
message within the same conversation, at most two message positions away.
This promotion applies once.

The gateway spends the first two thirds of the remaining excerpt budget in
relevance order. Up to one third is reserved for brief background from different
conversations. Each conversation can contribute at most one message through
this reservation, its earliest eligible user turn among the verified primary
and candidate records. An opening already in the primary records needs no
second copy. Earlier message positions take precedence, with relevance breaking
ties. The message text must fit one quarter of the reservation in both bytes
and words. The gateway uses this reservation only if at least half the eligible
turns could each fit that individual share. Otherwise, brief replies could
displace more informative messages just because the remaining space is small.
Formatting also counts against the budget. If the strongest match needs the
full budget, it keeps priority. Remaining space goes back to the ranked turns,
including long messages.

Selected turns are grouped by conversation and recording time, then restored
to message order within each group. The numbers are original message positions.
Replies and gaps may be absent.

The date on an excerpt records the source time. An event described in the
message may have occurred earlier or may still be planned. The reader should
resolve references within a conversation, match people and events before
combining statements, and distinguish personal contributions from group
outcomes. Missing records leave the count unknown. For current state, a later
applicable update takes precedence even when it is less specific. New advice
can draw on recorded preferences without claiming a prior recommendation.

## Local encoder service

The pure-Rust `memstation-extractor` crate (running in-process or standalone via `memstation extractor`) implements the version-1 authenticated
`POST /extract` (source extraction and routing) and `POST /entities`
(query spans only) contracts using ONNX Runtime (`ort`) with GLiNER ONNX models — zero Python required. Query extraction skips the semantic-routing
classifier. MemStation owns validation,
authorization, promotion, persistence and task scheduling. It serializes inference
through a bounded FIFO (`InferenceGate`) and rejects queue overflow or expired waits, keeping
worker retry/backpressure explicit. Queries require `X-Memstation-Timeout-Ms`
with the caller's remaining timeout (1–5,000 ms). Their queue wait is limited to
half that budget and at most 100 ms; the server still enforces the total deadline. Its bind
address defaults to loopback. It does not log source text or credentials.

Run the standalone extractor server with the unified `memstation` binary:

```sh
bash scripts/dev/local/run-extractor.sh
# Or directly:
memstation extractor \
  --host 127.0.0.1 --port 8092 \
  --token "$MEMSTATION_EXTRACTOR_TOKEN" \
  --model "$MEMSTATION_EXTRACTOR_MODEL" \
  --revision "$MEMSTATION_EXTRACTOR_REVISION" \
  --splitter char
```

Environment variables for `memstation extractor`:

| Variable | Meaning |
| --- | --- |
| `MEMSTATION_EXTRACTOR_MODEL` | Configured GLiNER ONNX model reference (Hugging Face repo ID or local directory); no runtime model is hardcoded |
| `MEMSTATION_EXTRACTOR_REVISION` | Immutable 40-character HF commit SHA for GLiNER |
| `MEMSTATION_EXTRACTOR_SPLITTER` | `char` or `whitespace`; must match the server policy |
| `MEMSTATION_EXTRACTOR_TOKEN` | Shared service credential |
| `MEMSTATION_EXTRACTOR_HOST` / `PORT` | Defaults `127.0.0.1` / `8092` |
| `MEMSTATION_EXTRACTOR_MODEL_PATH` | Optional local directory containing pinned ONNX weights and tokenizer |

GLiNER runs via `ort` (ONNX Runtime) and a pinned Hugging Face snapshot or verified local directory. Legacy Linux-only PaddleNLP UIE is no longer supported. Review each selected weight's license independently from the library license.

For the Rust server (`memstation serve` / `worker`), set:

| Variable | Default / requirement |
| --- | --- |
| `MEMSTATION_MEMORY_PROCESSING_STRATEGY` | `generative` |
| `MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_TIMEOUT_MS` | `200`; query extraction plus indexed lookup/posting budget, maximum `5000` |
| `MEMSTATION_MEMORY_PROCESSING_ENDPOINT` | Required encoder base URL for all processing strategies |
| `MEMSTATION_MEMORY_PROCESSING_TOKEN` | Required; same credential as the encoder |
| `MEMSTATION_MEMORY_PROCESSING_MODEL` | Required; matches the encoder |
| `MEMSTATION_MEMORY_PROCESSING_REVISION` | Required; matches pinned weights |
| `MEMSTATION_MEMORY_PROCESSING_SPLITTER` | `char` |
| `MEMSTATION_MEMORY_PROCESSING_THRESHOLD` | `0.75` |
| `MEMSTATION_MEMORY_PROCESSING_AUDIT_RATE` | `0.1` |
| `MEMSTATION_MEMORY_PROCESSING_MAX_SEMANTIC_BYTES` | `131072` source-text bytes |

Model/splitter support does not establish language quality. In particular, test
Chinese variants, negation, quoted authors, plans and later corrections before
selecting a default. Missing media cannot become text-derived visual facts.

Entity-assisted query retrieval is a mandatory part of every ingestion strategy.
See [entity recall](entity-recall.md) for configuration, bounds and diagnostics.

The local encoder runs one inference at a time. Valid source requests can wait
in FIFO order for up to 10 seconds, with at most eight waiting requests. This
absorbs ordinary worker contention without increasing model calls or weakening
source-span validation. Overflow or queue expiry returns `503 busy` with
`Retry-After: 1`; the worker retains its bounded retry/failure contract. Query
entity requests do not wait behind source jobs and keep their short caller
deadline. Invalid requests are rejected before queue admission. HTTP rejection
status codes are retained in server task errors; response bodies, source text and
credentials are never included in those errors. Queueing does not guarantee
completion under sustained overload or a failed encoder.

## Usage panel and API

Open a workspace and select **Usage**. The SSR/BFF page shows UTC date filters,
stage, strategy, model, provider outcome, daily tokens, stage mean duration,
job-retry call counts and paginated call records. Audience partitions retain the
same scoped authorization checks as individual ledger reads.

`GET /api/v1/usage/summary` and
`GET /api/admin/workspaces/{workspace}/lifecycle/usage/summary` accept RFC3339
`since`/`until` (half-open interval), `stage`, `strategy`, `status`, and `model`.
The report defaults to the last 30 days and accepts at most 366 days. The
corresponding `/usage` list accepts the same filters plus `after`/`limit`.
Reports aggregate the whole interval, never just the visible page. `usage.read`
is required; private calls are visible only when the caller can read all of their
participating partitions.

GraphQL exposes `memoryUsageReport` and filtered `memoryBackgroundUsage` under
`WorkspaceScope`. gRPC `AIUsageRequest` carries the same filters; set
`include_report=true` to return the aggregate report with the records. Both data
and administrative transports share the same service.

The ledger now covers direct summary/analysis/scoring/evidence generation,
embedding and rerank calls, broker calls, and local extraction. Each provider
adapter invocation has its own record, including output-truncation retries.
Provider/SDK-internal network attempts are not claimed as separately observed.
Job attempt numbers identify requests from retried tasks. A `complete` provider
outcome means a response was returned, not that downstream memory validation
succeeded. Use job status for processing failures.

Tokens come from returned usage, never token limits or request-length estimates.
Absent/zero-only usage is conservatively unreported. Local encoders have no
generation-token billing. Costs are only reported upstream charges, summed as
exact decimals per currency; missing prices remain unpriced. Direct calls do not
receive invented API prices. Broker amounts remain references, never additional
charges in MemStation's token-usage billing. Host amortization, storage and
downstream reader spend are not inferred from this panel.

The versioned migration `202610270001_memory_processing_usage.sql` adds ledger
stage, strategy, duration and usage-known fields. Existing historical rows retain
unrecorded strategy/stage metadata; positive recorded token counts are marked known,
without inventing missing usage, strategy or historical prices.

## Dependencies and validation boundaries

The extractor crate runs on Rust `ort` (`2.0.0-rc.15`, targeting ONNX Runtime 1.31) and `tokenizers` (`0.23.2`), pinned in `apps/server/Cargo.lock`, with zero Python runtime dependencies.

The automated contract/provenance tests use deterministic ONNX fixtures, not model
quality claims. Model selection, router calibration,
joint summary/extraction and reader-cost ablations remain manual paired
experiments, outside default CI/nightly benchmark gates. Do not infer achieved
cost savings or corpus quality from a transport smoke test.

The memory preview uses the same deployment processing policy, including the hybrid
semantic budget. Lightweight preview emits only source mentions; it does not call
the generative pipeline. Preview calls are recorded with a `preview.` stage prefix.
