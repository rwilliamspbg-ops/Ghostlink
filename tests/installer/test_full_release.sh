#!/usr/bin/env bash
# Regression tests for the full-stack release bundle and `install.sh --full`.
#
# Builds (or reuses) a full bundle with scripts/release_bundle.sh, serves a
# fake GitHub release directory over localhost, then checks:
#   - the full archive layout, MANIFEST and internal SHA256SUMS (validator)
#   - `install.sh --full` from published full assets, then real start/stop
#   - --bundle-file and --bundle-url paths
#   - local bundle directories, including platform-suffixed binary names
#   - fail-closed behavior: missing full asset, missing checksum, tampered
#     archive, tampered internal file, missing/unsafe sums, missing GUI
#   - the CLI-only default still installs only ghost-link (no control-plane,
#     GUI or launcher)
#
# Usage:
#   tests/installer/test_full_release.sh [--keep] [--build-dir DIR]
#
# --build-dir DIR reuse a release_bundle.sh output directory (must contain the
# CLI assets and ghostlink-full-<platform>.tar.gz/.tar.xz +
# SHA256SUMS-full-<platform>) instead of rebuilding.
#
# Exit codes: 0 all passed, 1 at least one failure, 2 bad usage.

set -uo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALL_SH="$REPO_ROOT/scripts/install.sh"
RELEASE_BUNDLE="$REPO_ROOT/scripts/release_bundle.sh"
VALIDATOR="$REPO_ROOT/tests/installer/verify_full_bundle.sh"

BUILD=1
BUILD_DIR_IN=""
KEEP=0

usage() {
  sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --keep)
      KEEP=1
      shift
      ;;
    --build-dir)
      [ $# -ge 2 ] || { echo "error: --build-dir requires a path" >&2; exit 2; }
      BUILD=0
      BUILD_DIR_IN="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      exit 2
      ;;
  esac
done

PASSES=0
FAILURES=0
WORK="$(mktemp -d "${TMPDIR:-/tmp}/ghostlink-full-test.XXXXXX")"
HTTP_PID=""
POS=""

pass() { PASSES=$((PASSES + 1)); printf 'PASS  %s\n' "$*"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$*" >&2; }

cleanup() {
  if [ -n "$POS" ] && [ -x "$POS/ghostlink-studio.sh" ]; then
    "$POS/ghostlink-studio.sh" stop >/dev/null 2>&1 || true
  fi
  if [ -n "$HTTP_PID" ]; then
    kill "$HTTP_PID" 2>/dev/null || true
  fi
  if [ "$KEEP" -eq 0 ]; then
    rm -rf "$WORK"
  else
    printf 'kept: %s\n' "$WORK"
  fi
}
trap cleanup EXIT INT TERM

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

wait_http() {
  local url="$1" limit="${2:-30}" i=0
  while [ "$i" -lt "$((limit * 4))" ]; do
    curl -fsS -m 2 -o /dev/null "$url" 2>/dev/null && return 0
    sleep 0.25
    i=$((i + 1))
  done
  return 1
}

# --- Platform naming (must match scripts/install.sh and the workflow) --------
case "$(uname -s)" in
  Linux) PLATFORM_OS="ubuntu-latest" ;;
  Darwin) PLATFORM_OS="macos-latest" ;;
  *)
    echo "error: this test supports Linux/macOS only" >&2
    exit 2
    ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) PLATFORM_ARCH="" ;;
  arm64 | aarch64) PLATFORM_ARCH="-arm64" ;;
  *)
    echo "error: unsupported architecture $(uname -m)" >&2
    exit 2
    ;;
esac
PLATFORM="${PLATFORM_OS}${PLATFORM_ARCH}"
FULL_BASE="ghostlink-full-${PLATFORM}"
FULL_SUMS="SHA256SUMS-full-${PLATFORM}"

echo "platform: $PLATFORM"

