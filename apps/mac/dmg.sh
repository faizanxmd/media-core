#!/bin/bash
# Packs "Media Core.app" (made by build.sh) into a disk image to drag to Applications:
# apps/mac/build/Media-Core-macOS.dmg
set -euo pipefail
cd "$(dirname "$0")/build"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
ditto "Media Core.app" "$stage/Media Core.app"
ln -s /Applications "$stage/Applications"
hdiutil create -volname "Media Core" -srcfolder "$stage" -format ULFO -ov Media-Core-macOS.dmg
