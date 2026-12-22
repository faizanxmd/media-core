#!/usr/bin/env bash
# Quick checks for what changed since <base> (default HEAD, plus uncommitted files):
# formatting, clippy and unit tests of the touched Rust crates, and the integration tests
# whose names match the touched modules. For iterating; the full checks in AGENTS.md still
# run before finishing. Quiet: prints only failures and one summary line.
#
# Usage: scripts/check-fast.sh [base]
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
root=$(git rev-parse --show-toplevel)
cd "$root"
base=${1:-HEAD}
changed=$( { git diff --name-only "$base"; git ls-files --others --exclude-standard; } | sort -u)
crates=()
grep -q '^shared/' <<<"$changed" && crates+=(shared)
grep -q '^streaming/' <<<"$changed" && crates+=(streaming)
grep -q '^server/' <<<"$changed" && crates+=(server)
grep -q '^player/playback/' <<<"$changed" && crates+=(playback)
grep -q '^player/android/' <<<"$changed" && crates+=(player-android)
grep -q '^player/mac/' <<<"$changed" && crates+=(player-mac)
if [ ${#crates[@]} -eq 0 ]; then
  echo "check-fast: no Rust changes since $base"
  exit 0
fi
fail=0
run() { local what=$1; shift; if ! out=$("$@" 2>&1); then echo "$out" | tail -25; echo "FAILED: $what"; fail=1; fi; }
run "cargo fmt" cargo fmt --check
for c in "${crates[@]}"; do
  run "clippy $c" cargo clippy -q -p "$c" --all-targets -- -D warnings
  run "unit tests $c" cargo test -q -p "$c" --lib
done
# Integration tests named after the touched files (diag.rs -> "diag", pace.rs -> "pace" ...).
words=$(grep -E '^(player/playback|server)/(src|tests)/.*\.rs$' <<<"$changed" | xargs -r -n1 basename | sed 's/\.rs$//' | grep -vE '^(lib|mod|main)$' | sort -u)
for w in $words; do
  for c in playback server; do
    printf '%s\n' "${crates[@]}" | grep -qx "$c" || continue
    run "integration $c ~ $w" cargo test -q -p "$c" --test integration "$w"
  done
done
[ $fail -eq 0 ] && echo "check-fast: ok (${crates[*]}; ${words//$'\n'/ })"
exit $fail
