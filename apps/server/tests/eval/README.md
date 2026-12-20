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
- [Period coverage](testdata/period_coverage.json) checks current and previous periods, dated reports across intervals, relative dates, time zones and later accounts. Test unrelated dates, negation, multiple events, questions and protected statements. A requested quantity alone can yield to a dated report. Keep a request with a personal constraint, ownership or a weekday in both the text and the source views. Count uncovered intervals separately from out-of-period material already visible.
  Both graph deadlines must preserve direct evidence and discard partial paths. Check a successful empty traversal separately. Stored paths, neighbor lists and timeout flags cannot supply current graph results. Access failures and other storage errors must still propagate.
- [Lexical isolation cases](testdata/lexical_scope.json) require the same public top hit, term count and score before and after adding private matches. Check literal queries, partial words and unit alternatives in memory and on PostgreSQL. Granting the partition makes the additional hits searchable. Invalidating the sources must restore the original results even while the old postings exist.
- [Aggregate evidence cases](testdata/aggregate_evidence.json) exercise English and Chinese payment questions, including omitted categories, quoted prices and ambiguous follow-ups. Each case specifies required and excluded zero-based turn positions for optional excerpts. Verify both the quoted text and selected source nodes. Repeated positions in one conversation cannot establish independent support for an omitted category.
- [Quoted payment cases](testdata/quoted_payments.json) pair two fixed records with one additional report at a time. A quotation cannot stand in for a second independent receipt. Keep a speaker named in the question, an addressee's payment, shared charges and further qualifications within a single sentence. Separate clause boundaries from decimal and thousands separators. Check independent payments across tense and wording changes, and conditional examples separately. Verify both source visibility and intact wording in excerpts and in both gateway formats. A bare acknowledgement must leave the decision unchanged even when it shares a character with the question. A refund following that acknowledgement must remain visible.
- [Event reconciliation cases](testdata/event_reconciliation.json) check the final gateway guidance for repeated events, quantities, contributions, group comparisons and reporting windows. They distinguish sums of measured units from counts of purchases and verify that the final user message contains the memory block followed by the unmodified question. The query date is March 1, 2024 at 00:10 UTC+13. Coexisting dates must not force an arbitrary cutoff. Counts of possessions use the general instructions. An ongoing activity in a verified opening can supply context without establishing a new transaction.
- [Activity evidence cases](testdata/activity_evidence.json) exercise repeated activities, competing paid items, broad categories, mixed statements and quoted or conditional alternatives. A bare category cannot confirm a specific item. The smoke tests check both the visible excerpts and the associated source nodes. Keep a whole exchange if its segment identity, revision, speaker or reply boundaries are uncertain.
- [Excerpt time cases](testdata/excerpt_time.json) check whole-record upgrades and overlapping quotations. A statement about yesterday must keep its original local date and UTC offset when the window grows. Cover missing clocks, equal instants across midnight and the recording time used when the session time is unavailable.
- [Conditional comparison cases](testdata/event_comparisons.json) check both display orders and the complete set of tied groups at each extreme. A conditional charge can leave the leader unchanged, create a tie or reverse the ranking. Each row contains the group, state, quantity and optional condition. Preserve uncertain amounts in the report.
- [Conditional total cases](testdata/event_ranges.json) check sums and counts in both orders. Each row gives the original statement, state, quantity and optional condition. Apply a shared charge and refund together. Check separate conditions in combination, exact zero, absent bases, unknowns, estimates and minimums.
- [Counterexamples](testdata/event_counterexamples.json) verify the smallest set of recorded conditions that changes a total or the full membership of a tie. Replay each example in both orders. Check exact arithmetic and leave uncertain bases unresolved.
- [Reply cases](testdata/reply_context.json) test complementary terms, repeated notes and common background phrases in English and Chinese. [Dialogue windows](testdata/reply_window.json) cover longer exchanges, quoted role labels, clocks, stale spans and overlapping budget limits. In both injection formats verify the exact source positions and order, including the assistant position. Vary the other primary records and compare with the same input without reply offsets. Confirm that a wider window keeps the supported answer.
- [Choice statements](testdata/choice_context.json), [overlapping positions](testdata/choice_continuity.json) and [bounded successor reads](testdata/choice_successor.json) exercise the topic and its follow-up together. Vary the speaker, identity, clocks, segment order and available candidate slots. Check that direct search stays unchanged and a larger window retains the visible positions.
- [Joint rebalance cases](testdata/joint_rebalance.json) check over-concentrated multi-turn conversations under a full excerpt budget. Redundant third-and-later unqualified follow-up questions may yield space to the initial-segment opening of a conversation already corroborated by three or more visible turns, or to one omitted internal declarative statement inside a four-turn conversation. Verify that two-turn and singleton sources, covered query terms, declarative turns, qualified questions, named speakers and narrow windows keep their original positions.
- `testdata/daily_chat/daily_chat_dev_v1.json`: repo-native multilingual daily-chat suite (development split). See [Daily-chat multilingual suite](#daily-chat-multilingual-suite).
- Raw LOCOMO data is not committed to this repository.
- Raw LongMemEval data is not committed to this repository.
- Raw MemoryArena data is not committed to this repository. The [external memory guide](EXTERNAL-MEMORY.md) describes paired LongMemEval-S and sequential MemoryArena math/physics evaluations, fixed input selection, model budgets, error denominators and protocol limits.

**Evidence and calculation smoke tests**

Run these checks from the repository root without a provider or external dataset.

```sh
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --lib memory::
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test injection_user_turns
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test event_decisions
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test scoring_rerank_memory_tests graph_evidence
cargo test --manifest-path apps/server/Cargo.toml --locked -p memstation-service --test scoring_rerank_memory_tests summary::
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
  Between doublings, check the first few extra tokens, intermediate budgets
  and the last token before doubling. Every such window must retain the user
  statements and replies of the preceding full step. Match their identities
  in the selected records and the final message, keep the question intact
  and check both byte and token limits without reading sources again.
- **Quantities.** Check actual events, corrections, countable units, group totals,
  inventory, rates, elapsed time and differences. Distinguish a count attached
  to an item from an unrelated drawer or document number. Include openings followed by a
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
- **Activity counts.** [Recurring reports](testdata/recurring_reports.json)
  check the subject, speaker, source revision, intent and local date. In
  [selection tests](testdata/report_selection.json), compare the actual visible
  messages and source views at each budget. A repeated lookup can yield to a
  report. Preserve the first request, distinct subjects and competing charges.
- **Complementary reports.** [Topic coverage](testdata/topic_coverage.json)
  pairs an existing statement with a longer report in the same revision.
  Check elapsed-time questions, hypothetical reports, unrelated statements,
  named speakers, date offsets, costs and earlier selections. Keep requests
  with an embedded personal situation or dietary restriction. A short plea
  for help followed by an ordinary question can still yield space. During growth,
  compare the retained positions with a separate control at each width.
  Check that a larger window restores displaced requests without introducing
  an unrelated expense. When one conversation occupies three or more excerpt
  slots, check [joint rebalance](testdata/joint_rebalance.json) across
  initial-segment openings, internal declarative bridges and protected
  follow-up qualifiers.
- **Repeated replies.** [Exact and edited exchanges](testdata/repeated_replies.json)
  cover two independent timelines, both output formats, additional user turns,
  roles, clock errors and answer budgets. Compare tiny increases against the
  ordinary selection and verify the entire exchange returns when it fits.
- **Inventory counts.** [Direct reports](testdata/held_items.json) cover
  subject matches, independent support, corrections and transfers.
  [Group references](testdata/group_links.json) and
  [qualifiers](testdata/link_modifiers.json) separate literal phrase matches
  from retrieval keys. Change one supporting clause at a time. Test ordinary
  questions and teaching requests against personal or dated requests.
  [Repeated answers](testdata/verified_room.json) and
  [multiple copies](testdata/several_copies.json) cover both roles, source
  labels and times. Check that widening restores full records before the
  space can go to another statement or charge. Sweep [small budget increases](testdata/inventory_growth.json)
  and [newly available details](testdata/inventory_additions.json) to check
  the earlier selection, dates, amounts and the set of eligible positions.
- **Expense windows.** Check [period boundaries](testdata/period_to_date.json)
  alongside the [recording-date controls](testdata/current_recency.json).
  The [receipt tests](testdata/receipt_frame.json) count label, date and sequence
  costs on exact fits, one-token deficits and expansions. The
  [numeric controls](testdata/related_numbers.json) protect payments, uncertain
  units, corrections and follow-ups when the topic differs. Check both ranked
  candidates and merged full records. A hidden position reserves room when
  expanding and must not reappear merely because the budget grew.
  [Price targets](testdata/proposed_amounts.json) distinguish a hoped-for price
  from an actual charge. The former can still be shown as ordinary context.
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
The [event reader](EVENT-READER.md) accepts source-bound inputs for offline
preparation and response checks. A fresh end-to-end pipeline run can retrieve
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
two is valid only for evidence format. The production evidence reader uses
verified positions from the same window and revision. Direct citations take
priority. Already displayed segment turns are excluded from hydration and
previously admitted records keep their space. The final budget includes all
labels and added text. Unverified anchors fail closed. Scoring resolves the
opaque labels to original references only after packing.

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

The service advances its indexed position after the Worker acknowledges the
required node revisions. The runner verifies the accepted source, generation,
indexed position, document fingerprints and complete segment coverage again
on resume. This cannot independently prove that a remote vector index still
contains every vector. Before using a corpus for a quality comparison, verify
the generation, model, version, scope, content hash and actual vector recall
on the selected backend. Retain that check with the plan. Missing or stale
vectors disqualify the run. Keep readiness of frozen historical inputs separate
from fresh ingestion results.
