#!/usr/bin/env bash
# Mechanical checks replacing prose rules:
#   1. No broken relative markdown links in tracked *.md files.
#   2. No stale references to the deleted Go engine/ server in tracked *.md files (except CHANGELOG.md).
#   3. No real user state paths in Rust integration tests under player/*/tests/.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fail=0

# 1. Broken relative markdown links
while IFS= read -r md; do
  dir="$(dirname "$md")"
  while IFS= read -r target; do
    # Strip fragment (#...) and skip URLs / mailto / pure anchors
    path="${target%%#*}"
    [ -z "$path" ] && continue
    case "$path" in
      http://*|https://*|mailto:*|file://*|/*) continue ;;
    esac
    if [ ! -e "$dir/$path" ]; then
      echo "broken link: $md -> $target" >&2
      fail=1
    fi
  done < <(grep -oE '\[[^]]+\]\(([^)[:space:]]+)\)' "$md" | sed -E 's/.*\(([^)]+)\)/\1/' || true)
done < <(git ls-files '*.md')

# 2. Stale deleted Go server references in docs (excluding historical CHANGELOG.md)
while IFS= read -r md; do
  [ "$md" = "CHANGELOG.md" ] && continue
  if grep -nE '(cd engine|engine/gate\.go|engine/auth\.go|engine/web/|media-core-engine)' "$md" >&2; then
    echo "stale Go engine reference in $md" >&2
    fail=1
  fi
done < <(git ls-files '*.md')

# 3. Tests must never touch real user state paths
if git grep -nE '(\.config/media-core|\.local/share/media-core|media-core-rust-live)' -- 'player/*/tests/' >&2; then
  echo "real state path referenced in tests" >&2
  fail=1
fi

exit "$fail"
