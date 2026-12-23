#!/usr/bin/env bash

# Ghostlink Studio - GPU-Accelerated Launch (Linux/macOS)
# Optimized for AMD ROCm with automatic GPU environment configuration

# Hardware globals (set by detect_gpu / start_services)
GPU_VENDOR=""
BACKEND="cpu"
VRAM_GB=0
NPU_DETECTED=""
GPU_NAME=""
RAM_GB=0
CPU_CORES=0

export HIP_PLATFORM=${HIP_PLATFORM:-amd}
export HSA_OVERRIDE_GFX_VERSION=${HSA_OVERRIDE_GFX_VERSION:-gfx906}

# Color palette
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
MAGENTA='\033[0;35m'
WHITE='\033[1;37m'
GRAY='\033[0;37m'
DIM='\033[2m'
BOLD='\033[1m'
NC='\033[0m'
CLEAR_LINE='\033[2K\r'

# Cursor control
HIDE_CURSOR='\033[?25l'
SHOW_CURSOR='\033[?25h'

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Ensure Rust toolchain is available even when shell PATH has not sourced ~/.cargo/env.
ensure_rust_toolchain() {
    if command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1; then
        return 0
    fi

    if [ -f "$HOME/.cargo/env" ]; then
        # shellcheck source=/dev/null
        . "$HOME/.cargo/env"
    fi

    if command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1; then
        return 0
    fi

    echo -e "${RED}✗${NC} ${BOLD}Rust toolchain not found${NC} - cargo/rustc are required"
    echo -e "  Install with: ${CYAN}curl https://sh.rustup.rs -sSf | sh -s -- -y${NC}"
    echo -e "  Then restart shell or run: ${CYAN}source \"\$HOME/.cargo/env\"${NC}"
    return 1
}

# Cursor will be hidden in main() and shown by cleanup() trap below

# Progress bar with smooth animation
progress_bar() {
    local current=$1
    local total=$2
    local width=50
    local percent=$((current * 100 / total))
    local filled=$((current * width / total))
    
    printf "  ${CYAN}[${NC}"
    printf "${GREEN}%${filled}s${NC}" | tr ' ' '█'
    printf "${DIM}%$((width - filled))s${NC}" | tr ' ' '░'
    printf "${CYAN}]${NC} ${WHITE}%3d%%${NC}" "$percent"
}

# Spinner animation
spinner() {
    local pid=$1
    local label=$2
    local spin='⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏'
    local i=0
    while kill -0 $pid 2>/dev/null; do
        printf "\r  ${CYAN}%s${NC} %s" "${spin:i++%${#spin}:1}" "$label"
        sleep 0.1
    done
    wait $pid
    return $?
}

# Wait for HTTP endpoint with animated spinner.
# Optional 4th arg: a substring that must appear in the response BODY, not
# just a 2xx status. A bare "curl -sf succeeded" is not proof that the
# service we WANT is what answered — any unrelated service already bound to
# the same port (a leftover dev server, a different project's process,
# anything) will also return 200 and fool a status-only check, especially
# since free_port can't do anything about a process that immediately
# respawns (a supervised service, `--reload`, a cron job). Content-checking
# a marker unique to the expected service's response body closes that gap
# regardless of what's supervising the conflicting process or how fast it
# respawns.
# Optional 5th arg: the env var to suggest as a port override in the
# on-timeout diagnostic (e.g. "GHOSTLINK_API_PORT"). Omit for checks where
# no such override applies.
#
# Optional 6th/7th args: the PID of the background process this check is
# waiting on, and its log file. Without these, a process that crashes right
# after backgrounding (e.g. Vite exiting on a missing module) is invisible
# until the full timeout elapses — the caller just sees a generic "timeout"
# with no hint that the process is long dead. When given, every poll first
# checks the PID; the moment it's gone, this returns immediately with the
# log tail instead of waiting out the rest of timeout_s.
#
# -k/--insecure is passed unconditionally: it's a no-op against plain http://
# targets and required against https:// ones, since ghost-link's TLS listener
# (see get_api_scheme below) uses a self-signed loopback cert curl won't
# otherwise trust.
wait_for_http() {
    local url="$1"
    local label="$2"
    local timeout_s="${3:-120}"
    local body_marker="${4:-}"
    local override_var="${5:-}"
    local watch_pid="${6:-}"
    local watch_log="${7:-}"
    local bearer_token="${8:-}"
    local start
    start=$(date +%s)
    local body
    local curl_auth_args=()
    if [ -n "$bearer_token" ]; then
        curl_auth_args=(-H "Authorization: Bearer $bearer_token")
    fi

    while true; do
        if [ -n "$watch_pid" ] && ! kill -0 "$watch_pid" 2>/dev/null; then
            printf "\r${CLEAR_LINE}  ${RED}✗${NC} ${WHITE}%s${NC} ${RED}process exited${NC} before becoming ready: %s\n" "$label" "$url"
            if [ -n "$watch_log" ] && [ -f "$watch_log" ]; then
                echo -e "  ${DIM}Last lines of ${watch_log}:${NC}"
                tail -40 "$watch_log" 2>/dev/null || true
            fi
            return 1
        fi
        if [ -n "$body_marker" ]; then
            body=$(curl -skf "${curl_auth_args[@]}" "$url" 2>/dev/null || true)
            if [ -n "$body" ] && echo "$body" | grep -qF "$body_marker"; then
                printf "\r${CLEAR_LINE}  ${GREEN}✓${NC} ${WHITE}%s${NC} ${GREEN}ready${NC} at ${CYAN}%s${NC}\n" "$label" "$url"
                return 0
            fi
        elif curl -skf "${curl_auth_args[@]}" "$url" >/dev/null 2>&1; then
            printf "\r${CLEAR_LINE}  ${GREEN}✓${NC} ${WHITE}%s${NC} ${GREEN}ready${NC} at ${CYAN}%s${NC}\n" "$label" "$url"
            return 0
        fi
        if (( $(date +%s) - start >= timeout_s )); then
            printf "\r${CLEAR_LINE}  ${RED}✗${NC} ${WHITE}%s${NC} ${RED}timeout${NC} after %ds: %s\n" "$label" "$timeout_s" "$url"
            if [ -n "$body_marker" ] && [ -n "${body:-}" ]; then
                echo -e "  ${YELLOW}⚠${NC} ${DIM}Something answered ${url} but it isn't ${label} (missing '${body_marker}' in response).${NC}"
                if [ -n "$override_var" ]; then
                    echo -e "  ${DIM}A different service is likely already bound to this port. Pick another with ${override_var}=<port> ./launch.sh${NC}"
                else
                    echo -e "  ${DIM}A different service is likely already bound to this port. Free it, or override the port for this service and retry.${NC}"
                fi
            elif [ -n "$watch_log" ] && [ -f "$watch_log" ]; then
                echo -e "  ${DIM}Process is still running but never became ready. Last lines of ${watch_log}:${NC}"
                tail -40 "$watch_log" 2>/dev/null || true
            fi
            return 1
        fi
        printf "\r  ${CYAN}⠋${NC} ${WHITE}%s${NC} ${DIM}waiting...${NC}" "$label"
        sleep 0.5
        printf "\r  ${CYAN}⠙${NC} ${WHITE}%s${NC} ${DIM}waiting...${NC}" "$label"
        sleep 0.5
        printf "\r  ${CYAN}⠹${NC} ${WHITE}%s${NC} ${DIM}waiting...${NC}" "$label"
        sleep 0.5
        printf "\r  ${CYAN}⠸${NC} ${WHITE}%s${NC} ${DIM}waiting...${NC}" "$label"
        sleep 0.5
    done
}

# ghost-link binds HTTPS instead of HTTP whenever settings.json's persisted
# "enable_tls" is true (crates/ghost-link/src/main.rs: `use_tls = settings.enable_tls
# || !is_loopback_host(host)` — host here is always loopback, so this flag alone
# decides it). That's a GUI-toggleable, sticky-across-restarts preference this
# script previously had no idea about: every URL below was hardcoded to http://,
# so once enable_tls got flipped on, every health check here just hung until its
# timeout and the whole launch aborted, even though ghost-link came up fine.
# No jq dependency here to match the rest of this script's grep/sed style.
get_api_scheme() {
    local settings_file="$PROJECT_ROOT/settings.json"
    if [ -f "$settings_file" ] && grep -Eq '"enable_tls"[[:space:]]*:[[:space:]]*true' "$settings_file"; then
        echo "https"
    else
        echo "http"
    fi
}

# Write runtime settings.json/models.json that match the model we just selected.
# On a clean clone neither exists (or the settings point at a model that is not
# installed), and ghost-link would otherwise start with an empty model_path /
# empty catalog while llama-server already loaded a model. The GUI/API then
# disagree about the active model and the first chat fails. This rewrites the
# runtime state (gitignored) with the selected model and a catalog of local
# GGUF files, preserving any other user settings keys.
prepare_runtime_settings() {
    if ! command -v node >/dev/null 2>&1; then
        echo -e "  ${RED}✗${NC} node is required to write the runtime settings overlay" >&2
        return 1
    fi
    MODEL_FILE="$MODEL_FILE" \
    MODELS_DIR="$PROJECT_ROOT/models" \
    SETTINGS_FILE="$PROJECT_ROOT/settings.json" \
    MODELS_JSON="$PROJECT_ROOT/models.json" \
    BACKEND_HOST="$BACKEND_HOST" \
    BACKEND_PORT="$BACKEND_PORT" \
    LLAMA_PORT="$LLAMA_PORT" \
    THREADS="$THREADS" \
    CTX_SIZE="$CTX_SIZE" \
    node --input-type=module -e '
import fs from "fs";
import path from "path";

const {
  MODEL_FILE: modelFile,
  MODELS_DIR: modelsDir,
  SETTINGS_FILE: settingsFile,
  MODELS_JSON: modelsJson,
  BACKEND_HOST: backendHost,
  BACKEND_PORT: backendPort,
  LLAMA_PORT: llamaPort,
  THREADS: threads,
  CTX_SIZE: ctxSize,
} = process.env;

let base = {};
try { base = JSON.parse(fs.readFileSync(settingsFile, "utf8")); } catch { base = {}; }

const defaults = {
  inference_backend: "native",
  native_engine: "llama_server",
  ngl: -1,
  model_path: "",
  lora_path: "",
  models_dir: modelsDir,
  llama_server_url: `http://127.0.0.1:${llamaPort}`,
  vllm_base_url: "http://127.0.0.1:8000",
  vllm_api_key: "",
  llama_port: Number(llamaPort),
  api_host: backendHost,
  api_port: Number(backendPort),
  gui_port: 5173,
  threads: Number(threads),
  ctx_size: Number(ctxSize),
  parallel_slots: 1,
  temperature: 0.7,
  top_p: 0.9,
  top_k: 40,
  repeat_penalty: 1.1,
  max_tokens: 2048,
  chat_exec_tokens: 1024,
  chat_micro_batch: 4,
  tcp_max_inflight: 256,
  discovery_listen: "0.0.0.0:45885",
  discovery_broadcast: "255.255.255.255:45885",
  discovery_auth_token: "",
  tcp_auth_token: "",
  xdp_interface: "eth0",
  enable_tls: base.enable_tls === undefined ? true : base.enable_tls,
  enable_rpc_tls: false,
  distributed_inference: base.distributed_inference === undefined ? false : base.distributed_inference,
  contribute_compute: base.contribute_compute === undefined ? false : base.contribute_compute,
  rpc_port: 50052,
  rpc_allowed_peers: [],
  rpc_shared_secret: base.rpc_shared_secret ?? "",
  rpc_allow_unknown_build_id: false,
  require_cluster_offload: false,
  ngl_auto: false,
  ctx_size_auto: false,
  threads_auto: false,
  batch_size: null,
  ubatch_size: null,
  kv_cache_type: "q4_0",
  flash_attention: true,
  mlock: null,
  no_mmap: null,
};

const settings = {
  ...defaults,
  ...base,
  model_path: modelFile,
  models_dir: modelsDir,
  llama_server_url: `http://127.0.0.1:${llamaPort}`,
  api_host: backendHost,
  api_port: Number(backendPort),
  threads: Number(threads),
  ctx_size: Number(ctxSize),
  enable_tls: base.enable_tls === undefined ? true : base.enable_tls,
};
fs.writeFileSync(settingsFile, JSON.stringify(settings, null, 2));

const files = fs.readdirSync(modelsDir).filter((f) => f.endsWith(".gguf")).sort();
const entries = files.map((f) => {
  const full = path.join(modelsDir, f);
  const st = fs.statSync(full);
  return {
    name: f.replace(/\.gguf$/, ""),
    size_gb: Number((st.size / 1e9).toFixed(6)),
    model_type: "LLM",
    quantization: "unknown",
    status: "Ready",
    local_path: full,
  };
});
entries.sort((a, b) => (b.local_path === modelFile) - (a.local_path === modelFile));
fs.writeFileSync(modelsJson, JSON.stringify(entries, null, 2));
' || {
        echo -e "  ${RED}✗${NC} Failed to write runtime settings/models.json" >&2
        return 1
    }
}

