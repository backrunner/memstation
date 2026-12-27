# Paired LongMemEval evaluation

Manual, provider-backed LongMemEval evaluations exercise the production `MemoryEngine`, `VectorStore`, memory repository and configured cross-encoder (`scripts/eval/run-memory-longmemeval.sh` and `scripts/eval/run-memory-longmemeval-qa.sh`). They are excluded from normal CI and nightly benchmark gates. External data remains outside the repository under ignored private storage.

## Declared LongMemEval-S track

- **Dataset**: [LongMemEval cleaned V1-S](https://github.com/xiaowu0162/LongMemEval) (MIT). LongMemEval-S V1 is distinct from LongMemEval-M, oracle, and V2.
- **Retrieval & QA**: Every history session is indexed, including distractors, at `session`, `round` (a user turn with its following replies), or `turn` granularity. Abstention questions remain in QA denominators and are excluded only from retrieval metrics that require positive evidence locations. Neither capability labels nor reference evidence enter retrieval or reading.
- **Artifacts and metrics**: Report expected, completed, judged and error counts separately. LongMemEval official session recall uses a per-question Boolean `recall_all@k` (every evidence session found), which differs from average fractional `Recall@k`; label both explicitly. Repository nDCG uses its standard logarithmic discount and must not be labelled identical to upstream `ndcg_any`. Retrieval success before context packing and evidence survival after packing are distinct measurements.

## Check paired LongMemEval results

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

When adding [user turns](../../../../docs/architecture/memory-processing.md#user-turns-in-injected-context), record the supplemental byte limit separately from the overall context limit. Count only positions actually shown. Keep whole-round retrieval, annotated message coverage and answer accuracy distinct. The [observed-history runner](README.md#bounded-evidence-refinement) uses a separate, explicit source radius, which defaults to zero.
