# CI and reliability checks

[← README](../../README.md)

The [CI workflow](../../.github/workflows/ci.yml) runs on pushes, pull requests and manual
`workflow_dispatch`. Correctness gates remain blocking; diagnostic uploads are
best-effort with three-day retention. No provider credentials are required.
The Manager production build is a blocking step alongside lint, unit tests and browser
E2E. Real-model benchmarks remain separate manual diagnostics.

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

Migration checks require **a disposable, empty PostgreSQL database with pgvector available**.
Never point these commands at an existing MemStation instance. CI uses its isolated PostgreSQL service:

```bash
export DATABASE_URL='postgres://postgres:postgres@127.0.0.1:5432/postgres?sslmode=disable'
# Use this URL only for a disposable database created for these checks.
bash scripts/ops/check-atlas-migrations.sh
export MEMSTATION_TEST_DATABASE_URL="$DATABASE_URL"
(cd apps/server && cargo test --workspace)
```

`scripts/ops/check-atlas-migrations.sh` validates the ordered SQL migrations in `apps/server/migrations/` and applies them via `memstation migrate`. The workflow applies all migrations before running Rust tests with `MEMSTATION_TEST_DATABASE_URL`, so PostgreSQL graph, vector and generation regressions execute instead of silently skipping.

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
