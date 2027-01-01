# Perf hardening: realistic 8 KB/token measurement, concurrency, profiling, non-stateful bench

Status: W1 on branch `perf/measurement` (base `4617d77`). No Rust files were changed.
All runs here are CPU/loopback on a shared 4-vCPU sandbox. No GPU, no real NIC,
no model inference. `flow` is a synthetic single-process pipeline; its numbers
are bytes/pipeline throughput, **not LLM token/s and not network throughput**.

## What changed (items 1, 5, 9)

- Realistic 8 KB/token CI matrix: `--matrix realistic|smoke` in
  `scripts/flow_perf_snapshot.py` (hidden_dim=4096, dtype_bytes=2, 8192 B/token,
  4096/8192 exec tokens x micro-batches 8/16/32, 5 runs/cell + 1 warmup,
  release, tcp only). JSON + Markdown with per-run percentiles, aggregate
  goodput, p10/p90/p95/p99, bandwidth, bytes/token and run-to-run spread.
- Closed-loop concurrency: `--clients N` for flow and `inference_bench.py`,
  with aggregate goodput, per-client p50/p95/p99, TTFT for streaming, error
  rate and spread; `--json-out` for both.
- Profiling harness: new `scripts/profile_flow.py` (external loop/profiler,
  no `main.rs` change) with hard failures instead of silent skips.
- Non-stateful `make bench` and read-only `benchmarks/api-benchmark.sh` by
  default; mutating mode is explicit and limited to `/api/workers/add`.
- Tuning: `tune_flow_profile.py` accepts `--hidden-dim/--dtype-bytes/--clients`
  and emits a separate realistic artifact with tcp/in-memory candidates,
  p95/p99/spread and per-profile metrics.
- Drift: `check_perf_drift.py` understands matrix baselines, fails on missing
  cells, and supports `--report-only` for baselines generated on a different
  host.

## Why the old 64 B/token gate hid regressions

`flow` historically uses a synthetic 16 x f32 payload = 64 B/token. A 7B-class
activation with hidden_dim 4096 and 2-byte dtype is 8192 B/token, 128x more
bytes per token. The existing production gate and the historical tuning
artifact are calibrated to 64 B/token; they are not representative of the
8 KB regime. `inmem` has no `TcpTransportConfig` and keeps 64 B/token, so it is
excluded from the realistic matrix and labeled as such in tuning output.

## Realistic matrix (item 1)

```bash
python3 scripts/flow_perf_snapshot.py \
  --matrix realistic --runs 5 --warmup-runs 1 --release \
  --output-dir tmp/perf-realistic-full
```

Grid: exec tokens 4096/8192 x micro-batches 8/16/32, tcp only, 5 runs/cell,
1 warmup, release, hidden_dim=4096, dtype_bytes=2 (8192 B/token). `smoke` is
the same payload at 4096 tokens x 8/16 with 1 run/cell.

Latest full run (5 runs/cell, later of two; host: Desk-Mini, 4 CPU Intel N97,
14.6 GB RAM, Linux, release):

| exec | mb | runs | throughput avg (tok/s) | min–max | p10–p90 | p95 avg (ms) | p99 avg (ms) | BW avg (GB/s) | B/token | spread | wall avg (ms) |
|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 4096 | 8 | 5 | 2,174.3 | 1,496.7–2,692.7 | 1,711.4–2,548.0 | 1796.66 | 1831.69 | 0.0178 | 8192 | 1.49x | 1959.4 |
| 4096 | 16 | 5 | 2,052.1 | 1,766.2–2,280.3 | 1,869.5–2,207.0 | 1812.92 | 1858.96 | 0.0168 | 8192 | 1.18x | 2009.9 |
| 4096 | 32 | 5 | 2,315.8 | 1,790.0–2,612.3 | 1,943.2–2,588.2 | 1681.18 | 1711.61 | 0.0190 | 8192 | 1.33x | 1803.4 |
| 8192 | 8 | 5 | 2,212.0 | 1,860.1–2,559.2 | 1,953.8–2,478.7 | 3374.79 | 3435.43 | 0.0181 | 8192 | 1.27x | 3746.9 |
| 8192 | 16 | 5 | 2,381.9 | 1,898.7–2,886.8 | 1,959.8–2,858.5 | 3241.54 | 3325.03 | 0.0195 | 8192 | 1.46x | 3537.0 |
| 8192 | 32 | 5 | 2,238.9 | 2,083.4–2,441.5 | 2,096.4–2,425.3 | 3300.44 | 3413.61 | 0.0183 | 8192 | 1.16x | 3675.2 |

