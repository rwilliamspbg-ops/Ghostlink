#!/usr/bin/env bash
# Validate a full-stack bundle directory or .tar.gz/.tar.xz archive.
#
# Checks the release contract: canonical binaries, built GUI, a non-empty
# SHA256SUMS that covers every required asset, no unsafe paths, and a real
# checksum match for every listed file. Exits non-zero on any problem.
#
# Usage:
#   tests/installer/verify_full_bundle.sh <bundle-dir|bundle.tar.gz|bundle.tar.xz>
#
# Exit codes: 0 valid, 1 invalid, 2 bad usage.

set -euo pipefail

usage() {
  sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
}

TARGET="${1:-}"
[ -n "$TARGET" ] || { usage >&2; exit 2; }
[ -e "$TARGET" ] || { echo "error: not found: $TARGET" >&2; exit 2; }

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'ok   %s\n' "$*"; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is available" >&2
    exit 1
  fi
}

WORK="$(mktemp -d "${TMPDIR:-/tmp}/ghostlink-verify.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT INT TERM

if [ -d "$TARGET" ]; then
  ROOT="$TARGET"
  LABEL="$TARGET"
else
  case "$TARGET" in
    *.tar.gz | *.tgz)
      list_archive() { tar -tzf "$1"; }
      extract_archive() { tar -xzf "$1" -C "$2"; }
      ;;
    *.tar.xz)
      list_archive() { tar -tJf "$1"; }
      extract_archive() { tar -xJf "$1" -C "$2"; }
      ;;
    *)
      fail "unsupported bundle type '$TARGET' (use a directory, .tar.gz or .tar.xz)"
      ;;
  esac

  if list_archive "$TARGET" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    fail "archive contains absolute or '..' paths: $TARGET"
  fi

  mkdir -p "$WORK/extracted"
  extract_archive "$TARGET" "$WORK/extracted"

  ROOT="$WORK/extracted"
  if [ ! -f "$ROOT/ghost-link" ] || [ ! -f "$ROOT/control-plane" ] || [ ! -f "$ROOT/gui/dist/index.html" ]; then
    # Tolerate one top-level folder in the archive.
    while IFS= read -r -d '' candidate; do
      if [ -f "$candidate/ghost-link" ] && [ -f "$candidate/control-plane" ] && [ -f "$candidate/gui/dist/index.html" ]; then
        ROOT="$candidate"
        break
      fi
    done < <(find "$WORK/extracted" -mindepth 1 -maxdepth 3 -type d -print0)
  fi
  LABEL="$TARGET"
fi

# Prefer canonical names but accept platform-suffixed binaries (a build
# directory produced by `release_bundle.sh <suffix>`).
pick_bundle_bin() {
  _root="$1"; _canonical="$2"; _pattern="$3"
  if [ -f "$_root/$_canonical" ]; then
    printf '%s\n' "$_root/$_canonical"
    return 0
  fi
  find "$_root" -maxdepth 1 -type f -name "$_pattern" ! -name '*.exe' | sort | head -1
}

GHOST_BIN="$(pick_bundle_bin "$ROOT" ghost-link 'ghost-link*')"
CP_BIN="$(pick_bundle_bin "$ROOT" control-plane 'control-plane*')"
[ -n "$GHOST_BIN" ] || fail "missing ghost-link (or ghost-link-*)"
[ -n "$CP_BIN" ] || fail "missing control-plane (or control-plane-*)"
pass "required binaries present: $(basename "$GHOST_BIN"), $(basename "$CP_BIN"), gui/dist/index.html"

[ -x "$GHOST_BIN" ] || fail "$(basename "$GHOST_BIN") is not executable"
[ -x "$CP_BIN" ] || fail "$(basename "$CP_BIN") is not executable"
pass "binaries are executable"

SUMS="$ROOT/SHA256SUMS"
[ -f "$SUMS" ] || fail "missing SHA256SUMS"
[ -s "$SUMS" ] || fail "SHA256SUMS is empty"
pass "SHA256SUMS present and non-empty"

count=0
while IFS= read -r line || [ -n "$line" ]; do
  [ -n "$line" ] || continue
  hash="$(printf '%s\n' "$line" | awk '{print $1}')"
  name="$(printf '%s\n' "$line" | awk '{ $1=""; sub(/^ +/, ""); print }')"
  name="$(printf '%s\n' "$name" | sed -e 's/^\*//' -e 's|^\./||')"
  [ -n "$name" ] || continue
  case "$name" in
    /*|..|../*|*/../*) fail "unsafe path in SHA256SUMS: $name" ;;
  esac
  [ -f "$ROOT/$name" ] || fail "SHA256SUMS lists '$name' but it is missing from the bundle"
  actual="$(sha256_of "$ROOT/$name")"
  [ "$hash" = "$actual" ] || fail "checksum mismatch for $name (expected $hash, got $actual)"
  count=$((count + 1))
done < "$SUMS"
[ "$count" -gt 0 ] || fail "SHA256SUMS contains no verifiable entries"
pass "verified $count files against SHA256SUMS"

for req in "$(basename "$GHOST_BIN")" "$(basename "$CP_BIN")" gui/dist/index.html; do
  if ! awk -v want="$req" '
    { n=$NF; sub(/^\*/, "", n); sub(/^\.\//, "", n); if (n==want) found=1 }
    END { exit found ? 0 : 1 }
  ' "$SUMS"; then
    fail "SHA256SUMS does not cover required full-stack asset '$req'"
  fi
done
pass "SHA256SUMS covers every required asset"

if [ -f "$ROOT/MANIFEST.txt" ]; then
  pass "MANIFEST.txt present"
else
  pass "MANIFEST.txt absent (not required for locally built bundles)"
fi

printf 'VALID: %s (%s)\n' "$LABEL" "$ROOT"