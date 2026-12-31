<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="apps/manager/static/brand/memstation-dark.png" />
    <img src="apps/manager/static/brand/memstation.png" width="96" height="96" alt="MemStation" />
  </picture>
  <h1>MemStation</h1>
  <p><strong>A gateway for your models. A home for your memory.</strong></p>
  <p>Self-hosted AI gateway, long-term memory and a dashboard to inspect it all.</p>
  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-28634f" alt="Apache 2.0" /></a>
    <a href="https://github.com/backrunner/memstation/actions/workflows/ci.yml"><img src="https://github.com/backrunner/memstation/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="apps/server/Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.100.0-DEA584" alt="Rust 1.100.0" /></a>
    <a href="apps/manager/package.json"><img src="https://img.shields.io/badge/Svelte-5-FF3E00" alt="Svelte 5" /></a>
  </p>
  <p><a href="#quick-start">Quick start</a> &nbsp; <a href="#how-memory-works">Memory lifecycle</a> &nbsp; <a href="#documentation">Documentation</a> &nbsp; <a href="CONTRIBUTING.md">Contribute</a></p>
</div>

MemStation connects AI clients to model providers and carries useful context from
one conversation to the next. Keep the conversations, inspect what became a memory,
correct it when needed, and control how it is recalled.

**Current scope:** single-instance self-hosting with Personal, group and project
workspaces. Independent event ingestion, scoped Agent credentials, private audiences
and source deletion are available through the [memory service contract](docs/contracts/memory-service.md).
Actual Mimic integration, organizations, billing and production-scale performance
validation remain separate delivery gates.

<a href="docs/assets/manager-preview.png"><img src="docs/assets/manager-preview.png" alt="Manager dashboard with conversation activity, memory counts, queues and audit history" width="1440" /></a>
<p align="center"><sub>Current Manager UI, captured from synthetic repository fixtures.</sub></p>

## Why MemStation

| Capability | What you get |
| --- | --- |
| **One client endpoint** | OpenAI Chat Completions, Responses and Anthropic Messages, with streaming and non-streaming requests. Route to OpenAI-compatible providers, Anthropic or Gemini. |
| **Memory with evidence** | LLM-generated summaries, facts, impressions and Key Memory, plus events, tasks, procedures, artifacts and entities. Preserve source references and fact history. |
| **Configurable recall** | Vector candidates, bounded graph expansion and semantic relevance × importance × time decay. Inject context or expose memory tools. |
| **Human control** | Browse conversations, edit memories, inspect relations, manage Agents, configure models, track usage and retry background jobs. |
| **Your infrastructure** | PostgreSQL with pgvector, Redis, encrypted provider credentials, hashed API keys, transactional outbox, retryable workers and OTel/OTLP telemetry. |

Use hosted models, an OpenAI-compatible local endpoint such as Ollama, or a mixture
of cloud text generation and local embeddings. Models are configurable; **summary,
analysis and embedding models must be configured** for automatic memory generation.
Model failures retry instead of producing rule-based semantic memories.

<details>
<summary><strong>Explore workspace memory on desktop and mobile</strong></summary>

Browse, filter and correct records within the selected workspace.

<img src="docs/assets/manager-memory.png" alt="Personal workspace memory browser with typed records, evidence links and filters" width="1440" />

<img src="docs/assets/manager-mobile.png" alt="The same workspace memory browser at a 390 pixel mobile viewport" width="320" />

Screenshots use synthetic fixtures, not private conversations. [Reproduce them locally](docs/assets/README.md).

</details>

## How memory works

```mermaid
flowchart LR
  Client[AI clients and Agents] --> Gateway[Protocol gateway]
  Gateway --> Models[Configured model providers]
  Gateway <--> Recall[Recall and injection]
  Gateway --> Conversations[Conversations and outbox]
  Conversations --> Workers[Scheduler and workers]
  Workers --> Memories[Validated memories and evidence]
  Recall <--> Memories
  Memories <--> DB[(PostgreSQL and pgvector)]
  Workers <--> Redis[(Redis)]
  Manager[Manager] --> Admin[REST / GraphQL / gRPC]
  Admin --> Conversations
  Admin --> Memories
```

1. The gateway normalizes requests, recalls context and persists conversations and usage.
   Integrations can also submit [observed events](docs/contracts/memory-service.md)
   with a speaker, time and source revision. An acceptance receipt records the write.