An earlier full run on the same host (before the machine got noisier) measured
4,035.8 / 5,763.2 / 4,149.8 / 3,228.8 / 4,158.7 / 4,314.6 tok/s for the same
cells. The same cell (4096/8) moved from 4,035.8 to 2,174.3 tok/s between
sessions: this sandbox is shared and noisy, so the committed baseline is
report-only, not a blocking gate. `docs/PERF_BASELINE_REALISTIC.json` is the
later run (5 runs/cell) with `enforce_in_ci: false` and 30%/60% drift policy.

Caveats: (a) flow's `token_latencies_ms` series is batch-level and ramps in
this build, so p95 is the pipeline tail as emitted, not a per-token delta;
(b) with runs=1 the spread is 1.00 by construction, so smoke cells are smoke
signals; (c) `inmem` is not LLM-shaped and is not in this matrix.

## Concurrency and per-client tails (item 5)

Flow `--clients N` is closed-loop: each client issues requests back-to-back;
there is no open-loop arrival-rate claim. The summary reports aggregate goodput
(total tokens / makespan), the sum of per-client throughput as a cross-check,
per-client p50/p95/p99 from that client's own samples, per-round detail, error
rate and client spread.

Measured (4 clients, 3 rounds, 12 client-runs, 4096 tokens, micro-batch 8,
8192 B/token, tcp, release): aggregate goodput **4,270.71 tok/s**, sum of
per-client throughput 7,226.33 tok/s, per-client 1,656–1,961 tok/s, per-client
p95 2,144–2,442 ms, makespan 3.84 s, 0 errors. The aggregate-vs-sum gap is the
makespan tail/straggler, not a throughput claim.

`inference_bench.py --clients N` runs concurrent HTTP streaming requests and
reports per-client p50/p95/p99 plus TTFT, aggregate goodput, spread and error
rate, with `--json-out`. `--clients 1` keeps the legacy single-client output
shape. It exits 3 when there are zero successful requests (no model/server) so
a missing model is a failure, not a zero-throughput result. It is not
open-loop and is CPU-contended; no real model was available here.

## Profiling harness (item 5)

`scripts/profile_flow.py` builds once and loops N invocations under an external
profiler (`perf record -F --call-graph dwarf`, or `cargo-flamegraph` single
shot), writes `perf.data`, `profile.txt`, an optional flamegraph SVG and a
`profile_manifest.json` (`profiled`/`not_profiled`). It never edits `main.rs`
and does not claim server/network profiling. Missing/unusable tool = exit 3
with install instructions; a chosen tool that fails during recording = exit 4
with the tool's error.

Observed here: `perf` exists but `perf_event_paranoid` blocks hardware events,
so `--tool perf` exits 4 with the permission hint; `--tool auto` and
`--tool cargo-flamegraph` exit 3 (perf unusable, cargo-flamegraph not
installed). No profile was produced in this environment.

## `make bench` / `benchmarks/api-benchmark.sh` (item 9)

`make bench` runs the realistic flow matrix (`BENCH_FLOW_RUNS` per cell,
`BENCH_FLOW_MATRIX` defaults to `realistic`; `smoke` for a quick pass),
the read-only API smoke (`BENCH_REQUESTS`/`BENCH_CONCURRENCY`), and inference
(`BENCH_RUNS`, `BENCH_API_URL`, `BENCH_TOKEN_FILE` via
`GHOSTLINK_API_KEY_FILE`). `BENCH_NO_INFERENCE=1` runs flow+API only. It writes
`tmp/bench/{flow,api,inference}.log`, JSON/MD artifacts and `report.md`, and
exits non-zero if any stage fails. Default `BENCH_RUNS=3`,
`BENCH_FLOW_RUNS=1`, 20 API requests/endpoint at concurrency 4.

`benchmarks/api-benchmark.sh` defaults to seven read-only GETs
(`/health`, `/api/models`, `/api/metrics`, `/api/workers`, `/api/sessions`,
`/api/settings`, `/api/security/audit-log`), honors `--concurrency` (previously
ignored and sequential), supports `--json-out/--md-out`, and treats any failed
request as exit 1. `--mutating` opts in to exactly one endpoint,
`POST /api/workers/add`; it never benchmarks `/api/security/pqc/enable` or
`/api/security/jwt/refresh`, and tokens come only from `--token-file`. The old
script's 20 sequential requests, ignored concurrency, and POSTs to worker/security
endpoints are gone.

