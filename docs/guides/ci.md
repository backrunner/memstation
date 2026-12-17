# CI and reliability checks

[← README](../../README.md)

The [CI workflow](../../.github/workflows/ci.yml) runs on pushes, pull requests and manual
`workflow_dispatch`. It checks migrations, Rust formatting and Clippy, backend
tests, live storage contracts, pnpm lint and tests, and the Manager production
build. No provider credentials are required. Browser E2E, recovery drills and
real-model benchmarks are separate manual diagnostics.

## Reproduce the checks

Use pnpm 12.15.0, Rust 1.100.0 and Node.js 26.12.1, matching the workflow. Start with:

```bash
pnpm install --frozen-lockfile
bash scripts/ci/rust/format.sh --check
pnpm lint
pnpm test
pnpm --dir apps/manager build
pnpm --dir apps/manager test:e2e:install
pnpm test:e2e:manager
bash scripts/ci/test/run-contract-tests.sh
bash scripts/ci/test/check-coverage.sh
bash scripts/ops/run-worker-recovery-smoke.sh
bash scripts/ops/run-backup-restore-drill.sh --dry-run
```

Rust formatting and linting use `scripts/ci/rust/format.sh` (`cargo fmt`) and `scripts/ci/rust/lint.sh` (`cargo clippy --workspace --all-targets -- -D warnings`). Protobuf gRPC bindings are generated during `cargo build` via `tonic-prost-build` and `protoc-bin-vendored`.

## Storage contracts

Use **two disposable PostgreSQL databases with pgvector available** and a
dedicated Redis test instance. The commands write data and require permission to
create a database. Never point them at an existing MemStation deployment.

```bash
export DATABASE_URL='postgres://postgres:postgres@127.0.0.1:5432/postgres?sslmode=disable'
bash scripts/ops/check-atlas-migrations.sh
atlas migrate apply --dir file://apps/server/migrations --url "$DATABASE_URL"
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -c 'CREATE DATABASE memstation_contract'
export MEMSTATION_TEST_DATABASE_URL='postgres://postgres:postgres@127.0.0.1:5432/memstation_contract?sslmode=disable'
export MEMSTATION_TEST_REDIS_URL='redis://127.0.0.1:6379/13'
(cd apps/server && cargo test --workspace --locked)
bash scripts/ci/integration/check-storage.sh
```

Atlas runs lint, dry-run and apply on the first database. The Rust migrator
uses the second database to check simultaneous startup and idempotent reruns.
The storage script explicitly runs the ignored PostgreSQL and Redis tests.
These cover conversation and usage transactions, source revisions, candidate
approval, lexical and vector retrieval, and recovery after a lost delivery.
The lexical cases check exact unit weights and confirm that restricted
postings cannot change visible scores or displace a match at the result limit.
The graph cases check both endpoints before the edge limit. A private or
invalidated node must not displace a visible neighbor or enable a second hop.
The Redis test simulates lease expiry by backdating a test job.

Current coverage gates are **55% server** for the selected business packages and
**20% Manager**. Use the coverage script for the exact package selection. Retrieval
and ranking benchmarks are explicit local/manual evaluation jobs, outside default
CI gates; see the [evaluation guide](../../apps/server/tests/eval/README.md).

## Reliability drills

The worker backlog recovery drill and the PostgreSQL/Redis backup-and-restore
drill run on demand:

```bash
bash scripts/ops/run-worker-recovery-nightly.sh
bash scripts/ops/run-backup-restore-drill.sh
```

The backup drill requires Docker Compose, creates isolated source/restore projects,
and removes its temporary stacks afterward. It verifies database table counts and
Redis markers. See the [backup guide](../../deploy/compose/BACKUP_RESTORE.md).

## Browser dependency downloads

The browser-install step uses Ubuntu's official archive in the hosted runner's
main mirror list, with a 30-second HTTP/HTTPS idle timeout, two APT retries and a
15-minute step limit. This avoids indefinite downloads from an unhealthy regional
mirror while retaining Ubuntu package signature verification. Chromium and WebKit
and all Manager E2E cases remain required; download failure fails the job.
