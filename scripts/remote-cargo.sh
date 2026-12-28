#!/usr/bin/env bash
# Run a cargo command on mini-mac against the current working tree.
# ermac has no Rust/C toolchain; mini-mac (the deploy target) does.
# Usage: bash scripts/remote-cargo.sh test --test db_eventlog
#        bash scripts/remote-cargo.sh clippy -- -D warnings
# The tree is copied (without target/.git/.claude/.superpowers) to ~/$PIT_BUILD_DIR on mini-mac (default
# ~/pit-build); the remote target/ dir is kept between runs for fast incremental builds. Parallel branches
# set PIT_BUILD_DIR to their own folder so they never compile each other's tree.
set -euo pipefail
HOST="${PIT_BUILD_HOST:-emac@mini-mac}"
BUILD_DIR="${PIT_BUILD_DIR:-pit-build}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
tar czf - --exclude=./target --exclude=./.git --exclude=./.claude --exclude=./.superpowers . \
  | ssh "$HOST" "mkdir -p ~/$BUILD_DIR && cd ~/$BUILD_DIR && find . -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} + && tar xzf -"
ssh "$HOST" "cd ~/$BUILD_DIR && ~/.cargo/bin/cargo $*"
