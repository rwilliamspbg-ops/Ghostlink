#!/bin/sh
# Ghostlink one-line installer (Linux / macOS)
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/rwilliamspbg-ops/Ghostlink/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/rwilliamspbg-ops/Ghostlink/main/scripts/install.sh | sh -s -- --full
#   VERSION=v2.3.0 sh install.sh                 # pin a release (CLI-only)
#   GHOSTLINK_INSTALL_DIR=/opt/bin sh install.sh # install elsewhere than ~/.local/bin
#   sh install.sh --full --bundle-dir ./artifacts/release
#   sh install.sh --full --bundle-file ./ghostlink-full-ubuntu-latest.tar.gz
#
# Modes:
#   default (CLI-only, unchanged): downloads the prebuilt `ghost-link` binary
#     from this repo's GitHub Releases, verifies it against the release's
#     published SHA256SUMS, and installs it to a user-writable directory.
#     No sudo, no package manager.
#   --full / --full-stack: installs the full stack -- `ghost-link` (CLI +
#     OpenAI-compatible API server), the Go `control-plane` gateway, the
#     built React GUI (gui/dist), and a user-level `ghostlink-studio.sh`
#     start/stop launcher (logs, health check, stop). No systemd, no sudo,
#     no services enabled.
#
# Full bundle sources (first match wins):
#   1. --bundle-dir DIR   a directory produced by
#                         `bash scripts/release_bundle.sh DIR unsigned`
#   2. --bundle-file FILE, or GHOSTLINK_FULL_BUNDLE=FILE
#                        a .tar.gz/.tar.xz of such a bundle
#   3. --bundle-url URL   the same, downloaded
#   4. ghostlink-full-<platform>.tar.gz/.tar.xz + SHA256SUMS-full-<platform>
#                        attached to the GitHub release (preferred default)
#
# Release asset contract (ux/full-release): each platform publishes the
# CLI-only assets (ghost-link-<platform>, SHA256SUMS-<platform>,
# sbom.spdx.json) AND the full-stack assets
# (ghostlink-full-<platform>.tar.gz/.tar.xz,
# SHA256SUMS-full-<platform>). `install.sh --full` prefers the full assets
# and verifies the archive checksum before extracting it, then verifies every
# file in the bundle's SHA256SUMS. A missing asset or a bad checksum is a hard
# error; --full never installs a partial or unverified stack. Releases built
# before this change are CLI-only, so --full fails closed with the exact build
# command. Use --bundle-dir/--bundle-file/--bundle-url to supply a bundle.
#
# This installer does NOT download models or weights, does not enable system
# services, and does not modify your shell profile.
#
# Honesty notes, read before filing a bug:
#   - "Linux" here really means "the binary was built and tested on the
#     ubuntu-latest GitHub Actions runner." There is no distro-specific
#     testing or guarantee beyond that (e.g. it may not run on musl-based
#     distros like Alpine).
#   - Supports x86_64/amd64 and arm64/aarch64 on Linux and macOS.
#     Windows users should use scripts/install.ps1 instead.
#
# Written in POSIX sh on purpose (no bashisms) so `curl | sh` works
# regardless of which shell `sh` happens to be on the target machine.

set -eu

REPO="rwilliamspbg-ops/Ghostlink"
GITHUB="https://github.com/${REPO}"
API="https://api.github.com/repos/${REPO}"

VERSION="${VERSION:-latest}"
INSTALL_DIR="${GHOSTLINK_INSTALL_DIR:-${HOME}/.local/bin}"
# Overridable for mirrors/tests; default is the upstream release download dir.
RELEASE_BASE="${GHOSTLINK_RELEASE_BASE:-${GITHUB}/releases/download}"

MODE="cli"
BUNDLE_DIR=""
BUNDLE_FILE=""
BUNDLE_URL=""

info() { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

usage() {
  cat <<'EOF'
Ghostlink installer (Linux / macOS)

Usage:
  sh install.sh [options]
  sh install.sh --full [options]

Options:
  (no mode)          Install the prebuilt ghost-link CLI + API server (default)
  --full, --full-stack
                     Install ghost-link + control-plane + GUI + a start/stop
                     launcher. Requires a full bundle (see below).
  --bundle-dir DIR   Full bundle directory (ghost-link, control-plane,
                     gui/dist, optional SHA256SUMS), e.g. ./artifacts/release
  --bundle-file FILE .tar.gz/.tar.xz full bundle archive
  --bundle-url URL   Download a full bundle archive instead of using a local one
  -h, --help         Show this help

Environment:
  VERSION                   Release tag (default: latest)
  GHOSTLINK_INSTALL_DIR     Install directory (default: ~/.local/bin)
  GHOSTLINK_FULL_BUNDLE     Full bundle path (file or directory), same as
                            --bundle-file/--bundle-dir
  GHOSTLINK_RELEASE_BASE    Base URL for release downloads (default:
                            https://github.com/rwilliamspbg-ops/Ghostlink/releases/download)

Full bundle sources: --bundle-dir, --bundle-file/GHOSTLINK_FULL_BUNDLE,
--bundle-url, or the published ghostlink-full-<platform>.tar.gz/.tar.xz plus
SHA256SUMS-full-<platform>. `--full` tries the published full assets first;
if they are absent (e.g. an older CLI-only release) it exits non-zero with the
build command instead of installing a partial stack. Local bundles built with
`bash scripts/release_bundle.sh DIR unsigned` (Rust, Go, Node.js required) are
also accepted.

This installer never downloads models/weights and never uses sudo.
EOF
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required command '$1' not found on PATH"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "neither sha256sum nor shasum is available -- cannot verify downloads, refusing to continue"
  fi
}

# --- Arguments -------------------------------------------------------------
while [ $# -gt 0 ]; do
  case "$1" in
    --full|--full-stack)
      MODE="full"
      ;;
    --bundle-dir)
      [ $# -ge 2 ] || die "--bundle-dir requires a directory path"
      BUNDLE_DIR="$2"
      shift
      ;;
    --bundle-file)
      [ $# -ge 2 ] || die "--bundle-file requires a path"
      BUNDLE_FILE="$2"
      shift
      ;;
    --bundle-url)
      [ $# -ge 2 ] || die "--bundle-url requires a URL"
      BUNDLE_URL="$2"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument '$1' (try --help)"
      ;;
  esac
  shift
done

need_cmd curl
need_cmd uname
need_cmd chmod
need_cmd mktemp
need_cmd awk

# --- OS detection ----------------------------------------------------------
# Maps 1:1 to the `os:` matrix in .github/workflows/release-artifacts.yml,
# which is also the literal suffix baked into each release asset's filename
# by scripts/release_bundle.sh (BIN_NAME="ghost-link-${PLATFORM_SUFFIX}...").
os_name="$(uname -s)"
case "$os_name" in
  Linux)
    asset_os="ubuntu-latest"
    ;;
  Darwin)
    asset_os="macos-latest"
    ;;
  *)
    die "unsupported OS '${os_name}'. Ghostlink release binaries are only published for Linux (built on ubuntu-latest) and macOS (built on macos-latest). On Windows, use scripts/install.ps1 instead, or build from source -- see the README's Quick Start."
    ;;
esac

# --- Arch detection --------------------------------------------------------
# Supports x86_64/amd64 and arm64/aarch64. The arm64 suffix is appended to
# the asset name (e.g. "ghost-link-ubuntu-latest-arm64").
arch_name="$(uname -m)"
case "$arch_name" in
  x86_64 | amd64)
    arch_suffix=""
    ;;
  arm64 | aarch64)
    arch_suffix="-arm64"
    ;;
  *)
    die "unsupported architecture '${arch_name}'. Ghostlink release binaries are published for x86_64/amd64 and arm64/aarch64 on Linux and macOS. On Windows, use scripts/install.ps1 instead, or build from source: ${GITHUB}#quick-start"
    ;;
esac

bin_asset="ghost-link-${asset_os}${arch_suffix}"
sums_asset="SHA256SUMS-${asset_os}${arch_suffix}"
full_basename="ghostlink-full-${asset_os}${arch_suffix}"
full_sums_asset="SHA256SUMS-full-${asset_os}${arch_suffix}"

# --- Temp workspace --------------------------------------------------------
tmp_dir="$(mktemp -d)"
cleanup() { rm -rf "$tmp_dir"; }
trap cleanup EXIT INT TERM

# --- Bundle helpers (full mode) --------------------------------------------
extract_bundle() {
  _archive="$1"
  _dest="$2"
  mkdir -p "$_dest"
  case "$_archive" in
    *.tar.gz | *.tgz)
      tar -xzf "$_archive" -C "$_dest"
      ;;
    *.tar.xz)
      tar -xJf "$_archive" -C "$_dest"
      ;;
    *)
      die "unsupported bundle archive '${_archive}' (use .tar.gz or .tar.xz)"
      ;;
  esac
}

# Pick a canonical or platform-suffixed binary from a bundle root. Canonical
# names win so a bundle that contains both is still unambiguous.
pick_bundle_bin() {
  _root="$1"; _canonical="$2"; _pattern="$3"
  if [ -f "$_root/$_canonical" ]; then
    printf '%s\n' "$_root/$_canonical"
    return 0
  fi
  _found="$(find "$_root" -maxdepth 1 -type f -name "$_pattern" ! -name '*.exe' | sort | head -1)"
  if [ -n "$_found" ]; then printf '%s\n' "$_found"; fi
  return 0
}

