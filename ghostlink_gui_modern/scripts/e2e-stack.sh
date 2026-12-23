#!/usr/bin/env bash
#
# scripts/e2e-stack.sh — disposable local stack + Playwright E2E suite.
#
# Brings up, in order:
#   1. llama-server on 127.0.0.1:8080 (tiny GGUF; falls back to the 20B only
#      when the tiny model is absent)
#   2. ghost-link API on https://127.0.0.1:8003 (self-signed repo cert)
#   3. control-plane gateway on http://127.0.0.1:8000 (proxies /api/*, /v1/*,
#      /health to the API and serves the built GUI)
#   4. Vite dev server on 127.0.0.1:5173 (GUI source -> gateway via
#      VITE_GHOSTLINK_API_BASE)
#
# Then runs `npx playwright test` with E2E_API_KEY / E2E_BASE_URL /
# E2E_GATEWAY_URL set. All processes and the temp dir are cleaned up on exit,
# including Ctrl-C. The API key is never printed.
#
# Requires: bash, curl, openssl, node/npm (with node_modules), and either a
# built target/debug/ghost-link (or cargo) and go (or bin/control-plane).

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
GUI_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd -- "$GUI_DIR/.." && pwd)"

# llama-server location/libs; defaults match the checked-in dev layout. CI
# builds llama.cpp and points these at the build output instead.
LLAMA_SERVER_BIN="${LLAMA_SERVER_BIN:-$REPO_ROOT/bin/llama-server}"
LLAMA_SERVER_LIBDIR="${LLAMA_SERVER_LIBDIR:-$REPO_ROOT/bin}"

MODELS_DIR="$REPO_ROOT/models"
TINY_MODEL="$MODELS_DIR/stories15M-q4_0.gguf"
FALLBACK_MODEL="$MODELS_DIR/gpt-oss-20b-Q4_K_M.gguf"

LLAMA_PORT=8080
API_PORT=8003
GATEWAY_PORT=8000
VITE_PORT=5173

GUI_URL="http://127.0.0.1:$VITE_PORT"
GATEWAY_URL="http://127.0.0.1:$GATEWAY_PORT"
API_URL="https://127.0.0.1:$API_PORT"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ghostlink-e2e.XXXXXX")"
API_KEY_FILE="$TMP_DIR/api_key.txt"
API_KEYS_FILE="$TMP_DIR/api_keys.json"
SETTINGS_FILE="$TMP_DIR/settings.json"
MODELS_JSON="$TMP_DIR/models.json"

API_KEY=""
LLAMA_PID=""
API_PID=""
API_GROUP_PID=""
GATEWAY_PID=""
VITE_PID=""
CLEANED_UP=0

log() { printf '[e2e-stack] %s\n' "$*"; }
die() { printf '[e2e-stack] ERROR: %s\n' "$*" >&2; exit 1; }

redact() {
  # Never let a key leak into a failure dump.
  if [ -n "$API_KEY" ]; then
    sed "s/$API_KEY/***REDACTED***/g"
  else
    cat
  fi
}

cleanup() {
  local status=$?
  if [ "$CLEANED_UP" = "1" ]; then
    return
  fi
  CLEANED_UP=1
  trap - EXIT INT TERM

  log "shutting down stack"
  for pid in "$LLAMA_PID" "$API_PID" "$GATEWAY_PID" "$VITE_PID"; do
    if [ -n "$pid" ]; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  # cargo run spawns the real binary as a child; kill its process group too.
  if [ -n "${API_GROUP_PID:-}" ]; then
    kill -- -"$API_GROUP_PID" 2>/dev/null || true
  fi
  sleep 0.5
  for pid in "$LLAMA_PID" "$API_PID" "$GATEWAY_PID" "$VITE_PID"; do
    if [ -n "$pid" ]; then
      kill -9 "$pid" 2>/dev/null || true
    fi
  done
  if [ -n "${API_GROUP_PID:-}" ]; then
    kill -9 -- -"$API_GROUP_PID" 2>/dev/null || true
  fi

  if [ "$status" -ne 0 ]; then
    for name in llama api gateway vite; do
      if [ -s "$TMP_DIR/$name.log" ]; then
        printf '\n----- %s.log (tail) -----\n' "$name" >&2
        redact < "$TMP_DIR/$name.log" | tail -40 >&2
      fi
    done
  fi

  rm -rf "$TMP_DIR"
  exit "$status"
}
trap cleanup EXIT INT TERM

