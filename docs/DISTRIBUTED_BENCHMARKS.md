# Distributed Benchmarks: Compute-Split Proof, Parity, and Two-Node LAN

Status: implemented on `perf/distributed-proof` (base `4617d772`). This document
separates **measured** results from **blocked/manual** paths. No GPU results are
claimed. Loopback results are labeled loopback; they are not LAN/WAN results.

## What is implemented

1. `--require-compute-split` in `scripts/rpc_fabric_benchmark.py` and
   `scripts/rpc_fabric_assert.py` fails closed unless the split is proven by more
   than connection counts:
   - coordinator launch evidence: effective `-ngl` != 0 and a real `--rpc` /
     tensor-split construction;
   - `/api/cluster/topology`: `distributed_active=true` with remote share
     >= `--min-remote-share` (default 0.01, matching
     `MIN_REMOTE_SHARE_THRESHOLD` in `crates/ghost-link/src/rpc_cluster.rs`);
   - contributor-side evidence: `COMPUTE`/`TRANSFER` events in the ggml-rpc log
     when the build emits them, or plausible worker-memory buffer receipt, or
     (default) topology+launch. `--strict-rpc-log` makes COMPUTE/TRANSFER
     events mandatory. Connection-only logs never satisfy strict mode.
2. Parity: `--require-parity` compares per-run SHA-256 of the response content
   between the single-node and distributed phases, with the server default
   temperature patched (this build ignores per-request temperature) and restored
   afterwards. `--skip-single-node` is refused with `--require-parity`.
3. `scripts/two_node_split_lan.py`: a real two-process harness (coordinator +
   ggml-rpc/llama-server) with streaming TTFT/tokens/s, parity, explicit
   per-endpoint worker-log evidence, worker RSS buffer evidence, and
   kill/drain + restart/re-admit. `--spawn-local-worker` is loopback and is
   labeled as such; LAN mode takes `--coordinator-url` / `--worker-addr` and
   uses `--worker-evidence-command` for peer-side log evidence.
4. `scripts/wan_netem_matrix.py`: 0/10/30/50 ms x 0/1% loss matrix, 3+ runs,
   TTFT/tok-s and split-vs-baseline per profile. When `tc`/CAP_NET_ADMIN is
   unavailable it exits 3 with a MANUAL/REAL RUN REQUIRED status and no numbers.
5. `docs/DISTRIBUTED_BENCHMARKS.md` (this file), compose env passthroughs for
   `GHOSTLINK_LLAMA_NGL` and the RPC log path, and unit tests
   (`tests/test_rpc_fabric_compute_split.py`).

## Measured in this environment (loopback, CPU, tiny model)

Hardware: 4 vCPU / ~14 GB RAM host, Docker 29.10.2, no GPU. Model:
`stories15M-q4_0.gguf` (~19 MB), 3 runs, max 32 tokens, temperature 0,
loopback (`127.0.0.1`). This is **loopback**, not LAN/WAN.

Standalone harness (`scripts/two_node_split_lan.py`, `--spawn-local-worker`):

```
LD_LIBRARY_PATH=/tmp/w2bins python3 scripts/two_node_split_lan.py \
  --model /tmp/w2bins/stories15M-q4_0.gguf \
  --llama-server-bin /tmp/w2bins/llama-server \
  --ggml-rpc-server-bin /tmp/w2bins/ggml-rpc-server \
  --runs 3 --max-tokens 32 --require-parity --require-compute-split \
  --output-dir /tmp/w2pass
```

Result: exit 0, parity `all_match=true` (3/3 exact content hashes), compute-split
evidence accepted via `worker_rss_buffers`: worker RSS +26,918,912 bytes and
coordinator RSS -19,136,512 bytes around the split (model ~19 MB), i.e. buffers
moved to the RPC peer. The ggml-rpc-server log in this build contains connection
lines but no per-command COMPUTE/TRANSFER lines, so the harness used the RSS
buffer-receipt evidence and said so in the summary/log.

Negative (no offload): same command with `--ngl 0 --require-compute-split`
exits 1 with `worker_buffers_delta_bytes` ~147 KB and
`coordinator_rss_delta_bytes` ~0, i.e. the gate correctly fails when no layers
leave the coordinator.

Long-generation parity note: with 64 tokens the single-node and split outputs
were stable per phase but diverged at one low-probability token (~char 163), so
`--require-parity` failed (exit 1). This is a real numerical divergence between
single-node and split execution, not harness flakiness. Use a bounded
`--max-tokens` (32) for the exact-parity gate, or treat longer divergences as
known split-numerics differences. The harness reports exact hashes and the
divergence point in `summary.json`.

