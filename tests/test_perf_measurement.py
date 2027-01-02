#!/usr/bin/env python3
"""Tests for W1 perf measurement work: matrix planning, concurrency aggregation,
drift gating (including simulated regressions), and the read-only API smoke.

Run with:  python3 -m unittest tests.test_perf_measurement -v
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]


def load_module(name: str, relative_path: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / relative_path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    # Dataclasses resolve string annotations via sys.modules; register while
    # executing, then drop the alias so we don't shadow real modules.
    sys.modules[name] = module
    try:
        spec.loader.exec_module(module)
    finally:
        sys.modules.pop(name, None)
    return module


flow = load_module("flow_perf_snapshot", "scripts/flow_perf_snapshot.py")
tune = load_module("tune_flow_profile", "scripts/tune_flow_profile.py")
inference = load_module("inference_bench", "scripts/inference_bench.py")


def payload(
    throughput: float,
    latencies: list[float],
    tokens: int = 100,
    bytes_per_token: int = 8192,
) -> dict:
    ordered = sorted(latencies)
    return {
        "transport_mode": "tcp",
        "token_count": tokens,
        "throughput_tokens_per_sec": throughput,
        "p95_token_latency_ms": flow.quantile_linear(ordered, 0.95),
        "p99_token_latency_ms": flow.quantile_linear(ordered, 0.99),
        "bytes_per_token": bytes_per_token,
        "simulated_hidden_dim": 4096,
        "simulated_dtype_bytes": 2,
        "bandwidth_gbps": 0.1,
        "total_time_ms": tokens / throughput * 1000.0,
        "token_latencies_ms": latencies,
    }


class QuantileTests(unittest.TestCase):
    def test_linear_interpolation(self):
        values = [1.0, 2.0, 3.0, 4.0]
        self.assertAlmostEqual(flow.quantile_linear(values, 0.50), 2.5)
        self.assertAlmostEqual(flow.percentile(values, 0.50), 2.5)
        self.assertEqual(flow.quantile_linear(values, 0.0), 1.0)
        self.assertEqual(flow.quantile_linear(values, 1.0), 4.0)

    def test_empty_raises(self):
        with self.assertRaises(ValueError):
            flow.quantile_linear([], 0.5)


class LegacySummaryTests(unittest.TestCase):
    def test_single_client_shape_is_unchanged(self):
        files: list[Path] = []
        with tempfile.TemporaryDirectory() as tmp:
            for index, throughput in enumerate((1000.0, 2000.0, 1500.0), start=1):
                path = Path(tmp) / f"tcp-{index}.json"
                path.write_text(
                    json.dumps(
                        payload(
                            throughput,
                            [10.0] * 50 + [100.0] * 50,
                        )
                    ),
                    encoding="utf-8",
                )
                files.append(path)
            summary, latencies = flow.summarize(files)

        expected_keys = {
            "runs",
            "throughput_avg",
            "throughput_min",
            "throughput_max",
            "throughput_p10",
            "throughput_p90",
            "p95_avg",
            "p95_min",
            "p95_max",
            "p99_avg",
            "p99_min",
            "p99_max",
            "bandwidth_gbps_avg",
            "bandwidth_gbps_min",
            "bandwidth_gbps_max",
            "wall_avg",
            "effective_transport_mode",
            "bytes_per_token",
            "simulated_hidden_dim",
            "simulated_dtype_bytes",
        }
        self.assertTrue(expected_keys.issubset(summary), expected_keys - set(summary))
        # Concurrency-only keys must not leak into single-client summaries.
        self.assertNotIn("clients", summary)
        self.assertNotIn("per_client", summary)
        self.assertNotIn("aggregate_goodput_tok_s", summary)
        self.assertAlmostEqual(summary["throughput_avg"], (1000 + 2000 + 1500) / 3)
        self.assertEqual(len(latencies), 300)


class ConcurrentSummaryTests(unittest.TestCase):
    def _records(self):
        records = []
        # client 0: latencies 10ms/100ms, client 1: 20ms; 2 rounds, 100 tokens each.
        for round_index in (1, 2):
            records.append(
                (
                    payload(1000.0 if round_index == 1 else 2000.0, [10.0] * 50 + [100.0] * 50),
                    0,
                    round_index,
                )
            )
            records.append(
                (
                    payload(1500.0, [20.0] * 100),
                    1,
                    round_index,
                )
            )
        return records

    def test_aggregate_goodput_and_per_client_p50_p95(self):
        # Round walls of 1.0s: 2 clients x 100 tokens = 200 tokens/round -> 200/s.
        summary, latencies = flow.summarize_concurrent(
            self._records(),
            round_walls_ms={1: 1000.0, 2: 1000.0},
            clients=2,
            expected_runs=4,
            error_count=0,
        )
        self.assertEqual(summary["clients"], 2)
        self.assertEqual(summary["runs"], 4)
        self.assertEqual(summary["rounds"], 2)
        self.assertAlmostEqual(summary["throughput_avg"], 200.0)
        self.assertAlmostEqual(summary["aggregate_goodput_tok_s"], 200.0)
        # Cross-check: sum of per-client throughputs is not the wall-clock goodput.
        self.assertAlmostEqual(summary["sum_client_throughput_tok_s"], 3000.0)
        self.assertAlmostEqual(summary["p95_avg"], 100.0)
        self.assertEqual(len(summary["per_client"]), 2)
        self.assertAlmostEqual(summary["per_client"][0]["p50_ms"], 55.0)
        self.assertAlmostEqual(summary["per_client"][0]["p95_ms"], 100.0)
        self.assertAlmostEqual(summary["per_client"][1]["p50_ms"], 20.0)
        self.assertAlmostEqual(summary["per_client"][1]["p95_ms"], 20.0)
        self.assertEqual(summary["per_client"][0]["tokens"], 200)
        self.assertEqual(summary["error_rate"], 0.0)
        self.assertEqual(len(latencies), 400)

    def test_error_rate_accounted(self):
        summary, _ = flow.summarize_concurrent(
            self._records()[:3],
            round_walls_ms={1: 1000.0, 2: 1000.0},
            clients=2,
            expected_runs=4,
            error_count=1,
        )
        self.assertEqual(summary["runs"], 3)
        self.assertAlmostEqual(summary["error_rate"], 0.25)
        self.assertEqual(summary["errors"], 1)


class DriftTests(unittest.TestCase):
    def run_drift(self, baseline: dict, current: dict, *extra: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as tmp:
            base_path = Path(tmp) / "baseline.json"
            curr_path = Path(tmp) / "current.json"
            base_path.write_text(json.dumps(baseline), encoding="utf-8")
            curr_path.write_text(json.dumps(current), encoding="utf-8")
            return subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "scripts/check_perf_drift.py"),
                    "--baseline",
                    str(base_path),
                    "--current",
                    str(curr_path),
                    *extra,
                ],
                capture_output=True,
                text=True,
            )

    def test_legacy_pass(self):
        baseline = {
            "drift_policy": {"max_throughput_drop_ratio": 0.30, "max_p95_rise_ratio": 0.60},
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            },
        }
        current = json.loads(json.dumps(baseline))
        current["modes"]["tcp"]["throughput_avg"] = 950.0  # 5% drop, allowed
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_mode_keyed_current_summary_passes(self):
        # flow_perf_snapshot.py writes summary.json mode-keyed at top level
        # ({"tcp": {...}, "inmem": {...}}), while baselines wrap in "modes".
        # Production Gate passes that summary.json as --current.
        baseline = {
            "drift_policy": {"max_throughput_drop_ratio": 0.30, "max_p95_rise_ratio": 0.60},
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            },
        }
        current = {
            "tcp": {"throughput_avg": 950.0, "p95_avg": 10.5, "micro_batch": 8},
            "inmem": {"throughput_avg": 4900.0, "p95_avg": 5.2, "micro_batch": 8},
        }
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_mode_keyed_current_regression_fails(self):
        baseline = {
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            }
        }
        current = {
            "tcp": {"throughput_avg": 500.0, "p95_avg": 10.0},
            "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
        }
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("throughput dropped", result.stdout)

    def test_mode_keyed_current_missing_mode_fails(self):
        baseline = {
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            }
        }
        current = {"tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0}}
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing baseline case", result.stdout)

    def test_legacy_throughput_regression_fails(self):
        baseline = {
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            }
        }
        current = json.loads(json.dumps(baseline))
        current["modes"]["tcp"]["throughput_avg"] = 500.0  # 50% drop
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("throughput dropped", result.stdout)

    def test_legacy_p95_rise_fails(self):
        baseline = {
            "modes": {
                "tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                "inmem": {"throughput_avg": 5000.0, "p95_avg": 5.0},
            }
        }
        current = json.loads(json.dumps(baseline))
        current["modes"]["tcp"]["p95_avg"] = 30.0  # +200% > 60% allowed
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("p95 rose", result.stdout)

    def test_report_only_does_not_gate(self):
        baseline = {
            "modes": {"tcp": {"throughput_avg": 1000.0, "p95_avg": 10.0}}
        }
        current = json.loads(json.dumps(baseline))
        current["modes"]["tcp"]["throughput_avg"] = 100.0
        result = self.run_drift(baseline, current, "--report-only")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("REPORT ONLY", result.stdout)

    def test_matrix_regression_in_one_cell_fails(self):
        baseline = {
            "config": {"hidden_dim": 4096, "dtype_bytes": 2},
            "cells": [
                {
                    "mode": "tcp",
                    "exec_tokens": 4096,
                    "micro_batch": 8,
                    "summary": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                },
                {
                    "mode": "tcp",
                    "exec_tokens": 4096,
                    "micro_batch": 16,
                    "summary": {"throughput_avg": 1200.0, "p95_avg": 12.0},
                },
            ],
        }
        current = json.loads(json.dumps(baseline))
        current["cells"][0]["summary"]["throughput_avg"] = 400.0  # only cell 0 regresses
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("exec4096/mb8", result.stdout)

    def test_matrix_missing_cell_fails(self):
        baseline = {
            "cells": [
                {
                    "mode": "tcp",
                    "exec_tokens": 4096,
                    "micro_batch": 8,
                    "summary": {"throughput_avg": 1000.0, "p95_avg": 10.0},
                }
            ]
        }
        current = {"cells": []}
        result = self.run_drift(baseline, current)
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing baseline case", result.stdout)

    def test_malformed_json_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            base_path = Path(tmp) / "baseline.json"
            curr_path = Path(tmp) / "current.json"
            base_path.write_text("{not json", encoding="utf-8")
            curr_path.write_text("{}", encoding="utf-8")
            result = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "scripts/check_perf_drift.py"),
                    "--baseline",
                    str(base_path),
                    "--current",
                    str(curr_path),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 1)
            self.assertIn("invalid baseline JSON", result.stdout)


class MatrixPlanningTests(unittest.TestCase):
    def test_full_grid(self):
        cells = flow.build_matrix_cells(
            exec_tokens=[4096, 8192],
            micro_batches=[8, 16, 32],
            modes=["tcp"],
            clients=1,
            runs=5,
            warmup_runs=1,
            release=True,
        )
        self.assertEqual(len(cells), 6)
        self.assertEqual({(c["exec_tokens"], c["micro_batch"]) for c in cells}, {
            (4096, 8),
            (4096, 16),
            (4096, 32),
            (8192, 8),
            (8192, 16),
            (8192, 32),
        })
        self.assertTrue(all(c["runs"] == 5 and c["warmup_runs"] == 1 for c in cells))
        self.assertTrue(all(c["release"] for c in cells))

    def test_smoke_preset(self):
        args = argparse.Namespace(
            matrix_exec_tokens="4096,8192",
            matrix_micro_batches="8,16,32",
            matrix_runs=5,
            matrix_warmup_runs=1,
            matrix_modes="tcp,inmem",
        )
        flow.apply_matrix_preset(args, "smoke")
        self.assertEqual(args.matrix_exec_tokens, "4096")
        self.assertEqual(args.matrix_micro_batches, "8,16")
        self.assertEqual(args.matrix_runs, 1)
        self.assertEqual(args.matrix_warmup_runs, 1)
        self.assertEqual(args.matrix_modes, "tcp")

    def test_markdown_reports_payload_and_spread(self):
        matrix = {
            "generated_at": "2027-01-01T00:00:00Z",
            "config": {
                "host": "test-host",
                "cpu_count": 4,
                "mem_total_gb": 14.0,
                "git_sha": "abc123",
                "hidden_dim": 4096,
                "dtype_bytes": 2,
                "modes": ["tcp"],
                "runs": 5,
                "warmup_runs": 1,
                "release": True,
                "clients": 1,
            },
            "cells": [
                {
                    "exec_tokens": 4096,
                    "micro_batch": 8,
                    "summary": {
                        "runs": 5,
                        "throughput_avg": 1000.0,
                        "throughput_min": 900.0,
                        "throughput_max": 1100.0,
                        "throughput_p10": 950.0,
                        "throughput_p90": 1050.0,
                        "p95_avg": 20.0,
                        "p99_avg": 25.0,
                        "bandwidth_gbps_avg": 0.5,
                        "bytes_per_token": 8192,
                        "wall_avg": 12.0,
                    },
                }
            ],
        }
        markdown = flow.render_matrix_markdown(matrix)
        self.assertIn("8192 bytes/token", markdown)
        self.assertIn("| 4096 | 8 | 5 |", markdown)
        self.assertIn("1.11x", markdown)  # 1050/950
        self.assertIn("not LLM token/s", markdown)


class TuneCommandTests(unittest.TestCase):
    def test_hidden_dim_and_dtype_are_passed(self):
        cmd = tune.build_snapshot_command(
            mode="tcp",
            output_dir=Path("tmp/x"),
            runs=3,
            warmup_runs=1,
            exec_tokens=4096,
            micro_batch=8,
            tcp_max_inflight=256,
            release=True,
            enable_rebalance_feedback=False,
            hidden_dim=4096,
            dtype_bytes=2,
            clients=3,
        )
        self.assertIn("--hidden-dim", cmd)
        self.assertIn("4096", cmd)
        self.assertIn("--dtype-bytes", cmd)
        self.assertIn("2", cmd)
        self.assertIn("--clients", cmd)
        self.assertIn("3", cmd)
        self.assertIn("--release", cmd)

    def test_legacy_command_has_no_payload_flags(self):
        cmd = tune.build_snapshot_command(
            mode="tcp",
            output_dir=Path("tmp/x"),
            runs=3,
            warmup_runs=1,
            exec_tokens=512,
            micro_batch=8,
            tcp_max_inflight=None,
            release=False,
            enable_rebalance_feedback=False,
        )
        self.assertNotIn("--hidden-dim", cmd)
        self.assertNotIn("--dtype-bytes", cmd)


class InferenceBenchAggregationTests(unittest.TestCase):
    def test_client_stats_quantiles_and_goodput(self):
        results = [
            inference.StreamResult(ttft_ms=5.0, total_ms=100.0, tokens=10, error=None),
            inference.StreamResult(ttft_ms=15.0, total_ms=300.0, tokens=30, error=None),
            inference.StreamResult(ttft_ms=None, total_ms=900.0, tokens=0, error="boom"),
        ]
        stats = inference.build_client_stats(0, results, client_wall_s=0.5)
        self.assertEqual(stats.runs, 3)
        self.assertEqual(stats.ok, 2)
        self.assertEqual(stats.errors, 1)
        self.assertAlmostEqual(stats.p50_ms, 200.0)  # median of 100/300
        self.assertAlmostEqual(stats.p95_ms, 290.0)
        self.assertAlmostEqual(stats.tokens, 40)
        self.assertAlmostEqual(stats.tok_s, 80.0)  # 40 tokens / 0.5s
        self.assertAlmostEqual(stats.ttft_p50_ms, 10.0)  # median of [5, 15]
        self.assertAlmostEqual(stats.ttft_p95_ms, 14.5)  # p95 of [5, 15]

        aggregate = inference.aggregate_concurrent([stats], wall_s=0.5)
        self.assertEqual(aggregate["ok"], 2)
        self.assertAlmostEqual(aggregate["aggregate_goodput_tok_s"], 80.0)
        self.assertAlmostEqual(aggregate["error_rate"], 1 / 3)
        self.assertAlmostEqual(aggregate["client_throughput_spread"], 1.0)  # single client

    def test_two_client_spread(self):
        fast = inference.ClientStats(0, 1, 1, 0, 100.0, 100.0, 100.0, 5.0, 5.0, 100, 100.0)
        slow = inference.ClientStats(1, 1, 1, 0, 200.0, 200.0, 200.0, 5.0, 5.0, 50, 50.0)
        aggregate = inference.aggregate_concurrent([fast, slow], wall_s=1.0)
        self.assertAlmostEqual(aggregate["aggregate_goodput_tok_s"], 150.0)
        self.assertAlmostEqual(aggregate["client_throughput_spread"], 2.0)


class ProfileFlowTests(unittest.TestCase):
    def test_no_profiler_exit_code(self):
        # Import by path (scripts/ is not a package on sys.path by default).
        spec = importlib.util.spec_from_file_location(
            "profile_flow_under_test", ROOT / "scripts/profile_flow.py"
        )
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)

        with mock.patch.object(module, "perf_available", return_value=(False, "no perf")), \
             mock.patch.object(module, "cargo_flamegraph_available", return_value=(False, "no fg")):
            with mock.patch.object(sys, "argv", ["profile_flow.py", "--tool", "auto"]), \
                 contextlib.redirect_stderr(io.StringIO()) as stderr:
                code = module.main()
        self.assertEqual(code, 3)
        self.assertIn("no usable profiler", stderr.getvalue())


class ApiBenchmarkShellTests(unittest.TestCase):
    SCRIPT = ROOT / "benchmarks/api-benchmark.sh"

    def test_default_is_read_only_and_uses_concurrency(self):
        fake_bin = Path(tempfile.mkdtemp()) / "bin"
        fake_bin.mkdir(parents=True, exist_ok=True)
        log = Path(tempfile.mkdtemp()) / "curl.log"
        curl = fake_bin / "curl"
        curl.write_text(
            """#!/usr/bin/env bash