# --- Syntax gates -----------------------------------------------------------
sh -n "$INSTALL_SH" || { fail "install.sh fails sh -n"; exit 1; }
bash -n "$RELEASE_BUNDLE" || { fail "release_bundle.sh fails bash -n"; exit 1; }
bash -n "$VALIDATOR" || { fail "verify_full_bundle.sh fails bash -n"; exit 1; }
pass "shell syntax checks (install.sh sh -n, release_bundle.sh/validator bash -n)"
if command -v shellcheck >/dev/null 2>&1; then
  if shellcheck -S warning "$INSTALL_SH" "$RELEASE_BUNDLE" "$VALIDATOR" >"$WORK/shellcheck.log" 2>&1; then
    pass "shellcheck (warning level)"
  else
    fail "shellcheck reported issues (see $WORK/shellcheck.log; kept with --keep)"
    sed -n '1,80p' "$WORK/shellcheck.log" >&2
  fi
else
  pass "shellcheck not installed (skipped)"
fi

# --- Build or locate the bundle ---------------------------------------------
if [ "$BUILD" -eq 1 ]; then
  echo "== building full bundle with scripts/release_bundle.sh =="
  if ! bash "$RELEASE_BUNDLE" "$WORK/build" unsigned "$PLATFORM" "" "$FULL_BASE" >"$WORK/build.log" 2>&1; then
    fail "release_bundle.sh build failed"
    sed -n '1,120p' "$WORK/build.log" >&2
    exit 1
  fi
  BUILD_DIR="$WORK/build"
else
  BUILD_DIR="$BUILD_DIR_IN"
  [ -d "$BUILD_DIR" ] || { echo "error: --build-dir not found: $BUILD_DIR" >&2; exit 2; }
fi

for f in \
  "ghost-link-${PLATFORM}" \
  "SHA256SUMS-${PLATFORM}" \
  "${FULL_BASE}.tar.gz" \
  "$FULL_SUMS"; do
  [ -e "$BUILD_DIR/$f" ] || fail "build output missing: $f"
done
if [ "$FAILURES" -ne 0 ]; then
  echo "RESULT: $PASSES passed, $FAILURES failed" >&2
  exit 1
fi
pass "release_bundle.sh produced CLI assets, full tar.gz and full checksum"
if [ -e "$BUILD_DIR/${FULL_BASE}.tar.xz" ]; then
  pass "release_bundle.sh also produced full tar.xz"
else
  echo "note: full tar.xz not produced (xz unavailable); continuing with tar.gz"
fi

bash "$VALIDATOR" "$BUILD_DIR/${FULL_BASE}.tar.gz" >"$WORK/validate-gz.log" 2>&1 \
  && pass "validator accepts full tar.gz (layout, sums, required assets)" \
  || { fail "validator rejected full tar.gz"; sed -n '1,80p' "$WORK/validate-gz.log" >&2; }

if [ -e "$BUILD_DIR/${FULL_BASE}.tar.xz" ]; then
  bash "$VALIDATOR" "$BUILD_DIR/${FULL_BASE}.tar.xz" >"$WORK/validate-xz.log" 2>&1 \
    && pass "validator accepts full tar.xz" \
    || { fail "validator rejected full tar.xz"; sed -n '1,80p' "$WORK/validate-xz.log" >&2; }
fi

mkdir -p "$WORK/extracted"
tar -xzf "$BUILD_DIR/${FULL_BASE}.tar.gz" -C "$WORK/extracted"
bash "$VALIDATOR" "$WORK/extracted" >"$WORK/validate-dir.log" 2>&1 \
  && pass "validator accepts extracted full bundle (canonical layout)" \
  || { fail "validator rejected extracted full bundle"; sed -n '1,80p' "$WORK/validate-dir.log" >&2; }

[ -f "$WORK/extracted/MANIFEST.txt" ] || fail "full archive is missing MANIFEST.txt"
pass "full archive contains MANIFEST.txt"

# The full checksum file must cover every archive that was produced.
awk '{ n=$NF; sub(/^\*/, "", n); sub(/^\.\//, "", n); print n }' "$BUILD_DIR/$FULL_SUMS" | sort >"$WORK/full-sums-names"
: >"$WORK/expected-names"
printf '%s\n' "${FULL_BASE}.tar.gz" >>"$WORK/expected-names"
if [ -e "$BUILD_DIR/${FULL_BASE}.tar.xz" ]; then
  printf '%s\n' "${FULL_BASE}.tar.xz" >>"$WORK/expected-names"
