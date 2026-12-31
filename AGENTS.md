# MemStation

MemStation v1 targets personal self-hosting. A single instance provides the AI gateway, memory service, and management console. Preserve isolation across workspaces and agents. Multi-tenancy, billing, and clustering are deferred. These rules take precedence over earlier plans.

## General rules

- **Maintain only the current contract.** Breaking changes are allowed. Update the server, protocols, Manager, SDKs, scripts, fixtures, tests, and documentation together. Reject legacy inputs and remove old paths, compatibility aliases, and parallel implementations. Never fill in missing identities implicitly or fall back silently.
- **Protect existing data.** Code cleanup does not authorize deleting operational data or evaluation evidence. Preserve historical facts, sources, supersession chains, and time-based queries. Follow the current contracts for external protocol adapters, retries, and degraded operation during failures.
- Pin dependencies and images to explicit versions. Choose the newest stable release when adding or upgrading them. Never use `latest`. Keep manifests, lockfiles, compatibility notes, and regression results in sync. Configure model names at runtime.
- Keep only long-term rules in this file. When milestones, operating procedures, or gates change, update the applicable rules, root README, and official guides together. Reserve `docs/` for guides, contracts, and release materials.
- Store plans, per-run reports, generated evaluation JSON, and verification screenshots in `.agents/archive/`. Preserve original text and source inventories during migration. Keep raw responses, external datasets, and credentials in private directories such as `.artifacts/`. Never force-add these files to Git or link to local archives from public documentation.

## Repository layout and responsibilities

`apps/server/` is the sole home of business logic. Ship a single `memstation` binary whose roles can run independently. Use Rust for the server and evaluations. Do not introduce Go or Python into the repository. Organize modules by responsibility, keep tests with their crates, and put cross-protocol tests in `memstation-transport`.

| `apps/server/crates/` | Responsibilities |
| --- | --- |
| `core/` | Domain logic, configuration, and service orchestration. Services must not construct SQL. |
| `storage/` | Caching, transactions, and persistence. Route SQL and vector access through the `memstation-store` traits and `VectorStore`. |
| `inference/` | Upstream adapters, extraction, and local inference. Every adapter requires contract tests. |
| `runtime/` | CLI, worker, scheduling, and protocols. Limit handlers and resolvers to protocol translation. Use explicit DTOs between layers. |

- The [gateway](docs/architecture/overview.md) handles OpenAI Chat Completions, OpenAI Responses, and Anthropic Messages through a common path. It supports OpenAI, Anthropic, and Gemini upstreams. Preserve content blocks, tool calls and results, protocol metadata, and usage in both streaming and non-streaming responses.
- REST, gRPC, and GraphQL (Query and Mutation only) share a service layer. Keep [protocol definitions](apps/server/schemas/) in sync with their implementations. Never edit generated code by hand. Use only [versioned SQL migrations](apps/server/migrations/) for schema changes. Never create tables automatically at runtime.

## Authorization and consistency

- Explicitly bind business data to a `user_id` and workspace. [Server authorization](docs/contracts/memory-service.md) distinguishes the Actor from the Agent. For private partitions, verify both the Agent's grant and the output audience. Message content cannot grant permissions. Filter before top-k selection and recheck sources and permissions after reranking. Apply the same isolation rules to tools, caches, jobs, and rebuilds.
- Use MemStation API keys for the data plane and rate-limit by key and user. Show each plaintext key only once and store only its prefix and hash. Encrypt upstream keys with AES-256-GCM and support rotation. Never use admin credentials on the data plane. Keep full prompts, keys, and sensitive personal information out of logs. Never expose stack traces externally.
- Audit logins and logouts, key and grant changes, configuration changes, memory edits and deletions, and tool writes. Disable write tools by default. Write tools may write only to allowlisted Key Memory entries and only after the user explicitly enables them. They must never modify facts directly.
- Deduplicate conversation finalization requests triggered by an explicit end, a timeout, or a message or token threshold. Recheck timeouts within the transaction. Commit business writes and outbox entries atomically, preserving lock order and version checks. Jobs must have unique keys, support retries, and be idempotent. External calls require timeouts, retry policies, and metrics.
- After writes, actively invalidate Redis L2 and notify each instance to clear L1. Caches require a TTL. Never rely on expiration for consistency.

## Memory processing and retrieval