2. Closing a window queues the same Worker processing used by the gateway.
   Raw segments retain their exact message ranges. The configured policy determines
   which additional summaries, facts, impressions or entity mentions to extract.
   [Long conversations](docs/architecture/llm-memory.md#long-context) are summarized
   in order, with additional merge passes when needed. Quotes still point to
   byte ranges in the original message text.
3. The indexed position advances once every earlier event in the stream has
   finished processing. Rebuilding checks the source and node revisions again
   before switching the active index. See [window processing](docs/architecture/memory-processing.md#observed-windows).
4. Later requests retrieve memories within their authorized scope. A leading
   summary can help rank a [corroborated fact](docs/architecture/graph-memory.md#summary-support).
   The gateway can keep verified replies, follow-up choices and dated reports
   with their original context within the prompt budget. Consecutive messages
   with the same timestamp can share a [time label](docs/architecture/memory-processing.md#shared-time-labels)
   and list each speaker once with their exact message positions. If one
   timestamp covers the entire visible segment, its label also gives the
   segment range. Each message keeps its original source. The gateway can
   use [remaining space](docs/architecture/memory-processing.md#additional-user-excerpts)
   for more matching user statements, even after adding linked originals.
   Both sections use the same conversation labels. When several quotes
   share a timestamp, the gateway can use the saved space for missing
   user statements from the same source without dropping earlier evidence.
   User excerpts show a session date only when a message in the group
   lacks its own timestamp. This keeps the dates of imported conversations
   separate from the dates of the original statements.
   The [storage checks](docs/guides/ci.md#storage-contracts)
   cover both source visibility and follow-up reads. Manager exposes the source,
   history and editing controls.

Run both the scheduler and workers for queue recovery. Each Redis delivery has
a 20-second heartbeat. The scheduler reclaims deliveries after 120 seconds
without a heartbeat and applies the normal retry budget. A task may run again
after a crash, so handlers must keep side effects idempotent. See the
[storage checks](docs/guides/ci.md#storage-contracts) for a local verification procedure.

The pure-Rust server ships as one binary with `serve`, `worker`, `scheduler`, `migrate`,
`seed`, `extractor`, `reranker`, and `eval` roles — with zero Go or Python runtime dependencies. SvelteKit Manager runs separately with encrypted server-side sessions.
See [architecture](docs/architecture/overview.md), [LLM generation](docs/architecture/llm-memory.md) and
[graph memory](docs/architecture/graph-memory.md) for details and current limits.

[Context selection](docs/architecture/memory-processing.md) preserves `KeyMemory`,
provenance-grounded complementary derived memories and verbatim source segments
within the configured token budget. The gateway checks each citation against
the message it names in the same conversation revision. A matching phrase
in another turn cannot hide a fact. It fills spare space with attributed
user turns. When whole exchanges compete for space, it can omit a long reply
only if another retained exchange contains that exact reply. It keeps the
leading segment intact and checks both the rendered bytes and the estimated
tokens against the first layout.

With source access, a selected summary or fact can also lead to a direct
match in a verified original. The gateway batches these reads. It adds an
excerpt only if later messages in that source window can also be shown. See
[the source checks and cost limits](docs/architecture/memory-processing.md#linked-originals).

Each injection resolves one generation and shares the query embedding and
entity lookup across its searches. Each search still applies its own type
filters and limits. Conversation expansion and fact revision lookup run in
batches. Fact scores follow verified revisions of the same key, subject and
applicability. When several passes select dated user messages from the same
conversation, the gateway can [restore their original order](docs/architecture/memory-processing.md#restoring-order-across-excerpt-groups)
and use the space saved by a shared timestamp for additional verified quotes.
The [evaluation guide](apps/server/tests/eval/README.md#observed-history-replay)
describes how to measure evidence gained, replies omitted and reader cost.

PostgreSQL filters vector candidates by scope, dimension and ready revision.
It checks for visible nodes of the requested types first and skips the
embedding query when there are none.
If the approximate scan returns fewer than requested, the [vector search](docs/architecture/reranking.md#vector-candidates)
checks the same eligible rows by exact distance in the same snapshot.

Memory-quality candidates use a [manual, offline acceptance check](apps/server/tests/eval/README.md#candidate-acceptance-before-replacement)
with a frozen cohort, per-case regression protection and explicit token budgets.
Benchmark runs remain outside default CI; passing a development cohort does not
establish accuracy on unseen conversations.
[Reader-only replay and empty-memory diagnostics](apps/server/tests/eval/README.md#reader-only-frozen-evidence-comparison)
keep prompt changes separate from retrieval improvements and preserve original grades.
The [LongMemEval preflight and guard](apps/server/tests/eval/EXTERNAL-MEMORY.md#check-paired-longmemeval-results)
estimate how many misses an input edit could address before a model run, then
compare visible evidence with every annotated message and isolate score changes
on identical inputs.

## Quick start

For the development workflow, install Docker with Compose, Node.js **26.12.1** and
pnpm **12.15.0**. The devcontainer supplies Rust **1.100.0**.

```bash
git clone https://github.com/backrunner/memstation.git
cd memstation
pnpm install --frozen-lockfile
pnpm dev
```

1. Open **http://127.0.0.1:5173** and connect to **http://127.0.0.1:8080**.
2. The devcontainer's local admin token is `memstation-local-admin-token`, unless
   overridden with `MEMSTATION_ADMIN_TOKEN`.
3. Configure provider credentials and chat, summary, analysis and embedding models.
   Seed or create a user and a MemStation API key.
4. Start `worker` and `scheduler` when testing automatic memories. `pnpm dev`
   starts infrastructure, migrations, `serve` and Manager; it does not start workers.

**Want the whole stack, including workers?** Follow the
[non-destructive Compose startup](deploy/compose/DEVELOPMENT.md#start-a-full-local-stack).
For Apple Container or local HTTPS, see [local debugging](docs/guides/local-debugging.md).
Development defaults are for loopback access. Configure unique secrets, TLS, secure
cookies and CORS before exposing an instance; see [security](SECURITY.md).

## Connect a client

Use `http://127.0.0.1:8080/v1` as the OpenAI-compatible base URL. Authenticate with a
**MemStation API key**, not a provider credential. Use a model configured on your instance:

```bash
export MEMSTATION_API_KEY='your-memstation-api-key'
export MEMSTATION_MODEL='your-configured-model'

curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $MEMSTATION_API_KEY" \
  -H 'Content-Type: application/json' \
  -d "{\"model\":\"$MEMSTATION_MODEL\",\"messages\":[{\"role\":\"user\",\"content\":\"Remember that I prefer concise answers.\"}]}"
```

For DeepSeek through Ollama, configure an OpenAI-compatible upstream and
keep the full model tag, including its revision. Set `reasoning_effort`
on Chat requests when the model supports it. See
[reasoning controls and cache usage](docs/contracts/openai-reasoning.md)
for Responses, native DeepSeek Chat and tool calls.

| Interface | Entry points |
| --- | --- |
| Gateway | `/v1/chat/completions`, `/v1/responses`, `/v1/messages`, `/v1/models` |
| Memory REST | `/api/v1/memory/search`, `/api/v1/memory/keys` |
| Management | Admin REST and GraphQL Query/Mutation |
| gRPC | Gateway, Memory, Admin and Health; [protobuf definitions](apps/server/schemas/proto/memstation/v1/api.proto) |
| Health | `/health/live`, `/health/ready` |

## Documentation

| Start here | Reference |
| --- | --- |
| Develop and contribute | [Quick start](docs/guides/quickstart.md), [local workflows](docs/guides/local-debugging.md), [contribution guide](CONTRIBUTING.md), [engineering specification](AGENTS.md) |
| Configure Manager | [Service connections, sessions and network policy](docs/manager/connections.md), [components](docs/manager/components.md) |
| Understand memory | [Architecture](docs/architecture/overview.md), [LLM generation](docs/architecture/llm-memory.md), [graph and fact history](docs/architecture/graph-memory.md), [reranking](docs/architecture/reranking.md) |
| Workspaces and Agents | [Memory service contract](docs/contracts/memory-service.md), [deployment and integration](docs/contracts/independent-memory-integration.md) |
| Verify behavior | [CI and testing](docs/guides/ci.md), [retrieval evaluation](apps/server/tests/eval/README.md), [paired LongMemEval guard](apps/server/tests/eval/EXTERNAL-MEMORY.md) |
| Deploy and operate | [Compose](deploy/compose/DEVELOPMENT.md), [Kubernetes baseline](deploy/k8s), [Nginx](deploy/nginx), [telemetry](deploy/otel), [backup and restore](deploy/compose/BACKUP_RESTORE.md) |
| Open-source scope | [Publication policy and licensing boundaries](docs/guides/open-source.md), [third-party notices](THIRD_PARTY_NOTICES.md) |

Retrieval benchmarks are manual diagnostic runs, outside default CI/nightly gates.
Native golden data ships in the repository. Download external datasets separately.
The [observed-history replay](apps/server/tests/eval/README.md#observed-history-replay)
checks the original turns, indexing progress and selected evidence independently.
It requires an isolated service and uses a temporary scoped key per history.
Local fixtures with deterministic providers test the pipeline mechanics.
The [daily chat suite](apps/server/tests/eval/README.md#daily-chat-multilingual-suite)
checks evidence references within each history before sampling or calling a model.

Real-model quality and production-scale latency remain under evaluation. Report
retrieval, answer quality, judge protocol and failures separately; a small development
sample or deterministic fixture is not a competitive benchmark result. Use the
[evaluation guide](apps/server/tests/eval/README.md) to run reproducible checks.
Per-run reports, generated JSON and development archives stay in ignored local storage.

## Contribute

[Report a bug](https://github.com/backrunner/memstation/issues/new/choose), suggest an
improvement or send a focused pull request. Include reproducible steps and fixture
data; see [CONTRIBUTING.md](CONTRIBUTING.md). Report vulnerabilities
[privately](https://github.com/backrunner/memstation/security/advisories/new).

## License

[Apache License 2.0](LICENSE), with [NOTICE](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md). The license permits commercial use,
modification and redistribution under its terms and includes an express patent grant.
See the [official license text](https://www.apache.org/licenses/LICENSE-2.0).

Bundled fonts retain SIL OFL 1.1. Dependencies retain their own licenses. Model weights
and hosted model access are not included. External LOCOMO data is CC BY-NC 4.0 and
is neither bundled nor relicensed under Apache-2.0.

Repository organization: `apps/server` is organized into four architectural layers (`core`, `storage`, `inference`, `runtime`) across 11 Rust crates under `apps/server/crates/` plus `apps/server/schemas/` (`proto`, `graphql`); Manager components use shared UI/layout/content directories and business-specific directories. Development rules are in [AGENTS.md](AGENTS.md).
