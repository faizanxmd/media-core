#!/bin/sh
# Media Core one-line installer for core-engine (single Rust binary + embedded GUI Manager).
# Usage: curl -fsSL https://github.com/faizanxmd/media-core/releases/latest/download/install.sh | sh
# Env (optional): MEDIA_CORE_VERSION (e.g. v2.0.0), MEDIA_CORE_ROOT (default: ~/Media)
set -eu

REPO="faizanxmd/media-core"
BIN_DIR="$HOME/.local/bin"
STATE_DIR="$HOME/.local/share/media-core"
CONF_DIR="$HOME/.config/media-core"
MEDIA_ROOT="${MEDIA_CORE_ROOT:-$HOME/Media}"

say() { printf '%s\n' "$*"; }
die() { printf 'media-core: %s\n' "$*" >&2; exit 1; }

os=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$os" in
  linux) ;;
  darwin) die "Server releases require Linux. For the macOS player, download Media-Core-macOS.dmg from GitHub Releases." ;;
  *) die "Server releases require Linux ($os is unsupported)." ;;
esac

# Existing Linux installations own their unit, wrapper, ports and library paths.
UNIT_DIR="$HOME/.config/systemd/user"
unit=
install_bin="$BIN_DIR/core-engine"
previous="$install_bin.previous"
for name in media-core.service media-core-engine.service; do
  if [ -e "$UNIT_DIR/$name" ]; then
    [ -z "$unit" ] || die "both Media Core user services exist. Resolve the conflict before updating"
    unit=$name
  fi
done

restart_hint() {
  say "When playback and downloads are idle, run: systemctl --user restart $unit"
}

case "${1:-}" in
  --rollback)
    [ -n "$unit" ] || die "no existing Media Core user service"
    [ -x "$previous" ] || die "no previous engine saved by this installer"
    "$previous" --version >/dev/null || die "cannot run the previous engine"
    mv -f "$previous" "$install_bin"
    say "Restored the previous engine binary. Library data was left unchanged."
    restart_hint
    exit 0
    ;;
  '') ;;
  *) die "usage: sh install.sh [--rollback]" ;;
esac

arch=$(uname -m)
case "$arch" in
  x86_64|amd64) arch="amd64" ;;
  aarch64|arm64) arch="arm64" ;;
  *) die "unsupported CPU architecture: $arch" ;;
esac

command -v curl >/dev/null 2>&1 || die "curl is required"

ASSET="core-engine-$os-$arch"
if [ -n "${MEDIA_CORE_VERSION:-}" ]; then
  BASE="https://github.com/$REPO/releases/download/$MEDIA_CORE_VERSION"
else
  BASE="https://github.com/$REPO/releases/latest/download"
fi

# Stage beside the installed binary so replacement is a single rename.
mkdir -p "$BIN_DIR"
stage=$(mktemp -d "$BIN_DIR/.core-engine.XXXXXX")
trap 'rm -rf "$stage"' EXIT
candidate="$stage/$ASSET"

say "Downloading $ASSET..."
curl -fsSL "$BASE/$ASSET" -o "$candidate" || die "download failed ($BASE/$ASSET)"
curl -fsSL "$BASE/SHA256SUMS" -o "$stage/SHA256SUMS" || die "failed to download SHA256SUMS"

want=$(awk -v f="$ASSET" '$2 == f || $2 == "*" f { print $1; exit }' "$stage/SHA256SUMS")
[ -n "$want" ] || die "$ASSET not found in SHA256SUMS"

if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$candidate" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  got=$(shasum -a 256 "$candidate" | awk '{print $1}')
else
  die "sha256sum or shasum is required to verify the download"
fi
[ "$got" = "$want" ] || die "checksum mismatch for $ASSET (expected $want, got $got)"

chmod 755 "$candidate"
ver=$("$candidate" --version) || die "cannot run the downloaded engine"
case "$ver" in
  "core-engine "?*) ;;
  *) die "cannot determine the downloaded engine version" ;;