port_in_use() {
  # /dev/tcp probe; returns 0 when something is listening on 127.0.0.1:$1.
  (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

wait_for_url() {
  # wait_for_url <url> <timeout-s> <curl-extra-args...>
  local url="$1" timeout="$2"
  shift 2
  local deadline=$((SECONDS + timeout))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if curl -s --max-time 2 "$@" -o /dev/null "$url"; then
      return 0
    fi
    sleep 0.5
  done
  return 1
}

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v openssl >/dev/null 2>&1 || die "openssl is required"
command -v node >/dev/null 2>&1 || die "node is required"
[ -f "$REPO_ROOT/settings.json" ] || die "$REPO_ROOT/settings.json not found; cannot build a disposable API settings file"
[ -x "$LLAMA_SERVER_BIN" ] || die "$LLAMA_SERVER_BIN not found"

for port in "$LLAMA_PORT" "$API_PORT" "$GATEWAY_PORT" "$VITE_PORT"; do
  if port_in_use "$port"; then
    die "port $port is already in use; stop the other process first (the E2E stack is disposable and must not share ports)"
  fi
done

if [ ! -f "$GUI_DIR/node_modules/.bin/vite" ] || [ ! -f "$GUI_DIR/node_modules/.bin/playwright" ]; then
  die "GUI node_modules missing in $GUI_DIR; run npm install there first"
fi

# ---------------------------------------------------------------------------
# Model + temp state
# ---------------------------------------------------------------------------

MODEL="$TINY_MODEL"
if [ ! -f "$MODEL" ]; then
  if [ -f "$FALLBACK_MODEL" ]; then
    log "tiny model not found; falling back to $FALLBACK_MODEL (slow)"
    MODEL="$FALLBACK_MODEL"
  else
    die "no model found: expected $TINY_MODEL or $FALLBACK_MODEL"
  fi
fi

API_KEY="$(openssl rand -hex 32)"
printf '%s' "$API_KEY" > "$API_KEY_FILE"
chmod 600 "$API_KEY_FILE"
log "temp dir: $TMP_DIR (throwaway API key generated, not shown)"

# Derive a disposable settings file from the repo's settings.json so the API
# uses the tiny model, TLS, and the temp key paths — no repo state mutated.
MODEL="$MODEL" \
SETTINGS_FILE="$SETTINGS_FILE" \
MODELS_JSON="$MODELS_JSON" \
REPO_ROOT="$REPO_ROOT" \
MODEL_NAME="$(basename "$MODEL" .gguf)" \
node --input-type=module -e '
import fs from "node:fs";
const model = process.env.MODEL;
const name = process.env.MODEL_NAME;
const base = JSON.parse(fs.readFileSync(`${process.env.REPO_ROOT}/settings.json`, "utf8"));
const settings = {
  ...base,
  inference_backend: "native",
  native_engine: "llama_server",
  model_path: model,
  models_dir: `${process.env.REPO_ROOT}/models`,
  llama_server_url: "http://127.0.0.1:8080",
  api_host: "127.0.0.1",
  api_port: 8003,
  threads: 2,
  ctx_size: 2048,
  enable_tls: true,
  enable_rpc_tls: false,
  distributed_inference: false,
  contribute_compute: false,
};
fs.writeFileSync(process.env.SETTINGS_FILE, JSON.stringify(settings, null, 2));
// Pin the catalog to the tiny model first so the API reports it as current.
fs.writeFileSync(
  process.env.MODELS_JSON,
  JSON.stringify([
    {
      name,
      size_gb: 0.018,
      model_type: "LLM",
      quantization: "Q4_0",
      status: "Ready",
      local_path: model,
    },
  ], null, 2),
);
'

# ---------------------------------------------------------------------------
# Build artifacts (never concurrent)
# ---------------------------------------------------------------------------

build_gui_if_stale() {
  local dist="$GUI_DIR/dist"
  local needs_build=1
  if [ -f "$dist/index.html" ]; then
    if [ -z "$(find "$GUI_DIR/src" "$GUI_DIR/index.html" "$GUI_DIR/public" "$GUI_DIR/vite.config.ts" -type f -newer "$dist/index.html" -print -quit 2>/dev/null)" ]; then
      needs_build=0
    fi
  fi
  if [ "$needs_build" = "0" ]; then
    log "GUI dist is current; skipping build"
    return
  fi

  log "GUI dist missing/stale; building (serialized with flock)"
  # flock serializes concurrent script runs so two builds cannot interleave.
  if command -v flock >/dev/null 2>&1; then
    (
      cd "$GUI_DIR"
      exec flock "$GUI_DIR/node_modules/.ghostlink-e2e-build.lock" npm run build
    )
  else
    (
      cd "$GUI_DIR"
      npm run build
    )
  fi
  log "GUI build complete"
}

build_gui_if_stale

# Control-plane: build from source so a stale bin/control-plane cannot be
# used (the shipped binary was missing the /health route in this checkout).
CONTROL_PLANE_BIN="$TMP_DIR/control-plane"
if command -v go >/dev/null 2>&1; then
  (
    cd "$REPO_ROOT/control-plane"
    go build -o "$CONTROL_PLANE_BIN" .
  ) || die "go build of control-plane failed"
elif [ -x "$REPO_ROOT/bin/control-plane" ]; then
  CONTROL_PLANE_BIN="$REPO_ROOT/bin/control-plane"
  log "warning: go not found; using existing bin/control-plane (may be stale)"
else
  die "go is required to build the control-plane (and no bin/control-plane fallback)"
fi

# ghost-link API: prefer a fresh built binary, else cargo run.
API_CMD=()
API_GROUP_PID=""
API_BIN="$REPO_ROOT/target/debug/ghost-link"
if [ -x "$API_BIN" ]; then
  if command -v cargo >/dev/null 2>&1 && [ -n "$(find "$REPO_ROOT/crates/ghost-link/src" -name '*.rs' -newer "$API_BIN" -print -quit 2>/dev/null)" ]; then
    log "ghost-link source is newer than target/debug/ghost-link; rebuilding"
    ( cd "$REPO_ROOT" && cargo build -q -p ghost-link ) || die "cargo build of ghost-link failed"
  fi
  API_CMD=("$API_BIN")
elif command -v cargo >/dev/null 2>&1; then
  API_CMD=(cargo run -q -p ghost-link --)
else
  die "no ghost-link binary (target/debug/ghost-link) and no cargo"
fi

# ---------------------------------------------------------------------------
# Start the stack
# ---------------------------------------------------------------------------

log "starting llama-server on 127.0.0.1:$LLAMA_PORT with $MODEL"
(
  cd "$TMP_DIR"
  LD_LIBRARY_PATH="$LLAMA_SERVER_LIBDIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    exec "$LLAMA_SERVER_BIN" \
      -m "$MODEL" -c 2048 -t 2 --host 127.0.0.1 --port "$LLAMA_PORT"
) >"$TMP_DIR/llama.log" 2>&1 &
LLAMA_PID=$!

if ! wait_for_url "http://127.0.0.1:$LLAMA_PORT/health" 60; then
  die "llama-server did not become ready; see $TMP_DIR/llama.log"
fi
log "llama-server ready"

log "starting ghost-link API on https://127.0.0.1:$API_PORT"
if [ "${API_CMD[0]}" = "cargo" ]; then
  # Isolate cargo's child in its own process group so cleanup reaps it.
  setsid bash -c "cd '$REPO_ROOT' && exec ${API_CMD[*]} serve 127.0.0.1 $API_PORT" \
    >"$TMP_DIR/api.log" 2>&1 &
  API_GROUP_PID=$!
  API_PID="$API_GROUP_PID"
else
  (
    cd "$TMP_DIR"
    LD_LIBRARY_PATH="$REPO_ROOT/bin${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
    GHOSTLINK_SETTINGS_PATH="$SETTINGS_FILE" \
    GHOSTLINK_MODELS_PATH="$MODELS_JSON" \
    GHOSTLINK_API_KEY_PATH="$API_KEY_FILE" \
    GHOSTLINK_API_KEYS_PATH="$API_KEYS_FILE" \
    GHOSTLINK_TLS_CERT_PATH="$REPO_ROOT/tls_cert.pem" \
    GHOSTLINK_TLS_KEY_PATH="$REPO_ROOT/tls_key.pem" \
      exec "${API_CMD[@]}" serve 127.0.0.1 "$API_PORT"
  ) >"$TMP_DIR/api.log" 2>&1 &
  API_PID=$!
fi

if ! wait_for_url "$API_URL/health" 90 -k; then
  die "ghost-link API did not become ready on $API_URL; see $TMP_DIR/api.log"
fi
log "ghost-link API ready (HTTPS)"

log "starting control-plane on http://127.0.0.1:$GATEWAY_PORT"
(
  cd "$TMP_DIR"
  PORT="$GATEWAY_PORT" \
  GHOSTLINK_CONTROL_PLANE_HOST=127.0.0.1 \
  GHOSTLINK_BACKEND_URL="$API_URL" \
  GHOSTLINK_TLS_CERT_PATH="$REPO_ROOT/tls_cert.pem" \
  GHOSTLINK_API_KEY_PATH="$API_KEY_FILE" \
  GHOSTLINK_GUI_DIST_DIR="$GUI_DIR/dist" \
    exec "$CONTROL_PLANE_BIN"
) >"$TMP_DIR/gateway.log" 2>&1 &
GATEWAY_PID=$!

# /health is intentionally unauthenticated on the gateway; /api/models needs
# the bearer key. Wait for both so the suite never races startup.
gateway_ready=1
for _ in $(seq 1 120); do
  if curl -sf --max-time 2 -o /dev/null "http://127.0.0.1:$GATEWAY_PORT/health" \
    && curl -sf --max-time 2 -H "Authorization: Bearer $API_KEY" \
      "http://127.0.0.1:$GATEWAY_PORT/api/models" | grep -q '"models"'; then
    gateway_ready=0
    break
  fi
  sleep 0.5
done
if [ "$gateway_ready" -ne 0 ]; then
  die "control-plane did not become ready (health/api/models); see $TMP_DIR/gateway.log"
fi
log "control-plane ready (gateway /health and /api/models with key)"

log "starting Vite dev server on 127.0.0.1:$VITE_PORT (API base $GATEWAY_URL)"
(
  cd "$GUI_DIR"
  VITE_GHOSTLINK_API_BASE="$GATEWAY_URL" \
    exec ./node_modules/.bin/vite --host 127.0.0.1 --port "$VITE_PORT" --strictPort
) >"$TMP_DIR/vite.log" 2>&1 &
VITE_PID=$!

if ! wait_for_url "$GUI_URL/" 60; then
  die "Vite dev server did not become ready; see $TMP_DIR/vite.log"
fi
log "Vite ready ($GUI_URL)"

# ---------------------------------------------------------------------------
# Run the suite
# ---------------------------------------------------------------------------

log "running: npx playwright test"
set +e
(
  cd "$GUI_DIR"
  E2E_API_KEY="$API_KEY" \
  E2E_BASE_URL="$GUI_URL" \
  E2E_GATEWAY_URL="$GATEWAY_URL" \
    npx playwright test
)
STATUS=$?
set -e

log "playwright exit status: $STATUS"
exit "$STATUS"