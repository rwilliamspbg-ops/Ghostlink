#!/usr/bin/env python3
"""Compare flow perf snapshots (or a realistic matrix) against a committed baseline.

Accepted inputs
---------------
Legacy single-configuration summary (committed baselines)::

    {"modes": {"tcp": {"throughput_avg": ..., "p95_avg": ...}, ...},
     "drift_policy": {...}}

Mode-keyed summary (what `flow_perf_snapshot.py` writes to summary.json and
production-gate.yml passes as --current)::

    {"tcp": {"throughput_avg": ..., "p95_avg": ...},
     "inmem": {"throughput_avg": ..., "p95_avg": ...}}

Realistic matrix output from `flow_perf_snapshot.py --matrix`::

    {"config": {...},
     "cells": [{"exec_tokens": 4096, "micro_batch": 8, "mode": "tcp",
               "summary": {"throughput_avg": ..., "p95_avg": ...}}, ...]}

Matrix baselines are compared per cell (same exec_tokens/micro_batch/mode key),
so a 8 KB/token regression in one cell is caught without averaging it away
against another cell. A cell missing from either side is a failure, not an
average-away.

Exit codes
----------
0  pass (or --report-only with valid inputs)
1  drift, malformed input, or key-set mismatch
2  usage error
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Iterator

# Allow a small comparison margin for noisy CI measurements at threshold boundaries.
RATIO_COMPARISON_EPSILON = 0.01


def fail(msg: str) -> int:
    print(f"Perf drift check failed: {msg}")
    return 1


def resolve_threshold(
    cli_value: float | None,
    mode_policy: dict,
    global_policy: dict,
    key: str,
    fallback: float,
) -> float:
    """Resolve threshold with precedence: CLI override > mode policy > global policy > fallback."""
    if cli_value is not None:
        return float(cli_value)
    if key in mode_policy:
        return float(mode_policy[key])
    if key in global_policy:
        return float(global_policy[key])
    return fallback


def extract_metric(payload: dict, key: str, label: str) -> float:
    if key not in payload:
        raise KeyError(f"{label} missing {key}")
    return float(payload[key])


def is_matrix(payload: dict) -> bool:
    return isinstance(payload.get("cells"), list)


def cases_from(payload: dict, label: str) -> dict[str, dict]:
    """Normalize a summary or matrix into {case_name: {base, policy, meta}}."""
    if is_matrix(payload):
        cases: dict[str, dict] = {}
        for cell in payload["cells"]:
            summary = cell.get("summary")
            if not isinstance(summary, dict):
                raise ValueError(f"{label} cell missing summary object: {cell!r}")
            key = f"{cell.get('mode')}/exec{cell.get('exec_tokens')}/mb{cell.get('micro_batch')}"
            if key in cases:
                raise ValueError(f"{label} duplicate cell key: {key}")
            cases[key] = {
                "base": summary,
                "policy": cell.get("drift_policy") or {},
                "meta": {
                    "mode": cell.get("mode"),
                    "exec_tokens": cell.get("exec_tokens"),
                    "micro_batch": cell.get("micro_batch"),
                },
            }
        return cases

    modes = payload.get("modes")
    if not isinstance(modes, dict):
        # Mode-keyed summary: flow_perf_snapshot.py writes summary.json as
        # {"tcp": {...metrics...}, "inmem": {...metrics...}} with no "modes"
        # wrapper (other consumers read summary[mode] directly). Accept any
        # top-level entry whose value carries the drift metrics.
        modes = {
            name: summary
            for name, summary in payload.items()
            if isinstance(summary, dict)
            and ("throughput_avg" in summary or "p95_avg" in summary)
        }
        if not modes:
            # Backwards-compatible single-summary input (legacy flat payload).
            if "throughput_avg" in payload or "p95_avg" in payload:
                modes = {"tcp": payload}
            else:
                raise ValueError(
                    "payload has no 'modes' object, no mode-keyed summaries, "
                    "and no cell list"
                )
    return {
        name: {"base": summary, "policy": summary.get("drift_policy") or {}, "meta": {"mode": name}}
        for name, summary in modes.items()
        if isinstance(summary, dict)
    }


def compare_case(
    name: str,
    base: dict,
    curr: dict,
    base_policy: dict,
    global_policy: dict,
    max_throughput_drop_ratio: float | None,
    max_p95_rise_ratio: float | None,
) -> tuple[bool, str]:
    max_drop = resolve_threshold(
        max_throughput_drop_ratio,
        base_policy,
        global_policy,
        "max_throughput_drop_ratio",
        0.30,
    )
    max_rise = resolve_threshold(
        max_p95_rise_ratio,
        base_policy,
        global_policy,
        "max_p95_rise_ratio",
        0.60,
    )
    if max_drop < 0:
        return False, f"invalid throughput drop ratio for {name}: {max_drop}"
    if max_rise < 0:
        return False, f"invalid p95 rise ratio for {name}: {max_rise}"

    try:
        base_throughput = extract_metric(base, "throughput_avg", "baseline")
        curr_throughput = extract_metric(curr, "throughput_avg", "current")
        base_p95 = extract_metric(base, "p95_avg", "baseline")
        curr_p95 = extract_metric(curr, "p95_avg", "current")
    except (KeyError, TypeError, ValueError) as err:
        return False, str(err)

    if base_throughput <= 0:
        return False, f"invalid baseline throughput for {name}: {base_throughput}"

    throughput_drop = (base_throughput - curr_throughput) / base_throughput
    p95_rise = (curr_p95 - base_p95) / base_p95 if base_p95 > 0 else 0.0

    if throughput_drop > (max_drop + RATIO_COMPARISON_EPSILON):
        return False, (
            f"{name} throughput dropped {throughput_drop:.2%} "
            f"(baseline={base_throughput:.2f}, current={curr_throughput:.2f}, "
            f"allowed={max_drop:.2%})"
        )
    if p95_rise > (max_rise + RATIO_COMPARISON_EPSILON):
        return False, (
            f"{name} p95 rose {p95_rise:.2%} "
            f"(baseline={base_p95:.2f}, current={curr_p95:.2f}, allowed={max_rise:.2%})"
        )
    return True, (
        f"Drift check passed for {name}: throughput {curr_throughput:.2f} vs baseline "
        f"{base_throughput:.2f}, p95 {curr_p95:.2f} vs baseline {base_p95:.2f}, "
        f"thresholds(drop={max_drop:.2%}, rise={max_rise:.2%})"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Check perf drift against baseline")
    parser.add_argument("--baseline", required=True)
    parser.add_argument("--current", required=True)
    parser.add_argument(
        "--max-throughput-drop-ratio",
        type=float,
        default=None,
        help="Allowed relative throughput drop ratio (0.30 = 30%%)",
    )
    parser.add_argument(
        "--max-p95-rise-ratio",
        type=float,
        default=None,
        help="Allowed relative p95 rise ratio (0.60 = 60%%)",
    )
    parser.add_argument(
        "--report-only",
        action="store_true",
        help="Report regressions but exit 0 (for report-only gates / initial baselines)",
    )
    args = parser.parse_args()

    baseline_path = Path(args.baseline)
    current_path = Path(args.current)

    if not baseline_path.exists():
        return fail(f"baseline file missing: {baseline_path}")
    if not current_path.exists():
        return fail(f"current summary file missing: {current_path}")

    try:
        baseline_payload = json.loads(baseline_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        return fail(f"invalid baseline JSON ({err})")
    try:
        current_payload = json.loads(current_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        return fail(f"invalid current JSON ({err})")

    if not isinstance(baseline_payload, dict) or not isinstance(current_payload, dict):
        return fail("baseline and current JSON roots must be objects")

    baseline_matrix = is_matrix(baseline_payload)
    current_matrix = is_matrix(current_payload)
    if baseline_matrix != current_matrix:
        return fail(
            "baseline and current must both be legacy summaries or both be matrices "
            f"(baseline matrix={baseline_matrix}, current matrix={current_matrix})"
        )

    global_policy = baseline_payload.get("drift_policy", {})
    if not isinstance(global_policy, dict):
        return fail("baseline drift_policy must be an object")

    try:
        base_cases = cases_from(baseline_payload, "baseline")
        curr_cases = cases_from(current_payload, "current")
    except ValueError as err:
        return fail(str(err))

    missing = sorted(set(base_cases) - set(curr_cases))
    extra = sorted(set(curr_cases) - set(base_cases))
    if missing:
        return fail(f"current is missing baseline case(s): {', '.join(missing)}")
    if extra:
        return fail(f"current has case(s) absent from baseline: {', '.join(extra)}")

    failures: list[str] = []
    for name in sorted(base_cases):
        base_case = base_cases[name]
        curr_case = curr_cases[name]
        ok, message = compare_case(
            name,
            base_case["base"],
            curr_case["base"],
            base_case["policy"],
            global_policy,
            args.max_throughput_drop_ratio,
            args.max_p95_rise_ratio,
        )
        print(message)
        if not ok:
            failures.append(message)

    if failures:
        if args.report_only:
            print(
                f"\nREPORT ONLY: {len(failures)} regression(s) would fail this gate, "
                "but --report-only exited 0."
            )
            return 0
        for message in failures:
            print(f"  -> {message}", file=sys.stderr)
        return 1

    if args.report_only:
        print("\nReport-only mode: all cases within thresholds.")
    return 0


if __name__ == "__main__":
    sys.exit(main())