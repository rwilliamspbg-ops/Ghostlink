# Known Limitations

This document outlines the current architectural and operational limitations of Ghostlink.

## 1. RPC Transport Security

- **Default plaintext**: unless `enable_rpc_tls = true`, `ggml-rpc` tensor traffic between cluster nodes over `rpc_port` (default `50052`) is plain TCP. TLS is opt-in for backward compatibility.
- **Opt-in TLS is one-way, not mTLS**: with TLS enabled, the contributor terminator encrypts the stream and enforces `rpc_allowed_peers` + live `rpc_shared_secret` admission, but it uses a self-signed contributor certificate and the coordinator presents no client certificate. Mutual certificate authentication between fabric nodes is not implemented. For mutual authentication, use a VPN/private network or a terminating proxy that performs mTLS.
- **Non-loopback fail-closed policy**: with `enable_rpc_tls` on a non-loopback bind, both a non-empty `rpc_allowed_peers` and a non-whitespace `rpc_shared_secret` are required. If either is missing, the node refuses to contribute, does not bind the public RPC port, starts no TLS terminator, does not advertise, and does not panic. Loopback keeps the lenient local-only behavior.
- **Mixed TLS/non-TLS clusters**: peers whose TLS client-proxy probe fails are excluded and the tensor split is recomputed; if every peer fails, the model load returns an error instead of falling back to plaintext. Mixed clusters therefore fail closed for the affected peers/load rather than silently downgrading.
- **Trust Domain**: Ghostlink is designed for a trusted LAN. Do not expose RPC ports to the public internet without SSH tunneling or VPN encapsulation. TLS protects against passive eavesdropping; it does not replace network segmentation or a firewall.

## 2. Large Model Offload Performance (30B+ Split)

- **Inter-node Bandwidth & Latency Impact**: Splitting 30B-class models (e.g. Qwen3-Coder-30B) across consumer-grade LAN nodes (e.g., integrated GPUs / Wi-Fi links) typically achieves ~1.5–2.5 tok/s decode performance.
- **Trade-off**: The primary benefit of multi-node splitting on consumer hardware is enabling models to fit in collective RAM/VRAM without hard OOM errors, rather than high decode speed.

## 3. Prebuilt Installers & Binary Scope

- **x86_64 Binaries**: The standard installer scripts (`scripts/install.sh` and `scripts/install.ps1`) currently target prebuilt `x86_64` host architectures for release binaries. (Note: CI cross-compiles `aarch64` Linux/macOS binaries, but installer integration is pending PR 4).
- **Binary Distribution Scope**: Prebuilt release archives contain the standalone `ghost-link` CLI binary. They do not package the Node.js/Vite React frontend (`ghostlink_gui_modern/`) or the Go gateway (`control-plane/`). To run the full web GUI or gateway, source checkout and local runtime setup (Node.js/npm, Go) are required.

## 4. Discovery Trust and Residual LAN Risks

- **Authenticated discovery is opt-in**: with a shared token, UDP v2 (HMAC-SHA256, ±30 s skew, per-listener replay cache) and authenticated mDNS (`_gl_addrs`/`_gl_auth`, MAC over properties/port/timestamp/nonce, resolved IP bound to the signed address list) are used. Without a token, zero-config discovery remains unsigned for backward compatibility.
- **Replay cache scope**: the UDP replay cache is per listener/process and not durable or shared across sockets. A restart (or a second listener) re-opens the 30 s window; mDNS has no nonce cache by design so legitimate re-announcements work, and a captured record can be replayed from its signed IP within its max-age window.
- **No rate limiting**: UDP discovery has no per-source or global token bucket. Flooding valid datagrams can evict FIFO replay entries or consume CPU; this is a residual DoS risk, not a spoofing protection. Forged datagrams are rejected before touching the replay cache.
- **Legacy CRC32 is a downgrade**: `allow_legacy_crc32` is opt-in and default false. The CRC32 tag is a keyed checksum, not a cryptographic MAC; enable only for staged migration and remove it once all peers speak v2.
- **Network isolation remains essential**: RBAC gates API routes (`/v1/*`, `/api/*`), but cluster node boundaries still rely on network segmentation/firewalls. mTLS between fabric nodes is not implemented; RPC TLS is one-way plus HMAC admission.
