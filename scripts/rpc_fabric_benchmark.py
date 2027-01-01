#!/usr/bin/env python3
"""Real single-node vs. multi-node benchmark for Ghostlink's ggml-rpc
distributed-inference path (docker-compose.rpc-fabric-benchmark.yml).

Unlike scripts/remote_flow_benchmark.py (which drives the synthetic
`flow`/`stage-worker` pipeline harness — fake f32 payloads timed through a
TCP bridge, no real model math) and scripts/rpc_fabric_assert.py (a pass/
fail CI correctness gate, not a benchmark), this script:

  1. Runs N repeated timed chat completions through the REAL distributed
     path — `distributed_inference: true` on the coordinator, a real
     `llama-server --rpc <contributor>:50052 -ts <split>` process, real
     cross-container RPC tensor execution (see crates/ghost-link/src/
     rpc_cluster.rs) — verified per-phase the same way
     scripts/rpc_fabric_assert.py does: `real_inference: true` in the
     response, plus fresh "Accepted client connection" lines in the
     contributor's ggml-rpc-server log (GHOSTLINK_RPC_SERVER_LOG).
  2. Also runs the same N trials in single-node mode
     (`distributed_inference: false`, coordinator alone) against the exact
     same model and prompt, so the numbers show what distribution actually
     costs or gains here — not one number in isolation.
  3. Records real per-container memory (cgroup memory.current, not `docker
     stats`' cache-inclusive summary) right after each phase's model load,
     to answer the "does a tensor-split reduce the coordinator's own local
     memory footprint" question empirically instead of by assumption.

Uses the OpenAI-compatible-but-metrics-bearing `/api/inference/chat` route
(the GUI's chat endpoint — NOT `/v1/chat/completions`, which returns no
token/timing data at all), which reports `tokens_generated`,
`tokens_estimated` (a word-count prompt-token estimate — see
`handle_gui_chat` in crates/ghost-link/src/main.rs, `token_estimate =
req.message.split_whitespace().count()...` — not an exact tokenizer count),
and `metrics.throughput` (tokens_out / measured llama-server generation
wall time, computed server-side).

Output shape mirrors scripts/remote_flow_benchmark.py: raw per-run JSON
plus a summary.json with avg/min/max, for each of the two modes.

Compute-split proof (--require-compute-split)
  The distributed phase additionally requires evidence that real layers were
  executed on the contributor, not just that a TCP connection was opened:
    * the coordinator's own log shows a non-zero effective -ngl plus
      `--rpc <peer>` and `-ts <split>` (parsed from the same lines
      ghost-link uses to build the child command line);
    * GET /api/cluster/topology reports an active split whose remote weight
      share is >= --min-remote-share (default 1%, matching the server's
      MIN_REMOTE_SHARE_THRESHOLD);
    * the contributor's ggml-rpc-server log contains new COMPUTE/TRANSFER
      events produced by this phase (connection lines alone are rejected).
  The log is snapshotted before the phase and diffed after, so stale lines
  from an earlier run cannot satisfy the gate. With -ngl 0 (the CPU-safe
  default) the gate fails by design — that configuration is connectivity-only.

Content parity (--require-parity)
  Runs the same prompt/max_tokens single-node and distributed, hashes the
  generated text per run, and fails on any mismatch. Because this server
  build ignores per-request temperature (GuiChatRequest.temperature is dead
  code), the harness patches the server default temperature to
  --parity-temperature (0 = greedy) for both phases and restores it
  afterwards. Without deterministic decoding, exact content parity is not
  expected and the flag is not used.

Default behavior is unchanged: no flag => the previous connectivity-only
benchmark, and -ngl 0 remains the CPU-safe default in the entrypoint/compose.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import statistics
import subprocess
import sys
import time
from pathlib import Path

import requests
import urllib3

# Make the repo root importable when this file is executed directly
# (`python3 scripts/rpc_fabric_benchmark.py`) so the shared evidence parsers in
# rpc_fabric_assert.py can be imported without duplicating the logic.
_REPO_ROOT = Path(__file__).resolve().parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from scripts.rpc_fabric_assert import (  # noqa: E402
    check_compute_split_evidence,
    new_log_suffix,
    parse_rpc_log_compute_evidence,
    preflight_compute_split,
)

urllib3.disable_warnings(urllib3.exceptions.InsecureRequestWarning)

DEFAULT_PROMPT = (
    "Explain in one paragraph why distributed systems need consensus "
    "protocols, and give one real-world example."
)


def log(msg: str) -> None:
    print(f"[bench] {msg}", flush=True)


def wait_http(url: str, label: str, attempts: int = 90, delay: float = 2.0):
    last_err = None
    for i in range(1, attempts + 1):
        try:
            resp = requests.get(url, timeout=3, verify=False)
            if resp.ok:
                log(f"{label} is ready ({url}) after {i} attempt(s)")
                return resp
        except requests.RequestException as err:
            last_err = err
        time.sleep(delay)
    raise SystemExit(f"FAIL: {label} never became ready at {url}: {last_err}")


def docker_exec(container: str, *cmd: str) -> str:
    result = subprocess.run(
        ["docker", "exec", container, *cmd],
        capture_output=True,
        text=True,
    )
    return (result.stdout + result.stderr).strip()


def read_cgroup_memory_bytes(container: str) -> dict:
    """Real resident memory (cgroup, not docker stats' derived/cached
    number) for `container`. Tries cgroup v2 first, falls back to v1.
    Returns current usage plus (when available from memory.stat) the
    anon-vs-file breakdown, which is the load-bearing distinction for the
    mmap question this script investigates: file-backed pages from an
    mmap'd GGUF are reclaimable cache, not the same as real committed
    anonymous memory.
    """
    current_raw = docker_exec(container, "cat", "/sys/fs/cgroup/memory.current")
    if current_raw and current_raw.strip().isdigit():
        stat_raw = docker_exec(container, "cat", "/sys/fs/cgroup/memory.stat")
        stat = {}
        for line in stat_raw.splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1].isdigit():
                stat[parts[0]] = int(parts[1])
        return {
            "cgroup_version": 2,
            "memory_current_bytes": int(current_raw.strip()),
            "anon_bytes": stat.get("anon"),
            "file_bytes": stat.get("file"),
        }

    # cgroup v1 fallback
    usage_raw = docker_exec(container, "cat", "/sys/fs/cgroup/memory/memory.usage_in_bytes")
    if usage_raw and usage_raw.strip().isdigit():
        stat_raw = docker_exec(container, "cat", "/sys/fs/cgroup/memory/memory.stat")
        stat = {}
        for line in stat_raw.splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1].isdigit():
                stat[parts[0]] = int(parts[1])
        return {
            "cgroup_version": 1,
            "memory_current_bytes": int(usage_raw.strip()),
            "anon_bytes": stat.get("total_rss"),
            "file_bytes": stat.get("total_cache"),
        }

    return {"cgroup_version": None, "memory_current_bytes": None, "anon_bytes": None, "file_bytes": None}


def count_rpc_log_lines(container: str, log_path: str, marker: str = "Accepted client connection") -> int:
    raw = docker_exec(container, "cat", log_path)
    return sum(1 for line in raw.splitlines() if marker in line)


def patch_distributed_inference(base: str, headers: dict, enabled: bool, ctx_size: int = 0) -> dict:
    updates = {"distributed_inference": enabled}
    if ctx_size and ctx_size > 0:
        updates["ctx_size"] = ctx_size
    r = requests.post(
        f"{base}/api/settings",
        json=updates,
        headers=headers,
        timeout=10,
        verify=False,
    )
    r.raise_for_status()
    settings = requests.get(f"{base}/api/settings", headers=headers, timeout=10, verify=False).json()
    if bool(settings.get("distributed_inference")) != enabled:
        raise SystemExit(f"FAIL: distributed_inference did not stick to {enabled}: {settings}")
    return settings


def load_model(base: str, headers: dict, model: str, timeout: int = 180) -> dict:
    r = requests.post(
        f"{base}/api/models/load",
        json={"model": model},
        headers=headers,
        timeout=timeout,
        verify=False,
    )
    r.raise_for_status()
    result = r.json()
    if "error" in result:
        raise SystemExit(f"FAIL: model load reported an error: {result}")
    return result


def run_chat(base: str, headers: dict, prompt: str, max_tokens: int, timeout: int = 180) -> dict:
    wall_start = time.time()
    r = requests.post(
        f"{base}/api/inference/chat",
        json={"message": prompt, "max_tokens": max_tokens},
        headers=headers,
        timeout=timeout,
        verify=False,
    )
    wall_ms = (time.time() - wall_start) * 1000.0
    r.raise_for_status()
    result = r.json()
    result["_measured_wall_ms"] = wall_ms
    content = result.get("response") or result.get("content") or ""
    result["_content"] = content
    result["_content_sha256"] = hashlib.sha256(content.encode("utf-8")).hexdigest()
    return result


def patch_setting(base: str, headers: dict, updates: dict) -> dict:
    """PATCH live /api/settings fields and read them back."""
    r = requests.post(
        f"{base}/api/settings",
        json=updates,
        headers=headers,
        timeout=10,
        verify=False,
    )
    r.raise_for_status()
    settings = requests.get(f"{base}/api/settings", headers=headers, timeout=10, verify=False).json()
    return settings


def memory_split_evidence(reference: dict | None, current: dict | None) -> dict:
    """Compare cgroup anon memory between the single-node and split phases.

    A real split should leave the contributor holding substantially more
    anonymous memory (it received the model buffers) and the coordinator holding
    less (it no longer keeps them locally). Uses anon_bytes when available
    (cgroup v2 memory.stat anon, or v1 total_rss) and falls back to
    memory_current_bytes when anon is not reported.
    """
    if not reference or not current:
        return {"worker_received_buffers_plausible": False, "note": "missing baseline phase"}

    def anon(phase: dict, container: str) -> int | None:
        mem = (phase.get("post_load_memory_bytes") or {}).get(container) or {}
        value = mem.get("anon_bytes")
        if value is None:
            value = mem.get("memory_current_bytes")
        return value

    s_coord = anon(reference, "coordinator")
    d_coord = anon(current, "coordinator")
    s_worker = anon(reference, "contributor")
    d_worker = anon(current, "contributor")
    plausible = bool(
        s_worker is not None and d_worker is not None and s_coord is not None and d_coord is not None
        and d_worker > 1.5 * max(s_worker, 1)
        and d_coord < 0.9 * s_coord
    )
    return {
        "single_node_coordinator_anon_bytes": s_coord,
        "distributed_coordinator_anon_bytes": d_coord,
        "single_node_contributor_anon_bytes": s_worker,
        "distributed_contributor_anon_bytes": d_worker,
        "worker_received_buffers_plausible": plausible,
        "note": "anon-memory comparison between the single-node and split phases; not per-layer proof",
    }


def run_phase(
    label: str,
    base: str,
    headers: dict,
    model: str,
    prompt: str,
    max_tokens: int,
    runs: int,
    output_dir: Path,
    coordinator_container: str,
    contributor_container: str,
    rpc_log_path: str,
    expect_distributed: bool,
    ctx_size: int = 0,
    require_compute_split: bool = False,
    min_remote_share: float = 0.01,
    require_rpc_log: bool = False,
    reference_phase: dict | None = None,
) -> dict:
    log(f"=== Phase: {label} (distributed_inference={expect_distributed}) ===")
    settings = patch_distributed_inference(base, headers, expect_distributed, ctx_size=ctx_size)

    # Snapshot the contributor RPC log before this phase's model load so the
    # compute-split evidence counts only events produced by this phase, not
    # stale lines from an earlier phase/run in the same container lifetime.
    rpc_log_before = docker_exec(contributor_container, "cat", rpc_log_path)
    connections_before = count_rpc_log_lines(contributor_container, rpc_log_path)

    load_started = time.time()
    load_result = load_model(base, headers, model)
    load_ms = (time.time() - load_started) * 1000.0
    log(f"model load took {load_ms:.0f} ms: {load_result}")

    # Settle briefly after llama-server reports ready before sampling
    # memory — RSS/page-cache after a fresh exec/mmap can still be settling
    # for a few hundred ms.
    time.sleep(2.0)
    post_load_memory = {
        "coordinator": read_cgroup_memory_bytes(coordinator_container),
        "contributor": read_cgroup_memory_bytes(contributor_container),
    }
    log(f"post-load memory: {post_load_memory}")

    run_files = []
    peak_memory = {"coordinator": 0, "contributor": 0}

    def sample_peak():
        for name, container in (("coordinator", coordinator_container), ("contributor", contributor_container)):
            mem = read_cgroup_memory_bytes(container)
            val = mem.get("memory_current_bytes") or 0
            if val > peak_memory[name]:
                peak_memory[name] = val

    sample_peak()

    for i in range(1, runs + 1):
        result = run_chat(base, headers, prompt, max_tokens)
        sample_peak()

        real_inference = result.get("real_inference")
        metrics = result.get("metrics", {})
        run_record = {
            "run": i,
            "phase": label,
            "real_inference": real_inference,
            "tokens_estimated_prompt": result.get("tokens_estimated"),
            "tokens_generated": result.get("tokens_generated"),
            "exec_tokens": result.get("exec_tokens"),
            "throughput_tokens_per_sec": metrics.get("throughput"),
            "latency_ms": metrics.get("latency_ms"),
            "p50_ms": metrics.get("p50_ms"),
            "p95_ms": metrics.get("p95_ms"),
            "measured_wall_ms": result.get("_measured_wall_ms"),
            "content_sha256": result.get("_content_sha256"),
            "content": result.get("_content", ""),
        }
        log(
            f"  run {i}/{runs}: tokens={run_record['tokens_generated']} "
            f"throughput={run_record['throughput_tokens_per_sec']} tok/s "
            f"latency={run_record['latency_ms']} ms real_inference={real_inference}"
        )
        if expect_distributed and not real_inference:
            raise SystemExit(f"FAIL: distributed phase run {i} did not report real_inference=true: {result}")

        out_file = output_dir / f"{label}-{i}.json"
        out_file.write_text(json.dumps(run_record, indent=2), encoding="utf-8")
        run_files.append(out_file)

    connections_after = count_rpc_log_lines(contributor_container, rpc_log_path)
    new_connections = connections_after - connections_before
    rpc_log_after = docker_exec(contributor_container, "cat", rpc_log_path)
    rpc_new = new_log_suffix(rpc_log_before, rpc_log_after)
    rpc_compute = parse_rpc_log_compute_evidence(rpc_new)
    log(
        f"contributor rpc log: {connections_before} -> {connections_after} accepted connections "
        f"(+{new_connections}); compute/transfer events this phase: {rpc_compute['compute_event_lines']}"
    )
    if expect_distributed and new_connections <= 0:
        raise SystemExit(
            "FAIL: distributed phase completed but the contributor's ggml-rpc-server log shows "
            "no new accepted connections — real_inference:true alone is not being trusted here."
        )

    # Fetch the live placement plan and the coordinator's own launch log for
    # compute-split evidence (only needed for the distributed phase, but the
    # topology is cheap and useful for the single-node baseline record too).
    topology_data = {}
    try:
        r = requests.get(f"{base}/api/cluster/topology", headers=headers, timeout=10, verify=False)
        if r.ok:
            topology_data = r.json()
    except requests.RequestException as err:
        log(f"warning: could not read /api/cluster/topology: {err}")
    logs_result = subprocess.run(
        ["docker", "logs", "--tail", "5000", coordinator_container],
        capture_output=True,
        text=True,
    )
    coordinator_logs = logs_result.stdout + logs_result.stderr

    compute_evidence = None
    if expect_distributed:
        if require_compute_split:
            preflight_compute_split(settings, topology_data, coordinator_logs, min_remote_share)
            memory_evidence = memory_split_evidence(reference_phase, {"post_load_memory_bytes": post_load_memory})
            compute_label, compute_evidence = check_compute_split_evidence(
                topology_data,
                settings,
                coordinator_logs,
                rpc_new,
                min_remote_share,
                require_rpc_log=require_rpc_log,
                memory_evidence=memory_evidence,
            )
            log(f"memory split evidence: {memory_evidence}")
            log(f"compute-split evidence: {compute_label}")
        else:
            log(
                "compute-split gate not requested; rpc compute/transfer events this phase: "
                f"{rpc_compute['compute_event_lines']} (marker counts: {rpc_compute['marker_counts']})"
            )

    values = [json.loads(f.read_text(encoding="utf-8")) for f in run_files]
    throughput = [v["throughput_tokens_per_sec"] for v in values if v["throughput_tokens_per_sec"] is not None]
    latency = [v["latency_ms"] for v in values if v["latency_ms"] is not None]
    wall = [v["measured_wall_ms"] for v in values if v["measured_wall_ms"] is not None]
    tokens_gen = [v["tokens_generated"] for v in values if v["tokens_generated"] is not None]

    summary = {
        "phase": label,
        "distributed_inference": expect_distributed,
        "runs": len(values),
        "new_rpc_connections_observed": new_connections,
        "rpc_compute_events_observed": rpc_compute["compute_event_lines"],
        "load_ms": load_ms,
        "post_load_memory_bytes": post_load_memory,
        "peak_memory_bytes_during_runs": peak_memory,
        "tokens_generated_avg": statistics.mean(tokens_gen) if tokens_gen else None,
        "run_records": [
            {
                "run": v["run"],
                "real_inference": v["real_inference"],
                "tokens_generated": v["tokens_generated"],
                "throughput_tokens_per_sec": v["throughput_tokens_per_sec"],
                "latency_ms": v["latency_ms"],
                "measured_wall_ms": v["measured_wall_ms"],
                "content_sha256": v["content_sha256"],
            }
            for v in values
        ],
    }
    if compute_evidence is not None:
        summary["compute_split"] = {"label": compute_label, "evidence": compute_evidence}
    if expect_distributed and reference_phase is not None:
        summary["memory_split_evidence"] = memory_split_evidence(reference_phase, summary)
    if throughput:
        summary["throughput_tok_s_avg"] = statistics.mean(throughput)
        summary["throughput_tok_s_min"] = min(throughput)
        summary["throughput_tok_s_max"] = max(throughput)
        summary["throughput_tok_s_stdev"] = statistics.pstdev(throughput) if len(throughput) > 1 else 0.0
    if latency:
        summary["latency_ms_avg"] = statistics.mean(latency)
        summary["latency_ms_min"] = min(latency)
        summary["latency_ms_max"] = max(latency)
    if wall:
        summary["measured_wall_ms_avg"] = statistics.mean(wall)

    return summary


def compare_parity(single_node: dict, distributed: dict) -> dict:
    """Compare per-run content between the single-node and distributed phases.

    Requires deterministic decoding (the harness patches the server default
    temperature to 0 for both phases; the server build ignores per-request
    temperature, so this is the only deterministic lever). Any per-run hash
    mismatch is reported and, when the caller asked for parity, treated as a
    failure by the caller.
    """
    single_runs = single_node.get("run_records", [])
    dist_runs = distributed.get("run_records", [])
    comparisons = []
    for idx in range(max(len(single_runs), len(dist_runs))):
        s = single_runs[idx] if idx < len(single_runs) else {}
        d = dist_runs[idx] if idx < len(dist_runs) else {}
        comparisons.append(
            {
                "run": idx + 1,
                "single_node_sha256": s.get("content_sha256"),
                "distributed_sha256": d.get("content_sha256"),
                "match": s.get("content_sha256") is not None
                and s.get("content_sha256") == d.get("content_sha256"),
            }
        )
    return {
        "runs_compared": len(comparisons),
        "all_match": all(c["match"] for c in comparisons) if comparisons else False,
        "comparisons": comparisons,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coordinator-url", default="https://127.0.0.1:8020")
    parser.add_argument("--api-key", default="ghostlink-rpc-fabric-bench-test-key-0123456789abcdef0123456789ab")
    parser.add_argument("--model", default="qwen2.5-1.5b-instruct-q4_k_m")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--max-tokens", type=int, default=128)
    parser.add_argument("--prompt", default=DEFAULT_PROMPT)
    parser.add_argument("--output-dir", default="tmp/rpc_fabric_benchmark")
    parser.add_argument("--coordinator-container", default="ghostlink-rpc-bench-coordinator")
    parser.add_argument("--contributor-container", default="ghostlink-rpc-bench-contributor")
    parser.add_argument("--rpc-log-path", default="/tmp/ggml-rpc-server.log")
    parser.add_argument(
        "--skip-single-node",
        action="store_true",
        help="Only run the distributed phase (e.g. for a quick real_inference smoke check).",
    )
    parser.add_argument(
        "--require-compute-split",
        action="store_true",
        help="Fail unless the distributed phase produced proof of real remote layer execution: "
        "non-zero effective -ngl + --rpc/-ts in the coordinator log, an active topology split "
        f"with remote share >= --min-remote-share, and COMPUTE/TRANSFER events in the contributor RPC log.",
    )
    parser.add_argument(
        "--ctx-size",
        type=int,
        default=0,
        help="Patch the coordinator ctx_size before each model load (e.g. 4096 for the tiny model and long prompts; 0 = leave server default)",
    )
    parser.add_argument(
        "--strict-rpc-log",
        action="store_true",
        help="With --require-compute-split, also require COMPUTE/TRANSFER events in the contributor RPC log "
             "(some llama.cpp builds do not log per-command events; default accepts memory/topology evidence)",
    )
    parser.add_argument(
        "--min-remote-share",
        type=float,
        default=0.01,
        help="Minimum remote tensor share (0-1) for --require-compute-split (default: 0.01)",
    )
    parser.add_argument(
        "--require-parity",
        action="store_true",
        help="Compare single-node and distributed content hashes per run and fail on any mismatch. "
        "Requires the single-node phase; the server default temperature is set to --parity-temperature "
        "(0 = greedy) for both phases because this server build ignores per-request temperature.",
    )
    parser.add_argument(
        "--parity-temperature",
        type=float,
        default=0.0,
        help="Server default temperature used for both parity phases (default: 0.0 greedy)",
    )
    args = parser.parse_args()

    if args.runs <= 0:
        parser.error("--runs must be greater than 0")

    base = args.coordinator_url.rstrip("/")
    headers = {"Authorization": f"Bearer {args.api_key}"}
    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    log("waiting for coordinator health")
    wait_http(f"{base}/health", "rpc-bench-coordinator API")
    contributor_health = docker_exec(args.contributor_container, "curl", "-fsSk", "https://localhost:8003/health")
    if not contributor_health.strip():
        raise SystemExit("FAIL: rpc-bench-contributor /health returned nothing")
    log(f"rpc-bench-contributor /health: {contributor_health.strip()}")

    log("confirming UDP discovery found the peer")
    discover_resp = None
    for attempt in range(1, 11):
        r = requests.get(f"{base}/api/workers/discover", headers=headers, timeout=10, verify=False)
        r.raise_for_status()
        discover_resp = r.json()
        if discover_resp.get("count", 0) >= 2:
            break
        time.sleep(3)
    else:
        raise SystemExit(f"FAIL: discovery never found the contributor peer. Last response: {discover_resp}")
    log(f"discovery OK: {discover_resp}")

    phases = {}
    if args.require_parity and args.skip_single_node:
        parser.error("--require-parity requires the single-node baseline (do not use --skip-single-node)")

    original_temperature = None
    if args.require_parity:
        current_settings = requests.get(
            f"{base}/api/settings", headers=headers, timeout=10, verify=False
        ).json()
        original_temperature = current_settings.get("temperature")
        log(
            f"parity: patching server default temperature {original_temperature} -> "
            f"{args.parity_temperature} for both phases (this build ignores per-request temperature)"
        )
        patch_setting(base, headers, {"temperature": args.parity_temperature})

    try:
        if not args.skip_single_node:
            phases["single-node"] = run_phase(
                "single-node",
                base,
                headers,
                args.model,
                args.prompt,
                args.max_tokens,
                args.runs,
                output_dir,
                args.coordinator_container,
                args.contributor_container,
                args.rpc_log_path,
                expect_distributed=False,
                ctx_size=args.ctx_size,
            )

        phases["distributed"] = run_phase(
            "distributed",
            base,
            headers,
            args.model,
            args.prompt,
            args.max_tokens,
            args.runs,
            output_dir,
            args.coordinator_container,
            args.contributor_container,
            args.rpc_log_path,
            expect_distributed=True,
            ctx_size=args.ctx_size,
            require_compute_split=args.require_compute_split,
            min_remote_share=args.min_remote_share,
            require_rpc_log=args.strict_rpc_log,
            reference_phase=phases.get("single-node"),
        )
    finally:
        if args.require_parity and original_temperature is not None:
            patch_setting(base, headers, {"temperature": original_temperature})
            log(f"restored server default temperature to {original_temperature}")

    parity = None
    if args.require_parity:
        parity = compare_parity(phases["single-node"], phases["distributed"])

    summary = {
        "model": args.model,
        "runs_per_phase": args.runs,
        "max_tokens": args.max_tokens,
        "prompt": args.prompt,
        "require_compute_split": args.require_compute_split,
        "min_remote_share": args.min_remote_share,
        "require_parity": args.require_parity,
        "parity_temperature": args.parity_temperature if args.require_parity else None,
        "phases": phases,
    }
    if parity is not None:
        summary["parity"] = parity

    print("\n=== SUMMARY ===")
    for name, phase in phases.items():
        print(
            f"{name}: throughput_avg={phase.get('throughput_tok_s_avg', float('nan')):.2f} tok/s "
            f"(min={phase.get('throughput_tok_s_min', float('nan')):.2f} "
            f"max={phase.get('throughput_tok_s_max', float('nan')):.2f}) "
            f"latency_avg={phase.get('latency_ms_avg', float('nan')):.1f} ms "
            f"coordinator_post_load_mem={phase['post_load_memory_bytes']['coordinator'].get('memory_current_bytes')} bytes "
            f"rpc_compute_events={phase.get('rpc_compute_events_observed')}"
        )
        if "compute_split" in phase:
            print(f"  compute-split: {phase['compute_split']['label']}")

    if parity is not None:
        print(
            f"\n=== PARITY === all_match={parity['all_match']} "
            f"runs_compared={parity['runs_compared']}"
        )
        for comparison in parity["comparisons"]:
            print(
                f"  run {comparison['run']}: match={comparison['match']} "
                f"single={comparison['single_node_sha256'][:16]}... "
                f"distributed={comparison['distributed_sha256'][:16]}..."
            )

    (output_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    log(f"wrote {output_dir / 'summary.json'}")

    if parity is not None and not parity["all_match"]:
        print("\nPARITY FAILED: single-node and distributed outputs differ for at least one run", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
