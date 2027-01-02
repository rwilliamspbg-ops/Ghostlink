#!/usr/bin/env bash
# Ghostlink API benchmark / smoke.
#
# DEFAULT IS READ-ONLY. No endpoint that mutates server state is called unless
# you pass --mutating explicitly, and even then security/auth toggles
# (/api/security/pqc/enable, /api/security/jwt/refresh) are deliberately never
# benchmarked because they change security state or invalidate credentials.
#
# Usage:
#   benchmarks/api-benchmark.sh --base http://127.0.0.1:8003 \
#       --requests 20 --concurrency 4 --token-file api_key.txt \
#       --json-out tmp/api.json --md-out tmp/api.md
#
# Options:
#   --base URL             server base URL (default http://127.0.0.1:8003)
#   --requests N           requests per endpoint (default 20)
#   --concurrency N        simultaneous requests (default 4)
#   --token-file FILE      read bearer token from FILE (default api_key.txt if present)
#   --token TOKEN          bearer token literal (prefer --token-file in shared shells)
#   --mutating             opt in to state-changing /api/workers/add (dedicated
#                         worker; run against a test tenant/instance only)
#   --skip name[,name]     skip endpoint names (comma separated)
#   --json-out FILE        write JSON results (default tmp/api-benchmark.json)
#   --md-out FILE          write Markdown results (default tmp/api-benchmark.md)
#   -h, --help             show this help
#
# Exit codes: 0 all requests 2xx/3xx, 1 any non-2xx/3xx or connection failure,
#             2 setup/usage error (unreachable server, bad args).

set -euo pipefail

BASE="http://127.0.0.1:8003"
REQUESTS="${REQUESTS:-20}"
CONCURRENCY="${CONCURRENCY:-4}"
TOKEN_FILE="${GHOSTLINK_API_KEY_FILE:-api_key.txt}"
TOKEN="${TOKEN:-}"
MUTATING=0
JSON_OUT="tmp/api-benchmark.json"
MD_OUT="tmp/api-benchmark.md"
SKIP=""

usage() {
    sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --base) BASE="${2:?--base needs a value}"; shift 2 ;;
        --requests) REQUESTS="${2:?--requests needs a value}"; shift 2 ;;
        --concurrency) CONCURRENCY="${2:?--concurrency needs a value}"; shift 2 ;;
        --token-file) TOKEN_FILE="${2:?--token-file needs a value}"; shift 2 ;;
        --token) TOKEN="${2:?--token needs a value}"; shift 2 ;;
        --mutating) MUTATING=1; shift ;;
        --skip) SKIP="${2:?--skip needs a value}"; shift 2 ;;
        --json-out) JSON_OUT="${2:?--json-out needs a value}"; shift 2 ;;
        --md-out) MD_OUT="${2:?--md-out needs a value}"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "unknown option: $1" >&2; exit 2 ;;
        *) BASE="$1"; shift ;;
    esac
done

if ! [[ "$REQUESTS" =~ ^[0-9]+$ ]] || [[ "$REQUESTS" -lt 1 ]]; then
    echo "error: --requests must be a positive integer" >&2
    exit 2
fi
if ! [[ "$CONCURRENCY" =~ ^[0-9]+$ ]] || [[ "$CONCURRENCY" -lt 1 ]]; then
    echo "error: --concurrency must be a positive integer" >&2
    exit 2
fi

if [[ -z "$TOKEN" && -r "$TOKEN_FILE" ]]; then
    TOKEN="$(cat "$TOKEN_FILE")"
fi

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT
mkdir -p "$(dirname "$JSON_OUT")" "$(dirname "$MD_OUT")"

# name<TAB>method<TAB>path<TAB>body
# Read-only by default: every route here is a GET and changes no state.
read_only_endpoints=(
    $'health\tGET\t/health\t'
    $'models\tGET\t/api/models\t'
    $'metrics\tGET\t/api/metrics\t'
    $'workers\tGET\t/api/workers\t'
    $'sessions\tGET\t/api/sessions\t'
    $'settings\tGET\t/api/settings\t'
    $'audit_log\tGET\t/api/security/audit-log\t'
)

