# Ghostlink Documentation Index

Active documentation for Ghostlink v3.0.1. Historical or superseded material lives in [`docs/archive/`](archive/INDEX.md) and is not a source of truth. Anything marked "not run" was not executed in the environment that produced this index.

## Start here

- [README](../README.md) — product overview, quick start, and project status
- [docs/QUICKSTART.md](QUICKSTART.md) — install/run paths, CLI-only vs full stack
- [docs/DEPLOYMENT.md](DEPLOYMENT.md) — deployment and full-stack bundle publication/verification
- [docs/TESTING.md](TESTING.md) — test commands and CI mapping
- [docs/ROADMAP.md](ROADMAP.md) — strategy plus current status, including the 2027-01-01 hardening wave
- [docs/ROADMAP_AUDIT_2026-10-27.md](ROADMAP_AUDIT_2026-10-27.md) — 2026-10-27 audit and the appended 2027-01-01 status note

## Architecture and reference

- [docs/ARCHITECTURE.md](ARCHITECTURE.md) — request flow and cluster layout
- [docs/API_REFERENCE.md](API_REFERENCE.md) — endpoints, roles, and examples
- [docs/openapi.yaml](openapi.yaml) — machine-readable API spec

## Performance and distributed inference (2027-01-01 wave)

- [docs/PERF_HARDENING.md](PERF_HARDENING.md) — W1 realistic 8 KB/token matrix, closed-loop concurrency, profiling harness; CPU/loopback sandbox only
- [docs/PERF_BASELINE_REALISTIC.json](PERF_BASELINE_REALISTIC.json) — generated realistic baseline; report-only, not CI-calibrated, not LLM token/s
- [docs/FLOW_PERF_TUNING_REALISTIC.json](FLOW_PERF_TUNING_REALISTIC.json) — realistic flow tuning artifact
- [docs/PERF_BASELINE.json](PERF_BASELINE.json) and [docs/PERF_BASELINE_STRESS.json](PERF_BASELINE_STRESS.json) — earlier/synthetic flow baselines
- [docs/DISTRIBUTED_BENCHMARKS.md](DISTRIBUTED_BENCHMARKS.md) — compute-split gate, parity comparator, two-node LAN harness, WAN netem matrix; separates measured from blocked/manual paths
- [docs/AUTO_PLACEMENT.md](AUTO_PLACEMENT.md) — `ghost-link plan`/`tune` contracts, limits, and what is not implemented
- [docs/LOCAL_INFERENCE_TUNING.md](LOCAL_INFERENCE_TUNING.md) — llama-server/llama.cpp tuning defaults and caveats
- [docs/BENCHMARKS.md](BENCHMARKS.md) — benchmark ledger, including historical and two-machine results

## Security and operations

- [docs/SECURITY_MODEL.md](SECURITY_MODEL.md) — auth, TLS, trust boundaries, and remaining gaps
- [docs/KNOWN_LIMITATIONS.md](KNOWN_LIMITATIONS.md) — accepted and open limitations
- [docs/TROUBLESHOOTING.md](TROUBLESHOOTING.md) — common failures and fixes

## Plans, release records, and audits

- [docs/CHANGELOG_AUDIT.md](CHANGELOG_AUDIT.md) — changelog-claim audit ledger
- [docs/RELEASE_PLAN_2.7.0.md](RELEASE_PLAN_2.7.0.md) — 2.7.0 release plan (historical)
- [docs/RELEASE_AUDIT_v2.0.0.md](RELEASE_AUDIT_v2.0.0.md) — v2.0.0 release audit (historical)
- [docs/TASK_AGENTS.md](TASK_AGENTS.md) — task/agent workflow notes

## Explicit limits of this index

- No GPU, LAN/WAN, container-preflight, or CI result is asserted here; those were not run for the 2027-01-01 docs refresh.
- No distributed speedup or full-stack publication claim is made: the compute-split harness is implemented, but a two-machine split/throughput measurement was not run for this change.
- `docs/index.html` is the GitHub Pages landing page and links to the docs on GitHub; it is not a substitute for this index.