# Locate the full-stack root (ghost-link, control-plane, gui/dist) and record
# the exact binary paths in BUNDLE_ROOT/BUNDLE_GHOST_BIN/BUNDLE_CP_BIN.
# Tolerates a single top-level folder in an archive and platform-suffixed
# binary names from `release_bundle.sh <platform-suffix>`.
resolve_bundle_root() {
  _root="$1"
  for _candidate in "$_root" "$_root"/*; do
    [ -d "$_candidate" ] || continue
    _ghost="$(pick_bundle_bin "$_candidate" ghost-link 'ghost-link*')"
    _cp="$(pick_bundle_bin "$_candidate" control-plane 'control-plane*')"
    if [ -n "$_ghost" ] && [ -n "$_cp" ]; then
      BUNDLE_ROOT="$_candidate"
      BUNDLE_GHOST_BIN="$_ghost"
      BUNDLE_CP_BIN="$_cp"
      return 0
    fi
  done
  # Fallback: search for control-plane and use its directory.
  _found="$(find "$_root" -maxdepth 4 -type f -name 'control-plane*' ! -name '*.exe' 2>/dev/null | head -1)"
  if [ -n "$_found" ]; then
    _candidate="$(dirname "$_found")"
    _ghost="$(pick_bundle_bin "$_candidate" ghost-link 'ghost-link*')"
    _cp="$(pick_bundle_bin "$_candidate" control-plane 'control-plane*')"
    if [ -n "$_ghost" ] && [ -n "$_cp" ]; then
      BUNDLE_ROOT="$_candidate"
      BUNDLE_GHOST_BIN="$_ghost"
      BUNDLE_CP_BIN="$_cp"
      return 0
    fi
  fi
  return 1
}

# Refuse bundles whose manifest lists absolute or parent-traversing paths.
assert_safe_sums_paths() {
  _sums="$1"
  if awk '{ n=$NF; sub(/^\*/, "", n); sub(/^\.\//, "", n); if (n ~ /^\// || n ~ /(^|\/)\.\.(\/|$)/) bad=1 } END { exit bad ? 1 : 0 }' "$_sums"; then
    return 0
  fi
  die "SHA256SUMS contains an absolute or '..' path -- refusing to install this bundle"
}

# Every required full-stack asset must be covered by SHA256SUMS, otherwise a
# tampered bundle could drop an unlisted binary and still verify. The binary
# names may be canonical (release-built archive) or platform-suffixed (a build
# directory produced with a suffix), so the caller passes the resolved names.
verify_required_sums() {
  _sums="$1"
  _ghost_name="${2:-ghost-link}"
  _cp_name="${3:-control-plane}"
  _missing=""
  for _req in "$_ghost_name" "$_cp_name" "gui/dist/index.html"; do
    if ! awk -v want="$_req" '{ n=$NF; sub(/^\*/, "", n); sub(/^\.\//, "", n); if (n==want) found=1 } END { exit found ? 0 : 1 }' "$_sums"; then
      _missing="$_missing $_req"
    fi
  done
  [ -z "$_missing" ] || die "SHA256SUMS does not cover required full-stack asset(s):${_missing} -- refusing to install"
}

