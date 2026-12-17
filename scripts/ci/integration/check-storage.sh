#!/usr/bin/env bash
set -euo pipefail
ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
: "${MEMSTATION_TEST_DATABASE_URL:?Use a dedicated PostgreSQL database with pgvector and no Atlas history.}"
: "${MEMSTATION_TEST_REDIS_URL:?Use a dedicated Redis test database.}"
cd "$ROOT_DIR/apps/server"

# Race the migration runners on the empty database before testing a rerun.
cargo test --locked --workspace --test conversation_consistency -- --ignored
tests=(
  tests::postgres_unified_fact_bm25_and_halfvec_2560_hnsw_contract
  postgres_graph_excludes_hidden_endpoints_before_limits
  postgres_measurement_matches_respect_scope_and_exact_weight
  queue::delivery_tests::redis_delivery_recovery
)
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --locked --workspace --lib --test measurement_lookup --test graph_scope -- --ignored --exact "${tests[@]}" --test-threads=1 | tee "$log"
for test_name in "${tests[@]}"; do
  grep -Fq "test $test_name ... ok" "$log" || { echo "Missing live test $test_name" >&2; exit 1; }
done