- Apply the same [processing strategies](docs/architecture/memory-processing.md) on the server and worker. `generative`, `lightweight`, and `hybrid` share source and validation rules. Index the original text independently first and give fragments neutral scores. Preserve fixed sampling, budgets, and the `deferred` state in hybrid mode.
- Limit lightweight encoder output to routing signals and entity mentions with exact source spans. It must never infer identities or facts. Use the [configured LLM](docs/architecture/llm-memory.md) for summaries, profiles, fact extraction and supersession, and Key Memory merges. Never generate facts from keywords or templates.
- On model failure, retry the job. Never switch strategies or present failure as empty memory. Cap ReAct at two or three tool rounds and enforce time and token limits. If ReAct fails, the only permitted fallback is single-round LLM extraction with the same validation.
- Use `MemoryNode`, `MemoryRelation`, and `MemoryEmbedding` throughout [graph memory](docs/architecture/graph-memory.md). When superseding a fact, update the current version and the `supersedes` edge together. Configure embeddings per deployment. Changing models requires re-embedding and switching indexes. Use revision checks to prevent stale jobs from overwriting newer data. Retrieve only ready vectors.
- Reuse `MemoryEngine` for [retrieval and ranking](docs/architecture/reranking.md). Combine vector and lexical candidates with relevance, importance, and time decay. Bound online graph queries by user, candidate set, and depth, with a default depth of one or two hops. Storage backends must not implement separate business ranking logic.

## Manager

- `apps/manager/` is a standalone SvelteKit app. Keep Target, Workspace, account, and Agent distinct. Fetch necessary data through `+page.server.ts` or a same-origin API. Set HttpOnly and SameSite on [server session](docs/manager/connections.md) cookies and enable Secure in production. Never store admin tokens in the browser.
- Import [shared Bits UI components](docs/manager/components.md) through `#lib/`. Keep primitives independent of business pages. Use `Button`, `TextInputField`, `TextareaField`, and `SelectField`. Use `WorkspacePicker` for workspace search, `FilterToolbar` for filters, and `CollapsibleSection` for collapsible content. Do not implement page-specific `details/summary` controls.
- Default to a compact light theme and support dark mode. Reuse the full-height sidebar, sticky toolbar, and [shared layout variables](apps/manager/src/lib/styles/app.css). Avoid duplicate page padding. Use `.record-list` for lists and prefer opening creation dialogs from the page header. Use `MetadataRow` for adjacent details. Do not use dot separators, nested cards, decorative badges, gradients, or movement on hover.
- Prioritize search, results, and primary actions. Expand secondary filters and raw JSON on demand. Remove repetitive instructions while keeping labels, accessible names, and guidance on permissions, risks, and recovery. Require a second confirmation for dangerous actions.
- When switching context, retain applicable filters, protect drafts, and isolate late responses. Submit form values even when their sections are collapsed. On validation failure, expand the relevant section and focus the invalid field. Support keyboard navigation, focus management, and reduced motion. On mobile, use touch targets of at least 44px and input text of at least 16px. Allow dialogs to scroll on short screens and keep the save bar clear of fields.

## Memory evaluation

Before changing memory types, ranking, relation expansion, injection, or temporal rules, update the [evaluation fixtures](apps/server/tests/eval/testdata/), smoke test expectations, and regression tests. The repository gold set, LOCOMO, and LongMemEval must use the production retrieval path. Maintain the [evaluation methodology](apps/server/tests/eval/README.md) alongside the code and keep orchestration in `scripts/eval/`.

1. **Prevent leakage.** Ingest only the declared original sources. Planning, retrieval, evidence selection, and answering may use only the current question and authorized memories. Map sources to temporary opaque IDs per request. Only the frozen scorer may see reference answers. Use annotated evidence only for post-run diagnostics. Never feed categories, prior judgments, or sample IDs to models or use them for routing. Never write rules, derive queries, fabricate memories, or cache answers specific to a question, person, or dataset.
2. **Freeze first.** Use offline failure sets only to diagnose problems. By default, screen a random sample of at least 200 questions stratified by category. Freeze the plan, hashes of the baseline and its same-code rerun, candidate fingerprints, dependencies for individual and combined changes, modalities, models, scoring protocol, and call and token budgets. Prefer reusing snapshots. Do not rerun the full suite by default. Never inspect the sealed holdout during tuning.
3. **Keep every pair.** First verify complete ingestion of the original text and that vector retrieval can recall it. Run the entire frozen sample and count failures and execution errors in the denominator. Never retry selectively, drop questions, change answers, or selectively rejudge results. Preserve per-question flips, group results, long-tail results, stable questions, score breakdowns, and actual usage. Budget changes require a separate plan.
4. **Control variables.** For reader comparisons, use `frozen_reader_comparison` to pin both prompt hashes and preserve the context and source mapping verbatim. For layout comparisons, use `same_selected_records` to verify the complete records, mappings, and final inputs. Leave nothing blank and do not expand the context window. Distinguish observations from interpretations. Calculations are allowed. Inventing facts is prohibited.
5. **Report separately.** Distinguish retrieval from answering, text-only runs from runs with images or image descriptions, and development sets from unseen sets. Use empty memory, full text, and oracle inputs only as separate diagnostics. For external reassessments, retain the original strict scores and list protocol and model differences separately.
6. **Preserve candidates.** Integrate validated improvements directly into the single production path without quality toggles. Compare against frozen code and data. Unless the user explicitly requests it, never delete or revert a candidate because it regresses, shows no gain, or fails acceptance. Preserve changes, snapshots, and failure evidence. Report gains, regressions, and outstanding checks separately for individual and combined changes.

