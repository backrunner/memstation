#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=./extractor-lib.sh
source "$ROOT_DIR/scripts/dev/local/extractor-lib.sh"
memstation_extractor_configure

port=${MEMSTATION_MEMORY_PROCESSING_ENDPOINT##*:}
export MEMSTATION_EXTRACTOR_HOST=127.0.0.1
export MEMSTATION_EXTRACTOR_PORT=${port%%/*}
export MEMSTATION_EXTRACTOR_TOKEN=$MEMSTATION_MEMORY_PROCESSING_TOKEN
export MEMSTATION_EXTRACTOR_MODEL=$MEMSTATION_MEMORY_PROCESSING_MODEL
export MEMSTATION_EXTRACTOR_REVISION=$MEMSTATION_MEMORY_PROCESSING_REVISION
export MEMSTATION_EXTRACTOR_SPLITTER=$MEMSTATION_MEMORY_PROCESSING_SPLITTER
export HF_HOME=${HF_HOME:-$ROOT_DIR/.artifacts/extractor-hf}

cd "$ROOT_DIR/apps/server"
exec cargo run --release -p memstation-cli --bin memstation -- extractor