Failover (fail-closed by default): with `--kill-contributor`, the harness kills
the worker, requires a clean failure/non-200, restarts it, and verifies
recovery. In this environment the coordinator stayed alive and returned
HTTP 200 with empty content (`empty_success`) instead of failing closed, so the
default now exits 1 with an explicit "not a clean failure/non-200" message.
`--allow-empty-success` is the explicit exploration-only escape: it exits 0
(with a warning that this is not a clean fail-closed result) and is the only
way to tolerate `empty_success`. Regression tests in
`tests/test_two_node_split_lan.py` cover clean pass, default empty_success
failure, allow-only pass, non-empty-success-after-kill failure, and recovery
failure. `summary.json` records `request_after_kill.outcome` and
`coordinator_alive_after_kill`.

## Not run / blocked (do not mistake for pass)

- **Ghostlink coordinator split in this environment (launcher fix, explicit preflight)**: the launcher bug that made the coordinator start `llama-server` without `--rpc`/`-ts` is fixed on `perf/launcher-rpc` (see the "Launcher fix" section below): the build-id parser now reads the banner from stderr/any line, and the model-size lookup falls back to the settings `model_path`, so a distributed request with a valid CPU-only peer now produces `--rpc`/`-ts`/`-ot` and a 0.50/0.50 split. Host loopback with two real `ghost-link` processes and the real llama.cpp RPC binaries (`1eaa305`) verified the final `/proc/<pid>/cmdline` contains `--rpc 127.0.0.1:50052 -ts 7.3057,7.3057 -ot ffn=RPC0[...],exps=RPC0[...]` and the topology reports `distributed_active=true`, `rpc_hosts=["127.0.0.1:50052"]`, split 0.50/0.50. The container preflight (`rpc_fabric_assert.py --require-compute-split`) has **not** been re-run in-container: the bench images still carry the pre-fix binary and the test container rootfs is read-only, so rebuild the images and re-run it. `rpc_fabric_assert.py` preflight still fails closed if a rebuilt coordinator omits `--rpc`/`-ts`.
- **Default `rpc_fabric_assert.py` log markers**: the default connectivity-only
  path no longer requires RPC log markers (this ggml-rpc-server build may not
  emit them); it reports marker counts and passes. `--require-compute-split`
  and `--strict-rpc-log` remain strict (compute mode requires new
  COMPUTE/TRANSFER events; strict also requires them in the step-6 gate). The
  build-specific limitation is documented here and covered by unit tests/matrix
  rows: default markerless passes, compute markerless fails, strict markerless
  fails.
- **Real LAN/WAN and GPU**: not run. Only loopback was measurable here. No
  real-machine or GPU throughput numbers are claimed.
- **netem**: `tc` exists at `/usr/sbin/tc` but this process lacks CAP_NET_ADMIN,
  so `scripts/wan_netem_matrix.py` exits 3 with MANUAL/REAL RUN REQUIRED and no
  numbers. Not run.

## Benchmark coordinator defaults and preflight

`docker-compose.rpc-fabric-benchmark.yml` now starts the benchmark coordinator
with `GHOSTLINK_DISTRIBUTED_INFERENCE` defaulting to **true** and
`GHOSTLINK_LLAMA_NGL` defaulting to **-1** (both overridable via
`GHOSTLINK_BENCH_DISTRIBUTED` / `GHOSTLINK_BENCH_NGL`). The normal
`docker-compose.rpc-fabric.yml` coordinator stays CPU-safe at NGL 0 (contributor
distributed false), and the normal assert compose coordinator is NGL 0 unless
`GHOSTLINK_LLAMA_NGL` is set.

Verified with:

```
docker compose -f docker-compose.rpc-fabric-benchmark.yml config --format json
docker compose -f docker-compose.rpc-fabric.yml config --format json
```

which expands to: bench coordinator distributed=true/ngl=-1; normal coordinator
distributed=true/ngl=0; normal contributor distributed=false.

