#!/usr/bin/env python3
"""Deterministically tune flow profile knobs and emit a recommended artifact."""

from __future__ import annotations

import argparse
import json
import math
import os
import subprocess
from pathlib import Path


def build_snapshot_command(
    mode: str,
    output_dir: Path,
    runs: int,
    warmup_runs: int,
    exec_tokens: int,
    micro_batch: int,
    tcp_max_inflight: int | None,
    release: bool,
    enable_rebalance_feedback: bool,
    hidden_dim: int | None = None,
    dtype_bytes: int = 2,
    clients: int = 1,
) -> list[str]:
    cmd = [
        "python3",
        "scripts/flow_perf_snapshot.py",
        "--modes",
        mode,
        "--runs",
        str(runs),
        "--warmup-runs",
        str(warmup_runs),
        "--exec-tokens",
        str(exec_tokens),
        "--micro-batch",
        str(micro_batch),
        "--output-dir",
        str(output_dir),
        "--clients",
        str(clients),
    ]
    if hidden_dim is not None:
        cmd.extend(["--hidden-dim", str(hidden_dim), "--dtype-bytes", str(dtype_bytes)])
    if release:
        cmd.append("--release")
    return cmd


def run_snapshot(
    mode: str,
    output_dir: Path,
    runs: int,
    warmup_runs: int,
    exec_tokens: int,
    micro_batch: int,
    tcp_max_inflight: int | None,
    release: bool,
    enable_rebalance_feedback: bool,
    hidden_dim: int | None = None,
    dtype_bytes: int = 2,
    clients: int = 1,
) -> dict:
    env = os.environ.copy()
    env["GHOSTLINK_FLOW_ENABLE_REBALANCE"] = "1" if enable_rebalance_feedback else "0"
    if tcp_max_inflight is not None:
        env["GHOSTLINK_TCP_MAX_INFLIGHT"] = str(tcp_max_inflight)

    cmd = build_snapshot_command(
        mode=mode,
        output_dir=output_dir,
        runs=runs,
        warmup_runs=warmup_runs,
        exec_tokens=exec_tokens,
        micro_batch=micro_batch,
        tcp_max_inflight=tcp_max_inflight,
        release=release,
        enable_rebalance_feedback=enable_rebalance_feedback,
        hidden_dim=hidden_dim,
        dtype_bytes=dtype_bytes,
        clients=clients,
    )

    subprocess.run(cmd, check=True, env=env)
    summary = json.loads((output_dir / "summary.json").read_text(encoding="utf-8"))
    return summary[mode]


def throughput_spread(summary: dict) -> float:
    p10 = float(summary.get("throughput_p10", 0.0) or 0.0)
    p90 = float(summary.get("throughput_p90", 0.0) or 0.0)
    if p10 <= 0 or p90 <= 0:
        return 1.0
    return p90 / p10


def annotate_candidate(candidate: dict) -> dict:
    """Add run-to-run spread and a compact metrics block to a candidate."""
    annotated = dict(candidate)
    annotated["spread"] = round(throughput_spread(candidate["summary"]), 4)
    return annotated


def profile_metrics(candidate: dict) -> dict:
    summary = candidate["summary"]
    return {
        "throughput_avg_tok_s": round(float(summary["throughput_avg"]), 3),
        "p95_avg_ms": round(float(summary["p95_avg"]), 3),
        "p99_avg_ms": round(float(summary["p99_avg"]), 3),
        "spread": round(throughput_spread(summary), 4),
        "wall_avg_ms": round(float(summary["wall_avg"]), 3),
        "runs": int(summary.get("runs", 0)),
    }


def profile_entry(tcp_candidate: dict, inmem_candidate: dict) -> dict:
    return {
        "micro_batch": int(inmem_candidate["micro_batch"]),
        "tcp_max_inflight": int(tcp_candidate["tcp_max_inflight"]),
        "tcp": profile_metrics(tcp_candidate),
        "inmem": profile_metrics(inmem_candidate),
    }