fi
sort -u "$WORK/expected-names" -o "$WORK/expected-names"
if ! diff -u "$WORK/expected-names" "$WORK/full-sums-names" >"$WORK/sums-diff.log"; then
  fail "SHA256SUMS-full does not match the published archives"
  cat "$WORK/sums-diff.log" >&2
else
  pass "SHA256SUMS-full covers both full archives"
fi

# The CLI-only manifest must not contain the full archives, and the full
# manifest must not contain CLI-only assets; both must cover the full stack.
MAIN_SUMS="$BUILD_DIR/SHA256SUMS-${PLATFORM}"
if grep -q 'ghostlink-full' "$MAIN_SUMS"; then
  fail "CLI-only SHA256SUMS includes full archives"
else
  pass "CLI-only SHA256SUMS excludes full archives"
fi
if grep -qE '(^| )(\./)?(ghost-link-|control-plane-|gui/)' "$BUILD_DIR/$FULL_SUMS"; then
  fail "full SHA256SUMS includes CLI-only assets"
else
  pass "full SHA256SUMS contains only full archives"
fi
for required in "./ghost-link-${PLATFORM}" "./control-plane-${PLATFORM}" "./gui/dist/index.html"; do
  grep -qF "$required" "$MAIN_SUMS" || fail "CLI-only SHA256SUMS missing $required"
done
pass "CLI-only SHA256SUMS covers CLI binaries and GUI"

# --- Fake GitHub release served over localhost --------------------------------
RELEASE="$WORK/release"
mkdir -p "$RELEASE"
cp "$BUILD_DIR/ghost-link-${PLATFORM}" "$RELEASE/"
cp "$BUILD_DIR/SHA256SUMS-${PLATFORM}" "$RELEASE/"
cp "$BUILD_DIR/${FULL_BASE}.tar.gz" "$RELEASE/"
cp "$BUILD_DIR/${FULL_BASE}.tar.xz" "$RELEASE/"
cp "$BUILD_DIR/$FULL_SUMS" "$RELEASE/"

# A suffixed build directory with the canonical manifest name, used to test
# --bundle-dir with platform-suffixed binary names.
BUILD_BUNDLE="$WORK/build-bundle"
mkdir -p "$BUILD_BUNDLE"
cp -R "$BUILD_DIR/ghost-link-${PLATFORM}" "$BUILD_DIR/control-plane-${PLATFORM}" "$BUILD_DIR/gui" "$BUILD_BUNDLE/"
cp "$BUILD_DIR/SHA256SUMS-${PLATFORM}" "$BUILD_BUNDLE/SHA256SUMS"

