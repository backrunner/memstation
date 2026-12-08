#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
: "${MEMSTATION_EVAL_REGRESSION_PROFILE:?Set the preregistered private profile plan}"
: "${MEMSTATION_EVAL_REGRESSION_PLAN:?Set the original frozen cohort plan}"
: "${MEMSTATION_EVAL_REGRESSION_PARENT:?Set the completed primary run}"
: "${MEMSTATION_EVAL_REGRESSION_PROFILE_OUT:?Use a fresh private output directory}"
: "${MEMSTATION_EVAL_CODE_REVISION:?Pin the profile code revision}"
: "${MEMSTATION_EVAL_DATABASE_URL:?Use a SELECT-only role on the primary evaluation database}"
: "${MEMSTATION_EVAL_SMALL_RERANK_BASE_URL:?Run the separately pinned small reranker}"
[[ ! -e "$MEMSTATION_EVAL_REGRESSION_PROFILE_OUT" ]] || { echo "Use a fresh profile output directory" >&2; exit 1; }
cd "$ROOT_DIR/apps/server"
status=0
cargo test -p memstation-cli eval || status=$?
if [[ -f "$MEMSTATION_EVAL_REGRESSION_PROFILE_OUT/manifest.json" ]]; then
  cargo run --release -p memstation-cli --bin memstation -- eval summarize-profile --profile "$MEMSTATION_EVAL_REGRESSION_PROFILE_OUT" --parent "$MEMSTATION_EVAL_REGRESSION_PARENT" || { [[ "$status" != 0 ]] || status=1; }
fi
exit "$status"
