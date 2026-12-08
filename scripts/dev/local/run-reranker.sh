#!/usr/bin/env bash
set -euo pipefail

# Standalone local pure-Rust Metal / llama.cpp inference launcher (rerank + Apple Silicon embeddings).
ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
MEMSTATION_RERANK_LOCAL_MODEL="${MEMSTATION_RERANK_LOCAL_MODEL:-}"
MEMSTATION_EMBEDDING_LOCAL_MODEL="${MEMSTATION_EMBEDDING_LOCAL_MODEL:-}"
MEMSTATION_EMBEDDING_DIMENSIONS="${MEMSTATION_EMBEDDING_DIMENSIONS:-0}"
if [[ -z "$MEMSTATION_RERANK_LOCAL_MODEL" && -z "$MEMSTATION_EMBEDDING_LOCAL_MODEL" ]]; then
  echo "Set MEMSTATION_RERANK_LOCAL_MODEL and/or MEMSTATION_EMBEDDING_LOCAL_MODEL" >&2
  exit 1
fi

BACKEND="${MEMSTATION_RERANK_BACKEND:-auto}"
HOST="${MEMSTATION_RERANK_HOST:-127.0.0.1}"
PORT="${MEMSTATION_RERANK_PORT:-18082}"

resolve_backend() {
  case "$BACKEND" in
    metal|mlx|llama)
      echo "$BACKEND"
      ;;
    auto)
      if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" && "$MEMSTATION_RERANK_LOCAL_MODEL" != *.gguf ]]; then
        echo "metal"
      else
        echo "llama"
      fi
      ;;
    *)
      echo "unsupported MEMSTATION_RERANK_BACKEND: $BACKEND (expected auto, metal, mlx, or llama)" >&2
      exit 1
      ;;
  esac
}

RESOLVED_BACKEND=$(resolve_backend)

if [[ "$RESOLVED_BACKEND" == "metal" || "$RESOLVED_BACKEND" == "mlx" ]]; then
  cd "$ROOT_DIR/apps/server"
  exec cargo run --release -p memstation-cli --bin memstation -- reranker \
    --backend metal \
    --host "$HOST" \
    --port "$PORT" \
    "$@"
fi

if [[ ! -f "$MEMSTATION_RERANK_LOCAL_MODEL" ]]; then
  echo "ranking GGUF not found: $MEMSTATION_RERANK_LOCAL_MODEL" >&2
  exit 1
fi

exec "${LLAMA_SERVER_BIN:-llama-server}" \
  --model "$MEMSTATION_RERANK_LOCAL_MODEL" \
  --alias "${MEMSTATION_RERANK_ALIAS:-local-ranker}" \
  --reranking \
  --host "$HOST" \
  --port "$PORT" \
  --ctx-size "${MEMSTATION_RERANK_CONTEXT:-32768}" \
  --batch-size "${MEMSTATION_RERANK_BATCH_SIZE:-8192}" \
  --ubatch-size "${MEMSTATION_RERANK_UBATCH_SIZE:-4096}" \
  --parallel "${MEMSTATION_RERANK_PARALLEL:-8}" \
  -kvu \
  --log-verbosity 1 \
  "$@"