`rpc_fabric_benchmark.py` now calls `preflight_compute_split` before the compute
gate (and reads 5000 coordinator log lines so the `[perf-tier]` line is not
pushed out by TRACE noise). With the corrected bench config, a split run
(`--skip-single-node --require-compute-split`) still exits 1 with the explicit
preflight: no `--rpc`/`-ts` line, empty `rpc_hosts`, `distributed_active=false`,
share 0, despite settings ngl=-1/distributed true and discovery count 3. A
coordinator restart and an API settings patch did not make the launcher append
`--rpc`/`-ts`, so this is a `crates/ghost-link` launcher blocker, not a compose
default; the preflight fails closed instead of silently reporting connectivity.
`tests/test_compose_defaults.py` regression-tests the bench distributed/non-zero
NGL defaults and the normal CPU-safe NGL 0 default.

## Netem matrix (manual / real-run commands)

`scripts/wan_netem_matrix.py` needs root/CAP_NET_ADMIN on the network namespace
that owns the interface. On a privileged test host:

```
sudo python3 scripts/wan_netem_matrix.py \
  --mode lan --coordinator-url https://127.0.0.1:8020 \
  --single-node-url https://127.0.0.1:8021 \
  --worker-addr rpc-contributor:50052 \
  --runs 3 --max-tokens 32 --output-dir tmp/netem
```

Manual equivalent (apply per profile, run the harness, remove):

```
sudo tc qdisc del dev eth0 root 2>/dev/null || true
sudo tc qdisc add dev eth0 root netem delay 30ms loss 1%
# run: two_node_split_lan.py --coordinator-url ... --worker-addr ... --runs 3
sudo tc qdisc del dev eth0 root
```

Profiles: delay 0/10/30/50 ms, loss 0/1%, 3 runs each. The matrix script exits
3 (not 0) when it cannot apply netem, so CI cannot mistake "not run" for pass.

## Negative tests (all executed)

| Case | Command (abridged) | Expected / observed |
|---|---|---|
| No offload (standalone) | `--ngl 0 --require-compute-split` | exit 1, worker delta ~147 KB, coordinator delta ~0 |
| No offload (ghostlink assert) | NGL 0 + `--require-compute-split` | exit 1, preflight: effective_ngl 0 / no --rpc / no rpc_hosts / share 0 |
| Ghostlink NGL -1 but launcher omits --rpc | NGL -1 + `--require-compute-split` | exit 1, explicit preflight launcher blocker (no --rpc/-ts, share 0, settings false) |
| Benchmark split preflight (bench coordinator NGL -1/distributed true, no --rpc) | `rpc_fabric_benchmark.py --skip-single-node --require-compute-split` | exit 1, preflight: no --rpc/-ts, empty rpc_hosts, share 0 |
| Assert default connectivity-only, markerless log | NGL 0, no `--require-compute-split` | exit 0 (log markers not required by default) |
| Kill default on empty_success | `--kill-contributor` (no escape) | exit 1, "not a clean failure/non-200" |
| Kill with escape | `--kill-contributor --allow-empty-success` | exit 0 with exploration-only warning (recovered) |
| Parity mismatch (standalone) | `--max-tokens 64 --require-parity` | exit 1, stable single divergence at ~char 163 |
| Connection-only RPC log, default | unit `test_default_connectivity_only_does_not_require_markers` | passes (required=False, 0 compute events) |
| Connection-only RPC log, compute | unit `test_compute_mode_still_requires_compute_events` | raises |
| Connection-only RPC log, strict | unit `test_rejects_connection_only_rpc_log_in_strict_mode` | raises; default compute gate accepts topology+launch (documented) |
| Strict RPC log without events | `--require-compute-split --strict-rpc-log` (assert) | exit 1, no COMPUTE/TRANSFER events |
| Missing model / blocked | `--model /nonexistent.gguf` | exit 3 BLOCKED/MANUAL, not a pass |
| netem without privileges | `wan_netem_matrix.py --model ...` | exit 3 MANUAL/REAL RUN REQUIRED, no numbers |

Unit tests: full suite `python3 -m unittest tests.test_rpc_fabric_compute_split
tests.test_two_node_split_lan tests.test_rpc_fabric_assert tests.test_rpc_fabric_soak
tests.test_compose_defaults` → 58/58 pass (30 compute-split/preflight/log-mode,
6 kill-gate/CLI, 19 existing assert/soak, 3 compose-default regressions).

## Launcher fix: distributed inference must emit --rpc/-ts (W2b)

Root cause (two independent defects, both on the coordinator load path):

1. The build fingerprint was read from the first line of stdout+stderr, but
   `llama-server` prints the banner to **stderr** with empty stdout. The caller
   joined the streams with a newline, so the combined text started with an empty
   line; the parser returned `None`, the peer's build fingerprint was "unknown",
   and the peer was excluded (fail closed) -> single-node.