Non-stateful evidence (two full runs, mock API on 127.0.0.1:8003,
`BENCH_NO_INFERENCE=1 BENCH_FLOW_RUNS=1`): each run logged **142 GET / 0 POST**
(7 endpoints x 20 + 2 readiness), both exited 0, and top-level file hashes plus
`git status --porcelain` were identical before/after both runs
(`STATE_UNCHANGED_AFTER_1`, `STATE_UNCHANGED_AFTER_2`). With inference enabled
against a mock that returns 500 for `/api/inference/chat`, a smoke-matrix
`make bench` passes flow+API (140/140) and then exits 3 after writing
`report.md` with `no successful inference requests`; the direct
`inference_bench` failure path prints the same message and exits 3. Inference
is a workload and may append to the target server's session store;
`BENCH_NO_INFERENCE=1` is the strict flow+API-only mode.

## Tuning artifact (item 5)

`scripts/tune_flow_profile.py --hidden-dim 4096 --dtype-bytes 2 --exec-tokens
4096 --runs 3 --warmup-runs 1 --tcp-inflight 128,256,512,1024
--inmem-micro-batch 8,16,32` produced
`docs/FLOW_PERF_TUNING_REALISTIC.json` from a real run (4096 exec tokens,
8192 B/token on tcp, 64 B/token labeled for inmem). It contains four tcp
candidates (inflight 128/256/512/1024) and three inmem candidates (mb 8/16/32)
with throughput min/max/p10/p90, p95/p99 avg/min/max, wall avg and spread, plus
latency/balanced/throughput profiles with chosen micro-batch/inflight and both
transports' metrics. This run picked mb32/inflight1024 for all three profiles:
tcp 5,532.8 tok/s, p95 700.5 ms, spread 1.19x; inmem mb32 666,304.8 tok/s,
p95 5.9 ms. The picker no longer hard-codes mb8 for throughput/balanced, and
latency prefers mb4 when present (else min p95 among >=70% throughput). The
existing `docs/FLOW_PERF_TUNING.json` and the 64 B gate were not modified.

## Drift/gate and CI (items 1/5)

`check_perf_drift.py` matrix mode keys cells as `tcp/exec4096/mb8`, compares
throughput/p95 per cell, fails on missing cells or mixed legacy/matrix inputs,
and supports `--report-only` (never gates, exits 0 with valid inputs). Negative
matrix tests: 50% throughput drop -> exit 1; missing cell -> exit 1;
report-only on the regressed file -> exit 0; identical baseline/current -> exit 0.

New dedicated `.github/workflows/perf-realistic.yml` (separate from
`production-gate.yml`, whose 64 B gate is untouched): PR smoke (2 cells, 1 run,
warmup 1) + unit tests; full matrix on push/main/nightly/manual realistic
(5 runs/cell, drift report-only, artifacts); a manual `refresh` job writes a
candidate baseline and uploads it for review/commit; a manual `profile` job is
best-effort. The committed baseline is report-only because it came from a
shared 4-vCPU sandbox, not CI hardware; a blocking gate would be noise.
YAML validated with PyYAML `safe_load`; actionlint is not installed. CI was not
run locally.

## Verification and limits

- 23 unit tests pass (`python3 -m unittest tests.test_perf_measurement`):
  matrix planning/presets, markdown/percentiles, concurrency aggregation,
  per-client quantiles, error rates, legacy+matrix drift pass/fail/missing
  cell/`--report-only`, tuning command construction, inference concurrency,
  profile_flow no-tool exit 3, api-benchmark read-only/concurrency/`make bench`
  static checks.
- `python3 -m py_compile` on all changed Python, `bash -n` on the shell script,
  `cargo fmt --all --check` clean (no Rust edits), YAML parse OK.
- `make bench` twice non-stateful (above); `make bench` default exits non-zero
  when inference has zero successes.
- Not run: GPU, real NIC/multi-network, real model inference (no model), CI
  workflow execution, actionlint, cargo test/clippy (no Rust files changed;
  release build of `ghost-link` completed).

## Files changed/added

`scripts/flow_perf_snapshot.py`, `scripts/inference_bench.py`,
`scripts/tune_flow_profile.py`, `scripts/check_perf_drift.py`,
`scripts/profile_flow.py` (new), `benchmarks/api-benchmark.sh`,
`Makefile`, `.github/workflows/perf-realistic.yml` (new),
`tests/test_perf_measurement.py` (new), `docs/PERF_HARDENING.md` (new),
`docs/PERF_BASELINE_REALISTIC.json` (generated), `docs/FLOW_PERF_TUNING_REALISTIC.json`
(generated).