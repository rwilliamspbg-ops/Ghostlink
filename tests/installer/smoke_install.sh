#!/usr/bin/env bash
# Installer smoke test: clean-temp full-bundle install + real start/stop,
# and (optional) a CLI-only install that must NOT include the gateway/GUI.
#
# Usage:
#   tests/installer/smoke_install.sh --bundle /path/to/full-bundle [--with-cli] [--keep]
#
# --bundle   Directory produced by `bash scripts/release_bundle.sh DIR unsigned`
#            (contains ghost-link, control-plane, gui/dist, optional SHA256SUMS)
# --with-cli Also exercise the default CLI-only path from GitHub Releases
#            (requires network; pins the latest release unless VERSION is set)
# --keep     Keep the temporary install directory for inspection
#
# Exit codes: 0 all phases passed, 1 at least one failure, 2 bad usage.

set -uo pipefail

BUNDLE=""
WITH_CLI=0
KEEP=0

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --bundle)
      [ $# -ge 2 ] || { echo "error: --bundle requires a path" >&2; exit 2; }
      BUNDLE="$2"
      shift 2
      ;;
    --with-cli)
      WITH_CLI=1
      shift
      ;;
    --keep)
      KEEP=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      exit 2
      ;;
  esac
done

[ -n "$BUNDLE" ] || { echo "error: --bundle is required" >&2; exit 2; }
# Accept canonical names (release_bundle.sh with no suffix) or
# platform-suffixed names (a build directory with a suffix).
has_full=0
if [ -f "$BUNDLE/ghost-link" ] && [ -f "$BUNDLE/control-plane" ] && [ -f "$BUNDLE/gui/dist/index.html" ]; then
  has_full=1
elif ls "$BUNDLE"/ghost-link-* >/dev/null 2>&1 \
  && ls "$BUNDLE"/control-plane-* >/dev/null 2>&1 \
  && [ -f "$BUNDLE/gui/dist/index.html" ]; then
  has_full=1
fi
[ "$has_full" -eq 1 ] || {
  echo "error: $BUNDLE is not a full bundle (need ghost-link/control-plane and gui/dist/index.html; canonical or platform-suffixed names)" >&2
  exit 2
}

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALL_SH="$REPO_ROOT/scripts/install.sh"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/ghostlink-smoke.XXXXXX")"
FAILURES=0
PASSES=0
FULL_DIR="$WORK/full"
CLI_DIR="$WORK/cli"
CP_PORT=""
API_PORT=""

cleanup() {
  # Never leave a smoke server behind, even on failure.
  if [ -x "$FULL_DIR/ghostlink-studio.sh" ]; then
    "$FULL_DIR/ghostlink-studio.sh" stop >/dev/null 2>&1 || true
  fi
  if [ "$KEEP" -eq 0 ]; then
    rm -rf "$WORK"
  else
    echo "kept: $WORK"
  fi
}
trap cleanup EXIT INT TERM

