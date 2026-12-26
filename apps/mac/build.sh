#!/bin/bash
# Builds Media Core for macOS (Apple Silicon): the player (player/mac, Rust),
# the SwiftUI app (apps/mac/), and "Media Core.app" in apps/mac/build/, ad-hoc signed. Needs an
# Apple Silicon Mac with Xcode 16 or later (or its command line tools) and Rust.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out="$here/build"
app="$out/Media Core.app"
version=$(grep -m1 '^version' "$root/Cargo.toml" | cut -d'"' -f2)
build=${BUILD_NUMBER:-$(git -C "$root" rev-list --count HEAD 2>/dev/null || echo 1)}
export MACOSX_DEPLOYMENT_TARGET=15.0

echo "== The player (Rust, arm64)"
(cd "$root" && cargo build --release -p player-mac)
export CORE_PLAYER_LIB_DIR="$root/target/release"

echo "== Media Core (Swift, arm64)"
(cd "$here" && swift build -c release)
bin="$(cd "$here" && swift build -c release --show-bin-path)/MediaCore"

echo "== Media Core.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/Media Core"
sed -e "s/__VERSION__/$version/" -e "s/__BUILD__/$build/" "$here/Resources/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

iconset="$out/AppIcon.iconset"
rm -rf "$iconset"
cp "$here"/Sources/MediaCore/Brand/*.png "$app/Contents/Resources/"
mkdir -p "$iconset"
for pt in 16 32 128 256 512; do
  for scale in 1 2; do
    suffix=""
    if [[ "$scale" == 2 ]]; then suffix="@2x"; fi
    sips -Z "$((pt * scale))" "$here/Resources/AppIcon.png" \
      --out "$iconset/icon_${pt}x${pt}${suffix}.png" >/dev/null
  done
done
iconutil -c icns -o "$app/Contents/Resources/AppIcon.icns" "$iconset"
rm -rf "$iconset"

# Frameworks a later build may bundle go in Contents/Frameworks.
if ! otool -l "$app/Contents/MacOS/Media Core" | grep -q '@executable_path/../Frameworks'; then
  install_name_tool -add_rpath '@executable_path/../Frameworks' "$app/Contents/MacOS/Media Core"
fi

# macOS gives an app its current look (Liquid Glass) by the SDK it says it was built with, and
# SwiftPM may write the oldest macOS supported there instead.
binary="$app/Contents/MacOS/Media Core"
vtool -set-build-version macos "$MACOSX_DEPLOYMENT_TARGET" "$(xcrun --show-sdk-version)" \
  -replace -output "$binary" "$binary"

codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict "$app"
echo "Built $app ($version, build $build)"