# Verify every file listed in a bundle's SHA256SUMS (paths may start with
# "./" and entries may use the "*" binary-mode prefix, as release_bundle.sh
# produces them).
verify_sums() {
  _sums="$1"
  _root="$2"
  _count=0
  assert_safe_sums_paths "$_sums"
  while IFS= read -r _line || [ -n "$_line" ]; do
    [ -n "$_line" ] || continue
    _hash="$(printf '%s\n' "$_line" | awk '{print $1}')"
    _name="$(printf '%s\n' "$_line" | awk '{ $1=""; sub(/^ +/, ""); print }')"
    _name="$(printf '%s\n' "$_name" | sed -e 's/^\*//' -e 's|^\./||')"
    [ -n "$_name" ] || continue
    case "$_name" in
      /*|*"/../"*|"..") die "SHA256SUMS contains an unsafe path: $_name" ;;
    esac
    _path="${_root}/$_name"
    [ -f "$_path" ] || die "SHA256SUMS lists '${_name}' but it is missing from the bundle"
    _actual="$(sha256_of "$_path")"
    [ "$_hash" = "$_actual" ] \
      || die "checksum mismatch for ${_name}: expected ${_hash}, got ${_actual} -- refusing to install an unverified bundle"
    _count=$((_count + 1))
  done < "$_sums"
  [ "$_count" -gt 0 ] || die "SHA256SUMS in the bundle is empty -- refusing to install an unverified bundle"
  info "Verified ${_count} files against SHA256SUMS"
}

# Look up one exact basename in a SHA256SUMS file and print its hash.
sum_entry_hash() {
  _sums="$1"; _want="$2"
  awk -v want="$_want" '
    {
      name=$NF
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == want) { print $1; exit }
    }' "$_sums"
}

# Verify an archive against an externally published checksum file before it is
# extracted. Fails closed when the entry is missing or does not match.
verify_external_sums() {
  _sums="$1"; _archive="$2"
  _name="$(basename "$_archive")"
  _expected="$(sum_entry_hash "$_sums" "$_name")"
  [ -n "$_expected" ] \
    || die "$(basename "$_sums") has no checksum entry for ${_name} -- refusing to install an unverified bundle"
  _actual="$(sha256_of "$_archive")"
  [ "$_expected" = "$_actual" ] \
    || die "full bundle checksum mismatch for ${_name}: expected ${_expected}, got ${_actual} -- refusing to install"
  info "Full bundle checksum verified against $(basename "$_sums") (sha256:${_actual})"
}

# Refuse to extract archives containing absolute or parent-traversing paths.
assert_safe_archive() {
  _archive="$1"
  case "$_archive" in
    *.tar.gz | *.tgz) _list="$(tar -tzf "$_archive")" ;;
    *.tar.xz) _list="$(tar -tJf "$_archive")" ;;
    *) die "unsupported bundle archive '${_archive}' (use .tar.gz or .tar.xz)" ;;
  esac
  if printf '%s\n' "$_list" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    die "refusing to extract $(basename "$_archive"): it contains absolute or '..' paths"
  fi
}

install_full_from_dir() {
  _root="$1"
  [ -f "$BUNDLE_GHOST_BIN" ] || die "full bundle is missing ghost-link in ${_root}"
  [ -f "$BUNDLE_CP_BIN" ] || die "full bundle is missing control-plane in ${_root} (is this a CLI-only release asset?)"
  [ -f "$_root/gui/dist/index.html" ] || die "full bundle is missing gui/dist/index.html in ${_root}"

  _sums="$_root/SHA256SUMS"
  [ -f "$_sums" ] \
    || die "full bundle is missing SHA256SUMS in ${_root} -- refusing to install an unverified bundle"
  verify_required_sums "$_sums" "$(basename "$BUNDLE_GHOST_BIN")" "$(basename "$BUNDLE_CP_BIN")"
  verify_sums "$_sums" "$_root"

  mkdir -p "$INSTALL_DIR" 2>/dev/null \
    || die "could not create install directory '${INSTALL_DIR}'. Set GHOSTLINK_INSTALL_DIR to a writable directory and retry."
  [ -w "$INSTALL_DIR" ] \
    || die "install directory '${INSTALL_DIR}' is not writable. Set GHOSTLINK_INSTALL_DIR to a writable directory and retry (this script never uses sudo)."

  cp "$BUNDLE_GHOST_BIN" "$INSTALL_DIR/ghost-link"
  cp "$BUNDLE_CP_BIN" "$INSTALL_DIR/control-plane"
  chmod 755 "$INSTALL_DIR/ghost-link" "$INSTALL_DIR/control-plane"
  mkdir -p "$INSTALL_DIR/gui"
  cp -R "$_root/gui/." "$INSTALL_DIR/gui/"

  write_launcher
  chmod 755 "$INSTALL_DIR/ghostlink-studio.sh"

  info ""
  info "Full stack installed to $INSTALL_DIR:"
  info "  CLI + API server : $INSTALL_DIR/ghost-link"
  info "  Control plane    : $INSTALL_DIR/control-plane"
  info "  GUI              : $INSTALL_DIR/gui/dist"
  info "  Launcher         : $INSTALL_DIR/ghostlink-studio.sh"
  info ""
  info "Start (user-level, no sudo/systemd):"
  info "  $INSTALL_DIR/ghostlink-studio.sh start"
  info "Stop:   $INSTALL_DIR/ghostlink-studio.sh stop"
  info "Status: $INSTALL_DIR/ghostlink-studio.sh status"
  info ""
  info "Defaults: GUI/control-plane http://127.0.0.1:8000/  |  API http://127.0.0.1:8003/health"
  info "Override with GHOSTLINK_CP_PORT / GHOSTLINK_API_PORT (or start args)."
  info ""
  info "No models or weights were downloaded. Point ghost-link at a model you"
  info "already have (a models/ directory or an explicit path) before expecting"
  info "inference; the installer never fetches multi-GB weights."
  info ""
  info "Docs: ${GITHUB}/blob/main/docs/QUICKSTART.md and docs/DEPLOYMENT.md"
}

# Emit the user-level launcher. Written by POSIX sh but executed by bash.
write_launcher() {
  _dest="${INSTALL_DIR}/ghostlink-studio.sh"
  cat > "$_dest" <<'LAUNCHER_EOF'
#!/usr/bin/env bash
# Ghostlink Studio launcher -- start/stop/status for a full-stack install.
# Installed by scripts/install.sh --full. User-level only: no sudo, no systemd.
#
#   ghostlink-studio.sh start [cp_port] [api_port]
#   ghostlink-studio.sh stop
#   ghostlink-studio.sh restart
#   ghostlink-studio.sh status
#   ghostlink-studio.sh logs [api|control-plane] [lines]
#   ghostlink-studio.sh doctor
#
# Defaults: control-plane/GUI on 127.0.0.1:8000, ghost-link API on 127.0.0.1:8003.
# Override with GHOSTLINK_CP_PORT / GHOSTLINK_API_PORT / GHOSTLINK_HOST, or the
# two positional ports on `start`.
set -u

BASE_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
STATE_DIR="${GHOSTLINK_STUDIO_STATE:-$BASE_DIR/.studio}"
LOG_DIR="$STATE_DIR/logs"
PID_DIR="$STATE_DIR/pids"
API_BIN="$BASE_DIR/ghost-link"
CP_BIN="$BASE_DIR/control-plane"
HOST="${GHOSTLINK_HOST:-127.0.0.1}"
CP_PORT="${GHOSTLINK_CP_PORT:-8000}"
API_PORT="${GHOSTLINK_API_PORT:-8003}"

mkdir -p "$LOG_DIR" "$PID_DIR"

load_ports() {
  if [ -f "$STATE_DIR/ports" ]; then
    read -r _h _cp _api < "$STATE_DIR/ports" || true
    if [ -n "${_h:-}" ]; then HOST="$_h"; fi
    if [ -n "${_cp:-}" ]; then CP_PORT="$_cp"; fi
    if [ -n "${_api:-}" ]; then API_PORT="$_api"; fi
  fi
}

save_ports() {
  printf '%s %s %s\n' "$HOST" "$CP_PORT" "$API_PORT" > "$STATE_DIR/ports"
}

load_ports

log() { printf '%s\n' "$*"; }
err() { printf 'error: %s\n' "$*" >&2; }

pid_alive() {
  [ -f "$1" ] || return 1
  kill -0 "$(cat "$1")" 2>/dev/null
}

healthy() { curl -fsS -m 2 -o /dev/null "$1" 2>/dev/null; }

port_open() {
  # Any HTTP response (including 404) proves something is listening.
  curl -s -m 2 -o /dev/null "http://$HOST:$1/" 2>/dev/null
}

wait_healthy() {
  _url="$1"
  _limit="$2"
  _i=0
  while [ "$_i" -lt "$((_limit * 2))" ]; do
    healthy "$_url" && return 0
    sleep 0.5
    _i=$((_i + 1))
  done
  return 1
}

port_owned_elsewhere() {
  # $1 = port, $2 = pidfile; true only if something is listening that this
  # launcher does not own (so we never silently hijack someone's port).
  port_open "$1" && ! pid_alive "$2"
}

tail_log() {
  _file="$LOG_DIR/$1.log"
  if [ -f "$_file" ]; then
    tail -n "${2:-40}" "$_file"
  else
    log "(no log yet: $_file)"
  fi
}

start_service() {
  _name="$1"
  _port="$2"
  _log="$3"
  shift 3
  if pid_alive "$PID_DIR/$_name.pid"; then
    log "$_name already running (pid $(cat "$PID_DIR/$_name.pid"))"
    return 0
  fi
  if port_owned_elsewhere "$_port" "$PID_DIR/$_name.pid"; then
    err "port $_port is already in use by something this launcher does not manage; stop it or pass another port"
    return 1
  fi
  log "starting $_name on $HOST:$_port ..."
  ( cd "$BASE_DIR" && exec "$@" ) >> "$LOG_DIR/$_log" 2>&1 &
  echo $! > "$PID_DIR/$_name.pid"
  if ! wait_healthy "http://$HOST:$_port/health" 20; then
    err "$_name did not become healthy; last log lines:"
    tail_log "$_log" 40 >&2
    rm -f "$PID_DIR/$_name.pid"
    return 1
  fi
  log "$_name is up (pid $(cat "$PID_DIR/$_name.pid"))"
}

do_start() {
  if pid_alive "$PID_DIR/api.pid" && pid_alive "$PID_DIR/control-plane.pid"; then
    log "Already running: GUI http://$HOST:$CP_PORT/  API http://$HOST:$API_PORT/"
    return 0
  fi
  [ -x "$API_BIN" ] || { err "missing $API_BIN (re-run the installer)"; return 1; }
  [ -x "$CP_BIN" ] || { err "missing $CP_BIN (re-run the installer)"; return 1; }
  [ -d "$BASE_DIR/gui/dist" ] || log "warning: $BASE_DIR/gui/dist not found; control-plane will serve no GUI"

  if port_open "$API_PORT" && ! pid_alive "$PID_DIR/api.pid"; then
    err "port $API_PORT is already in use by another process; stop it or pass another port"
    return 1
  fi
  if port_open "$CP_PORT" && ! pid_alive "$PID_DIR/control-plane.pid"; then
    err "port $CP_PORT is already in use by another process; stop it or pass another port"
    return 1
  fi

  start_service api "$API_PORT" api.log "$API_BIN" serve "$HOST" "$API_PORT" || return 1
  start_service control-plane "$CP_PORT" control-plane.log \
    env GHOSTLINK_BACKEND_URL="http://127.0.0.1:$API_PORT" \
        GHOSTLINK_GUI_DIST_DIR="$BASE_DIR/gui/dist" \
        PORT="$CP_PORT" "$CP_BIN" || {
      do_stop >/dev/null 2>&1
      return 1
    }

  log ""
  log "Ghostlink Studio is running."
  log "  GUI / control plane:   http://$HOST:$CP_PORT/"
  log "  OpenAI-compatible API: http://$HOST:$API_PORT/v1/models"
  log "  API key file:         $BASE_DIR/api_key.txt  (Bearer token; generated on first start)"
  log "  Logs: $LOG_DIR"
  log "Stop with: $0 stop"
}

do_stop() {
  _rc=0
  for _name in control-plane api; do
    _pidfile="$PID_DIR/$_name.pid"
    if ! pid_alive "$_pidfile"; then
      log "$_name not running"
      rm -f "$_pidfile"
      continue
    fi
    _pid="$(cat "$_pidfile")"
    log "stopping $_name (pid $_pid) ..."
    kill -TERM "$_pid" 2>/dev/null
    _i=0
    while kill -0 "$_pid" 2>/dev/null && [ "$_i" -lt 20 ]; do
      sleep 0.5
      _i=$((_i + 1))
    done
    if kill -0 "$_pid" 2>/dev/null; then
      kill -KILL "$_pid" 2>/dev/null
      log "$_name did not exit on TERM; killed it"
    fi
    rm -f "$_pidfile"
  done
  return "$_rc"
}

do_status() {
  _api=stopped
  _cp=stopped
  pid_alive "$PID_DIR/api.pid" && healthy "http://$HOST:$API_PORT/health" && _api=running
  pid_alive "$PID_DIR/control-plane.pid" && healthy "http://$HOST:$CP_PORT/health" && _cp=running
  log "API (ghost-link):   $_api  http://$HOST:$API_PORT/health"
  log "Control plane/GUI: $_cp  http://$HOST:$CP_PORT/health"
  if [ "$_api" = running ] && [ "$_cp" = running ]; then
    return 0
  fi
  return 1
}

do_logs() {
  _which="${1:-all}"
  _lines="${2:-40}"
  case "$_which" in
    api) tail_log api "$_lines" ;;
    control-plane | cp) tail_log control-plane "$_lines" ;;
    all)
      log "=== api ==="
      tail_log api "$_lines"
      log "=== control-plane ==="
      tail_log control-plane "$_lines"
      ;;
    *)
      err "unknown log target '$_which' (api|control-plane|all)"
      return 2
      ;;
  esac
}

do_doctor() {
  _rc=0
  do_status || _rc=1
  if [ -x "$API_BIN" ]; then
    log ""
    log "Running ghost-link doctor --strict (advisory: it also checks a source checkout)..."
    if "$API_BIN" doctor --strict; then
      log "ghost-link doctor: ok"
    else
      log "ghost-link doctor reported failures -- these often include source-tree/vendored-asset checks that do not apply to a standalone install."
    fi
  fi
  return "$_rc"
}

usage_launcher() {
  cat <<'EOF'
Ghostlink Studio launcher (user-level; no sudo, no systemd)

Usage:
  ghostlink-studio.sh start [cp_port] [api_port]
  ghostlink-studio.sh stop
  ghostlink-studio.sh restart
  ghostlink-studio.sh status
  ghostlink-studio.sh logs [api|control-plane|all] [lines]
  ghostlink-studio.sh doctor

Ports default to 8000 (control-plane/GUI) and 8003 (ghost-link API) on
127.0.0.1. Override with GHOSTLINK_CP_PORT, GHOSTLINK_API_PORT,
GHOSTLINK_HOST, or the two positional ports on `start`.
EOF
}

case "${1:-}" in
  start)
    shift
    _old_host="$HOST"
    _old_cp="$CP_PORT"
    _old_api="$API_PORT"
    [ $# -ge 1 ] && CP_PORT="$1"
    [ $# -ge 2 ] && API_PORT="$2"
    if pid_alive "$PID_DIR/api.pid" && pid_alive "$PID_DIR/control-plane.pid" && \
       { [ "$HOST" != "$_old_host" ] || [ "$CP_PORT" != "$_old_cp" ] || [ "$API_PORT" != "$_old_api" ]; }; then
      err "stack already running on $_old_host:$_old_cp (API $_old_api); run '$0 stop' first or use restart"
      exit 1
    fi
    save_ports
    do_start
    ;;
  stop)
    do_stop
    ;;
  restart)
    do_stop
    do_start
    ;;
  status)
    do_status
    ;;
  logs)
    shift
    do_logs "${1:-all}" "${2:-40}"
    ;;
  doctor)
    do_doctor
    ;;
  -h | --help | help)
    usage_launcher
    ;;
  *)
    err "unknown command '${1:-}'"
    usage_launcher >&2
    exit 2
    ;;
esac
exit $?
LAUNCHER_EOF
}

# --- CLI-only install (default, unchanged behavior) -------------------------
install_cli_only() {
  if [ "$VERSION" = "latest" ]; then
    info "Looking up the latest Ghostlink release..."
    release_json="$(curl -fsSL "${API}/releases/latest")" \
      || die "failed to query ${API}/releases/latest -- check your network connection"
    tag="$(printf '%s' "$release_json" | grep '\"tag_name\"' | head -1 | sed 's/.*\"tag_name\": *\"//; s/\".*//')"
    [ -n "$tag" ] || die "could not determine the latest release tag from the GitHub API response"
  else
    tag="$VERSION"
  fi
  info "Installing Ghostlink ${tag} (${asset_os}, ${arch_name})"

  download_base="${RELEASE_BASE}/${tag}"
  bin_url="${download_base}/${bin_asset}"
  sums_url="${download_base}/${sums_asset}"

  tmp_bin="${tmp_dir}/${bin_asset}"
  tmp_sums="${tmp_dir}/${sums_asset}"

  info "Downloading ${bin_asset}..."
  curl -fsSL -o "$tmp_bin" "$bin_url" \
    || die "failed to download ${bin_url} -- does release ${tag} exist and include a ${asset_os}${arch_suffix} build?"

  info "Downloading ${sums_asset} for verification..."
  curl -fsSL -o "$tmp_sums" "$sums_url" \
    || die "failed to download ${sums_url}"

  # SHA256SUMS-* files are the direct output of `sha256sum`/`shasum -a 256`
  # (see scripts/release_bundle.sh) and list every file in the release bundle,
  # not just the binary -- lines look like "<hash>  ./ghost-link-ubuntu-latest"
  # (text mode) or "<hash> *./ghost-link-ubuntu-latest" (binary mode, seen on
  # the windows-latest runner's sha256sum). Match on the last field with any
  # leading '*' stripped so either format is handled.
  expected_hash="$(awk -v want="./${bin_asset}" '
    { name = $NF; sub(/^\*/, "", name); if (name == want) print $1 }
  ' "$tmp_sums" | head -1)"

  [ -n "$expected_hash" ] \
    || die "could not find a checksum entry for ${bin_asset} in ${sums_asset} -- refusing to install an unverified binary"

  actual_hash="$(sha256_of "$tmp_bin")"

  if [ "$expected_hash" != "$actual_hash" ]; then
    die "checksum mismatch for ${bin_asset}: expected ${expected_hash}, got ${actual_hash}. The download may be corrupted or tampered with -- not installing."
  fi
  info "Checksum verified (sha256:${actual_hash})"

  chmod +x "$tmp_bin"

  # --- Install ---------------------------------------------------------------
  mkdir -p "$INSTALL_DIR" 2>/dev/null \
    || die "could not create install directory '${INSTALL_DIR}'. Set GHOSTLINK_INSTALL_DIR to a writable directory and retry."
  [ -w "$INSTALL_DIR" ] \
    || die "install directory '${INSTALL_DIR}' is not writable. Set GHOSTLINK_INSTALL_DIR to a writable directory and retry (this script never uses sudo)."

  dest="${INSTALL_DIR}/ghost-link"
  mv "$tmp_bin" "$dest"

  info ""
  info "Ghostlink ${tag} installed to ${dest}"
  info ""

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      warn "${INSTALL_DIR} is not on your PATH."
      info "Add it, e.g.:"
      info "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      info "and add that line to your shell profile (~/.bashrc, ~/.zshrc, ~/.profile, etc.) to persist it."
      info ""
      ;;
  esac

  info "Next steps:"
  info "  ${dest} --help"
  info "  ${dest} doctor --strict         # sanity-check your setup"
  info "  ${dest} serve 127.0.0.1 8003    # start the OpenAI-compatible API server"
  info ""
  info "This installs the ghost-link binary only (CLI + OpenAI-compatible API"
  info "server) -- it does not include the Go control-plane gateway or the"
  info "React GUI. For the full browser GUI, use the published full bundle with:"
  info "  sh install.sh --full"
  info "or point it at a bundle you built or received:"
  info "  sh install.sh --full --bundle-dir <dir-with-ghost-link-and-control-plane>"
  info "Build one with (Rust, Go and Node.js required):"
  info "  bash scripts/release_bundle.sh ./artifacts/release unsigned"
  info "For the browser GUI from source, clone the repo and run"
  info "'docker compose up' or './launch.sh': ${GITHUB}#quick-start"
  info ""
  info "Models load from a 'models/' directory relative to wherever you run"
  info "ghost-link from. This installer downloads no models or weights."
  info "More: ${GITHUB}/blob/main/docs/QUICKSTART.md"
}