### Baseline replacement

Run the [offline LOCOMO acceptance check](scripts/eval/check-locomo-candidate.sh) before replacing a baseline. Set `REPORTS` to a JSON file listing report paths. Use absolute paths and a fresh output directory. Use an acceptance record for replacement only if it matches the code and reports and has `replacement_eligible=true`. Use `screen` and direct diffs only for diagnostics.

```sh
MEMSTATION_ENFORCE_BENCHMARKS=true bash scripts/eval/check-locomo-candidate.sh \
  --plan "$PLAN" --plan-sha256 "$PLAN_SHA256" --candidate-reports "$REPORTS" --out "$NEW_DIR"
```

- Both replacement modes require at least 200 questions and at least 15 per category. The regression rate among previously correct answers must not significantly exceed repeat-run noise. No category may show a significant net regression. Use individual question flips only for diagnostics. Missing questions, execution errors, incomplete ingestion, protocol mismatches, or budget overruns automatically fail acceptance.
- `replacement` requires an exact two-sided McNemar test with `p < 0.05` and a net gain greater than the net variation between baseline runs. `cost_reduction` requires fewer reader input tokens. Any net loss must be statistically insignificant and no greater than the variation between baseline runs.
- For [LongMemEval](apps/server/tests/eval/EXTERNAL-MEMORY.md#check-paired-longmemeval-results), use `memstation eval longmemeval-guard` to check complete annotations, input fingerprints, groups, the long tail, and stable questions. Report flips on identical inputs separately.

## Verification and commits

Run the checks relevant to your changes from the repository root. See the [CI workflow](.github/workflows/ci.yml) for automated coverage and the [verification guide](docs/guides/ci.md) for environment setup and manual regression tests.

| Change | Checks |
| --- | --- |
| Rust | `bash scripts/ci/rust/format.sh --check`, `bash scripts/ci/rust/lint.sh`, `(cd apps/server && cargo test --workspace --locked)` |
| Protocols and storage | `pnpm test:contract`, `bash scripts/ops/check-atlas-migrations.sh`, `bash scripts/ci/integration/check-storage.sh` |
| Manager | `pnpm lint`, `pnpm test`, `pnpm --dir apps/manager build`, `pnpm test:e2e:manager` |
| Reliability | `pnpm test:recovery`, `pnpm test:backup:dry-run`. See `scripts/ops/` for full recovery drills. |

- Give Atlas and storage tests separate empty PostgreSQL databases with pgvector and provide a dedicated Redis instance. Never connect to an existing deployment. Add Vitest tests, coverage, and Playwright desktop and mobile regressions for new Manager modules.
- Do not weaken gates for correctness, generated artifact consistency, coverage, or recovery drills. Diagnostic uploads may fail without blocking checks. Retain diagnostics only briefly. Default CI and nightly runs skip benchmarks and check only model-free evaluation contracts. If scheduled regressions resume, skip a drill only when the previous run succeeded on the same branch and commit. Keep the option to force a manual run.
- Retain OTel, OTLP, structured logs, `/health/live`, and `/health/ready`. P95 targets are `<150ms` for non-streaming overhead, `<250ms` each for streaming first-byte overhead and retrieval, `<60s` for summarization, and `<120s` for analysis. Clear backlogs within 15 minutes.
- Group commits by topic and keep the existing signing configuration. Format subjects as `type: message` with a lowercase English prefix and one space after the colon. Run the pre-release checks in the [contributing guide](CONTRIBUTING.md) and report the actual verification scope and any failed checks.
