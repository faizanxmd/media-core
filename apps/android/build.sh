#!/bin/bash
# Build the TV app and publish it where the engine serves it (the app updates
# itself from /api/v1/app.apk), or build the separate phone app.
# Usage: apps/android/build.sh [--install <tv-ip>] | apps/android/build.sh --phone | apps/android/build.sh --both
#   --install: also push it to a device over adb (TV: Developer options > Network debugging)
#   --phone:   build the phone app instead -> $OUT/media-core-phone.apk
# Env (all optional): ANDROID_HOME, JAVA_HOME, GRADLE, MEDIA_CORE_APK_DIR
set -euo pipefail
cd "$(dirname "$0")"

# Android SDK: $ANDROID_HOME, else the usual Linux / macOS locations
if [ -z "${ANDROID_HOME:-}" ]; then
  for d in "$HOME/android/sdk" "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
    [ -d "$d" ] && ANDROID_HOME="$d" && break
  done
fi
[ -n "${ANDROID_HOME:-}" ] || { echo "no Android SDK: set ANDROID_HOME to the Android SDK directory" >&2; exit 1; }
export ANDROID_HOME
# JDK 17
if [ -z "${JAVA_HOME:-}" ] && [ -d /usr/lib/jvm/java-17-openjdk-amd64 ]; then
  export JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64
fi
# a local Gradle 8.14.3 if there is one, else the wrapper downloads it
if [ -z "${GRADLE:-}" ]; then
  GRADLE=./gradlew
  [ -x "$HOME/android/gradle-8.14.3/bin/gradle" ] && GRADLE="$HOME/android/gradle-8.14.3/bin/gradle"
fi

# One signing key forever, so updates install over the old app. Copy
# ~/.config/media-core/app.jks + app.jks.pass from the machine that holds the key; never make a new one
# by accident, or the TV and phone refuse the update.
CONF="$HOME/.config/media-core"
export MEDIA_CORE_KEYSTORE="$CONF/app.jks"
if [ ! -f "$MEDIA_CORE_KEYSTORE" ] || [ ! -f "$CONF/app.jks.pass" ]; then
  if [ "${MEDIA_CORE_NEW_KEY:-}" != 1 ]; then
    echo "no signing key in $CONF (app.jks + app.jks.pass)." >&2
    echo "Copy both from the machine that holds the key into $CONF/" >&2
    echo "Only for a brand-new install (apps signed with the old key must be uninstalled): MEDIA_CORE_NEW_KEY=1 $0 $*" >&2
    exit 1
  fi
  mkdir -p "$CONF"; umask 077
  head -c 24 /dev/urandom | base64 | tr -d '/+=' > "$CONF/app.jks.pass"
  keytool -genkeypair -keystore "$MEDIA_CORE_KEYSTORE" -alias media-core -keyalg RSA -keysize 3072 -validity 20000 \
    -storepass "$(cat "$CONF/app.jks.pass")" -keypass "$(cat "$CONF/app.jks.pass")" -dname "CN=media-core" >/dev/null
  umask 022
fi
export MEDIA_CORE_KS_PASS="$(cat "$CONF/app.jks.pass")"

# Versions follow the engine's release tag vX.Y.Z: versionName X.Y.Z and versionCode
# X*10000000 + Y*100000 + Z*1000 + N. N is 0 on the tag itself; a build after it has N = commits since
# the tag (at most 999) and the name X.Y.Z-dev.N. The release workflow sets VCODE and VNAME itself.
if [ -z "${VCODE:-}" ] || [ -z "${VNAME:-}" ]; then
  desc=$(git describe --tags --match 'v[0-9]*' --long 2>/dev/null || echo v1.1.0-$(git rev-list --count HEAD 2>/dev/null || echo 1)-g0)
  tag=${desc%-*-g*}; n=${desc%-g*}; n=${n##*-}
  IFS=. read -r X Y Z <<< "${tag#v}"; Z=${Z%%-*}
  [ "$n" -gt 999 ] && n=999
  VCODE=$(( X*10000000 + Y*100000 + Z*1000 + n ))
  VNAME="$X.$Y.$Z"; [ "$n" -gt 0 ] && VNAME="$VNAME-dev.$n"
fi
OUT="${MEDIA_CORE_APK_DIR:-$HOME/.local/share/media-core/app}"   # the engine serves the TV APK from here
mkdir -p "$OUT"

read -r -a extra_gradle <<< "${GRADLE_ARGS:-}"

publish_apk() {
  local src="$1" dst="$2" meta="$3" label="$4"
  cp "$src" "$OUT/$dst.tmp" && mv "$OUT/$dst.tmp" "$OUT/$dst"
  printf '{"version_code":%s,"version_name":"%s","size":%s}\n' "$VCODE" "$VNAME" "$(wc -c < "$OUT/$dst" | tr -d ' ')" > "$OUT/$meta"
  echo "built $label $VNAME ($VCODE), $(du -h "$OUT/$dst" | cut -f1) -> $OUT/$dst"
}

if [ "${1:-}" = "--both" ]; then
  nice -n 10 "$GRADLE" --no-daemon "${extra_gradle[@]}" -q -Pabis=armeabi-v7a,arm64-v8a :tv:assembleRelease :phone:assembleRelease -Pvcode="$VCODE" -Pvname="$VNAME"
  publish_apk tv/build/outputs/apk/release/tv-release.apk media-core.apk media-core.json tv
  publish_apk phone/build/outputs/apk/release/phone-release.apk media-core-phone.apk media-core-phone.json phone
  exit 0
fi

if [ "${1:-}" = "--phone" ]; then
  nice -n 10 "$GRADLE" --no-daemon "${extra_gradle[@]}" -q -Pabis=arm64-v8a :phone:assembleRelease -Pvcode="$VCODE" -Pvname="$VNAME"
  publish_apk phone/build/outputs/apk/release/phone-release.apk media-core-phone.apk media-core-phone.json phone
  exit 0
fi

nice -n 10 "$GRADLE" --no-daemon "${extra_gradle[@]}" -q -Pabis=armeabi-v7a :tv:assembleRelease -Pvcode="$VCODE" -Pvname="$VNAME"
publish_apk tv/build/outputs/apk/release/tv-release.apk media-core.apk media-core.json tv

if [ "${1:-}" = "--install" ] && [ -n "${2:-}" ]; then
  ADB=adb; command -v adb >/dev/null || ADB="$ANDROID_HOME/platform-tools/adb"
  "$ADB" connect "$2:5555" >/dev/null
  "$ADB" -s "$2:5555" install -r "$OUT/media-core.apk"
fi
