# MemStation Quick Start

This guide explains how to start MemStation with `pnpm`, which settings you can change in Manager, and which settings must be ready before startup.

## 1. Develop the server and Manager together

Use this workflow when editing the Rust server and Manager pages. Install these prerequisites first.

- Docker
- Node.js `26.12.1+`
- pnpm `12.15.0`

Install the dependencies from the repository root.

```bash
pnpm install
```

Start the development environment.

```bash
pnpm dev
```

This command starts the `workspace` devcontainer along with `postgres` and `redis`. The devcontainer and Compose defaults supply the local ports and environment variables, including `DATABASE_URL`, `REDIS_URL`, `MEMSTATION_ADMIN_TOKEN`, and `MEMSTATION_MASTER_KEY`. You can start development without configuring these manually.

Inside the devcontainer, the command runs `memstation migrate`, starts the backend watcher, and launches the Manager development server. The watcher recompiles and restarts the server when Rust code changes.

| Service | Local address |
| --- | --- |
| Server | `http://127.0.0.1:8080` |
| Manager development server | `http://127.0.0.1:5173` |
| PostgreSQL | `127.0.0.1:5432` |
| Redis | `127.0.0.1:6379` |

The development environment uses these default credentials.

- `MEMSTATION_ADMIN_TOKEN=memstation-local-admin-token`
- `MEMSTATION_MASTER_KEY=memstation-local-master-key`

For proxy access, use the Bootstrap agent credentials that `memstation seed` displays once, or explicitly create an Agent in Manager and issue a key for it.

