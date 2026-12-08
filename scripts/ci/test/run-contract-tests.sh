#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "$0")/../../.." && pwd)

cd "$ROOT_DIR/apps/server"
cargo test -p memstation-transport -p memstation-store -p memstation-service
