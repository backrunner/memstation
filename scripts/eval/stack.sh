#!/usr/bin/env bash
# Starts the complete local benchmark stack. Commands: up [--service], down, status,
# newdb <name>. Settings come from the environment, then MEMSTATION_EVAL_ENV_FILE
# (default .env.memstation-eval). Only what this script started is ever stopped.
set -euo pipefail
umask 077

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
STATE_DIR="$ROOT_DIR/.artifacts/eval-stack"
ENV_FILE=${MEMSTATION_EVAL_ENV_FILE:-"$ROOT_DIR/.env.memstation-eval"}
# shellcheck source=../dev/local/extractor-lib.sh
source "$ROOT_DIR/scripts/dev/local/extractor-lib.sh"

run_id() {
  printf '%s' "${MEMSTATION_EVAL_PREFIX:-eval-service}" | openssl dgst -sha256 | awk '{print substr($NF,1,24)}'
}

load_settings() {
  local key value
  if [[ -f "$ENV_FILE" ]]; then
    while IFS='=' read -r key value || [[ -n "${key:-}" ]]; do
      [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
      if [[ -z "${!key:-}" ]]; then
        export "$key=$value"
      fi
    done <"$ENV_FILE"
  fi
  export MEMSTATION_EVAL_POSTGRES_CONTAINER=${MEMSTATION_EVAL_POSTGRES_CONTAINER:-memstation-eval-postgres}
  export MEMSTATION_EVAL_POSTGRES_PORT=${MEMSTATION_EVAL_POSTGRES_PORT:-55432}
  export MEMSTATION_EVAL_POSTGRES_PASSWORD=${MEMSTATION_EVAL_POSTGRES_PASSWORD:-memstation_eval}
  # Redis stores pending jobs and cached identities beyond a service restart.
  # Prefixes already have separate databases. Give each one its own queue too.
  local namespace
  namespace=$(run_id)
  export MEMSTATION_EVAL_REDIS_CONTAINER=${MEMSTATION_EVAL_REDIS_CONTAINER:-memstation-eval-redis-$namespace}
  export MEMSTATION_EVAL_REDIS_PORT=${MEMSTATION_EVAL_REDIS_PORT:-56379}
  export MEMSTATION_RERANK_PORT=${MEMSTATION_RERANK_PORT:-18082}
  export MEMSTATION_RERANK_BACKEND=${MEMSTATION_RERANK_BACKEND:-auto}
  if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" ]]; then
    export MEMSTATION_RERANK_LOCAL_MODEL=${MEMSTATION_RERANK_LOCAL_MODEL:-mlx-community/Qwen3-Reranker-4B-mxfp8}
    export MEMSTATION_RERANK_ALIAS=${MEMSTATION_RERANK_ALIAS:-qwen3-reranker-4b-mxfp8}
  else
    export MEMSTATION_RERANK_LOCAL_MODEL=${MEMSTATION_RERANK_LOCAL_MODEL:-$ROOT_DIR/.artifacts/rerank-20261025/qwen3-reranker-4b-q8_0-rank.gguf}
    export MEMSTATION_RERANK_ALIAS=${MEMSTATION_RERANK_ALIAS:-qwen3-reranker-4b-q8_0}
  fi
  # One configured model serves every generation role unless a role overrides it.
  local role
  for role in ANSWERER JUDGE EXTRACTION; do
    local model="${role}_MODEL" url="${role}_BASE_URL" api="${role}_API_KEY" temp="${role}_TEMPERATURE" effort="${role}_REASONING_EFFORT" timeout="${role}_TIMEOUT"
    export "$model=${!model:-${CHAT_MODEL:-}}" "$url=${!url:-${OPENAI_BASE_URL:-}}" "$api=${!api:-${OPENAI_API_KEY:-}}"
    export "$temp=${!temp:-0}" "$effort=${!effort:-low}" "$timeout=${!timeout:-10m}"
  done
  export ANSWERER_MAX_OUTPUT_TOKENS=${ANSWERER_MAX_OUTPUT_TOKENS:-16384} JUDGE_MAX_OUTPUT_TOKENS=${JUDGE_MAX_OUTPUT_TOKENS:-4096} EXTRACTION_MAX_OUTPUT_TOKENS=${EXTRACTION_MAX_OUTPUT_TOKENS:-65536}
  export RERANK_MODEL=${RERANK_MODEL:-rerank_compatible:$MEMSTATION_RERANK_ALIAS} RERANK_BASE_URL=${RERANK_BASE_URL:-http://127.0.0.1:$MEMSTATION_RERANK_PORT} RERANK_API_KEY=${RERANK_API_KEY:-local}
  export MEMSTATION_MEMORY_PROCESSING_STRATEGY=${MEMSTATION_MEMORY_PROCESSING_STRATEGY:-generative}
}

runtime() {
  if command -v container >/dev/null 2>&1; then
    container "$@"
  else
    docker "$@"
  fi
}

container_running() {
  runtime exec "$1" true >/dev/null 2>&1
}

start_container() {
  local name=$1
  shift
  if container_running "$name"; then
    return
  fi
  if ! runtime start "$name" >/dev/null 2>&1; then
    runtime run --detach --name "$name" "$@" >/dev/null
  fi
  echo "$name" >>"$STATE_DIR/containers"
}

wait_for() {
  local label=$1 deadline=$((SECONDS + ${2:-180}))
  shift 2
  until "$@" >/dev/null 2>&1; do
    if ((SECONDS >= deadline)); then
      echo "$label not ready" >&2
      exit 1
    fi
    sleep 1
  done
}

start_stamp() {
  LC_ALL=C ps -p "$1" -o lstart= 2>/dev/null | sed 's/^[[:space:]]*//;s/[[:space:]]*$//'
}

start_background() {
  local name=$1 pid stamp
  shift
  nohup "$@" >>"$STATE_DIR/$name.log" 2>&1 </dev/null &
  pid=$!
  stamp=$(start_stamp "$pid")
  [[ -n "$stamp" ]] || return 1
  printf '%s %s\n' "$pid" "$stamp" >"$STATE_DIR/$name.pid"
}

# An old PID file must never authorize signalling a new occupant of that PID.
managed_pid() {
  local file=$1 pid stamp current
  [[ -f "$file" ]] || return 1
  read -r pid stamp <"$file" || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ && "$pid" != 1 && -n "$stamp" ]] || return 1
  current=$(start_stamp "$pid") || return 1
  [[ "$current" == "$stamp" ]] || return 1
  printf '%s\n' "$pid"
}

