#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
: "${MEMSTATION_EVAL_USER_ID:?Set the dedicated evaluation account}"
: "${MEMSTATION_ADMIN_TOKEN:?Set the isolated service admin token in the environment}"
: "${CHAT_MODEL:?Set the configured chat model in the environment}"
: "${MEMSTATION_EVAL_BASE_URL:?Set the dedicated loopback evaluation service URL}"
OUT_DIR=${1:-"$ROOT_DIR/.artifacts/eval/source-replay"}
if [[ -n "${MEMSTATION_BIN:-}" ]]; then
  MEMSTATION_CMD=("$MEMSTATION_BIN")
else
  MEMSTATION_CMD=(cargo run --locked --quiet -p memstation-cli --bin memstation --)
fi
cd "$ROOT_DIR/apps/server"
"${MEMSTATION_CMD[@]}" eval live-replay \
  --base-url "$MEMSTATION_EVAL_BASE_URL" \
  --out "$OUT_DIR" --concurrency "${MEMSTATION_EVAL_CONCURRENCY:-2}"
