#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${1:-$ROOT_DIR/artifacts/release}"
SIGN_MODE="${2:-signed}"
# Optional: distinguishes output filenames when building for multiple OSes in
# one release (e.g. "ubuntu-latest"). Left empty, filenames are unsuffixed —
# matches this script's original single-platform behavior.
PLATFORM_SUFFIX="${3:-}"
# Optional: Rust target triple for cross-compilation (e.g.
# "aarch64-unknown-linux-gnu"). Empty means native build.
CARGO_TARGET="${4:-}"
# Optional: full-bundle base name (no extension), e.g.
# "ghostlink-full-ubuntu-latest". When set, also writes
# <name>.tar.gz, <name>.tar.xz and SHA256SUMS-full[-<platform>] covering
# those archives. The archives use a canonical layout (ghost-link,
# control-plane, gui/, SHA256SUMS, MANIFEST.txt) so install.sh --full can
# install them without knowing the platform suffix.
FULL_BASE="${5:-}"
if [[ "${SIGN_MODE}" != "signed" && "${SIGN_MODE}" != "unsigned" ]]; then
  echo "usage: scripts/release_bundle.sh [out_dir] [signed|unsigned] [platform_suffix] [cargo_target] [full_base]" >&2
  exit 1
fi
if [[ -n "$FULL_BASE" && "$FULL_BASE" != ghostlink-full-* ]]; then
  echo "error: full base name must start with 'ghostlink-full-' (got '$FULL_BASE')" >&2
  exit 1
fi
if [[ -n "$FULL_BASE" ]]; then
  FULL_SUFFIX="${FULL_BASE#ghostlink-full-}"
  if [[ "$FULL_SUFFIX" == "$FULL_BASE" ]]; then FULL_SUFFIX=""; fi
  FULL_SUMS_NAME="SHA256SUMS-full${FULL_SUFFIX:+-$FULL_SUFFIX}"
  FULL_GZ="$OUT_DIR/$FULL_BASE.tar.gz"
  FULL_XZ="$OUT_DIR/$FULL_BASE.tar.xz"
else
  FULL_SUFFIX=""
  FULL_SUMS_NAME=""
  FULL_GZ=""
  FULL_XZ=""
fi

mkdir -p "$OUT_DIR"
cd "$ROOT_DIR"

NODE_BIN="$(command -v node || true)"
NPM_BIN="$(command -v npm || true)"
if [[ -z "$NODE_BIN" || -z "$NPM_BIN" ]]; then
  echo "node and npm are required to build the GUI release artifacts" >&2
  exit 1
fi

echo "[release] build ghost-link release binary"
if [[ -n "$CARGO_TARGET" ]]; then
  cargo build --release --target "$CARGO_TARGET" -p ghost-link
else
  cargo build --release -p ghost-link
fi

SRC_BIN="$ROOT_DIR/target/release/ghost-link"
SRC_EXT=""
if [[ ! -f "$SRC_BIN" ]]; then
  # Windows produces a .exe; try that before giving up.
  if [[ -f "$ROOT_DIR/target/release/ghost-link.exe" ]]; then
    SRC_BIN="$ROOT_DIR/target/release/ghost-link.exe"
    SRC_EXT=".exe"
  elif [[ -n "$CARGO_TARGET" && -f "$ROOT_DIR/target/$CARGO_TARGET/release/ghost-link" ]]; then
    SRC_BIN="$ROOT_DIR/target/$CARGO_TARGET/release/ghost-link"
  elif [[ -n "$CARGO_TARGET" && -f "$ROOT_DIR/target/$CARGO_TARGET/release/ghost-link.exe" ]]; then
    SRC_BIN="$ROOT_DIR/target/$CARGO_TARGET/release/ghost-link.exe"
    SRC_EXT=".exe"
  else
    echo "Release binary missing: $SRC_BIN" >&2
    exit 1
  fi
fi

if [[ -n "$PLATFORM_SUFFIX" ]]; then
  BIN_NAME="ghost-link-${PLATFORM_SUFFIX}${SRC_EXT}"
  CP_BIN_NAME="control-plane-${PLATFORM_SUFFIX}${SRC_EXT}"
  SUMS_NAME="SHA256SUMS-${PLATFORM_SUFFIX}"
else
  BIN_NAME="ghost-link${SRC_EXT}"
  CP_BIN_NAME="control-plane${SRC_EXT}"
  SUMS_NAME="SHA256SUMS"
fi

cp "$SRC_BIN" "$OUT_DIR/$BIN_NAME"

GO_BIN="$(command -v go || true)"
if [[ -z "$GO_BIN" ]]; then
  echo "go is required to build the control-plane release binary" >&2
  exit 1
fi

echo "[release] build control-plane release binary"
pushd "$ROOT_DIR/control-plane" >/dev/null
if [[ -n "${GOARCH:-}" ]]; then
  "$GO_BIN" build -o "$OUT_DIR/$CP_BIN_NAME" -ldflags "-s -w" .
else
  "$GO_BIN" build -o "$OUT_DIR/$CP_BIN_NAME" .
fi
popd >/dev/null

echo "[release] build ghostlink_gui_modern frontend"
pushd "$ROOT_DIR/ghostlink_gui_modern" >/dev/null
if [[ ! -d node_modules ]]; then
  "$NPM_BIN" ci