# Animated typing effect
type_text() {
    local text="$1"
    local delay="${2:-0.02}"
    for (( i=0; i<${#text}; i++ )); do
        printf "%s" "${text:$i:1}"
        sleep $delay
    done
    echo
}

# Print $1 centered within a field of $2 columns (default: the banner box's
# own width, so callers don't have to keep re-deriving it by hand).
center_text() {
    local text="$1"
    local width="${2:-95}"
    local pad=$(( (width - ${#text}) / 2 ))
    [ "$pad" -lt 0 ] && pad=0
    printf "%*s%s\n" "$pad" "" "$text"
}

# Real package version (crates/ghost-link/Cargo.toml), not a hand-maintained
# copy that drifts from the actual build — this is what show_success's
# banner and the API's own /health response should both agree with.
ghostlink_version() {
    local ver
    ver=$(grep -m1 '^version[[:space:]]*=' "$PROJECT_ROOT/crates/ghost-link/Cargo.toml" 2>/dev/null \
        | sed -E 's/version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/')
    echo "${ver:-dev}"
}

# Cinematic banner with fade-in
show_banner() {
    clear
    echo -e "${CYAN}"
    cat << 'EOF'
    ╔═════════════════════════════════════════════════════════════════════════════════════════╗
    ║                                                                                     ║
    ║     ██████╗ ██╗  ██╗ ██████╗ ████████╗███████╗██╗  ██╗████████╗ ██████╗ ██████╗    ║
    ║     ██╔══██╗██║  ██║██╔═══██╗╚══██╔══╝██╔════╝██║  ██║╚══██╔══╝██╔═══██╗██╔══██╗   ║
    ║     ██████╔╝███████║██║   ██║   ██║   ███████╗███████║   ██║   ██║   ██║██████╔╝   ║
    ║     ██╔═══╝ ██╔══██║██║   ██║   ██║   ╚════██║██╔══██║   ██║   ██║   ██║██╔══██╗   ║
    ║     ██║     ██║  ██║╚██████╔╝   ██║   ███████║██║  ██║   ██║   ╚██████╔╝██║  ██║   ║
    ║     ╚═╝     ╚═╝  ╚═╝ ╚═════╝    ╚═╝   ╚══════╝╚═╝  ╚═╝   ╚═╝    ╚═════╝ ╚═╝  ╚═╝   ║
    ║                                                                                     ║
    ║          ████████╗███████╗ █████╗ ██████╗ ███████╗██████╗ ███████╗                 ║
    ║          ╚══██╔══╝██╔════╝██╔══██╗██╔══██╗██╔════╝██╔══██╗██╔════╝                 ║
    ║             ██║   █████╗  ███████║██████╔╝█████╗  ██████╔╝███████╗                 ║
    ║             ██║   ██╔══╝  ██╔══██║██╔══██╗██╔══╝  ██╔══██╗╚════██║                 ║
    ║             ██║   ███████╗██║  ██║██║  ██║███████╗██║  ██║███████╗                 ║
    ║             ╚═╝   ╚══════╝╚═╝  ╚═╝╚═╝  ╚═╝╚══════╝╚═╝  ╚═╝╚══════╝                 ║
    ║                                                                                     ║
    ╚════════════════════════════════════════════════════════════════════════════════════════╝
EOF
    echo -e "${NC}"
    echo -e "${WHITE}$(center_text "ZERO-CONFIG LAN INFERENCE FABRIC · DISTRIBUTED GPU/CPU INFERENCE")${NC}"
    echo -e "${DIM}$(center_text "A Sovereign Mohawk Proto LLC Project  ·  ghost-link v$(ghostlink_version)")${NC}"
    echo ""
}

# System info panel
# Safe NVIDIA probe: nvidia-smi can exist without a working driver (as on
# this machine) and print a multi-line error to stdout, which used to be
# captured as a GPU name/VRAM and crash arithmetic in detect_gpu.
nvidia_gpu_name() {
    command -v nvidia-smi >/dev/null 2>&1 || return 1
    nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null | head -1
}

show_system_info() {
echo -e "${BLUE}┌─ System Information ─────────────────────────────────────────────────────────────┐${NC}"
echo -e "${BLUE}│${NC}  ${WHITE}OS:${NC}           $(uname -s) $(uname -r) ($(uname -m))"
echo -e "${BLUE}│${NC}  ${WHITE}Shell:${NC}         $SHELL"
echo -e "${BLUE}│${NC}  ${WHITE}Rust:${NC}          $(rustc --version 2>/dev/null | cut -d' ' -f2 || echo 'not installed')"
echo -e "${BLUE}│${NC}  ${WHITE}Cargo:${NC}         $(cargo --version 2>/dev/null | cut -d' ' -f2 || echo 'not installed')"
_display_node_bin="$(resolve_node_bin 2>/dev/null)"
if [ -n "$_display_node_bin" ]; then
    echo -e "${BLUE}│${NC}  ${WHITE}Node.js:${NC}       $("$_display_node_bin" -v 2>/dev/null || echo 'not installed')"
    _display_npm_bin="$(dirname "$_display_node_bin")/npm"
    if [ -x "$_display_npm_bin" ]; then
        # npm is typically a symlink to a `#!/usr/bin/env node`-shebang JS
        # file — that shebang needs `node` resolvable on PATH, so it must be
        # prepended here too (same pattern start_services() already uses
        # when actually invoking npm), or this silently fails to "not
        # installed" even though a perfectly good npm was just found.
        echo -e "${BLUE}│${NC}  ${WHITE}npm:${NC}           $(PATH="$(dirname "$_display_node_bin"):$PATH" "$_display_npm_bin" -v 2>/dev/null || echo 'not installed')"
    else
        echo -e "${BLUE}│${NC}  ${WHITE}npm:${NC}           $(npm -v 2>/dev/null || echo 'not installed')"
    fi
else
    # Same reasoning as resolve_node_bin/resolve_llama_server_bin elsewhere in
    # this script: a bare `node -v`/`npm -v` here can silently succeed against
    # a wrong-platform binary reached via WSL interop (e.g. Windows' npm.exe
    # under /mnt/c), showing a version for a binary the script would later
    # reject outright — misleading the user into thinking Node "is installed"
    # when the actual dependency-install/dev-server step will fail to find a
    # usable one. Falls back to the bare commands only when resolve_node_bin
    # itself found nothing, for a still-useful (if less precise) display.
    echo -e "${BLUE}│${NC}  ${WHITE}Node.js:${NC}       $(node -v 2>/dev/null || echo 'not installed')"
    echo -e "${BLUE}│${NC}  ${WHITE}npm:${NC}           $(npm -v 2>/dev/null || echo 'not installed')"
fi
if [[ "$(uname -s)" == "Darwin" ]]; then
    local _ram=$(sysctl -n hw.memsize 2>/dev/null | awk '{printf "%.0f", $1/1073741824}' || echo '?')
    echo -e "${BLUE}│${NC}  ${WHITE}RAM:${NC}          ${_ram} GB"
else
    local _ram=$(awk '/MemTotal/ {printf "%.0f", $2/1048576}' /proc/meminfo 2>/dev/null || echo '?')
    echo -e "${BLUE}│${NC}  ${WHITE}RAM:${NC}          ${_ram} GB"
fi
echo -e "${BLUE}│${NC}  ${WHITE}GPU:${NC}           $(nvidia_gpu_name || echo 'detecting...')"
if [[ -n "$NPU_DETECTED" ]]; then
    echo -e "${BLUE}│${NC}  ${WHITE}NPU:${NC}           $NPU_DETECTED"
fi
echo -e "${BLUE}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
echo ""
}

# CPU & RAM detection
detect_cpu_ram() {
    if [[ "$(uname -s)" == "Darwin" ]]; then
        CPU_CORES=$(sysctl -n hw.logicalcpu 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
        RAM_GB=$(sysctl -n hw.memsize 2>/dev/null | awk '{printf "%.0f", $1/1073741824}' || echo 4)
    else
        CPU_CORES=$(nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 4)
        RAM_GB=$(awk '/MemTotal/ {printf "%.0f", $2/1048576}' /proc/meminfo 2>/dev/null || echo 4)
    fi
    echo -e "  ${GREEN}╡${NC} ${WHITE}CPU${NC}          ${CPU_CORES} cores"
    echo -e "  ${GREEN}╡${NC} ${WHITE}RAM${NC}          ${RAM_GB} GB"
}

# GPU detection
detect_gpu() {
    local gpu_name=""
    local gpu_vendor=""
    local vram_mib=0
    
    # NVIDIA CUDA
    if command -v nvidia-smi >/dev/null 2>&1; then
        gpu_name=$(nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null | head -1 || true)
        if [ -n "$gpu_name" ]; then
            vram_mib=$(nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits 2>/dev/null | head -1 || true)
            local vram_gb=0
            if [[ "${vram_mib:-}" =~ ^[0-9]+$ ]]; then
                vram_gb=$(( vram_mib / 1024 ))
            fi
            echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}NVIDIA: $gpu_name (${vram_gb} GB)${NC}"
            GPU_NAME="$gpu_name"
            gpu_vendor="nvidia"
            GPU_VENDOR="nvidia"
            BACKEND="cuda"
            VRAM_GB=$vram_gb
        fi
    fi
    
    # AMD ROCm
    if [ -z "$gpu_vendor" ] && command -v rocm-smi >/dev/null 2>&1; then
        gpu_name=$(rocm-smi --showproductname 2>/dev/null | grep "Card model:" | head -1 | awk -F': ' '{print $3}')
        if [ -n "$gpu_name" ]; then
            echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}AMD ROCm: $gpu_name (gfx906 mapping)${NC}"
            GPU_NAME="$gpu_name"
        else
            echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}AMD ROCm detected (gfx906 mapping)${NC}"
            GPU_NAME="AMD ROCm"
        fi
        gpu_vendor="amd"
        GPU_VENDOR="amd"
        BACKEND="rocm"
    fi
    
    # AMD/Intel/NVIDIA via lspci (Linux)
    if [ -z "$gpu_vendor" ] && command -v lspci >/dev/null 2>&1; then
        local gpu_line vendor_str device_str combined_str
        gpu_line=$(lspci -mm 2>/dev/null | grep -iE "(VGA compatible|3D controller)" | head -1)
        if [ -n "$gpu_line" ]; then
            # `-mm` quotes each field in order: Class, Vendor, Device[,
            # SVendor, SDevice]. Match keywords against BOTH the vendor
            # (field 2) and device/model (field 3) strings -- vendor names
            # almost always resolve correctly (pci.ids' vendor list is
            # small and stable), but a newer or less-common GPU's exact
            # model name can easily be missing from this box's local
            # pci.ids (which lags behind new chip releases, especially on
            # minimal cloud/container images), falling back to literal
            # "Device <hex>" text with zero vendor hint in it. Previously
            # only the device field was checked, so any such GPU (seen
            # live as GPU_NAME="Device 800e") was misclassified into the
            # generic/unknown branch below even though the vendor right
            # next to it was perfectly identifiable.
            vendor_str=$(echo "$gpu_line" | grep -oE '"[^"]*"' | sed -n '2p' | tr -d '"')
            device_str=$(echo "$gpu_line" | grep -oE '"[^"]*"' | sed -n '3p' | tr -d '"')
            gpu_name="${device_str:-$vendor_str}"
            combined_str="${vendor_str} ${device_str}"
            if echo "$combined_str" | grep -qiE "amd|radeon|advanced micro"; then
                echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}AMD: ${gpu_name:-AMD GPU}${NC}"
                GPU_NAME="${gpu_name:-AMD GPU}"
                gpu_vendor="amd"
                GPU_VENDOR="amd"
                # rocm-smi already gets its own detection branch above; if we
                # only found this GPU via lspci vendor-string matching, ROCm
                # support is unconfirmed (and unsupported entirely on most
                # integrated Radeon chips), so use the generic Vulkan backend
                # rather than assuming a HIP/ROCm toolchain is usable.
                BACKEND="vulkan"
            elif echo "$combined_str" | grep -qiE "intel|arc|iris|uhd"; then
                echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}Intel: ${gpu_name}${NC}"
                GPU_NAME="$gpu_name"
                gpu_vendor="intel"
                GPU_VENDOR="intel"
                BACKEND="vulkan"
            elif echo "$combined_str" | grep -qiE "nvidia"; then
                # nvidia-smi already gets its own (earlier, preferred)
                # detection branch above; reaching this means an NVIDIA GPU
                # exists but nvidia-smi isn't on PATH (driver/toolkit not
                # installed, or a driverless passthrough) -- no CUDA
                # telemetry available to read real VRAM from, so leave
                # VRAM_GB at its 0/unknown default rather than guessing, and
                # fall back to the generic Vulkan backend.
                echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}NVIDIA (no nvidia-smi on PATH): ${gpu_name}${NC}"
                GPU_NAME="$gpu_name"
                gpu_vendor="nvidia"
                GPU_VENDOR="nvidia"
                BACKEND="vulkan"
            else
                # Vendor string is unresolved too (rare -- see above), so
                # there's genuinely no name-based signal available. Fall
                # back to the raw numeric PCI vendor:device ID, which
                # `lspci -n` always prints regardless of pci.ids, so the log
                # shows something actionable instead of an opaque
                # "GPU: Device <hex>" with no way to identify the hardware.
                local numeric_id
                numeric_id=$(lspci -n 2>/dev/null | grep -E "^[0-9a-f:.]+ 03(00|02): " | head -1 | awk '{print $3}')
                echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}GPU: ${gpu_name:-unknown}${NC} ${DIM}(PCI ID ${numeric_id:-unresolved} -- run 'lspci -nn' to identify)${NC}"
                GPU_NAME="${gpu_name:-GPU $numeric_id}"
                gpu_vendor="other"
                GPU_VENDOR="other"
                BACKEND="vulkan"
            fi
        fi
    fi
    
    # Apple Metal (macOS)
    if [ -z "$gpu_vendor" ] && [ "$(uname -s)" = "Darwin" ]; then
        gpu_name=$(system_profiler SPDisplaysDataType 2>/dev/null | grep "Chipset Model:" | head -1 | awk -F': ' '{print $2}')
        if [ -n "$gpu_name" ]; then
            echo -e "  ${GREEN}╡${NC} ${WHITE}GPU${NC}          ${GREEN}Apple: $gpu_name${NC}"
            GPU_NAME="$gpu_name"
            gpu_vendor="apple"
            GPU_VENDOR="apple"
            BACKEND="metal"
        fi
    fi
    
    # NPU detection
    if [ -d "/sys/class/accel" ]; then
        for accel in /sys/class/accel/*/device; do
            if [ -f "$accel/product_name" ]; then
                local npu_name
                npu_name=$(cat "$accel/product_name" 2>/dev/null)
                if [ -n "$npu_name" ]; then
                    echo -e "  ${MAGENTA}╡${NC} ${WHITE}NPU${NC}          ${MAGENTA}$npu_name${NC}"
                    NPU_DETECTED="$npu_name"
                fi
            fi
        done
    fi
    
    if [ -z "$gpu_vendor" ]; then
        echo -e "  ${YELLOW}╡${NC} ${WHITE}GPU${NC}          ${YELLOW}No GPU detected - using CPU mode${NC}"
        GPU_NAME="CPU"
        GPU_VENDOR=""
        BACKEND="cpu"
    fi
}

# Component check with visual indicators
check_components() {
    echo -e "${BLUE}┌─ Component Verification ─────────────────────────────────────────────────────────┐${NC}"
    
    # Backend (native ELF only — ignore Windows ghost-link.exe under WSL)
    echo -ne "${BLUE}│${NC}  ${WHITE}Backend Binary${NC}        "
    local _api_bin=""
    if _api_bin=$(resolve_api_bin 2>/dev/null); then
        echo -e "${GREEN}✓ Found${NC}  ${DIM}(${_api_bin})${NC}"
        BACKEND_FOUND=1
    else
        echo -e "${YELLOW}⚠ Building...${NC}  ${DIM}(Linux binary required under WSL)${NC}"
        BACKEND_FOUND=0
    fi
    
    # GUI
    echo -ne "${BLUE}│${NC}  ${WHITE}React Frontend${NC}        "
    if [ -d "ghostlink_gui_modern" ] && [ -f "ghostlink_gui_modern/package.json" ]; then
        echo -e "${GREEN}✓ Found${NC}  ${DIM}(ghostlink_gui_modern/)${NC}"
        GUI_FOUND=1
    else
        echo -e "${RED}✗ Missing${NC}"
        GUI_FOUND=0
    fi
    
    # Native stack
    echo -ne "${BLUE}│${NC}  ${WHITE}Native Stack Launcher${NC} "
    if [ -f "scripts/run_native_llama_server_stack.sh" ]; then
        echo -e "${GREEN}✓ Found${NC}  ${DIM}(scripts/run_native_llama_server_stack.sh)${NC}"
        NATIVE_FOUND=1
    else
        echo -e "${RED}✗ Missing${NC}"
        NATIVE_FOUND=0
    fi
    
    # Model dir
    echo -ne "${BLUE}│${NC}  ${WHITE}Model Directory${NC}       "
    mkdir -p "$PROJECT_ROOT/models"
    echo -e "${GREEN}✓ Ready${NC}  ${DIM}($PROJECT_ROOT/models/)${NC}"
    
    echo -e "${BLUE}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
}

# Build llama.cpp if needed
build_llama_cpp() {
    local IS_WINDOWS=0
    if [[ "$(uname -s)" =~ MINGW|MSYS|CYGWIN ]]; then
        IS_WINDOWS=1
    fi
    
    # Check for cmake
    if ! command -v cmake >/dev/null 2>&1; then
        echo -e "${RED}✗${NC} ${BOLD}cmake not found${NC} - required to build llama.cpp"
        echo -e "  Install: ${CYAN}sudo apt-get install cmake${NC} (Linux) or ${CYAN}brew install cmake${NC} (macOS)"
        return 1
    fi
    if ! command -v git >/dev/null 2>&1; then
        echo -e "${RED}✗${NC} ${BOLD}git not found${NC} - required to fetch llama.cpp"
        return 1
    fi
    
    echo -e "  ${WHITE}▶${NC} ${BOLD}Native Inference Stack${NC} ${DIM}(llama.cpp + Ghostlink API)${NC}"
    progress_bar 0 3
    echo " ${DIM}Preparing llama.cpp...${NC}"
    sleep 0.5
    
    # Check if llama.cpp exists and build if needed
    local LLAMA_SERVER_BIN="third_party/llama.cpp/build/bin/llama-server"
    if [ $IS_WINDOWS -eq 1 ]; then
        LLAMA_SERVER_BIN="third_party/llama.cpp/build/bin/Release/llama-server.exe"
        if [ ! -f "$LLAMA_SERVER_BIN" ]; then
            LLAMA_SERVER_BIN="third_party/llama.cpp/build/bin/llama-server.exe"
        fi
    fi
    
    if [ ! -x "$LLAMA_SERVER_BIN" ] && [ ! -f "$LLAMA_SERVER_BIN" ]; then
        progress_bar 1 3
        echo " ${YELLOW}Building llama-server...${NC}      "
        local LLAMA_DIR="third_party/llama.cpp"
        
        if [ ! -d "$LLAMA_DIR" ]; then
            mkdir -p third_party
            git clone https://github.com/ggml-org/llama.cpp.git "$LLAMA_DIR" >/dev/null 2>&1 || return 1
        fi
        
        cd "$LLAMA_DIR"
        
        # Detect GPU vendor for cmake flags (use detected BACKEND)
        local CMAKE_GPU_FLAGS=""
        if [ "$BACKEND" = "cuda" ]; then
            echo "  Building with CUDA support"
            CMAKE_GPU_FLAGS="-DLLAMA_CUDA=ON -DCMAKE_CUDA_ARCHITECTURES=all"
        elif [ "$BACKEND" = "rocm" ]; then
            echo "  Building with HIP/ROCm support"
            CMAKE_GPU_FLAGS="-DLLAMA_HIPBLAS=ON -DAMDGPU_TARGETS=all"
        elif [ "$BACKEND" = "vulkan" ]; then
            echo "  Building with Vulkan support"
            CMAKE_GPU_FLAGS="-DLLAMA_VULKAN=ON"
        elif [ "$BACKEND" = "metal" ]; then
            echo "  Building with Metal support"
            CMAKE_GPU_FLAGS="-DLLAMA_METAL=ON"
        elif command -v nvidia-smi >/dev/null 2>&1; then
            echo "  Building with CUDA support (nvidia-smi detected)"
            CMAKE_GPU_FLAGS="-DLLAMA_CUDA=ON -DCMAKE_CUDA_ARCHITECTURES=all"
        elif command -v rocm-smi >/dev/null 2>&1; then
            echo "  Building with HIP/ROCm support"
            CMAKE_GPU_FLAGS="-DLLAMA_HIPBLAS=ON -DAMDGPU_TARGETS=all"
        else
            echo "  Building CPU-only llama.cpp"
        fi
        
        if [ -z "$CMAKE_GPU_FLAGS" ]; then
            echo "  No GPU detected — building CPU-only llama.cpp"
        fi
        
        local BUILD_JOBS="${CMAKE_BUILD_PARALLEL_LEVEL:-2}"
        if [ $IS_WINDOWS -eq 1 ]; then
            cmake -S . -B build -DCMAKE_BUILD_TYPE=Release $CMAKE_GPU_FLAGS >/dev/null 2>&1
            cmake --build build --config Release --target llama-server -j "$BUILD_JOBS" >/dev/null 2>&1
        else
            cmake -S . -B build -DCMAKE_BUILD_TYPE=Release $CMAKE_GPU_FLAGS >/dev/null 2>&1
            cmake --build build --config Release --target llama-server -j "$BUILD_JOBS" >/dev/null 2>&1
        fi
        
        local result=$?
        cd - >/dev/null
        
        if [ $result -ne 0 ]; then
            echo -e "\r${CLEAR_LINE}  ${RED}✗${NC} Build failed. Check logs."
            return 1
        fi
    else
        progress_bar 2 3
        echo " ${GREEN}llama.cpp ready${NC}               "
        sleep 0.3
    fi
    
    progress_bar 3 3
    echo " ${GREEN}Native stack ready${NC}            "
    echo ""
}

# True when running under WSL (Linux kernel, Windows host paths)
is_wsl() {
    if [ -n "${WSL_DISTRO_NAME:-}" ] || [ -n "${WSL_INTEROP:-}" ]; then
        return 0
    fi
    grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null
}

# Host OS family for binary selection (never run Windows PE under WSL/Linux)
host_os_family() {
    local u
    u=$(uname -s 2>/dev/null || echo unknown)
    if [[ "$u" =~ MINGW|MSYS|CYGWIN ]]; then
        echo windows
    elif is_wsl; then
        echo linux
    else
        case "$u" in
            Linux*) echo linux ;;
            Darwin*) echo darwin ;;
            *) echo other ;;
        esac
    fi
}

# Reject Windows PE binaries on Linux/WSL (they "run" via interop but break on /mnt paths)
is_runnable_native_bin() {
    local path="$1"
    [ -n "$path" ] && [ -f "$path" ] || return 1
    local family
    family=$(host_os_family)
    case "$path" in
        *.exe|*.EXE|*.dll|*.DLL)
            [ "$family" = "windows" ] || return 1
            ;;
    esac
    if [ "$family" != "windows" ] && command -v file >/dev/null 2>&1; then
        local ft
        ft=$(file -b "$path" 2>/dev/null || true)
        if echo "$ft" | grep -qiE 'PE32|MS Windows|MS-DOS'; then
            return 1
        fi
    fi
    return 0
}

# Prefer a real Linux/macOS node; ignore Windows node.exe on PATH via WSL interop
resolve_node_bin() {
    local candidate
    # Load nvm if present (common under WSL)
    if [ -z "${NVM_DIR:-}" ] && [ -s "$HOME/.nvm/nvm.sh" ]; then
        export NVM_DIR="$HOME/.nvm"
        # shellcheck disable=SC1091
        . "$NVM_DIR/nvm.sh" >/dev/null 2>&1 || true
    elif [ -n "${NVM_DIR:-}" ] && [ -s "$NVM_DIR/nvm.sh" ]; then
        # shellcheck disable=SC1091
        . "$NVM_DIR/nvm.sh" >/dev/null 2>&1 || true
    fi
    # Newest nvm node first
    local nvm_nodes=()
    if compgen -G "$HOME/.nvm/versions/node/*/bin/node" >/dev/null 2>&1; then
        # shellcheck disable=SC2207
        nvm_nodes=($(ls -1d "$HOME/.nvm/versions/node/"*/bin/node 2>/dev/null | sort -V -r))
    fi
    for candidate in \
        "${GHOSTLINK_NODE_BIN:-}" \
        "${nvm_nodes[@]}" \
        "$HOME/.local/share/fnm/node-versions/"*/installation/bin/node \
        /usr/local/bin/node \
        /usr/bin/node
    do
        if is_runnable_native_bin "$candidate" && [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    if command -v node >/dev/null 2>&1; then
        candidate=$(command -v node)
        # Reject Windows node.exe exposed through WSL interop
        case "$candidate" in
            /mnt/c/*|*/Program\ Files/*|*.exe) return 1 ;;
        esac
        if is_runnable_native_bin "$candidate"; then
            echo "$candidate"
            return 0
        fi
    fi
    return 1
}

# Free a TCP port (best-effort) so stale processes do not cause bind errors / 405 from wrong servers
# Tool-independent fallback: find PIDs with a LISTEN socket on $1 by walking
# /proc directly. Needed on minimal hosts without fuser/lsof/ss/netstat —
# without this, free_port() silently no-ops on such hosts, a stale listener
# is never actually killed, and a later health check can be fooled into
# reporting a freshly-started replacement as "ready" when it's really still
# talking to the old process (which then fails on any route added since).
proc_net_pids_for_port() {
    local port="$1"
    [ -r /proc/net/tcp ] || return 0
    local hex_port
    hex_port=$(printf '%04X' "$port")
    local inodes
    inodes=$( { cat /proc/net/tcp 2>/dev/null; cat /proc/net/tcp6 2>/dev/null; } \
        | awk -v hp="$hex_port" 'NR>1 { split($2,a,":"); if (a[2]==hp && $4=="0A") print $10 }' \
        | sort -u)
    [ -n "$inodes" ] || return 0
    local inode fd link pid
    local -A seen=()
    for fd in /proc/[0-9]*/fd/*; do
        link=$(readlink "$fd" 2>/dev/null) || continue
        case "$link" in
            socket:\[*\])
                for inode in $inodes; do
                    if [ "$link" = "socket:[$inode]" ]; then
                        pid="${fd#/proc/}"
                        pid="${pid%%/*}"
                        if [ -z "${seen[$pid]:-}" ]; then
                            seen[$pid]=1
                            echo "$pid"
                        fi
                    fi
                done
                ;;
        esac
    done
}

free_port() {
    local port="$1"
    local pids=""
    if command -v fuser >/dev/null 2>&1; then
        fuser -k "${port}/tcp" >/dev/null 2>&1 || true
    elif command -v lsof >/dev/null 2>&1; then
        pids=$(lsof -ti "tcp:${port}" -sTCP:LISTEN 2>/dev/null || lsof -ti ":${port}" 2>/dev/null || true)
    elif command -v ss >/dev/null 2>&1; then
        pids=$(ss -lptn "sport = :${port}" 2>/dev/null | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u || true)
    elif command -v netstat >/dev/null 2>&1 && [[ "$(uname -s)" != "Darwin" ]]; then
        pids=$(netstat -tlnp 2>/dev/null | awk -v p=":${port}" '$4 ~ p"$" {print $7}' | cut -d/ -f1 | grep -E '^[0-9]+$' || true)
    fi
    # Always cross-check via /proc directly — covers hosts with none of the
    # above tools, and catches orphaned processes the tool-based lookup missed.
    if [[ "$(uname -s)" != "Darwin" ]]; then
        pids="$pids $(proc_net_pids_for_port "$port" 2>/dev/null || true)"
    fi
    if [ -n "${pids// /}" ]; then
        # shellcheck disable=SC2086
        kill -9 $pids >/dev/null 2>&1 || true
    fi
}

# Resolve llama-server binary (absolute path). Never returns Windows .exe under WSL/Linux.
resolve_llama_server_bin() {
    local candidate
    local family
    family=$(host_os_family)
    local candidates=(
        "${GHOSTLINK_LLAMA_SERVER_BIN:-}"
        "${GHOSTLINK_WSL_BIN_DIR:-$HOME/.cache/ghostlink/bin}/llama-server"
        "$PROJECT_ROOT/bin/llama-server"
        "$PROJECT_ROOT/third_party/llama.cpp/build/bin/llama-server"
        "$PROJECT_ROOT/target/release/llama-server"
        "$PROJECT_ROOT/target/debug/llama-server"
    )
    if [ "$family" = "windows" ]; then
        candidates+=(
            "$PROJECT_ROOT/third_party/llama.cpp/build/bin/Release/llama-server.exe"
            "$PROJECT_ROOT/third_party/llama.cpp/build/bin/llama-server.exe"
        )
    fi
    for candidate in "${candidates[@]}"; do
        if is_runnable_native_bin "$candidate"; then
            echo "$candidate"
            return 0
        fi
    done
    if command -v llama-server >/dev/null 2>&1; then
        candidate=$(command -v llama-server)
        if is_runnable_native_bin "$candidate"; then
            echo "$candidate"
            return 0
        fi
    fi
    return 1
}

# Resolve ghost-link API binary (Linux ELF under WSL — never ghost-link.exe)
resolve_api_bin() {
    local candidate
    for candidate in \
        "${GHOSTLINK_API_BIN:-}" \
        "${CARGO_TARGET_DIR:-}/release/ghost-link" \
        "${CARGO_TARGET_DIR:-}/debug/ghost-link" \
        "$HOME/.cache/ghostlink/target/release/ghost-link" \
        "$HOME/.cache/ghostlink/target/debug/ghost-link" \
        "$PROJECT_ROOT/target/release/ghost-link" \
        "$PROJECT_ROOT/target/debug/ghost-link" \
        "$PROJECT_ROOT/bin/ghost-link"
    do
        if is_runnable_native_bin "$candidate" && [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

# Ensure a native Linux/macOS ghost-link exists (build if only Windows .exe is present)
ensure_api_bin() {
    local bin
    if bin=$(resolve_api_bin); then
        echo "$bin"
        return 0
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        echo -e "  ${RED}✗${NC} ghost-link not found and cargo is not on PATH" >&2
        if is_wsl; then
            echo -e "  ${DIM}WSL needs a Linux build. Install Rust: https://rustup.rs${NC}" >&2
            echo -e "  ${DIM}Or launch from Windows instead: .\\launch.bat${NC}" >&2
        fi
        return 1
    fi
    # On WSL, building into /mnt/c is extremely slow and can mix with Windows artifacts.
    # Use a Linux-native target dir under $HOME unless the user overrides it.
    if is_wsl && [ -z "${CARGO_TARGET_DIR:-}" ]; then
        export CARGO_TARGET_DIR="${GHOSTLINK_CARGO_TARGET_DIR:-$HOME/.cache/ghostlink/target}"
        mkdir -p "$CARGO_TARGET_DIR"
        echo -e "  ${DIM}CARGO_TARGET_DIR=${CARGO_TARGET_DIR}${NC}" >&2
    fi
    echo -e "  ${YELLOW}Building Linux ghost-link (Windows .exe cannot serve under WSL)...${NC}" >&2
    (
        cd "$PROJECT_ROOT" || exit 1
        cargo build --release -p ghost-link
    ) >/tmp/ghostlink_api_build.log 2>&1
    # resolve after build (also check CARGO_TARGET_DIR)
    if bin=$(resolve_api_bin); then
        echo "$bin"
        return 0
    fi
    for candidate in \
        "${CARGO_TARGET_DIR:-}/release/ghost-link" \
        "$HOME/.cache/ghostlink/target/release/ghost-link"
    do
        if is_runnable_native_bin "$candidate" && [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    echo -e "  ${RED}✗${NC} cargo build failed — see /tmp/ghostlink_api_build.log" >&2
    tail -30 /tmp/ghostlink_api_build.log >&2 2>/dev/null || true
    return 1
}

# Resolve the compiled control-plane gateway binary (absolute path).
resolve_control_plane_bin() {
    local candidate
    for candidate in \
        "${GHOSTLINK_CONTROL_PLANE_BIN:-}" \
        "$PROJECT_ROOT/bin/control-plane" \
        "$PROJECT_ROOT/control-plane/control-plane"
    do
        if [ -n "$candidate" ] && is_runnable_native_bin "$candidate" && [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

# Build the Go control-plane gateway (control-plane/) if no binary is present
# yet. This gateway is an optional add-on in front of ghost-link — the GUI's
# own dev-server proxy is pinned straight at ghost-link below regardless (see
# "Always pin GUI -> ghost-link API"), so a missing Go toolchain or a failed
# build here is only a warning from the caller, never a reason to abort the
# whole launch.
ensure_control_plane_bin() {
    local bin
    if bin=$(resolve_control_plane_bin); then
        echo "$bin"
        return 0
    fi
    if ! command -v go >/dev/null 2>&1; then
        return 1
    fi
    mkdir -p "$PROJECT_ROOT/bin"
    (
        cd "$PROJECT_ROOT/control-plane" || exit 1
        go build -o "$PROJECT_ROOT/bin/control-plane" .
    ) >/tmp/ghostlink_control_plane_build.log 2>&1
    if bin=$(resolve_control_plane_bin); then
        echo "$bin"
        return 0
    fi
    return 1
}

# Pick best available GGUF model (prefer production models used on Windows, fall back to tiny)
resolve_model_file() {
    local candidate
    if [ -n "${GHOSTLINK_MODEL_FILE:-}" ] && [ -f "$GHOSTLINK_MODEL_FILE" ]; then
        echo "$GHOSTLINK_MODEL_FILE"
        return 0
    fi
    # Respect the user's configured model when it exists (settings.json is
    # runtime state, gitignored). Without this the launcher can pick a tiny
    # demo model while the API's current_model still points at a larger one,
    # producing confusing model/context mismatches on first chat.
    local configured=""
    if [ -f "$PROJECT_ROOT/settings.json" ]; then
        configured=$(sed -n 's/.*"model_path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$PROJECT_ROOT/settings.json" | head -1)
    fi
    if [ -n "$configured" ]; then
        case "$configured" in
            /*) [ -f "$configured" ] && { echo "$configured"; return 0; } ;;
            *) [ -f "$PROJECT_ROOT/$configured" ] && { echo "$PROJECT_ROOT/$configured"; return 0; } ;;
        esac
    fi
    for candidate in \
        "$PROJECT_ROOT/models/gemma-4-E4B-it-Q4_K_M.gguf" \
        "$PROJECT_ROOT/models/Llama-3.2-1B-Instruct-IQ3_M.gguf" \
        "$PROJECT_ROOT/models/Llama-3.2-3B-Instruct-IQ3_M.gguf" \
        "$PROJECT_ROOT/models/tinyllama-1.1b-chat-v1.0.Q2_K.gguf" \
        "$PROJECT_ROOT/models/stories15M-q4_0.gguf"
    do
        if [ -f "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

# Official prebuilt llama.cpp (Linux x86_64) when local build is unavailable
download_prebuilt_llama() {
    if [ "$(uname -s)" != "Linux" ] || [ "$(uname -m)" != "x86_64" ]; then
        return 1
    fi
    # Prefer Linux-native dir under WSL home (fast); fall back to repo bin/
    local dest="$PROJECT_ROOT/bin"
    if is_wsl; then
        dest="${GHOSTLINK_WSL_BIN_DIR:-$HOME/.cache/ghostlink/bin}"
    fi
    # Thin launcher needs sibling .so bundle (keep symlinks intact)
    if [ -x "$dest/llama-server" ] && is_runnable_native_bin "$dest/llama-server" \
        && { [ -e "$dest/libllama-server-impl.so" ] || [ -e "$dest/libllama-common.so.0" ]; } \
        && env LD_LIBRARY_PATH="$dest" "$dest/llama-server" --version >/dev/null 2>&1; then
        echo "$dest/llama-server"
        return 0
    fi
    local variant="ubuntu-x64"
    if ldconfig -p 2>/dev/null | grep -q "libvulkan.so.1"; then
        variant="ubuntu-vulkan-x64"
    fi
    local url
    url=$(curl -fsSL "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=15" 2>/dev/null \
        | grep -oE "https://github.com/ggml-org/llama.cpp/releases/download/[^\"]+-bin-${variant}\\.tar\\.gz" \
        | head -1)
    [ -n "$url" ] || return 1
    local tmp_tar tmp_dir
    tmp_tar=$(mktemp) || return 1
    tmp_dir=$(mktemp -d) || { rm -f "$tmp_tar"; return 1; }
    mkdir -p "$dest"
    echo -e "  ${DIM}Downloading llama-server (${variant})...${NC}" >&2
    if ! curl -fL --retry 3 --progress-bar -o "$tmp_tar" "$url"; then
        rm -f "$tmp_tar"
        rm -rf "$tmp_dir"
        return 1
    fi
    if ! tar xzf "$tmp_tar" -C "$tmp_dir"; then
        rm -f "$tmp_tar"
        rm -rf "$tmp_dir"
        return 1
    fi
    rm -f "$tmp_tar"
    local found src_dir
    found=$(find "$tmp_dir" -type f -name 'llama-server' | head -1)
    if [ -z "$found" ] || [ ! -f "$found" ]; then
        rm -rf "$tmp_dir"
        return 1
    fi
    src_dir=$(dirname "$found")
    # Copy full runtime bundle (thin llama-server + all .so deps, keep symlinks)
    mkdir -p "$dest"
    cp -a "$found" "$dest/llama-server"
    # Include regular files and symlinks (*.so / *.so.*)
    find "$src_dir" -maxdepth 1 \( -type f -o -type l \) \( -name '*.so' -o -name '*.so.*' \) \
        -exec cp -a {} "$dest/" \;
    rm -rf "$tmp_dir"
    chmod +x "$dest/llama-server" 2>/dev/null || true
    if ! is_runnable_native_bin "$dest/llama-server"; then
        return 1
    fi
    if [ ! -e "$dest/libllama-server-impl.so" ] && [ ! -e "$dest/libllama-common.so.0" ]; then
        return 1
    fi
    # Smoke-check dynamic linker can resolve deps when LD_LIBRARY_PATH=dest
    if ! env LD_LIBRARY_PATH="$dest" "$dest/llama-server" --version >/dev/null 2>&1; then
        echo -e "  ${YELLOW}⚠${NC} llama-server failed --version smoke check" >&2
        env LD_LIBRARY_PATH="$dest" ldd "$dest/llama-server" 2>&1 | grep -i "not found" >&2 || true
        return 1
    fi
    echo "$dest/llama-server"
}

# Pure preflight decision logic, separated from /proc discovery so it can be
# unit-tested. Args: model_file model_bytes avail_kb cg_max_kb hermes force.
memory_preflight_calc() {
    local model_file=$1 model_bytes=$2 avail_kb=$3 cg_max_kb=$4 hermes=$5
    local force=${6:-${GHOSTLINK_FORCE_LARGE_MODEL:-0}}
    local headroom_kb=$(( 1024 * 1024 )) need_kb=$(( model_bytes / 1024 + 1024 * 1024 )) limit_kb=$avail_kb

    if [ "$hermes" = "1" ]; then
        headroom_kb=$(( headroom_kb + 2 * 1024 * 1024 ))
    fi
    if [ -n "$cg_max_kb" ] && [ "$cg_max_kb" -gt 0 ] && [ "$cg_max_kb" -lt "$limit_kb" ]; then
        limit_kb=$cg_max_kb
    fi
    if [ "$force" = "1" ]; then
        return 0
    fi
    if [ $(( limit_kb - headroom_kb )) -lt "$need_kb" ]; then
        local model_gb avail_gb need_gb headroom_gb
        model_gb=$(awk -v b="$model_bytes" 'BEGIN{printf "%.1f", b/1073741824}')
        avail_gb=$(awk -v k="$limit_kb" 'BEGIN{printf "%.1f", k/1048576}')
        need_gb=$(awk -v k="$need_kb" 'BEGIN{printf "%.1f", k/1048576}')
        headroom_gb=$(awk -v k="$headroom_kb" 'BEGIN{printf "%.1f", k/1048576}')
        echo -e "  ${RED}✗${NC} Not enough memory to load ${BOLD}$(basename "$model_file")${NC} (${model_gb} GB)." >&2
        echo -e "  ${DIM}Need ~${need_gb} GB (model + 1 GB runtime) plus ${headroom_gb} GB headroom; only ${avail_gb} GB available.${NC}" >&2
        if [ "$hermes" = "1" ]; then
            echo -e "  ${YELLOW}The Hermes desktop app is running on this machine; it shares RAM with this model server.${NC}" >&2
        fi
        echo -e "  ${DIM}Close the Hermes desktop (or pick a smaller GGUF) and re-run.${NC}" >&2
        echo -e "  ${DIM}Override only if you know the model will not be fully resident: GHOSTLINK_FORCE_LARGE_MODEL=1 ./launch.sh${NC}" >&2
        return 1
    fi
    return 0
}

# Memory preflight for large models. A multi-GB model next to a desktop app on
# a 15 GB box gets OOM-killed: the kernel SIGKILLs llama-server and systemd
# then kills the whole app scope, taking the desktop down as collateral
# (observed 2026-12-22: llama-server at 10.1-10.2 GB RSS, app scope OOM-killed).
# Abort here with the arithmetic instead of discovering it in the kernel log.
memory_preflight() {
    local model_file=$1 model_bytes=$2
    local avail_kb cg_path cg_max_kb="" hermes=0

    avail_kb=$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo 2>/dev/null)
    [ -n "${avail_kb:-}" ] || avail_kb=0

    # A cgroup memory cap (systemd scope/container) is a hard ceiling too.
    cg_path=$(awk -F: '/^0::/ {print $3}' /proc/self/cgroup 2>/dev/null)
    if [ -n "${cg_path:-}" ] && [ -r "/sys/fs/cgroup${cg_path}/memory.max" ]; then
        cg_max_kb=$(cat "/sys/fs/cgroup${cg_path}/memory.max" 2>/dev/null)
        case "$cg_max_kb" in
            ''|max|'[infinity]') cg_max_kb="" ;;
            *) cg_max_kb=$(( cg_max_kb / 1024 )) ;;
        esac
    fi

    if pgrep -f 'apps/desktop/release/linux-unpacked/Hermes' >/dev/null 2>&1; then
        hermes=1
    fi

    memory_preflight_calc "$model_file" "$model_bytes" "$avail_kb" "$cg_max_kb" "$hermes"
}

# Animated service startup
start_services() {
    cd "$PROJECT_ROOT" || return 1

    ensure_rust_toolchain || return 1

    local BACKEND_HOST="${GHOSTLINK_API_HOST:-127.0.0.1}"
    local BACKEND_PORT="${GHOSTLINK_API_PORT:-8003}"
    local API_SCHEME
    local GUI_PORT="${GUI_PORT:-5173}"
    local CONTROL_PLANE_PORT="${GHOSTLINK_CONTROL_PLANE_PORT:-8000}"
    local LLAMA_PORT="${GHOSTLINK_LLAMA_SERVER_PORT:-8080}"
    # native (default, matches Windows launch-ollama.bat) or ollama
    local INFERENCE_BACKEND="${GHOSTLINK_INFERENCE_BACKEND:-native}"
    INFERENCE_BACKEND=$(echo "$INFERENCE_BACKEND" | tr '[:upper:]' '[:lower:]')

    echo -e "${BLUE}┌─ Starting Services ──────────────────────────────────────────────────────────────┐${NC}"
    echo ""
    echo -e "  ${DIM}Inference backend: ${INFERENCE_BACKEND}${NC}"

    # Clear stale listeners that cause 404/405 and bind failures.
    # Scoped to the exact ports we're about to bind (via free_port's PID lookup on
    # that port) rather than a blind `pkill -f llama-server` / `pkill -f ghost-link`,
    # which would kill any matching process system-wide — including one started by
    # a different user, session, or repo that just happens to share the binary name.
    free_port "$BACKEND_PORT"
    free_port "$GUI_PORT"
    free_port "$CONTROL_PLANE_PORT"
    if [ "$INFERENCE_BACKEND" = "native" ]; then
        free_port "$LLAMA_PORT"
    fi
    sleep 0.5

    GPU_VENDOR="${GPU_VENDOR:-}"
    BACKEND="${BACKEND:-cpu}"
    VRAM_GB="${VRAM_GB:-0}"
    if [ -n "${GHOSTLINK_LLAMA_BACKEND:-}" ]; then
        BACKEND="$GHOSTLINK_LLAMA_BACKEND"
    fi
    # Docs (docs/LOCAL_INFERENCE_TUNING.md) tell users to `export
    # GHOSTLINK_VRAM_GB=N` to override the detected tier, but nothing here
    # ever actually read that env var into $VRAM_GB -- it was only ever
    # *written* (below, to hand VRAM_GB through to the Rust process), which
    # silently overwrote whatever the user had set before the ngl tiering
    # or the Rust process ever saw it. Seed it first so the documented
    # override actually works.
    if [ -n "${GHOSTLINK_VRAM_GB:-}" ]; then
        VRAM_GB=$GHOSTLINK_VRAM_GB
    fi

    # Needed below (before TOTAL_RAM_GB's other use, MLOCK_FLAG, further
    # down) to estimate a usable iGPU memory tier from total system RAM.
    local TOTAL_RAM_GB
    if [[ "$(uname -s)" == "Darwin" ]]; then
        TOTAL_RAM_GB=$(sysctl -n hw.memsize 2>/dev/null | awk '{printf "%.0f", $1/1073741824}' || echo 4)
    else
        TOTAL_RAM_GB=$(awk '/MemTotal/ {printf "%.0f", $2/1048576}' /proc/meminfo 2>/dev/null || echo 4)
    fi

    # AMD/Intel iGPUs (lspci-detected, BACKEND=vulkan) share the same
    # physical RAM as the rest of the system rather than having dedicated
    # VRAM -- detect_gpu() above has no way to read a real "VRAM" figure
    # for them (there isn't one), so VRAM_GB stays 0/unknown here and the
    # ngl tiering below would otherwise always degrade to CPU-only, even on
    # a box with plenty of headroom for a small model.
    #
    # VRAM_GB is used purely as a tuning-tier input below, not a literal
    # memory reservation: llama.cpp's Vulkan backend duplicates offloaded
    # weights into a separate device-local allocation rather than freeing
    # them from host RAM (see docs/LOCAL_INFERENCE_TUNING.md and
    # native_engine.rs::get_ngl's own comment for the measured numbers), so
    # the real danger case -- a large model on this backend -- is already
    # guarded independently by the model-size cap applied after the model
    # file is resolved further down, regardless of what VRAM_GB says here.
    # This estimate only needs to be a *reasonable* tier for everything
    # else, not a safety boundary in its own right: 1/3 of total RAM,
    # capped at 8GB (the tier already measured safe on the Windows
    # reference machine's iGPU for a small model -- see launch-native.ps1).
    # An explicit GHOSTLINK_VRAM_GB always wins outright either way.
    if [ "$BACKEND" = "vulkan" ] && [ "${VRAM_GB:-0}" -eq 0 ] 2>/dev/null && [ -z "${GHOSTLINK_VRAM_GB:-}" ]; then
        VRAM_GB=$(( TOTAL_RAM_GB / 3 ))
        if [ "$VRAM_GB" -gt 8 ] 2>/dev/null; then
            VRAM_GB=8
        fi
    fi

    local LOGICAL_CORES
    if [[ "$(uname -s)" == "Darwin" ]]; then
        LOGICAL_CORES=$(sysctl -n hw.logicalcpu 2>/dev/null || echo 4)
    else
        LOGICAL_CORES=$(nproc 2>/dev/null || echo 4)
    fi
    if [ -n "${GHOSTLINK_LLAMA_THREADS:-}" ]; then
        THREADS=$GHOSTLINK_LLAMA_THREADS
    else
        THREADS=$(( LOGICAL_CORES > 1 ? LOGICAL_CORES - 1 : 1 ))
    fi

    if [ -n "${GHOSTLINK_LLAMA_NGL:-}" ]; then
        LLAMA_NGL=$GHOSTLINK_LLAMA_NGL
    elif [ "$BACKEND" = "cpu" ]; then
        LLAMA_NGL=0
    elif [ "$VRAM_GB" -ge 12 ] 2>/dev/null; then
        LLAMA_NGL=40
    elif [ "$VRAM_GB" -ge 8 ] 2>/dev/null; then
        LLAMA_NGL=24
    elif [ "$VRAM_GB" -ge 4 ] 2>/dev/null; then
        LLAMA_NGL=12
    else
        # VRAM_GB is 0/unknown here for any non-NVIDIA GPU (the rocm-smi and
        # lspci detection branches below never populate it, and Apple Metal
        # doesn't either) -- this used to fall through to `99`,
        # llama.cpp's "offload every layer" sentinel, which blindly tries to
        # offload everything with zero idea whether there's VRAM to fit it
        # in. Degrade to CPU-only instead, matching
        # NativeEngineClient::get_ngl()'s own equivalent tier in
        # crates/ghost-link/src/native_engine.rs (Rust and this shell
        # tiering are independent, hand-duplicated implementations -- this
        # regression was already fixed on the Rust side but never carried
        # over here).
        LLAMA_NGL=0
    fi

    if [ "$BACKEND" = "rocm" ]; then
        export HIP_PLATFORM="${HIP_PLATFORM:-amd}"
        export HSA_OVERRIDE_GFX_VERSION="${HSA_OVERRIDE_GFX_VERSION:-gfx906}"
    fi

    local MLOCK_FLAG=""

    mkdir -p "$PROJECT_ROOT/models"
    export GHOSTLINK_VRAM_GB="${VRAM_GB:-0}"
    export GHOSTLINK_LLAMA_NGL="${LLAMA_NGL:-0}"
    export GHOSTLINK_LLAMA_THREADS="${THREADS}"
    # Only pass the detected GPU name through when a real vendor was found — the
    # Rust-side auto-discovery treats GHOSTLINK_GPU_NAME as an explicit override,
    # so this must stay unset in CPU-only mode (GPU_VENDOR empty) to let it fall
    # through to real hardware probes instead of reporting a fake GPU.
    if [ -n "${GPU_VENDOR:-}" ]; then
        export GHOSTLINK_GPU_NAME="${GPU_NAME}"
    fi

    local NATIVE_ENGINE="simulated"
    LLAMA_PID=""
    MODEL_FILE=""
    MODEL_ALIAS=""
    LLAMA_SERVER_BIN=""

    if [ "$INFERENCE_BACKEND" = "ollama" ]; then
        echo -e "  ${WHITE}▶${NC} ${BOLD}Ollama Inference${NC} ${DIM}(external runtime)${NC}"
        if ! command -v ollama >/dev/null 2>&1; then
            echo -e "  ${RED}✗${NC} ollama not found on PATH"
            echo -e "  ${DIM}Install Ollama or set GHOSTLINK_INFERENCE_BACKEND=native${NC}"
            return 1
        fi
        if ! curl -sf "http://127.0.0.1:11434/api/tags" >/dev/null 2>&1; then
            echo -e "  ${DIM}Starting ollama serve...${NC}"
            ollama serve >/tmp/ghostlink_ollama.log 2>&1 &
            sleep 2
        fi
        if ! wait_for_http "http://127.0.0.1:11434/" "Ollama" 30; then
            echo -e "  ${YELLOW}⚠${NC} Ollama health check failed — API will still start"
        else
            echo -e "  ${GREEN}✓${NC} Ollama ready"
        fi
        NATIVE_ENGINE="ollama"
        echo ""
    else
        # 1. Native Inference Stack (llama-server) — matches Windows launch-ollama.bat
        INFERENCE_BACKEND="native"
        echo -e "  ${WHITE}▶${NC} ${BOLD}Native Inference Stack${NC} ${DIM}(llama.cpp + Ghostlink API)${NC}"
        progress_bar 0 3
        echo " ${DIM}Preparing llama.cpp...${NC}"

        if LLAMA_SERVER_BIN=$(resolve_llama_server_bin); then
            progress_bar 2 3
            echo " ${GREEN}llama.cpp ready${NC}               "
        else
            progress_bar 1 3
            echo " ${YELLOW}Building / downloading Linux llama-server...${NC}"
            # Prefer official Linux prebuilt under WSL (Windows .exe is unusable here)
            if is_wsl || [ "$(host_os_family)" = "linux" ]; then
                LLAMA_SERVER_BIN=$(download_prebuilt_llama 2>/tmp/ghostlink-prebuilt.log) || true
            fi
            if [ -z "${LLAMA_SERVER_BIN:-}" ] || ! is_runnable_native_bin "${LLAMA_SERVER_BIN:-}"; then
                if command -v cmake >/dev/null 2>&1; then
                    build_llama_cpp >/tmp/ghostlink-bootstrap.log 2>&1 || true
                fi
                LLAMA_SERVER_BIN=$(resolve_llama_server_bin || true)
            fi
            if [ -z "${LLAMA_SERVER_BIN:-}" ] || ! is_runnable_native_bin "${LLAMA_SERVER_BIN:-}"; then
                LLAMA_SERVER_BIN=$(download_prebuilt_llama 2>/tmp/ghostlink-prebuilt.log) || true
            fi
            if [ -z "${LLAMA_SERVER_BIN:-}" ] || ! is_runnable_native_bin "${LLAMA_SERVER_BIN:-}"; then
                echo -e "\r${CLEAR_LINE}  ${RED}✗${NC} Native llama-server not found for $(host_os_family)"
                echo -e "  ${DIM}Windows .exe cannot load models from WSL paths (/mnt/c/...).${NC}"
                echo -e "  ${DIM}Fix: set GHOSTLINK_LLAMA_SERVER_BIN to a Linux llama-server, or run .\\launch.bat on Windows.${NC}"
                return 1
            fi
        fi
        if ! is_runnable_native_bin "$LLAMA_SERVER_BIN"; then
            echo -e "  ${RED}✗${NC} Refusing non-native llama-server: $LLAMA_SERVER_BIN"
            echo -e "  ${DIM}Under WSL use a Linux build (prebuilt download or cmake), not llama-server.exe${NC}"
            return 1
        fi
        chmod +x "$LLAMA_SERVER_BIN" 2>/dev/null || true
        export GHOSTLINK_LLAMA_SERVER_BIN="$LLAMA_SERVER_BIN"
        # Prebuilt tarballs ship .so next to the binary
        export LD_LIBRARY_PATH="$(dirname "$LLAMA_SERVER_BIN"):${LD_LIBRARY_PATH:-}"

        if ! MODEL_FILE=$(resolve_model_file); then
            echo -e "  ${DIM}Downloading default tiny model...${NC}"
            curl -L --fail -o "$PROJECT_ROOT/models/stories15M-q4_0.gguf" \
                "https://huggingface.co/ggml-org/models/resolve/main/tinyllamas/stories15M-q4_0.gguf" \
                2>/dev/null || true
            MODEL_FILE=$(resolve_model_file || true)
        fi
        if [ -z "${MODEL_FILE:-}" ] || [ ! -f "$MODEL_FILE" ]; then
            echo -e "  ${RED}✗${NC} No GGUF model found in $PROJECT_ROOT/models"
            return 1
        fi
        MODEL_ALIAS=$(basename "$MODEL_FILE" .gguf)

        if [ "$MODEL_ALIAS" = "stories15M-q4_0" ]; then
            echo -e "  ${YELLOW}⚠${NC} Tiny demo model (15M params, 128-token context). For real chats, open ${BOLD}Models${NC} and load a larger GGUF."
        fi

        # Model file size in GB, used below to cap ngl/ctx down for large
        # models on an integrated GPU regardless of the VRAM tier -- `stat`'s
        # flag differs between GNU (Linux) and BSD (macOS) coreutils, hence
        # trying both.
        MODEL_SIZE_GB=0
        MODEL_SIZE_BYTES=$(stat -c%s "$MODEL_FILE" 2>/dev/null || stat -f%z "$MODEL_FILE" 2>/dev/null || echo 0)
        if [ "${MODEL_SIZE_BYTES:-0}" -gt 0 ] 2>/dev/null; then
            MODEL_SIZE_GB=$(( MODEL_SIZE_BYTES / 1073741824 ))
        fi

        # Refuse a model that cannot fit in RAM plus headroom before loading
        # it: on a 15 GB box a 10 GB model with the desktop app open gets
        # OOM-killed and takes the whole app scope down with it.
        if ! memory_preflight "$MODEL_FILE" "$MODEL_SIZE_BYTES"; then
            return 1
        fi

        # A large model on the Vulkan backend (lspci-detected AMD/Intel iGPU,
        # unified host/device memory) doesn't get a real memory win from
        # offload the way a discrete GPU does: llama.cpp's Vulkan backend
        # duplicates offloaded weights into a separate device-local
        # allocation instead of moving them out of host RAM. Verified
        # directly on a Windows AMD Radeon 860M (same Vulkan backend, same
        # duplication mechanism): loading a 13.6GB model left a 27.6GB host
        # under 1GB free at ngl=-1, vs ~18GB free at ngl=0, for well under 2x
        # the speed. CUDA (real discrete NVIDIA VRAM) and ROCm don't have
        # this problem, so the cap is scoped to Vulkan only -- and an
        # explicit GHOSTLINK_LLAMA_NGL still wins outright either way.
        if [ "$BACKEND" = "vulkan" ] && [ -z "${GHOSTLINK_LLAMA_NGL:-}" ] \
            && [ "${MODEL_SIZE_GB:-0}" -ge 10 ] 2>/dev/null; then
            LLAMA_NGL=0
        fi

        progress_bar 3 3
        echo " ${GREEN}Native stack ready${NC}            "
        echo ""
        # Context size: never leave model default (often 128k) on consumer GPUs.
        if [ -n "${GHOSTLINK_CTX_SIZE:-}" ]; then
            CTX_SIZE=$GHOSTLINK_CTX_SIZE
        elif [ "$BACKEND" = "vulkan" ] && [ "${MODEL_SIZE_GB:-0}" -ge 10 ] 2>/dev/null; then
            CTX_SIZE=4096
        elif [ "$BACKEND" = "vulkan" ] && [ "${MODEL_SIZE_GB:-0}" -ge 5 ] 2>/dev/null; then
            CTX_SIZE=8192
        elif [ "${VRAM_GB:-0}" -ge 16 ] 2>/dev/null; then
            CTX_SIZE=16384
        elif [ "${VRAM_GB:-0}" -ge 12 ] 2>/dev/null; then
            CTX_SIZE=8192
        elif [ "${VRAM_GB:-0}" -ge 8 ] 2>/dev/null; then
            CTX_SIZE=4096
        else
            CTX_SIZE=2048
        fi
        export GHOSTLINK_CTX_SIZE="$CTX_SIZE"

        # Perf defaults: Flash Attention + VRAM-scaled batch + compact KV
        if [ -n "${GHOSTLINK_LLAMA_SERVER_ARGS:-}" ]; then
            LLAMA_PERF_ARGS=($GHOSTLINK_LLAMA_SERVER_ARGS)
        elif [ "$BACKEND" = "cpu" ]; then
            # Keep CPU defaults broadly compatible across tiny and legacy GGUF models.
            LLAMA_PERF_ARGS=(-fa on -b 512 -ub 128)
        elif [ "${VRAM_GB:-0}" -ge 12 ] 2>/dev/null; then
            LLAMA_PERF_ARGS=(-fa on -b 2048 -ub 512 -ctk q8_0 -ctv q8_0)
        elif [ "${VRAM_GB:-0}" -ge 8 ] 2>/dev/null; then
            LLAMA_PERF_ARGS=(-fa on -b 1024 -ub 512 -ctk q8_0 -ctv q8_0)
        elif [ "${VRAM_GB:-0}" -ge 4 ] 2>/dev/null; then
            LLAMA_PERF_ARGS=(-fa on -b 512 -ub 256 -ctk q8_0 -ctv q8_0)
        else
            LLAMA_PERF_ARGS=(-fa on -b 512 -ub 128 -ctk q8_0 -ctv q8_0)
        fi

        if [ -z "${GHOSTLINK_LLAMA_SERVER_ARGS:-}" ] \
            && [[ "$MODEL_ALIAS" =~ ^(stories15M-q4_0|tinyllama-1\.1b-chat-v1\.0\.Q2_K)$ ]]; then
            LLAMA_PERF_ARGS=(-fa on -b 512 -ub 128)
        fi
        export GHOSTLINK_LLAMA_SERVER_ARGS="${GHOSTLINK_LLAMA_SERVER_ARGS:-${LLAMA_PERF_ARGS[*]}}"

        # mlock only when RAM is plentiful (avoids thrash on 16–32GB hosts under load)
        if [ "${GHOSTLINK_MLOCK:-}" = "1" ]; then
            MLOCK_FLAG="--mlock"
        elif [ "${GHOSTLINK_MLOCK:-}" = "0" ]; then
            MLOCK_FLAG=""
        elif [ "$TOTAL_RAM_GB" -lt 24 ] 2>/dev/null; then
            MLOCK_FLAG=""
        fi

        echo -e "  ${DIM}Model: ${MODEL_ALIAS}${NC}"
        echo -e "  ${DIM}llama-server: ${LLAMA_SERVER_BIN}${NC}"
        echo -e "  ${DIM}Starting llama-server: -c ${CTX_SIZE} -ngl ${LLAMA_NGL} -t ${THREADS} ${LLAMA_PERF_ARGS[*]}${NC}"

        # Resolve to a real path (helps when models live on /mnt/c under WSL)
        MODEL_FILE="$(readlink -f "$MODEL_FILE" 2>/dev/null || echo "$MODEL_FILE")"
        if [ ! -r "$MODEL_FILE" ]; then
            echo -e "  ${RED}✗${NC} Model not readable: $MODEL_FILE"
            return 1
        fi

        # Pin the API settings/model catalog to this exact model before the API
        # starts. A clean clone has no settings.json/models.json (or settings
        # pointing at a model that is not installed), which otherwise leaves the
        # API with an empty current model/catalog while llama-server loads one.
        prepare_runtime_settings || return 1
        # Re-read the scheme from the runtime settings we just wrote (a clean
        # clone defaults to TLS; an existing settings.json may say HTTP).
        API_SCHEME=$(get_api_scheme)

        env LD_LIBRARY_PATH="$(dirname "$LLAMA_SERVER_BIN"):${LD_LIBRARY_PATH:-}" \
        "$LLAMA_SERVER_BIN" \
            -m "$MODEL_FILE" \
            --alias "$MODEL_ALIAS" \
            --host 127.0.0.1 --port "$LLAMA_PORT" \
            -c "$CTX_SIZE" \
            -ngl "$LLAMA_NGL" \
            -np 1 \
            -t "$THREADS" \
            "${LLAMA_PERF_ARGS[@]}" \
            $MLOCK_FLAG \
            >/tmp/ghostlink_llama_server.log 2>&1 &
        LLAMA_PID=$!

        # llama-server's own /health body is just {"status":"ok"} — too generic
        # to prove it's actually llama.cpp (the exact same false-positive class
        # fixed for the Ghostlink API's own health checks applies here too, e.g.
        # any web app already bound to this port that happens to have its own
        # /health route). /v1/models includes "owned_by":"llamacpp", which is
        # distinctive enough that nothing else plausibly returns it.
        if ! wait_for_http "http://127.0.0.1:${LLAMA_PORT}/v1/models" "llama-server" 90 "llamacpp" "GHOSTLINK_LLAMA_SERVER_PORT" "$LLAMA_PID" "/tmp/ghostlink_llama_server.log"; then
            echo -e "  ${RED}✗${NC} llama-server failed — see /tmp/ghostlink_llama_server.log"
            echo -e "  ${DIM}Tip: ensure port ${LLAMA_PORT} is free (another web app there will fool a bare health check).${NC}"
            return 1
        fi
        NATIVE_ENGINE="llama_server"
        echo ""
    fi

    # 2. Ghostlink API — ONLY valid GUI API surface (port 8003 by default).
    #    Do NOT point the GUI at llama-server (:8080) or a bare control-plane without /api proxy.
    #    Wrong port => 404/405 on chat, models, settings.
    if [ "$BACKEND_PORT" = "8080" ] || [ "$BACKEND_PORT" = "11434" ]; then
        echo -e "  ${RED}✗${NC} GHOSTLINK_API_PORT=${BACKEND_PORT} is an inference port, not the Ghostlink API."
        echo -e "  ${DIM}Use GHOSTLINK_API_PORT=8003 (default).${NC}"
        return 1
    fi

    echo -e "  ${WHITE}▶${NC} ${BOLD}Ghostlink API Server${NC} ${DIM}(port ${BACKEND_PORT})${NC}"
    progress_bar 0 2
    echo " ${DIM}Starting...${NC}"

    export GHOSTLINK_INFERENCE_BACKEND="$INFERENCE_BACKEND"
    export GHOSTLINK_NATIVE_ENGINE="$NATIVE_ENGINE"
    if [ "$INFERENCE_BACKEND" = "native" ]; then
        export GHOSTLINK_LLAMA_SERVER_URL="http://127.0.0.1:${LLAMA_PORT}"
    fi
    export GHOSTLINK_LLAMA_NGL="${LLAMA_NGL:-0}"
    export GHOSTLINK_LLAMA_THREADS="${THREADS}"
    # Always pin GUI → ghost-link API (never llama-server / ollama ports)
    export VITE_GHOSTLINK_API_BASE="${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}"
    export VITE_PROXY_TARGET="${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}"
    if [ -n "${MODEL_FILE:-}" ]; then
        export GHOSTLINK_MODEL_PATH="$MODEL_FILE"
    fi
    if [ -n "${LLAMA_SERVER_BIN:-}" ]; then
        export GHOSTLINK_LLAMA_SERVER_BIN="$LLAMA_SERVER_BIN"
    fi

    local API_BIN=""
    local API_LAUNCH_MODE="bin"
    if ! API_BIN=$(ensure_api_bin); then
        return 1
    fi
    # Guard: never exec Windows PE under WSL (wrong binary → silent fail / wrong ports)
    if ! is_runnable_native_bin "$API_BIN"; then
        echo -e "  ${RED}✗${NC} Refusing non-native API binary: $API_BIN"
        echo -e "  ${DIM}Under WSL, build Linux binary: cargo build --release -p ghost-link${NC}"
        return 1
    fi
    echo -e "  ${DIM}API binary: ${API_BIN}${NC}"

    (
        cd "$PROJECT_ROOT"
        "$API_BIN" serve "$BACKEND_HOST" "$BACKEND_PORT"
    ) >/tmp/ghostlink_api.log 2>&1 &
    API_PID=$!

    # First boot after cargo build can be slow on /mnt/c
    local api_wait=90
    if is_wsl; then
        api_wait=180
    fi
    if ! wait_for_http "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/health" "Ghostlink API" "$api_wait" "inference_backend" "GHOSTLINK_API_PORT" "$API_PID" "/tmp/ghostlink_api.log"; then
        echo -e "  ${RED}✗${NC} API failed — see /tmp/ghostlink_api.log"
        echo -e "  ${DIM}Tip: ensure port ${BACKEND_PORT} is free and ghost-link is a Linux binary under WSL.${NC}"
        return 1
    fi

    # Every route but /health now requires a real bearer token (see auth.rs) —
    # /api/health checked right below is one of them, so the key ghost-link
    # just persisted (cwd was $PROJECT_ROOT when it started, so that's where
    # it wrote api_key.txt, unless overridden) has to be loaded *before* that
    # check, not after — otherwise every attempt 401s, curl's -f silently
    # swallows it as "not ready yet", and this always times out even though
    # the server answered fine, mistakenly looking like a wrong/outdated
    # process on the port.
    local API_KEY_PATH="${GHOSTLINK_API_KEY_PATH:-$PROJECT_ROOT/api_key.txt}"
    local API_KEY=""
    if [ -f "$API_KEY_PATH" ]; then
        API_KEY=$(cat "$API_KEY_PATH")
    fi
    local AUTH_HEADER=()
    if [ -n "$API_KEY" ]; then
        AUTH_HEADER=(-H "Authorization: Bearer $API_KEY")
    fi

    if ! wait_for_http "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/api/health" "API /api/health" 30 "inference_backend" "GHOSTLINK_API_PORT" "$API_PID" "/tmp/ghostlink_api.log" "$API_KEY"; then
        local health_code
        health_code=$(curl -sk "${AUTH_HEADER[@]}" -o /dev/null -w "%{http_code}" "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/api/health" || echo "000")
        if [ "$health_code" = "401" ]; then
            echo -e "  ${RED}✗${NC} /api/health returned 401 Unauthorized — verify API key in api_key.txt or Bearer token"
        elif [ "$health_code" = "000" ]; then
            echo -e "  ${RED}✗${NC} /api/health failed — API server down or connection refused on port :${BACKEND_PORT}"
        else
            echo -e "  ${RED}✗${NC} /api/health failed (HTTP ${health_code}) — gateway down, API down, or port in use"
        fi
        echo -e "  ${DIM}Check: curl -ik ${AUTH_HEADER[@]+"${AUTH_HEADER[@]}"} ${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/api/health${NC}"
        return 1
    fi

    # Verify critical GUI routes (GET). 405 here means wrong server (e.g. POST-only proxy).
    local code
    for path in /api/settings /api/models; do
        code=$(curl -sk "${AUTH_HEADER[@]}" -o /dev/null -w "%{http_code}" "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}${path}" || echo "000")
        if [ "$API_LAUNCH_MODE" = "bin" ] && { [ "$code" = "404" ] || [ "$code" = "405" ]; }; then
            echo -e "  ${YELLOW}⚠${NC} GET ${path} returned ${code} from prebuilt API binary; retrying with cargo run"

            [ -n "${API_PID:-}" ] && kill "$API_PID" 2>/dev/null || true
            wait "$API_PID" 2>/dev/null || true
            free_port "$BACKEND_PORT"

            (
                cd "$PROJECT_ROOT"
                cargo run -p ghost-link -- serve "$BACKEND_HOST" "$BACKEND_PORT"
            ) >/tmp/ghostlink_api.log 2>&1 &
            API_PID=$!
            API_LAUNCH_MODE="cargo"

            if ! wait_for_http "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/health" "Ghostlink API (cargo fallback)" 90 "inference_backend" "GHOSTLINK_API_PORT" "$API_PID" "/tmp/ghostlink_api.log"; then
                echo -e "  ${RED}✗${NC} API failed after cargo fallback — see /tmp/ghostlink_api.log"
                return 1
            fi
            if ! wait_for_http "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/api/health" "API /api/health (cargo fallback)" 30 "inference_backend" "GHOSTLINK_API_PORT" "$API_PID" "/tmp/ghostlink_api.log" "$API_KEY"; then
                echo -e "  ${RED}✗${NC} /api/health failed after cargo fallback"
                return 1
            fi

            # A passing health check above is not proof the NEW process answered
            # it: if the old process was never actually killed (e.g. free_port
            # had no way to find it, or it was orphaned by shell subshell
            # semantics), the new `cargo run` fails to bind the port, exits, and
            # every health check up to here would have kept talking to the OLD
            # process the whole time — which then still 404s on any route it
            # predates. Catch that here with a clear diagnostic instead of
            # letting it surface as a confusing later 404.
            if ! kill -0 "$API_PID" 2>/dev/null; then
                echo -e "  ${RED}✗${NC} cargo-fallback API process exited — port ${BACKEND_PORT} is likely still held by a stale process"
                echo -e "  ${DIM}Health checks above answered from that stale process, not the rebuild. See /tmp/ghostlink_api.log${NC}"
                echo -e "  ${DIM}Fix: manually stop whatever holds port ${BACKEND_PORT} (e.g. sudo lsof -i:${BACKEND_PORT}) and relaunch.${NC}"
                tail -20 /tmp/ghostlink_api.log 2>/dev/null || true
                return 1
            fi

            code=$(curl -sk "${AUTH_HEADER[@]}" -o /dev/null -w "%{http_code}" "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}${path}" || echo "000")
        fi
        if [ "$code" = "405" ]; then
            echo -e "  ${RED}✗${NC} GET ${path} returned 405 Method Not Allowed"
            echo -e "  ${DIM}Port ${BACKEND_PORT} is not ghost-link. Free the port and relaunch.${NC}"
            return 1
        fi
        if [ "$code" != "200" ]; then
            echo -e "  ${RED}✗${NC} GET ${path} failed (HTTP ${code})"
            return 1
        fi
    done

    # Chat endpoint must accept POST (not 404/405). Empty body → 4xx is OK; 405 is not.
    code=$(curl -sk "${AUTH_HEADER[@]}" -o /dev/null -w "%{http_code}" -X POST \
        -H "Content-Type: application/json" \
        -d '{}' \
        "${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}/api/inference/chat" || echo "000")
    if [ "$code" = "405" ] || [ "$code" = "404" ]; then
        echo -e "  ${RED}✗${NC} POST /api/inference/chat returned HTTP ${code}"
        echo -e "  ${DIM}Wrong API process on :${BACKEND_PORT}. Rebuild: cargo build --release -p ghost-link${NC}"
        return 1
    fi
    echo -e "  ${GREEN}✓${NC} API routes verified (health, settings, models, chat POST)"
    echo ""

    # 3. Control-Plane Gateway (optional) — a Go reverse proxy in front of
    # ghost-link (control-plane/) that adds rate limiting and can serve a
    # built GUI dist standalone. The dev GUI below talks straight to
    # ghost-link either way (see "Always pin GUI -> ghost-link API"), so this
    # is best-effort: no Go toolchain, or a build/start failure, just skips it
    # with a warning rather than aborting the launch.
    echo -e "  ${WHITE}▶${NC} ${BOLD}Control-Plane Gateway${NC} ${DIM}(port ${CONTROL_PLANE_PORT})${NC}"
    local CONTROL_PLANE_BIN=""
    if CONTROL_PLANE_BIN=$(ensure_control_plane_bin); then
        (
            cd "$PROJECT_ROOT"
            PORT="$CONTROL_PLANE_PORT" \
              GHOSTLINK_BACKEND_URL="${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}" \
              "$CONTROL_PLANE_BIN"
        ) >/tmp/ghostlink_control_plane.log 2>&1 &
        CONTROL_PLANE_PID=$!

        if wait_for_http "http://127.0.0.1:${CONTROL_PLANE_PORT}/health" "Control-Plane Gateway" 30 "" "" "$CONTROL_PLANE_PID" "/tmp/ghostlink_control_plane.log"; then
            :
        else
            echo -e "  ${YELLOW}⚠${NC} Control-plane gateway didn't come up — continuing without it (GUI talks to ghost-link directly)"
            kill "$CONTROL_PLANE_PID" 2>/dev/null || true
            wait "$CONTROL_PLANE_PID" 2>/dev/null || true
            unset CONTROL_PLANE_PID
        fi
    else
        echo -e "  ${YELLOW}⚠${NC} Skipping control-plane gateway (Go toolchain not found, or build failed — see /tmp/ghostlink_control_plane_build.log)"
        echo -e "  ${DIM}Optional: install Go (https://go.dev/dl/) to enable it.${NC}"
    fi
    echo ""

    # 4. React Frontend — always targets ghost-link API base above
    echo -e "  ${WHITE}▶${NC} ${BOLD}React Frontend (Vite)${NC} ${DIM}(port ${GUI_PORT})${NC}"
    progress_bar 0 3
    echo " ${DIM}Checking dependencies...${NC}"

    local NODE_BIN=""
    if ! NODE_BIN=$(resolve_node_bin); then
        echo -e "  ${RED}✗${NC} Native Node.js not found (Windows node.exe via WSL interop is not supported)"
        echo -e "  ${DIM}Install in WSL: curl -fsSL https://deb.nodesource.com/setup_20.x | sudo -E bash - && sudo apt-get install -y nodejs${NC}"
        echo -e "  ${DIM}Or use Windows launcher: .\\launch.bat${NC}"
        return 1
    fi
    local NPM_BIN
    NPM_BIN="$(dirname "$NODE_BIN")/npm"
    if [ ! -x "$NPM_BIN" ]; then
        if command -v npm >/dev/null 2>&1 && is_runnable_native_bin "$(command -v npm)"; then
            NPM_BIN=$(command -v npm)
        else
            echo -e "  ${RED}✗${NC} npm not found next to native node at $NODE_BIN"
            return 1
        fi
    fi
    echo -e "  ${DIM}Node: ${NODE_BIN}${NC}"

    cd "$PROJECT_ROOT/ghostlink_gui_modern" || return 1
    # A directory-existence check can't see node_modules drifting out of sync
    # with package.json/package-lock.json — e.g. node_modules copied over from
    # a different OS (Windows launch.bat) missing that platform's optional
    # natives (@rollup/rollup-linux-x64-gnu), or a dependency added via git
    # pull that's already in package-lock.json but was never actually
    # npm-installed into this tree. node_modules/.package-lock.json is npm's
    # own record of what's actually installed, so diff it against the repo's
    # package-lock.json (skipping optional deps that don't apply to this
    # platform) to catch any such drift, not just the one case previously
    # special-cased here.
    local need_npm_install=0
    if [ ! -d "node_modules" ]; then
        need_npm_install=1
    elif ! PATH="$(dirname "$NODE_BIN"):$PATH" "$NODE_BIN" - <<'EOF'
const fs = require('fs');

function platformOk(info) {
    if (info.os && !info.os.includes(process.platform)) return false;
    if (info.cpu && !info.cpu.includes(process.arch)) return false;
    return true;
}

try {
    const want = JSON.parse(fs.readFileSync('package-lock.json', 'utf8')).packages || {};
    const have = JSON.parse(fs.readFileSync('node_modules/.package-lock.json', 'utf8')).packages || {};
    for (const [name, info] of Object.entries(want)) {
        if (name === '') continue;
        if (info.optional && !platformOk(info)) continue;
        const haveInfo = have[name];
        if (!haveInfo || haveInfo.version !== info.version) process.exit(1);
    }
    process.exit(0);
} catch (e) {
    process.exit(1);
}
EOF
    then
        need_npm_install=1
        echo -e "  ${YELLOW}node_modules out of sync with package-lock.json — reinstalling...${NC}"
    fi
    if [ "$need_npm_install" -eq 1 ]; then
        progress_bar 1 3
        echo " ${YELLOW}Installing npm packages...${NC}"
        # Drop previous OS-specific tree so optional deps resolve for this host
        if [ -d "node_modules" ] && [ ! -L "node_modules" ]; then
            rm -rf node_modules
        fi
        PATH="$(dirname "$NODE_BIN"):$PATH" \
          "$NPM_BIN" install --legacy-peer-deps >/tmp/ghostlink_frontend_install.log 2>&1 \
          || {
            echo -e "  ${RED}✗${NC} npm install failed — see /tmp/ghostlink_frontend_install.log"
            tail -40 /tmp/ghostlink_frontend_install.log 2>/dev/null || true
            return 1
          }
    else
        progress_bar 1 3
        echo " ${GREEN}Dependencies cached${NC}         "
    fi

    progress_bar 2 3
    echo " ${DIM}Starting Vite dev server...${NC}"

    # Prefer routing the GUI through the control-plane gateway over pinning
    # it straight at ghost-link (:8003). This matters whenever enable_tls is
    # on (API_SCHEME=https): the browser tab fetches this URL directly from
    # page JS (api.ts's axios baseURL — Vite's own dev-server proxy below is
    # never actually hit), and a real browser has no equivalent of curl -k
    # or the gateway's own InsecureSkipVerify — it cannot be told from
    # application code to trust ghost-link's self-signed loopback cert, so
    # every request just fails with ERR_CERT_AUTHORITY_INVALID (empty
    # models list, "no active model", nothing loads, with no error surfaced
    # anywhere but the browser devtools network tab). The gateway already
    # talks to ghost-link over TLS itself (skipping verification
    # server-side, where that's actually safe — see control-plane's own
    # proxy.go) and exposes plain HTTP to the browser, sidestepping the
    # problem entirely. Only falls back to the direct ghost-link URL (the
    # previous, TLS-unsafe behavior) if the gateway didn't start.
    local GUI_API_TARGET="${API_SCHEME}://${BACKEND_HOST}:${BACKEND_PORT}"
    if [ -n "${CONTROL_PLANE_PID:-}" ]; then
        GUI_API_TARGET="http://127.0.0.1:${CONTROL_PLANE_PORT}"
    fi
    export VITE_GHOSTLINK_API_BASE="$GUI_API_TARGET"
    export VITE_PROXY_TARGET="$GUI_API_TARGET"
    # Clear any stale override that pointed at wrong ports
    unset VITE_GHOSTLINK_BACKEND_URL 2>/dev/null || true
    PATH="$(dirname "$NODE_BIN"):$PATH" \
      VITE_GHOSTLINK_API_BASE="$GUI_API_TARGET" \
      VITE_PROXY_TARGET="$GUI_API_TARGET" \
      "$NPM_BIN" run dev -- --host 127.0.0.1 --port "$GUI_PORT" >/tmp/ghostlink_frontend.log 2>&1 &
    GUI_PID=$!
    cd "$PROJECT_ROOT" || true

    if ! wait_for_http "http://127.0.0.1:${GUI_PORT}" "React Frontend" 60 "" "" "$GUI_PID" "/tmp/ghostlink_frontend.log"; then
        return 1
    fi
    progress_bar 3 3
    echo " ${GREEN}Frontend ready${NC}              "
    echo ""

    echo -e "${BLUE}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
}

# Success screen
show_success() {
    echo -e "${GREEN}┌─ Launch Successful ──────────────────────────────────────────────────────────────┐${NC}"
    echo -e "${GREEN}│${NC}                                                                                 ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}███████╗██╗  ██╗██████╗ ███████╗████████╗██╗   ██╗███████╗${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}██╔════╝██║  ██║██╔══██╗██╔════╝╚══██╔══╝██║   ██║██╔════╝${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}█████╗  ███████║██████╔╝█████╗     ██║   ██║   ██║███████╗${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}██╔══╝  ██╔══██║██╔══██╗██╔══╝     ██║   ██║   ██║╚════██║${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}██║     ██║  ██║██║  ██║███████╗   ██║   ╚██████╔╝███████║${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}   ${BOLD}${WHITE}╚═╝     ╚═╝  ╚═╝╚═╝  ╚═╝╚══════╝   ╚═╝    ╚═════╝ ╚══════╝${NC}                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}                                                                                 ${GREEN}│${NC}"
    local gui_port="${GUI_PORT:-5173}"
    echo -e "${GREEN}│${NC}   ${BOLD}${CYAN}Open Studio at http://127.0.0.1:${gui_port}${NC}                                        ${GREEN}│${NC}"
    echo -e "${GREEN}│${NC}                                                                                 ${GREEN}│${NC}"
    local credit_line="Sovereign Mohawk Proto LLC  ·  Zero-Config LAN Inference Fabric  ·  v$(ghostlink_version)"
    local credit_pad=$(( 81 - 3 - ${#credit_line} ))
    [ "$credit_pad" -lt 0 ] && credit_pad=0
    printf "${GREEN}│${NC}   ${DIM}%s${NC}%*s${GREEN}│${NC}\n" "$credit_line" "$credit_pad" ""
    echo -e "${GREEN}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
    
    local api_port="${GHOSTLINK_API_PORT:-8003}"
    local api_scheme
    api_scheme=$(get_api_scheme)
    local llama_port="${GHOSTLINK_LLAMA_SERVER_PORT:-8080}"
    local inference="${GHOSTLINK_INFERENCE_BACKEND:-native}"

    echo -e "${BLUE}┌─ Service Endpoints ──────────────────────────────────────────────────────────────┐${NC}"
    echo -e "${BLUE}│${NC}  ${WHITE}▶${NC} ${BOLD}Web Interface${NC}      → ${CYAN}http://127.0.0.1:${gui_port}${NC}"
    echo -e "${BLUE}│${NC}  ${WHITE}▶${NC} ${BOLD}API Server${NC}         → ${CYAN}${api_scheme}://127.0.0.1:${api_port}${NC}"
    if [ -n "${CONTROL_PLANE_PID:-}" ]; then
        echo -e "${BLUE}│${NC}  ${WHITE}▶${NC} ${BOLD}Control-Plane${NC}      → ${CYAN}http://127.0.0.1:${GHOSTLINK_CONTROL_PLANE_PORT:-8000}${NC} ${DIM}(optional gateway)${NC}"
    fi
    if [ "$inference" = "ollama" ]; then
        echo -e "${BLUE}│${NC}  ${WHITE}▶${NC} ${BOLD}Ollama${NC}             → ${CYAN}http://127.0.0.1:11434${NC}"
    else
        echo -e "${BLUE}│${NC}  ${WHITE}▶${NC} ${BOLD}Native Inference${NC}   → ${CYAN}http://127.0.0.1:${llama_port}${NC} ${DIM}(llama-server)${NC}"
    fi
    echo -e "${BLUE}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
    
    echo -e "${YELLOW}┌─ Quick Start ────────────────────────────────────────────────────────────────────┐${NC}"
    echo -e "${YELLOW}│${NC}  ${WHITE}1.${NC} Open ${CYAN}http://127.0.0.1:${gui_port}${NC} in your browser"
    echo -e "${YELLOW}│${NC}  ${WHITE}2.${NC} Go to ${BOLD}Models${NC} tab → Load a model (dynamic load/unload supported)"
    echo -e "${YELLOW}│${NC}  ${WHITE}3.${NC} Settings → switch inference_backend between ${BOLD}native${NC} and ${BOLD}ollama${NC}"
    echo -e "${YELLOW}│${NC}  ${WHITE}4.${NC} Switch to ${BOLD}Chat${NC} tab → Start talking"
    echo -e "${YELLOW}│${NC}  ${WHITE}5.${NC} Runtime: ${BOLD}GHOSTLINK_INFERENCE_BACKEND=ollama|native${NC} ./launch.sh"
    echo -e "${YELLOW}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
    
echo -e "  ${DIM}Hardware: ${GPU_NAME:-CPU} (${BACKEND})${NC}"
echo -e "  ${DIM}RAM: ${RAM_GB} GB | GPU Layers: ${LLAMA_NGL:-0} | Threads: ${THREADS:-auto}${NC}"
[[ -n "$NPU_DETECTED" ]] && echo -e "  ${DIM}NPU: $NPU_DETECTED${NC}"
echo ""
echo -e "${DIM}Runtime Configuration:${NC}"
echo -e "  ${DIM}• Inference backend: ${inference}${NC}"
echo -e "  ${DIM}• Native engine: ${GHOSTLINK_NATIVE_ENGINE:-llama_server}${NC}"
echo -e "  ${DIM}• GPU backend: ${BACKEND}${NC}"
[ -n "${MODEL_ALIAS:-}" ] && echo -e "  ${DIM}• Model: ${MODEL_ALIAS}${NC}"
[ -n "${GHOSTLINK_LLAMA_SERVER_BIN:-}" ] && echo -e "  ${DIM}• llama-server bin: ${GHOSTLINK_LLAMA_SERVER_BIN}${NC}"
[ "$BACKEND" = "rocm" ] && echo -e "  ${DIM}• HSA_OVERRIDE_GFX_VERSION: $HSA_OVERRIDE_GFX_VERSION${NC}"
[ "$BACKEND" = "rocm" ] && echo -e "  ${DIM}• HIP_PLATFORM: $HIP_PLATFORM${NC}"
echo ""
echo -e "${DIM}Press ${BOLD}Ctrl+C${NC} ${DIM}to stop all services${NC}"
echo -e "${DIM}Logs: /tmp/ghostlink_*.log${NC}"
echo ""

# First-run key: the GUI gate needs it and it isn't surfaced anywhere else.
local api_key_path="${GHOSTLINK_API_KEY_PATH:-$PROJECT_ROOT/api_key.txt}"
if [ -f "$api_key_path" ]; then
    local api_key
    api_key=$(cat "$api_key_path" 2>/dev/null || true)
    if [ -n "$api_key" ]; then
        echo -e "${YELLOW}┌─ First Run ───────────────────────────────────────────────────────────────────┐${NC}"
        echo -e "${YELLOW}│${NC}  Paste this API key into the Ghostlink Studio key gate: ${CYAN}${api_key}${NC}"
        echo -e "${YELLOW}│${NC}  Saved in ${DIM}${api_key_path}${NC}"
        echo -e "${YELLOW}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
        echo ""
    fi
fi
}

# Cleanup on exit. Preserve the original exit status: a failed launch
# must not report success just because the EXIT trap ran.
cleanup() {
    local status=$?
    echo -e "\n${YELLOW}Shutting down services...${NC}"
    [ -n "${GUI_PID:-}" ] && kill $GUI_PID 2>/dev/null && wait $GUI_PID 2>/dev/null || true
    [ -n "${API_PID:-}" ] && kill $API_PID 2>/dev/null && wait $API_PID 2>/dev/null || true
    [ -n "${CONTROL_PLANE_PID:-}" ] && kill $CONTROL_PLANE_PID 2>/dev/null && wait $CONTROL_PLANE_PID 2>/dev/null || true
    [ -n "${LLAMA_PID:-}" ] && kill $LLAMA_PID 2>/dev/null && wait $LLAMA_PID 2>/dev/null || true
    # Port-scoped cleanup only (see start_services) — never a blind system-wide pkill.
    free_port "${GHOSTLINK_API_PORT:-8003}" 2>/dev/null || true
    free_port "${GHOSTLINK_LLAMA_SERVER_PORT:-8080}" 2>/dev/null || true
    free_port "${GUI_PORT:-5173}" 2>/dev/null || true
    free_port "${GHOSTLINK_CONTROL_PLANE_PORT:-8000}" 2>/dev/null || true
    echo -e "${GREEN}✓${NC} All services stopped."
    echo -e "${SHOW_CURSOR}"
    tput cnorm 2>/dev/null
    exit "$status"
}

# Main cinematic sequence
main() {
    # Detect Git Bash / MSYS (not WSL) and redirect to launch.bat
    if [[ "$(uname -s)" =~ MINGW|MSYS|CYGWIN ]]; then
        echo -e "${YELLOW}Windows shell detected.${NC} Please use ${BOLD}launch.bat${NC} instead of launch.sh."
        echo -e "Run: ${CYAN}.\\launch.bat${NC}"
        exit 1
    fi

    if is_wsl; then
        echo -e "${CYAN}WSL detected (${WSL_DISTRO_NAME:-WSL2}).${NC} Using Linux binaries only (ignoring Windows .exe)."
        echo -e "${DIM}API must be http://127.0.0.1:8003 — not llama-server :8080.${NC}"
        echo -e "${DIM}For GPU/Windows-native stack, prefer: .\\launch.bat${NC}"
        echo ""
    fi
    
    echo -e "${HIDE_CURSOR}"
    show_banner
    sleep 0.5
    
    # Cinematic intro text
    echo -e "${DIM}  Initializing distributed LLM inference fabric...${NC}"
    sleep 0.8
    echo -e "${DIM}  Loading neural pathways...${NC}"
    sleep 0.5
    echo -e "${DIM}  Calibrating tensor cores...${NC}"
    sleep 0.5
    echo ""
    
    show_system_info
    echo -e "${BLUE}┌─ Hardware Detection ─────────────────────────────────────────────────────────────┐${NC}"
    detect_cpu_ram
    detect_gpu
    echo -e "${BLUE}└────────────────────────────────────────────────────────────────────────────────────┘${NC}"
    echo ""
    check_components
    start_services || exit 1
    show_success

    # Open the GUI once the services are up (opt out with GHOSTLINK_NO_BROWSER=1).
    if [ "${GHOSTLINK_NO_BROWSER:-0}" != "1" ]; then
        local gui_url="http://127.0.0.1:${GUI_PORT:-5173}"
        if command -v xdg-open >/dev/null 2>&1; then
            (xdg-open "$gui_url" >/dev/null 2>&1 &)
        elif command -v open >/dev/null 2>&1; then
            (open "$gui_url" >/dev/null 2>&1 &)
        elif command -v powershell.exe >/dev/null 2>&1; then
            (powershell.exe -NoProfile -Command "Start-Process '$gui_url'" >/dev/null 2>&1 &)
        fi
    fi

    # Keep running until Ctrl+C
    wait
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    trap cleanup EXIT INT TERM
    main "$@"
fi