esac
if [ -n "$unit" ]; then
  say "Keeping existing $unit and configuration."
  # Compare bytes because different builds can have the same version string.
  pid=$(systemctl --user show -p MainPID --value "$unit" 2>/dev/null || true)
  running="/proc/$pid/exe"
  if [ -f "$running" ]; then
    case "$(readlink "$running")" in
      "$install_bin"|"$install_bin (deleted)") ;;
      *) die "$unit is running a different executable. Check its configuration before updating" ;;
    esac
  fi
  if cmp -s "$candidate" "$install_bin"; then
    say "$ver is already installed."
    cmp -s "$running" "$install_bin" || restart_hint
    exit 0
  fi
  # A second update before restart must still roll back to the running build.
  old=$install_bin
  if [ -f "$running" ]; then old=$running; fi
  if [ -f "$old" ]; then
    cp "$old" "$stage/previous"
    chmod 755 "$stage/previous"
    mv -f "$stage/previous" "$previous"
  fi
else
  mkdir -p "$STATE_DIR" "$CONF_DIR" "$MEDIA_ROOT/Movies" "$MEDIA_ROOT/TV Shows"
fi
mv -f "$candidate" "$install_bin"
say "Installed $ver to $install_bin"
if [ -n "$unit" ]; then
  restart_hint
  exit 0
fi

if command -v systemctl >/dev/null 2>&1 && systemctl --user show --property=Version >/dev/null 2>&1; then
  mkdir -p "$UNIT_DIR"
  cat > "$UNIT_DIR/media-core.service" <<EOF
[Unit]
Description=Media Core Engine
After=network-online.target

[Service]
EnvironmentFile=-%h/.config/media-core/engine.env
ExecStart=$install_bin --root "$MEDIA_ROOT" --state "$STATE_DIR" --http 0.0.0.0:8790 --listen 0.0.0.0:8791 --setup-code
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
EOF
  systemctl --user daemon-reload
  unit=media-core.service
  systemctl --user enable "$unit" >/dev/null
  active=no
  if systemctl --user is-active --quiet "$unit"; then
    active=yes
  else
    systemctl --user start "$unit" || die "could not start $unit. Check journalctl --user -u $unit"
  fi

  # The running process may still hold the previous executable. Check its
  # compact hello response separately from the version on disk.
  running=
  attempts=15
  while [ "$attempts" -gt 0 ]; do
    if hello=$(curl --noproxy '*' -fsS --max-time 2 http://127.0.0.1:8790/api/v1/hello 2>/dev/null) &&
       systemctl --user is-active --quiet "$unit"; then
      case "$hello" in
        *'"api":1,'*|*'"api":1}'*)
          case "$hello" in
            *'"core_port":'*)
              running=$(printf '%s\n' "$hello" | sed -n 's/.*"version":"\([a-zA-Z0-9.+_-]*\)".*/\1/p')
              [ -z "$running" ] || break
              ;;
          esac
          ;;
      esac
    fi
    attempts=$((attempts - 1))
    if [ "$attempts" -gt 0 ]; then sleep 1; fi
  done
  [ -n "$running" ] || die "engine readiness check failed on port 8790. Check journalctl --user -u $unit"
  say "Running core-engine $running"
  if [ "core-engine $running" != "$ver" ]; then
    [ "$active" = yes ] || die "unexpected version on port 8790. Check systemctl --user status $unit"
    say "Update pending. The existing engine was left running to avoid interrupting playback."
    restart_hint
  fi
  lan_ip=$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src") {print $(i+1); exit}}' || true)
  host="${lan_ip:-localhost}"
  say ""
  say "  GUI Manager: http://$host:8790/"
  if [ "$active" = no ]; then
    say "  Library:     $MEDIA_ROOT"
    pid=$(systemctl --user show -p MainPID --value "$unit")
    code=$(journalctl --user -u "$unit" "_PID=$pid" -n 20 --no-pager 2>/dev/null | awk '/setup code:/ {c=$NF} END {print c}' || true)
    if [ -n "$code" ]; then
      say "  Setup code:  $code"
    fi
  fi
  say ""
  say "Tip: run 'sudo loginctl enable-linger ${USER:-$(id -un)}' so Media Core keeps running after logout."
else
  say ""
  say "Start Media Core with:"
  say "  $install_bin --root \"$MEDIA_ROOT\" --state \"$STATE_DIR\" --setup-code"
  say "Then open http://localhost:8790/ in your browser."
fi