echo "$*" >> "$CURL_LOG"
echo "START $(date +%s%N) $$" >> "$CURL_LOG"
args=("$@")
w=""
last=""
for ((i=0; i<${#args[@]}; i++)); do
  if [[ "${args[i]}" == "-w" ]]; then w="${args[i+1]}"; fi
  last="${args[i]}"
done
if [[ "$w" == "%{http_code}" ]]; then
  echo "200"
else
  echo "200 0.200000"
fi
sleep 0.2
echo "END $(date +%s%N) $$" >> "$CURL_LOG"
""",
            encoding="utf-8",
        )
        curl.chmod(0o755)

        out_json = Path(tempfile.mkdtemp()) / "api.json"
        out_md = Path(tempfile.mkdtemp()) / "api.md"
        env = os.environ.copy()
        env["PATH"] = f"{fake_bin}:{env['PATH']}"
        env["CURL_LOG"] = str(log)
        result = subprocess.run(
            [
                "bash",
                str(self.SCRIPT),
                "--base",
                "http://127.0.0.1:1",
                "--requests",
                "3",
                "--concurrency",
                "4",
                "--json-out",
                str(out_json),
                "--md-out",
                str(out_md),
            ],
            capture_output=True,
            text=True,
            env=env,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        logged = log.read_text(encoding="utf-8")
        for forbidden in ("/api/workers/add", "/api/security/pqc/enable", "/api/security/jwt/refresh"):
            self.assertNotIn(forbidden, logged)
        for required in ("/health", "/api/models", "/api/metrics"):
            self.assertIn(required, logged)

        data = json.loads(out_json.read_text(encoding="utf-8"))
        self.assertEqual(data["mode"], "read-only")
        self.assertEqual(data["concurrency"], 4)
        self.assertEqual(data["requests_per_endpoint"], 3)
        # 7 read-only endpoints x 3 requests
        self.assertEqual(data["totals"]["requests"], 21)
        self.assertEqual(data["totals"]["ok"], 21)
        self.assertEqual(data["totals"]["failed"], 0)

        # Verify real parallelism happened (4 workers, 200ms sleep each).
        intervals: dict[str, list[tuple[int, int]]] = {}
        for line in logged.splitlines():
            parts = line.split()
            if len(parts) == 3 and parts[0] in ("START", "END"):
                intervals.setdefault(parts[2], []).append((parts[0], int(parts[1])))
        events = []
        for pid, marks in intervals.items():
            start = next(t for kind, t in marks if kind == "START")
            end = next(t for kind, t in marks if kind == "END")
            events.append((start, end))
        max_overlap = 0
        for start, _ in events:
            overlap = sum(1 for s, e in events if s <= start < e)
            max_overlap = max(max_overlap, overlap)
        self.assertGreaterEqual(max_overlap, 2, f"expected concurrent requests, saw {max_overlap}")

    def test_mutating_is_opt_in(self):
        fake_bin = Path(tempfile.mkdtemp()) / "bin"
        fake_bin.mkdir(parents=True, exist_ok=True)
        log = Path(tempfile.mkdtemp()) / "curl.log"
        curl = fake_bin / "curl"
        curl.write_text(
            """#!/usr/bin/env bash
echo "$*" >> "$CURL_LOG"
args=("$@")
w=""
for ((i=0; i<${#args[@]}; i++)); do
  if [[ "${args[i]}" == "-w" ]]; then w="${args[i+1]}"; fi
done
if [[ "$w" == "%{http_code}" ]]; then
  echo "200"
else
  echo "200 0.010"
fi
""",
            encoding="utf-8",
        )
        curl.chmod(0o755)
        out_json = Path(tempfile.mkdtemp()) / "api.json"
        env = os.environ.copy()
        env["PATH"] = f"{fake_bin}:{env['PATH']}"
        env["CURL_LOG"] = str(log)
        result = subprocess.run(
            [
                "bash",
                str(self.SCRIPT),
                "--base",
                "http://127.0.0.1:1",
                "--requests",
                "1",
                "--concurrency",
                "1",
                "--mutating",
                "--json-out",
                str(out_json),
                "--md-out",
                str(Path(tempfile.mkdtemp()) / "api.md"),
            ],
            capture_output=True,
            text=True,
            env=env,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("/api/workers/add", log.read_text(encoding="utf-8"))
        self.assertEqual(json.loads(out_json.read_text(encoding="utf-8"))["mode"], "mutating")

    def test_make_bench_does_not_use_mutating_endpoints(self):
        result = subprocess.run(
            ["make", "-n", "bench"], cwd=ROOT, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("/api/workers/add", result.stdout)
        self.assertNotIn("/api/security/pqc/enable", result.stdout)
        self.assertIn("--matrix realistic", result.stdout)
        self.assertIn("BENCH_NO_INFERENCE", result.stdout)


if __name__ == "__main__":
    unittest.main()