# --- Full install -----------------------------------------------------------
install_full() {
  _source=""

  if [ -n "$BUNDLE_DIR" ]; then
    if ! resolve_bundle_root "$BUNDLE_DIR"; then
      die "full bundle directory is missing a full stack (ghost-link, control-plane, gui/dist): $BUNDLE_DIR"
    fi
    _source="$BUNDLE_ROOT"
  elif [ -n "$BUNDLE_FILE" ] || [ -n "${GHOSTLINK_FULL_BUNDLE:-}" ]; then
    _archive="${BUNDLE_FILE:-${GHOSTLINK_FULL_BUNDLE}}"
    if [ -d "$_archive" ]; then
      if ! resolve_bundle_root "$_archive"; then
        die "full bundle directory is missing a full stack (ghost-link, control-plane, gui/dist): $_archive"
      fi
      _source="$BUNDLE_ROOT"
    elif [ -f "$_archive" ]; then
      # Local file: extract in place (keep the real extension: .tar.xz is not .tar.gz).
      info "Using local full bundle ${_archive}..."
      assert_safe_archive "$_archive"
      extract_bundle "$_archive" "${tmp_dir}/extracted"
      if ! resolve_bundle_root "${tmp_dir}/extracted"; then
        die "full bundle archive is missing a full stack (ghost-link, control-plane, gui/dist)"
      fi
      _source="$BUNDLE_ROOT"
    else
      die "full bundle file not found: $_archive"
    fi
  elif [ -n "$BUNDLE_URL" ]; then
    info "Downloading full bundle ${BUNDLE_URL}..."
    case "$BUNDLE_URL" in
      *.tar.xz | *.txz) _archive_ext="tar.xz" ;;
      *) _archive_ext="tar.gz" ;;
    esac
    curl -fsSL -o "${tmp_dir}/bundle.${_archive_ext}" "$BUNDLE_URL" \
      || die "failed to download full bundle ${BUNDLE_URL}"
    assert_safe_archive "${tmp_dir}/bundle.${_archive_ext}"
    extract_bundle "${tmp_dir}/bundle.${_archive_ext}" "${tmp_dir}/extracted"
    if ! resolve_bundle_root "${tmp_dir}/extracted"; then
      die "full bundle archive is missing a full stack (ghost-link, control-plane, gui/dist)"
    fi
    _source="$BUNDLE_ROOT"
  else
    # No local bundle: use the published full-stack assets for this release.
    if [ "$VERSION" = "latest" ]; then
      info "Looking up the latest Ghostlink release..."
      release_json="$(curl -fsSL "${API}/releases/latest")" \
        || die "failed to query ${API}/releases/latest -- check your network connection"
      tag="$(printf '%s' "$release_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)"
      [ -n "$tag" ] || die "could not determine the latest release tag from the GitHub API response"
    else
      tag="$VERSION"
    fi
    info "Installing Ghostlink ${tag} full stack (${asset_os}, ${arch_name})"

    _downloaded=""
    for _ext in tar.gz tar.xz; do
      _url="${RELEASE_BASE}/${tag}/${full_basename}.${_ext}"
      # Name the temp file after the published asset so verify_external_sums
      # can look up the matching entry in SHA256SUMS-full-<platform>.
      if curl -fsSL -o "${tmp_dir}/${full_basename}.${_ext}" "$_url" 2>/dev/null; then
        _downloaded="${tmp_dir}/${full_basename}.${_ext}"
        break
      fi
    done

    _sums_downloaded=""
    _sums_url="${RELEASE_BASE}/${tag}/${full_sums_asset}"
    if curl -fsSL -o "${tmp_dir}/full-sums" "$_sums_url" 2>/dev/null; then
      _sums_downloaded="${tmp_dir}/full-sums"
    fi

    if [ -z "$_downloaded" ]; then
      die "this release does not publish a full-stack bundle ($full_basename.tar.gz/.tar.xz).
