#!/bin/bash
# Builds Media Core for macOS: Core Player's engine (player/macos, Rust), the SwiftUI app
# (macos/), and "Media Core.app" in macos/build/, ad-hoc signed. Needs a Mac with Xcode 16 or
# later (or its command line tools) and Rust.
#
#   macos/build.sh                 release build for this Mac
#   UNIVERSAL=1 macos/build.sh     Apple silicon and Intel (rustup target add x86_64-apple-darwin)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
out="$here/build"
app="$out/Media Core.app"
version=$(grep -m1 '^version' "$root/player/Cargo.toml" | cut -d'"' -f2)
build=${BUILD_NUMBER:-$(git -C "$root" rev-list --count HEAD 2>/dev/null || echo 1)}
export MACOSX_DEPLOYMENT_TARGET=15.0

echo "== Core Player engine (Rust)"
if [ "${UNIVERSAL:-0}" = 1 ]; then
  for t in aarch64-apple-darwin x86_64-apple-darwin; do
    (cd "$root/player" && cargo build --release -p coreplayer-macos --target "$t")
  done
  libdir="$root/player/target/universal-apple-darwin/release"
  mkdir -p "$libdir"
  lipo -create -output "$libdir/libcoreplayer_macos.a" \
    "$root/player/target/aarch64-apple-darwin/release/libcoreplayer_macos.a" \
    "$root/player/target/x86_64-apple-darwin/release/libcoreplayer_macos.a"
  swift_args=(-c release --arch arm64 --arch x86_64)
else
  (cd "$root/player" && cargo build --release -p coreplayer-macos)
  libdir="$root/player/target/release"
  swift_args=(-c release)
fi
export CORE_PLAYER_LIB_DIR="$libdir"

echo "== Media Core (Swift)"
(cd "$here" && swift build "${swift_args[@]}")
bin="$(cd "$here" && swift build "${swift_args[@]}" --show-bin-path)/MediaCore"

echo "== Media Core.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/Media Core"
sed -e "s/__VERSION__/$version/" -e "s/__BUILD__/$build/" "$here/Resources/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

iconset="$out/AppIcon.iconset"
rm -rf "$iconset"
swift "$here/scripts/make_icon.swift" "$iconset"
iconutil -c icns -o "$app/Contents/Resources/AppIcon.icns" "$iconset"
rm -rf "$iconset"

# Frameworks a later build may bundle go in Contents/Frameworks.
if ! otool -l "$app/Contents/MacOS/Media Core" | grep -q '@executable_path/../Frameworks'; then
  install_name_tool -add_rpath '@executable_path/../Frameworks' "$app/Contents/MacOS/Media Core"
fi

codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict "$app"
echo "Built $app ($version, build $build)"