mutating_endpoints=(
    # Opt-in only. Adds one worker record; use a dedicated test tenant/instance.
    $'workers_add\tPOST\t/api/workers/add\t{"host":"127.0.0.1","port":1}'
)

should_skip() {
    local name="$1" item
    IFS=',' read -ra items <<< "$SKIP"
    for item in "${items[@]}"; do
        [[ "$item" == "$name" ]] && return 0
    done
    return 1
}

ENDPOINTS=("${read_only_endpoints[@]}")
if [[ "$MUTATING" == "1" ]]; then
    ENDPOINTS+=("${mutating_endpoints[@]}")
fi

ACTIVE=()
for endpoint in "${ENDPOINTS[@]}"; do
    name="${endpoint%%$'\t'*}"
    if should_skip "$name"; then
        continue
    fi
    ACTIVE+=("$endpoint")
done

if [[ "${#ACTIVE[@]}" -eq 0 ]]; then
    echo "error: no endpoints to run (all skipped?)" >&2
    exit 2
fi

AUTH_HEADER=""
if [[ -n "$TOKEN" ]]; then
    AUTH_HEADER="Authorization: Bearer $TOKEN"
else
    echo "warning: no token found (looked at $TOKEN_FILE); requests will be unauthenticated and may return 401/403" >&2
fi

echo "========================================="
echo " Ghostlink API Benchmark"
echo " Target:      $BASE"
echo " Requests:    $REQUESTS per endpoint"
echo " Concurrency: $CONCURRENCY"
if [[ "$MUTATING" == "1" ]]; then
    echo " Mode:        MUTATING (opt-in) — /api/workers/add only; no security toggles"
else
    echo " Mode:        read-only (no state-changing endpoints)"
fi
echo "========================================="
echo ""

# Health gate: fail clearly if the server is not reachable, rather than
# reporting a wall of connection errors as a benchmark.
health_code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} "$BASE/health" 2>/dev/null || echo "000")"
if [[ "$health_code" != "200" && "$health_code" != "204" ]]; then
    echo "error: server at $BASE did not become healthy (GET /health -> $health_code)" >&2
    exit 2
fi

run_one() {
    local spec="$1"
    local name method path body
    IFS=$'\t' read -r name method path body <<< "$spec"
    local -a body_args=()
    if [[ "$method" == "POST" && -n "$body" ]]; then
        body_args=(-d "$body")
    fi
    local -a auth_args=()
    if [[ -n "${AUTH_HEADER:-}" ]]; then
        auth_args=(-H "$AUTH_HEADER")
    fi
    local result
    result="$(curl -s -o /dev/null --max-time 20 -X "$method" \
        "${auth_args[@]}" \
        -H 'Content-Type: application/json' \
        "${body_args[@]}" \
        -w '%{http_code} %{time_total}' \
        "$BASE$path" 2>/dev/null)" || result="000 0.000000"
    printf '%s %s %s %s\n' "$name" "$method" "$path" "$result" >> "$TMPDIR/$name.raw"
}
export -f run_one
export BASE AUTH_HEADER TMPDIR

# Build the task list once: one line per request.
TASKS_FILE="$TMPDIR/tasks.txt"
: > "$TASKS_FILE"
for endpoint in "${ACTIVE[@]}"; do
    for ((i = 0; i < REQUESTS; i++)); do
        printf '%s\n' "$endpoint" >> "$TASKS_FILE"
    done
done

WALL_START="$(date +%s%3N)"
xargs -d '\n' -P "$CONCURRENCY" -n 1 -a "$TASKS_FILE" bash -c 'run_one "$1"' _
WALL_END="$(date +%s%3N)"
WALL_MS=$(( WALL_END - WALL_START ))

python3 - "$TMPDIR" "$JSON_OUT" "$MD_OUT" "$REQUESTS" "$CONCURRENCY" "$MUTATING" "$BASE" "$WALL_MS" <<'PY'
import json
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

tmpdir, json_out, md_out, requests_per_endpoint, concurrency, mutating, base, wall_ms = sys.argv[1:]
requests_per_endpoint = int(requests_per_endpoint)
concurrency = int(concurrency)
wall_ms = int(wall_ms)

