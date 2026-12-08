#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$ROOT_DIR/apps/server"

if [[ "${1:-}" == "--check" ]]; then
  cargo fmt --all -- --check
else
  cargo fmt --all
fi
