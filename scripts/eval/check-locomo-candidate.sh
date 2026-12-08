#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
if [[ -n "${MEMSTATION_BIN:-}" ]]; then
  MEMSTATION_CMD=("$MEMSTATION_BIN")
else
  MEMSTATION_CMD=(cargo run --quiet -p memstation-cli --bin memstation --)
fi
cd "$ROOT_DIR/apps/server"
exec "${MEMSTATION_CMD[@]}" eval locomo-guard "$@"