fi
"$NPM_BIN" run build
popd >/dev/null

# gui/dist sits next to both binaries above — control-plane's
# defaultGuiDistDir() (control-plane/main.go) resolves it relative to its own
# executable's directory, so this layout is what lets a standalone release
# binary serve the built GUI without Node at runtime (see that file's
# comments for why nothing served this before).
mkdir -p "$OUT_DIR/gui"
cp -R "$ROOT_DIR/ghostlink_gui_modern/dist" "$OUT_DIR/gui/"

# Write SHA256SUMS for every regular file under DIR, excluding the paths
# passed as find predicates. Uses sha256sum when available (Linux) and
# shasum -a 256 otherwise (macOS).
write_sums_from_dir() {
  _dir="$1"; _out="$2"; shift 2
  if command -v sha256sum >/dev/null 2>&1; then
    ( cd "$_dir" && find . -type f "$@" -print0 | sort -z | xargs -0 sha256sum ) > "$_out"
  else
    ( cd "$_dir" && while IFS= read -r -d '' f; do shasum -a 256 "$f"; done < <(find . -type f "$@" -print0 | sort -z) ) > "$_out"
  fi
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

if [[ -n "$FULL_BASE" ]]; then
  echo "[release] stage full bundle ($FULL_BASE.tar.gz / .tar.xz)"
  STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ghostlink-full-stage.XXXXXX")"
  cleanup_stage() { if [ -n "${STAGE_DIR:-}" ]; then rm -rf "$STAGE_DIR"; fi; return 0; }
  trap cleanup_stage EXIT

  # Canonical layout: install.sh --full resolves these names regardless of
  # the platform suffix used for the CLI-only asset.
  cp "$OUT_DIR/$BIN_NAME" "$STAGE_DIR/ghost-link"
  cp "$OUT_DIR/$CP_BIN_NAME" "$STAGE_DIR/control-plane"
  cp -R "$OUT_DIR/gui" "$STAGE_DIR/gui"
  {
    printf 'ghostlink-full %s\n' "$FULL_BASE"
    printf 'platform: %s\n' "${PLATFORM_SUFFIX:-native}"
    printf 'cargo_target: %s\n' "${CARGO_TARGET:-native}"
    printf 'git_commit: %s\n' "$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || echo unknown)"
    printf 'built_utc: %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')"
    printf 'contents: ghost-link, control-plane, gui/, SHA256SUMS, MANIFEST.txt\n'
  } > "$STAGE_DIR/MANIFEST.txt"

  write_sums_from_dir "$STAGE_DIR" "$STAGE_DIR/SHA256SUMS" ! -name SHA256SUMS
  tar -czf "$FULL_GZ" -C "$STAGE_DIR" ghost-link control-plane gui MANIFEST.txt SHA256SUMS
  if tar -cJf "$FULL_XZ" -C "$STAGE_DIR" ghost-link control-plane gui MANIFEST.txt SHA256SUMS; then
    :
  else
    echo "warning: could not create $FULL_XZ; publishing the .tar.gz only" >&2
    rm -f "$FULL_XZ"
  fi
  : > "$OUT_DIR/$FULL_SUMS_NAME"
  for _archive in "$FULL_GZ" "$FULL_XZ"; do
    [ -f "$_archive" ] || continue
    printf '%s  %s\n' "$(sha256_file "$_archive")" "${_archive##*/}" >> "$OUT_DIR/$FULL_SUMS_NAME"
  done
  rm -rf "$STAGE_DIR"
  STAGE_DIR=""
fi

# SHA256SUMS covers every release file except the full archives and their
# checksum file, so those hashes are not self-referential.
_EXCLUDES=(! -name "$SUMS_NAME")
if [[ -n "$FULL_GZ" ]]; then
  _EXCLUDES+=(! -name "$(basename "$FULL_GZ")" ! -name "$(basename "$FULL_XZ")" ! -name "$FULL_SUMS_NAME")
fi
write_sums_from_dir "$OUT_DIR" "$OUT_DIR/$SUMS_NAME" "${_EXCLUDES[@]}"

if [[ "$SIGN_MODE" == "unsigned" ]]; then
  echo "[release] unsigned mode selected; skipping GPG signature"
  echo "[release] bundle generated at $OUT_DIR"
  exit 0
fi

if ! command -v gpg >/dev/null 2>&1; then
  echo "gpg is required for signed release bundles (or use 'unsigned' mode)" >&2
  exit 1
fi
if ! gpg --list-secret-keys >/dev/null 2>&1; then
  echo "no gpg secret key found for release signing (or use 'unsigned' mode)" >&2
  exit 1
fi

sign_artifact() {
  _f="$1"
  if [[ -n "${GPG_PASSPHRASE:-}" ]]; then
    gpg --batch --yes --pinentry-mode loopback --passphrase "$GPG_PASSPHRASE" --armor --detach-sign "$_f"
  else
    gpg --batch --yes --armor --detach-sign "$_f"
  fi
}

sign_artifact "$OUT_DIR/$SUMS_NAME"
if [[ -n "$FULL_SUMS_NAME" && -f "$OUT_DIR/$FULL_SUMS_NAME" ]]; then
  sign_artifact "$OUT_DIR/$FULL_SUMS_NAME"
fi

echo "[release] bundle generated at $OUT_DIR"