Published assets for this tag are CLI-only: ${bin_asset}, ${sums_asset} and sbom.spdx.json.
Build a full bundle with:
  bash scripts/release_bundle.sh ./artifacts/release unsigned
then install it with:
  sh install.sh --full --bundle-dir ./artifacts/release
(or point GHOSTLINK_FULL_BUNDLE / --bundle-file at that archive). Full mode needs Rust, Go and Node.js for that build."
    fi
    if [ -z "$_sums_downloaded" ]; then
      die "the full-stack bundle is published but ${full_sums_asset} is missing from release ${tag} -- refusing to install an unverified bundle."
    fi

    # Two-layer verification: the archive against the published checksum file,
    # then every file in the bundle against its internal SHA256SUMS.
    verify_external_sums "$_sums_downloaded" "$_downloaded"
    assert_safe_archive "$_downloaded"
    extract_bundle "$_downloaded" "${tmp_dir}/extracted"
    if ! resolve_bundle_root "${tmp_dir}/extracted"; then
      die "full bundle archive is missing a full stack (ghost-link, control-plane, gui/dist)"
    fi
    _source="$BUNDLE_ROOT"
  fi

  info "Using full bundle: ${_source}"
  install_full_from_dir "$_source"
}

# --- Dispatch ---------------------------------------------------------------
if [ "$MODE" = "full" ]; then
  need_cmd tar
  need_cmd find
  install_full
else
  install_cli_only
fi