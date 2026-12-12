#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
: "${MEMSTATION_TEST_DATABASE_URL:?Use a dedicated PostgreSQL test database.}"
: "${MEMSTATION_TEST_REDIS_URL:?Use a dedicated Redis test database.}"
OUT_DIR=${MEMSTATION_INTEGRATION_ARTIFACT_DIR:-"$ROOT_DIR/.artifacts/independent-memory"}
mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)
cd "$ROOT_DIR/apps/server"
cargo test --workspace --locked >"$OUT_DIR/contracts.log"
bash "$ROOT_DIR/scripts/ci/integration/check-storage.sh" >>"$OUT_DIR/contracts.log"
printf '{"status":"passed","runtime":"rust","evidence":"contracts.log"}\n' >"$OUT_DIR/report.json"
