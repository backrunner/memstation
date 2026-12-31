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
| `generative` | Always used for source entity indexing | Summarization and analysis of original sources, followed by Key Memory reconciliation |
| `lightweight` | Exact entity mentions and a routing classification | Not requested |
| `hybrid` | Same grounded observations | Model signal, unsupported attachment input or a reproducible audit sample promotes the original conversation |

For active generations, the [Key Memory worker](llm-memory.md#key-memory-reconciliation)
currently copies qualifying validated facts into pending entries. The required
LLM merge with existing Key Memory is still missing. Automatic promotion uses
the union of the tool and automatic key lists in the production worker.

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
are limited to 1 MiB. Returned model revision,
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

The worker writes validated local mentions and generated documents without
a separate checkpoint of the model response. Replaying a job can repeat
extraction or generation. See [Failures and retries](llm-memory.md#failures-and-retries)
for validation and retry behavior. Source deletion and generation disposal
continue through existing lifecycle controls.

## Observed windows

See the [upgrade and recovery guide](../contracts/independent-memory-integration.md#upgrade-and-initialization)
for the message and snapshot provenance fields and the stream progress migration.

The event API preserves the Integration namespace, external thread, original
speaker and occurrence time. A confirmed bot delivery becomes an assistant
turn. Client metadata cannot supply provenance. A raw segment links only
the message parts in its sequence range. An edit retires the previous window
and schedules its remaining live messages for indexing. A tombstone prevents
a late create or an old embedding task from restoring withdrawn text.

Segments, lightweight mentions, summaries and generated records carry
the same source conversation revision. Derived records may depend on all
messages in a window for invalidation. Only text actually displayed to a
reader counts as visible source evidence.

Canonical entity retrieval matches names within an authorized scope. The
generated node identity includes the user, workspace, entity kind and
normalized name. Each observed window owns its occurrence and quote evidence.
A retry keeps the same node. Retiring one window leaves other occurrences
searchable. A fresh index generation has distinct node IDs. Rebuild an
existing index from verified originals to apply the new identity scheme to
historical records. Leave older generations intact for rollback.

Each stream has two positions. The accepted position advances on commit.
The indexed position is the longest consecutive prefix whose surviving
windows are processed and whose required node revisions have been embedded.
A failed or incomplete earlier window blocks later completions. Track the
generation together with the positions. See the [event contract](../contracts/memory-service.md#events-sources-and-windows).

### Rebuilding an observed index

The Worker enumerates closed conversations in stable pages and pins the
snapshot identity and hash before processing. It checks that the original
conversation still matches, retains its revision and start time, and reuses
the deployment's extraction policy. Raw fragments, mentions and generated
records have generation-scoped identifiers. Source and graph readers use
the selected generation for every lookup.

A rebuilt window records the exact set of node IDs and revisions acknowledged
by the vector store. It cannot move the live prefix while the build is inactive.
Activation and rollback recheck all current closed observed windows before
switching generations. An incomplete build or changed revision leaves the
current generation in place. With pgvector the write and the transition to
`ready` share one conditional database statement.

## Current search and fact revisions

The search engine resolves the user, workspace and generation before expanding
results. It reads companions for all seeded conversations in one batch, then
applies the original seed order and scoring rules. The segment policy applies
to the batch. Private partitions and invalidated records stay outside this
workspace read.

Current searches load revision identifiers and scope fields for all matching
fact groups in a separate batch. A normalized group narrows the index lookup.
The original fact key, subject actors and applicability must also agree.
Only verified aliases transfer scores to a visible current version. This keeps
unrelated records distinct even when punctuation in their keys normalizes to
the same value. Read errors propagate to the caller. Historical queries with
`as_of` or `known_at` retain the requested time boundary and skip this step.

## User turns in injected context

The gateway selects whole records and complete user messages from up to 128
authorized candidates while keeping the separate Key Memory lookup at highest
priority. The search API continues to return full records at the requested limit.

The gateway reserves a candidate pool for authorized original segments.
At budgets of 2,048 tokens or less it omits entity mentions and redundant
summaries or impressions covered by segment candidates. It also compares
derived records with the leading hit to filter out unrelated material.

The first pass packs `KeyMemory` and original segments. A derived record
with `source_quotes` can count as redundant only if every quote is visible
in the specified message. The user, workspace, partition, generation,
conversation and positive conversation revision must match. The gateway
reconstructs excerpts from the original ordered spans and checks any
byte offsets against the UTF-8 message body without its role label. Text
in another turn cannot satisfy a citation. Without quotes, a whole segment
must contain the full text of the record. Records carrying a supersession
are exempt from this duplicate check.

The gateway first tries uncovered conversations in spare space, retaining
every previously selected record and excerpt. When space must be shared,
it preserves Key Memory and checks the number of distinct conversation
revisions separately for each user, workspace, generation and partition.
If a verbatim source would disappear, it keeps the original window when
the only additions are background records with no independent citation,
supersession or new original text. With quotable segments the allowance
for derived records is one fifth of the budget, with a 96-token minimum
within the overall cap. Up to six records can fit, each costing at most
128 additional estimated tokens. Their lines include `recorded`, `scope`
and any non-active `status`.

Search and injection report `query_embedding_tokens` once per request from the
completed query embedding, including a miss or a subsequent vector-store error.
A lexical-only search, an empty query or a missing receipt reports zero. This
field describes the returned usage, not a provider billing record. Effective-time
searches use the same accounting and propagate explicit access denials.
Known-time searches skip current vectors.

Context usage is estimated conservatively as the larger of UTF-8 bytes divided by
four (rounded up) and twice the whitespace-delimited word count. Headers, dates,
speaker labels and reading guidance count toward the same budget.
Independent segments are charged one numbered row at a time using the same
headers and text as the final renderer. A typed section or a possible overlap
in a shared revision triggers a full rendering to account for changed rows.

Indexing records structured user and assistant message spans in `user_turn_spans`
and `assistant_turn_spans`, storing the original 1-based sequence number and
UTF-8 byte range. When primary records are present, the first pass can
spend up to 12 KiB on supplemental user turns. The gateway verifies the
segment `content_hash`, ordered non-overlapping message boundaries, active
status, and sequence bounds. Turns already covered by primary segments or
hydrated source turns in the same revision-scoped `SourceKey` are skipped.
Supplemental user turns are prioritized by retrieval rank, inverse-document-frequency
query term overlap, and immediate sequence continuity within the same source
revision, reserving up to one third of the excerpt allowance for compact
conversation openings when space permits. Excerpts use request-local opaque
conversation labels (`C1`, `C2`, ...) and conversation-local speaker ordinals
(`C1-P1`), carry `excerpt_sequences` on their returned view documents, and
keep only the quoted positions' source links, speakers and times. A view does
not inherit the original segment's span offsets or claim a continuous range.
Stored records and search results keep the complete text.

Use recorded message times when present. A segment's explicit
`session_started_at` takes precedence over its recorded `created_at`.
Both stores preserve a nonzero recording time on import for segments,
summaries, impressions, facts and generic items. Upserts retain the first
recording time. Replacing segments uses the recorded times on the new rows.
An explicit `activity_at` drives recency. The write clock belongs in
`updated_at`. Fact history records when a revision became known at write
time, even on historical imports. Existing rows cannot recover missing
source timestamps without the original records.

An authorized source reader must return the original role-prefixed text,
one-based message position, conversation revision and all message parts
in order. Partial or inconsistent references cannot supply an original turn.
Key Memory stays bound to the principal and cannot open a source window.

When a primary segment cannot fit, the gateway can compare this layout with
a second one using the same ranked candidates. The first segment stays whole.
Later exchanges can release space only when structured spans account for every
message and the user request itself matches the query. The gateway protects
short replies, new numeric values, matches found only in the reply and distinct
replies to the same normalized request. It keeps trailing user corrections.
It also requires the exact same assistant message in an earlier retained
exchange with verified boundaries. A quotation inside a user statement
cannot satisfy this condition. The excerpt omits the repeated occurrence
and its attribution, so its source view must exclude those positions.

The second layout must preserve every user turn from shortened records and
every excerpt already shown, add a direct match and admit more additional user
turns than the number of replies omitted. It must fit within both the original
rendered byte count and token estimate, including guidance and attribution.
Neither layout changes retrieval ranking, queries or model calls.

### Shared time labels

Gateway injection reserves a separate timestamp for every dated message
during selection. After packing and source expansion, consecutive positions
within the same visible segment can share one time label. For example,
`#3-5=2025-01-04 Sat 08:12:13+08:00` applies to positions 3, 4 and 5 inclusive.
Speaker labels remain attached to individual positions. A gap, invalid time,
different UTC offset or different instant starts a new run. Equality is checked
before formatting to seconds, including fractional seconds.

When a single shared time covers every visible message in a segment, the
gateway writes the range once. For example, `C2 #3-5=2025-01-04 Sat 00:12:13Z`
identifies both the visible interval and its timestamp. Here `Z` means UTC.
Other offsets retain their sign, hours and minutes. The interval starts
after any verified overlap. Single messages and partially covered intervals
keep their separate segment label.

When two or more positions under the same time label have known speakers,
the gateway lists each speaker alias once, in order of first appearance.
For example, `speakers #3,#5=C1-P2 #4=C1-P1` assigns positions 3 and 5 to
the same speaker and position 4 to another. The message bodies stay in
chronological order. Only the listed positions belong to an alias. A missing
speaker leaves a gap. A single attributed position keeps the individual
format, such as `#3 speaker C1-P2`. Each alias belongs to one conversation
in the current request.

This step uses recorded position metadata and verifies the full original
prefix. It leaves the selected records, references, user text, guidance and
supplemental excerpts intact. Historical storage,
retrieval scores and the standalone evidence packet are unchanged.

### Additional user excerpts

After checking linked originals and compacting time labels, the gateway
can add directly matching user turns from the authorized ranked pool.
This pass runs when labels shrank or the requested byte allowance exceeds
the first pass's 12 KiB ceiling. It makes no new storage, embedding or
model request.

Linked originals keep the conversation label of the summary or fact that
cited them. The gateway assigns labels to the whole records first, then to
ranked candidates in order, including those that do not fit. Both excerpt
passes use that same order. If a linked block ends the selection, the
gateway starts a new user section so readers can tell where replies stop.

Each addition needs a complete original user turn, a current source revision
and valid message links. When choosing new segments, the gateway skips
records already in the prompt, ambiguous message IDs and conflicting
revisions. A different message ID cannot reopen an excerpt position
already shown in that source revision.
Other positions in an overlapping segment can still qualify. Identical text
at independent positions retains its own attribution. Historical or filtered
reads that cannot expand originals skip this pass.

The gateway first reserves space for an individual timestamp on each
additional quote. After selection, quotes in one conversation group can
share a time label if every timestamp matches, including fractional seconds
and the UTC offset. For example, `#1,#3=2026-01-09 Fri 08:15:03+08:00`
applies to positions 1 and 3 only. Each quote keeps its own position, role
and recorded speaker. Different or missing timestamps keep separate labels.

### Completing a partial excerpt

The gateway can use the remaining space to show other matching user turns
from a segment already quoted in part. It requires one original and one
selected record with matching identifiers, scope and positive revisions.
It reconstructs the existing excerpt from the verified original spans and
checks its full text, ordered message parts and attribution metadata.
An ambiguous match or an inconsistent view prevents expansion. Linked
originals and whole records stay intact.

Only directly matching user statements compete for this space. A segment
may have ranked highly because of a message already displayed. The gateway
therefore compares the remaining statements by the distinct query terms
they contain. Terms found in fewer of those statements carry more weight.
Ties preserve the original segment rank and message order.

New lines appear before the reading guidance and footer. Each keeps its
original message number even if it occurred before a quote already shown.
Use these numbers to recover the source chronology. The returned record
stays in place and lists all quoted positions and references in source order.
No additional search is needed. Both the byte and estimated token limits
apply to the complete formatted prompt, including every heading, timestamp
and speaker label. Request and gateway context limits still take precedence.

The initial user section reserves the full cost of individual time labels
until the linked originals and all earlier additions are fixed. The gateway
keeps a shorter rendering of the same selected turns when timestamps and
offsets agree within a group. It replaces only the exact section it rendered,
adjusting its position for any shortening of the whole-record prefix.
Text that looks like a label inside a quote has no effect on this step.

When that replacement frees space, the gateway can append missing
user statements from verified excerpts. It reuses the same eligibility
checks, ranking and limits. The original linked positions stay protected
even if new records have since been appended. When linked replies still
end the section, the next user statement must also pay for a new heading.

In the final gateway prompt, a user excerpt group uses a short heading
such as `[C2]` when every quoted message has a valid timestamp. The
individual or shared message times remain visible. A single missing or
invalid time keeps the session date or its unavailable label for that
group. This matters when a historical conversation was imported later.
The stored session time, ordering, speaker aliases and source links stay
unchanged. Linked blocks can contain replies and keep their own headings.

The renderer records the generated headings and their byte positions.
It verifies the entire set of replacements in each section before
shortening it. Earlier selections pay for full headings. After shortening
them, the gateway can add directly matching user messages from verified
partial excerpts. It reserves each new group at full size.

### Restoring order across excerpt groups

Several passes can select different messages from one conversation.
The gateway checks the exact text of the final run of dated user groups.
Within that run it can combine groups at their first occurrence when
their source scope, positive conversation revision, timestamp and UTC
offset agree. Each position must be unique. The lines appear in original
message order under one clock that lists the selected positions. An
undated group or a linked block separates runs. No source record moves.

If this layout saves space, the gateway checks the remaining direct
matches once. Only a verified partial segment in a newly compacted group
can contribute a message with the same timestamp and offset. The message
must match a query term that the other visible quotes from that segment
do not cover. The position in the shared clock and the full attributed
line must fit in the bytes and words saved by grouping. The gateway checks
both limits before updating the text and source links together. This step
makes no storage or model request.

### Linked originals

Both evidence passes retain the caller's resolved generation and source
access. Only an explicitly source-enabled projection can hydrate original
turns. Current-turn readers skip additional reads for historical queries,
time ranges, time tiers and actor, topic or category filters, since they
cannot verify those conditions on adjacent messages. Existing authorized
records still follow the configured evidence budget. An empty generation
cannot authorize a generation-bound record.

After primary packing, a gateway request with source access and spare space
can look up originals linked to the selected derived memories. This adds at
most one batched read of current, public segments for the same user, workspace
and index generation. Pure segment requests, historical reads and Key Memory
alone never initiate this read. Skip the read if the remaining budget
cannot hold the heading, session stamp and one minimal attributed line.
The authorized candidate pool may also rule out a read if verified message
spans cover every unseen linked part and even the shortest individual quote
would exceed the remaining space. An incomplete window or a possible fit
keeps the entire batch. Candidate text alone can never authorize a quote.
Skip the supplement if the result would exceed the 128-record candidate
bound. A storage error fails the request.

The gateway verifies the segment content hash, byte ranges, roles, speaker
positions, conversation revision and complete message-part references.
It skips ambiguous windows, gaps and conflicting overlaps. References on
derived records restrict the eligible messages. Each original must also
pass the segment read's access checks. The shared selector uses direct
query terms that distinguish messages within this projection. It never
sends another query to a model.

An optional excerpt begins with the first message in the matched speaker's
uninterrupted statement and continues to the end of the verified window.
Adjacent anonymous messages of the same role stay together. The gateway
and observed reader check each link and add the unseen messages in order,
even across segments or changes of speaker. If the entire addition cannot
be verified or does not fit, skip it. This preserves later corrections in
that window. Updates in other windows may still be absent.

Previously rendered evidence and its source mappings stay intact. Added
excerpts retain the stored segment ID and the exact positions they show.
The supplement can consume up to one fifth of the primary prompt's estimated
tokens, subject to the original request limits and a 12 KiB excerpt limit.
Measure the additional tokens and storage time separately from retrieval.

### Overlap between whole segments

When a split repeats messages, the indexer records the same boundary in
`overlap_suffix` on the earlier segment and `overlap_prefix` on the later one.
The boundary contains the first and last repeated sequence numbers, the
next original sequence and the UTF-8 length of the repeated text, including
its role prefixes.

Both prompt formats render repeated messages once when the preceding segment is
also displayed and both boundaries match. The renderer verifies source scope,
revision, adjacent segment indices, content hashes, exact bytes, speaker numbers
and timestamps, starting the second header at its first new message. If either
segment is missing or any check fails, the selected text remains complete.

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
