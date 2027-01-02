# Deployment Guide

This guide provides a progressive path for deploying Ghost-Link:

1. Single-node validation
2. Small local cluster (single host, multi-process)
3. Multi-host LAN cluster (staged production rollout)

## Install paths (pick one)

| Path | Command | What you get | Needs |
|---|---|---|---|
| CLI-only (default) | `sh install.sh` | `ghost-link` CLI + OpenAI-compatible API server on `:8003` | nothing but the release download |
| Full stack, user-level | `sh install.sh --full` (published full bundle; `--bundle-dir` / `--bundle-file` / `--bundle-url` overrides) | `ghost-link` + Go `control-plane` + built React GUI + `ghostlink-studio.sh start/stop/status` (control plane/GUI `:8000`, API `:8003`, logs, health check) | full-stack release assets (see "Full bundle publication" below) |
| From source | `cargo build --workspace`, then `./launch.sh` or `make build` | full stack with dev/GPU backends | Rust, Go, Node.js, cmake optional for llama.cpp |
| Container | `docker compose -f deploy/docker/docker-compose.local.yml up --build` | full stack in containers | Docker |

Notes:
- None of these paths download models or weights. Models must already exist
  (or be fetched by you); the installer never pulls multi-GB files.
- None of the installer paths use sudo or enable a system service by default.
  `--full` writes a user-level launcher; start/stop it yourself (`start`,
  `stop`, `status`, `restart`, `logs`, `doctor`).
- On Windows the same modes exist in `scripts/install.ps1`
  (`-Full -BundleDir ...`); it writes `ghostlink-studio.ps1`. PowerShell
  syntax was not executed in this environment (no pwsh available).
- `--full` prefers the published full-stack asset and verifies the archive
  checksum plus every file in the bundle's `SHA256SUMS`. If the release is
  CLI-only, or the full asset/checksum is missing or mismatched, it exits
  non-zero with an explanation rather than installing a partial stack. See the
  section below.

## Prerequisites

- Rust toolchain installed (`stable`)
- Linux hosts for best coverage of runtime and networking features
- Optional GUI dependencies if you need desktop control paths

Build the CLI:

```bash
cargo build --workspace
```

## Stage 1: Single-Node Validation

Run local quality and readiness checks first:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p ghost-link -- gui-check --strict
cargo run -p ghost-link -- probe local-node fast
```

Run a local flow smoke test:

```bash
GHOSTLINK_FLOW_METRICS_JSON=./tmp/flow-metrics-single.json \
cargo run -p ghost-link -- flow local-node local-node 32 32 128 4 tcp
```

Validate metrics:

```bash
python3 scripts/validate_flow_metrics.py --file ./tmp/flow-metrics-single.json --transport tcp --profile production
```

## Stage 2: Local Multi-Node Cluster (Single Host)

Use the built-in orchestration helper:

```bash
cargo run -p ghost-link -- cluster-start 3 46000
```

This launches multiple local listeners on loopback ports and validates join/reply behavior.

### Optional: Config-Driven Launch

```bash
cargo run -p ghost-link -- --config ./ghostlink.example.toml cluster-start
```

Or with environment fallback:

```bash
GHOSTLINK_CONFIG=./ghostlink.example.toml cargo run -p ghost-link -- cluster-start
```

## Stage 3: Multi-Host LAN Rollout

Run listeners on each node:

```bash
cargo run -p ghost-link -- listen node-a
```

On control node, probe/join:

```bash
cargo run -p ghost-link -- join controller-node
```

Recommended rollout sequence:

1. Start with 2 nodes and validate discovery stability.
2. Enable runtime flow smoke for tcp/inmem.
3. Run perf snapshot + drift checks.
4. Expand to 4+ nodes only after stable daily runs.

## Stage 3b: Real Cross-Machine Flow Execution

`flow` on its own only ever runs in one process — even when you give it a
`remote_id`, without more it registers that node as a label and simulates
its stage locally. To make `flow` actually reach a second machine, pass
`--remote-addr` and have a `stage-worker` process already listening there.

**On the remote machine** (or a second terminal/container on the same
host for a quick local check), start the worker and give it the address to
bind:

```bash
cargo run -p ghost-link -- stage-worker 0.0.0.0:9500
```

The worker accepts exactly one coordinator connection, runs whatever stage
it's assigned, prints a summary, and exits — the same one-shot lifecycle
`cluster-start`'s child listeners already use. Start a fresh one for each
run.

**On the coordinator**, point `flow` at that address:

```bash
cargo run -p ghost-link -- flow local-node remote-node 32 32 128 4 tcp \
  --remote-addr <remote-host>:9500
