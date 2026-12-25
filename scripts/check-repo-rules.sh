#!/usr/bin/env bash
# Mechanical checks replacing prose rules:
#   1. No broken relative markdown links in tracked *.md files.
#   2. No stale references to the deleted Go engine/ server in tracked *.md files (except CHANGELOG.md).
#   3. No real user state paths in Rust integration tests under any package's tests/.
#      Nor leave servers running.
#   4. The server and the player never use each other (tests may), and the Planner only decides.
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
if git grep -nE '(\.config/media-core|\.local/share/media-core|media-core-rust-live)' -- '*/tests/' >&2; then
  echo "real state path referenced in tests" >&2
  fail=1
fi

# 3b. Tests start servers with the helpers that stop them: hundreds left running use up the threads
if git grep -nE '(Server|Http)::bind' -- 'server/tests/suite/' >&2; then
  echo "use start_server and serve_http (server/tests/util), which stop when the test ends" >&2
  fail=1
fi

# 4. Who may use whom: the packages a package is built from, tests aside
uses() { sed -n '/^\[dependencies\]/,/^\[/p' "$1" | grep -E "^($2) *=" ; }
if uses server/Cargo.toml 'playback|player-android|player-mac' >&2; then
  echo "the server uses the player: what both need goes in shared/" >&2
  fail=1
fi
for p in playback android mac; do
  if uses "player/$p/Cargo.toml" 'server' >&2; then
    echo "player/$p uses the server: what both need goes in shared/" >&2
    fail=1
  fi
done
for p in shared streaming; do
  if uses "$p/Cargo.toml" 'server|playback|player-android|player-mac' >&2; then
    echo "$p uses the server or the player: they use it" >&2
    fail=1
  fi
done
for f in planner film_map pieces manners journal; do
  if grep -nE '(std::(net|fs|thread)|Instant::now|SystemTime)' "streaming/src/$f.rs" >&2; then
    echo "streaming/src/$f.rs only decides: no network, disk or clock" >&2
    fail=1
  fi
done

exit "$fail"
