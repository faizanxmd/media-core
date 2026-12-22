#!/usr/bin/env bash
# Builds libcoreplayer.so for the TV (32-bit ARM) and phones (64-bit ARM) into the Android
# player module's jniLibs. Gradle runs this before packaging; it also runs on its own.
#   player/android/build.sh [--debug] [--abi armeabi-v7a|arm64-v8a]...
set -euo pipefail
here="$(cd "$(dirname "$0")/../.." && pwd)"
out="$here/apps/android/player/src/main/jniLibs"
profile=release
abis=()
while [ $# -gt 0 ]; do
  case "$1" in
    --debug) profile=debug ;;
    --abi) abis+=("$2"); shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
[ ${#abis[@]} -gt 0 ] || abis=(armeabi-v7a arm64-v8a)

# The NDK: ANDROID_NDK_HOME, else the newest under the SDK (ANDROID_HOME or apps/android/local.properties).
ndk="${ANDROID_NDK_HOME:-}"
if [ -z "$ndk" ]; then
  sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  if [ -z "$sdk" ] && [ -f "$here/apps/android/local.properties" ]; then
    sdk="$(sed -n 's/^sdk.dir=//p' "$here/apps/android/local.properties")"
  fi
  ndk="$(ls -d "$sdk"/ndk/* 2>/dev/null | sort -V | tail -1 || true)"
fi
[ -d "$ndk" ] || { echo "no Android NDK found (set ANDROID_NDK_HOME)" >&2; exit 1; }
bin="$(ls -d "$ndk"/toolchains/llvm/prebuilt/*/bin | head -1)"
api=26
cargo="${CARGO:-$(command -v cargo || echo "$HOME/.cargo/bin/cargo")}"

build_abi() {
  local abi="$1" target cc var flag=()
  case "$abi" in
    armeabi-v7a) target=armv7-linux-androideabi; cc="$bin/armv7a-linux-androideabi$api-clang" ;;
    arm64-v8a)   target=aarch64-linux-android;   cc="$bin/aarch64-linux-android$api-clang" ;;
    *) echo "unknown abi $abi" >&2; return 2 ;;
  esac
  var="CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER"
  [ "$profile" = release ] && flag=(--release)
  env "$var=$cc" "CC_${target//-/_}=$cc" "AR_${target//-/_}=$bin/llvm-ar" \
    "$cargo" build --manifest-path "$here/Cargo.toml" -p player-android --target "$target" "${flag[@]}"
  mkdir -p "$out/$abi"
  cp "$here/target/$target/$profile/libcoreplayer.so" "$out/$abi/libcoreplayer.so"
  "$bin/llvm-strip" --strip-debug "$out/$abi/libcoreplayer.so"
  echo "built $out/$abi/libcoreplayer.so ($(du -h "$out/$abi/libcoreplayer.so" | cut -f1))"
}

if [ ${#abis[@]} -gt 1 ]; then
  pids=()
  for abi in "${abis[@]}"; do
    build_abi "$abi" &
    pids+=("$!")
  done
  for pid in "${pids[@]}"; do
    wait "$pid"
  done
else
  build_abi "${abis[0]}"
fi
