#!/usr/bin/env bash
# Small, deterministic evals of what agents read: canned playback reports through
# `core-engine diag` (player/server/tests/suite/evals.rs). One line out.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(git rev-parse --show-toplevel)/player"
if out=$(cargo test -q -p core-engine --test integration evals 2>&1); then
  echo "agent evals: ok"
else
  echo "$out" | grep -E "panicked|assert|error" | head -20 || true
  echo "agent evals: FAILED"
  exit 1
fi
