# LongMemEval and MemoryArena evaluation

These manual, provider-backed evaluations exercise the production `MemoryEngine`, `VectorStore`, memory repository and configured cross-encoder. They are excluded from normal CI and nightly benchmark gates. They use isolated in-memory stores; they do not contact an application database or prove persistent ingestion/worker correctness.

## Declared tracks

| Dataset | Inputs and execution | Measures |
| --- | --- | --- |
| [LongMemEval cleaned V1-S](https://github.com/xiaowu0162/LongMemEval) | Six questions per capability group plus six abstention questions by default; every history session is indexed, including distractors. Original full-session retrieval, real embeddings, cross-encoder, bounded whole-record context, plain-text reader. | QA reference agreement with upstream task-specific rubrics; retrieval Recall/MRR/nDCG on answerable questions; all-evidence-session hit and recall after context admission. |
| [MemoryArena formal reasoning](https://github.com/ZexueHe/MemoryArena/tree/6cd9de14b71915e39ac742a20dc33785e14b6aab) | Complete math and physics task chains in original order. Each task has independent state. Only the current question/background and previously generated own question/solution pairs are available. | Final-subtask success, macro progress per task, micro subtask accuracy, step accuracy, latency and usage; separate paired no-memory runs. |

LongMemEval-S V1 is not LongMemEval-M, oracle, or V2. The default 42-question selection is a diagnostic sample, not a full 500-question result or a pristine holdout. Selection uses offline capability labels and a fixed hash seed; neither labels nor reference evidence enter retrieval or reading. LongMemEval abstention remains in QA denominators and is excluded only from retrieval metrics that require positive evidence.

The MemoryArena agent is a declared single-call solver with configured thinking, not the upstream multi-call reasoning-tool agent. Retrieval uses the current question text; the current public background is provided to the solver rather than appended to the retrieval query. Memory is a raw-experience RAG backend through MemStation, without summary/fact extraction workers. Its reference judge's equivalence prompt is retained, including the upstream environment's literal `Question: None`; output is strictly parsed as yes/no. Agent/model/judge differences must be reported; scores are not directly comparable to a published baseline. Shopping, progressive search and group travel are not covered by these formal tracks and require their own environments and evaluators.

Both tracks use the same reader/judge settings in memory and no-memory conditions. No-memory runs always receive an empty memory context, including later arena subtasks. Current public background remains available in both conditions. References, grades, task labels and future subtasks/backgrounds are never inserted into memory. Wrong own solutions remain in memory; judge outcomes do not control writes. There is no selected-case retry, answer cache or successful-row splicing. Provider retries/output continuation inherited from the existing adapters must remain visible through usage and errors.

## Prepare and run

Dataset revisions are pinned in `memstation eval prepare-external` (`memstation-cli`). Its default selection contains six samples from each of six non-abstention types and six abstentions. It downloads the full official math/physics files and writes a private plan with source hashes. Supply a previously downloaded cleaned S file to avoid downloading it again:

```sh
cd apps/server
cargo run --release -p memstation-cli --bin memstation -- eval prepare-external \
  --output ../../.agents/archive/external-inputs \
  --arena-baseline-run /absolute/path/completed-arena-low-run \
  --longmemeval-path /absolute/path/longmemeval_s_cleaned.json
```

Configure these environment variables through a private local environment, without committing secrets:

- `MEMSTATION_EVAL_EXTERNAL_PLAN`: absolute path to prepared `plan.json`.
- `MEMSTATION_EVAL_CODE_REVISION`: exact tested source revision; archive the binary/source fingerprint for dirty-tree runs.
- `MEMSTATION_EVAL_EXTERNAL_CACHE`: private embedding computation cache directory outside the fresh run directory.
- `MEMSTATION_EVAL_EMBEDDING_REVISION`: installed model weight digest.
- `EMBEDDING_MODEL`, `EMBEDDING_BASE_URL`, `EMBEDDING_API_KEY`: actual provider embedding model and endpoint.
- `RERANK_MODEL`, `RERANK_MODEL_REVISION`, `RERANK_BASE_URL`, and optional `RERANK_API_KEY`.
- `ANSWERER_MODEL`, `ANSWERER_BASE_URL`, `ANSWERER_API_KEY`, `ANSWERER_TEMPERATURE`, `ANSWERER_REASONING_EFFORT`.
- `JUDGE_MODEL`, `JUDGE_BASE_URL`, `JUDGE_API_KEY`, `JUDGE_TEMPERATURE`, optional `JUDGE_REASONING_EFFORT`.

Use a thinking value the configured model actually supports; matching names across models do not establish equal compute. Pin sampling explicitly, including temperature zero, and record the locally served runtime version. Ollama cloud is remote inference even when accessed through a local endpoint.

```sh
bash scripts/eval/run-memory-external.sh /absolute/path/to/a/fresh/run-directory
```

The run preallocates every expected row before inference. Each job has its own checkpoint file; all errors and unexecuted rows remain visible. The default selection plus complete formal tracks means 964 expected answers across the two conditions. Memory and no-memory conditions never share generated answers. Embedding computations can be reused only for identical content/model/revision; the cache contains neither answers nor judgments. Local rerank inference is limited to one request at a time; the configurable `rerank_timeout_seconds` defaults to 180 and starts after this queue. Search latency includes queueing. Cloud readers can still run concurrently. Preserve an interrupted infrastructure attempt and restart the whole declared matrix in a fresh directory; never reuse only successful answer rows.

## Artifacts and interpretation

Keep plans, external data, raw answers/judgments, source contexts, caches, manifests and generated summaries under ignored `.agents/archive/`. Source records enter the prompt with request-local labels and original session dates; persistent record IDs, `has_answer`, references and question-type metadata are excluded. Whole source records are packed into a 64,000-byte context budget by default; omitted records are counted. LongMemEval starts with 4,096 output tokens and formal reasoning with 8,192. The existing production `CompleteWithBudget` helper retries explicit output truncation once with the identical prompt: 4,096→8,192 or 8,192→16,384. Judge calls start at 4,096 and have the same truncation policy. These plan fields are initial request budgets, not hard total-token caps; usage sums both attempts and final exhaustion remains an error. The policy is uniform across conditions and is not a correctness-based retry. These are explicit configuration, not official leaderboard defaults.

Report expected/completed/judged/error counts separately. LongMemEval official session recall uses a per-question Boolean `recall_all@k` (every evidence session found), which differs from average fractional `Recall@k`; label both explicitly. Repository nDCG uses its standard logarithmic discount and must not be labelled identical to the upstream `ndcg_any` implementation. Audit duplicate session IDs when mapping record-level metrics to official session metrics. Retrieval success before context packing and evidence survival after packing are different measurements. Keep every selected question, failed generation and failed task chain in the relevant denominator. For arena, final-step success differs from solving every step, macro progress differs from micro accuracy, and unequal chain lengths must not silently change the metric. Missing/unexecuted final steps are failures. A zero no-memory score is not proof of absence of benchmark contamination. Model-family self-judging is not independent factual calibration.

External data remains outside the repository regardless of redistribution terms. LongMemEval's official repository declares MIT; MemoryArena's [official dataset card](https://huggingface.co/datasets/ZexueHe/memoryarena) declares CC BY 4.0. The MemoryArena code preview and external task environments have separate licensing/dependency boundaries; no upstream source package is vendored by this adapter.

The summary command `cargo run --release -p memstation-cli --bin memstation -- eval summarize-external --run /absolute/run` verifies the original source hashes and refuses missing or reduced case files. The shell runner invokes it even after an execution failure while preserving the original nonzero exit code. It writes `reports/summary.json` and `reports/failures.json`. Paired differences with identical context hashes, including arena first steps without history, are reported separately as generation/judging variation rather than evidence of a memory effect. One run per condition does not establish statistical significance.

## Check paired LongMemEval results

For an [event reader](README.md#source-bound-event-reading) experiment,
freeze the plain reader, the event instructions, the executable and the
authorized source map before generation. Keep the user message and evidence
identical. Record the new answer protocol and compare a separate plain-text
arm with the same event policy. Charge the model's entire response even if
validation fails. Send only the rendered answer to the unchanged judge.
An invalid reading stays in the denominator as an execution error. Never
issue a replacement call or judge an edited answer. Report prompt-sensitive
changes and unchanged-input flips separately.

Use `memstation eval longmemeval-guard` for an offline development comparison of text answers on at least 200 questions, balanced across the seven LongMemEval strata. Keep a previously strong anchor and the current code, each with a same-code repeat. Freeze the cohort, code, prompts, input modality, model digests, judge, budgets and controls before scoring the candidate. Keep the plan hash separately.

For input edits with the same reader, model settings and judge, run an optional offline check after freezing the plan and before sending candidate requests.

```sh
memstation eval longmemeval-preflight \
  --plan "$PLAN" --plan-sha256 "$PLAN_SHA256" --out "$NEW_ESTIMATE"
```

The estimate uses only the plan. For each control, `changed` counts changed inputs. `changed_wrong` and `unchanged_wrong` split the original misses by whether the complete input changed. `repeat` gives the control's paired repeat flips. `best_case_p` assumes that every changed miss becomes correct, every unchanged result repeats exactly and no answer regresses. It is null if any control or repeat has an execution error. With five possible gains and no losses the exact two-sided McNemar p-value would be 0.0625. With six it would be 0.03125.

This bound describes what a prompt edit alone could explain under those assumptions. It gives no estimate of statistical power or release eligibility. Keep the plan and cohort fixed. Never use control misses to select cases or route a query. For any run you start, finish the entire cohort and use the actual report for acceptance.

```sh
memstation eval longmemeval-guard \
  --plan "$PLAN" --plan-sha256 "$PLAN_SHA256" \
  --report "$REPORT" --out "$NEW_VERDICT"
```

Use fresh, private output paths for both commands. Each command refuses to
overwrite a prior result and sets owner-only file permissions on Unix.

The guard consumes two offline JSON exports from verified run journals. The exporter must verify journal seals, prompt fingerprints, model usage, and source visibility before exporting. Keep all annotations and control outcomes out of ingestion, retrieval and reader requests.

| Export | Fields |
| --- | --- |
| Plan | `protocol_sha256` of the frozen experiment manifest, candidate-only `max_calls` and `max_tokens`, ordered `controls` |
| Each control | `id` (opaque input digest), `group`, boolean `tail`, input digests `anchor_prompt_sha256`, `current_prompt_sha256`, `prompt_sha256`, outcomes `anchor`, `anchor_repeat`, `current`, `current_repeat`, plus `required`, `main` and `gateway` |
| Report | Same `protocol_sha256`, ordered `rows` |
| Each row | Same `id` and `prompt_sha256`, candidate `outcome`, `calls`, `tokens`, `main` and `gateway` |

Use lowercase SHA-256 hex digests. Fingerprint the complete serialized reader input for the anchor, current run and candidate respectively. Include the instructions, question, evidence, dates, labels and ordering. Verify that each repeat has the same input as its control before exporting. Outcomes are `correct`, `wrong` or `error`. Each successful execution uses one reader and one judge call.

Export all marked messages in `required`, including any missed by every run. Derive it from the frozen annotations independently of retrieval. Only abstentions have an empty set. Each surface uses a subset of that set. Controls use the union of visible marks across the two baselines. Report rows use the candidate's actual visibility. A quoted user message only covers that message. All three arrays use the same case-local identifiers. Duplicate, blank or untrimmed identifiers invalidate the export. Plans missing the full set or either control digest must be re-exported from the sealed sources.

Before evaluating the candidate, freeze a reference ranking of complete rounds and its cutoff in the experiment manifest. After reference retrieval, set `tail` to true if any marked message for the question falls outside that prefix, even if a supplement later recovers it. Set it to false for abstentions. Derive membership once from the reference and keep it fixed across comparisons. A missing field invalidates the plan. Never supply membership to the candidate.

The guard rejects mismatched inputs. It writes a new verdict and exits nonzero on failed quality checks. Errors remain in the denominator. Neither marked messages nor answers consistently correct in all four control runs may be lost. Each stratum, the tail and the remaining questions must independently match or exceed both original controls. The verdict reports paired gains and losses against each control in every group and in the `tail` and `non_tail` partitions. Equal scores may include changes in both directions. An empty partition provides no evidence of performance.

Overall gains must beat each control's absolute repeat variation with two-sided exact McNemar p < 0.05. A one-sided binomial test checks excess losses against each repeat. This development check does not authorize a release or replace the LOCOMO gate.

Use the verdict's `changes` array to inspect paired outcomes in frozen order. It includes every case where any control or repeat disagrees with the candidate. Each entry includes the opaque ID, group, tail membership and all five outcomes. A change may be a gain, a loss or a disagreement between repeats. Execution errors remain distinct from wrong answers. Only `issues` and the aggregate checks affect the verdict.

Inspect `diagnostics.all` and `diagnostics.groups` alongside the verdict. These counts do not change acceptance.

- `main` and `gateway` group candidate outcomes by `unmarked`, `missing` (no marks visible), `partial` and `complete` against `required`. Each bucket lists `persistent_misses` in frozen order. These are cases scored wrong in all five runs, excluding execution errors. Complete coverage alone cannot establish whether the reader resolved the correct event, used the right unit or met the judge's criteria.
- `vs_current` and `vs_anchor` split the same paired counts into `changed` and `unchanged` by final input digest. A flip on unchanged input cannot establish an effect of a prompt or layout edit. Use the control repeat to measure variability. Keep every case in the primary comparison.

To isolate two edits, freeze the original, each edit alone and their combination on the same questions. Compare each edit both with and without the other present. For reader edits, verify that the evidence and question bytes match in all four runs. Check the two original runs before attributing a flip to an edit. Preserve every run and report uncertainty when the controls disagree.

## Continue an interrupted journal

The runner seals its full case journal after the Rust eval process exits, including all successful, incorrect and failed outcomes. Never seal a process that is still writing. When supervising the binary directly, run `cargo run --release -p memstation-cli --bin memstation -- eval seal-external --run /absolute/prior/run --process-exit-code <actual-exit-code>` after the process has stopped.

For a continuation, keep the exact plan and provider configuration, set `MEMSTATION_EVAL_EXTERNAL_PARENT=/absolute/prior/run`, and invoke the shell runner with a fresh output directory. The default process deadline is 12 hours, adjustable with `MEMSTATION_EVAL_EXTERNAL_TIMEOUT`. The continuation verifies the sealed case hashes, every original question/reference, input hashes, reader/judge/model settings, retrieval settings, prompt hashes and source policy. It refuses missing cases, reordered checkpoints or changed protocols.

Every attempted outcome remains unchanged. An in-flight call interrupted before its checkpoint is explicitly failed without retry; only literal `not executed` steps receive their first model call. Previous complete own solutions are restored into the isolated raw-memory store, including wrong solutions and solutions whose judge failed; partial reader outputs and grading feedback are excluded. A fully resolved task performs no new model calls. All expected tasks and failures remain in the child journal, and the child manifest records parent hashes and code revision. This is execution-journal continuation, not taking successful rows from different complete runs or rerunning failures until they pass. Record the binary/source fingerprint for each process; cloud sampling and weights remain subject to the same stated limitations.

Freeze the reader instruction and its hash before running a comparison. The Rust pipeline reader `current_state_interpretation` builds on `interpretation` with the guidance used by context injection. It checks the subject, role and event date, counts distinct events, applies relevant updates and grounds recommendations in recorded experience. Suggestions must remain distinguishable from observed facts.

For a reader-only comparison, keep the evidence byte-identical and run a separate empty-memory control. When changing evidence selection too, freeze the original and updated contexts separately and test each with both readers. Report the primary comparison, same-code repeat, paired gains and losses, execution errors and actual input tokens.

When adding [user turns](../../../../docs/architecture/memory-processing.md#user-turns-in-injected-context), record the supplemental byte limit separately from the overall context limit. Verified adjacent replies can use spare capacity when they belong to the displayed exchange. Record the primary statement, visible reply, speaker and revision separately. Count only positions actually shown. Keep whole-round retrieval, annotated message coverage and answer accuracy distinct. The [observed-history runner](README.md#bounded-evidence-refinement) uses a separate, explicit source radius, which defaults to zero.

Whole-session records can exceed a local reranker's window; see [reranking](../../../../docs/architecture/reranking.md) for sizing the context so one oversized session does not degrade the whole batch.

Every plan declares its retrieval and layout explicitly; there is no implicit default. `granularity` is `session` (whole sessions), `round` (a user turn with the following replies) or `turn`; `rerank_max_candidates` (20–300) and `rerank_candidate_multiplier` (1–16) bound the cross-encoder pool; `context_order` is `relevance`, `chronological` or `session_grouped`. Records are always admitted to the context budget in retrieval order; `chronological` only reorders the admitted records by source time (then stored position within a session), so the admitted set and context length are identical. `session_grouped` renders the same admitted records grouped by source conversation in chronological order: one dated header per conversation, records in stored order, and `[...]` between non-adjacent records; the conversation key never enters the prompt and the context is never longer than the per-record layout. Evidence availability (`all_evidence_sessions_hit`, `admitted_session_recall`) is counted per annotated answer session at every granularity; the per-record retrieval metrics use the records of the declared granularity. The prepare script writes the whole-session defaults (`session`, 50, 6, `relevance`).

A provider `status=429` (quota or rate limit) or a refused connection opens the run's circuit: in-flight rows finish as failures, no new work is scheduled, and the remaining rows stay `not executed` for a sealed continuation.

`--all-questions` selects every LongMemEval question (all 500 of cleaned S) instead of the per-group sample; the hashed order within each group is kept and `selection.json` records `per_group: "all"`. A full run is a different scope from a stratified sample and is reported separately.

Select an independent track with `memstation eval prepare-external --tracks memoryarena` or `--tracks longmemeval`; the default `all` prepares both. Arena-only plans omit LongMemEval and never execute its completed phase again. The Arena agent identifier is `single_call_no_external_tools`; its reader thinking level is configured explicitly through `ANSWERER_REASONING_EFFORT` and recorded in the manifest. MemoryArena `none` is a model-only control, not an engine optimization target. Reuse the completed low control with `--arena-baseline-run`; the runner pins hashes and model identity, retains all original failures, and performs no reader/judge calls for those rows. Historical usage is excluded from current spending, and changed prompt/token policies prevent same-budget causal claims. Missing or mismatched controls fail before provider work. Only a separately intended new-model experiment should use the explicit `--create-arena-baseline` option. Preserve prior batches and their provenance; do not selectively refresh wrong answers.
