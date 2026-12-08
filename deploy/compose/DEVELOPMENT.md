# Development Stack

MemStation keeps a resettable local Docker Compose stack for development.

## Start a full local stack

For a first run with Server, Manager, Worker and Scheduler, use the following from
the repository root. Docker with Compose and OpenSSL are required; Node.js and Rust
run in the build containers. This preserves existing volumes and applies pending
migrations. Back up an existing installation before upgrading its schema.

```bash
# Create local credentials once; do not overwrite them on later starts.
if [ ! -f .env.memstation-dev ]; then
  (umask 077
    printf 'MEMSTATION_ADMIN_TOKEN=%s\nMEMSTATION_MASTER_KEY=%s\nMEMSTATION_MANAGER_SESSION_KEY=%s\n' \
      "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" \
      > .env.memstation-dev
  )
fi

# Entity recall is always active. The stack defaults to the extractor weights pinned in
# scripts/dev/local/extractor.env; set these in .env.memstation-dev to use reviewed alternatives:
# MEMSTATION_MEMORY_PROCESSING_TOKEN, _MODEL, _REVISION
# Set your own TOKEN for anything other than a private local stack.

ms_compose() {
  docker compose --project-name memstation-local --env-file .env.memstation-dev \
    -f deploy/compose/docker-compose.yml "$@"
}

ms_compose build extractor memstation manager worker scheduler
ms_compose up -d --wait postgres redis
ms_compose run --rm memstation migrate
ms_compose run --rm memstation seed
ms_compose up -d extractor memstation worker scheduler manager
```

Open **http://127.0.0.1:4173**, select **Local**, and use the admin token stored in
`.env.memstation-dev`. Configure providers and chat, summary, analysis and embedding
models in Manager before testing automatic memory generation. An empty model
configuration does not generate substitute memories. `seed` creates a Bootstrap agent and displays its newly issued credential once.
Use that credential, or create an Agent in Manager and issue a workspace-bound key.

Use `ms_compose logs -f memstation worker scheduler` to inspect processing and
`ms_compose down` to stop without removing data. Do not add `--volumes` when data
should be preserved. This is a **local development stack**, not an internet-facing
production configuration; see [SECURITY.md](../../SECURITY.md).

Entity-assisted retrieval is always active and the extractor is a normal
Compose service. Set its token, model and immutable revision in the env file
before running the server commands above; see [memory processing](../../docs/architecture/memory-processing.md).
For a host-native Rust server, start the local encoder separately and set its
reachable `MEMSTATION_MEMORY_PROCESSING_ENDPOINT` as well. Startup rejects missing
configuration. Runtime query timeouts degrade the entity channel explicitly;
configured source-index failures retry after preserving original text.

## Development workflows

Devcontainer debug flow
- `pnpm dev`: starts the `workspace` devcontainer, applies server migrations inside the container, runs backend watch restart on `:8080`, and starts the manager Vite debug server on `:5173`.
- `pnpm dev:container`: only boots the devcontainer workspace plus PostgreSQL and Redis.
- `pnpm dev:container:portless`: runs the same in-container full-stack flow, then registers a Portless alias so the manager is available at `https://memstation-manager.localhost`.
- `pnpm dev:workspace`: runs the in-container full-stack debug command directly when you are already inside the devcontainer.
- In this flow, `DATABASE_URL`, `REDIS_URL`, `MEMSTATION_ADMIN_TOKEN`, `MEMSTATION_MASTER_KEY`, and local cookie defaults are injected automatically from the devcontainer Compose baseline so local debug stays close to zero-config.

Portless full-stack flow
- `pnpm dev:portless`: starts local PostgreSQL and Redis from Compose, applies server migrations, runs the MemStation server with source-watch hot restart on `:8080`, and starts the manager through Portless at `https://memstation-manager.localhost`.
- `pnpm dev:manager:portless`: starts only the Portless manager proxy. Use this when a backend is already running at `MEMSTATION_MANAGER_DEV_PROXY_TARGET`, which defaults to `http://127.0.0.1:8080`.
- `MEMSTATION_DEV_INFRA=0 pnpm dev:portless`: skips Docker infra startup and assumes PostgreSQL and Redis are already reachable through `DATABASE_URL` and `REDIS_URL`.
- `MEMSTATION_SKIP_DEV_MIGRATE=1 pnpm dev:portless`: skips the migration step for quick restarts.
- A `502 Bad Gateway` from `https://memstation-manager.localhost/manager/api/targets/...` usually means the manager proxy cannot reach the configured backend target.

Reset flow
- `./scripts/dev/local/reset-compose-stack.sh`: tears down the current stack, removes Postgres and Redis volumes, recreates the baseline database, runs `memstation migrate`, runs `memstation seed`, and starts server, worker, scheduler, and manager.
- `./scripts/dev/local/reset-compose-stack.sh --no-seed`: same reset flow without reseeding.
- `./scripts/dev/local/reset-compose-stack.sh --no-manager`: starts only server-side services after reset.
- `./scripts/dev/local/reset-compose-stack.sh --no-start`: resets storage and reapplies schema without starting the app services.

Local env file
- The reset script stores local development secrets in `.env.memstation-dev`.
- If `.env.memstation-dev` does not exist, the script generates a fresh admin token, master key, and Manager session encryption key automatically. Existing files receive a Manager key if the setting is absent. It checks the required extractor settings before deleting volumes; add the selected model, immutable revision and separate extractor token before rerunning.
- You can override the path with `MEMSTATION_ENV_FILE=/path/to/file ./scripts/dev/local/reset-compose-stack.sh`.

Services
- Devcontainer debug server: `http://127.0.0.1:8080`
- Devcontainer debug manager: `http://127.0.0.1:5173`
- Compose manager: `http://127.0.0.1:4173`
- PostgreSQL: `127.0.0.1:5432`
- Redis: `127.0.0.1:6379`

Manager sessions
- The production Compose Manager requires `MEMSTATION_MANAGER_SESSION_KEY` (64 hexadecimal characters) in the environment file. For manual Compose startup, generate it once with `openssl rand -hex 32` and keep it across restarts; do not reuse the server master key.
- Manager connects to `http://memstation:8080` inside Compose. Select the registered **Local** service in the UI; the browser no longer needs to reach that address directly.
- Redis DB 1 stores encrypted target sessions. Redis failure fails closed; development Vite without Manager Redis configuration uses memory and requires reconnecting after a restart.
- For a reverse proxy, set Manager `ORIGIN` to the external HTTPS origin. See [Manager connection configuration](../../docs/manager/connections.md) for target registration, network policy, migration and cookie settings.

Notes
- `deploy/compose/docker-compose.yml` keeps local-development defaults only. Rotate secrets before sharing or deploying.
- Empty `MEMSTATION_CORS_ALLOWED_ORIGINS` is intentional: the server reflects the incoming `Origin` for both manager/admin APIs and public APIs. Set a comma-separated whitelist to restrict browser callers.
- The reset flow is destructive for the selected Compose project because it removes the development Postgres and Redis volumes.
