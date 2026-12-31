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
  The full variant must achieve Recall@3 of at least 0.98 and nDCG@5 of at least 0.99. Inspect the per-query
  ranks and negative, stale and wrong-user results alongside the aggregate.
  Run the no-relations variant on the same inputs to isolate graph effects.
- `testdata/locomo_fixture.json`: tiny LOCOMO-shaped adapter fixture used only for parser smoke.
- `testdata/longmemeval_fixture.json`: tiny LongMemEval-shaped adapter fixture used only for parser smoke.
- [Graph evidence cases](testdata/graph_evidence.json) check that a stronger private edge cannot displace a visible edge under a one-edge limit in either store. For a fixed visible path, increasing the direct signal must never lower relevance. Verify the winning contribution, the hop limit and the no-relations control independently.
- [Summary support](testdata/summary_support.json) checks citation direction, uniqueness, explicit conversation expansion, stale or conflicting evidence, incidental overlap and the auxiliary text bound. Include links below the traversal cutoff. Check live revocation and a valid zero rerank score.
- [Long context](testdata/long_context.json) drives the service with a deterministic generator. Check JSON size after escaping, exact UTF-8 reconstruction, quote offsets, clock inheritance, ordered merges and failure propagation. The tests also guard against a large fact prefix multiplying calls. They measure request integrity and do not score summary quality.
- [Session anchors](testdata/session_anchors.json) checks that each cited phrase belongs to the specified original turn in a known, positive conversation revision. The spare-space pass must preserve the actual records. An uncited background summary alone cannot displace a statement or reply, even when another segment keeps the same session represented. Cropping or recombining positions already shown adds no independent evidence. Verify new excerpts against the original segment and check overlapping positions across the same conversation revision. Check the minimum number of distinct conversation revisions within each scope. A trade must not discard a cited fact, a replacement or a newly visible statement together with an ungrounded summary. New facts still fit when there is space. The 24 retrieval smoke cases and thresholds stay unchanged.
- [Excerpt grouping](testdata/excerpt_groups.json) checks that overlapping positions share a request-local conversation number only within the same source scope and revision. It verifies speaker labels, timestamps, exact byte and word limits, and the one-time cost of each group header. A long first turn must not block an affordable later excerpt.
- [Turn coverage](testdata/turn_coverage.json) tests whole and partial messages, gaps in long segments, revision boundaries and invalid positions during expansion and final ranking. The 24 retrieval smoke expectations stay unchanged.
- [Evidence budget cases](testdata/evidence_words.json) cover vertical tabs, Unicode separators and mixed UTF-8 text. Compare word counts with Rust's `split_whitespace` and check the rendered prompt just below, at and above each byte and token limit. Guidance and excerpts share the remaining budget. The 24 retrieval smoke expectations stay unchanged.
- [Lexical token cases](testdata/lexical_stream.json) pin token order and weights for compound words, inflections, CJK text and stopword fallback. Matching an excerpt must return each literal hit once in text order. An empty intersection with the query does not trigger a second pass with stopwords. Reuse the query matcher across messages and compare each result with the ordered intersection from the full tokenizer. Check internal capitals, outer separators, Unicode case mappings and short words after unrelated text.
- [Lexical isolation cases](testdata/lexical_scope.json) require the same public top hit, term count and score before and after adding private matches. Check literal queries, partial words and unit alternatives in memory and on PostgreSQL. Granting the partition makes the additional hits searchable. Invalidating the sources must restore the original results even while the old postings exist.
- [Complementary derived injection](testdata/complementary_derived_injection.json) and [novel derived deduplication](testdata/novel_derived_dedup.json) verify that provenance-grounded derived memories rescue uncovered overflow facts without duplicating already-visible verbatim turns or crowding out primary segments. Check both known and missing conversation revisions. Identical sequence numbers and text alone do not prove both records came from the same revision.
- [Rerank channel order](testdata/rerank_channels.json) fixes channel coverage, stable ties, duplicate and empty suppression, and the exact text sent to each stage. The service tests also check that sorting retains references to the original records. The 24 retrieval smoke cases and thresholds stay unchanged.
- [Context admission](testdata/context_admission.json) checks short statements under pressure, distinct replies to repeated requests, unique replies without query terms, exact source links and direct matches in an authorized window. Compare both prompt layouts at exact byte and token boundaries, including overlaps and mixed record types. For each omitted reply, verify the entire text in a retained assistant turn. Count query embeddings, entity extraction and prefix warmups once per injection, including when multiple retrieval views run. Test two simultaneous requests and a failed request separately.
- The [query usage smoke case](testdata/context_admission.json) checks one receipt across all views even on a miss, an independent read after a write, zero on blank, lexical-only and known-time reads, and explicit denial on an effective-time read. In order, the four embedding outcomes are a failed call, a zero count, an empty vector and a rejected vector. Neither a query-length estimate nor the number of hits supplies a receipt.
  Its workspace expansion case checks score inheritance across revisions in
  both stores. A different subject, private partition, applicability or key
  with the same normalized spelling must leave the visible head and its
  history unchanged. For performance comparisons keep the clock and seed
  set fixed. Compare ranked IDs, scores, source references and revision paths
  before comparing SQL counts and end-to-end retrieval latency.
  Packet construction must also reject an out-of-scope record or source
  reference before rendering, even when neighbor expansion is disabled.
