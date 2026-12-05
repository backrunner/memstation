#!/usr/bin/env bash
set -euo pipefail

# Standalone local MLX / llama.cpp inference launcher (rerank + Apple Silicon embeddings).
# On Apple Silicon (macOS arm64), auto mode prefers MLX for non-GGUF models
# and falls back to parallel llama-server (-kvu) for GGUF models or other hosts.
ROOT_DIR=$(cd "$(dirname "$0")/../.." && pwd)
MEMSTATION_RERANK_LOCAL_MODEL="${MEMSTATION_RERANK_LOCAL_MODEL:-}"
MEMSTATION_EMBEDDING_LOCAL_MODEL="${MEMSTATION_EMBEDDING_LOCAL_MODEL:-}"
MEMSTATION_EMBEDDING_DIMENSIONS="${MEMSTATION_EMBEDDING_DIMENSIONS:-0}"
if [[ -z "$MEMSTATION_RERANK_LOCAL_MODEL" && -z "$MEMSTATION_EMBEDDING_LOCAL_MODEL" ]]; then
  echo "Set MEMSTATION_RERANK_LOCAL_MODEL and/or MEMSTATION_EMBEDDING_LOCAL_MODEL" >&2
  exit 1
fi
MEMSTATION_RERANK_ALIAS="${MEMSTATION_RERANK_ALIAS:-local-ranker}"

BACKEND="${MEMSTATION_RERANK_BACKEND:-auto}"
HOST="${MEMSTATION_RERANK_HOST:-127.0.0.1}"
PORT="${MEMSTATION_RERANK_PORT:-18082}"

resolve_backend() {
  case "$BACKEND" in
    mlx|llama)
      echo "$BACKEND"
      ;;
    auto)
      if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" && "$MEMSTATION_RERANK_LOCAL_MODEL" != *.gguf ]]; then
        echo "mlx"
      else
        echo "llama"
      fi
      ;;
    *)
      echo "unsupported MEMSTATION_RERANK_BACKEND: $BACKEND (expected auto, mlx, or llama)" >&2
      exit 1
      ;;
  esac
}

RESOLVED_BACKEND=$(resolve_backend)

if [[ "$RESOLVED_BACKEND" == "mlx" ]]; then
  PYTHON_BIN="${MEMSTATION_RERANK_LOCAL_PYTHON:-}"
  if [[ -z "$PYTHON_BIN" ]]; then
    if [[ -x "$ROOT_DIR/.artifacts/mlx-rerank-venv/bin/python" ]]; then
      PYTHON_BIN="$ROOT_DIR/.artifacts/mlx-rerank-venv/bin/python"
    else
      PYTHON_BIN="python3"
    fi
  fi
  MLX_ARGS=(
    --alias "$MEMSTATION_RERANK_ALIAS"
    --host "$HOST"
    --port "$PORT"
    --max-batch-docs "${MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS:-64}"
    --max-batch-tokens "${MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS:-16384}"
    --max-doc-tokens "${MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS:-24576}"
    --cache-limit-mb "${MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB:-2048}"
  )
  if [[ -n "$MEMSTATION_RERANK_LOCAL_MODEL" ]]; then
    MLX_ARGS+=(--model "$MEMSTATION_RERANK_LOCAL_MODEL")
  fi
  if [[ -n "$MEMSTATION_EMBEDDING_LOCAL_MODEL" ]]; then
    MLX_ARGS+=(--embed-model "$MEMSTATION_EMBEDDING_LOCAL_MODEL")
    if [[ "$MEMSTATION_EMBEDDING_DIMENSIONS" -gt 0 ]]; then
      MLX_ARGS+=(--embed-dimensions "$MEMSTATION_EMBEDDING_DIMENSIONS")
    fi
  fi
  exec "$PYTHON_BIN" "$ROOT_DIR/apps/server/internal/service/rerank/localruntime/mlx_worker.py" \
    "${MLX_ARGS[@]}" \
    "$@"
fi

if [[ ! -f "$MEMSTATION_RERANK_LOCAL_MODEL" ]]; then
  echo "ranking GGUF not found: $MEMSTATION_RERANK_LOCAL_MODEL" >&2
  exit 1
fi

exec "${LLAMA_SERVER_BIN:-llama-server}" \
  --model "$MEMSTATION_RERANK_LOCAL_MODEL" \
  --alias "$MEMSTATION_RERANK_ALIAS" \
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