def quantile(values, q):
    if not values:
        return None
    ordered = sorted(values)
    if q <= 0:
        return ordered[0]
    if q >= 1:
        return ordered[-1]
    pos = (len(ordered) - 1) * q
    lo = int(pos)
    hi = min(lo + 1, len(ordered) - 1)
    frac = pos - lo
    return ordered[lo] * (1 - frac) + ordered[hi] * frac

endpoints = []
for raw in sorted(Path(tmpdir).glob("*.raw")):
    rows = []
    for line in raw.read_text().splitlines():
        parts = line.split()
        if len(parts) < 4:
            continue
        name, method, path, code, elapsed = parts[0], parts[1], parts[2], parts[3], parts[4]
        try:
            code_i = int(code)
            elapsed_ms = float(elapsed) * 1000.0
        except ValueError:
            continue
        rows.append((name, method, path, code_i, elapsed_ms))
    if not rows:
        continue
    latencies = [row[4] for row in rows]
    oks = [row for row in rows if 200 <= row[3] < 400]
    endpoints.append({
        "name": rows[0][0],
        "method": rows[0][1],
        "path": rows[0][2],
        "requests": len(rows),
        "ok": len(oks),
        "failed": len(rows) - len(oks),
        "p50_ms": quantile(latencies, 0.50),
        "p95_ms": quantile(latencies, 0.95),
        "max_ms": max(latencies),
        "avg_ms": statistics.mean(latencies),
        "status_codes": sorted({row[3] for row in rows}),
    })

total_requests = sum(e["requests"] for e in endpoints)
total_ok = sum(e["ok"] for e in endpoints)
total_failed = sum(e["failed"] for e in endpoints)
wall_s = wall_ms / 1000.0
result = {
    "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "base": base,
    "mode": "mutating" if mutating == "1" else "read-only",
    "requests_per_endpoint": requests_per_endpoint,
    "concurrency": concurrency,
    "wall_ms": wall_ms,
    "totals": {
        "requests": total_requests,
        "ok": total_ok,
        "failed": total_failed,
        "error_rate": (total_failed / total_requests) if total_requests else 0.0,
        "throughput_rps": (total_ok / wall_s) if wall_s > 0 else 0.0,
    },
    "endpoints": endpoints,
}
Path(json_out).write_text(json.dumps(result, indent=2), encoding="utf-8")

lines = [
    "# API benchmark",
    "",
    f"- Base: `{base}`",
    f"- Mode: {'MUTATING (opt-in)' if mutating == '1' else 'read-only'}",
    f"- {requests_per_endpoint} requests/endpoint, concurrency {concurrency}",
    f"- Wall: {wall_ms} ms; OK {total_ok}/{total_requests} "
    f"({(total_failed / total_requests if total_requests else 0):.2%} errors)",
    f"- Throughput: {result['totals']['throughput_rps']:.1f} req/s (OK requests / wall)",
    "",
    "| endpoint | method | path | ok | failed | p50 (ms) | p95 (ms) | max (ms) | status codes |",
    "|---|---|---:|---:|---:|---:|---:|---:|---|",
]
for e in endpoints:
    lines.append(
        f"| {e['name']} | {e['method']} | `{e['path']}` | {e['ok']}/{e['requests']} | "
        f"{e['failed']} | {e['p50_ms']:.2f} | {e['p95_ms']:.2f} | {e['max_ms']:.2f} | "
        f"{','.join(str(c) for c in e['status_codes'])} |"
    )
lines.append("")
Path(md_out).write_text("\n".join(lines), encoding="utf-8")

print(f"wrote {json_out}")
print(f"wrote {md_out}")
for e in endpoints:
    print(
        f"  {e['name']:<12} {e['ok']}/{e['requests']} ok  "
        f"p50={e['p50_ms']:.2f}ms p95={e['p95_ms']:.2f}ms "
        f"codes={','.join(str(c) for c in e['status_codes'])}"
    )
print(
    f"  aggregate: {total_ok}/{total_requests} ok, "
    f"{result['totals']['throughput_rps']:.1f} req/s"
)

if total_failed:
    sys.exit(1)
PY