```

Watch for `REAL execution: ...` in the coordinator's output — if you
instead see `SIMULATED execution: ...`, `--remote-addr` was omitted, not
reachable, or mistyped, and nothing left this machine.

**What this does and doesn't prove**: the transport is genuinely
cross-process — a real outbound `TcpStream::connect`, real framed
batches, real measured round-trip latency fed back into the cluster's
health metrics (not the placeholder `record_latency(3.2)` constants the
simulated path seeds). What it does *not* prove is distributed LLM
inference: the per-stage compute (`run_stage_compute`) is a synthetic
timing proxy — sine-wave arithmetic scaled to look like layer/device
cost, not real model math. A real cross-machine `flow` run demonstrates
the pipeline-splitting and networking layer working end-to-end; it is not
evidence of correct distributed generation output.

An automated version of this same two-process check lives in
[../crates/ghost-link/tests/stage_worker_integration.rs](../crates/ghost-link/tests/stage_worker_integration.rs),
which spawns both binaries as real child processes and asserts on the
`REAL execution` path.

For a containerized two-machine-shaped example, see
[../docker-compose.test-fabric.yml](../docker-compose.test-fabric.yml) —
`ghostlink-worker-2` runs `stage-worker` and `ghostlink-coordinator` runs
`flow --remote-addr` against it across the compose network, closer to a
real multi-host topology than loopback.


## Full bundle publication

Each platform release publishes both the CLI-only assets and a full-stack
bundle:

| Asset | Contents |
|---|---|
| `ghost-link-<platform>` | CLI + OpenAI-compatible API server (the CLI-only release) |
| `SHA256SUMS-<platform>` | checksums for the CLI release build outputs |
| `sbom.spdx.json` | SPDX SBOM for the native ubuntu CLI build |
| `ghostlink-full-<platform>.tar.gz` | `ghost-link`, `control-plane`, `gui/dist`, `SHA256SUMS`, `MANIFEST.txt` |
| `ghostlink-full-<platform>.tar.xz` | alternate compression of the same full bundle, when the runner has xz |
| `SHA256SUMS-full-<platform>` | SHA256 of the full archives; signed with the release GPG key when one is configured |

`<platform>` is the workflow matrix suffix: `ubuntu-latest`,
`ubuntu-latest-arm64`, `macos-latest`, `macos-latest-arm64`, or
`windows-latest`. The full archive uses canonical binary names
(`ghost-link`, `control-plane`) so `install.sh` does not need to know the
suffix. The workflow builds every matrix entry, validates the archives with
`tests/installer/verify_full_bundle.sh`, and attaches the full archives plus
`SHA256SUMS-full-<platform>` alongside the CLI assets and SBOM.

`sh install.sh --full` downloads the full archive and
`SHA256SUMS-full-<platform>` for the current platform/arch, verifies the
archive against that file, then verifies every file in the bundle's
`SHA256SUMS`. A missing archive, missing checksum file, or any mismatch exits
non-zero before anything is installed. Overrides:
`--bundle-dir DIR`, `--bundle-file FILE`, `--bundle-url URL`, or
`GHOSTLINK_FULL_BUNDLE=FILE|DIR`.

Older releases (before the full-stack publishing change) are CLI-only; for
those, or for an offline/mirrored bundle, build one with Rust, Go and Node.js:

```bash
bash scripts/release_bundle.sh ./artifacts/release unsigned
# -> ./artifacts/release/{ghost-link,control-plane,gui/dist,...,SHA256SUMS}
sh install.sh --full --bundle-dir ./artifacts/release
```

To distribute an archive yourself:

```bash
tar -czf ghostlink-full-ubuntu-latest.tar.gz -C ./artifacts/release .
sh install.sh --full --bundle-file ./ghostlink-full-ubuntu-latest.tar.gz
```

`scripts/release_bundle.sh` can also emit the published layout directly, with
a platform suffix and the full archives:

```bash
bash scripts/release_bundle.sh ./artifacts/release unsigned ubuntu-latest "" ghostlink-full-ubuntu-latest
# -> ghost-link-ubuntu-latest, control-plane-ubuntu-latest, gui/dist,
#    SHA256SUMS-ubuntu-latest, ghostlink-full-ubuntu-latest.tar.gz (.tar.xz
#    when xz is available), SHA256SUMS-full-ubuntu-latest
```

Verify a bundle directory or archive before installing:

```bash
tests/installer/verify_full_bundle.sh ./artifacts/release
# or
tests/installer/verify_full_bundle.sh ghostlink-full-ubuntu-latest.tar.gz
```

Verify an install (clean temp dir, real start/stop, ephemeral ports) with:

```bash
tests/installer/smoke_install.sh --bundle ./artifacts/release --with-cli
```

The full-stack regression suite (build, published-asset install/start, and
fail-closed cases) is:

```bash
tests/installer/test_full_release.sh
```

## Cluster join vs worker start (v3.0.1)

Older docs and notes use `ghost-link cluster join --coordinator ... --rpc-port ...`
and `ghost-link worker start --rpc-port ...`. Those subcommands do not exist:
both exit 2 with `unknown command` and the usage list. Use the real commands:

| Intent | v3.0.1 command | Notes |
|---|---|---|
| Worker / participant stays up and advertises | `ghost-link listen <node-id>` | Discovery listener service loop; replies to broadcast joins. `--once` replies once and exits. |
| Coordinator / one-shot discovery | `ghost-link join [<node-id>]` | Broadcasts a join frame, prints replies, exits. Not a daemon. |
| Single-host validation | `ghost-link cluster-start <n> <base_port>` | Starts `n` local listeners and runs the join/reply check. Verified: `cluster-start 2 46111` exits 0 with `Cluster-start validation passed: 2 replies across 2 local nodes`. |
| OpenAI-compatible API | `ghost-link serve <host> <port>` | e.g. `serve 127.0.0.1 8003`; the control plane on `:8000` proxies to it. |

Port clarifications:
- Discovery/join uses UDP **45885** (see `ghost-link listen --help` /
  `ghost-link join --help`), not the RPC tensor port.
- `--rpc-port 50052` (and `rpc_port + 1000` for the ggml-rpc worker,
  `+ 2000` for the HMAC auth port) is the distributed tensor-execution
  port; it is unrelated to discovery. Don't pass it to `listen`/`join`.
- The control plane (`:8000`) is the browser-facing gateway; the Rust API
  (`:8003`) is internal. Direct browser calls to `:8003` fail CORS/route
  restrictions.

`docs/QUICKSTART.md` uses this pair: coordinator `serve` (or the full-stack
launcher) + worker `listen`, with `join` for discovery.

## Production Status & Hardening Caution

> [!CAUTION]
> **Pre-Production Status**: Treat current release status as **pre-production** until multi-host LAN soak tests are green. While capacity splitting across heterogeneous nodes is verified, network-bound tokens-per-second throughput optimization and zero-touch cluster orchestration remain in progress.

## Production LAN Deployment Checklist

Before deploying Ghostlink across a multi-host LAN for production or team workloads, verify every item in this checklist:

### 1. Build & Version Matching
- [ ] **Identical Ghostlink and llama.cpp Builds**: Ensure every node runs the exact same Ghostlink binary and `llama.cpp` commit (`ggml-rpc` protocol).
  > **Why**: Upstream `ggml-rpc` does not perform internal version negotiation. Version-mismatched peers can silently corrupt tensor computations on larger models. Ghostlink peer discovery checks `rpc_build_id` and excludes confirmed mismatches, but all nodes should be compiled from the identical commit.

### 2. RPC Peer Authentication & Network Access
- [ ] **Configure Shared Secret (`rpc_shared_secret`)**: Set `rpc_shared_secret` in `ghostlink.toml` (or `GHOSTLINK_RPC_SHARED_SECRET` environment variable) identically across all cluster nodes.
  > **Why**: When configured, Ghostlink requires a random-nonce HMAC-SHA256 handshake over a challenge port before granting temporary IP admission to a contributor.
- [ ] **Restrict Allowed Peers (`rpc_allowed_peers`)**: Define `rpc_allowed_peers` in `ghostlink.toml` with explicit IPv4 addresses or CIDR subnets (e.g. `["192.168.1.0/24"]`).
  > **Why**: An empty list exposes the RPC port to any host on the network. The allowlist proxy (or TLS terminator, when RPC TLS is enabled) ensures only trusted IP ranges can connect.
- [ ] **RPC TLS policy (if enabled)**: Confirm `enable_rpc_tls=true` only when both `rpc_allowed_peers` and `rpc_shared_secret` are set. With TLS on a non-loopback bind, a missing policy makes the node refuse to contribute, bind no public RPC port, start no terminator, and advertise nothing.
- [ ] **Discovery token (if used)**: Set the same `GHOSTLINK_DISCOVERY_AUTH_TOKEN` (or `discovery_auth_token`) on every node if you rely on authenticated UDP/mDNS. Without a token, discovery remains the zero-config unauthenticated path; verified mDNS requires all peers to run a build that supports it and share the token.

### 3. Opt-In Compute Contribution
- [ ] **Default-Off Contributor Mode**: Confirm `contribute_compute = false` by default on all nodes.
  > **Why**: Compute contribution must be an explicit operator choice. Nodes intended as contributors must set `contribute_compute = true` to spawn the local `ggml-rpc-server` worker.

### 4. Contributor Lifecycle & Loss Behavior
- [ ] **RPC Fabric Soak and Contributor Drain Harness**:
  > **How to soak**: Operators can validate cluster drain-and-restart behavior without a GPU or large model by running `python3 scripts/rpc_fabric_soak.py` against a running `docker-compose.rpc-fabric.yml` environment. The script issues baseline inference requests against `stories15M-q4_0`, kills/stops the contributor container (`ghostlink-rpc-contributor`), asserts that the coordinator immediately purges the dead peer from `active_rpc_targets` in `/api/cluster/topology`, verifies that in-flight or subsequent requests cancel or fail cleanly without hanging past timeout, and optionally restarts the contributor to verify re-admission and discovery recovery.

- [ ] **Supervised Worker Process**: Understand that `ggml-rpc-server` is supervised by Ghostlink (`RpcSupervisor`).
  > **What happens when a contributor process crashes**: Ghostlink immediately revokes the node's discovery advertisement (`contribute_compute` set to false, `excluded_reason: "rpc child not running"`) and stops routing new inference requests to it until auto-restart succeeds.
- [ ] **Drain and Restart on Contributor Loss**:
  > **What happens if a contributor dies mid-request**: If an active RPC peer disappears during model load or generation, Ghostlink drains non-viable server topology, cancels the request cleanly, and logs a contributor loss error rather than producing corrupted output. *Live mid-generation token state migration across nodes remains an open roadmap item.*

### 5. Network Architecture & Port Exposure
Verify firewall rules and bindings match Ghostlink's system port architecture:

| Port | Service | Exposure | Description |
|---|---|---|---|
| `:8000` | **Go Control Plane** | **Public / Browser** | **Single public entry point** for Web GUI and external clients. Handles CORS and proxies API calls internally. |
| `:8003` | **Rust Internal API** | Internal Loopback / Private | Internal engine API. Requires Bearer API key authentication. |
| `:8080` | `llama-server` | Internal Loopback | Local native inference engine instance. |
| `:50052` | `ggml-rpc-server` / RPC TLS terminator | LAN (allowlisted) | Distributed RPC tensor execution worker port; with `enable_rpc_tls`, the public port is the TLS terminator and the worker stays on loopback (`rpc_port + 1000`). |
| `:52052` | RPC HMAC auth handshake | LAN (allowlisted) | Nonce challenge when `rpc_shared_secret` is set (`rpc_port + 2000`); issues a 300 s admission for the source IP. |
| `:11134` | UDP/mDNS Discovery | LAN | Cluster auto-discovery and HMAC challenge auth port. |

> [!IMPORTANT]
> **GUI Port Restriction**: The Web GUI **NEVER** connects directly to port `:8003`. All browser requests must target the Go control plane on port `:8000`. Direct browser calls to `:8003` will fail due to CORS or route restrictions.

## RPC TLS and Discovery Authentication

### RPC TLS (opt-in)

- `enable_rpc_tls = true` on a non-loopback bind requires **both** a non-empty `rpc_allowed_peers` and a non-whitespace `rpc_shared_secret`. If either is missing, Ghostlink logs an error, refuses to contribute, does not bind `rpc_port` publicly, starts no TLS terminator, does not advertise the node, and does not panic.
- With TLS enabled, `ggml-rpc-server` binds `127.0.0.1:rpc_port + 1000`; the TLS terminator binds `host:rpc_port` and enforces the allowlist + admission policy after the TLS handshake. The HMAC auth port listens on `rpc_port + 2000` (default `52052`) and issues the 300 s admission grant.
- The coordinator creates one TLS client proxy per peer. Peers whose probe fails are excluded and the tensor split is recomputed; if every peer fails, the model load returns an error instead of falling back to plaintext. Mixed TLS/non-TLS clusters therefore fail closed for affected peers/loads. This is a behavior change for deployments that previously relied on silent downgrade.
- RPC TLS is one-way: the contributor uses a self-signed certificate and the coordinator presents no client certificate. HMAC admission is separate. mTLS between fabric nodes is not implemented; use a VPN/private network or a terminating proxy for mutual authentication.
- Restart is required for settings changes; the TLS terminator and auth port are process-lifetime.

### Discovery Authentication (opt-in)

- Set `GHOSTLINK_DISCOVERY_AUTH_TOKEN` (or `discovery_auth_token` in settings) to the same value on every node. When set, UDP v2 enforcement and verified mDNS are used. Without a token, the existing zero-config unauthenticated discovery remains the default.
- Verified mDNS requires every peer to run a build with authenticated mDNS and share the token. Mixed networks will not show unverified peers over mDNS/UDP; this is fail-closed. Keep a single token per cluster and rotate it with a maintenance window.
- UDP replay state is per listener/process and not durable; restart re-opens the 30 s window. There is no rate limiting; deploy behind a firewall/segment that limits scan/flooding noise. Legacy CRC32 remains opt-in and is not cryptographic.

## Configuration File Usage

Ghost-Link supports TOML config defaults via:

- `--config <path>`
- `GHOSTLINK_CONFIG=<path>`
- `./ghostlink.toml` auto-load (if present)

Use [../ghostlink.example.toml](../ghostlink.example.toml) as a baseline.

## systemd Deployment (Linux)

Template unit file:

- [../deploy/systemd/ghost-link-listener@.service](../deploy/systemd/ghost-link-listener@.service)

Install on host:

```bash
sudo cp deploy/systemd/ghost-link-listener@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now ghost-link-listener@node-a.service
```

Inspect logs:

```bash
journalctl -u ghost-link-listener@node-a.service -f
```

## Containerized Local Deployment

Reference compose file:

- [../deploy/docker/docker-compose.local.yml](../deploy/docker/docker-compose.local.yml)

Run:

```bash
docker compose -f deploy/docker/docker-compose.local.yml up --build
```

## Operational Validation Checklist

- `CI` and `Production Gate` checks are green.
- `scripts/fault_injection_matrix.py --strict` passes.
- `scripts/active_network_probe.py` shows acceptable failure ratio.
- `scripts/check_perf_drift.py` passes against active baseline.

## Production Cautions

- Treat current release status as pre-production unless multi-host LAN soak tests are green.
- For sensitive networks, pair deployment with segmented networks and stronger transport controls.
- AF_XDP paths require host/kernel/NIC compatibility validation beyond container preflight.
