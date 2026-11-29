#!/usr/bin/env bash
# Core Player's gates, in one run, without a TV or an emulator:
#   1. format and lint (core, and the Android crate for both TV and phone ABIs)
#   2. every test, 64-bit (release) and 32-bit (debug: overflow checks on, as the TV's ARM is 32-bit),
#      the Android crate's too: its decoders run over a strict fake MediaCodec
#   3. the Android library built for both ABIs, its imports checked against Android 8 (API 26),
#      the oldest the apps install on: a newer NDK call would crash there at load time.
#   The tests include the torture runs (tests/torture.rs): a server failing at random, files
#   past 4 GiB, storms of commands on badly behaved hardware.
#   scripts/test-player.sh [--quick]   64-bit tests only
#   scripts/test-player.sh --soak N    the torture runs only, N times over with fresh seeds
#   scripts/test-player.sh --score     the scorecard only (timings against budgets; idle machine)
# Needs: rustup targets i686-unknown-linux-gnu, armv7-linux-androideabi, aarch64-linux-android;
# gcc-multilib (32-bit linking); an Android NDK (found as player/android/build.sh finds it).
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root/player"
export PATH="$HOME/.cargo/bin:$PATH"
cargo=(nice -n 19 cargo)
jobs=(-j2)
quick=0
step() { printf '\n== %s\n' "$*"; }
case "${1:-}" in
  --quick) quick=1 ;;
  --soak)
    step "torture, ${2:?--soak needs a count} rounds"
    CORE_TORTURE_ROUNDS="$2" "${cargo[@]}" test "${jobs[@]}" -p coreplayer --release --test torture
    exit ;;
  --score)
    step "scorecard"
    "${cargo[@]}" test "${jobs[@]}" -p coreplayer --release --test scorecard -- --ignored --nocapture
    exit ;;
esac
fail=0
bad() { echo "FAIL: $*" >&2; fail=1; }

step "format"
cargo fmt --all -- --check || bad "cargo fmt (run: cd player && cargo fmt --all)"

step "lint"
"${cargo[@]}" clippy "${jobs[@]}" -p coreplayer -p coreplayer-android --all-targets -q -- -D warnings || bad "clippy"

step "tests, 64-bit"
out="$("${cargo[@]}" test "${jobs[@]}" -p coreplayer -p coreplayer-android --release -q 2>&1)" || bad "64-bit tests"
grep -E "test result|FAILED|panicked" <<<"$out" || true

if [ $quick = 1 ]; then
  [ $fail = 0 ] && echo "quick gates passed"
  exit $fail
fi

step "tests, 32-bit"
"${cargo[@]}" test "${jobs[@]}" -p coreplayer -p coreplayer-android --target i686-unknown-linux-gnu -q >/dev/null 2>&1 \
  && echo "32-bit tests passed" || bad "32-bit tests"

# The NDK, as player/android/build.sh finds it.
ndk="${ANDROID_NDK_HOME:-}"
if [ -z "$ndk" ]; then
  sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  [ -z "$sdk" ] && [ -f "$root/android/local.properties" ] &&
    sdk="$(sed -n 's/^sdk.dir=//p' "$root/android/local.properties")"
  ndk="$(ls -d "$sdk"/ndk/* 2>/dev/null | sort -V | tail -1 || true)"
fi
if [ ! -d "$ndk" ]; then
  bad "no Android NDK: the Android library was not built or checked"
  exit $fail
fi
bin="$(ls -d "$ndk"/toolchains/llvm/prebuilt/*/bin | head -1)"
sysroot="$bin/../sysroot/usr/lib"
api=26

for pair in armv7-linux-androideabi:armv7a-linux-androideabi:arm-linux-androideabi \
            aarch64-linux-android:aarch64-linux-android:aarch64-linux-android; do
  IFS=: read -r target clang libdir <<<"$pair"
  cc="$bin/$clang$api-clang"
  var="CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER"
  step "Android library, $target"
  env "$var=$cc" "${cargo[@]}" clippy "${jobs[@]}" -p coreplayer-android --target "$target" -q -- -D warnings \
    || bad "clippy android $target"
  env "$var=$cc" "${cargo[@]}" build "${jobs[@]}" -p coreplayer-android --target "$target" --release -q \
    || { bad "build $target"; continue; }
  so="target/$target/release/libcoreplayer.so"
  # Every symbol the library imports must be in some API-26 system library it links.
  have="$(mktemp)"
  for lib in "$sysroot/$libdir/$api"/lib{c,m,dl,log,android,mediandk,nativewindow}.so; do
    "$bin/llvm-nm" -D --defined-only "$lib" 2>/dev/null | awk '{print $NF}'
  done | sed 's/@.*//' | sort -u >"$have"
  missing="$("$bin/llvm-nm" -D --undefined-only "$so" | awk '$1 != "w" {print $NF}' | sed 's/@.*//' |
    sort -u | comm -23 - "$have")"
  rm -f "$have"
  if [ -n "$missing" ]; then
    bad "$target imports symbols Android 8 (API $api) lacks:"
    echo "$missing" | sed 's/^/    /' >&2
  else
    echo "imports: all in API $api"
  fi
done

echo
if [ $fail = 0 ]; then echo "all player gates passed"; else echo "some player gates FAILED" >&2; fi
exit $fail
