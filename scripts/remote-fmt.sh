#!/usr/bin/env bash
# Format the working tree with rustfmt on mini-mac and copy the formatted src/ and tests/ back.
# Usage: bash scripts/remote-fmt.sh   (honours PIT_BUILD_DIR like remote-cargo.sh)
set -euo pipefail
HOST="${PIT_BUILD_HOST:-emac@mini-mac}"
BUILD_DIR="${PIT_BUILD_DIR:-pit-build}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
bash scripts/remote-cargo.sh fmt
ssh "$HOST" "cd ~/$BUILD_DIR && tar czf - src tests" | tar xzf -
