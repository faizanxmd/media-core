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
  linux|darwin) ;;
  *) die "unsupported OS: $os (Linux and macOS only)" ;;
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

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

say "Downloading $ASSET..."
curl -fsSL "$BASE/$ASSET" -o "$TMP/$ASSET" || die "download failed ($BASE/$ASSET)"
curl -fsSL "$BASE/SHA256SUMS" -o "$TMP/SHA256SUMS" || die "failed to download SHA256SUMS"

want=$(awk -v f="$ASSET" '$2 == f || $2 == "*" f { print $1; exit }' "$TMP/SHA256SUMS")
[ -n "$want" ] || die "$ASSET not found in SHA256SUMS"

if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$TMP/$ASSET" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  got=$(shasum -a 256 "$TMP/$ASSET" | awk '{print $1}')
else
  die "sha256sum or shasum is required to verify the download"
fi
[ "$got" = "$want" ] || die "checksum mismatch for $ASSET (expected $want, got $got)"

mkdir -p "$BIN_DIR" "$STATE_DIR" "$CONF_DIR" "$MEDIA_ROOT/Movies" "$MEDIA_ROOT/TV Shows"
install_bin="$BIN_DIR/core-engine"
cp "$TMP/$ASSET" "$install_bin.tmp"
chmod 755 "$install_bin.tmp"
ver=$("$install_bin.tmp" --version) || die "cannot run the downloaded engine"
case "$ver" in
  "core-engine "?*) ;;
  *) die "cannot determine the downloaded engine version" ;;
esac
mv "$install_bin.tmp" "$install_bin"
say "Installed $ver to $install_bin"

if [ "$os" = "linux" ] && command -v systemctl >/dev/null 2>&1 && systemctl --user show --property=Version >/dev/null 2>&1; then
  UNIT_DIR="$HOME/.config/systemd/user"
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
    say "When playback and downloads are idle, run: systemctl --user restart $unit"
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
