#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
OUT_DIR=${1:-"$ROOT_DIR/.artifacts/eval/recovery-smoke"}
CONVERSATIONS=${MEMSTATION_RECOVERY_CONVERSATIONS:-64}
WORKER_CONCURRENCY=${MEMSTATION_RECOVERY_WORKER_CONCURRENCY:-8}
MESSAGES_PER_TURN=${MEMSTATION_RECOVERY_MESSAGES_PER_TURN:-3}
MAX_DRAIN=${MEMSTATION_RECOVERY_MAX_DRAIN:-10s}
TIMEOUT=${MEMSTATION_RECOVERY_TIMEOUT:-30s}

if [[ -n "${MEMSTATION_BIN:-}" ]]; then
  MEMSTATION_CMD=("$MEMSTATION_BIN")
else
  MEMSTATION_CMD=(cargo run --quiet -p memstation-cli --bin memstation --)
fi

cd "$ROOT_DIR/apps/server"
"${MEMSTATION_CMD[@]}" eval recovery \
  --out "$OUT_DIR" \
  --conversations "$CONVERSATIONS" \
  --worker-concurrency "$WORKER_CONCURRENCY" \
  --messages-per-turn "$MESSAGES_PER_TURN" \
  --timeout "$TIMEOUT" \
  --max-drain "$MAX_DRAIN"