# A custom Redis container name may accidentally be reused by another run.
# Claim a fresh empty DB atomically. Preserve existing work on every mismatch.
bind_queue() {
  local bound
  bound=$(runtime exec "$MEMSTATION_EVAL_REDIS_CONTAINER" redis-cli --raw EVAL '
    local owner = redis.call("GET", KEYS[1])
    if owner == ARGV[1] then return 1 end
    if owner or redis.call("DBSIZE") ~= 0 then return 0 end
    redis.call("SET", KEYS[1], ARGV[1])
    return 1
  ' 1 memstation:eval:owner "$1")
  [[ "$bound" == 1 ]] || {
    echo "Redis is not empty or belongs to another evaluation prefix. Use a dedicated container." >&2
    return 1
  }
}

rerank_ready() {
  curl --silent --fail --max-time 2 "http://127.0.0.1:$MEMSTATION_RERANK_PORT/health"
}

model_ready() {
  printf 'Authorization: Bearer %s\n' "${ANSWERER_API_KEY:-}" |
    curl --silent --fail --max-time 5 --header @- "${ANSWERER_BASE_URL%/}/models"
}

database_url() {
  echo "postgres://postgres:$MEMSTATION_EVAL_POSTGRES_PASSWORD@127.0.0.1:$MEMSTATION_EVAL_POSTGRES_PORT/$1?sslmode=disable"
}

build_binary() {
  if [[ -n "${MEMSTATION_BIN:-}" ]]; then
    [[ "$MEMSTATION_BIN" == /* && -x "$MEMSTATION_BIN" ]] || { echo "Use an absolute executable MEMSTATION_BIN" >&2; return 1; }
    return
  fi
  local target_dir
  (
    cd "$ROOT_DIR/apps/server"
    cargo build --locked --release -p memstation-cli --bin memstation
  )
  target_dir=$(cd "$ROOT_DIR/apps/server" && cargo metadata --locked --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  [[ -n "$target_dir" && -x "$target_dir/release/memstation" ]] || return 1
  export MEMSTATION_BIN="$target_dir/release/memstation"
}

create_database() {
  local name=$1
  if [[ ! "$name" =~ ^memstation_(eval|quality)_[a-z0-9_]+$ || ${#name} -gt 63 ]]; then
    echo "Use a dedicated memstation_eval_ or memstation_quality_ database name up to 63 bytes" >&2
    return 1
  fi
  runtime exec "$MEMSTATION_EVAL_POSTGRES_CONTAINER" createdb -U postgres "$name"
}

new_database() {
  build_binary
  create_database "$1"
  DATABASE_URL=$(database_url "$1")
  export DATABASE_URL
  "$MEMSTATION_BIN" migrate --migrations-dir "$ROOT_DIR/apps/server/migrations" >/dev/null
  printf '%s\n' "$DATABASE_URL"
}

service_alive() {
  local role=$1 pid
  pid=$(managed_pid "$STATE_DIR/$role.pid") || return 1
  [[ "$(ps -p "$pid" -o command=)" == "$MEMSTATION_BIN $role" ]]
}

start_service() {
  local name role policy active=0
  : "${MEMSTATION_ADMIN_TOKEN:?Set MEMSTATION_ADMIN_TOKEN for the evaluation service}"
  : "${MEMSTATION_MASTER_KEY:?Set MEMSTATION_MASTER_KEY for the evaluation service}"
  [[ "${MEMSTATION_EVAL_USER_ID:-admin}" == admin ]] || { echo "Managed service seeds admin. Use the external stack for another account." >&2; return 1; }
  build_binary
  name="memstation_eval_$(run_id)"
  bind_queue "$name"
  export MEMSTATION_HOST=127.0.0.1 MEMSTATION_PORT=${MEMSTATION_EVAL_HTTP_PORT:-18080} MEMSTATION_GRPC_PORT=${MEMSTATION_EVAL_GRPC_PORT:-19090}
  export MEMSTATION_EVAL_BASE_URL="http://127.0.0.1:$MEMSTATION_PORT" MEMSTATION_EVAL_USER_ID=admin
  DATABASE_URL=$(database_url "$name")
  export DATABASE_URL MEMSTATION_EVAL_DATABASE_URL="$DATABASE_URL"
  export REDIS_URL="redis://127.0.0.1:$MEMSTATION_EVAL_REDIS_PORT/0" VECTOR_STORE_BACKEND=pgvector
  export SUMMARY_MODEL="$EXTRACTION_MODEL" ANALYSIS_MODEL="$EXTRACTION_MODEL"
  export OPENAI_BASE_URL="$EXTRACTION_BASE_URL" OPENAI_API_KEY="$EXTRACTION_API_KEY"
  export MEMSTATION_MEMORY_REASONING_EFFORT="$EXTRACTION_REASONING_EFFORT" MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS="$EXTRACTION_MAX_OUTPUT_TOKENS"
  export MEMSTATION_SEMANTIC_EPISODES_ENABLED=${MEMSTATION_EVAL_SEMANTIC_EPISODES:-false}
  export MEMSTATION_RERANK_MODEL="$RERANK_MODEL" MEMSTATION_RERANK_BASE_URL="$RERANK_BASE_URL" MEMSTATION_RERANK_API_KEY="$RERANK_API_KEY"
  export MEMSTATION_RERANK_CANDIDATE_MULTIPLIER=${MEMSTATION_EVAL_CANDIDATE_MULTIPLIER:-6}
  export MEMSTATION_RERANK_MIN_CANDIDATES=${MEMSTATION_EVAL_MIN_CANDIDATES:-20} MEMSTATION_RERANK_MAX_CANDIDATES=${MEMSTATION_EVAL_MAX_CANDIDATES:-50}
  export MEMSTATION_DELETION_JOURNAL_PATH="$STATE_DIR/$name/deletions.jsonl"
  # The digest includes credentials for change detection. Never persist their values in this marker.
  policy=$({
    openssl dgst -sha256 <"$MEMSTATION_BIN"
    printf '%s\0' "$name" "$DATABASE_URL" "$REDIS_URL" "$MEMSTATION_PORT" "$MEMSTATION_GRPC_PORT"
    env | LC_ALL=C grep -E '^(OPENAI_|EMBEDDING_|MEMSTATION_(ADMIN_TOKEN|MASTER_KEY|RERANK_|MEMORY_|SEMANTIC_|INGESTION_|EMBEDDING_)|SUMMARY_MODEL=|ANALYSIS_MODEL=|CHAT_MODEL=)' | LC_ALL=C sort
  } | openssl dgst -sha256 | awk '{print $NF}')
  for role in serve worker scheduler; do
    if service_alive "$role"; then active=$((active+1)); fi
  done
  if ((active > 0)); then
    if [[ $active -ne 3 || ! -f "$STATE_DIR/service.sha256" || "$(cat "$STATE_DIR/service.sha256")" != "$policy" ]]; then
      echo "A different or incomplete evaluation stack is running. Stop its managed roles before switching runs." >&2
      return 1
    fi
  else
    if curl --noproxy '*' -s --max-time 1 -o /dev/null "$MEMSTATION_EVAL_BASE_URL/health/live"; then
      echo "Managed HTTP port already in use" >&2
      return 1
    fi
    mkdir -p "$STATE_DIR/$name"
    (
      cd "$STATE_DIR/$name"
      if [[ ! -f managed ]]; then
        create_database "$name"
        touch managed
      fi
      "$MEMSTATION_BIN" migrate --migrations-dir "$ROOT_DIR/apps/server/migrations" >/dev/null
      "$MEMSTATION_BIN" seed >/dev/null
      for role in serve worker scheduler; do
        start_background "$role" "$MEMSTATION_BIN" "$role"
      done
    )
    printf '%s\n' "$policy" >"$STATE_DIR/service.sha256"
  fi
  wait_for "evaluation service" 90 curl --noproxy '*' --silent --fail --max-time 2 "$MEMSTATION_EVAL_BASE_URL/health/ready"
  for role in serve worker scheduler; do service_alive "$role" || { echo "Evaluation role $role did not start" >&2; return 1; }; done
  printf 'MEMSTATION_EVAL_BASE_URL=%s\nMEMSTATION_EVAL_USER_ID=%s\n' "$MEMSTATION_EVAL_BASE_URL" "$MEMSTATION_EVAL_USER_ID"
}

up() {
  memstation_extractor_configure
  mkdir -p "$STATE_DIR"
  chmod 700 "$STATE_DIR"
  start_container "$MEMSTATION_EVAL_POSTGRES_CONTAINER" --publish "127.0.0.1:$MEMSTATION_EVAL_POSTGRES_PORT:5432" --env "POSTGRES_PASSWORD=$MEMSTATION_EVAL_POSTGRES_PASSWORD" pgvector/pgvector:pg16
  wait_for PostgreSQL 90 runtime exec "$MEMSTATION_EVAL_POSTGRES_CONTAINER" pg_isready -U postgres
  start_container "$MEMSTATION_EVAL_REDIS_CONTAINER" --publish "127.0.0.1:$MEMSTATION_EVAL_REDIS_PORT:6379" redis:7.4.2-alpine
  wait_for Redis 60 runtime exec "$MEMSTATION_EVAL_REDIS_CONTAINER" redis-cli ping
  if ! memstation_extractor_ready; then
    start_background extractor bash "$ROOT_DIR/scripts/dev/local/run-extractor.sh"
    wait_for "memory extractor" "${MEMSTATION_EXTRACTOR_READY_TIMEOUT_SECONDS:-300}" memstation_extractor_ready
  fi
  if ! rerank_ready >/dev/null 2>&1; then
    if [[ "$MEMSTATION_RERANK_LOCAL_MODEL" == *.gguf && ! -f "$MEMSTATION_RERANK_LOCAL_MODEL" ]]; then
      echo "reranker weights missing: $MEMSTATION_RERANK_LOCAL_MODEL (see docs/architecture/reranking.md)" >&2
      exit 1
    fi
    start_background reranker bash "$ROOT_DIR/scripts/dev/local/run-reranker.sh"
    wait_for reranker 120 rerank_ready
  fi
  if ! model_ready >/dev/null 2>&1; then
    echo "model endpoint not reachable at ${ANSWERER_BASE_URL:-<unset>}; start it before running benchmarks" >&2
    exit 1
  fi
  if [[ "${1:-}" == "--service" ]]; then
    start_service
  fi
  status
}

status() {
  local report=down
  container_running "$MEMSTATION_EVAL_POSTGRES_CONTAINER" && report=up
  echo "postgres  $report"
  report=down
  container_running "$MEMSTATION_EVAL_REDIS_CONTAINER" && report=up
  echo "redis     $report"
  report=down
  memstation_extractor_ready && report=up
  echo "extractor $report"
  report=down
  rerank_ready >/dev/null 2>&1 && report=up
  echo "reranker  $report"
  report=down
  model_ready >/dev/null 2>&1 && report=up
  echo "models    $report"
}

down() {
  local file pid name
  for file in "$STATE_DIR"/*.pid; do
    [[ -e "$file" ]] || continue
    if pid=$(managed_pid "$file"); then
      kill "$pid" 2>/dev/null || true
    fi
    rm -f "$file"
  done
  if [[ -f "$STATE_DIR/containers" ]]; then
    while read -r name; do
      runtime stop "$name" >/dev/null 2>&1 || true
    done <"$STATE_DIR/containers"
    rm -f "$STATE_DIR/containers"
  fi
}

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then return 0; fi
load_settings
case "${1:-}" in
  up) up "${2:-}" ;;
  down) down ;;
  status) status ;;
  newdb) new_database "${2:?database name required}" ;;
  *)
    echo "usage: stack.sh up [--service] | down | status | newdb <name>" >&2
    exit 1
    ;;
esac
