#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."
cd apps/server

cargo run -p memstation-cli --bin memstation -- seed