def pick_best_tcp(candidates: list[dict], profile: str) -> dict:
    def spread(candidate: dict) -> float:
        s = candidate["summary"]
        p10 = float(s.get("throughput_p10", 0.0))
        p90 = float(s.get("throughput_p90", 0.0))
        if p10 <= 0.0:
            return float("inf")
        return p90 / p10

    if profile == "throughput":
        stable = [
            c
            for c in candidates
            if float(c["summary"]["p95_avg"]) <= 3.0 and spread(c) <= 1.8
        ]
        target = stable if stable else candidates
        return max(target, key=lambda c: c["summary"]["throughput_avg"])

    if profile == "latency":
        max_tp = max(float(c["summary"]["throughput_avg"]) for c in candidates)
        near_peak = [
            c
            for c in candidates
            if float(c["summary"]["throughput_avg"]) >= max_tp * 0.90
        ]
        target = near_peak if near_peak else candidates
        return min(target, key=lambda c: float(c["summary"]["p95_avg"]))

    # balanced
    def score(candidate: dict) -> float:
        s = candidate["summary"]
        tp = float(s["throughput_avg"])
        p95 = max(float(s["p95_avg"]), 1e-6)
        stability = max(spread(candidate), 1.0)
        return tp / (p95 * stability)

    return max(candidates, key=score)


def pick_best_inmem(candidates: list[dict], profile: str) -> dict:
    if profile == "throughput":
        # Highest observed throughput; do not hard-code a legacy batch size.
        return max(candidates, key=lambda c: c["summary"]["throughput_avg"])

    if profile == "latency":
        batch4 = [c for c in candidates if int(c["micro_batch"]) == 4]
        if batch4:
            return batch4[0]
        max_tp = max(float(c["summary"]["throughput_avg"]) for c in candidates)
        near_peak = [
            c
            for c in candidates
            if float(c["summary"]["throughput_avg"]) >= max_tp * 0.70
        ]
        target = near_peak if near_peak else candidates
        return min(target, key=lambda c: float(c["summary"]["p95_avg"]))

    # balanced
    def score(candidate: dict) -> float:
        s = candidate["summary"]
        tp = float(s["throughput_avg"])
        p95 = max(float(s["p95_avg"]), 1e-6)
        spread = max(throughput_spread(s), 1.0)
        return tp / (p95 * spread)

    return max(candidates, key=score)


