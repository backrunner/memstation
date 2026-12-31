# Architecture and capabilities

[← README](../../README.md) · [Engineering guidelines](../../AGENTS.md)

MemStation's core business logic lives in `apps/server`. Manager deploys independently and accesses data through the server's administrative APIs.

## Supported capabilities

### Gateway

- `POST /v1/chat/completions`
- `POST /v1/responses`
- `POST /v1/messages`
- `GET /v1/models`
- gRPC `GatewayService.ListModels`
- gRPC `GatewayService.Complete`
- SSE stream forwarding and proxying for non-streaming requests
- API key authentication, rate limiting, usage tracking and provider routing

### Memory

- **Asynchronous writes** follow `conversation.finalize -> summary.generate -> embedding.generate -> analysis.extract -> keymemory.reconcile`.
- **Memory types** include Summary, Keyword, Impression, Fact and Key Memory. Generic `memory_items` store `event/task/procedure/artifact/entity/agent_action` records.
- **Graph storage** uses `MemoryNode + MemoryRelation + MemoryEmbedding`.
- **Generations** isolate rebuilds in an inactive generation that an operator can explicitly activate or discard. After activation, the service keeps the current and previous generations and reclaims older graph and vector data. By default it also keeps the three most recent unreferenced versions of each conversation source snapshot.
- **Write consistency** requires a transactional outbox for dependent work after manual edits and Key Memory writes. Compare-and-swap checks on `embedding_revision` prevent stale jobs from overwriting newer vectors. Online retrieval reads only ready nodes.
- **Key Memory reconciliation** currently copies qualifying validated facts into pending entries and then synchronizes the graph. The required LLM merge and an atomic check for intervening edits are missing from this worker path. See [Key Memory reconciliation](llm-memory.md#key-memory-reconciliation) for the effective key lists and write behavior.
- **Graph integrity** relies on PostgreSQL composite foreign keys and check constraints. Node references must stay within one user, and relation endpoints, types and weights must be valid. Indexes support traversal in both directions and HNSW approximate nearest-neighbor search for common embedding dimensions.
- **Entity consolidation** uses `entity_kind + normalized title` as the canonical identity for generic entities within a generation. The service merges aliases, mentions and evidence across conversations in that generation.
- **Conversation segmentation** stores user and assistant exchanges as segments and connects them with graph relations such as `follows_segment` and `summarized_into`.
- **Temporal features** include ranking by `importance * time_decay`, `activity_at`, `time_tier` and a temporal graph.
- **Retrieval** combines vector candidates, SQL hydration, one or two hops of relation expansion and hybrid Key Memory injection.
- **Context injection** organizes results into User Profile, Active Tasks, Relevant Procedures, Relevant Facts, Relevant Events, Relevant Agent Actions, Relevant Artifacts, Relevant Entities, Relevant Memories and Relevant Impressions. The context packer prioritizes sections in this order — Key Memory, Task, Procedure, Fact, Event, Agent Action, Artifact, Entity, Summary/Segment and Impression.
- **Fact writes** use the LLM to extract facts, semantic keys and categories from original sources. The service groups versions by `fact_key`, `lineage_group_id` and `revision_seq`. Supersession requires an explicit lineage anchor and a resolvable target. When a new fact supersedes an older one, the service updates the current head, `superseded_by_id` and the dedicated `supersedes` graph edge together.
- **Fact retrieval and management** collapse each lineage to its current head by default. Search, GraphQL, gRPC and Manager return lineage metadata including `lineage_path`, `superseded_alias_node_ids` and `revision_depth`.
- **Summary writes** use the LLM to generate summaries, topics, keywords and scores. Batches target 16 KiB, counting each UTF-8 message body plus 64 bytes. A complete message can exceed that target. The service splits oversized messages at UTF-8 boundaries to keep each serialized JSON input within 128 KiB. The LLM merges chunk summaries hierarchically without a rule-based fallback. See [LLM memory generation](llm-memory.md).
- Memory REST endpoints
  - `POST /api/v1/memory/search`
  - `GET /api/v1/memory/keys`
  - `PUT /api/v1/memory/keys/:key`
  - `DELETE /api/v1/memory/keys/:key`
- Memory gRPC methods
  - `MemoryService.Search`
  - `MemoryService.ListKeyMemories`
  - `MemoryService.UpsertKeyMemory`
  - `MemoryService.DeleteKeyMemory`

### Admin Plane

- GraphQL Query/Mutation
- Admin REST endpoints for overview, users, conversations, memory, config, providers, queues, tasks, cache and audit
- Admin and health gRPC methods including `HealthService.GetStatus`, `AdminService.Overview`, `AdminService.ListConversations`, `AdminService.GetConversation` and `AdminService.GetConversationMemory`
- Server-side login sessions keep the admin token out of browser storage.
- Manager defaults to a compact, light layout with neutral colors. Routine status and metadata appear as text. Exceptions get clear warnings, with few decorative indicators or repeated badges.
- Manager views and actions
  - Dashboard shows active conversations, memories, Key Memory, queue backlog, failed jobs, audit activity and trends.
  - Conversations offers a combined list across users, multiple filters, a timeline, usage, metadata, related memories and actions to requeue or rebuild.
  - Memory includes Workspace, Summary, Impression, Fact, Agent Memory and Key Memory collections and details. Operators can correct records manually and create, read, update and delete Key Memory entries.
  - Users / API Keys / Settings / memory generation rebuild
  - Token statistics cover time ranges, users, providers and conversations with high token usage.
  - Provider, Model and System settings support drafts, validation, drift detection, diagnostics and audit notices.
  - Health, Cache, Queues, Tasks and Audit require confirmation for dangerous actions.
  - Playground Chat / Memory Recall / Protocol Playground

### Eval / Ops

- Repository scripts for local, manual retrieval and ranking benchmarks
- LOCOMO adapter and external benchmark scripts
- Contract tests, Rust E2E and Manager Playwright E2E
- Worker backlog recovery smoke/nightly
- Backup / export / restore drill
- CI / nightly diagnostic artifacts use short-retention, best-effort uploads
- Single-host Docker Compose deployment baseline
- K8s baseline manifests
- OTel / OTLP / structured logging / health endpoints

## Manager design boundaries

- Manager is an independent frontend. The MemStation server owns the core business logic and exposes all administrative operations.
- Manager can save multiple targets and switch between MemStation instances. Each instance represents one runtime environment. A target exposes only a label, endpoint and admin token for the connection.
- Manager accepts pasted connection URIs of the form `memstation://host:port?key=...` or `memstations://...`. The `key=` value must be the server-generated Argon2id hash of the admin token. Never include the plaintext token.
- The default light, information-dense layout supports operations on desktop and mobile. Operational modules such as Cache have dedicated entries in the main navigation.
- Components share buttons, form controls, list spacing and self-hosted IBM Plex Sans. System groups fields into sections with jump links. Providers keeps actions in a consistent order. Memory details prioritize editing and provide direct links to related records. Raw fields and JSON expand on demand.
- Shared forms provide stable label associations, keyboard selection and error messages. Mobile navigation traps focus and closes on Escape. Touch-friendly menus expose target actions.
- Operators create Key Memory entries in a dialog. Lists show the content first and keep raw records collapsed. Save actions stay visible on long configuration pages. Audit filters retain input focus and prevent stale requests from overwriting newer results.
- Search and results take priority across screen sizes, with secondary filters available on demand. The Memory workspace avoids duplicate collection navigation and fetching counts for every collection. Failed searches preserve the input for an immediate retry.
- On phones, primary controls have 44px touch targets and text inputs use 16px type. System and Providers pin save actions to the bottom. Dialogs adapt to the available height on short screens, and tablet forms retain two columns. Regression tests cover task queue selection, races between filter requests and navigation focus in WebKit.
- Run `pnpm dev:portless` for local full-stack debugging with a hot-reloading MemStation server and Portless Manager. If the backend is already running separately, `pnpm dev:manager:portless` starts only the Manager proxy.


## Graph retrieval and history

See [Graph memory](graph-memory.md) for bounded relation traversal, precise evidence, bitemporal fact snapshots and scoped, reversible entity aliases.