2. The model-size lookup only resolved the requested name under `./models` or an
   absolute path; the API can load the model configured in `settings.model_path`
   by name when that path is outside `./models`. The lookup then returned 0 GB,
   `plan_tensor_classes` saw `model_size_gb == 0` (so "local is tight" was false),
   emitted an empty `-ot`, and the load fell back to single-node even with a
   valid peer.

Fix (both in `crates/ghost-link`):

- `native_engine::parse_llama_build_id` scans every line and skips empty lines;
  `get_llama_build_id` no longer injects a leading newline when stdout is empty.
  The fingerprint is the commit hash, not the parenthesized build metadata.
- The model-size block in `main.rs` falls back to `settings.model_path` when no
  name-relative candidate resolves.

Verification (host loopback, CPU, no GPU; two real `ghost-link` processes and
real llama.cpp RPC binaries, llama-server `1eaa305`):

- Coordinator `distributed_inference=true`, `ngl=-1`; contributor
  `contribute_compute=true`, `distributed_inference=false`; both discovered on
  `127.0.0.1:45885`, RPC port `50052`.
- After the peer is discovered and admitted (`build_id_status=match`), loading
  `stories15M-q4_0` produces the final llama-server argv
  (`/proc/<pid>/cmdline`, port 8080):
  `--rpc 127.0.0.1:50052 -ts 7.3057,7.3057 -ot ffn=RPC0[127.0.0.1:50052],exps=RPC0[127.0.0.1:50052]`
  (plus `-ngl -1`), and the topology reports `distributed_active=true`,
  `rpc_hosts=["127.0.0.1:50052"]`, split 0.50/0.50.
- Single-node argv (no peers / `distributed_inference=false`):
  `single_node_argv_omits_rpc_ts_and_ot` asserts no `--rpc`, `-ts`, or `-ot`;
  the distributed argv test asserts they are present and ordered
  (`--rpc`, then `-ts`, then `-ot`).
- `cargo test -p ghost-link`: 672 passed, 0 failed, 6 ignored; integration
  `flow_remote_addr_executes_across_real_processes` ok.
- `cargo clippy -p ghost-link --all-targets -- -D warnings`: clean.
- Not run in-container: the bench images still carry the pre-fix binary and the
  test container rootfs is read-only, so `rpc_fabric_assert.py
  --require-compute-split` was not re-run after the fix; rebuild the images and
  re-run it. GPU/LAN/netem not run.

## Files

- `scripts/rpc_fabric_benchmark.py` — compute-split gate, memory evidence,
  parity comparator, `--ctx-size`, `--strict-rpc-log`, fixed `connections_before`
  crash, `preflight_compute_split` before the gate, 5000-line coordinator log
  tail.
- `scripts/rpc_fabric_assert.py` — compute-split gate, optional
  `--strict-rpc-log` / `--memory-evidence`, mode-dependent log policy (default
  connectivity-only does not require markers; compute/strict do),
  `preflight_compute_split` explicit launcher blocker, no-offload failures.
- `scripts/rpc_fabric_entrypoint.sh` — `GHOSTLINK_LLAMA_NGL` passthrough
  (default 0), pinned `ctx_size_auto:false` / `ctx_size:4096`.
- `scripts/two_node_split_lan.py` — two-process harness (loopback/LAN),
  streaming metrics, parity, compute evidence (log or RSS), failover/restart,
  fail-closed default (clean failure/non-200 required) with
  `--allow-empty-success` exploration escape, and `evaluate_kill_gate` tests.
- `scripts/wan_netem_matrix.py` — netem matrix with explicit MANUAL exit 3.
- `tests/test_rpc_fabric_compute_split.py`,
  `tests/test_two_node_split_lan.py`, `tests/test_compose_defaults.py`,
  `scripts/testdata/*` — unit tests and fixtures (connection-only vs compute
  logs, single/split topologies, launch lines, kill-gate cases, compose
  defaults).
- `docker-compose.rpc-fabric.yml` / `docker-compose.rpc-fabric-benchmark.yml` —
  `GHOSTLINK_LLAMA_NGL` passthrough, `GHOSTLINK_RPC_SERVER_LOG`, benchmark
  coordinator distributed=true/NGL default -1 (normal coordinator NGL 0),
  single-node coordinator service on 8021.

GPU testing is later and was not run. No real LAN/WAN or netem numbers are
claimed.