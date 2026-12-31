# Debug MemStation locally

This guide covers common development workflows. Run all commands from the repository root.

## 1. Choose how to start the stack

### Apple Container on Apple Silicon

Install Apple Container `1.0.0+`, Node.js `26.12.1+`, and pnpm `12.15.0`. Then run the development stack.

```bash
pnpm dev:apple
```

This starts PostgreSQL, Redis, the workspace container, and the server and Manager with hot reload.

```text
Manager       http://127.0.0.1:5173
HTTP / API    http://127.0.0.1:8080
gRPC          127.0.0.1:9090
PostgreSQL    127.0.0.1:5432
Redis         127.0.0.1:6379
```

Choose whether to stop the stack or reset it completely.

```bash
pnpm dev:apple:stop   # Keep PostgreSQL and Redis data
pnpm dev:apple:reset  # Delete containers, the network, and development data
```

### Docker devcontainer

Install Docker, Node.js `26.12.1+`, and pnpm `12.15.0`. Start the devcontainer with the following command.

```bash
pnpm dev
```

The ports match the Apple Container setup. For a stable local HTTPS address, run the portless variant.

```bash
pnpm dev:container:portless
```

Manager is then available at `https://memstation-manager.localhost`.

### Start all service roles together

Before resetting, supply `MEMSTATION_MEMORY_PROCESSING_TOKEN`, `MEMSTATION_MEMORY_PROCESSING_MODEL`, and `MEMSTATION_MEMORY_PROCESSING_REVISION` in the Compose environment. The [full stack setup](quickstart.md#2-run-the-full-local-stack) shows how to use the pinned development weights and generate a local extractor token.

**This command deletes local development data.** It reruns migrations and seeding, then starts the extractor, server, worker, scheduler, and Manager.

```bash
pnpm dev:reset
```

Open Manager at `http://127.0.0.1:4173`. This is the simplest way to check the full asynchronous memory pipeline when you can discard local data.

## 2. Sign in to Manager for the first time

Open Manager and sign in with the local admin token.

```text
memstation-local-admin-token
```

If you reset the stack with Compose, sign in with the `MEMSTATION_ADMIN_TOKEN` in `.env.memstation-dev`. The reset script generates random local credentials when it creates that file and reuses the existing admin token on subsequent runs.

Run `memstation seed` to create the Bootstrap agent and its credentials. The plaintext key appears only once. You can also create an Agent in Manager, select its workspace, and issue a key. Proxy requests require registered credentials.

In the Provider and Model settings, configure working Chat, Summary, and Analysis models and a deployment-wide Embedding model. Semantic memory generation uses only LLMs. If the Summary or Analysis model is missing or its call fails, the corresponding job fails and retries. The system never generates rule-based fallback memories. See [LLM memory generation](../architecture/llm-memory.md) for configuration and the scope of local Ollama testing. Never commit real secrets.

## 3. Check service health

```bash
curl -fsS http://127.0.0.1:8080/health/live
curl -fsS http://127.0.0.1:8080/health/ready
```

For a manual smoke test, follow these steps.

1. Start a conversation in Playground Chat.
2. In Conversations, verify that messages, usage, and provider metadata were saved.
3. Wait for asynchronous processing, then inspect Summary, Fact, Entity, and Key Memory in Memory.
4. Check job status in Tasks / Queues and review manual changes in Audit.

## 4. Debug the asynchronous memory pipeline

By default, `pnpm dev` and `pnpm dev:apple` run only the server and Manager with hot reload. Run the worker and scheduler alongside them to process outbox, embedding, analysis, and Key Memory jobs.

After Apple Container starts, run each command in a separate terminal.

```bash
container exec --interactive --workdir /workspace/memstation/apps/server \
  memstation-dev-workspace cargo run -p memstation-cli --bin memstation -- worker

container exec --interactive --workdir /workspace/memstation/apps/server \
  memstation-dev-workspace cargo run -p memstation-cli --bin memstation -- scheduler
```

For a running Docker devcontainer, run each of these commands in a separate terminal.

```bash
pnpm dlx @devcontainers/cli@0.85.0 exec --workspace-folder . \
  bash -lc 'cd /workspace/memstation/apps/server && cargo run -p memstation-cli --bin memstation -- worker'

pnpm dlx @devcontainers/cli@0.85.0 exec --workspace-folder . \
  bash -lc 'cd /workspace/memstation/apps/server && cargo run -p memstation-cli --bin memstation -- scheduler'
```

Changes to Rust server code automatically rebuild and restart `serve`. Restart the worker or scheduler manually after changing its code. Vite automatically reloads Svelte files.

## 5. Run common tests

Install the pinned dependencies first.

```bash
npm install --global pnpm@12.15.0
pnpm install --frozen-lockfile
```

Run these routine checks before committing.

```bash
bash ./scripts/ci/rust/format.sh --check
bash ./scripts/ci/rust/lint.sh
(cd apps/server && cargo test --workspace)
pnpm --filter @memstation/manager lint
pnpm --filter @memstation/manager test
pnpm --filter @memstation/manager build
```

Choose additional checks based on your changes.

| Check | Command |
|---|---|
| Protocol contracts | `pnpm test:contract` |
| Manager browser end-to-end tests | `pnpm test:e2e:manager` |
| Memory recall and ranking smoke test | `pnpm test:eval` |
| Performance smoke test | `pnpm test:perf` |
| Worker recovery smoke test | `pnpm test:recovery` |
| Backup and restore dry run | `pnpm test:backup:dry-run` |
| All routine checks | `pnpm test:all` |

If Playwright cannot find its browsers on the first run, install them.

```bash
pnpm --filter @memstation/manager test:e2e:install
```

Run LOCOMO separately with `pnpm test:eval:locomo`. It requires external network access and uses external data subject to licensing terms, so it is excluded from routine checks.

## 6. Update schemas and versioned migrations

After you change the protobuf definitions in `apps/server/schemas/proto/memstation/v1/api.proto`, `tonic-prost-build` regenerates the Rust gRPC code during `cargo build`. The GraphQL schema lives in `apps/server/schemas/graphql/` and is implemented with `async-graphql`. Make all database schema changes through versioned SQL migrations in `apps/server/migrations/`.

To verify migrations against an empty database, supply the [required Compose settings](#start-all-service-roles-together) and reset the development stack. **This deletes local development data.**

```bash
pnpm dev:reset
```

## 7. Troubleshooting

- If Manager returns `502`, verify that the server is running on `:8080` or check `MEMSTATION_MANAGER_DEV_PROXY_TARGET`.
- If conversations are saved but no memories appear, confirm that both the worker and scheduler are running and inspect Tasks / Queues.
- If provider requests fail, check the provider key, base URL, model mappings, and server terminal logs.
- If the `ready` check fails, check PostgreSQL and Redis first, then verify that migrations completed.
- If ports are busy, Apple Container supports port overrides such as `MEMSTATION_APPLE_HTTP_PORT`, `MEMSTATION_APPLE_GRPC_PORT`, and `MEMSTATION_APPLE_MANAGER_PORT`.
- If the pnpm version is wrong, run `npm install --global pnpm@12.15.0`. Avoid launching pnpm through older Corepack versions because they look for `pnpm.cjs`, which pnpm 12 removed.
- If you cannot determine the local state, save the current logs before stopping or resetting the relevant runtime. A reset deletes development data.