def parse_int_list(raw: str) -> list[int]:
    out = []
    for part in raw.split(","):
        part = part.strip()
        if not part:
            continue
        out.append(int(part))
    if not out:
        raise ValueError("expected at least one integer")
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="Tune flow profile and emit recommendation")
    parser.add_argument("--output", default="docs/FLOW_PERF_TUNING.json")
    parser.add_argument("--workspace", default="tmp/perf_tune_auto")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--warmup-runs", type=int, default=1)
    parser.add_argument("--exec-tokens", type=int, default=512)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--enable-rebalance-feedback", action="store_true")
    parser.add_argument("--tcp-inflight", default="128,256,512,1024")
    parser.add_argument("--inmem-micro-batch", default="4,8,16")
    parser.add_argument(
        "--hidden-dim",
        type=int,
        default=None,
        help=(
            "Simulated per-token hidden width for the sweep (e.g. 4096 for an "
            "8 KB/token FP16 payload). Omit to keep flow's historical 64-byte "
            "payload; the artifact records what was actually measured."
        ),
    )
    parser.add_argument("--dtype-bytes", type=int, default=2)
    parser.add_argument(
        "--clients",
        type=int,
        default=1,
        help="Concurrent clients per snapshot (closed loop); default 1",
    )
    args = parser.parse_args()

    if args.clients < 1:
        parser.error("--clients must be greater than 0")
    if args.hidden_dim is not None and args.hidden_dim <= 0:
        parser.error("--hidden-dim must be greater than 0")
    if args.dtype_bytes <= 0:
        parser.error("--dtype-bytes must be greater than 0")

    tcp_inflight = parse_int_list(args.tcp_inflight)
    inmem_mbs = parse_int_list(args.inmem_micro_batch)

    workspace = Path(args.workspace)
    workspace.mkdir(parents=True, exist_ok=True)

    tcp_candidates = []
    for inflight in tcp_inflight:
        out_dir = workspace / f"tcp_inflight_{inflight}"
        summary = run_snapshot(
            mode="tcp",
            output_dir=out_dir,
            runs=args.runs,
            warmup_runs=args.warmup_runs,
            exec_tokens=args.exec_tokens,
            micro_batch=8,
            tcp_max_inflight=inflight,
            release=args.release,
            enable_rebalance_feedback=args.enable_rebalance_feedback,
            hidden_dim=args.hidden_dim,
            dtype_bytes=args.dtype_bytes,
            clients=args.clients,
        )
        tcp_candidates.append(annotate_candidate({"tcp_max_inflight": inflight, "summary": summary}))

    inmem_candidates = []
    for micro_batch in inmem_mbs:
        out_dir = workspace / f"inmem_mb_{micro_batch}"
        summary = run_snapshot(
            mode="inmem",
            output_dir=out_dir,
            runs=args.runs,
            warmup_runs=args.warmup_runs,
            exec_tokens=args.exec_tokens,
            micro_batch=micro_batch,
            tcp_max_inflight=None,
            release=args.release,
            enable_rebalance_feedback=args.enable_rebalance_feedback,
            hidden_dim=args.hidden_dim,
            dtype_bytes=args.dtype_bytes,
            clients=args.clients,
        )
        inmem_candidates.append(annotate_candidate({"micro_batch": micro_batch, "summary": summary}))

    throughput_tcp = pick_best_tcp(tcp_candidates, "throughput")
    latency_tcp = pick_best_tcp(tcp_candidates, "latency")
    balanced_tcp = pick_best_tcp(tcp_candidates, "balanced")

    throughput_inmem = pick_best_inmem(inmem_candidates, "throughput")
    latency_inmem = pick_best_inmem(inmem_candidates, "latency")
    balanced_inmem = pick_best_inmem(inmem_candidates, "balanced")

    payload = {
        "schema_version": 1,
        "description": "Auto-tuned flow profile recommendations",
        "exec_tokens": int(args.exec_tokens),
        "runs": int(args.runs),
        "warmup_runs": int(args.warmup_runs),
        "rebalance_feedback_enabled": bool(args.enable_rebalance_feedback),
        "hidden_dim": args.hidden_dim,
        "dtype_bytes": args.dtype_bytes,
        "bytes_per_token": (
            args.hidden_dim * args.dtype_bytes if args.hidden_dim is not None else 64
        ),
        "inmem_bytes_per_token": 64,
        "clients": args.clients,
        "payload_note": (
            "tcp carries hidden_dim*dtype_bytes bytes/token; inmem keeps flow's "
            "historical 64-byte/token payload because the in-memory path has no "
            "TcpTransportConfig."
            if args.hidden_dim is not None
            else "Historical 64-byte/token synthetic payload (hidden_dim unset)."
        ),
        "profiles": {
            "latency": profile_entry(latency_tcp, latency_inmem),
            "balanced": profile_entry(balanced_tcp, balanced_inmem),
            "throughput": profile_entry(throughput_tcp, throughput_inmem),
        },
        "candidates": {
            "tcp": tcp_candidates,
            "inmem": inmem_candidates,
        },
    }

    output_path = Path(args.output)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(payload, indent=2), encoding="utf-8")

    print(f"Wrote tuning artifact: {output_path}")
    print("Recommended profiles:")
    for name in ("latency", "balanced", "throughput"):
        profile = payload["profiles"][name]
        print(
            f"- {name}: micro_batch={profile['micro_batch']} "
            f"tcp_max_inflight={profile['tcp_max_inflight']} "
            f"tcp p95={profile['tcp']['p95_avg_ms']:.1f}ms "
            f"spread={profile['tcp']['spread']:.2f}x"
        )

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
