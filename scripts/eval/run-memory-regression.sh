#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
: "${MEMSTATION_EVAL_REGRESSION_PLAN:?Set a frozen private plan}"
: "${MEMSTATION_EVAL_REGRESSION_OUT:?Set a fresh private output directory}"
: "${MEMSTATION_EVAL_CODE_REVISION:?Pin the code revision}"
: "${MEMSTATION_EVAL_DATABASE_URL:?Use an empty dedicated loopback evaluation database}"
: "${MEMSTATION_EVAL_EXTERNAL_CACHE:?Use a private content-only embedding cache}"
: "${MEMSTATION_EVAL_EMBEDDING_REVISION:?Pin the embedding revision}"
: "${RERANK_MODEL_REVISION:?Pin the reranker weights}"
[[ ! -e "$MEMSTATION_EVAL_REGRESSION_OUT" ]] || { echo "Use a fresh output directory" >&2; exit 1; }
cd "$ROOT_DIR/apps/server"
status=0
cargo test -p memstation-cli eval || status=$?
if [[ -f "$MEMSTATION_EVAL_REGRESSION_OUT/manifest.json" ]]; then
  cargo run --release -p memstation-cli --bin memstation -- eval summarize-regression --run "$MEMSTATION_EVAL_REGRESSION_OUT" || { [[ "$status" != 0 ]] || status=1; }
fi
exit "$status"
