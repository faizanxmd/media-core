#!/bin/sh
# Exercise the public installer with a disposable home and no network or service access.
set -eu
cd "$(dirname "$0")/.."
sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
export HOME="$sandbox/home" USER=tester TMPDIR="$sandbox"
export MEDIA_CORE_ROOT="$HOME/Media" MEDIA_CORE_VERSION=v2.0.0
mkdir "$sandbox/bin"
export PATH="$sandbox/bin:$PATH"
cat > "$sandbox/bin/uname" <<'SH'
#!/bin/sh
case "$1" in
  -s) echo "${OS:-Linux}" ;;
  -m) echo x86_64 ;;
esac
SH
cat > "$sandbox/bin/systemctl" <<'SH'
#!/bin/sh
set -eu
echo "$*" >> "$TMPDIR/actions"
case "$2" in
  show|status) [ "$SCENARIO" != manual ] || exit 1; echo 123 ;;
  daemon-reload|enable) ;;
  is-active) [ "$SCENARIO" != crashed ] && [ -f "$TMPDIR/active" ] ;;
  start) [ "$SCENARIO" != failed ] || exit 1; touch "$TMPDIR/active" ;;
  *) exit 1 ;;
esac
SH
cat > "$sandbox/bin/curl" <<'SH'
#!/bin/sh
set -eu
case "$*" in
  *127.0.0.1:8790/api/v1/hello*)
    echo probe >> "$TMPDIR/actions"
    case "$SCENARIO" in
      delayed) [ "$(grep -c probe "$TMPDIR/actions")" -ge 3 ] || exit 7 ;;
      timeout) exit 7 ;;
      invalid) echo '{"version":"2.0.0"}'; exit ;;
      reordered) printf '{"version":"2.0.0","core_port":8791,"api":1}\n'; exit ;;
      update|wrong) version=1.0.0 ;;
      *) version=2.0.0 ;;
    esac
    printf '{"api":1,"core_port":8791,"lan":[],"name":"Test","pair":true,"version":"%s"}\n' "${version:-2.0.0}"
    ;;
  *SHA256SUMS*) (cd "$(dirname "$4")" && sha256sum core-engine-*) > "$4" ;;
  *core-engine-*)
    printf '%s\n' '#!/bin/sh' 'echo "core-engine 2.0.0"' > "$4"
    ;;
  *) exit 1 ;;
esac
SH
for tool in ip journalctl sleep; do
  printf '%s\n' '#!/bin/sh' 'exit 0' > "$sandbox/bin/$tool"
done
chmod +x "$sandbox/bin/"*

run_case() {
  export SCENARIO="$1" OS=Linux
  rm -rf "$HOME"
  rm -f "$sandbox/active"
  : > "$sandbox/actions"
  case "$1" in
    update|current) touch "$sandbox/active" ;;
    mac) OS=Darwin ;;
  esac
  result=0
  sh install.sh > "$sandbox/output" 2>&1 || result=$?
  if [ "$result" != "$2" ] || ! grep -Fq "$3" "$sandbox/output"; then
    echo "Unexpected result for $1 ($result)" >&2
    cat "$sandbox/output" "$sandbox/actions" >&2
    exit 1
  fi
  grep -Fq 'Installed core-engine 2.0.0' "$sandbox/output"
  if grep -Eq 'restart|stop|--now' "$sandbox/actions"; then exit 1; fi
  case "$1" in
    update|current) if grep -q ' start ' "$sandbox/actions"; then exit 1; fi ;;
    manual|mac) if grep -q 'probe' "$sandbox/actions"; then exit 1; fi ;;
    *) grep -q ' start ' "$sandbox/actions" ;;
  esac
  if [ "$2" != 0 ] && grep -q 'GUI Manager' "$sandbox/output"; then exit 1; fi
  echo "ok - $1"
}

run_case fresh 0 'Running core-engine 2.0.0'
run_case reordered 0 'Running core-engine 2.0.0'
run_case delayed 0 'Running core-engine 2.0.0'
run_case update 0 'Running core-engine 1.0.0'
grep -Fq 'systemctl --user restart media-core.service' "$sandbox/output"
run_case current 0 'Running core-engine 2.0.0'
if grep -q 'restart' "$sandbox/output"; then exit 1; fi
run_case failed 1 'could not start'
run_case crashed 1 'readiness'
run_case timeout 1 'readiness'
run_case invalid 1 'readiness'
run_case wrong 1 'unexpected version'
run_case manual 0 'Start Media Core with'
run_case mac 0 'Start Media Core with'
