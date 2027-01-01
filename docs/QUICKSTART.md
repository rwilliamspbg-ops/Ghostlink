# Quickstart

Ghostlink is a self-hosted LAN orchestrator that turns machines on your network into a single inference cluster.

## Pick your setup

| Setup | Install | You get |
|---|---|---|
| **CLI-only** (default) | `sh install.sh` | `ghost-link` CLI + OpenAI-compatible API server on `:8003`. No GUI, no control plane. |
| **Full stack** | `sh install.sh --full` (or `--bundle-dir` / `--bundle-file` / `--bundle-url`) | `ghost-link` + Go `control-plane` + built React GUI + `ghostlink-studio.sh` start/stop launcher. User-level, no sudo/systemd. |
| **From source / Docker** | clone + `./launch.sh` or `docker compose up` | Full stack built locally, dev mode, GPU backends. |

There is no model download in any installer: models/weights are never fetched for you.

> **Release assets (ux/full-release):** each release publishes CLI-only assets
> (`ghost-link-<platform>`, `SHA256SUMS-<platform>`, `sbom.spdx.json`) and
> full-stack assets (`ghostlink-full-<platform>.tar.gz`, usually also
> `.tar.xz`, plus `SHA256SUMS-full-<platform>`). `sh install.sh --full`
> prefers the full-stack asset for the current platform/arch, verifies the
> archive against `SHA256SUMS-full-<platform>`, then verifies every file in
> the bundle's `SHA256SUMS`. A missing full asset, a missing checksum, or a
> checksum mismatch exits non-zero instead of installing a partial stack.
> Override with `--bundle-dir`, `--bundle-file`, `--bundle-url`, or
> `GHOSTLINK_FULL_BUNDLE` if you are using a locally built or mirrored bundle.
> Releases built before this change are CLI-only; for those, build a bundle
> with `bash scripts/release_bundle.sh ./artifacts/release unsigned`
> (requires Rust, Go and Node.js) or pass a full bundle you trust. See
> [DEPLOYMENT.md](DEPLOYMENT.md#full-bundle-publication) for the exact asset
> names per platform. On Windows,
> `scripts/install.ps1 -Full` uses the same published full bundle
> (`ghostlink-full-windows-latest.tar.gz` +
> `SHA256SUMS-full-windows-latest`) or `-BundleDir`/`-BundleFile`/`-BundleUrl`.

## Canonical 2-node setup (coordinator + worker)

This is the command pair to use. There is **no** `ghost-link cluster join` and **no**
`ghost-link worker start` subcommand in v3.0.1 — those names in older docs/notes
are stale; they exit 2 with the usage message. The real discovery commands are
`join` (broadcast) and `listen` (service loop).

### Step 1: Coordinator (machine 1) — start the API

CLI-only install:

```bash
ghost-link serve 127.0.0.1 8003
```

Full-stack install (control-plane on `:8000` + API on `:8003`, GUI served by the
control plane). The launcher is printed by the installer; with the default
`~/.local/bin` install dir:

```bash
"$HOME/.local/bin/ghostlink-studio.sh start"        # or: ... start 8000 8003
```

Open http://127.0.0.1:8000/ for the GUI, or use the API directly:

```bash
curl http://127.0.0.1:8003/health
```

### Step 2: Worker (machine 2) — advertise/join

On the worker, with the same `ghost-link` binary installed:

```bash
ghost-link listen node-a
```

This runs the discovery listener (service loop): it replies to broadcast join
frames and advertises the node. Leave it running. `--once` makes it reply a
single time and exit (useful in scripts).

### Step 3: Coordinator — discover the worker

On the coordinator, run the discovery/broadcast command:

```bash
ghost-link join
```

It prints the replies it hears, e.g. `- node-a at 192.168.1.101:45885`.
`join <node-id>` uses that id for the broadcast frame. `join` is a one-shot
probe, not a daemon.

### Step 4: Serve inference

Send requests to the coordinator's OpenAI-compatible endpoint:

```bash
curl http://127.0.0.1:8003/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "qwen2.5-1.5b-instruct",
    "messages": [{"role": "user", "content": "Hello LAN cluster!"}],
    "stream": true
  }'
```

Ghostlink offloads model tensor splits across connected nodes via `ggml-rpc`.
This requires a model that is actually present locally (see *Models* below);
the installer does not provide one.

The API server writes `$INSTALL_DIR/api_key.txt` on first start. Use its
contents as a Bearer token (`curl -H "Authorization: Bearer $(cat
$INSTALL_DIR/api_key.txt)" ...`); the control plane proxies authenticated
calls on `:8000`. Without a token, `/v1/*` returns 401.

### Single-host validation (no second machine)

```bash
ghost-link cluster-start 2 46111
```

Starts two local listeners on loopback and runs the join/reply validation.
Expected tail: `Cluster-start validation passed: 2 replies across 2 local nodes`
(exit 0). This is the smoke test for discovery/join before you touch LAN hardware.

### Models (no auto-download)

The installer downloads binaries only. Models load from a `models/` directory
relative to the working directory, or an explicit path configured in
`ghostlink.toml` / `--config`. If you need a model, fetch it yourself
(e.g. `huggingface-cli download` or your existing model store); `ghost-link
serve` will not silently pull multi-GB weights.

## Validate before you trust it

```bash
ghost-link doctor --strict        # readiness checks; exit non-zero on failures
ghostlink-studio.sh status       # full-stack install: both processes healthy
ghostlink-studio.sh logs         # recent logs
```

`doctor --strict` is the gate: it exits non-zero when a check fails.
Do not roll out to a cluster with failures. Note that `ghost-link doctor`
also checks a source checkout (config template, vendored GUI assets), so in
a standalone full-stack install it may report those as failures even when
the services are healthy — use `ghostlink-studio.sh status` (both processes
healthy) as the install gate, and `ghostlink-studio.sh doctor` for health
plus that advisory report.

## Experimental / Research Features

*Note: Features like `ghost-link flow`, SPSC ring-buffer channels, and AF_XDP kernel-bypass transport are experimental research components for low-latency framing and pipeline modeling. Synthetic transport numbers (e.g., in-memory ring buffer ns/op or 340k tok/s 64-byte payload throughput) measure transport framing overhead only and do **not** reflect real LLM token inference speed.*