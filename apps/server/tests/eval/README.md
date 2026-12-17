# MemStation Eval

This directory holds the retrieval and ranking benchmark foundation for MemStation v1.

Datasets
- `testdata/repo_native_golden.json`: small repo-distributed golden dataset used by local smoke runs.
  It now includes multimodal text-proxy fixtures for image OCR/caption, PDF parsing, audio transcription, and tool-output-derived evidence metadata.
  It also includes generic agent-memory retrieval cases for `event`, `task`, `procedure`, `artifact`, `entity`, and `agent_action`.
  Generation-scoped cases must retrieve their positives without exposing the other generation.
  A document with no generation uses the initial generation of the user's personal workspace.
  Unversioned Key Memory remains visible across generations. An explicit query generation
  is used verbatim. Check the dataset digest before comparing smoke results.
- `testdata/locomo_fixture.json`: tiny LOCOMO-shaped adapter fixture used only for parser smoke.
- `testdata/longmemeval_fixture.json`: tiny LongMemEval-shaped adapter fixture used only for parser smoke.
- [Graph evidence cases](testdata/graph_evidence.json) check that a stronger private edge cannot displace a visible edge under a one-edge limit in either store. For a fixed visible path, increasing the direct signal must never lower relevance. Verify the winning contribution, the hop limit and the no-relations control independently.
- [Lexical isolation cases](testdata/lexical_scope.json) require the same public top hit, term count and score before and after adding private matches. Check literal queries, partial words and unit alternatives in memory and on PostgreSQL. Granting the partition makes the additional hits searchable. Invalidating the sources must restore the original results even while the old postings exist.
- [Aggregate evidence cases](testdata/aggregate_evidence.json) exercise English and Chinese payment questions, including omitted categories, quoted prices and ambiguous follow-ups. Each case specifies required and excluded zero-based turn positions for optional excerpts. Verify both the quoted text and selected source nodes. Repeated positions in one conversation cannot establish independent support for an omitted category.
- [Event reconciliation cases](testdata/event_reconciliation.json) check the final gateway guidance for repeated events, quantities, contributions, group comparisons and reporting windows. The query date is March 1, 2024 at 00:10 UTC+13. Coexisting dates must not force an arbitrary cutoff. Counts of possessions use the general instructions. An ongoing activity in a verified opening can supply context without establishing a new transaction.
- [Activity evidence cases](testdata/activity_evidence.json) exercise repeated activities, competing paid items, broad categories, mixed statements and quoted or conditional alternatives. A bare category cannot confirm a specific item. The smoke tests check both the visible excerpts and the associated source nodes. Keep a whole exchange if its segment identity, revision, speaker or reply boundaries are uncertain.
- `testdata/daily_chat/daily_chat_dev_v1.json`: repo-native multilingual daily-chat suite (development split). See [Daily-chat multilingual suite](#daily-chat-multilingual-suite).
- Raw LOCOMO data is not committed to this repository.
- Raw LongMemEval data is not committed to this repository.
- Raw MemoryArena data is not committed to this repository. The [external memory guide](EXTERNAL-MEMORY.md) describes paired LongMemEval-S and sequential MemoryArena math/physics evaluations, fixed input selection, model budgets, error denominators and protocol limits.

**Calculation smoke tests**

Run these checks from the repository root without a provider or external dataset.

```sh
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --lib memory::
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test injection_user_turns
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test scoring_rerank_memory_tests graph_evidence
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-store --test measurement_lookup --test graph_scope
```

The [storage checks](../../../../docs/guides/ci.md#storage-contracts) also run
the PostgreSQL cases. Use the same authorized inputs and search limits for
each comparison.

- **Splits and windows.** Run the Worker segmenter with a 2,000-byte target and
  one message of overlap. A complete message may exceed the target. Compare the
  ranked pool, selected views and final prompt separately. Count an original
  position once, only when its view and prompt both contain the complete message.
  Test overlap, independent positions inside a revision, insufficient support,
  conflicting scopes and growth from 2,048 to 4,096 and 16,000 estimated tokens.
- **Quantities.** Check actual events, corrections, countable units, group totals,
  inventory, rates, elapsed time and differences. Include openings followed by a
  first-person statement, counted possessions in a request and equal-length
  controls without the requested unit. Keep explicit measurements, selected counts
  and earlier windows when a stronger statement competes for space. An indirect
  question or a quoted title must not erase an independent report.
- **Prices.** Separate actual competing payments from conditional and reported
  prices. Cover an omitted category, two requested subjects, an unspecified payer,
  repeated positions from one source and a payment unrelated to attendance. Test
  both prompt formats with standalone exchanges, substantive replies, reused node
  IDs, conflicting revisions, deposits, adjustments, dated questions and uncertain
  boundaries. Removing a distraction must not introduce another incidental
  quotation. For retrospective totals without a named payer, preserve reported
  prices and distinguish unrelated items only with independent support. Check
  time, location and shared-use modifiers, mixed charges and short acknowledgments
  followed by corrections. For Chinese item names, check shared characters,
  two- and three-character category names and overlapping modifiers in both
  excerpts and complete exchanges. Protect names on either side of a conjunction
  even when a location precedes one of the names in a payment.
  If a charge omits its category, test a shared boundary character with and
  without an independently supported payment on the other side.
  Ensure neither the competing charge itself nor another unrelated payment
  can be the only evidence for the category.
  With eight full records and one additional matching
  receipt, cover both an exact-fit budget and a larger window. An unrelated
  ninth receipt alone must not displace an otherwise complete reply.
  For performance-only changes, verify both directions of a change in visible
  corroboration. Check exact prompt bytes and source views, including duplicates
  and overlapping positions, at each budget. Time the initial and repeated
  injections separately with alternating control and candidate order.
- **Cross-session evidence.** In [event boundaries](testdata/event_boundaries.json),
  each pair keeps the question and first session fixed. Replace only the second
  user statement. Check that both original statements reach the gateway with
  the right source and time under the same budget, even with long replies.
  Keep conflicts visible. A record of a cancellation, a possible refund or
  an inconsistent date can change the answer. These checks measure what
  reaches the reader. They do not grade the answer.
- **Event decisions.** Pair each history above with its [offline checks](testdata/event_decisions.json)
  in file order. Keep the checks out of every model input. For each pair, verify
  the change of actor, status, identity, window, correction, conflicting date,
  refund or unit. Check both the event decision and the computed amount, including
  the conditional result when the dates disagree. Repeat with reversed display
  order. A matching amount alone cannot establish that the right events were used.
  Check [additional histories](testdata/event_eligibility.json) and their
  [separate key](testdata/event_eligibility_checks.json) for a distinct handoff,
  a pending credit, a partially overlapping month, an included subtotal and a
  unit conversion. The question time for both suites is 2026-03-16T08:00:00+08:00.
  Keep the two suites separate when comparing iterations.
- **Reader.** When only guidance changes, freeze the full selected records, source
  mapping and input budget. Compare bytes outside the guidance slot and
  fingerprint both final prompts. Report coverage, answer quality, execution
  errors and provider usage separately.

**DeepSeek 1214 reader profile**

For paired reader and judge evaluations through an Ollama endpoint, configure
the roles explicitly before freezing the plan. Keep endpoint settings and
credentials in the private environment.

```sh
export ANSWERER_MODEL='deepseek-v4.1-flash:1214-cloud'
export JUDGE_MODEL="$ANSWERER_MODEL"
export LONGMEMEVAL_QA_JUDGE_MODEL="$JUDGE_MODEL"
export ANSWERER_TEMPERATURE=0 JUDGE_TEMPERATURE=0
export ANSWERER_REASONING_EFFORT=low JUDGE_REASONING_EFFORT=low
export ANSWERER_MAX_OUTPUT_TOKENS=4096 JUDGE_MAX_OUTPUT_TOKENS=4096
```

Verify the installed digest, remote identity `deepseek-v4.1-flash:1214`,
sampling, output caps and retry policy for the chosen runner. The standalone
LongMemEval QA script has its own endpoint and judge settings. Record any
protocol differences. This is remote inference with a same-model judge.
Separate it from independent grading and from model-free retrieval replays.
Deployment model selection remains configurable.

LOCOMO policy
- MemStation uses a `LOCOMO-first` benchmark method, but the raw upstream dataset stays external.
- As of 2026-03-15, the upstream LOCOMO dataset is distributed under `CC BY-NC 4.0`.
- Only the adapter, schema expectations, runner, and download instructions belong in the repo.

LongMemEval policy
- MemStation uses LongMemEval as a first-class external benchmark for long-term memory.
- Prefer the cleaned release announced by the authors in September 2025.
- MemStation supports both evidence retrieval/ranking benchmarking and the official-style QA auto-eval prompt flow.
- For retrieval parity with the official repo, abstention questions are skipped because they do not have positive evidence locations.
- QA auto-eval keeps abstention questions and judges `question_id + hypothesis` files against the raw LongMemEval reference data.
- For [paired LongMemEval checks](EXTERNAL-MEMORY.md#check-paired-longmemeval-results), freeze all marked messages and the complete reader input digests for both controls and the candidate. Use `longmemeval-preflight` to estimate the scope of a reader edit before spending tokens. After the full run, inspect persistent misses by evidence coverage and count flips on identical inputs separately. Keep annotations out of reader requests.
- Embedding-model leaderboards such as MTEB, BEIR, and MIRACL are optional provider bake-off inputs only. They are not MemStation long-memory release gates.

Commands
- Repo-native smoke: `./scripts/eval/run-memory-smoke.sh`
  This always runs in explicit `deterministic` embedding mode for offline regression smoke.
- External LOCOMO run: `./scripts/eval/run-memory-locomo.sh`
  By default this expects `provider` embedding mode and requires `EMBEDDING_MODEL`, `EMBEDDING_BASE_URL`, and `EMBEDDING_API_KEY`.
  Override the dataset source with `LOCOMO_DATASET_PATH` or `LOCOMO_DATASET_URL`.
- External LongMemEval run: `./scripts/eval/run-memory-longmemeval.sh`
  By default this expects `provider` embedding mode and uses `longmemeval_s_cleaned.json` at `session` granularity.
  Override the dataset source with `LONGMEMEVAL_DATASET_PATH` or `LONGMEMEVAL_DATASET_URL`, and granularity with `LONGMEMEVAL_GRANULARITY=session|turn|round`. A round groups a user turn with the following replies before the next user turn.
- LongMemEval QA auto-eval: `./scripts/eval/run-memory-longmemeval-qa.sh path/to/hypotheses.jsonl`
  This expects `LONGMEMEVAL_QA_JUDGE_MODEL`, `LONGMEMEVAL_QA_JUDGE_BASE_URL`, and `LONGMEMEVAL_QA_JUDGE_API_KEY`.
- LongMemEval-S + MemoryArena formal tracks: prepare an immutable plan with `cargo run --release -p memstation-cli --bin memstation -- eval prepare-external`, then run `bash scripts/eval/run-memory-external.sh /absolute/fresh/output` with the private provider environment described in [EXTERNAL-MEMORY.md](EXTERNAL-MEMORY.md). This invokes real retrieval and reading with paired no-memory controls; it does not re-run summary/fact ingestion workers or cover the shopping/search/travel environments.
- Nightly bundle: `./scripts/eval/run-memory-nightly.sh`
- Worker recovery smoke: `./scripts/ops/run-worker-recovery-smoke.sh`
- Worker recovery nightly: `./scripts/ops/run-worker-recovery-nightly.sh`
- Real source replay: `./scripts/eval/run-source-replay.sh`
  Requires a dedicated loopback MemStation service with serve/worker/scheduler running,
  `MEMSTATION_EVAL_BASE_URL`, `MEMSTATION_ADMIN_TOKEN`, and `CHAT_MODEL`. Creates new
  synthetic `eval-` principals, finalizes real gateway conversations, waits for summary
  and analysis, then compares default injection, derived text only, and no memory.
  Reports use all expected questions as the denominator, including pipeline failures.
  Derived-only context excludes source segments, evidence quotes, and source metadata.
- Persistent HTTP load: `./scripts/eval/run-store-load.sh`
  Also requires `MEMSTATION_EVAL_DATABASE_URL` and embedding provider variables. The
  migrated database must be on loopback and named `memstation_eval_*` or
  `memstation_quality_*`; the HTTP service must use that same database. Defaults to
  10,000 repeated synthetic rows and 12 offered RPS with concurrency caps 1/4/8.
  Use `MEMSTATION_EVAL_RPS=0 MEMSTATION_EVAL_REQUESTS=32` for closed-loop concurrency;
  the report records actual peak in-flight requests. Warmup is excluded. Timings cover
  HTTP request execution, excluding the client's wait for a concurrency slot.
  Set `MEMSTATION_PERF_P95_MS=250` to explicitly enforce the latency target after
  writing the report. This is a capacity fixture, not 10,000 independent accuracy cases.

Both new runners retain synthetic source data in the evaluation database, revoke their
temporary client keys on completion, and write private reports under `.artifacts/`.
They do not reset databases or Redis. Keep credentials in environment variables and
keep external benchmark data and raw reports outside Git. Relative output paths are
resolved from `apps/server`; prefer an absolute output directory.

## Source-bound event reading

`memstation eval event-read` prepares a single model call or checks its
response offline. It never contacts a provider or writes memory. See the
[input, response and audit contract](EVENT-READER.md). Keep each source
map and raw response in a private evaluation directory. The model receives
only the prepared messages, with the same selected evidence and user text
as the plain reader.

Run the source and arithmetic checks from the repository root.

```sh
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test event_decisions
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-cli event_read
```

## Daily-chat multilingual suite

- Target scene: ordinary personal chat with the assistant and multi-person group chat, where memory must answer by time, person, event and fact. All people and events are fictional and the data is distributable with the repository.
- Schema `memstation-daily-chat-v1`. Each sample has a language (`zh`, `en`, `ja`, `ko` or `mixed` with explicit `source_languages`), a scene (`assistant_1on1` or `group_chat`), chronological RFC3339 sessions and turns with `user`/`assistant` roles. Each question records `asked_at`, `asked_by` (the owner in 1:1 chats), its own language, one primary axis (`time`, `person`, `event`, `fact`, `abstention`), one or more skills, a reference answer and evidence turn IDs.
- Skills cover absolute/relative dates, ordering and intervals; attribution, relationships and aliases (including two people sharing a name); participants, locations, outcomes, plan versus completion and cancellations; updates, negation, counts and aggregation; assistant suggestions that the user rejected; cross-lingual questions and code-switching; unanswerable and near-miss questions.
- The loader rejects the whole file when any item is malformed: questions asked before the final session, evidence citing assistant turns, answerable questions without evidence or abstentions with evidence, a `cross_lingual` label that disagrees with the languages, unknown axes or skills, out-of-order sessions, or a non-owner speaking as the user in a 1:1 chat.
- Run it through the production pipeline with `MEMSTATION_EVAL_DATASET_FORMAT=daily_chat LOCOMO_DATASET_PATH=$PWD/apps/server/tests/eval/testdata/daily_chat/daily_chat_dev_v1.json bash scripts/eval/run-locomo-pipeline.sh /absolute/fresh/output` plus the usual model, embedding and database settings. Ingestion, retrieval arms, judging, checkpoints and controls are unchanged. Assistant turns are ingested as assistant messages.
- The reader additionally receives `question_time` (rendered like source dates, with weekday and UTC offset) and `asker`. Language, axis, skill, evidence and reference answers never reach a model. Search still receives only the question text: no question-time anchor is passed to retrieval, so relative-time questions depend on the reader. Reports add `by_language`, `by_axis` and `by_skill`; a multi-label answer counts once in each skill group. Axes map to report categories 1–5 in the order above and per-category sampling stratifies by axis.
- The development split has 8 samples (zh, en, ja and ko 1:1 chats; a zh family group, an en house-share group crossing the BST/GMT change, and zh/en and ja/en friend groups) and 218 questions: by question language zh 78, en 74, ja 38, ko 28; by axis time 49, person 48, event 48, fact 48, abstention 25. It is visible to developers and is a tuning/diagnostic set. It must not be reported as held-out. Replacement decisions for this scene use a separate sealed held-out split with the same schema in a private ignored directory (at least 200 questions stratified by axis and language), frozen before any results and never inspected while tuning. Validate sealed splits through the pure-Rust eval suite (`cargo test -p memstation-cli eval`) before running any candidate.
- `testdata/daily_chat/daily_chat_dev_v2.json` lengthens every history to 42–44 sessions (29–44KB) with model-written distractor sessions; it keeps the v1 questions except six recorded reference revisions. Even so, distractors avoid question topics, so the current framework stays near ceiling on it (about 96–99% in 2026-11 runs); it cannot distinguish candidates under the paired significance gate. A harder version needs dense same-topic events, repeated updates and counts generated from a ground-truth event log.
- v1 limitation: each sample history is only about 3.5–5.4KB, smaller than the packed retrieval context, so every retrieval arm sees nearly the whole history. Version 1 checks ingestion, provenance, dates, question time and reading, but it cannot discriminate retrieval or ranking candidates. Histories must be extended well beyond the context budget, with distractor events about the same people, places and dates, before using this scene for recall comparisons.
- Judge prompt and reader policies are shared with LOCOMO. Abstention references state what is unrecorded, and near-miss references also name the real fact, so a correct refusal or correction matches.

Embedding modes
- `deterministic`: local deterministic vectors, only for smoke/regression and offline manual runs. This is not a real embedding-quality benchmark.
- `provider`: OpenAI-compatible `/embeddings` evaluation using the configured model/endpoint/key. Use this for accuracy-sensitive local, manual, or dedicated benchmark runs.
  Provider failures fail these in-process quality/performance runs even if the online
  engine can fall back to lexical retrieval. Latency smoke preserves all query flags
  used by the accuracy runner and exports individual samples and result IDs.

Evaluation contract
- Accuracy claims must use provider embeddings and an explicit temporal/user split. Deterministic embeddings are only a code-path smoke test.
- Retrieval is reported with Recall/Precision/Hit at k, MRR, graded nDCG, stale-fact exposure, negative leakage, wrong-user leakage, and relation-ablation deltas. Duplicate IDs earn no extra relevance but still occupy their original ranks. nDCG uses linear relevance gain and an ideal ranking of all positive judgments up to k, even when fewer results are returned.
- LOCOMO indexes raw dialogue only: annotated `event_summary`, upstream `observation`, and `session_summary` are excluded. All turns in one sample share one benchmark principal; speakers and session dates remain available as context. This is evidence-turn retrieval, not the official end-task QA score.
- The raw LOCOMO track directly indexes turns; it does not execute production LLM
  memory extraction. `full` names the ranking formula, not end-to-end ingestion.
  Coverage reports source/excluded/eligible/scored questions and unresolved evidence;
  partially unresolved queries are scored against only their resolvable references.
  `evalrun -locomo-include-captions` enables a separately named, opt-in track with
  explicitly marked machine captions. Raw text remains the default.
- LongMemEval uses the cleaned V1 session/turn evidence track for retrieval diagnostics and official-style QA prompts (including abstention) for end-task accuracy. Gold `has_answer` and question-type annotations stay outside indexed memory. QA rejects duplicate reference/hypothesis IDs before calling the judge; reports include coverage and missing IDs so partial submissions cannot look like full evaluations.
- Graph retrieval uses bounded, bidirectional semantic neighbourhood expansion. The first hop has no additional distance penalty; edge weights and relation factors still apply. Deeper hops decay, zero-weight edges do not propagate, and contradiction/replacement/supersession edges do not promote stale history. The full vs `full_no_relations` comparison is diagnostic and should be read together with leakage and stale-fact rates.

CI policy
- GitHub CI does not run retrieval/ranking benchmark jobs and does not use Recall, nDCG, or benchmark latency as redlines.
- Benchmark scripts still write artifacts for local, manual, or dedicated eval environments.
- Hard benchmark enforcement is explicit opt-in via `MEMSTATION_ENFORCE_BENCHMARKS=true`; benchmark latency thresholds also require `MEMSTATION_PERF_P95_MS`.
- Full repo-native and performance benchmark tests are opt-in and skipped during ordinary `cargo test --workspace`; opt into diagnostic execution with `MEMSTATION_RUN_BENCHMARKS=true` or via `memstation eval run`. Parser, metric, isolation, and runner contract tests remain blocking correctness tests.

Validation scope
- Source replay, rebuild equivalence and activation/injection safety should be
  evaluated separately; see `reliability_benchmark_plan.md` for the methodology.
- Store per-run narratives, aggregate JSON and verification captures in ignored
  local agent archives. Keep raw model replies, private configuration and datasets
  in ignored runtime storage. Public documentation describes methods, not run logs.

Artifacts
- `aggregate.json`: aggregate metrics by variant
- includes `embedding.mode`, `embedding.model`, and provider endpoint host metadata
- `results.json`: per-query ranked results with score breakdowns
- `failures.json`: failure samples for misses, leakage, or stale hits
- `report.md`: human-readable summary
- `perf.json`: retrieval latency smoke report when enabled

Manual LOCOMO retrieval run (run from `apps/server`):

```sh
cargo run --release -p memstation-cli --bin memstation -- eval run \
  --suite locomo \
  --dataset /absolute/private/locomo.json \
  --embedding-mode provider \
  --out /absolute/private/locomo-diagnosis
```

Supply `EMBEDDING_MODEL`, `EMBEDDING_BASE_URL`, and `EMBEDDING_API_KEY` through
the environment. `-sample-id` optionally selects a predefined development pilot.
The runner compares raw queries, one fixed query instruction, and instruction plus
marked captions using real provider vectors and the production MemoryEngine.
It exports 40 candidates per query but computes headline case metrics on the
first 10; `candidate_recall_at_40` is a separate diagnostic. `diagnosis.json` also
contains category aggregates and coverage. Cached vectors are keyed by endpoint,
model, declared revision and exact input, and must never be used for latency claims.
Keep output/cache directories private and ignored by Git. These are diagnosis
results on observed data, not blind holdout or answer-quality measurements.


Complete benchmark stack: `bash scripts/eval/stack.sh up` starts PostgreSQL, Redis, the
memory extractor and the reranker, and checks the model endpoint. `up --service` also
starts a migrated serve/worker/scheduler for source replay and load runs. `status`,
`down` and `newdb <name>` manage it; `down` stops only what the script started. Settings
come from the environment, then the ignored `.env.memstation-eval`.
`run-locomo-pipeline.sh` brings the stack up itself and creates a fresh database from
`MEMSTATION_EVAL_PREFIX`; set `MEMSTATION_EVAL_STACK=external` to manage services yourself.

Manual LOCOMO production ingestion + QA:

```sh
# Create and migrate a NEW loopback PostgreSQL database first.
# Its name must start with memstation_eval_ or memstation_quality_.
export MEMSTATION_EVAL_DATABASE_URL='postgres://.../memstation_eval_locomo_RUN'
export LOCOMO_DATASET_PATH=/absolute/private/locomo.json
export MEMSTATION_EVAL_PREFIX=eval-locomo-RUN
export MEMSTATION_EVAL_CODE_REVISION=EXACT_SOURCE_REVISION_OR_FINGERPRINT
export EMBEDDING_REVISION=PINNED_EMBEDDING_DIGEST
# Supply MODEL, BASE_URL and API_KEY for EMBEDDING, EXTRACTION, ANSWERER, JUDGE.
# Configure MEMSTATION_MEMORY_PROCESSING_* exactly as server/worker deployment.
# Pin encoder MODEL/REVISION, supply ENDPOINT/TOKEN; entity recall is mandatory.
# Explicit role_TEMPERATURE, role_REASONING_EFFORT, role_TIMEOUT (e.g. 10m),
# and role_MAX_OUTPUT_TOKENS are frozen in the manifest.
# A pilot still imports the complete source history of the selected sample.
export MEMSTATION_EVAL_SAMPLE_ID=conv-26
export MEMSTATION_EVAL_QUESTIONS_PER_CATEGORY=3
bash scripts/eval/run-locomo-pipeline.sh /absolute/private/locomo-pipeline-RUN
```

Unset the two pilot variables to evaluate all samples and all category 1–4 QA,
including questions without evidence labels. Category 5 is excluded explicitly.
The three tracks share the same answerer, judge, prompts, top-20 cap and 16,000-byte
context cap by default. This is a UTF-8 byte cap, not an equal token count; actual
answer/judge token usage is recorded. The reader starts at 16,384 output tokens by default
(`MEMSTATION_EVAL_ANSWER_OUTPUT_TOKENS` / `-answer-output-tokens`). Explicit
truncation permits one bounded retry up to the role-specific configured ceiling
(default 65,536). The structured judge starts at 4,096 tokens under its own
ceiling. Both attempts contribute to recorded usage. Worker extraction
uses the production initial budget and the configured extraction ceiling. Its
actual provider calls, including retries, and local entity calls are recorded in
the isolated database AI usage ledger. Unreported tokens remain unreported.

- `raw`: original source segments indexed by the production source Worker in
  PostgreSQL; retrieval restricts memory types to segments.
- `derived`: production Summary/Analysis/Embedding Worker output in PostgreSQL,
  without source segments/conversation expansion in candidate retrieval.
  Optional evidence-packet source hydration is independent of this candidate
  filter and must be declared with its neighbor radius.
- `combined`: the same persistent engine with source segments and conversation
  expansion enabled. Whole records are packed in rank order; oversized records
  are skipped rather than silently truncating negation or attribution.

Select tracks with `MEMSTATION_EVAL_MODES` (CLI `-modes`). Three additional tracks
are explicitly diagnostic and never enter the memory ingestion/search path:

- `question_only`: the same reader receives the question and an empty context.
- `full_history`: all original dated, speaker-attributed turns, in chronological
  order. The independent `-oracle-context-bytes` safety limit defaults to 512,000;
  exceeding it fails the question instead of silently truncating the baseline.
- `gold_evidence`: source turns selected by benchmark evidence IDs, optionally
  expanded within their session by `-oracle-neighbor-turns` (default zero).
  Missing or unresolved evidence fails this diagnostic but remains in its QA
  denominator. It is not a production retrieval score or an absolute ceiling.

Control readers receive request-local source labels. Dataset source references
remain only in the offline diagnostic mapping; they are never rendered as reader
input, including in the full-history and gold-evidence tracks.

All three retrieval tracks share one freshly ingested corpus and the production
entity index. Raw describes the evidence returned to the reader, not an ingestion
cost baseline without generative processing. Controls-only runs need no database,
encoder, or extraction model. For example:

```sh
export MEMSTATION_EVAL_MODES=question_only,full_history,gold_evidence
export MEMSTATION_EVAL_ORACLE_NEIGHBOR_TURNS=1
bash scripts/eval/run-locomo-pipeline.sh /absolute/private/locomo-controls-RUN
```

To use the configured production reranker in all retrieval tracks,
provide `RERANK_MODEL`, `RERANK_BASE_URL`, `RERANK_REVISION` and, if required by the
provider, `RERANK_API_KEY`. The model uses the production provider prefix, for
example `rerank_compatible:<model-id>`. CLI flags expose the candidate multiplier,
minimum/maximum and timeout. An empty model disables reranking;
there is no implicit dependency on the live server's environment or database.
The manifest records these settings and an endpoint hash without credentials.
Each retrieval answer and mode summary records applied/skipped/disabled/degraded
status. A fallback is visible and must not be reported as successful reranking.

`-rerank-candidate-selection balanced` (default) reserves one third of the model
pool for dense candidates and one third for lexical candidates, counting overlap
toward both reservations, then fills by preliminary score. `preliminary` disables
these reservations for an ablation. Successful reranking restricts final results
to the fully scored pool; failure preserves the complete first-stage fallback.
If requested `top_n` exceeds the inference cap, reranking is explicitly skipped
instead of silently shrinking the page or exceeding the configured model budget.
The candidate prefetch uses at least the inference budget, preserves the wider
four-times final-result prefetch, and caps each direct channel at 200. Disabling
the model retains the same candidate-budget configuration. The shell wrapper
exposes `MEMSTATION_EVAL_CANDIDATE_SELECTION`, `MEMSTATION_EVAL_CANDIDATE_MULTIPLIER`,
`MEMSTATION_EVAL_MIN_CANDIDATES` and `MEMSTATION_EVAL_MAX_CANDIDATES`.
Replay persists both human speakers as user-origin material, preserving speaker
and original session date in each turn. It calls real finalization/outbox relay
and Worker handlers through a persistent synchronous local task queue. It does
not measure HTTP gateway overhead, Redis delivery, concurrent workers or the
production SLO. Personal-only scope remains intact. Query entity diagnostics and status counts
retain timeout, unavailable, empty and completed outcomes; degradation is never
removed from the denominator. Stage checkpoints pin the processing policy and
source-index generation and distinguish completed semantics from deliberate
lightweight/hybrid deferral. Resume validates these against persisted records.

A database-wide advisory lease and an output-directory lease reject concurrent runners. Resume requires the
same source/model/budget manifest, database and checkpoint directory; use a fresh
database, directory and prefix for changed experiments. Each queued task has at
most three attempts per invocation and remains checkpointed on failure. Failed
or unexecuted questions stay in the expected denominator and the process exits
nonzero. No model response is replaced by a rule-generated memory.

Protocol v4 freezes processing/encoder settings and uses Worker segments for the
raw arm. Earlier raw-turn reports are historical references, not matched controls.
It freezes every answer attempt, including failures. Intent is persisted
before model work, so a crashed attempt remains interrupted rather than being
silently retried. Resume executes only missing attempts; a fresh run is required
to repeat failed questions. Prompt hashes, context hashes, question identity and
manifest identity protect checkpoint reuse. The provider's existing bounded
transport/output-truncation recovery remains part of one declared attempt.
Remote model IDs returned by answerer/judge are recorded; they do not attest to
immutable remote weights. Older checkpoint directories cannot be mixed into the current protocol.

`pipeline.json` contains stage completion, all expected answers, per-mode accuracy
and coverage, token usage, retrieval score breakdown and errors. Stage files and
`answers/` retain original/derived material and exact contexts for private audit.
`citation_recall` measures whether packed records cite gold source turns; it is
not proof that a derived fact preserves the answer. Summaries do not claim every
turn in their source session as evidence. Raw corpus, contexts, references,
checkpoints and model responses must remain private and ignored by Git.

Reports also include per-conversation/per-category denominators and paired
comparisons against full-history/gold controls when those tracks are run together.
The conditional retention metric counts how many reference-correct questions the
retrieval track also answers correctly; independently correct retrieval answers
are reported separately. Pair counts exclude failed judgments, while the main
accuracy denominator continues to include all expected questions.

The answerer never sees reference answers. Retrieval tracks never use evidence
labels; only the explicit gold diagnostic uses them to select source context. Only the judge sees
the reference answer. Using the same model for answering and judging must be
reported as a self-judged diagnostic, not an independent or vendor-comparable
leaderboard score. Keep measured limits and run records in ignored local archives.

The synthetic contract `TestLOCOMOPipelinePostgresReplayResumeAndLease` accepts
`MEMSTATION_PIPELINE_TEST_DATABASE_URL` pointing to a dedicated empty migrated
loopback database. It verifies actual PostgreSQL/Worker replay, no gold leakage,
exact resume, exclusive lease and manifest rejection with a local fake provider.
It is a correctness test, not a model-quality benchmark.


To audit a revised judge without changing ingestion, retrieval or any answer:

```sh
cd apps/server
cargo run --release -p memstation-cli --bin memstation -- eval locomo-pipeline \
  --rescore-report /absolute/private/original/pipeline.json \
  --out /absolute/private/rescored-v2.json \
  --code-revision EXACT_RESCORE_SOURCE_REVISION
```

Supply `JUDGE_MODEL`, `JUDGE_BASE_URL`, and `JUDGE_API_KEY`. The parent must have
complete ingestion and all expected answers; the output must be a new file.
Every answer is rejudged, the original report stays unchanged, and the new
manifest records its SHA-256 and separate judge revision. Failures remain in the
denominator. The v2 judge measures agreement with the required reference facts;
short references are not treated as exhaustive proof against every extra detail.
This does not independently verify factual grounding, and ambiguous inference
questions still require sensitivity analysis or a separate human/independent audit.

The explicit rescore-only flag `-rescore-judge-policy alternatives_v3` distinguishes
alternative acceptable answers to singular/hypothetical questions from factual
enumerations requiring multiple items. The default remains `reference_v2`.
Rescore complete comparison groups into new files; retain both protocols and do
not selectively rejudge failures. This policy changes scoring, not retrieval or
answers, and is not an official LOCOMO evaluator.

For a source-pinned external judge-prompt diagnostic, the manual test
`TestLOCOMOFrozenJudgeProtocolProbe` accepts `MEMSTATION_EVAL_JUDGE_PROBE_PLAN`
(private JSON with `reports`, `system`, `user_template`, `source_url`,
`source_sha256`) and `MEMSTATION_EVAL_JUDGE_PROBE_OUT` (a new private file), using
the existing `JUDGE_*` model configuration. Templates use `{question}`,
`{golden_answer}` and `{generated_answer}` once each. It freezes parent/answer/
context hashes and records all failures and provider outputs. The companion
`TestLOCOMOJudgeProbeReparse` reads `MEMSTATION_EVAL_JUDGE_PROBE_REPARSE` and writes
a new output without model calls. Keep raw outputs, aggregate JSON and per-run analysis in ignored local archives.
This is protocol sensitivity, not execution of the other memory engine.

### Selected-cohort replay with current retrieval

Quality iteration starts with offline diagnosis of existing failures, a frozen
failure-focused development subset, and a small previously-correct control set.
Declare call and token limits before running a candidate. Expand the cohort only
after a useful result; do not default to a full rerun. Historical judgments and
categories can select the offline diagnostic cohort but must never enter reader
inputs or product retrieval decisions. Subset recovery is not whole-benchmark
accuracy. Keep all selected failures in the denominator.

`TestLiveLOCOMOEvidenceReplay` is a manual diagnostic for rerunning a declared
cohort against the current engine without repeating extraction. Derived/combined
tracks require an isolated snapshot of the evaluation database; raw-only replay
does not connect to a database. Verify the restored
table contents against the source, then set that database's
`default_transaction_read_only=on`; the test checks this setting and rejects
mixed-user or incomplete source corpora. The regular evaluation URL restrictions
still apply. Do not point it at the application database.

Supply `MEMSTATION_EVAL_EVIDENCE_REPLAY_PLAN`,
`MEMSTATION_EVAL_EVIDENCE_REPLAY_OUT`, `MEMSTATION_EVAL_CODE_REVISION`,
`MEMSTATION_EVAL_DATABASE_URL` and the usual embedding, reranker, answerer and
judge environment variables, then run:

```bash
cd apps/server
cargo test -p memstation-cli eval -- --nocapture
```

The private JSON plan contains `sample_id`, `dataset_path`, `dataset_sha256`,
`parent_sha256`, optional `recent_sha256`, `database_snapshot_sha256` for database tracks, the parent
`manifest`, and `rows`. Each row contains a `baseline` PipelineAnswer and a
`group` of `previous_failure`, `success_control` or `evaluation`. Select and freeze the rows
before observing new outcomes; question IDs, text, references and categories are
validated against the dataset. Use the same model revisions and context budgets
as the parent, include success controls, and retain execution errors in the
denominator. Repeats require a new output directory.

This runs fresh queries, current ranking/evidence assembly and new reader/judge
calls. Stored memory extraction, document embeddings and graph relations remain
fixed. The raw track rebuilds its turn index. Results measure recovery on the
selected subset, not overall LOCOMO accuracy or a fresh ingestion benchmark.
The plan manifest explicitly records `refine_evidence` and
`source_neighbor_turns`. Use identical model revisions and final context budgets
for both arms, and freeze transfer-cohort IDs before reading their outcomes.
Keep plans, snapshots, answers and reports in ignored private directories.

For evidence presentation changes, `TestPrepareLOCOMOPacketReplay` and
`TestLiveLOCOMOPacketReplay` reuse the exact already-selected records without a
database, source reader, embedding or reranker. First reconstruct the baseline
context byte-for-byte. Prepare the candidate with the production packet builder;
every record and source mapping must survive, and context bytes cannot increase.
Both preparation and the live phase compare complete canonical records, including
scope, type, attribution, revision and source coordinates, and the entire opaque
source map before inference. A record with an unchanged ID and body but altered
provenance is rejected. The live phase also rejects empty or enlarged context.
These checks protect record identity; inspect the rendered text separately to
verify that it contains every record and preserves its meaning. Measure adjacency
in the final rendered context: a renderer that regroups by type can undo an
earlier array permutation. Removing type headings and moving sources together
must be declared as a combined presentation change.
The live test alternates which arm runs first for each case, uses the same reader
and judge prompts, and limits every role to one generation attempt by requiring
its initial output budget to equal its configured maximum.

The paired runner also accepts hash-frozen packets with preparation kind
`frozen_source_support`. Such preparation must verify source authorization and
revision, reproduce the original packet exactly, and preserve every admitted
record while adding bounded source support. Freeze and retain that validation
alongside the packets before calling a model. A packet hash alone does not
establish these properties. This runner accepts declared ceilings up to 32,000
bytes without increasing them implicitly. An explicitly larger context budget
tests supplementation with additional context, not same-budget retrieval
improvement. Correctness and individual protection take priority over token
savings; a passing development screen still requires the complete replacement
acceptance procedure before changing the baseline. Default CI makes no model
calls.

The private plan has `reader_policy` (`interpretation`), `context_bytes`,
`reader_output_tokens`, `judge_output_tokens` (4096), `max_generation_calls`
(four per case), `token_stop_limit`, and `cases`. Each case contains `cohort`,
`group` (`failure` or `control`), the frozen `baseline` PipelineAnswer, and the
complete admitted `documents` in original admission order. The test rejects
duplicate cases, inconsistent hashes, empty evidence and invalid budgets.

Set `MEMSTATION_EVAL_PACKET_REPLAY_PLAN` and a fresh
`MEMSTATION_EVAL_PACKET_REPLAY_OUT` for preparation. For the live phase, also set
`MEMSTATION_EVAL_PACKET_REPLAY_PREPARED` to the produced `packets.json`, its digest
in `MEMSTATION_EVAL_PACKET_REPLAY_PREPARED_SHA256`,
`MEMSTATION_EVAL_CODE_REVISION`, and the usual answerer/judge configuration.
Use a second fresh output directory for the live run. Before each model call the
runner checks the call limit and reserves output capacity plus a conservative
byte-based input allowance against the remaining token budget. Missing or
inconsistent usage stops the run; all unexecuted rows remain in the denominator.
This is a paired diagnostic on selected development cases, not a production
promotion gate or a replacement for later bounded end-to-end validation.

Reader policies with a final answer line (`reasoning`, `inference_reasoning`,
`inclusive_reasoning`) are graded only on the text after the last
`FINAL ANSWER:`. `inclusive_reasoning` keeps the inference policy and adds two
rules: when several recorded events, items or dates could each be what the
question means and the question does not settle which, the final answer keeps
each of them briefly; before counting, mentions of the same plan, event or
object on different dates are merged. It is a reader change on identical
evidence and is never reported as a recall gain.

All pipeline, evidence-replay and packet-replay runs record `format_retry` in
their manifest. Under `format_retry_v1`, a reader reply without a usable final
line or a judge reply without a valid verdict gets exactly one identical-input
retry, decided from the reply alone before any grade exists; a valid reply or a
transport error is never retried, both attempts' usage is counted, and a second
unusable reply stays a failure in the denominator. Rows record
`answer_attempts` and `judge_attempts`. Reports from before the policy read as
`format_retry: none`, so the candidate gate treats the change as a protocol
difference rather than comparing such runs as equals.

For recall-stage diagnosis, `TestLiveLOCOMORecallSnapshot` records production
candidate collection and the exact rerank admission without running a reranker,
reader or judge. It deliberately returns a reranker error to expose the complete
first-stage score components; this capture is not a quality or fallback result.
Use a read-only isolated database and a small frozen array of the same case rows
with `MEMSTATION_EVAL_RECALL_SNAPSHOT_CASES` and a fresh
`MEMSTATION_EVAL_RECALL_SNAPSHOT_OUT`. Query embeddings and entity extraction run
once per case and must be included in the experiment budget.

Mandatory entity recall must finish with `complete` or `no_entities`. Failed
captures remain on disk with their original diagnostics and make the capture
test fail; they are not healthy empty-entity snapshots. Replay rejects missing
diagnostics or recorded extraction failures before model inference, writes a
failed row and continues the frozen cohort. Fresh pipeline QA similarly records
incomplete entity recall without calling reader/judge. The offline candidate gate
checks this requirement in both baseline and candidate reports, including older
artifacts whose answer field alone appears successful. Do not repair old reports
or omit affected protected cases; a new measurement needs a newly frozen run.

Debug retrieval also records `seed_admission`: the bounded pre-graph union,
retained nodes, entity-channel overlap and entity-only nodes before/after the
seed limit. `entity_recall.matched_nodes` measures index matches; it does not
mean those nodes survived seed admission, reached reranking, or were packed as
answer evidence. Compare these stages before spending generation calls on an
apparent recall increase. These diagnostics do not change selection or scores.

`TestPrepareLOCOMORecallReplay` then reuses those exact query-provider outputs,
while running production SQL, graph retrieval, admission and evidence assembly.
Set `MEMSTATION_EVAL_RECALL_REPLAY_CASES`,
`MEMSTATION_EVAL_RECALL_REPLAY_SNAPSHOTS` and a fresh
`MEMSTATION_EVAL_RECALL_REPLAY_OUT`. Explicitly freeze
`MEMSTATION_EVAL_RECALL_REPLAY_CONTEXT_BYTES` (1–16,000) and
`MEMSTATION_EVAL_RECALL_REPLAY_MAX_CANDIDATES` (20–50). Setting
`MEMSTATION_EVAL_RECALL_REPLAY_CAPTURE_ONLY=true` observes admission without
inference; otherwise the configured reranker runs once per case and the test
prepares a packet within the declared byte budget with one neighboring turn. It records the input
snapshot digest. Frozen-provider timings must not be presented as live latency.

When managing a local reranker, verify its non-generating health endpoint and
loaded model before starting the frozen inference cohort. A started process is
not necessarily ready. Each replay saves intent before inference; retrieval,
reranking or evidence-preparation errors are persisted as failed rows, and the
remaining frozen cases continue without retrying the failed case. The test still
fails overall. Preserve the original denominator and do not pass an incomplete
cohort into paired QA as a complete comparison.

For a zero-model budget/admission ablation, set both
`MEMSTATION_EVAL_RECALL_REPLAY_RERANK_INPUTS` and
`MEMSTATION_EVAL_RECALL_REPLAY_RERANK_RESULTS` to completed per-case capture and
retrieval directories. This replaces the reranker with frozen per-document
scores and fixes the engine clock to the original snapshot's `captured_at`.
Every submitted document must match the cached owner, query, model, node ID and
text exactly; subsets are allowed, but missing/changed documents, partial scores
and degraded original results stop the replay. No provider retry or score
fallback is allowed. Input/result digests are recorded. This measures the
production engine under fixed scores, not a new live reranker or QA result;
provider batch effects are outside this ablation.

`TestAuditLOCOMORecallCoverage` reads completed artifacts after retrieval and
packing. Set `MEMSTATION_EVAL_COVERAGE_AUDIT_PLAN` to a private JSON file containing
`dataset`, `dataset_sha256`, `cases`, `stages` (arm name to cohort name to retrieval
directory), and a fresh `output` file. It reports annotated source references in
the reranked and packed records plus verbatim annotated turns in the context.
Each stage also lists record/node identities, types and content hashes, so a
comparison can detect a lost or changed summary even when it has no per-turn
evidence label. These identities are posthoc diagnostics, never retrieval input.
Provenance coverage is not semantic entailment or answer correctness: a summary
can preserve an answer without per-turn references, and a derived record may
cite a turn without retaining all its details. Labels stay in this posthoc
observer and never change retrieval, packing or reader inputs.
Execution-error artifacts remain explicit rows in the audit; they have no
invented packed evidence. A successful non-capture artifact must contain applied
reranking and a prepared packet.

For admission-only captures, additionally supply `snapshots` (cohort name to
original capture directory) in the audit plan. The observer verifies the capture
digest and exact node/text/owner correspondence, then reports the `admitted`
stage without inventing a packed context or rerank score. Deliberate capture
errors and successfully applied reranker results remain distinct.

The [memory quality research method](../../../../docs/architecture/memory-quality-research.md)
defines how to absorb external framework ideas, separate cost from judge usage,
and progress from failure-selected development to a protocol-aligned near-SOTA
comparison. Public scores are research references until the conditions match.

Freeze and hash both arms' resulting packets before the paired reader/judge
phase. Set prepared-packet `preparation.kind` to
`frozen_query_provider_retrieval` and include the retrieval provenance digest;
presentation-only preparation writes `same_selected_records`. Retrieval packets
can contain different records, so report candidate coverage separately from
reader accuracy. Check actual reported token usage as well as rerank count and
bytes; a byte ceiling alone does not prove equal generation cost. Retain all
attempts, including candidates rejected before generation, in private artifacts.
If the candidate also lowers candidate/context budgets, freeze those settings
before inference and report the combined policy change. Do not label that QA
comparison as a retrieval-only ablation or silently change deployment defaults.

### Reader-only frozen evidence comparison

Use the bounded packet replay to isolate reader changes from retrieval. Set
prepared-packet `preparation.kind` to `frozen_reader_comparison` and add
`reader_comparison` containing `baseline_instruction`, `baseline_sha256`,
`candidate_instruction` and `candidate_sha256`. Freeze the prior instruction
from its code snapshot; the candidate instruction must exactly match the current
reader code. Both instruction hashes are checked before any model request.

Each candidate packet must exactly match the baseline context text, canonical
records and source-ID mapping. Any evidence change rejects the reader-only run.
The manifest records both prompt hashes, and arms alternate first position for
each fixed case. Both receive fresh single-call answers and the same frozen
judge. Reader payloads contain only `question` and `memories`; sample IDs,
categories, expected answers, source annotations and earlier grades remain
outside the reader request. A changed reader protocol is not eligible for the
retrieval replacement gate and must not overwrite historical benchmark results.

`TestLiveLOCOMOEmptyReaderReplay` consumes the same frozen reader comparison in a
separate fresh output directory. It clears the memory text and document count
for both arms, invokes each reader once per question, and never calls the judge.
Budget this diagnostic separately at two reader calls per case; the shared input
plan retains its paired-run call ceiling and can specify a smaller token cap.
Its manifest explicitly identifies empty memory, and rows remain unjudged.
Inspect unsupported personal assertions separately; do not turn empty-memory
abstention into a memory-accuracy score. Neither replay starts a database,
ingestion worker, retrieval provider or reranker.

### Independent judge calibration

`TestLiveJudgeCalibration` uses the existing judge prompt on an independent
synthetic fixture, without rejudging benchmark answers. Set
`MEMSTATION_EVAL_JUDGE_CALIBRATION_CASES` to the fixture path,
`MEMSTATION_EVAL_JUDGE_CALIBRATION_SHA256` to its frozen digest, and
`MEMSTATION_EVAL_JUDGE_CALIBRATION_OUT` to a fresh directory. Configure `JUDGE_*`
with a fixed 4,096 output-token ceiling. The test permits at most 12 calls and
25,000 reported tokens, reserving conservative input/output capacity before each
attempt. It saves intent before inference, retains every row on failure, and
does not retry. IDs, groups and expected correctness labels remain offline.

The repository fixture contains six equivalent answers and six negative
controls for dates, contradictory status and missing list items. Compare its
expected labels with the saved judgments; a successfully executed test does not
mean that every judgment agrees. Synthetic calibration is not evidence that a
particular historical benchmark judgment was wrong. Keep existing scores
unchanged and report calibration cost separately from runtime reader cost.

The independent synthetic fixture
`testdata/judge_completeness_calibration.json` adds paired wording controls for
activity plus purpose, provisional versus completed events, and two distinct
benefits. It contains six complete and six incorrect/incomplete answers, including
longer answers whose extra details do not restore a missing requirement. It uses
no external benchmark text. Select it with the same frozen-file calibration
command; it requires its own declared model-call budget. Fixture validation alone
does not establish live judge agreement.

When two benchmark answers omit the same requirement but receive opposite grades,
record the discrepancy alongside the unchanged original scores. Do not erase the
scored regression, change the judge mid-run or infer a retrieval loss from the
grade alone. Verify the actual source text and both rendered answers first.

### Bounded evidence refinement

`MEMSTATION_EVAL_READER_POLICY=coverage` selects an alternative reader prompt;
`MEMSTATION_EVAL_REFINE_EVIDENCE=true` independently enables the shared engine's
LLM evidence search. Defaults remain `baseline` and `false`. Configure
`PLANNER_MODEL`, `PLANNER_BASE_URL`, `PLANNER_API_KEY` to use a separate planner;
otherwise it uses the answerer configuration. Diagnostic controls cannot be
combined with refinement. Use separate output directories for each arm.

Each round the model sees the question, the records kept so far and the candidates
not yet shown, under temporary opaque labels. It returns `core`, the labels that could
carry needed information, and `next_queries`, at most three follow-ups. It keeps
searching by default and stops only for a single self-contained fact. The loop runs at
most three rounds and ends when a follow-up round keeps nothing new. Each follow-up
keeps the original authorization, workspace, private partition, generation, memory
types and temporal filters. Malformed decisions or foreign labels fail, and generated
text never becomes a memory.

Kept records lead the result, then each follow-up's best remaining record so no aspect
loses its place, then the remaining candidates in retrieval order. The evidence path
protects kept records when packing, so a discovery competes on what it supports rather
than for whatever space the first page left. The model's intermediate input is capped
at twice the final context bytes, at most 32KB per round; the final context keeps its
declared byte limit. A model that keeps more than fits has the excess reported, not
silently carried over the budget.

The model-facing evidence formatter assigns temporary memory
and conversation labels before packing, so byte/token budgets cover delivered
content rather than long persistence IDs. Canonical source IDs remain in the
out-of-band packet mapping and retrieval trace.

Bounded source windows admit directly cited turns before adjacent turns, then
restore chronology within each selected window. Packet admission likewise keeps
direct citations ahead of neighbors across candidates, including a turn first
encountered as a neighbor and later cited directly. Source permissions, revisions,
query counts and byte limits are unchanged. `packed_anchor_turns` diagnoses
admitted direct support; it does not prove semantic completeness or a QA gain.

The scored first-query pool is supplied through a typed `EvidenceSeed`; its original
page must match that pool before any model call. Evidence-format contexts admit
already-scored candidates by byte budget, independently of public result pagination.

`refinement.rounds` records each round's queries, shown count, kept records and next
queries. `refinement.core` lists kept record IDs and `refinement.context_core` reports
any whole-record omissions. `refinement.baseline` and `refinement.context_baseline`
report the original records separately. Model usage is summed; follow-up rerank and
evidence-ready time are reported separately from initial search time. Keep all errors
in the denominator. This is an explicitly invoked service operation, not a change to
the default gateway path. Compare the entire declared cohort and success controls
before a promotion.

Judge replies are read by `decodePipelineJudgment` on every path. The free-text reason
can contain unescaped quotes, so when strict decoding fails the verdict is read from an
intact leading `correct` field, for either verdict and without another model call. A
reply with no intact verdict or no reason remains a failure in the denominator.

Oracle/full-history and question-only modes remain separately labelled diagnostics.
The former measures an empirical complete-input baseline, not a proven theoretical
upper bound; neither contributes to retrieval quality scores. Captions/images are a
separate input track, and references, gold evidence and categories never enter
planning, retrieval, selection or reader prompts.

### Frozen-context reading diagnostics

`TestLiveLOCOMOReaderReplay` compares reading policies using exact context bytes
from completed pipeline reports. It performs no retrieval, ingestion or database
access. Set `MEMSTATION_EVAL_READER_REPLAY_PLAN` and
`MEMSTATION_EVAL_READER_REPLAY_OUT` to absolute paths, with a fresh output
directory and `MEMSTATION_EVAL_CODE_REVISION` identifying the frozen source or
binary. Input report paths in the plan must also be absolute when invoking the Rust eval harness (`cargo test -p memstation-cli` / `memstation eval`).

The plan contains `inputs` (objects with `path` and `sha256`), `policy`
(`coverage_inference`, `grounded` or `interpretation`), and `max_output_tokens`
(4096). The grounded
policy invokes the shared `memoryllm.ReadEvidence` operation: it produces an
aspect/item ledger with verbatim source quotations before the final answer.
Quotation presence is validated against the supplied evidence; this does not
prove semantic entailment or answer completeness. Invalid quotations, output
budget exhaustion and other failures remain in the denominator. The operation
does not persist generated items or change the default gateway reader.

The `interpretation` reader is a separately labelled protocol ablation. Personal
facts must still come from authorized memory; general language understanding,
calculation and background knowledge may interpret facts that are actually
present. This is not permission to supply missing personal events, identities,
preferences or locations. Run the entire cohort and separate empty-memory
controls; any change is a reader-policy result, not a retrieval improvement.

Ordinary QA readers return final answer text, with no JSON response-format request
or answer-object decoder. A nonempty natural-language answer must reach the
unchanged judge; only genuinely structured tasks request JSON. Empty responses,
transport errors and exhausted output budgets still fail. Previous JSON-wrapper
experiments remain separate, immutable reports: rerun complete cohorts after a
contract change instead of repairing or regrading old answers. The `grounded`
ledger experiment has its own structured schema because its output actually
contains typed evidence items.

The manual reader and evidence replay tests accept `ANSWERER_TEMPERATURE`,
`JUDGE_TEMPERATURE`, and (for evidence replay) `PLANNER_TEMPERATURE`. An explicit
zero is sent to the provider and recorded in the manifest; an unset value uses
the provider default. Pin sampling parameters before comparing policies and keep
earlier protocols separate. Temperature zero cannot guarantee a deterministic
remote model. Report ledger output costs, all-case accuracy, execution errors and
correct-to-wrong changes alongside gains.

Configured thinking levels are model-specific. Verify the selected runtime's
supported names before using them; a requested unsupported level may resolve to
the provider default. Comparing different effective efforts is a reader
configuration comparison, not an equal-compute model-only ablation. Raw answer
and judge responses, including the last partial response on output-budget
failure, are retained only in private evaluation artifacts for schema and
failure diagnosis. Keep all such errors in the reported denominator.

### Semantic episode extraction

`MEMSTATION_EVAL_SEMANTIC_EPISODES=true` (or the eval runner's
`-semantic-episodes=true`) enables experimental episodes in the production
Worker ingestion track. Apply the semantic-episode migration first. The flag
and extraction policy hash enter the manifest, so use a fresh output directory
and a dedicated loopback `memstation_eval_` / `memstation_quality_` database.
Raw retrieval does not exercise extraction; include derived / combined modes.

Set `EXTRACTION_REASONING_EFFORT` explicitly when investigating a thinking
model's output exhaustion; leave it empty to preserve provider defaults.
`ANSWERER_REASONING_EFFORT` and `JUDGE_REASONING_EFFORT` are separate controls
and enter the manifest, so never silently change them between quality arms.
The extraction setting also applies to the production replay's scorer.
Check supported values through the model provider rather than assuming that
`none` is reliable or that every model accepts the same effort names.

The manual `TestLiveSemanticEpisodeExtractionAndRecall` uses five
repository-owned synthetic sources with real configured models and embeddings:

```bash
MEMSTATION_EVAL_EPISODE_OUT=/absolute/path/to/fresh-output \
MEMSTATION_EVAL_CODE_REVISION=source-or-binary-sha256 \
cargo test -p memstation-cli eval -- --nocapture
```

Configure the existing `EXTRACTION_*`, `ANSWERER_*`, `JUDGE_*` and `EMBEDDING_*`
environment variables. The default diagnostic indexes only episodes. To compare
all derived types using the exact saved extraction responses, set
`MEMSTATION_EVAL_EPISODE_REPLAY_SOURCE=/parent/report.json` and
`MEMSTATION_EVAL_EPISODE_ALL_DERIVED=true`, with a fresh output directory.
Replay validates source and prompt hashes; extraction costs remain historical.
Both arms regenerate reader/judge outputs. Outputs, failures and raw model replies
stay private. This test is skipped by default and reports functional behavior,
not LOCOMO quality or a CI quality gate. Configuration and source semantics are
described in [LLM memory generation](../../../../docs/architecture/llm-memory.md).

For a source-only diagnosis of one external session, run
`TestLiveSemanticEpisodeLongSession` with `MEMSTATION_EVAL_EPISODE_SESSION_OUT`
(fresh directory), `MEMSTATION_EVAL_LOCOMO_PATH`, `MEMSTATION_EVAL_SAMPLE`,
`MEMSTATION_EVAL_SESSION`, `MEMSTATION_EVAL_CODE_REVISION`, and `EXTRACTION_*`.
Optionally set `MEMSTATION_EVAL_EPISODE_CONTEXT_REPORT` to a frozen pipeline
report: only Facts preceding the selected session are supplied as context;
answers and gold references never enter extraction. The diagnostic regenerates
summary and extraction, saves source/policy fingerprints, calls, usage and
failures, and produces no QA score. It does not resume or repair that parent run.
To freeze the summary for an effort comparison, set
`MEMSTATION_EVAL_EPISODE_FROZEN_SUMMARY` to a successful session probe report;
only its `summary.generate` output is reused, with a parent hash and historical
cost flag. The new report's elapsed time then covers analysis only.
Enabled episodes use at most twelve source pieces / 6,000 source-text bytes per
analysis batch; summary and default extraction retain their original batching.
Production analysis persists validated batch checkpoints before advancing.
Failed later batches do not publish a partial result or cause earlier validated
batches to be regenerated on retry. Record task attempts, failures and phase timing
with each run; final success does not mean that no retries occurred.

`TestLiveLOCOMOSourceClockReplay` is a manual frozen-candidate ablation. Set
`MEMSTATION_EVAL_CLOCK_REPLAY_PARENT` to a completed evidence-format pipeline
report, `MEMSTATION_EVAL_CLOCK_REPLAY_OUT` to a fresh directory,
`MEMSTATION_EVAL_DATABASE_URL` to its dedicated evaluation database, and the
existing reader/judge credentials and code fingerprint. Explicit session dates
are read only at matching source revisions; reference answers do not select
documents or supply the dates. The control context must equal the parent text.
All arms rerun answers and strict alternatives_v3 judgments, keep failures in
the denominator, and retain invalid model replies as strings.

Set `MEMSTATION_EVAL_CLOCK_REPLAY_INFERENCE_ABLATION=true` for two fresh reader
arms with identical source-clock contexts: `coverage` and experimental
`coverage_inference`. The latter requests complete supported sets and qualified
inferences when asked. It is also available through `-reader-policy` on dedicated
pipeline runs. It does not modify the default gateway, stored facts or judge.
Report extraction/retrieval costs as historical and count unique questions
separately from the repeated raw/derived/combined contexts.

### Scoring evaluation

The pipeline uses the current production scoring contract described in
[reranking](../../../../docs/architecture/reranking.md). It does not expose switches to restore
retired scoring. Record signal source, candidate coverage, packing, answer quality
and failures separately. Developmental comparisons against retired implementations
are retained only in ignored local archives; their historical results do not
validate a changed current pipeline. Keep datasets and generated reports outside
tracked files.

### Local reranker diagnostic

See [reranking setup and diagnostic methods](../../../../docs/architecture/reranking.md). `TestLiveRerankFrozenCandidates` is explicitly opt-in and isolates provider ordering on saved raw-dialogue candidates. It does not replace MemoryEngine ranking ablations or end-to-end LOCOMO evaluation.

For a fixed failure-enriched, real-worker development cohort spanning LOCOMO, LongMemEval and MemoryArena, see [Mixed memory regression](REGRESSION.md). This is a manual diagnostic; it does not become a default CI gate.

### Candidate acceptance before replacement

Use `scripts/eval/check-locomo-candidate.sh` as the required offline acceptance
step before adopting a memory-quality candidate. This command never invokes a
provider or opens a database. It is separate from ordinary CI/nightly. The small
synthetic tests of the checker and evidence-preservation contracts run in normal
`cargo test --workspace`; they do not execute a benchmark.

Before generating candidate answers, freeze a private JSON plan:

```json
{
  "version": 2,
  "purpose": "screen",
  "candidate_code_revision": "exact-tested-source-fingerprint",
  "baselines": [{"path": "/private/baseline/pipeline.json", "sha256": "sha256-of-file"}],
  "repeat_baselines": [{"path": "/private/repeat/pipeline.json", "sha256": "sha256-of-file"}],
  "cases": [{"sample_id": "sample", "question_id": "question", "mode": "combined"}],
  "max_answer_input_token_ratio": 1.05,
  "max_qa_total_tokens": 500000
}
```

`repeat_baselines` are reruns of the baseline's exact code and protocol. They
measure the noise floor; a plan without them is rejected, and every frozen case
must appear in them. Draw `cases` as a stratified random sample fixed before
results exist. Failure-enriched cohorts are for locating mechanisms, not for
judging a candidate.

`screen` passes when the net gain exceeds the repeat's net drift and losses stay
within noise. `replacement` additionally requires at least 200 cases, at least 15
in each category, and an exact two-sided McNemar p below 0.05. In both, baseline-
correct losses must not significantly exceed the repeat's loss rate, and no category may show a
significant net loss. Individual flips remain in `verdict.json` as diagnostics.

`cost_reduction` is for candidates that spend less. It needs no gain, but the reader
must use fewer input tokens and the net loss must stay within the repeat's net drift
and not be significant, on the same case counts as `replacement`.

The budgets above illustrate the schema; set and record the actual ceilings
before evaluation. Keep baseline files immutable, hash them, and record the plan
SHA256 separately before running the candidate. Changing the cohort or a budget
needs a new plan and attempt, never a revision of the measured attempt. Cases
identify offline rows only; this plan is never passed into product retrieval or
model prompts.

Write a private JSON array of candidate report paths, then run from the repo:

```bash
MEMSTATION_ENFORCE_BENCHMARKS=true bash scripts/eval/check-locomo-candidate.sh \
  -plan /private/candidate-plan.json \
  -plan-sha256 "$FROZEN_PLAN_SHA256" \
  -candidate-reports /private/candidate-reports.json \
  -out /private/new-acceptance-attempt
```

The output directory must not exist. Paths inside JSON are absolute. The checker
returns nonzero on a failed statistical check, missing/duplicate/unjudged/error
row, incomplete ingestion, changed question/reference/model/protocol, invalid
context/manifest identity, or exceeded token ceiling. All frozen rows remain in
`verdict.json`. It compares
the current v4 pipeline and current frozen-corpus retrieval replay reports,
including pinned reader/judge/embedding/processing/rerank settings and modality.
A retrieval replay must reference the exact baseline report and a read-only
corpus snapshot. Unsupported or incomplete protocols fail; old artifacts are
not rewritten to manufacture missing provenance. Refinement with additional
generation requires its own explicit acceptance contract and is rejected here.

Only a successful check writes `acceptance.json`, bound to the plan, exact
candidate file hashes, code revision and verdict hash. `purpose: regression`
proves only this protected cohort passed and always has
`replacement_eligible: false`. `purpose: replacement` additionally requires at
least one verified gain on the frozen development cohort and no regressions.
Do not replace the current baseline without a matching replacement receipt;
changed source, reports or settings require another check. The receipt is an
evaluation decision, not a deployment command or proof of unseen accuracy.
Missing execution results cannot be repaired by copying baseline answers.

Token checks cover reported reader/judge usage on the frozen cohort. They do
not retroactively stop provider spending or measure ingestion, hidden retries,
latency or currency cost; retain the runner's independent pre-call budget and
attempt ledger. No quality score alone can authorize higher runtime budgets.

### Protected regression evidence replay

`TestReplayLOCOMORegressionEvidence` is an opt-in, zero-inference check of a
frozen development cohort. Set `MEMSTATION_EVAL_REGRESSION_EVIDENCE_PLAN` to a
private JSON plan and `MEMSTATION_EVAL_DATABASE_URL` to the original dedicated
read-only corpus. The plan has `dataset`, `dataset_sha256`, `sample`, `baseline`,
`baseline_sha256`, `candidate`, `candidate_sha256`, `cases` (question IDs), and a
fresh `output` path. Limit each plan to one conversation and at most 128 cases.

Freeze every known regression plus a small previously-correct control cohort
before evaluating another candidate. The evidence diagnostic rejects missing or
unjudged rows, execution errors, changed question/reference/model identity and
any protected correct-to-incorrect transition. Aggregate gains cannot override
these failures. `MEMSTATION_ENFORCE_BENCHMARKS=true` explicitly makes these
manual observations blocking; they remain excluded from ordinary CI/nightly.
This diagnostic does not issue candidate acceptance receipts. Use the required
candidate acceptance step above for adoption decisions.

The helper also runs current production evidence preparation using the frozen
baseline reranked candidates and original source store. Its replay context and
source mapping must exactly match the baseline. It constructs no embedding,
entity, rerank, reader or judge client. Annotation-based coverage is observed
only after preparation; labels and historical scores never route retrieval.
An identical context proves input stability after fixed retrieval, not a new
correct answer, fresh retrieval equivalence or performance on unseen questions.
Keep failures in the frozen denominator and retain the original rejected trial.

`TestExportFrozenProcessingSourceWindows` accepts
`MEMSTATION_EVAL_PROCESSING_SOURCE_PLAN` with `owner`, up to two `conversations`,
and a fresh private `output` path. It reads stored originals and applies the
production lightweight window builder without ingestion, QA, or model calls.
This supports bounded encoder failure diagnosis without re-running generation
or overwriting an incomplete benchmark.

### Source index readiness

The live LOCOMO pipeline validates original segment vectors after processing and
before accepting a saved ingestion checkpoint. Every segment must have a ready
node and a vector with the current generation, model, embedding version, scope,
and exact content hash. A stored vector or completed task alone is insufficient.
Missing, stale or pending source embeddings stop answer generation and remain an
ingestion error in the planned denominator. Historical artifacts are never
silently repaired or rescored; frozen diagnostic replays must report their corpus
readiness separately from an ingestion-complete live result.
