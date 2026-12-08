#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
MANAGER_THRESHOLD=${MEMSTATION_MANAGER_COVERAGE_THRESHOLD:-20}

cd "$ROOT_DIR/apps/server"
if cargo llvm-cov --version >/dev/null 2>&1; then
  cargo llvm-cov --workspace --summary-only
else
  cargo test --workspace
fi

cd "$ROOT_DIR/apps/manager"
pnpm exec vitest run --coverage --reporter=dot
MANAGER_SUMMARY="$ROOT_DIR/apps/manager/coverage/coverage-summary.json"
if [[ -f "$MANAGER_SUMMARY" ]]; then
  MANAGER_TOTAL=$(node -e "const summary = require(process.argv[1]); console.log(summary.total.lines.pct);" "$MANAGER_SUMMARY")
else
  MANAGER_FINAL="$ROOT_DIR/apps/manager/coverage/coverage-final.json"
  if [[ ! -f "$MANAGER_FINAL" ]]; then
    echo "manager coverage summary not found at $MANAGER_SUMMARY or $MANAGER_FINAL" >&2
    exit 1
  fi
  MANAGER_TOTAL=$(node -e "const coverage = require(process.argv[1]); let total = 0; let covered = 0; for (const entry of Object.values(coverage)) { for (const count of Object.values(entry.s || {})) { total += 1; if (count > 0) covered += 1; } } console.log(total === 0 ? '0' : ((covered / total) * 100).toFixed(2));" "$MANAGER_FINAL")
fi
if [[ -z "$MANAGER_TOTAL" ]]; then
  echo "failed to compute manager coverage" >&2
  exit 1
fi
awk -v actual="$MANAGER_TOTAL" -v threshold="$MANAGER_THRESHOLD" 'BEGIN { exit !(actual + 0 >= threshold + 0) }' || {
  echo "manager coverage ${MANAGER_TOTAL}% is below threshold ${MANAGER_THRESHOLD}%" >&2
  exit 1
}

echo "manager coverage ${MANAGER_TOTAL}% >= ${MANAGER_THRESHOLD}%"