- [Source access cases](testdata/source_access.json) verify Actor/Agent private partition visibility and live revocation.
- `testdata/daily_chat/daily_chat_dev_v1.json` and `testdata/daily_chat/daily_chat_dev_v2.json`: repo-native multilingual daily-chat suite (development splits; sealed held-out split remains in private ignored storage). See [Daily-chat multilingual suite](#daily-chat-multilingual-suite).
- Raw LOCOMO data is not committed to this repository.
- Raw LongMemEval data is not committed to this repository. See the [paired LongMemEval guide](EXTERNAL-MEMORY.md) for offline preflight and paired control checks.

**Core contract smoke tests**

Run these checks from the repository root without a provider or external dataset.

```sh
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --lib memory::
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test injection_user_turns --test linked_evidence
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test scoring_rerank_memory_tests graph_evidence
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test scoring_rerank_memory_tests summary::
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test long_context
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-store --test measurement_lookup --test graph_scope
```

The [storage checks](../../../../docs/guides/ci.md#storage-contracts) also run
the PostgreSQL cases. Use the same authorized inputs and search limits for
each comparison.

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

Pin the request tag and returned identity separately. Ollama can accept
`deepseek-v4.1-flash:1214-cloud` and report `deepseek-v4.1-flash:1214`.
Check the full tag, digest and remote model in `/api/tags` before a run.
Compare the returned model with the pinned remote identity. Do not assume
that stripping a suffix identifies the same model. The pipeline requires
a nonempty reported model and rejects changes across attempts for a
single answer or grade. It retains measured usage on identity failures.

For a gateway comparison, send the same effort explicitly on both arms.
The [gateway controls](../../../../docs/contracts/openai-reasoning.md)
and the evaluation role settings are independent. Verify the model's
accepted levels and default with Ollama's `/api/show`. A request for a
lower level has no effect if it fails to reach the upstream.
Record prompt totals, cache hits and generation tokens for each attempt,
including truncated replies. The Chat decoder counts a cache hit once
when both native and nested counts are present. Keep answer text separate
from private reasoning. Compare complete turns and exact wire inputs
before interpreting answer changes.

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
- Paired LongMemEval preflight & guard: `memstation eval longmemeval-preflight` and `memstation eval longmemeval-guard` (see [EXTERNAL-MEMORY.md](EXTERNAL-MEMORY.md#check-paired-longmemeval-results)).
- Nightly bundle: `./scripts/eval/run-memory-nightly.sh`
- Worker recovery smoke: `./scripts/ops/run-worker-recovery-smoke.sh`
- Worker recovery nightly: `./scripts/ops/run-worker-recovery-nightly.sh`
- Real source replay: `./scripts/eval/run-source-replay.sh`
  Requires a dedicated loopback MemStation service with serve/worker/scheduler running,
  `MEMSTATION_EVAL_BASE_URL`, `MEMSTATION_ADMIN_TOKEN`, `MEMSTATION_EVAL_USER_ID`
  and `CHAT_MODEL`. Creates new workspaces and Agents under the designated
  account, finalizes real gateway conversations, waits for summary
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

## Daily-chat multilingual suite

- Target scene: ordinary personal chat with the assistant and multi-person group chat, where memory must answer by time, person, event and fact. All people and events are fictional and the data is distributable with the repository.
- Schema `memstation-daily-chat-v1`. Each sample has a language (`zh`, `en`, `ja`, `ko` or `mixed` with explicit `source_languages`), a scene (`assistant_1on1` or `group_chat`), chronological RFC3339 sessions and turns with `user`/`assistant` roles. Each question records `asked_at`, `asked_by` (the owner in 1:1 chats), its own language, one primary axis (`time`, `person`, `event`, `fact`, `abstention`), optional skill labels, a reference answer and evidence turn IDs.
- Skills cover absolute/relative dates, ordering and intervals; attribution, relationships and aliases (including two people sharing a name); participants, locations, outcomes, plan versus completion and cancellations; updates, negation, counts and aggregation; assistant suggestions that the user rejected; cross-lingual questions and code-switching; unanswerable and near-miss questions.
- The loader parses and fingerprints one snapshot. Before sampling, logging in or invoking a model it checks chronological, nonempty sessions, distinct turn IDs, supported roles and nonblank speakers and text. Every question must follow the final session. The reader sees the UTC offset, weekday and any recorded seconds or fractional seconds.
- Every sample needs questions. Queries, answers and language fields must be nonblank. Mixed histories identify at least two distinct source languages. Personal chat questions require the recorded owner as the asker. Skill labels and evidence IDs must be distinct and nonblank within each question. Evidence must resolve to turns of that sample. Only abstentions may have an empty list. Both user and delivered assistant turns qualify. The checks never change the references, their order or the source selection. Confirm the intended split and sampling plan separately.
- Run it through the production pipeline with `MEMSTATION_EVAL_DATASET_FORMAT=daily_chat LOCOMO_DATASET_PATH=$PWD/apps/server/tests/eval/testdata/daily_chat/daily_chat_dev_v1.json bash scripts/eval/run-locomo-pipeline.sh /absolute/fresh/output` with the [isolated service and model settings](#service-setup). Ingestion, retrieval arms, judging, checkpoints and controls are unchanged. Assistant turns are ingested as assistant messages.
- The reader additionally receives `question_time` (rendered like source dates, with weekday and UTC offset) and `asker`. The standard answerer receives no language, axis, skill, evidence labels or reference answer. The judge receives the reference for scoring. Search receives the question text alone, so relative-time questions depend on the reader. Reports add `by_language`, `by_axis` and `by_skill`; a multi-label answer counts once in each skill group. Axes map to report categories 1–5 in the order above and per-category sampling stratifies by axis.
- The development split has 8 samples (zh, en, ja and ko 1:1 chats; a zh family group, an en house-share group crossing the BST/GMT change, and zh/en and ja/en friend groups) and 218 questions: by question language zh 78, en 74, ja 38, ko 28; by axis time 49, person 48, event 48, fact 48, abstention 25. It is visible to developers and is a tuning/diagnostic set. It must not be reported as held-out. Replacement decisions for this scene use a separate sealed held-out split with the same schema in a private ignored directory (at least 200 questions stratified by axis and language), frozen before any results and never inspected while tuning. `cargo test -p memstation-cli daily_chat_` checks both public development snapshots and malformed fixtures. The pipeline validates the actual supplied file when an authorized evaluation starts.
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
- Run retrieval and performance diagnostics from the repository root with `pnpm test:eval` and `pnpm test:perf`, or invoke `memstation eval run` directly. The parser, metric, isolation, and runner contract tests remain mandatory in `cargo test --workspace`. The runner tests include a deterministic check of the repository gold set with three performance iterations.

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
  --format locomo \
  --dataset /absolute/private/locomo.json \
  --embedding-mode provider \
  --out /absolute/private/locomo-diagnosis
```

Supply `EMBEDDING_MODEL`, `EMBEDDING_BASE_URL`, and `EMBEDDING_API_KEY` through
the environment. This command sends text to the configured embedding provider.
By default it compares `full`, `full_no_relations`, `semantic_only`, and
`semantic_importance` through `MemoryEngine`. Each LOCOMO case requests ten
results, taking precedence over the fallback `--top-n` value.

The default run skips category 5 and excludes image captions. To include
category 5, pass `--locomo-skip-category-five false`. To evaluate marked
machine-generated image captions, repeat the command with `--locomo-include-captions`
and a fresh output directory. Report caption and text-only results separately.

Inspect `coverage` in `summary.json` for the source, eligible, and scored question
counts. The retrieval scorer needs at least one resolvable evidence reference.
It counts questions with no evidence or only unresolved references separately
and flags partially resolved cases. Keep outputs private and ignored by Git.
These diagnostics measure retrieval on observed data. They cannot establish
answer quality or generalization to a sealed holdout.


## Observed-history replay

Use `bash scripts/eval/run-locomo-pipeline.sh` for original dated transcripts.
The [observed history](testdata/observed_history.json) and
[neighbor cases](testdata/observed_neighbors.json) check repeated text, separate
speakers, delivered replies, provenance and window boundaries. The
[entity cases](testdata/observed_entities.json) distinguish two workspaces,
different kinds of entity, and independently editable source windows.
The [process contract](../../../../docs/guides/ci.md#storage-contracts) uses
a local provider fixture and fresh PostgreSQL and Redis instances.

### Service setup

- In managed mode, the wrapper loads exported settings first, then missing
  settings from the ignored `.env.memstation-eval`. For retrieval modes it
  runs `bash scripts/eval/stack.sh up --service`. This starts PostgreSQL,
  Redis, the local extractor and reranker, checks the model endpoint, then
  migrates and seeds a dedicated database named from the evaluation prefix.
  Each prefix gets a separate Redis container by default. An explicit
  `MEMSTATION_EVAL_REDIS_CONTAINER` must be empty at first use or already
  bound to the same prefix. Preserve the previous queue when switching.
  The server, Worker, scheduler and runner use the same binary. Set
  `MEMSTATION_BIN` to an absolute executable to use a frozen build.
  The seeded account is `admin`. Its management token is used only for
  configuration, provision, readback and cleanup. Use unique local secrets
  for `MEMSTATION_ADMIN_TOKEN` and `MEMSTATION_MASTER_KEY`.
- With `MEMSTATION_EVAL_STACK=external`, start the dedicated service and both
  background roles separately. Set `MEMSTATION_EVAL_BASE_URL` to its loopback
  HTTP endpoint, plus `MEMSTATION_ADMIN_TOKEN` and `MEMSTATION_EVAL_USER_ID`
  for the existing evaluation account. Keep its PostgreSQL database, Redis,
  models and workspace grants isolated from deployments. The runner uses
  HTTP and does not connect to an independently specified database.
- Use a fresh prefix and private directory for each changed experiment. Keep
  the same service, prefix and directory for a resume. Use
  `bash scripts/eval/stack.sh status` to inspect the local stack and
  `bash scripts/eval/stack.sh down` before changing its service configuration.
  `up` without `--service` starts only dependencies. `newdb <name>` creates
  a separate empty migrated database for manual tests. The script tracks
  managed process IDs and start times. Keep credentials in the environment or
  private settings file. The script does not export a credentials snapshot.

Provide model, base URL and credential settings for `ANSWERER_*` and `JUDGE_*`.
Managed retrieval also needs `EXTRACTION_*`, `EMBEDDING_*`, the local
encoder settings and `RERANK_REVISION`. Pin the processing policy and report
the actual model revisions and sampling settings. A pilot still imports
the complete history of each selected sample.

```sh
export LOCOMO_DATASET_PATH=/absolute/private/locomo.json
export MEMSTATION_EVAL_PREFIX=eval-locomo-RUN
export MEMSTATION_EVAL_CODE_REVISION=EXACT_SOURCE_REVISION_OR_FINGERPRINT
export EMBEDDING_REVISION=PINNED_EMBEDDING_DIGEST
export MEMSTATION_EVAL_SAMPLE_ID=conv-26
export MEMSTATION_EVAL_QUESTIONS_PER_CATEGORY=3
bash scripts/eval/run-locomo-pipeline.sh /absolute/private/locomo-pipeline-RUN
```

Unset the two pilot variables for the full category 1–4 population. This
includes questions without evidence labels and excludes category 5. Run only
the predeclared cohort. The three retrieval modes share one corpus per sample,
the same reader and judge, a default page of 20 records (allowed 1–100) and a
16,000-byte UTF-8 budget. Record actual tokens separately.

- `raw` retrieves only the original Worker segments. The Worker still runs
  the configured processing policy, so this mode does not isolate ingestion cost.
- `derived` excludes original segments from candidate retrieval and disables
  conversation expansion. Explicit evidence hydration can still show verified
  original turns. Report it separately from the plain derived mode.
- `combined` enables segments and conversation expansion. The packer admits
  whole records in rank order and skips oversized records.

`MEMSTATION_EVAL_MODES` (`--modes`) accepts unique, comma-separated names.
Three further modes are diagnostics. They do not ingest or search memory on
their own. Controls-only runs need the dataset and model settings but no
MemStation service.

- `question_only` supplies an empty context.
- `full_history` includes every dated, speaker-attributed turn in order.
  Exceeding `--oracle-context-bytes` (default 512,000) fails that question.
- `gold_evidence` uses the annotated turns with an optional within-session
  radius (`--oracle-neighbor-turns`, default zero). An unresolved annotation
  is a failure. This diagnostic cannot establish a retrieval score.

```sh
export MEMSTATION_EVAL_MODES=question_only,full_history,gold_evidence
export MEMSTATION_EVAL_ORACLE_NEIGHBOR_TURNS=1
bash scripts/eval/run-locomo-pipeline.sh /absolute/private/locomo-controls-RUN
```

### Ingestion, access and resume

For each sample the runner creates an isolated workspace, Agent and bound
integration. It uses a scoped data-plane key and revokes it on completion.
An imported session has its own source thread and may span several windows.
Human turns keep their speaker. Only replies already present in the delivered
transcript are posted as confirmed bot messages. The runner creates no new
chat replies. It batches at most 100 events, 1 MiB of text and 2 MiB of encoded
request data, and rejects an oversized event. The final open window is sealed
explicitly. The service's Worker and scheduler process the actual outbox.

A write receipt proves acceptance. Before asking a question, the runner checks
every receipt, the continuous indexed sequence through the last submitted
event, and the pinned generation. It compares each closed window with its
immutable snapshot and each segment with its exact source range. Roles, speakers,
timestamps, text, revision and message positions must agree. Distinct messages
with identical wording stay distinct. A gap, timeout or failed verification
prevents that sample's retrieval. A successful final receipt alone is insufficient.
The stages record receipt and window IDs, policy, generation and source digests.
These checks exercise the HTTP and asynchronous indexing path. They do not
measure production throughput or prove semantic relevance.

Use `RERANK_MODEL` and `RERANK_REVISION` matching the deployed reranker.
The server owns the endpoint, credentials and ranking. The runner checks the
live model, balanced candidate policy, multiplier, minimum, maximum and enabled
provider timeout against its declaration. Set
`MEMSTATION_EVAL_CANDIDATE_MULTIPLIER`, `MEMSTATION_EVAL_MIN_CANDIDATES` and
`MEMSTATION_EVAL_MAX_CANDIDATES` to the server values. Record skipped, disabled
and degraded results separately. Follow the
[reranker guide](../../../../docs/architecture/reranking.md) for candidate
selection and fallback. Retain the entity diagnostic counts, including timeouts.

The output directory holds an exclusive lease during a run. Manifest version 4
with `bound_answers_v1` binds model settings, prompt hashes, source revision,
budgets and live processing configuration. The attempt journal reserves each
question and mode before model work. It binds saved responses, including failed
ones, to the manifest, verified history and question. Resume revalidates stored
sources and can start only unreserved attempts. Interruptions, missing files,
changed scores and mismatched source fingerprints cannot produce a replacement
answer. Use a new run to repeat an experiment. All failures remain in the
expected denominator. Incomplete runs exit unsuccessfully.

`MEMSTATION_EVAL_ANSWER_OUTPUT_TOKENS` (`--answer-output-tokens`, default
16,384) must be positive and within `ANSWERER_MAX_OUTPUT_TOKENS`. The judge
starts at the smaller of 4,096 and `JUDGE_MAX_OUTPUT_TOKENS`. Under
`format_retry_v2` a response must finish with `stop`. A truncated reply may be
retried once at a higher declared ceiling. A malformed completed reply may be
retried once at the same limit. Both conditions share one retry. Transport
errors and other finish reasons fail the attempt. Retain both calls' reported
usage. Report Worker extraction, embedding and reranking work separately from
the reader, planner and judge. Returned model IDs alone cannot verify immutable
remote weights or billing.

`pipeline.json` retains stages, all expected answers, retrieval diagnostics,
coverage and reported usage. `citation_recall` counts annotated positions in
raw segments or individual source turns actually shown. Provenance attached
to a derived record alone earns no credit. Gold annotations are joined after
context admission. Reader labels are request-local. Keep the output directory,
original texts, ID maps, contexts, replies and checkpoints private.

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

The explicit rescore-only flag `--rescore-judge-policy alternatives_v3` distinguishes
alternative acceptable answers to singular/hypothetical questions from factual
enumerations requiring multiple items. The default remains `reference_v2`.
Rescore complete comparison groups into new files; retain both protocols and do
not selectively rejudge failures. This policy changes scoring, not retrieval or
answers, and is not an official LOCOMO evaluator.

### Selected-cohort replay with current retrieval

Use failures to diagnose problems offline. For screening, freeze at least 200
random, category-stratified questions by default, with a same-code repeat
before inspecting candidate answers. Pin the source file, code fingerprints,
reader instructions, provider revisions, input modalities, scoring protocol,
call and token ceilings and all single-change and combination dependencies.
Use the same retrieval and ingestion verification for each arm. Never open the
sealed holdout while tuning. Preserve every error, gain, loss and unchanged
result, including repeat noise on identical inputs.

The pipeline's sample and category limits select pilots. They do not implement
a random frozen comparison. Prepare a private cohort with complete original
histories, then hash the input and declare every selected question before a
paired run. Neither group labels nor earlier judgments may guide retrieval,
evidence admission or a reader decision. Report candidate-pool recall, visible
evidence, ranking changes, reader accuracy, failure rates and token costs
separately. Include group, tail and previously stable results. The
[memory quality research guide](../../../../docs/architecture/memory-quality-research.md)
describes how to compare external implementations and identify protocol
differences.

### Reader-only frozen evidence comparison

For `frozen_reader_comparison`, retain the complete baseline and candidate
instructions with their SHA-256 digests (`memstation eval locomo-pipeline --frozen-reader-report`
with `--baseline-answer-prompt-sha256` and `--expected-answer-prompt-sha256`). Check both before
the first model request. Keep the question, wording and order of the selected records, rendered
context bytes, temporary labels and the exact out-of-band mapping identical.
A fresh end-to-end pipeline run can retrieve
different records and cannot by itself establish a reader-only effect.

For a layout comparison use `same_selected_records` (`--frozen-reader-report ... --same-selected-records`).
Match the full selected records, including scope, revisions, source positions and mappings, and check
both final inputs against the original budgets. Never blank a record, change
the question, enlarge the window or introduce an extra source to force a fit.
For retrieval changes, save the first-stage pool and resulting admitted set
separately. If candidate count, deployment configuration or cost also changes,
declare a combined experiment.

A question-only run can diagnose reliance on background knowledge. Score the
same questions, retain failures and label the added model cost. Full history
and oracle sources have different budgets and answer different diagnostic
questions. None of these controls qualifies for replacement.

### Independent judge calibration

Use [equivalent and contradictory answers](testdata/judge_calibration.json)
and [completeness pairs](testdata/judge_completeness_calibration.json)
to check dates, status, list coverage, activity, purpose and missing benefits.
Freeze each fixture hash, prompt and generation budget separately. Show the
judge only the question, reference and proposed answer. Keep IDs, groups and
expected verdicts in the offline scorer. A completed request says nothing about
agreement. Report disagreements and cost independently of production reading.
If two comparable omissions receive opposite verdicts, retain the original
strict outcomes and label the alternative judgment separately.

### Bounded evidence refinement

Reader policy and planning are independent. The defaults are
`MEMSTATION_EVAL_READER_POLICY=baseline` and
`MEMSTATION_EVAL_REFINE_EVIDENCE=false`. Enabling refinement requires retrieval
modes only. The planner uses the answerer settings unless a separate
`PLANNER_MODEL` with `PLANNER_BASE_URL` and `PLANNER_API_KEY` is supplied.

The planner gets one request containing the question and a preview of
verified first-page records, at most 32,000 bytes and no larger than the
declared context budget. Its output is capped at 8,192 tokens or the configured
planner ceiling, whichever is smaller. The sole JSON field `queries` contains
zero to two distinct, nonblank strings. Only a completed, well-formed plan
can proceed. A malformed reply is a charged failure if usage was reported.
No extra request repairs the plan.

Follow-ups reuse the same service, scoped credential, generation and search
options. The first page stays in order. New record IDs are appended once in
follow-up order, then packed within the original budget. Save
`followup_retrievals`, `planner_attempts`, `planner_usage`,
`planner_model_returned` and latency. Compare separately against the one-search
run. Extra generation is ineligible for the equal-cost acceptance check.

`MEMSTATION_EVAL_CONTEXT_FORMAT=evidence` enables request-local labels.
`MEMSTATION_EVAL_SOURCE_NEIGHBOR_TURNS` defaults to zero. A radius of one or
two is valid only for evidence format. At zero, no originals are added.
Otherwise the shared evidence reader verifies anchors and their immediate
neighbors within the configured radius. The planner sees the first page.
Admission preserves its records and labels before adding follow-up results.

After the last search, spare space can admit remaining neighbors of the
leading citation and direct matches among original messages explicitly
linked by visible derived records. The latter can lie outside the neighbor
radius. They require an independently authorized projection of the same
window and revision, which observed replay supplies in memory. The gateway
can read those segments in one batch for the selected conversations. Only
the original query is used. Preserve uninterrupted speech as a unit across
segment boundaries. Repeated terms, already displayed messages and partial
references do not justify additional copies. Unverified windows fail closed.

Charge the final UTF-8 lines including labels against the byte budget.
After deferred neighbors, additional linked originals can use at most
one fifth of the bytes already rendered. They must retain all subsequent
messages in the same verified window, even across speakers. Report actual
reader tokens separately, since filling spare bytes can increase cost.
Resolve opaque labels to annotations only after packing. Compare first-page
hashes, retained records, omitted replies, newly visible positions and
per-group losses separately from answer accuracy. For timings, isolate
packing, retrieval with injection, and end-to-end model latency.

### Frozen-context reading diagnostics

Readers return free text. `reasoning`, `inference_reasoning` and
`inclusive_reasoning` require a nonempty answer after the last
`FINAL ANSWER:` marker. `interpretation` permits calculation and interpretation
of the available evidence. It cannot supply missing personal events, identities,
locations or preferences. `current_state_interpretation` includes the shared
memory reading guidance. Label policy changes as reader experiments.

The judge requests a JSON verdict and reason. The decoder can recover an
intact leading boolean followed by a nonempty reason containing unescaped
quotes. Both verdicts use the same rule. No partial completion qualifies.
Pin the temperature and reasoning effort for each role and verify support at
the selected endpoint. Zero temperature does not eliminate repeat variance.
Keep raw replies and source mappings in private outputs.

### Semantic episode extraction

For managed runs, `MEMSTATION_EVAL_SEMANTIC_EPISODES=true` configures the
service, Worker and runner together. On an external stack set the service
policy first. The runner's `--semantic-episodes` declaration must match
`semantic_episodes_enabled` from the live configuration before any events are
sent. Use a new prefix and directory after a policy change. Include derived or
combined retrieval to measure episode visibility. Raw candidates never return
episode documents. Keep model configuration and source material fixed when
comparing [semantic extraction](../../../../docs/architecture/llm-memory.md).

### Scoring evaluation

The pipeline uses the current production scoring contract described in
[reranking](../../../../docs/architecture/reranking.md). It does not expose switches to restore
retired scoring. Record signal source, candidate coverage, packing, answer quality
and failures separately. Developmental comparisons against retired implementations
are retained only in ignored local archives; their historical results do not
validate a changed current pipeline. Keep datasets and generated reports outside
tracked files.

### Local reranker diagnostic

See [reranking setup and diagnostic methods](../../../../docs/architecture/reranking.md). Preserve input order and pool fingerprints when testing provider ordering. Report ordering, production ranking and end-to-end QA separately.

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

### Source index readiness

The service advances its indexed position after the Worker acknowledges the
required node revisions. The runner verifies the accepted source, generation,
indexed position, document fingerprints and complete segment coverage again
on resume. This cannot independently prove that a remote vector index still
contains every vector. Before using a corpus for a quality comparison, verify
the generation, model, version, scope, content hash and actual vector recall
on the selected backend. Retain that check with the plan. Missing or stale
vectors disqualify the run. Keep readiness of frozen historical inputs separate
from fresh ingestion results.

The storage contract uses `testdata/vector_scope.json` to put the nearest
vectors in an inaccessible partition and restrict the HNSW scan. A fresh
connection must return all eligible public hits, exclude an obsolete revision
and ignore other dimensions. The small public scope must break equal distances
by node ID before truncation. Expand the scope beyond the HNSW search breadth
and repeat the completeness check. Check that the bounded probe includes
all requested types and only permitted partitions. An absent type must be
visible immediately after an insert. Recheck tie ordering for that rare type
and verify that an empty list of type restrictions allows all types. An
underfilled search on a populated scope fails this check even if every write
was acknowledged. Keep the existing 24 smoke queries and their thresholds.

On a single connection that prefers generic plans, reuse a prepared KNN
query with more private neighbors than the maximum initial search width.
The large search must plan using its parameters and fill only eligible
positions. Empty and small scopes must retain the session planning mode.
Check the plan counters and verify that both commit and rollback restore
all session settings before the connection returns to the pool.

The exact-search fixture also inspects the production prepared statement
under a generic plan. Each input vector conversion must run independently
of the matched rows, including when the top-K sort refers to distance twice.
Keep the existing serialized vector precision, scores and result order.

On the exact distance path, also assert a single independent vector
conversion for both ordering and output. Keep the original distance key
and the node tie-breaker. The existing scores, precision, input binds
and smoke expectations do not change.

For indexed dimensions, check the bounded search scope after applying
category and topic predicates. Include overlapping topic values, an
intersection with a category, duplicate or differently cased inputs,
an unseen version, a disallowed type, and matching private labels.
Verify both the scoped count and the ordered visible results. Retain
the golden smoke expectations for requests without these predicates.

[Recorded segment times](testdata/segment_dates.json) must round-trip through
both document ingestion and segment replacement. Verify that a later write
does not move the recording date, that explicit session times survive, and
that `updated_at` still records the write. Compare rendered timestamps as
well as source positions when replaying across backends.

Use the same fixture for summaries, impressions, facts and generic items.
Keep the original recording time on conflict, retain a separate activity
time, and verify that importing old facts does not backdate the time they
became known. These storage checks leave the 24 smoke expectations unchanged.

The `workspace_packet` fixture also checks that both evidence passes retain
the resolved generation. A current source reader must receive no reads when
originals are disabled or the requested time, actor, topic or category
cannot be verified on the projected turns. Check the allowed case with the
same reader and source. The 24 smoke cases and expectations are unchanged.

The `linked_space` fixture probes the cost of a single unseen message.
Only skip a source read when all unseen references are accounted for and
none can fit by itself. An unknown part, version mismatch, incomplete
projection or exact fit still requires the original check. Confirm that
invalidating a source between selection and injection prevents its use
even when the ranked pool still contains its earlier text. Preserve the
smoke suite and compare both the bytes and the source mapping.

The `shared_clock` case in [context admission](testdata/context_admission.json)
checks final gateway labels in both layouts. Verify that expanding a range
restores the exact reserved input, including speakers, literal label syntax
inside user text and the supplemental suffix. Gaps, invalid times, unequal
offsets and subsecond differences must break the range.
For a shared timestamp covering the whole visible interval, restore the
segment range before expanding individual times. Expand a UTC suffix of
`Z` to `+00:00` and keep other offsets as written. Check that a shorter
run retains the outer range even when its first position matches.
Expand each grouped speaker entry to its individual positions and sort the
assignments by message number within that time label before comparing bytes.
For example, `#1,#3=C1-P2` assigns exactly positions 1 and 3 to that alias.
Cover repeated speakers, unknown or missing ordinals, sparse
positions, and two conversations using the same local ordinal. Preserve user
text that resembles a speaker list. For a layout comparison, check the same
selected records and source mappings before measuring changes in bytes and
estimated tokens. Evaluate any reuse of freed capacity separately.

The `refill` case checks how the gateway uses remaining space after its
first excerpt pass. Verify both layouts at the exact byte and estimated
token limits and one unit below each. Keep prior records, aliases, text
and source links intact. Cover identical statements from distinct sources,
overlapping messages, a missing or conflicting revision, duplicate message
IDs, scope changes and filtered reads. Only matching user messages can
enter the additional excerpts.

Exercise a skipped candidate between a whole record and a shorter user
excerpt. Append a verified linked statement from the whole record and
check that all three conversation labels survive when the skipped turn
fits later. Charge the new user heading against both limits. A repeated
message ID or an occupied position in the same source revision must stay
out, while a later independent turn remains eligible. Keep the original
24 retrieval smoke cases and their thresholds.

For the `refill.completion` fixture, separate clock sharing from additional
selection. Run the layout control with the same selected records, expand the
shared labels and check the entire prompt against the individual clocks.
Cover nonconsecutive positions, different offsets and fractional seconds.
Compare the completed window against that control. Only newly admitted
user lines may change the text. Require the same record order, all prior
source positions and the exact ordered union of original message parts in
each expanded record. Check the linked reply, duplicate identities, modified
text, stale revisions, scope and one-unit shortfalls under each limit.
With space for only one additional quote, test that a distinctive term
can outweigh a shared term and that ties keep the original source order.
Report these choices separately from changes to the initial retrieval.
Include a fully quoted source before a partial one. The complete view must
keep its original alias and references. Verify the alias and message parts
of the next source and reject stale or malformed spans on a second pass.

Check the initial user section after all earlier selections have finished.
It must be possible to expand its shared timestamps to reproduce every
original line. Check literal labels inside multiline quotations, a shorter
whole-record prefix, a changed section and a linked reply followed by
additional excerpts. The range reserved for linked evidence stays fixed.
Verify that a second completion uses only available space after compression
and still rejects historical and filtered searches.

For `refill.dated_groups`, record all prior selections before omitting
fallback session dates. Check the exact user group offsets, including a
single timed line, sparse positions, a literal header inside a quote,
different UTC offsets and missing timestamps. A fully dated group has
zero fallback labels. A mixed group keeps one. Restore the original
session labels and compare the entire prompt and ordered records.
Keep linked blocks intact. Assess further additions independently with
one-unit byte and token shortfalls and the same 24 retrieval smoke cases.

For the final layout, compare the same selected records and source mappings
before and after joining dated groups. In the smoke fixture, positions 1,
3 and 4 share a single clock and one heading. Restore both original headings
and require byte-for-byte recovery of all lines, including literal labels.
Check out-of-order additions, duplicate positions, other source revisions,
UTC offsets, fractional seconds, undated turns and an intervening linked
reply. Only the trailing user section can change. Measure any further
selection separately and require every earlier position to remain visible.
In the combined fixture the next verified quote extends that same clock
to position 5. Charge the full attributed line and the extra position in
the clock label. A one-byte or one-token shortfall, a historical filter
or an altered section must leave both the text and the references intact.
The added line must cover a new query term for this segment. Compare
the original query with the expanded query and verify that the original
byte count and word count never increase, even when the request allows
more context. Check both against the version with unrestricted additions.

Compare budget changes separately from changes to selection. For every
window size, report complete evidence sets, newly visible and lost
positions, gains and regressions by group and required set size, and the
actual input cost. A larger budget can change which evidence fits.

```sh
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --lib admission::clock
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --lib admission::refill
```

The `linked_injection` case in [context admission](testdata/context_admission.json)
checks the gateway after primary packing. Preserve all prior evidence and
fit attributable excerpts into the remaining budget. Test the original
role boundaries, revision, parts, scope and content hash independently.
Require no source expansion when the request has no source access or no
room. Keep the 24 smoke queries and existing acceptance thresholds.

The `linked_statement` fixture checks uninterrupted speech in the same
conversation, including corrections that do not repeat a term from the query.
The gateway and observed reader must admit every unseen part of a linked
statement together, or omit the whole addition. Check a missing reference,
a tight budget, a change of speaker without a role change and anonymous
messages. Include subsequent messages through the end of the verified
window even after the speaker changes. Omit the optional addition when
any subsequent message lacks a link or would overflow. Preserve every
existing smoke query and expectation.

The `linked_minimum` fixture measures the shortest admissible excerpt
with the real renderer. Verify that one token less needs no storage
lookup and that an exact fit remains eligible for a verified read.