pass() { PASSES=$((PASSES + 1)); printf 'PASS  %s\n' "$*"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$*" >&2; }

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

wait_http() {
  # wait_http URL timeout_s
  local url="$1" limit="${2:-30}" i=0
  while [ "$i" -lt "$((limit * 4))" ]; do
    curl -fsS -m 2 -o /dev/null "$url" 2>/dev/null && return 0
    sleep 0.25
    i=$((i + 1))
  done
  return 1
}

port_open() {
  curl -fsS -m 2 -o /dev/null "$1" 2>/dev/null
}

echo "== full bundle install =="
if GHOSTLINK_INSTALL_DIR="$FULL_DIR" sh "$INSTALL_SH" --full --bundle-dir "$BUNDLE" >"$WORK/full-install.log" 2>&1; then
  pass "full install exits 0"
else
  fail "full install exited non-zero"
  sed -n '1,80p' "$WORK/full-install.log" >&2
fi

for f in ghost-link control-plane ghostlink-studio.sh; do
  if [ -x "$FULL_DIR/$f" ]; then pass "installed executable: $f"; else fail "missing/not executable: $f"; fi
done
if [ -f "$FULL_DIR/gui/dist/index.html" ]; then pass "GUI dist present (gui/dist/index.html)"; else fail "GUI dist missing"; fi

if [ -x "$FULL_DIR/ghost-link" ]; then
  if "$FULL_DIR/ghost-link" --help >/dev/null 2>&1; then pass "ghost-link --help exits 0"; else fail "ghost-link --help failed"; fi
fi
if [ -x "$FULL_DIR/control-plane" ]; then
  # control-plane has no --help and would block; verify the ELF/PE sanity + version-less start is covered by the smoke below.
  pass "control-plane present and executable"
fi

CP_PORT="$(free_port)"
API_PORT="$(free_port)"

echo "== start smoke (ports $CP_PORT/$API_PORT) =="
if "$FULL_DIR/ghostlink-studio.sh" start "$CP_PORT" "$API_PORT" >"$WORK/start.log" 2>&1; then
  pass "launcher start exits 0"
else
  fail "launcher start exited non-zero"
  sed -n '1,80p' "$WORK/start.log" >&2
fi

if wait_http "http://127.0.0.1:$API_PORT/health" 30; then
  pass "ghost-link /health responds on $API_PORT"
else
  fail "ghost-link /health did not respond on $API_PORT"
fi
if wait_http "http://127.0.0.1:$CP_PORT/health" 30; then
  pass "control-plane /health responds on $CP_PORT"
else
  fail "control-plane /health did not respond on $CP_PORT"
fi
if wait_http "http://127.0.0.1:$CP_PORT/" 30; then
  pass "control-plane serves the GUI at / (HTTP 200)"
else
  fail "control-plane did not serve the GUI at /"
fi

if [ -f "$FULL_DIR/api_key.txt" ]; then
  _code="$(curl -sS -m 5 -o /dev/null -w '%{http_code}' \
    -H "Authorization: Bearer $(cat "$FULL_DIR/api_key.txt")" \
    "http://127.0.0.1:$CP_PORT/v1/models" 2>/dev/null || true)"
  if [ "$_code" = "200" ]; then
    pass "control-plane proxies /v1/models with the API key (HTTP 200)"
  else
    fail "control-plane /v1/models with API key returned ${_code:-no response}"
  fi
else
  fail "api_key.txt was not generated by the API server"
fi

if "$FULL_DIR/ghostlink-studio.sh" status >"$WORK/status.log" 2>&1; then
  pass "launcher status exits 0 while running"
else
  fail "launcher status exited non-zero while running"
  sed -n '1,40p' "$WORK/status.log" >&2
fi

if "$FULL_DIR/ghostlink-studio.sh" restart >"$WORK/restart.log" 2>&1 && wait_http "http://127.0.0.1:$CP_PORT/health" 30; then
  pass "launcher restart keeps the stack healthy"
else
  fail "launcher restart failed or stack unhealthy after restart"
  sed -n '1,80p' "$WORK/restart.log" >&2
fi

if "$FULL_DIR/ghostlink-studio.sh" stop >"$WORK/stop.log" 2>&1; then
  pass "launcher stop exits 0"
else
  fail "launcher stop exited non-zero"
  sed -n '1,80p' "$WORK/stop.log" >&2
fi

sleep 1
if port_open "http://127.0.0.1:$API_PORT/health"; then
  fail "API port still accepting connections after stop"
else
  pass "API port closed after stop"
fi
if port_open "http://127.0.0.1:$CP_PORT/health"; then
  fail "control-plane port still accepting connections after stop"
else
  pass "control-plane port closed after stop"
fi
if "$FULL_DIR/ghostlink-studio.sh" status >/dev/null 2>&1; then
  fail "launcher status reports running after stop"
else
  pass "launcher status exits non-zero after stop"
fi

if [ "$WITH_CLI" -eq 1 ]; then
  echo "== CLI-only install (default mode) =="
  if GHOSTLINK_INSTALL_DIR="$CLI_DIR" VERSION="${VERSION:-v3.0.1}" sh "$INSTALL_SH" >"$WORK/cli-install.log" 2>&1; then
    pass "CLI-only install exits 0"
  else
    fail "CLI-only install exited non-zero"
    sed -n '1,80p' "$WORK/cli-install.log" >&2
  fi
  if [ -x "$CLI_DIR/ghost-link" ]; then pass "CLI-only install provides ghost-link"; else fail "CLI-only install missing ghost-link"; fi
  if [ ! -e "$CLI_DIR/control-plane" ]; then pass "CLI-only install does not install control-plane"; else fail "CLI-only install unexpectedly installed control-plane"; fi
  if [ ! -e "$CLI_DIR/gui" ]; then pass "CLI-only install does not install GUI"; else fail "CLI-only install unexpectedly installed GUI"; fi
  if [ ! -e "$CLI_DIR/ghostlink-studio.sh" ]; then pass "CLI-only install does not install the launcher"; else fail "CLI-only install unexpectedly installed the launcher"; fi
  if [ -x "$CLI_DIR/ghost-link" ] && "$CLI_DIR/ghost-link" --help >/dev/null 2>&1; then
    pass "CLI-only ghost-link --help exits 0"
  else
    fail "CLI-only ghost-link --help failed"
  fi
fi

echo
echo "RESULT: $PASSES passed, $FAILURES failed"
if [ "$FAILURES" -ne 0 ]; then
  echo "Logs: $WORK (kept for inspection)"
  exit 1
fi
exit 0