By default, `pnpm dev` runs only the server and Manager in development mode. Use the [full local stack](#2-run-the-full-local-stack) when testing asynchronous memory processing, queue recovery, or end-to-end operations that need the `worker` and `scheduler`.

## 2. Run the full local stack

**This reset deletes the local PostgreSQL and Redis development volumes.** To keep existing data, follow the [Compose startup guide](../../deploy/compose/DEVELOPMENT.md#start-a-full-local-stack).

Before deleting data, the reset script checks that the Compose environment provides `MEMSTATION_MEMORY_PROCESSING_TOKEN`, `MEMSTATION_MEMORY_PROCESSING_MODEL`, and `MEMSTATION_MEMORY_PROCESSING_REVISION`. For a fresh local setup, run the following from the repository root. The subshell exports the pinned model and revision and generates a local extractor token with OpenSSL.

```bash
(
  . scripts/dev/local/extractor.env
  export MEMSTATION_MEMORY_PROCESSING_MODEL MEMSTATION_MEMORY_PROCESSING_REVISION
  export MEMSTATION_MEMORY_PROCESSING_TOKEN="$(openssl rand -hex 32)"
  pnpm dev:reset
)
```

If you already supply all three settings through the shell or your Compose environment file, run `pnpm dev:reset` directly.

The command clears the volumes, reruns migrations and seeding, then starts the extractor, server, worker, scheduler, and Manager. On the first run, the script creates `.env.memstation-dev` with random local credentials if the file is missing. Subsequent runs reuse the admin token in that file. Sign in with its `MEMSTATION_ADMIN_TOKEN`.

| Service | Local address |
| --- | --- |
| Server | `http://127.0.0.1:8080` |
| Manager | `http://127.0.0.1:4173` |

For frontend development with hot reload, use the [development workflow](#1-develop-the-server-and-manager-together).

## 3. Other startup commands

To start only the devcontainer, run this command.

```bash
pnpm dev:container
```

If you are already inside the devcontainer, start the server and Manager together from there.

```bash
pnpm dev:workspace
```

To run only the backend watcher, use the server command.

```bash
pnpm dev:server
```

## 4. Configure runtime settings in Manager

Manager lets you change most runtime settings. The main controls are under `Settings / Providers`, `Settings / Models`, and `Settings / System`.

| Area | Settings |
| --- | --- |
| Upstream providers | `base URL`, `API key`, `default provider` |
| Models | `chat / summary / analysis / embedding model` |
| Tools and memory | `tool_write_enabled`, `max_injection_tokens` |
| Timeouts and thresholds | `conversation timeout`, `provider timeout`, `message threshold`, `token threshold` |
| Limits and caching | `rate limit`, `cache TTL` |
| Browser access | `cors_allowed_origins`, `session_cookie_cross_site` |

For some runtime fields, Manager also shows whether a change takes effect immediately or requires a restart.

## 5. Devcontainer defaults

The development scripts supply the following settings automatically when you start the devcontainer.

```bash
pnpm dev
```

- `DATABASE_URL=postgres://memstation:memstation_dev@postgres:5432/memstation?sslmode=disable`
- `REDIS_URL=redis://redis:6379/0`
- `MEMSTATION_PORT=8080`
- `MEMSTATION_GRPC_PORT=9090`
- `VECTOR_STORE_BACKEND=pgvector`
- `MEMSTATION_ADMIN_TOKEN=memstation-local-admin-token`
- `MEMSTATION_MASTER_KEY=memstation-local-master-key`
- `MEMSTATION_CORS_ALLOWED_ORIGINS=http://127.0.0.1:5173,http://localhost:5173`
- `MEMSTATION_SESSION_COOKIE_SECURE=false`
- `MEMSTATION_SESSION_COOKIE_CROSS_SITE=false`

For a proxy key, use the Bootstrap agent credentials shown once by `memstation seed`, or explicitly create an Agent in Manager and issue a key.

With `pnpm dev`, you typically only need to supply the provider API key and base URL in Manager, choose the chat, summary, analysis, and embedding models, and set the default provider and any other runtime options.

## 6. Settings required before startup

Infrastructure and bootstrap settings must be available before Manager starts. The `pnpm dev` scripts supply them in devcontainer mode. Configure them explicitly for manual runs, CI, production deployments, or custom container orchestration.

| Setting | Purpose |
| --- | --- |
| `DATABASE_URL`, `REDIS_URL` | The server must connect to both the database and Redis to start. |
| `MEMSTATION_ADMIN_TOKEN` | Manager uses this token for sign-in. |
| `MEMSTATION_MASTER_KEY` | The server uses this key to encrypt stored upstream credentials. |
| `MEMSTATION_PORT`, `MEMSTATION_GRPC_PORT` | The server binds its HTTP and gRPC ports at startup. |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `MEMSTATION_LOG_LEVEL` | Telemetry and logging are configured at startup. |

Memory processing requires an extractor service. The bundled `memstation extractor` uses ONNX Runtime from Rust and requires neither Python nor `uv`. The development commands (`pnpm dev`, `pnpm dev:server`, `pnpm dev:portless`, and `pnpm dev:apple`) and the evaluation command (`scripts/eval/stack.sh up`) start the full extractor service automatically. The default weights are pinned in `scripts/dev/local/extractor.env`.

For production, set `MEMSTATION_MEMORY_PROCESSING_ENDPOINT`, `MEMSTATION_MEMORY_PROCESSING_TOKEN`, `MEMSTATION_MEMORY_PROCESSING_MODEL`, and a pinned `MEMSTATION_MEMORY_PROCESSING_REVISION`. Startup fails if any of these are missing. See the [memory processing guide](../architecture/memory-processing.md) for details.

## 7. Recommended workflow

For frontend changes, gateway API work, or service logic, start the development environment.

```bash
pnpm dev
```

To verify the full asynchronous pipeline, worker, scheduler, and seed data, supply the [required Compose settings](#2-run-the-full-local-stack) and reset the stack. This deletes local development data.

```bash
pnpm dev:reset
```

After startup, sign in to Manager and configure the runtime in this order.

1. Configure `Settings / Providers`.
2. Set up `Settings / Models`.
3. Check `Settings / System` to see which changes apply immediately and which require a restart.

## 8. Minimal setup

```bash
pnpm install
pnpm dev
```

Open `http://127.0.0.1:5173` and complete the setup.

1. Sign in with `memstation-local-admin-token`.
2. In `Settings / Providers`, enter the `API key` for OpenAI, Anthropic, or Gemini.
3. In `Settings / Models`, enter the model names.
4. In `Settings / System`, select the default provider.
5. Start debugging.

If you need the full asynchronous pipeline, supply the [required Compose settings](#2-run-the-full-local-stack) and reset the stack. This deletes local development data.

```bash
pnpm dev:reset
```