# Serve <root>/vtest/<asset> so install.sh's <base>/<tag>/<asset> URLs resolve.
SERVE_ROOT="$WORK/serve"
mkdir -p "$SERVE_ROOT/vtest"
cp "$RELEASE"/* "$SERVE_ROOT/vtest/"

PORT="$(free_port)"
URL_BASE="http://127.0.0.1:${PORT}"
python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$SERVE_ROOT" >"$WORK/http.log" 2>&1 &
HTTP_PID=$!
RELEASE_BASE="$URL_BASE"          # auto installs append /<tag>/<asset>
RELEASE_URL="$URL_BASE/vtest"     # explicit --bundle-url asset path
INSTALL_TAG="vtest"
for _ in $(seq 1 40); do
  curl -fsS -m 2 -o /dev/null "$RELEASE_URL/${FULL_BASE}.tar.gz" 2>/dev/null && break
  sleep 0.25
done
curl -fsS -m 2 -o /dev/null "$RELEASE_URL/${FULL_BASE}.tar.gz" 2>/dev/null \
  || { fail "local release server did not become ready"; exit 1; }
pass "served fake release with CLI + full assets on localhost"

run_install_full() {
  local base="$1" dest="$2"
  shift 2
  GHOSTLINK_RELEASE_BASE="$base" \
    VERSION="$INSTALL_TAG" \
    GHOSTLINK_INSTALL_DIR="$dest" \
    sh "$INSTALL_SH" --full "$@" >"$WORK/last-install.log" 2>&1
}

expect_fail() {
  local label="$1" pattern="$2" base="$3" tag="${4:-vtest}"
  shift 4
  local dest="$WORK/install-neg-$FAILURES"
  INSTALL_TAG="$tag"
  run_install_full "$base" "$dest" "$@"
  local rc=$?
  if [ "$rc" -eq 0 ]; then
    fail "$label: install unexpectedly succeeded"
    return
  fi
  if ! grep -qi -- "$pattern" "$WORK/last-install.log"; then
    fail "$label: expected error containing /$pattern/ but got:"
    sed -n '1,60p' "$WORK/last-install.log" >&2
    return
  fi
  pass "$label fails closed: $pattern"
}

assert_installed_files() {
  local dir="$1" label="$2"
  local ok=1
  for f in ghost-link control-plane ghostlink-studio.sh; do
    if [ -x "$dir/$f" ]; then
      :
    else
      fail "$label: missing/not executable: $f"
      ok=0
    fi
  done
  [ -f "$dir/gui/dist/index.html" ] || { fail "$label: missing gui/dist/index.html"; ok=0; }
  [ "$ok" -eq 1 ] && pass "$label: installed full stack (CLI, control-plane, GUI, launcher)"
}

assert_stack() {
  local dir="$1" label="$2"
  local cp_port api_port
  cp_port="$(free_port)"
  api_port="$(free_port)"
  if ! "$dir/ghostlink-studio.sh" start "$cp_port" "$api_port" >"$WORK/start.log" 2>&1; then
    fail "$label: launcher start failed"
    sed -n '1,80p' "$WORK/start.log" >&2
    return 1
  fi
  pass "$label: launcher start exits 0"

  local ok=1
  wait_http "http://127.0.0.1:$api_port/health" 30 || { fail "$label: ghost-link /health not ready"; ok=0; }
  wait_http "http://127.0.0.1:$cp_port/health" 30 || { fail "$label: control-plane /health not ready"; ok=0; }
  wait_http "http://127.0.0.1:$cp_port/" 30 || { fail "$label: control-plane did not serve GUI at /"; ok=0; }

  if [ -f "$dir/api_key.txt" ]; then
    local code
    code="$(curl -sS -m 5 -o /dev/null -w '%{http_code}' \
      -H "Authorization: Bearer $(cat "$dir/api_key.txt")" \
      "http://127.0.0.1:$cp_port/v1/models" 2>/dev/null || true)"
    if [ "$code" = "200" ]; then
      pass "$label: control-plane /v1/models with API key returns 200"
    else
      fail "$label: control-plane /v1/models with API key returned ${code:-no response}"
      ok=0
    fi
  else
    fail "$label: api_key.txt was not generated"
    ok=0
  fi

  if "$dir/ghostlink-studio.sh" status >/dev/null 2>&1; then
    pass "$label: launcher status reports running"
  else
    fail "$label: launcher status failed while running"
    ok=0
  fi

  "$dir/ghostlink-studio.sh" stop >/dev/null 2>&1 || true
  sleep 1
  if "$dir/ghostlink-studio.sh" status >/dev/null 2>&1; then
    fail "$label: launcher still reports running after stop"
    ok=0
  else
    pass "$label: launcher stop/status-after-stop fail closed correctly"
  fi

  [ "$ok" -eq 1 ]
}

# --- Positive: published full assets, default --full --------------------------
POS="$WORK/install-pos"
if run_install_full "$RELEASE_BASE" "$POS"; then
  pass "install.sh --full downloads and installs the published full bundle (exit 0)"
else
  fail "install.sh --full from published full assets failed"
  sed -n '1,120p' "$WORK/last-install.log" >&2
fi
if [ -x "$POS/ghost-link" ] && [ -x "$POS/control-plane" ] && [ -f "$POS/gui/dist/index.html" ]; then
  assert_installed_files "$POS" "published full install"
  assert_stack "$POS" "published full install"
else
  fail "published full install did not produce the full stack"
fi

# --- Positive: --bundle-file with the full tar.gz ------------------------------
FILE_INSTALL="$WORK/install-file"
if run_install_full "$RELEASE_BASE" "$FILE_INSTALL" --bundle-file "$BUILD_DIR/${FULL_BASE}.tar.gz"; then
  pass "install.sh --full --bundle-file accepts the full tar.gz (exit 0)"
  assert_installed_files "$FILE_INSTALL" "bundle-file install"
  assert_stack "$FILE_INSTALL" "bundle-file install"
else
  fail "install.sh --full --bundle-file failed"
  sed -n '1,120p' "$WORK/last-install.log" >&2
fi

# --- Positive: --bundle-url ---------------------------------------------------
URL_INSTALL="$WORK/install-url"
if run_install_full "$RELEASE_BASE" "$URL_INSTALL" --bundle-url "$RELEASE_URL/${FULL_BASE}.tar.gz"; then
  pass "install.sh --full --bundle-url downloads and installs the full bundle (exit 0)"
  assert_installed_files "$URL_INSTALL" "bundle-url install"
  assert_stack "$URL_INSTALL" "bundle-url install"
else
  fail "install.sh --full --bundle-url failed"
  sed -n '1,120p' "$WORK/last-install.log" >&2
fi

# --- Positive: local build directory with platform-suffixed binaries -----------
DIR_INSTALL="$WORK/install-dir"
if run_install_full "$RELEASE_BASE" "$DIR_INSTALL" --bundle-dir "$BUILD_BUNDLE"; then
  pass "install.sh --full --bundle-dir accepts a suffixed build directory (exit 0)"
  assert_installed_files "$DIR_INSTALL" "suffixed build-dir install"
  assert_stack "$DIR_INSTALL" "suffixed build-dir install"
else
  fail "install.sh --full --bundle-dir (suffixed build dir) failed"
  sed -n '1,120p' "$WORK/last-install.log" >&2
fi

# --- Negative: missing full asset ---------------------------------------------
variant_missing="$SERVE_ROOT/missing-full"
mkdir -p "$variant_missing"
cp "$RELEASE/ghost-link-${PLATFORM}" "$RELEASE/SHA256SUMS-${PLATFORM}" "$variant_missing/"
expect_fail "missing full archive" "does not publish a full-stack bundle" "$URL_BASE" "missing-full"

# --- Negative: missing full checksum file --------------------------------------
variant_nosum="$SERVE_ROOT/missing-sums"
mkdir -p "$variant_nosum"
cp "$RELEASE"/* "$variant_nosum/"
rm -f "$variant_nosum/$FULL_SUMS"
expect_fail "missing full checksum file" "is missing from release" "$URL_BASE" "missing-sums"

# --- Negative: tampered archive but stale external checksum ---------------------
variant_tamper="$SERVE_ROOT/tampered-external"
mkdir -p "$variant_tamper"
cp "$RELEASE"/* "$variant_tamper/"
printf 'tampered' >>"$variant_tamper/${FULL_BASE}.tar.gz"
expect_fail "tampered full archive" "full bundle checksum mismatch" "$URL_BASE" "tampered-external"

# --- Negative: tampered file inside the archive, external checksum recomputed ---
variant_internal="$SERVE_ROOT/tampered-internal"
rm -rf "$WORK/tamper"
mkdir -p "$variant_internal" "$WORK/tamper"
tar -xzf "$RELEASE/${FULL_BASE}.tar.gz" -C "$WORK/tamper"
printf 'tampered-internal' >>"$WORK/tamper/ghost-link"
tar -czf "$variant_internal/${FULL_BASE}.tar.gz" \
  -C "$WORK/tamper" ghost-link control-plane gui MANIFEST.txt SHA256SUMS
( cd "$variant_internal" && sha256sum "${FULL_BASE}.tar.gz" >"$FULL_SUMS" )
cp "$RELEASE/ghost-link-${PLATFORM}" "$RELEASE/SHA256SUMS-${PLATFORM}" "$variant_internal/"
expect_fail "tampered internal file with fresh external checksum" "checksum mismatch for ghost-link" "$URL_BASE" "tampered-internal"

# --- Negative: local bundle missing the GUI ------------------------------------
bad_nogui="$WORK/bad-nogui"
mkdir -p "$bad_nogui/gui/dist"
cp "$BUILD_BUNDLE/ghost-link-${PLATFORM}" "$BUILD_BUNDLE/control-plane-${PLATFORM}" "$BUILD_BUNDLE/SHA256SUMS" "$bad_nogui/"
expect_fail "local bundle missing gui/dist/index.html" "missing gui/dist/index.html" "$RELEASE_BASE" "vtest" --bundle-dir "$bad_nogui"

# --- Negative: local bundle missing SHA256SUMS ---------------------------------
bad_nosums="$WORK/bad-nosums"
mkdir -p "$bad_nosums"
cp -R "$BUILD_BUNDLE/." "$bad_nosums/"
rm -f "$bad_nosums/SHA256SUMS"
expect_fail "local bundle missing SHA256SUMS" "missing SHA256SUMS" "$RELEASE_BASE" "vtest" --bundle-dir "$bad_nosums"

# --- Negative: local bundle whose SHA256SUMS lists a removed file --------------
bad_missing_file="$WORK/bad-missing-file"
mkdir -p "$bad_missing_file"
cp -R "$BUILD_BUNDLE/." "$bad_missing_file/"
removed="$(grep -E '\./gui/dist/assets/.*\.js$' "$bad_missing_file/SHA256SUMS" | head -1 | awk '{ $1=""; sub(/^ +/, ""); sub(/^\.\//, ""); print }')"
[ -n "$removed" ] || { fail "could not find a gui JS asset to remove"; exit 1; }
rm -f "$bad_missing_file/$removed"
expect_fail "local bundle with a removed file listed in SHA256SUMS" "missing from the bundle" "$RELEASE_BASE" "vtest" --bundle-dir "$bad_missing_file"

# --- Negative: SHA256SUMS with a parent-traversing path ------------------------
bad_traversal="$WORK/bad-traversal"
mkdir -p "$bad_traversal"
cp -R "$BUILD_BUNDLE/." "$bad_traversal/"
printf '%s  ../ghost-link\n' "$(sha256_file "$bad_traversal/ghost-link-${PLATFORM}")" >>"$bad_traversal/SHA256SUMS"
expect_fail "local bundle with unsafe '..' path in SHA256SUMS" "absolute or" "$RELEASE_BASE" "vtest" --bundle-dir "$bad_traversal"

# --- CLI-only default must stay CLI-only ---------------------------------------
CLI_INSTALL="$WORK/install-cli"
if GHOSTLINK_RELEASE_BASE="$RELEASE_BASE" VERSION="vtest" GHOSTLINK_INSTALL_DIR="$CLI_INSTALL" \
  sh "$INSTALL_SH" >"$WORK/cli-install.log" 2>&1; then
  pass "CLI-only default install exits 0"
else
  fail "CLI-only default install failed"
  sed -n '1,120p' "$WORK/cli-install.log" >&2
fi
if [ -x "$CLI_INSTALL/ghost-link" ]; then pass "CLI-only install provides ghost-link"; else fail "CLI-only install missing ghost-link"; fi
if [ ! -e "$CLI_INSTALL/control-plane" ]; then pass "CLI-only install does not install control-plane"; else fail "CLI-only install unexpectedly installed control-plane"; fi
if [ ! -e "$CLI_INSTALL/gui" ]; then pass "CLI-only install does not install the GUI"; else fail "CLI-only install unexpectedly installed GUI"; fi
if [ ! -e "$CLI_INSTALL/ghostlink-studio.sh" ]; then pass "CLI-only install does not install the launcher"; else fail "CLI-only install unexpectedly installed the launcher"; fi

echo
echo "RESULT: $PASSES passed, $FAILURES failed"
if [ "$FAILURES" -ne 0 ]; then
  exit 1
fi
exit 0