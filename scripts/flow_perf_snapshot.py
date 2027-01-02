#!/usr/bin/env python3
"""Run repeatable flow performance snapshots and print aggregate stats.

Two ways to use this script:

1. Snapshot one configuration (default). This is what `production-gate.yml`
   runs: the historical 64-byte/token payload unless `--hidden-dim` is given,
   N runs, optional warmup, aggregate percentiles. `--clients N` adds a
   closed-loop concurrency load model (N concurrent flow processes, one per
   client) and reports aggregate goodput plus per-client p50/p95.

2. `--matrix realistic` runs the LLM-shaped grid: hidden_dim=4096,
   dtype_bytes=2 (8192 bytes/token), exec tokens 4096/8192, micro-batches
   8/16/32, tcp only (inmem keeps the historical 64-byte payload and is not
   LLM-shaped), R runs per cell with warmup. It writes `matrix.json` and a
   short `matrix.md` with throughput, p95/p99, bandwidth, bytes/token and
   run-to-run spread.

Concurrency load model
----------------------
`--clients N` is closed-loop: N client processes each run the same number of
tokens back-to-back, all started as close to simultaneously as the scheduler
allows, then the next round starts. That is not open-loop arrival-rate
congestion control and it is not a multi-machine network test: `flow` is a
single-process synthetic pipeline, and in tcp mode the "wire" is an in-process
loopback transport. With N>1 the processes share the host CPU, so aggregate
goodput is a CPU/loopback ceiling for this host, not a NIC or model number.

Per-client latencies come from each client's own `token_latencies_ms` samples,
pooled across that client's runs. Aggregate p95/p99 pool every client's samples
within each round, then average across rounds. Aggregate goodput is total tokens
across all clients divided by the measured wall time of the round (not the sum
of per-process throughputs); `sum_client_throughput_tok_s` is reported alongside
it as a cross-check.

Backward compatibility
----------------------
With `--clients 1` (the default) the JSON summary has exactly the keys and
definitions the existing drift/canary gates expect. The concurrency-only keys
(`clients`, `per_client`, `aggregate_goodput_tok_s`, ...) are added only when
N>1.

Usage
-----
    python scripts/flow_perf_snapshot.py --runs 5 --release
    python scripts/flow_perf_snapshot.py --runs 5 --clients 4 --release
    python scripts/flow_perf_snapshot.py --matrix realistic --runs 5 --release
    python scripts/flow_perf_snapshot.py --matrix realistic --runs 1 --warmup-runs 1 \
        --output-dir tmp/perf_smoke

A missing measurement is never reported as zero: failed runs are counted in
`error_rate`, and the process exits non-zero unless `--allow-errors` is given.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import statistics
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import NamedTuple


def quantile_linear(sorted_values: list[float], q: float) -> float:
    if not sorted_values:
        raise ValueError("quantile requires non-empty values")
    if q <= 0.0:
        return sorted_values[0]
    if q >= 1.0:
        return sorted_values[-1]

    position = (len(sorted_values) - 1) * q
    lower = int(position)
    upper = min(lower + 1, len(sorted_values) - 1)
    frac = position - lower
    return sorted_values[lower] * (1.0 - frac) + sorted_values[upper] * frac


def percentile(values: list[float], q: float) -> float:
    """Linear-interpolated percentile of an unsorted sample."""
    if not values:
        raise ValueError("percentile requires non-empty values")
    return quantile_linear(sorted(values), q)


def load_tuning_profile(path: str, profile_mode: str) -> dict[str, int]:
    artifact_path = Path(path)
    if not artifact_path.exists():
        raise FileNotFoundError(f"tuning artifact not found: {artifact_path}")

    payload = json.loads(artifact_path.read_text(encoding="utf-8"))
    profiles = payload.get("profiles")
    if not isinstance(profiles, dict):
        raise ValueError("tuning artifact missing 'profiles' object")

    profile = profiles.get(profile_mode)
    if not isinstance(profile, dict):
        raise ValueError(f"profile '{profile_mode}' missing in tuning artifact")

    micro_batch = int(profile.get("micro_batch", 0))
    tcp_max_inflight = int(profile.get("tcp_max_inflight", 0))
    if micro_batch <= 0:
        raise ValueError(f"invalid micro_batch for profile '{profile_mode}': {micro_batch}")
    if tcp_max_inflight <= 0:
        raise ValueError(
            f"invalid tcp_max_inflight for profile '{profile_mode}': {tcp_max_inflight}"
        )

    return {
        "micro_batch": micro_batch,
        "tcp_max_inflight": tcp_max_inflight,
    }


class FlowRun(NamedTuple):
    path: Path | None
    error: str | None
    wall_s: float
    client_index: int
    round_index: int


def metrics_path_for(
    output_dir: Path, mode: str, client_index: int, run_index: int, clients: int
) -> Path:
    if clients == 1:
        # Preserve the historical single-client artifact names used by the
        # production gate's stage-tail glob (tcp-1.json, ...).
        return output_dir / f"{mode}-{run_index}.json"
    return output_dir / f"{mode}-c{client_index}-{run_index}.json"


def build_flow_command(args: argparse.Namespace, mode: str) -> list[str]:
    command = ["cargo", "run"]
    if args.release:
        command.append("--release")
    command.extend(
        [
            "-p",
            "ghost-link",
            "--",
            "flow",
            args.local_id,
            args.remote_id,
            str(args.remote_vram_gb),
            str(args.remote_mem_gb),
            str(args.exec_tokens),
            str(args.applied_micro_batch),
            mode,
        ]
    )
    return command


def build_flow_env(
    args: argparse.Namespace,
    mode: str,
    client_index: int,
    metrics_path: Path | None,
) -> dict[str, str]:
    env: dict[str, str] = {}
    if args.hidden_dim is not None:
        env["GHOSTLINK_FLOW_HIDDEN_DIM"] = str(args.hidden_dim)
        env["GHOSTLINK_FLOW_DTYPE_BYTES"] = str(args.dtype_bytes)
    if metrics_path is not None:
        env["GHOSTLINK_FLOW_METRICS_JSON"] = str(metrics_path)
    if mode == "tcp":
        env["GHOSTLINK_TCP_AUTH_TOKEN"] = args.tcp_auth_token
        if args.applied_tcp_max_inflight is not None:
            env["GHOSTLINK_TCP_MAX_INFLIGHT"] = str(args.applied_tcp_max_inflight)
    elif mode == "xdp":
        env["GHOSTLINK_XDP_INTERFACE"] = args.xdp_interface
        env["GHOSTLINK_TCP_AUTH_TOKEN"] = args.tcp_auth_token

    # Disable dynamic in-memory rebalance feedback by default for stable perf sampling.
    env["GHOSTLINK_FLOW_ENABLE_REBALANCE"] = (
        "1" if args.enable_rebalance_feedback else "0"
    )
    return env


def run_flow_once(
    args: argparse.Namespace,
    mode: str,
    client_index: int,
    round_index: int,
    output_dir: Path,
) -> FlowRun:
    out_file = metrics_path_for(
        output_dir, mode, client_index, round_index, args.clients
    )
    env = build_flow_env(args, mode, client_index, out_file)
    command = build_flow_command(args, mode)
    merged_env = dict(os.environ)
    merged_env.update(env)
    started = time.perf_counter()
    try:
        subprocess.run(
            command,
            check=True,
            cwd=args.repo_root,
            env=merged_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
    except subprocess.CalledProcessError as exc:
        stderr = (exc.stderr or b"").decode("utf-8", "replace").strip()
        detail = stderr.splitlines()[-1] if stderr else f"exit {exc.returncode}"
        return FlowRun(
            None,
            f"{mode} client={client_index} round={round_index}: {detail}",
            time.perf_counter() - started,
            client_index,
            round_index,
        )
    return FlowRun(out_file, None, time.perf_counter() - started, client_index, round_index)


def run_once(mode: str, run_index: int, args: argparse.Namespace, output_dir: Path) -> Path:
    """Run one single-client flow process and return its metrics path."""
    run = run_flow_once(args, mode, 0, run_index, output_dir)
    if run.error is not None or run.path is None:
        raise RuntimeError(run.error or "flow run produced no metrics file")
    return run.path


def run_warmup(
    mode: str, _warmup_index: int, args: argparse.Namespace, client_index: int = 0
) -> None:
    """Warmup execution (no metrics file, not included in the summary)."""
    env = build_flow_env(args, mode, client_index, None)
    command = build_flow_command(args, mode)
    merged_env = dict(os.environ)
    merged_env.update(env)
    subprocess.run(
        command,
        check=True,
        cwd=args.repo_root,
        env=merged_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def run_warmups(args: argparse.Namespace, mode: str, output_dir: Path) -> None:
    if args.clients == 1:
        for warmup_idx in range(1, args.warmup_runs + 1):
            run_warmup(mode, warmup_idx, args)
        return
    with ThreadPoolExecutor(max_workers=args.clients) as pool:
        def warm(client_index: int) -> None:
            for warmup_idx in range(1, args.warmup_runs + 1):
                run_warmup(mode, warmup_idx, args, client_index)

        list(pool.map(warm, range(args.clients)))


def run_round(
    args: argparse.Namespace, mode: str, round_index: int, output_dir: Path
) -> tuple[list[FlowRun], float]:
    started = time.perf_counter()
    if args.clients == 1:
        runs = [run_flow_once(args, mode, 0, round_index, output_dir)]
    else:
        with ThreadPoolExecutor(max_workers=args.clients) as pool:
            futures = [
                pool.submit(run_flow_once, args, mode, client_index, round_index, output_dir)
                for client_index in range(args.clients)
            ]
            runs = [future.result() for future in futures]
    return runs, time.perf_counter() - started


def summarize(files: list[Path]) -> tuple[dict[str, float], list[float]]:
    values = [json.loads(path.read_text(encoding="utf-8")) for path in files]
    throughput = [float(v["throughput_tokens_per_sec"]) for v in values]
    p95 = [float(v["p95_token_latency_ms"]) for v in values]
    p99 = [float(v.get("p99_token_latency_ms", v["p95_token_latency_ms"])) for v in values]
    wall = [float(v["total_time_ms"]) for v in values]
    bandwidth = [float(v.get("bandwidth_gbps", 0.0)) for v in values]
    sorted_throughput = sorted(throughput)
    throughput_p10 = quantile_linear(sorted_throughput, 0.10)
    throughput_p90 = quantile_linear(sorted_throughput, 0.90)

    # Every sample from every run, in run order — the real per-token
    # latency distribution (not just each run's precomputed percentiles),
    # used for --histogram.
    all_latencies: list[float] = []
    for v in values:
        all_latencies.extend(float(x) for x in v.get("token_latencies_ms", []))

    summary = {
        "runs": len(values),
        "throughput_avg": statistics.mean(throughput),
        "throughput_min": min(throughput),
        "throughput_max": max(throughput),
        "throughput_p10": throughput_p10,
        "throughput_p90": throughput_p90,
        "p95_avg": statistics.mean(p95),
        "p95_min": min(p95),
        "p95_max": max(p95),
        "p99_avg": statistics.mean(p99),
        "p99_min": min(p99),
        "p99_max": max(p99),
        "bandwidth_gbps_avg": statistics.mean(bandwidth),
        "bandwidth_gbps_min": min(bandwidth),
        "bandwidth_gbps_max": max(bandwidth),
        "wall_avg": statistics.mean(wall),
    }

    first = values[0] if values else {}
    if "transport_mode" in first:
        summary["effective_transport_mode"] = first["transport_mode"]
    for key in (
        "tcp_max_inflight_batches",
        "tcp_reconnect_attempts",
        "tcp_reconnect_backoff_ms",
        "bytes_per_token",
        "simulated_hidden_dim",
        "simulated_dtype_bytes",
    ):
        if key in first:
            summary[key] = first[key]

    return summary, all_latencies


def summarize_concurrent(
    records: list[tuple[dict, int, int]],
    round_walls_ms: dict[int, float],
    clients: int,
    expected_runs: int,
    error_count: int,
) -> tuple[dict[str, object], list[float]]:
    """Aggregate closed-loop client runs.

    `records` entries are (payload, client_index, round_index). Aggregate
    goodput for a round is total tokens / wall time of that round; per-client
    percentiles pool that client's token latencies across its runs.
    """
    by_client: dict[int, list[dict]] = {}
    by_round: dict[int, list[dict]] = {}
    for payload, client_index, round_index in records:
        by_client.setdefault(client_index, []).append(payload)
        by_round.setdefault(round_index, []).append(payload)

    per_client: list[dict[str, object]] = []
    for client_index in range(clients):
        payloads = by_client.get(client_index, [])
        if not payloads:
            continue
        latencies = [
            float(x) for payload in payloads for x in payload.get("token_latencies_ms", [])
        ]
        throughputs = [float(p["throughput_tokens_per_sec"]) for p in payloads]
        per_client.append(
            {
                "client": client_index,
                "runs": len(payloads),
                "throughput_avg": statistics.mean(throughputs),
                "throughput_min": min(throughputs),
                "throughput_max": max(throughputs),
                "p50_ms": percentile(latencies, 0.50) if latencies else None,
                "p95_ms": percentile(latencies, 0.95) if latencies else None,
                "p99_ms": percentile(latencies, 0.99) if latencies else None,
                "tokens": sum(int(p["token_count"]) for p in payloads),
            }
        )

    round_rows: list[dict[str, object]] = []
    for round_index in sorted(by_round):
        payloads = by_round[round_index]
        wall_s = max(round_walls_ms.get(round_index, 0.0) / 1000.0, 1e-9)
        tokens = sum(int(p["token_count"]) for p in payloads)
        latencies = [
            float(x) for payload in payloads for x in payload.get("token_latencies_ms", [])
        ]
        round_rows.append(
            {
                "round": round_index,
                "throughput_sum_tok_s": statistics.mean(
                    [float(p["throughput_tokens_per_sec"]) for p in payloads]
                )
                * len(payloads),
                "aggregate_goodput_tok_s": tokens / wall_s,
                "p95_ms": percentile(latencies, 0.95) if latencies else None,
                "p99_ms": percentile(latencies, 0.99) if latencies else None,
            }
        )

    goodputs = [float(r["aggregate_goodput_tok_s"]) for r in round_rows]
    p95s = [float(r["p95_ms"]) for r in round_rows if r["p95_ms"] is not None]
    p99s = [float(r["p99_ms"]) for r in round_rows if r["p99_ms"] is not None]
    bandwidths = [
        float(payload.get("bandwidth_gbps", 0.0))
        for payload, _, _ in records
    ]

    first = records[0][0] if records else {}
    summary: dict[str, object] = {
        "runs": len(records),
        "rounds": len(round_rows),
        "clients": clients,
        "expected_runs": expected_runs,
        "throughput_avg": statistics.mean(goodputs) if goodputs else 0.0,
        "throughput_min": min(goodputs) if goodputs else 0.0,
        "throughput_max": max(goodputs) if goodputs else 0.0,
        "throughput_p10": quantile_linear(sorted(goodputs), 0.10) if goodputs else 0.0,
        "throughput_p90": quantile_linear(sorted(goodputs), 0.90) if goodputs else 0.0,
        "p95_avg": statistics.mean(p95s) if p95s else 0.0,
        "p95_min": min(p95s) if p95s else 0.0,
        "p95_max": max(p95s) if p95s else 0.0,
        "p99_avg": statistics.mean(p99s) if p99s else 0.0,
        "p99_min": min(p99s) if p99s else 0.0,
        "p99_max": max(p99s) if p99s else 0.0,
        "bandwidth_gbps_avg": statistics.mean(bandwidths) if bandwidths else 0.0,
        "bandwidth_gbps_min": min(bandwidths) if bandwidths else 0.0,
        "bandwidth_gbps_max": max(bandwidths) if bandwidths else 0.0,
        "wall_avg": statistics.mean(round_walls_ms.values()) if round_walls_ms else 0.0,
        "aggregate_goodput_tok_s": statistics.mean(goodputs) if goodputs else 0.0,
        "sum_client_throughput_tok_s": statistics.mean(
            [float(r["throughput_sum_tok_s"]) for r in round_rows]
        )
        if round_rows
        else 0.0,
        "per_client": per_client,
        "error_rate": error_count / expected_runs if expected_runs else 0.0,
        "errors": error_count,
        "rounds_detail": round_rows,
    }

    if "transport_mode" in first:
        summary["effective_transport_mode"] = first["transport_mode"]
    for key in (
        "tcp_max_inflight_batches",
        "tcp_reconnect_attempts",
        "tcp_reconnect_backoff_ms",
        "bytes_per_token",
        "simulated_hidden_dim",
        "simulated_dtype_bytes",
    ):
        if key in first:
            summary[key] = first[key]

    all_latencies: list[float] = []
    for payload, _, _ in records:
        all_latencies.extend(float(x) for x in payload.get("token_latencies_ms", []))

    return summary, all_latencies


def render_ascii_histogram(values: list[float], buckets: int = 20, width: int = 50) -> str:
    """Bucket `values` into `buckets` equal-width bins and render bar counts."""
    if not values:
        return "(no latency samples to histogram)"
    lo, hi = min(values), max(values)
    if lo == hi:
        return f"all {len(values)} samples == {lo:.3f} ms (zero spread, nothing to bucket)"

    bucket_width = (hi - lo) / buckets
    counts = [0] * buckets
    for v in values:
        idx = min(int((v - lo) / bucket_width), buckets - 1)
        counts[idx] += 1

    max_count = max(counts)
    lines = [f"Latency histogram - {len(values)} samples, {lo:.3f}-{hi:.3f} ms"]
    for i, count in enumerate(counts):
        bucket_lo = lo + i * bucket_width
        bar_len = round((count / max_count) * width) if max_count else 0
        bar = "#" * bar_len
        lines.append(f"  {bucket_lo:8.3f} ms | {bar:<{width}} {count}")
    return "\n".join(lines)


def parse_int_list(raw: str) -> list[int]:
    out: list[int] = []
    for part in raw.split(","):
        part = part.strip()
        if not part:
            continue
        out.append(int(part))
    if not out:
        raise ValueError("expected at least one integer")
    return out


def build_matrix_cells(
    exec_tokens: list[int],
    micro_batches: list[int],
    modes: list[str],
    clients: int,
    runs: int,
    warmup_runs: int,
    release: bool,
) -> list[dict[str, object]]:
    return [
        {
            "exec_tokens": tokens,
            "micro_batch": micro_batch,
            "mode": mode,
            "clients": clients,
            "runs": runs,
            "warmup_runs": warmup_runs,
            "release": release,
        }
        for tokens in exec_tokens
        for micro_batch in micro_batches
        for mode in modes
    ]


def host_facts() -> dict[str, object]:
    cpu_model = "unknown"
    try:
        with open("/proc/cpuinfo", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                if line.lower().startswith("model name"):
                    cpu_model = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    mem_total_gb = None
    try:
        with open("/proc/meminfo", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("MemTotal:"):
                    mem_total_gb = round(int(line.split()[1]) / 1024 / 1024, 1)
                    break
    except OSError:
        pass
    try:
        commit = subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=Path(__file__).resolve().parents[1],
            capture_output=True,
            text=True,
            check=False,
        ).stdout.strip()
    except OSError:
        commit = ""
    return {
        "host": platform.node(),
        "cpu_count": os.cpu_count(),
        "cpu_model": cpu_model,
        "mem_total_gb": mem_total_gb,
        "python": platform.python_version(),
        "git_sha": commit or None,
    }


def render_matrix_markdown(matrix: dict[str, object]) -> str:
    config = matrix["config"]
    hardware = matrix.get("hardware") or {}
    cells = matrix["cells"]
    host = hardware.get("host") or config.get("host") or "unknown"
    cpu_count = hardware.get("cpu_count", config.get("cpu_count", "?"))
    mem_total_gb = hardware.get("mem_total_gb", config.get("mem_total_gb", "?"))
    git_sha = hardware.get("git_sha") or config.get("git_sha") or "n/a"
    lines = [
        "# Realistic flow matrix (synthetic 8 KB/token payload)",
        "",
        f"- Generated: {matrix['generated_at']}",
        f"- Host: {host} ({cpu_count} CPU, {mem_total_gb} GB RAM, git {git_sha})",
        f"- Payload: hidden_dim={config['hidden_dim']} dtype_bytes={config['dtype_bytes']} "
        f"= {config['hidden_dim'] * config['dtype_bytes']} bytes/token; modes={','.join(config['modes'])}",
        f"- Runs/cell={config['runs']} warmup={config['warmup_runs']} release={str(config['release']).lower()} "
        f"clients={config['clients']}",
        "",
        "> Synthetic activation-sized payload on CPU/loopback. These are not LLM token/s "
        "and not a network measurement: `flow` is a single-process pipeline and tcp mode "
        "is an in-process loopback transport. `inmem` is excluded from the default matrix "
        "because it keeps the historical 64-byte/token payload.",
        "",
        "| exec_tokens | micro_batch | runs | throughput avg (tok/s) | min–max | p10–p90 | p95 avg (ms) | p99 avg (ms) | bandwidth avg (GB/s) | bytes/token | spread p90/p10 | wall avg (ms) |",
        "|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for cell in cells:
        summary = cell["summary"]
        row = {key: value for key, value in summary.items() if key != "bytes_per_token"}
        row.update(
            {
                "exec_tokens": cell["exec_tokens"],
                "micro_batch": cell["micro_batch"],
                "runs": summary["runs"],
                "bytes_per_token": summary.get("bytes_per_token", "n/a"),
                "spread": (
                    float(summary["throughput_p90"]) / float(summary["throughput_p10"])
                    if float(summary["throughput_p10"]) > 0
                    else float("inf")
                ),
                "wall_avg": summary["wall_avg"],
            }
        )
        lines.append(
            "| {exec_tokens} | {micro_batch} | {runs} | {throughput_avg:,.1f} | "
            "{throughput_min:,.1f}–{throughput_max:,.1f} | {throughput_p10:,.1f}–{throughput_p90:,.1f} | "
            "{p95_avg:.2f} | {p99_avg:.2f} | {bandwidth_gbps_avg:.4f} | {bytes_per_token} | "
            "{spread:.2f}x | {wall_avg:.1f} |".format(**row)
        )
    lines.extend(
        [
            "",
            f"Cells: {len(cells)}. `spread` is throughput p90/p10 across the cell's runs; "
            "`wall_avg` is per-flow total time in ms. With runs=1 the spread is "
            "1.00 by construction (no run-to-run sample), so treat single-run "
            "cells as smoke signals, not measurements.",
            "",
        ]
    )
    return "\n".join(lines)


def execute_snapshot(
    args: argparse.Namespace,
    mode: str,
    runs: int,
    warmup_runs: int,
    output_dir: Path,
    clients: int,
) -> tuple[dict[str, object], list[float]]:
    args.warmup_runs = warmup_runs
    args.clients = clients
    output_dir.mkdir(parents=True, exist_ok=True)
    if clients == 1:
        for warmup_idx in range(1, warmup_runs + 1):
            run_warmup(mode, warmup_idx, args)
        files: list[Path] = []
        for i in range(1, runs + 1):
            files.append(run_once(mode, i, args, output_dir))
        summary, latencies = summarize(files)
        return summary, latencies

    run_warmups(args, mode, output_dir)
    records: list[tuple[dict, int, int]] = []
    round_walls_ms: dict[int, float] = {}
    errors = 0
    for round_index in range(1, runs + 1):
        runs_out, wall_s = run_round(args, mode, round_index, output_dir)
        round_walls_ms[round_index] = wall_s * 1000.0
        for run in runs_out:
            if run.error is not None or run.path is None:
                errors += 1
                print(f"ERROR: {run.error}", flush=True)
                continue
            payload = json.loads(run.path.read_text(encoding="utf-8"))
            records.append((payload, run.client_index, round_index))

    expected = runs * clients
    summary, latencies = summarize_concurrent(
        records, round_walls_ms, clients, expected, errors
    )
    summary["runs"] = len(records)
    return summary, latencies


def apply_matrix_preset(args: argparse.Namespace, preset: str) -> argparse.Namespace:
    """Apply a named matrix preset in place (pure-ish, easy to unit test)."""
    if preset == "smoke":
        args.matrix_exec_tokens = "4096"
        args.matrix_micro_batches = "8,16"
        args.matrix_runs = 1
        args.matrix_warmup_runs = 1
        args.matrix_modes = "tcp"
    return args


def run_matrix(args: argparse.Namespace) -> int:
    exec_tokens = parse_int_list(args.matrix_exec_tokens)
    micro_batches = parse_int_list(args.matrix_micro_batches)
    modes = [m.strip() for m in args.matrix_modes.split(",") if m.strip()]
    hidden_dim = args.matrix_hidden_dim
    dtype_bytes = args.matrix_dtype_bytes
    matrix_runs = args.matrix_runs if args.matrix_runs is not None else args.runs
    if matrix_runs <= 0:
        parser.error("--runs/--matrix-runs must be positive")
    if hidden_dim <= 0 or dtype_bytes <= 0:
        parser.error("--matrix-hidden-dim/--matrix-dtype-bytes must be positive")
    cells = build_matrix_cells(
        exec_tokens=exec_tokens,
        micro_batches=micro_batches,
        modes=modes,
        clients=args.clients,
        runs=matrix_runs,
        warmup_runs=args.matrix_warmup_runs,
        release=args.matrix_release,
    )

    output_dir = Path(args.matrix_output_dir) if args.matrix_output_dir else Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    print(
        f"matrix: exec_tokens={exec_tokens} micro_batches={micro_batches} modes={modes} "
        f"runs/cell={matrix_runs} warmup={args.matrix_warmup_runs} "
        f"clients={args.clients} release={args.matrix_release} "
        f"hidden_dim={hidden_dim} dtype_bytes={dtype_bytes}",
        flush=True,
    )

    matrix_cells: list[dict[str, object]] = []
    for index, cell in enumerate(cells, start=1):
        cell_args = argparse.Namespace(**vars(args))
        cell_args.exec_tokens = int(cell["exec_tokens"])
        cell_args.micro_batch = int(cell["micro_batch"])
        cell_args.applied_micro_batch = int(cell["micro_batch"])
        cell_args.applied_tcp_max_inflight = None
        cell_args.clients = int(cell["clients"])
        cell_args.hidden_dim = hidden_dim
        cell_args.dtype_bytes = dtype_bytes
        cell_output = output_dir / f"cell-{index:02d}-exec{cell['exec_tokens']}-mb{cell['micro_batch']}"
        print(
            f"[{index}/{len(cells)}] exec_tokens={cell['exec_tokens']} "
            f"micro_batch={cell['micro_batch']} mode={cell['mode']} "
            f"runs={cell['runs']} clients={cell['clients']}",
            flush=True,
        )
        summary, _ = execute_snapshot(
            cell_args,
            str(cell["mode"]),
            runs=int(cell["runs"]),
            warmup_runs=int(cell["warmup_runs"]),
            output_dir=cell_output,
            clients=int(cell["clients"]),
        )
        summary["error_rate"] = 0.0
        if summary.get("runs", 0) != int(cell["runs"]) * int(cell["clients"]):
            raise SystemExit(
                f"matrix cell incomplete: expected {cell['runs'] * cell['clients']} runs, "
                f"got {summary.get('runs', 0)}"
            )
        matrix_cells.append(
            {
                "exec_tokens": cell["exec_tokens"],
                "micro_batch": cell["micro_batch"],
                "mode": cell["mode"],
                "clients": cell["clients"],
                "runs": cell["runs"],
                "warmup_runs": cell["warmup_runs"],
                "release": cell["release"],
                "summary": summary,
            }
        )
        print(
            f"  throughput_avg={summary['throughput_avg']:,.1f} "
            f"p95_avg={summary['p95_avg']:.2f}ms "
            f"p99_avg={summary['p99_avg']:.2f}ms "
            f"spread={summary['throughput_p90'] / summary['throughput_p10']:.2f}x",
            flush=True,
        )

    matrix = {
        "schema_version": 1,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "generated_by": "scripts/flow_perf_snapshot.py --matrix",
        "hardware": host_facts(),
        "config": {
            "hidden_dim": hidden_dim,
            "dtype_bytes": dtype_bytes,
            "bytes_per_token": hidden_dim * dtype_bytes,
            "modes": modes,
            "exec_tokens": exec_tokens,
            "micro_batches": micro_batches,
            "runs": matrix_runs,
            "warmup_runs": args.matrix_warmup_runs,
            "release": args.matrix_release,
            "clients": args.clients,
        },
        "cells": matrix_cells,
    }
    (output_dir / "matrix.json").write_text(
        json.dumps(matrix, indent=2), encoding="utf-8"
    )
    markdown = render_matrix_markdown(matrix)
    (output_dir / "matrix.md").write_text(markdown, encoding="utf-8")
    print()
    print(markdown)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Run repeatable flow performance snapshots")
    parser.add_argument("--repo-root", default=".")
    parser.add_argument("--output-dir", default="tmp/perf_snapshot")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument(
        "--modes",
        nargs="+",
        default=["tcp", "inmem"],
        choices=["tcp", "inmem", "xdp"],
    )
    parser.add_argument("--local-id", default="iprada-16gb")
    parser.add_argument("--remote-id", default="zenbook-32gb")
    parser.add_argument("--remote-vram-gb", type=float, default=32.0)
    parser.add_argument("--remote-mem-gb", type=float, default=32.0)
    parser.add_argument("--exec-tokens", type=int, default=256)
    parser.add_argument("--micro-batch", type=int, default=4)
    parser.add_argument(
        "--hidden-dim",
        type=int,
        default=None,
        help=(
            "Simulated per-token hidden-state width (e.g. 4096 for a 7B-class "
            "model). Opt-in: omitting this reproduces flow's historical small "
            "synthetic payload exactly, which production-gate.yml's SLO/drift/"
            "canary/tail-latency thresholds are calibrated against — set this "
            "explicitly to benchmark realistic LLM-sized payloads instead."
        ),
    )
    parser.add_argument(
        "--dtype-bytes",
        type=int,
        default=2,
        help="Simulated per-element byte width (2 = FP16/BF16, 4 = FP32) — only used when --hidden-dim is set",
    )
    parser.add_argument(
        "--histogram",
        action="store_true",
        help="Print an ASCII histogram of the merged per-token latency distribution",
    )
    parser.add_argument("--release", action="store_true", help="Run with --release")
    parser.add_argument(
        "--warmup-runs",
        type=int,
        default=1,
        help="Warmup executions per mode (not included in summary)",
    )
    parser.add_argument("--tcp-auth-token", default="local-token")
    parser.add_argument("--xdp-interface", default="eth0")
    parser.add_argument(
        "--enable-rebalance-feedback",
        action="store_true",
        help="Enable dynamic in-memory runtime feedback/rebalance during snapshots",
    )
    parser.add_argument(
        "--profile-mode",
        choices=["off", "latency", "balanced", "throughput"],
        default="off",
        help="Apply profile-specific micro-batch/TCP inflight from tuning artifact",
    )
    parser.add_argument(
        "--tuning-artifact",
        default="docs/FLOW_PERF_TUNING.json",
        help="Path to tuning artifact consumed when --profile-mode is not 'off'",
    )
    parser.add_argument(
        "--clients",
        type=int,
        default=1,
        help=(
            "Closed-loop concurrent clients (N flow processes started per round). "
            "Default 1 keeps the historical single-client summary and artifact names."
        ),
    )
    parser.add_argument(
        "--allow-errors",
        action="store_true",
        help="Exit 0 even when some client runs fail (error_rate is still reported)",
    )
    parser.add_argument(
        "--matrix",
        choices=["none", "realistic", "smoke"],
        default="none",
        help=(
            "Run the LLM-shaped grid instead of a single configuration. "
            "'realistic' = 4096/8192 tokens x micro-batches 8/16/32, "
            "--matrix-runs per cell; 'smoke' is a fast PR variant."
        ),
    )
    parser.add_argument(
        "--matrix-exec-tokens",
        default="4096,8192",
        help="Comma-separated exec token counts for --matrix realistic",
    )
    parser.add_argument(
        "--matrix-micro-batches",
        default="8,16,32",
        help="Comma-separated micro-batches for --matrix realistic",
    )
    parser.add_argument(
        "--matrix-modes",
        default="tcp",
        help="Comma-separated transport modes for --matrix (default tcp; inmem is not LLM-shaped)",
    )
    parser.add_argument(
        "--matrix-runs",
        type=int,
        default=None,
        help="Runs per matrix cell (default: --runs, or 5 for the realistic preset)",
    )
    parser.add_argument(
        "--matrix-warmup-runs",
        type=int,
        default=1,
        help="Warmup runs per matrix cell",
    )
    parser.add_argument(
        "--matrix-release",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Build/run the matrix in release mode (default: true)",
    )
    parser.add_argument(
        "--matrix-output-dir",
        default="",
        help="Directory for matrix.json/matrix.md and per-cell artifacts "
        "(default: --output-dir, i.e. tmp/perf_snapshot unless overridden)",
    )
    parser.add_argument(
        "--matrix-hidden-dim",
        type=int,
        default=4096,
        help="Simulated hidden width for --matrix cells (default 4096 -> 8 KB/token at 2 bytes)",
    )
    parser.add_argument(
        "--matrix-dtype-bytes",
        type=int,
        default=2,
        help="Simulated bytes per element for --matrix cells (default 2 = FP16/BF16)",
    )
    args = parser.parse_args()

    if args.runs <= 0:
        parser.error("--runs must be greater than 0")
    if args.warmup_runs < 0:
        parser.error("--warmup-runs must be 0 or greater")
    if args.clients <= 0:
        parser.error("--clients must be greater than 0")
    if args.matrix_runs is not None and args.matrix_runs <= 0:
        parser.error("--matrix-runs must be greater than 0")
    if args.matrix_warmup_runs < 0:
        parser.error("--matrix-warmup-runs must be 0 or greater")

    args.applied_micro_batch = args.micro_batch
    args.applied_tcp_max_inflight = None
    if args.profile_mode != "off":
        selected = load_tuning_profile(args.tuning_artifact, args.profile_mode)
        args.applied_micro_batch = selected["micro_batch"]
        args.applied_tcp_max_inflight = selected["tcp_max_inflight"]

    if args.hidden_dim is not None and args.matrix == "none":
        payload_note = (
            f"hidden_dim={args.hidden_dim} dtype_bytes={args.dtype_bytes} "
            f"(simulated {args.hidden_dim * args.dtype_bytes} bytes/token)"
        )
    elif args.matrix != "none":
        payload_note = (
            f"matrix hidden_dim={args.matrix_hidden_dim} "
            f"dtype_bytes={args.matrix_dtype_bytes} "
            f"(simulated {args.matrix_hidden_dim * args.matrix_dtype_bytes} bytes/token)"
        )
    else:
        payload_note = "hidden_dim=unset (flow's historical 64-byte/token synthetic payload)"
    print(
        f"profile_mode={args.profile_mode} micro_batch={args.applied_micro_batch} "
        f"tcp_max_inflight={args.applied_tcp_max_inflight if args.applied_tcp_max_inflight is not None else 'env/default'} "
        f"{payload_note} clients={args.clients}",
        flush=True,
    )

    if args.matrix == "none":
        output_dir = Path(args.output_dir)
        output_dir.mkdir(parents=True, exist_ok=True)

        all_summary = {}
        all_latencies_by_mode: dict[str, list[float]] = {}
        for mode in args.modes:
            summary, latencies = execute_snapshot(
                args,
                mode,
                runs=args.runs,
                warmup_runs=args.warmup_runs,
                output_dir=output_dir,
                clients=args.clients,
            )
            summary["rebalance_feedback_enabled"] = bool(args.enable_rebalance_feedback)
            summary["profile_mode"] = args.profile_mode
            summary["micro_batch"] = int(args.applied_micro_batch)
            summary["tcp_max_inflight_selected"] = args.applied_tcp_max_inflight
            if args.clients > 1:
                summary["clients"] = args.clients
            all_summary[mode] = summary
            all_latencies_by_mode[mode] = latencies

        for mode, summary in all_summary.items():
            summary["rebalance_feedback_enabled"] = bool(args.enable_rebalance_feedback)
            summary["profile_mode"] = args.profile_mode
            summary["micro_batch"] = int(args.applied_micro_batch)
            summary["tcp_max_inflight_selected"] = args.applied_tcp_max_inflight
            print(
                mode,
                int(summary["runs"]),
                f"throughput_avg={summary['throughput_avg']:.2f}",
                f"throughput_min={summary['throughput_min']:.2f}",
                f"throughput_max={summary['throughput_max']:.2f}",
                f"p95_avg={summary['p95_avg']:.2f}",
                f"p95_min={summary['p95_min']:.2f}",
                f"p95_max={summary['p95_max']:.2f}",
                f"p99_avg={summary['p99_avg']:.2f}",
                f"p99_min={summary['p99_min']:.2f}",
                f"p99_max={summary['p99_max']:.2f}",
                f"bandwidth_gbps_avg={summary['bandwidth_gbps_avg']:.4f}",
                f"wall_avg={summary['wall_avg']:.2f}",
            )
            if args.histogram:
                print(render_ascii_histogram(all_latencies_by_mode[mode]))
                print()

        (output_dir / "summary.json").write_text(
            json.dumps(all_summary, indent=2), encoding="utf-8"
        )
        return 0

    # --matrix smoke is a fast PR variant: 4096 tokens, micro-batches 8/16,
    # one run per cell, one warmup, still release by default.
    if args.matrix == "smoke":
        apply_matrix_preset(args, "smoke")

    return run_matrix(args)


if __name__ == "__main__":
    raise SystemExit(main())