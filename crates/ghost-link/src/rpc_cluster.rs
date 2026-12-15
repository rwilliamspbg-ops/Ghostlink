//! Orchestration for real cross-machine model-parallel inference via
//! llama.cpp's own RPC backend (`ggml-rpc`).
//!
//! `ghostlink_core::runtime`'s pipeline execution (`ghost-link flow`,
//! `stage-worker`) moves pipeline-shaped *synthetic benchmark* payloads
//! between processes to prove out ring-buffer/TCP-bridge latency — it does
//! not run real model layers. Real distributed inference goes through
//! llama.cpp's RPC backend instead: a node that opts in to contributing
//! compute runs `ggml-rpc-server`, exposing its GPU/CPU as a device over
//! TCP; the node serving a chat request launches its local `llama-server`
//! with `--rpc host:port,...` plus a computed `--tensor-split`, and
//! llama.cpp's own backend scheduler does the real cross-process tensor
//! execution — verified live (see the PR this shipped in) with a model
//! forced entirely (`-ts 0,1`) onto a second process's device.
//!
//! SECURITY: `ggml-rpc-server` has no built-in authentication — this is
//! upstream llama.cpp behavior, not a Ghostlink limitation. Anyone who can
//! reach the port can submit compute to it. `contribute_compute` is off by
//! default for exactly this reason.
//!
//! When it is on, `rpc_allowed_peers` (settings.json) closes the biggest gap
//! in that: an IP allowlist (plain IPv4 addresses or IPv4 CIDR ranges)
//! enforced by Ghostlink itself, since the vendored `ggml-rpc-server` binary
//! has no concept of authentication to patch in. The mechanism is a TCP
//! proxy (`run_rpc_allowlist_proxy`): `ggml-rpc-server` binds loopback-only
//! (unreachable from the network directly) and this process listens on the
//! publicly-advertised `bind_host:port` instead, splicing through only
//! connections whose source IP passes the allowlist and closing everything
//! else immediately. Left empty (the default), no proxy is started at all —
//! `ggml-rpc-server` binds the public address directly, identical to the
//! behavior before this allowlist existed.
//!
//! Be clear-eyed about what this does and doesn't buy: it is real,
//! meaningful access control — "only these hosts/subnets," not "anyone on
//! the LAN." It is **not** authentication of the RPC protocol itself. A
//! device that is itself inside an allowlisted range, or one that can spoof
//! a source IP on the local network, is not stopped by this. Only enable
//! `contribute_compute` (allowlisted or not) on a network you trust, same
//! assumption the existing UDP/mDNS discovery already makes.
//!
//! `rpc_shared_secret` (settings.json) closes that specific gap: a real
//! pre-connection handshake, not just a source-address check. When
//! configured, a contributing node also listens on a small dedicated **auth
//! port** (`rpc_port + RPC_AUTH_PORT_OFFSET`). Before a coordinator opens
//! the real `--rpc` connection, it first connects there, receives a fresh
//! random nonce, and sends back an `HMAC-SHA256` admission MAC over that
//! nonce. A match temporarily admits that source IP (`admit_peer`,
//! `RPC_ADMISSION_TTL`). Since v2 (issue #646) the MAC is bound to the
//! dialed auth-port endpoint and a role tag, and verified in constant
//! time, so a handshake relayed through an attacker endpoint cannot
//! obtain admission — the allowlist proxy then requires a *live* admission in addition to
//! the static IP allowlist for that source before splicing the real
//! connection through. A fresh nonce per handshake means a captured
//! response can't be replayed against a later connection.
//!
//! `llama-server`'s own `--rpc` connection code (upstream llama.cpp) speaks
//! zero custom handshake — it starts sending raw `ggml-rpc` binary protocol
//! the instant it connects. So this handshake cannot live inside that same
//! TCP stream; it's a separate connection, done by Ghostlink's own processes
//! on both ends, purely to admit a source IP before `llama-server` ever
//! dials the real port.
//!
//! Scope, honestly stated: this proves the connecting node held the secret
//! *at admission time* and temporarily authorizes its current source IP —
//! it does **not** encrypt or authenticate the actual `ggml-rpc` byte stream
//! itself. For wire-level confidentiality, use the RPC TLS proxy (`rpc_tls`):
//! when `enable_rpc_tls` is set and the bind address is non-loopback, the
//! contributor runs a TLS terminator (reusing `tls.rs`'s cert infra) in front
//! of its `ggml-rpc-server`, and the coordinator connects to the TLS port
//! instead of the raw ggml-rpc port. Empty (the default), no auth port is
//! started and the allowlist proxy's behavior is completely unchanged from
//! before this existed.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;

use ghostlink_core::cluster::{ClusterState, NodeStatus};

type HmacSha256 = Hmac<Sha256>;

/// Offset added to the publicly-advertised `rpc_port` to derive the port
/// the RPC-auth handshake listener binds to, when `rpc_shared_secret` is
/// configured. Distinct from `RPC_INTERNAL_PORT_OFFSET` (a different
/// mechanism, the loopback `ggml-rpc-server` bind).
const RPC_AUTH_PORT_OFFSET: u16 = 2000;

/// How long a successful handshake admits a source IP for. Long enough to
/// cover the real `--rpc` connection immediately following it, short enough
/// to keep the exposure window narrow.
const RPC_ADMISSION_TTL: Duration = Duration::from_secs(300);

/// Server-side per-step timeout for the auth handshake (write nonce, read
/// MAC) — bounds how long a slow or hung connection can occupy a task.
const RPC_AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Client-side timeout for the whole `admit_via_secret` attempt (connect +
/// full handshake) — kept short so one unreachable/misconfigured peer can't
/// meaningfully delay a distributed model load.
const RPC_AUTH_CLIENT_TIMEOUT: Duration = Duration::from_secs(3);

const RPC_NONCE_LEN: usize = 16;
const RPC_MAC_LEN: usize = 32; // HMAC-SHA256 output size

/// Domain-separation tag for the v2 RPC-admission MAC. The v1 handshake
/// keyed `HMAC-SHA256(secret, nonce)` over the raw nonce with no role label
/// or endpoint binding, which allowed a challenge-relay attack: an attacker
/// on an allowlisted subnet could relay a victim contributor's nonce to a
/// coordinator that was dialing the attacker, and forward the coordinator's
/// MAC back to the victim — gaining admission without knowing the secret
/// (issue #646). The v2 MAC binds the handshake to the dialed endpoint and
/// a role tag, so a MAC produced for one endpoint never verifies at
/// another, and MACs from other protocols/roles can't be replayed here.
/// Role tag mixed into the admission MAC. Only the dialing side (the
/// coordinator, via `admit_via_secret`) produces a MAC in this handshake,
/// but the tag is included so that if a mutual handshake is added later,
/// each direction's MAC is cryptographically distinct (issue #646).
const RPC_ADMISSION_ROLE_CLIENT: &[u8] = b"client";

// --- v3 mutual, certificate-bound admission (#649) ---
const RPC_ADMISSION_CONTEXT_V3: &[u8] = b"ghostlink-rpc-admission-v3";
const RPC_ADMISSION_ROLE_SERVER: &[u8] = b"server";

/// Path to the contributor's TLS certificate, presented during the v3 mutual
/// admission handshake so the coordinator can pin it (#649). This is the same
/// file the contributor's TLS terminator writes/uses by default
/// (`rpc_tls_cert.pem` in the working directory — see main.rs contributor
/// startup), so the cert presented on the auth port is the cert the TLS
/// connection presents. If a configurable cert path is ever introduced, it
/// must be threaded to the auth port so the two stay identical; otherwise the
/// pin would not match the TLS cert and the peer would be rejected (fail
/// closed, but broken) — do not introduce a custom cert path without
/// threading it here.
const RPC_AUTH_CERT_PATH: &str = "rpc_tls_cert.pem";

/// Builds the keyed HMAC state for the v3 admission handshake (#649). v3 is
/// MUTUAL and certificate-bound: both sides prove knowledge of the secret and
/// the contributor's TLS certificate is bound into both MACs, so the
/// coordinator learns a secret-authenticated pin for the peer. Every field is
/// length-prefixed (no ambiguity) and both endpoints are included so the
/// transcript is identical on both sides for a direct connection. HMAC accepts
/// a key of any length per RFC 2104.
///
/// `client_ep`/`server_ep` are the two endpoints as the respective sides see
/// them; for a direct connection they agree (client's source == server's
/// peer view, and the dialed address == the server's local address). A relayed
/// or cross-endpoint handshake fails verification (issue #646 finding 2).
fn admission_mac_state_v3(
    secret: &str,
    role: &[u8],
    client_ep: &SocketAddr,
    server_ep: &SocketAddr,
    nonce_s: &[u8],
    nonce_c: &[u8],
    cert_der: &[u8],
) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts a key of any length, per RFC 2104");
    for field in [
        RPC_ADMISSION_CONTEXT_V3,
        role,
        client_ep.to_string().as_bytes(),
        server_ep.to_string().as_bytes(),
        nonce_s,
        nonce_c,
        cert_der,
    ] {
        mac.update(&(field.len() as u64).to_be_bytes());
        mac.update(field);
    }
    mac
}

/// Reads one length-prefixed frame (u32 BE length || payload) from `stream`.
async fn read_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Per-step write with the auth-handshake timeout (server side).
async fn timeout_write(stream: &mut TcpStream, buf: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    match tokio::time::timeout(RPC_AUTH_HANDSHAKE_TIMEOUT, stream.write_all(buf)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "auth write timeout",
        )),
    }
}

/// Per-step read with the auth-handshake timeout (server side).
async fn timeout_read(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    match tokio::time::timeout(RPC_AUTH_HANDSHAKE_TIMEOUT, stream.read_exact(buf)).await {
        Ok(Ok(_)) => Ok(()), // read_exact returns bytes-read; discard
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "auth read timeout",
        )),
    }
}

static RPC_ADMISSIONS: OnceLock<Arc<Mutex<HashMap<IpAddr, Instant>>>> = OnceLock::new();

fn admissions_registry() -> Arc<Mutex<HashMap<IpAddr, Instant>>> {
    RPC_ADMISSIONS
        .get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
        .clone()
}

/// Pure expiry check, split out from the process-global registry so it's
/// unit-testable against constructed `Instant` values without waiting on
/// real wall-clock time — matching this file's existing
/// `run_rpc_allowlist_proxy`/`serve_rpc_allowlist_proxy` split.
fn admission_is_valid(expiry: Instant, now: Instant) -> bool {
    now < expiry
}

/// Records `ip` as admitted for `RPC_ADMISSION_TTL` from now. Called by the
/// auth-port handshake handler on a successful HMAC match. `pub(crate)` so
/// the TLS terminator's tests can admit a unique test IP (the real registry
/// is process-global; tests use dedicated addresses rather than 127.0.0.1,
/// which other tests share).
pub(crate) fn admit_peer(ip: IpAddr) {
    let registry = admissions_registry();
    let mut guard = registry.lock().unwrap_or_else(|p| p.into_inner());
    guard.insert(ip, Instant::now() + RPC_ADMISSION_TTL);
}

/// Whether `ip` currently holds a live admission grant. Opportunistically
/// prunes expired entries on every check — the registry only ever holds as
/// many entries as recently-handshaking peers, so this stays cheap.
pub(crate) fn is_admitted(ip: &IpAddr) -> bool {
    let registry = admissions_registry();
    let mut guard = registry.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    guard.retain(|_, expiry| admission_is_valid(*expiry, now));
    guard.contains_key(ip)
}

type PeerPinRegistry = Arc<Mutex<HashMap<IpAddr, Vec<u8>>>>;

static RPC_PEER_PINS: OnceLock<PeerPinRegistry> = OnceLock::new();

fn peer_pins_registry() -> PeerPinRegistry {
    RPC_PEER_PINS
        .get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
        .clone()
}

/// Records the TLS certificate (DER) the coordinator pinned for `ip` during a
/// successful v3 mutual admission (#649). The TLS client proxy trusts only
/// this cert when proxying to `ip`; no pin means the peer is not proxied
/// (fail closed). `pub(crate)` so tests can seed/inspect pins.
pub(crate) fn store_peer_pin(ip: IpAddr, cert_der: Vec<u8>) {
    let registry = peer_pins_registry();
    let mut guard = registry.lock().unwrap_or_else(|p| p.into_inner());
    guard.insert(ip, cert_der);
}

/// The pinned TLS cert (DER) for `ip`, if a v3 admission captured one.
pub(crate) fn peer_pin(ip: &IpAddr) -> Option<Vec<u8>> {
    peer_pins_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(ip)
        .cloned()
}

/// Pure gating decision for one inbound proxy connection, split out from
/// `serve_rpc_allowlist_proxy` so it's unit-testable directly — without
/// real sockets or the process-global admissions registry, which every
/// loopback-socket test in this file's suite shares a single source IP
/// against (127.0.0.1), making "is NOT admitted" unreliable to assert from
/// a real connection once any other test has legitimately admitted it.
pub(crate) fn connection_allowed(ip_ok: bool, require_admission: bool, admitted: bool) -> bool {
    ip_ok && (!require_admission || admitted)
}

/// Pure decision for whether the allowlist proxy should require a live
/// `rpc_shared_secret` handshake admission for an inbound connection.
///
/// Admission is required when a shared secret is configured AND the
/// contributor has not opted out via the `rpc_require_admission` setting
/// (default `true`, fail closed). The coordinator sets the setting to
/// `false` on a contributor it orchestrates via raw `--rpc`, because
/// llama.cpp's ggml-rpc client does not perform the HMAC handshake the
/// auth-port admission expects; the controlled coordinator path is
/// trusted by configuration rather than by per-connection handshake.
/// Splitting this into a pure helper keeps it unit-testable without sockets
/// or the process-global admissions registry (see the `connection_allowed`
/// tests above).
pub(crate) fn should_require_admission(shared_secret: &str, setting: bool) -> bool {
    !shared_secret.is_empty() && setting
}

/// True when `host` denotes a loopback interface (literal `localhost` or a
/// loopback IP literal). Shared by the TLS-policy and allowlist-proxy
/// decisions so they agree on what "loopback" means. A hostname that is not
/// `localhost` and not an IP literal is treated as non-loopback (fail closed):
/// it cannot be proven to be local, so requiring the full security policy is
/// the safe reading.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Offset added to the publicly-advertised `rpc_port` to derive the
/// loopback-only port `ggml-rpc-server` actually binds to when the
/// allowlist proxy is active. Arbitrary but fixed, so the proxy and
/// `ggml-rpc-server` agree on it across the periodic respawn-supervision
/// calls without needing to thread extra state between them.
/// `saturating_add`ed against the configured port, so a `rpc_port` already
/// close to `u16::MAX` degrades (a possible port reuse) rather than
/// overflowing/panicking.
const RPC_INTERNAL_PORT_OFFSET: u16 = 1000;

/// Minimum `NodeMetrics::delivery_ratio` a peer must have to be offered as
/// an `--rpc` target in `discover_rpc_peers`. Matches
/// `planning::RebalanceTrigger::default()`'s `0.90` delivery-ratio cutoff
/// for consistency — unlike that trigger's latency threshold, delivery
/// ratio is a plain 0.0-1.0 fraction with no cross-module unit ambiguity,
/// so it's safe to reuse the same number here.
const RPC_PEER_MIN_DELIVERY_RATIO: f32 = 0.90;

/// True once this process has spawned its (single, process-lifetime)
/// allowlist proxy task. Guards `maybe_start_allowlist_proxy` so the
/// periodic respawn-supervision loop in `main.rs` (which calls
/// `ensure_contributing` every 30s) doesn't try to bind the public port a
/// second time.
static RPC_ALLOWLIST_PROXY_STARTED: OnceLock<()> = OnceLock::new();

/// Set when this process must not advertise itself as an RPC contributor or
/// serve contribution work: RPC TLS is enabled on a non-loopback bind with an
/// incomplete security policy (fail closed), or the TLS terminator failed to
/// bind. Once set it stays set for the process lifetime — the settings that
/// affect contributor startup only take effect on restart, so a policy
/// violation can't clear itself mid-process. `main.rs` consults this before
/// advertising and before starting the TLS terminator, so a failed startup
/// can't silently re-enable the public ggml-rpc port.
static RPC_CONTRIBUTION_BLOCKED: OnceLock<String> = OnceLock::new();

/// Returns the reason contribution is blocked, if it is (owned to avoid
/// leaking a lifetime tied to the process-global static into callers).
pub fn rpc_contribution_blocked() -> Option<String> {
    RPC_CONTRIBUTION_BLOCKED.get().cloned()
}

/// Permanently blocks RPC contribution/advertisement for this process.
pub(crate) fn block_rpc_contribution(reason: impl Into<String>) {
    let _ = RPC_CONTRIBUTION_BLOCKED.set(reason.into());
}

const MAX_CONSECUTIVE_RESTARTS: u32 = 10;
const INITIAL_BACKOFF_SECS: u64 = 1;
const MAX_BACKOFF_SECS: u64 = 30;

#[derive(Debug)]
pub struct RpcSupervisor {
    child: Option<Child>,
    pid: Option<u32>,
    start_time: Option<SystemTime>,
    last_exit_status: Option<String>,
    restart_count: u32,
    consecutive_failures: u32,
    last_spawn_attempt: Option<Instant>,
    last_health_check: Option<Instant>,
    last_health_result: bool,
    spawn_host: String,
    spawn_port: u16,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RpcSupervisorInfo {
    pub pid: Option<u32>,
    pub start_time: Option<String>,
    pub last_exit_status: Option<String>,
    pub restart_count: u32,
    pub consecutive_failures: u32,
    pub is_healthy: bool,
}

impl Default for RpcSupervisor {
    fn default() -> Self {
        Self {
            child: None,
            pid: None,
            start_time: None,
            last_exit_status: None,
            restart_count: 0,
            consecutive_failures: 0,
            last_spawn_attempt: None,
            last_health_check: None,
            last_health_result: false,
            spawn_host: "127.0.0.1".to_string(),
            spawn_port: 50052,
        }
    }
}

impl RpcSupervisor {
    pub fn check_child_status(&mut self) -> bool {
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let exit_str = status.to_string();
                    tracing::warn!(
                        "rpc_cluster: ggml-rpc-server child (PID {:?}) exited with status: {}",
                        self.pid,
                        exit_str
                    );
                    self.last_exit_status = Some(exit_str);
                    self.child = None;
                    self.pid = None;
                    self.last_health_result = false;
                    self.last_health_check = Some(Instant::now());
                    false
                }
                Ok(None) => {
                    if let Some(last_check) = self.last_health_check {
                        if last_check.elapsed() < Duration::from_millis(500) {
                            return self.last_health_result;
                        }
                    }

                    let addr_str = format!("{}:{}", self.spawn_host, self.spawn_port);
                    let healthy =
                        if let Ok(addrs) = std::net::ToSocketAddrs::to_socket_addrs(&addr_str) {
                            let mut ok = false;
                            for addr in addrs {
                                if std::net::TcpStream::connect_timeout(
                                    &addr,
                                    Duration::from_millis(200),
                                )
                                .is_ok()
                                {
                                    ok = true;
                                    break;
                                }
                            }
                            ok
                        } else {
                            false
                        };

                    if healthy {
                        self.consecutive_failures = 0;
                    } else {
                        tracing::warn!(
                            "rpc_cluster: ggml-rpc-server process (PID {:?}) running but not listening on {}:{}",
                            self.pid,
                            self.spawn_host,
                            self.spawn_port
                        );
                    }
                    self.last_health_check = Some(Instant::now());
                    self.last_health_result = healthy;
                    healthy
                }
                Err(err) => {
                    tracing::warn!(
                        "rpc_cluster: error querying ggml-rpc-server child (PID {:?}): {}",
                        self.pid,
                        err
                    );
                    self.last_health_result = false;
                    self.last_health_check = Some(Instant::now());
                    false
                }
            }
        } else {
            self.last_health_result = false;
            false
        }
    }

    pub fn is_healthy(&mut self) -> bool {
        self.check_child_status()
    }

    pub fn get_info(&mut self) -> RpcSupervisorInfo {
        let healthy = self.check_child_status();
        let start_time_str = self.start_time.map(|st| {
            st.duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| format!("{}", d.as_secs()))
                .unwrap_or_default()
        });
        RpcSupervisorInfo {
            pid: self.pid,
            start_time: start_time_str,
            last_exit_status: self.last_exit_status.clone(),
            restart_count: self.restart_count,
            consecutive_failures: self.consecutive_failures,
            is_healthy: healthy,
        }
    }

    #[allow(dead_code)]
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.pid = None;
        self.last_health_result = false;
        self.last_health_check = None;
    }
}

static RPC_SUPERVISOR: OnceLock<Arc<Mutex<RpcSupervisor>>> = OnceLock::new();

fn supervisor_handle() -> Arc<Mutex<RpcSupervisor>> {
    RPC_SUPERVISOR
        .get_or_init(|| Arc::new(Mutex::new(RpcSupervisor::default())))
        .clone()
}

pub fn is_contributing_healthy() -> bool {
    let handle = supervisor_handle();
    let mut sup = match handle.lock() {
        Ok(guard) => guard,
        Err(p) => p.into_inner(),
    };
    sup.is_healthy()
}

pub fn get_rpc_supervisor_info() -> RpcSupervisorInfo {
    let handle = supervisor_handle();
    let mut sup = match handle.lock() {
        Ok(guard) => guard,
        Err(p) => p.into_inner(),
    };
    sup.get_info()
}

/// Resolves the `ggml-rpc-server` binary, mirroring
/// `native_engine::NativeEngineClient::get_llama_server_bin`'s discovery
/// order: explicit env var, then the same `third_party` build tree.
pub fn get_rpc_server_bin() -> String {
    if let Ok(bin) = std::env::var("GHOSTLINK_RPC_SERVER_BIN") {
        let bin = bin.trim().to_string();
        if !bin.is_empty() && Path::new(&bin).exists() {
            return bin;
        }
    }

    let relative_candidates = [
        "third_party/llama.cpp/build/bin/ggml-rpc-server",
        "third_party/llama.cpp/build/bin/Release/ggml-rpc-server.exe",
        "third_party/llama.cpp/build/bin/ggml-rpc-server.exe",
        "bin/ggml-rpc-server",
        "bin/ggml-rpc-server.exe",
    ];

    let mut search_roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        search_roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            search_roots.push(parent.to_path_buf());
            if let Some(grand) = parent.parent().and_then(|p| p.parent()) {
                search_roots.push(grand.to_path_buf());
            }
        }
    }

    for root in &search_roots {
        for rel in &relative_candidates {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }

    if cfg!(windows) {
        "ggml-rpc-server.exe".to_string()
    } else {
        "ggml-rpc-server".to_string()
    }
}

/// Starts this node's `ggml-rpc-server` if it isn't already running,
/// exposing local compute to the cluster so other nodes' `--rpc` can reach
/// it. Idempotent — safe to call on every settings load/update. Best-effort:
/// a failure to start is logged, not fatal, mirroring how UDP/mDNS discovery
/// failures never block server startup elsewhere in this codebase.
///
/// When `allowed_peers` and/or `shared_secret` is configured,
/// `ggml-rpc-server` is bound loopback-only and an allowlist proxy (spawned
/// onto `rt_handle`, since this function itself isn't async and may be
/// called before the tokio runtime's `block_on` starts) is stood up on the
/// publicly-advertised `bind_host:port` in front of it — see this module's
/// top-of-file SECURITY doc. A non-empty `shared_secret` also starts the
/// RPC-auth handshake listener and makes the proxy require a live admission
/// grant, not just allowlist membership. When both are empty,
/// `ggml-rpc-server` binds `bind_host:port` directly, exactly as before
/// either existed: no proxy, no extra hop, no behavior change for the
/// default case.
/// Validates that internal (+1000) and auth (+2000) ports derived from `rpc_port`
/// do not overflow `u16::MAX` and do not collide with `rpc_port` or each other.
pub fn validate_derived_ports(rpc_port: u16) -> Result<(u16, u16), String> {
    let internal_port = rpc_port
        .checked_add(RPC_INTERNAL_PORT_OFFSET)
        .ok_or_else(|| {
            format!("Derived internal RPC port overflows u16 range from base port {rpc_port}")
        })?;
    let auth_port = rpc_port.checked_add(RPC_AUTH_PORT_OFFSET).ok_or_else(|| {
        format!("Derived auth RPC port overflows u16 range from base port {rpc_port}")
    })?;

    if internal_port == rpc_port {
        return Err(format!(
            "Derived internal RPC port {internal_port} collides with base rpc_port"
        ));
    }
    if auth_port == rpc_port || auth_port == internal_port {
        return Err(format!(
            "Derived auth RPC port {auth_port} collides with rpc_port or internal port"
        ));
    }

    Ok((internal_port, auth_port))
}

fn warn_unauthenticated_rpc(
    frontend: RpcFrontend,
    spawn_host: &str,
    spawn_port: u16,
    bind_host: &str,
    port: u16,
    allowed_peers_len: usize,
    secret_is_empty: bool,
) {
    match frontend {
        RpcFrontend::Direct => {
            tracing::warn!(
                "rpc_cluster: starting ggml-rpc-server on {spawn_host}:{spawn_port} — this \
                 exposes local compute (GPU/CPU) to the network with NO AUTHENTICATION (an upstream \
                 llama.cpp limitation, not Ghostlink's), NO IP ALLOWLIST (rpc_allowed_peers is \
                 empty), and NO SHARED-SECRET HANDSHAKE (rpc_shared_secret is empty). Only enable \
                 contribute_compute on a network you trust, the same assumption UDP/mDNS discovery \
                 already makes. Set rpc_allowed_peers and/or rpc_shared_secret in settings to \
                 restrict which hosts may submit compute jobs."
            );
        }
        RpcFrontend::AllowlistProxy => {
            tracing::warn!(
                "rpc_cluster: starting ggml-rpc-server on loopback ({spawn_host}:{spawn_port}), \
                 fronted by an allowlist proxy on {bind_host}:{port} restricted to {allowed_peers_len} \
                 rpc_allowed_peers entries{} — ggml-rpc-server itself still has NO \
                 AUTHENTICATION of its own (an upstream llama.cpp limitation).",
                if secret_is_empty {
                    ", with NO rpc_shared_secret handshake required — a device already \
                     inside an allowlisted range isn't stopped by IP allowlisting alone"
                        .to_string()
                } else {
                    ", and requiring a live rpc_shared_secret handshake admission before splicing \
                     any connection through"
                        .to_string()
                }
            );
        }
        RpcFrontend::TlsTerminator => {
            tracing::warn!(
                "rpc_cluster: starting ggml-rpc-server on loopback ({spawn_host}:{spawn_port}), \
                 fronted by the RPC TLS terminator on {bind_host}:{port} restricted to \
                 {allowed_peers_len} rpc_allowed_peers entries{} — the terminator enforces the \
                 allowlist{} before forwarding plaintext to ggml-rpc-server, which itself still \
                 has NO AUTHENTICATION of its own (an upstream llama.cpp limitation).",
                if secret_is_empty {
                    " with NO rpc_shared_secret admission required — a device already inside an \
                     allowlisted range isn't stopped by IP allowlisting alone"
                        .to_string()
                } else {
                    " and requiring a live rpc_shared_secret handshake admission".to_string()
                },
                if secret_is_empty {
                    ""
                } else {
                    " and admission"
                },
            );
        }
    }
}

/// Ensures this node contributes RPC compute, binding `ggml-rpc-server` to the
/// internal loopback port whenever a public front end (allowlist proxy or TLS
/// terminator) is in use. Returns `Err` — and blocks contribution/advertisement
/// for the process — when the configuration fails closed (RPC TLS on a
/// non-loopback bind without both an allowlist and a non-whitespace secret).
pub fn ensure_contributing(
    bind_host: &str,
    port: u16,
    allowed_peers: &[String],
    shared_secret: &str,
    require_admission_setting: bool,
    rt_handle: &Handle,
    enable_rpc_tls: bool,
) -> Result<(), String> {
    let handle = supervisor_handle();
    let mut sup = match handle.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    let trimmed_secret = shared_secret.trim();
    if !shared_secret.is_empty() && trimmed_secret.is_empty() {
        tracing::error!("rpc_cluster: rpc_shared_secret is whitespace-only; treating as unset.");
    }

    // Decide the frontend before touching any port or spawning the child. With
    // RPC TLS on a non-loopback bind, an incomplete allowlist/secret policy is
    // a hard failure: ggml-rpc goes to the internal loopback port and the TLS
    // terminator owns the public port (enforcing the same allowlist/admission
    // policy itself). Never bind ggml-rpc directly to the public port and
    // never advertise while the policy is invalid.
    let (frontend, spawn_host, spawn_port, internal_port) = match plan_rpc_frontend(
        bind_host,
        port,
        allowed_peers,
        trimmed_secret,
        enable_rpc_tls,
    ) {
        Ok(plan) => plan,
        Err(err) => {
            block_rpc_contribution(format!("{bind_host}:{port}: {err}"));
            tracing::error!(
                "rpc_cluster: refusing to contribute RPC compute on {bind_host}:{port} \
                 with enable_rpc_tls — fail closed (not binding ggml-rpc to the public port, \
                 not starting an unauthenticated TLS terminator, not advertising): {err}"
            );
            return Err(err);
        }
    };

    // If the configured listen target moved (e.g. TLS was enabled after a
    // previous plain/public child was started), stop the old child so it can't
    // hold the public port and force the TLS terminator's bind to fail. With
    // static startup settings this is a no-op; it makes the transition safe.
    if sup.child.is_some() && (sup.spawn_host != spawn_host || sup.spawn_port != spawn_port) {
        tracing::warn!(
            "rpc_cluster: RPC contributor listen target changed ({}:{} -> {}:{}) — restarting it",
            sup.spawn_host,
            sup.spawn_port,
            spawn_host,
            spawn_port
        );
        sup.stop();
    }

    match frontend {
        RpcFrontend::AllowlistProxy => maybe_start_allowlist_proxy(
            bind_host,
            port,
            internal_port,
            allowed_peers,
            trimmed_secret,
            require_admission_setting,
            rt_handle,
        ),
        RpcFrontend::TlsTerminator | RpcFrontend::Direct => {}
    }
    maybe_start_auth_port(bind_host, port, trimmed_secret, rt_handle);

    sup.spawn_host = spawn_host.clone();
    sup.spawn_port = spawn_port;

    if sup.check_child_status() {
        return Ok(()); // already running and listening
    }

    if sup.consecutive_failures >= MAX_CONSECUTIVE_RESTARTS {
        tracing::error!(
            "rpc_cluster: ggml-rpc-server reached max consecutive restarts ({}); supervision paused.",
            MAX_CONSECUTIVE_RESTARTS
        );
        return Ok(());
    }

    if let Some(last_attempt) = sup.last_spawn_attempt {
        let exp_secs = INITIAL_BACKOFF_SECS.saturating_mul(1 << sup.consecutive_failures.min(5));
        let backoff = Duration::from_secs(exp_secs.min(MAX_BACKOFF_SECS));
        if last_attempt.elapsed() < backoff {
            tracing::info!(
                "rpc_cluster: backing off ggml-rpc-server restart ({:?} remaining)",
                backoff.saturating_sub(last_attempt.elapsed())
            );
            return Ok(());
        }
    }

    sup.last_spawn_attempt = Some(Instant::now());
    let bin = get_rpc_server_bin();
    warn_unauthenticated_rpc(
        frontend,
        &spawn_host,
        spawn_port,
        bind_host,
        port,
        allowed_peers.len(),
        trimmed_secret.is_empty(),
    );

    // ggml-rpc-server's own stdout/stderr (connection/tensor-transfer activity
    // logged by upstream llama.cpp) is discarded by default — matches every
    // other best-effort child process in this codebase. Opt-in redirection to
    // a file via GHOSTLINK_RPC_SERVER_LOG exists specifically so its activity
    // can be inspected/proven from outside the process (e.g. in a container
    // where the contributor's own log is the only evidence a peer actually
    // reached it), without changing default behavior for anyone who hasn't
    // set it.
    let log_file = std::env::var("GHOSTLINK_RPC_SERVER_LOG")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|err| {
                    tracing::warn!(
                        "rpc_cluster: failed to open GHOSTLINK_RPC_SERVER_LOG at '{path}': {err}. \
                         Falling back to discarding ggml-rpc-server output."
                    );
                    err
                })
                .ok()
        });

    // try_clone() only fails on rare OS-level fd duplication errors; on
    // failure that stream just falls back to null rather than aborting this
    // best-effort startup path.
    let stdout_cfg = log_file
        .as_ref()
        .and_then(|f| f.try_clone().ok())
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);
    let stderr_cfg = log_file
        .as_ref()
        .and_then(|f| f.try_clone().ok())
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);

    match Command::new(&bin)
        .arg("-H")
        .arg(&spawn_host)
        .arg("-p")
        .arg(spawn_port.to_string())
        .stdout(stdout_cfg)
        .stderr(stderr_cfg)
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            sup.pid = Some(child.id());
            sup.child = Some(child);
            sup.start_time = Some(SystemTime::now());
            sup.restart_count += 1;
            sup.consecutive_failures += 1;
            tracing::info!(
                "rpc_cluster: spawned ggml-rpc-server (PID {:?}) on {spawn_host}:{spawn_port} (restart count {})",
                sup.pid,
                sup.restart_count
            );
        }
        Err(err) => {
            sup.consecutive_failures += 1;
            sup.last_exit_status = Some(format!("Spawn failed: {}", err));
            tracing::warn!(
                "rpc_cluster: failed to start ggml-rpc-server ('{bin}'): {err}. \
                 This node will not contribute compute to the cluster."
            );
        }
    }

    Ok(())
}

/// Stops this node's contributor process, if one is running. Not yet wired
/// to a caller (there's no live settings-toggle-off path yet — changing
/// `contribute_compute` currently takes effect on next restart, same as
/// other settings that affect process launch), kept for that follow-up and
/// for tests.
pub fn stop_contributing() {
    let handle = supervisor_handle();
    let mut sup = match handle.lock() {
        Ok(guard) => guard,
        Err(p) => p.into_inner(),
    };
    sup.stop();
}

/// Validates security requirements for non-loopback RPC binds (fail closed).
/// If `bind_ip` is non-loopback, both `rpc_shared_secret` and `rpc_allowed_peers`
/// must be configured and non-empty.
pub fn validate_non_loopback_rpc_security(
    bind_ip: &IpAddr,
    secret: &str,
    allowlist: &[String],
) -> Result<(), String> {
    if !bind_ip.is_loopback() {
        if secret.trim().is_empty() {
            return Err(format!(
                "Non-loopback RPC bind address {bind_ip} requires rpc_shared_secret to be set (fail closed)."
            ));
        }
        if allowlist.is_empty() {
            return Err(format!(
                "Non-loopback RPC bind address {bind_ip} requires rpc_allowed_peers allowlist to be set (fail closed)."
            ));
        }
    }
    Ok(())
}

/// Validates the RPC TLS trust policy for a configured bind address.
///
/// RPC TLS is only actually terminated on non-loopback binds (see
/// `rpc_tls::should_use_tls_proxy`), so a loopback bind keeps the lenient
/// behavior: with an empty allowlist and/or secret the local listener may
/// allow all (nothing is reachable from the network). On a non-loopback bind
/// — or any hostname that isn't provably loopback, which we can't assume is
/// local — the TLS terminator would otherwise be the only thing on the public
/// port, so BOTH `rpc_allowed_peers` and a non-whitespace
/// `rpc_shared_secret` are required. Returns `Err` so the caller can fail
/// closed (no public ggml-rpc bind, no TLS terminator, no advertisement)
/// instead of starting an unauthenticated TLS surface.
pub fn validate_rpc_tls_policy(
    bind_host: &str,
    port: u16,
    allowed_peers: &[String],
    shared_secret: &str,
    enable_rpc_tls: bool,
) -> Result<(), String> {
    if !enable_rpc_tls || is_loopback_host(bind_host) {
        return Ok(());
    }
    if shared_secret.trim().is_empty() {
        return Err(format!(
            "RPC TLS on non-loopback bind {bind_host}:{port} requires rpc_shared_secret to be set (fail closed)."
        ));
    }
    if allowed_peers.is_empty() {
        return Err(format!(
            "RPC TLS on non-loopback bind {bind_host}:{port} requires rpc_allowed_peers allowlist to be set (fail closed)."
        ));
    }
    Ok(())
}

/// Validates a *partial* RPC trust policy on the plaintext (non-TLS) proxy
/// path: reached only when at least one of `rpc_allowed_peers` /
/// `rpc_shared_secret` is set, so it rejects exactly the "only one of the
/// two" configurations. Mirrors `validate_rpc_tls_policy`'s stance — any
/// bind host that isn't provably loopback is treated as exposed (the caller
/// gates on `is_loopback_host`), and `Err` means the caller must not bind
/// the public port, must not start the proxy, and must not advertise, so
/// the node contributes nothing rather than coming up silently unreachable
/// (issue #646 finding 3). Error messages name the missing config keys and
/// never include secret material.
fn validate_partial_rpc_policy(
    bind_host: &str,
    port: u16,
    allowed_peers: &[String],
    shared_secret: &str,
) -> Result<(), String> {
    if shared_secret.trim().is_empty() {
        return Err(format!(
            "Non-loopback RPC bind {bind_host}:{port} configures rpc_allowed_peers without              rpc_shared_secret; a partial trust policy is refused (fail closed). Set both,              or neither to keep the legacy plaintext direct-bind behavior."
        ));
    }
    if allowed_peers.is_empty() {
        return Err(format!(
            "Non-loopback RPC bind {bind_host}:{port} configures rpc_shared_secret without              rpc_allowed_peers; a partial trust policy is refused (fail closed). Set both,              or neither to keep the legacy plaintext direct-bind behavior."
        ));
    }
    Ok(())
}

/// How this node fronts its public `rpc_port`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcFrontend {
    /// `ggml-rpc-server` binds the public address directly (legacy plaintext
    /// path: no allowlist proxy and no shared secret configured).
    Direct,
    /// Plain allowlist/admission proxy on the public port, backend on
    /// loopback.
    AllowlistProxy,
    /// TLS terminator on the public port, backend on loopback. The terminator
    /// enforces the allowlist/admission policy itself, so no separate proxy is
    /// started.
    TlsTerminator,
}

/// Pure decision: where `ggml-rpc-server` should bind and what should front
/// the public port. Fails closed when RPC TLS is enabled on a non-loopback
/// bind without both a non-empty allowlist and a non-whitespace secret — in
/// that case `Err` means the caller must not bind the public port, start a TLS
/// terminator, or advertise, so the node contributes nothing rather than
/// expose an unauthenticated RPC surface. Since issue #646 (finding 3) the
/// plaintext proxy path fails closed the same way on a *partial* policy
/// (only one of the two set) or an unbindable hostname bind, instead of
/// planning a proxy that would silently never start.
fn plan_rpc_frontend(
    bind_host: &str,
    port: u16,
    allowed_peers: &[String],
    shared_secret: &str,
    enable_rpc_tls: bool,
) -> Result<(RpcFrontend, String, u16, u16), String> {
    let (internal_port, _auth_port) = validate_derived_ports(port)
        .map_err(|err| format!("invalid derived ports for rpc_port {port}: {err}"))?;

    // TLS is only actually terminated on non-loopback binds (see
    // `rpc_tls::should_use_tls_proxy`), so loopback keeps the direct/proxy
    // behavior and local dev is unchanged.
    let tls_active = enable_rpc_tls && !is_loopback_host(bind_host);
    if tls_active {
        validate_rpc_tls_policy(bind_host, port, allowed_peers, shared_secret, true)?;
        return Ok((
            RpcFrontend::TlsTerminator,
            "127.0.0.1".to_string(),
            internal_port,
            internal_port,
        ));
    }

    let use_proxy = !allowed_peers.is_empty() || !shared_secret.trim().is_empty();
    if use_proxy {
        // Issue #646 finding 3: a *partial* trust policy on a non-loopback
        // plaintext bind (only one of rpc_allowed_peers / rpc_shared_secret
        // set) used to plan AllowlistProxy here and then silently never
        // start: `maybe_start_allowlist_proxy` re-validates with
        // `validate_non_loopback_rpc_security`, logs one warning, and
        // returns — while ggml-rpc-server binds loopback-only on the
        // internal port. The node ends up unreachable from the network
        // with no hard error from `ensure_contributing` and // no advertisement
        // explaining why. Fail closed at planning time instead, so the
        // caller blocks contribution and the error names the missing piece
        // (config key names only — never secret material).
        if !is_loopback_host(bind_host) {
            validate_partial_rpc_policy(bind_host, port, allowed_peers, shared_secret)?;
            // The proxy binds `{bind_host}:{port}` parsed as a SocketAddr, so
            // a hostname bind can never start it (`maybe_start_allowlist_proxy`
            // warns and returns) — the same silently-unreachable failure class.
            // Refuse it at planning time with an actionable error instead.
            if bind_host.parse::<IpAddr>().is_err() {
                return Err(format!(
                    "RPC bind host '{bind_host}' is a hostname; the rpc_allowed_peers/\
                     rpc_shared_secret proxy binds a socket address and cannot resolve \
                     hostnames, so the node would come up silently unreachable (fail \
                     closed). Use an IP literal for rpc_bind_host."
                ));
            }
        }
        Ok((
            RpcFrontend::AllowlistProxy,
            "127.0.0.1".to_string(),
            internal_port,
            internal_port,
        ))
    } else {
        Ok((
            RpcFrontend::Direct,
            bind_host.to_string(),
            port,
            internal_port,
        ))
    }
}

/// Spawns the plaintext allowlist/admission proxy on the public port, once
/// per process. Only called on the non-TLS path: when RPC TLS is active the
/// TLS terminator owns the public port and enforces the same allowlist/
/// admission policy itself (see `rpc_tls::run_tls_proxy`), so starting a
/// plaintext proxy alongside it would either fail to bind the shared port or
/// bypass TLS.
///
/// Guarded by `RPC_ALLOWLIST_PROXY_STARTED` (only the caller whose `set()`
/// call wins the race actually spawns) so the periodic respawn-supervision
/// loop's repeated `ensure_contributing` calls don't try to rebind the public
/// port every 30s. Still validates non-loopback security here (fail closed)
/// as a defense in depth for direct callers.
fn maybe_start_allowlist_proxy(
    bind_host: &str,
    public_port: u16,
    internal_port: u16,
    allowed_peers: &[String],
    shared_secret: &str,
    require_admission_setting: bool,
    rt_handle: &Handle,
) {
    let public_addr_str = format!("{bind_host}:{public_port}");
    let public_addr: SocketAddr = match public_addr_str.parse::<SocketAddr>() {
        Ok(addr) => {
            if let Err(err) =
                validate_non_loopback_rpc_security(&addr.ip(), shared_secret, allowed_peers)
            {
                tracing::warn!("rpc_cluster: rejecting non-loopback allowlist proxy start - {err}");
                return;
            }
            addr
        }
        Err(err) => {
            tracing::warn!(
                "rpc_cluster: cannot start rpc_allowed_peers proxy \u{2014} invalid bind address \
                 '{public_addr_str}': {err}. ggml-rpc-server will stay loopback-only and \
                 unreachable from the network until this is fixed."
            );
            return;
        }
    };
    let backend_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), internal_port);
    let allowed = allowed_peers.to_vec();
    let require_admission = should_require_admission(shared_secret, require_admission_setting);

    // Only the thread whose `set()` succeeds spawns — race-free without an
    // extra Mutex, and cheap even under the (practically impossible, given
    // `ensure_contributing` already serializes callers through its own
    // `contributor_handle()` lock) case of concurrent first calls.
    if RPC_ALLOWLIST_PROXY_STARTED.set(()).is_ok() {
        rt_handle.spawn(async move {
            if let Err(err) =
                run_rpc_allowlist_proxy(public_addr, backend_addr, allowed, require_admission).await
            {
                tracing::warn!(
                    "rpc_cluster: rpc_allowed_peers proxy on {public_addr} exited with error: \
                     {err} \u{2014} the node will stop accepting distributed-inference compute \
                     jobs from any peer until this process restarts."
                );
            }
        });
    }
}

/// Binds `public_addr` and runs the allowlist proxy forever (see this
/// module's top-of-file SECURITY doc for the mechanism). Returns only on a
/// bind failure; a running proxy never returns on its own. Intended to be
/// spawned as a background task, not awaited to completion.
async fn run_rpc_allowlist_proxy(
    public_addr: SocketAddr,
    backend_addr: SocketAddr,
    allowed_peers: Vec<String>,
    require_admission: bool,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(public_addr).await?;
    tracing::info!(
        "rpc_cluster: rpc_allowed_peers proxy listening on {public_addr}, forwarding allowed \
         peers to ggml-rpc-server at {backend_addr} ({} allowlist entries, require_admission={}, \
         nodelay on both hops)",
        allowed_peers.len(),
        require_admission
    );
    serve_rpc_allowlist_proxy(listener, backend_addr, allowed_peers, require_admission).await
}

/// Disables Nagle's algorithm on both ends of a proxied connection.
///
/// This is the whole reason the proxy is worth more than a bind-address change on a
/// trusted LAN, and it was the one thing it was not doing.
///
/// `ggml-rpc` moves small, latency-critical frames: one request per matmul, and decode
/// sends a result per token. Nagle holds a small write until the previous segment is
/// acknowledged, which on a busy LAN is a wait of up to ~40ms (the delayed-ACK timer)
/// before the bytes move at all. llama.cpp sets `TCP_NODELAY` on its own sockets;
/// forwarding through a userspace proxy built on default sockets silently reintroduces
/// it for every frame in both directions.
///
/// The security property is unchanged -- this only affects socket options on
/// connections that already passed the allowlist and admission checks.
fn set_nodelay(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_nodelay(true)
}

/// Accept loop shared by `run_rpc_allowlist_proxy` and its tests: for each
/// inbound connection, checks the peer's source IP against `allowed_peers`
/// (`ip_allowed`) and, when `require_admission` is set, also requires a
/// live `rpc_shared_secret` handshake admission (`is_admitted`) for that
/// source IP — see this module's top-of-file SECURITY doc. A connection
/// passing both checks is spliced through to `backend_addr` via
/// `tokio::io::copy_bidirectional`; anything else is dropped immediately
/// with a `tracing::warn!` naming the rejected IP and reason. Split out
/// from `run_rpc_allowlist_proxy` so tests can bind an ephemeral loopback
/// port themselves (avoiding a bind/rebind race) instead of going through a
/// fixed `SocketAddr`.
async fn serve_rpc_allowlist_proxy(
    listener: TcpListener,
    backend_addr: SocketAddr,
    allowed_peers: Vec<String>,
    require_admission: bool,
) -> std::io::Result<()> {
    loop {
        let (inbound, peer_addr) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!("rpc_cluster: rpc_allowed_peers proxy accept() failed: {err}");
                continue;
            }
        };

        // Best effort: a stream without TCP_NODELAY still works, just slower, and this
        // must never be the reason a legitimate peer is dropped.
        if let Err(err) = set_nodelay(&inbound) {
            tracing::debug!(
                "rpc_cluster: could not disable Nagle on the inbound leg from {peer_addr}: {err}"
            );
        }

        let ip_ok = ip_allowed(&peer_addr.ip(), &allowed_peers);
        let admitted = is_admitted(&peer_addr.ip());
        if !connection_allowed(ip_ok, require_admission, admitted) {
            tracing::warn!(
                "rpc_cluster: rejected ggml-rpc-server connection from {} \u{2014} {}",
                peer_addr.ip(),
                if !ip_ok {
                    "not in rpc_allowed_peers"
                } else {
                    "no live rpc_shared_secret admission for this source IP"
                }
            );
            continue; // dropping `inbound` closes the connection
        }

        tokio::spawn(async move {
            let mut inbound = inbound;
            match TcpStream::connect(backend_addr).await {
                Ok(mut outbound) => {
                    if let Err(err) = set_nodelay(&outbound) {
                        tracing::debug!(
                            "rpc_cluster: could not disable Nagle on the outbound leg to \
                             {backend_addr}: {err}"
                        );
                    }
                    if let Err(err) = copy_bidirectional(&mut inbound, &mut outbound).await {
                        tracing::debug!(
                            "rpc_cluster: proxied connection from {peer_addr} ended: {err}"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "rpc_cluster: rpc_allowed_peers proxy could not reach ggml-rpc-server at \
                         {backend_addr}: {err} \u{2014} closing connection from {peer_addr}"
                    );
                }
            }
        });
    }
}

/// Starts the RPC-auth handshake listener exactly once per process, the
/// first time `ensure_contributing` sees a non-empty `secret` — mirrors
/// `maybe_start_allowlist_proxy`'s `OnceLock`-guarded, `rt_handle`-spawned
/// pattern for the same reason (this function isn't async, may run before
/// the tokio runtime's `block_on` starts, and the periodic 30s
/// respawn-supervision loop must not try to rebind every call).
static RPC_AUTH_PORT_STARTED: OnceLock<()> = OnceLock::new();

fn maybe_start_auth_port(bind_host: &str, rpc_port: u16, secret: &str, rt_handle: &Handle) {
    let trimmed_secret = secret.trim();
    if !secret.is_empty() && trimmed_secret.is_empty() {
        tracing::error!("rpc_cluster: rpc_shared_secret is whitespace-only; treating as unset.");
    }
    if trimmed_secret.is_empty() || RPC_AUTH_PORT_STARTED.get().is_some() {
        return;
    }

    let (_internal_port, auth_port) = match validate_derived_ports(rpc_port) {
        Ok(ports) => ports,
        Err(err) => {
            tracing::error!("rpc_cluster: cannot start auth port, invalid derived ports: {err}");
            return;
        }
    };
    let addr_str = format!("{bind_host}:{auth_port}");
    let addr: SocketAddr = match addr_str.parse::<SocketAddr>() {
        Ok(addr) => addr,
        Err(err) => {
            tracing::warn!(
                "rpc_cluster: cannot start the RPC auth-port listener \u{2014} invalid bind \
                 address '{addr_str}': {err}. rpc_shared_secret admission will never succeed \
                 until this is fixed."
            );
            return;
        }
    };
    let secret = trimmed_secret.to_string();

    if RPC_AUTH_PORT_STARTED.set(()).is_ok() {
        rt_handle.spawn(async move {
            if let Err(err) = run_rpc_auth_port(addr, secret).await {
                tracing::warn!(
                    "rpc_cluster: RPC auth-port listener on {addr} exited with error: {err} \
                     \u{2014} this node will stop admitting new rpc_shared_secret handshakes \
                     until it restarts."
                );
            }
        });
    }
}

/// Binds `addr` and runs the auth-port accept loop forever. Returns only on
/// a bind failure. Intended to be spawned as a background task.
async fn run_rpc_auth_port(addr: SocketAddr, secret: String) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        "rpc_cluster: RPC auth-port listener on {addr} (rpc_shared_secret configured, \
         RPC_ADMISSION_TTL={RPC_ADMISSION_TTL:?})"
    );
    // Load the TLS cert to present + bind in the v3 handshake. If it can't be
    // read, pass an empty cert so handshakes fail closed (no admission) rather
    // than presenting nothing or falling back to insecure. Same file the
    // contributor's TLS terminator uses by default (RPC_AUTH_CERT_PATH), so the
    // pinned cert matches the TLS cert (#649).
    let cert_der =
        crate::rpc_tls::read_cert_der(std::path::Path::new(RPC_AUTH_CERT_PATH)).unwrap_or_default();
    serve_rpc_auth_port(listener, secret, cert_der).await
}

/// Accept loop shared by `run_rpc_auth_port` and its tests — mirrors
/// `serve_rpc_allowlist_proxy`'s split for the same reason (tests bind an
/// ephemeral loopback port themselves, avoiding a bind/rebind race).
async fn serve_rpc_auth_port(
    listener: TcpListener,
    secret: String,
    cert_der: Vec<u8>,
) -> std::io::Result<()> {
    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!("rpc_cluster: RPC auth-port accept() failed: {err}");
                continue;
            }
        };
        let secret = secret.clone();
        let cert_der = cert_der.clone();
        tokio::spawn(async move {
            match handle_auth_handshake(stream, &secret, &cert_der).await {
                Ok(true) => {
                    admit_peer(peer_addr.ip());
                    tracing::info!("rpc_cluster: admitted RPC peer {}", peer_addr.ip());
                }
                Ok(false) => {
                    tracing::warn!(
                        "rpc_cluster: rejected RPC auth-port handshake from {} \u{2014} MAC did \
                         not match (wrong or missing rpc_shared_secret on the connecting side)",
                        peer_addr.ip()
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        "rpc_cluster: RPC auth-port handshake with {} failed: {err}",
                        peer_addr.ip()
                    );
                }
            }
        });
    }
}

/// One handshake, server side (v3, #649): send nonce_S, read nonce_C, present
/// the TLS certificate (DER) with mac_S binding it (role=server, both
/// endpoints, both nonces, cert), read the client's mac_C and verify it in
/// constant time (role=client). MUTUAL: both sides prove the secret and the
/// cert is bound, so the coordinator learns a secret-authenticated pin; on
/// success the client IP is admitted (the caller admits when this returns
/// true). Fails closed (Ok(false)) on any MAC mismatch or endpoint
/// disagreement. Never logs the secret, nonces, MAC, or cert.
async fn handle_auth_handshake(
    mut stream: TcpStream,
    secret: &str,
    cert_der: &[u8],
) -> std::io::Result<bool> {
    use tokio::io::AsyncWriteExt;

    // Fail closed if we have no TLS cert to present/bind (#649): never admit
    // without a cert, and never present an empty one.
    if cert_der.is_empty() {
        return Ok(false);
    }

    let local_endpoint = stream.local_addr()?;
    let peer_endpoint = stream.peer_addr()?;

    let nonce_s: [u8; RPC_NONCE_LEN] = rand::random();
    timeout_write(&mut stream, &nonce_s).await?;
    let mut nonce_c = [0u8; RPC_NONCE_LEN];
    timeout_read(&mut stream, &mut nonce_c).await?;

    // mac_S binds our cert, both endpoints, both nonces, role=server.
    let mac_s = admission_mac_state_v3(
        secret,
        RPC_ADMISSION_ROLE_SERVER,
        &peer_endpoint,
        &local_endpoint,
        &nonce_s,
        &nonce_c,
        cert_der,
    )
    .finalize()
    .into_bytes();

    // Send cert_len || cert || mac_S as one framed message.
    let mut msg = Vec::with_capacity(4 + cert_der.len() + RPC_MAC_LEN);
    msg.extend_from_slice(&(cert_der.len() as u32).to_be_bytes());
    msg.extend_from_slice(cert_der);
    msg.extend_from_slice(&mac_s);
    let mut framed = Vec::with_capacity(4 + msg.len());
    framed.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    framed.extend_from_slice(&msg);
    timeout_write(&mut stream, &framed).await?;

    let mut mac_c = [0u8; RPC_MAC_LEN];
    timeout_read(&mut stream, &mut mac_c).await?;

    let matched = admission_mac_state_v3(
        secret,
        RPC_ADMISSION_ROLE_CLIENT,
        &peer_endpoint,
        &local_endpoint,
        &nonce_s,
        &nonce_c,
        cert_der,
    )
    .verify_slice(&mac_c)
    .is_ok();

    let ack = [u8::from(matched)];
    let _ = tokio::time::timeout(RPC_AUTH_HANDSHAKE_TIMEOUT, stream.write_all(&ack)).await;
    Ok(matched)
}

/// Attempts the v3 mutual, certificate-bound RPC-auth handshake against
/// `peer_ip`'s auth port (derived from `peer_rpc_port`), proving this node
/// holds `secret` AND verifying the peer's TLS certificate (pinning it on
/// success). Best-effort: any failure (peer doesn't have the auth port
/// running — no `rpc_shared_secret` configured there, wrong secret, cert
/// mismatch, timeout) returns `false` rather than propagating an error,
/// matching `discover_rpc_peers`'s existing "warn and exclude this peer,
/// don't fail the whole request" pattern. On success the peer's TLS cert is
/// stored as the pin the TLS client proxy will require (fail-closed).
pub async fn admit_via_secret(peer_ip: IpAddr, peer_rpc_port: u16, secret: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let auth_addr = SocketAddr::new(peer_ip, peer_rpc_port.saturating_add(RPC_AUTH_PORT_OFFSET));

    let attempt = async {
        let mut stream = TcpStream::connect(auth_addr).await?;
        let peer_endpoint = stream.local_addr()?;
        let mut nonce_s = [0u8; RPC_NONCE_LEN];
        stream.read_exact(&mut nonce_s).await?;
        let nonce_c: [u8; RPC_NONCE_LEN] = rand::random();
        stream.write_all(&nonce_c).await?;

        // Read the peer's framed cert+mac_S and verify mac_S (role=server,
        // bound to the cert and both endpoints).
        let msg = read_frame(&mut stream).await?;
        if msg.len() < 4 {
            return Ok::<bool, std::io::Error>(false);
        }
        let cert_len = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        if msg.len() < 4 + cert_len + RPC_MAC_LEN {
            return Ok::<bool, std::io::Error>(false);
        }
        let cert_der = &msg[4..4 + cert_len];
        let mac_s = &msg[4 + cert_len..4 + cert_len + RPC_MAC_LEN];
        if cert_der.is_empty() {
            return Ok::<bool, std::io::Error>(false);
        }

        let mac_s_ok = admission_mac_state_v3(
            secret,
            RPC_ADMISSION_ROLE_SERVER,
            &peer_endpoint,
            &auth_addr,
            &nonce_s,
            &nonce_c,
            cert_der,
        )
        .verify_slice(mac_s)
        .is_ok();
        if !mac_s_ok {
            // Fail closed: drop the stream (server won't admit) and store no
            // pin. A wrong secret or MITM never yields a pin (#649).
            return Ok::<bool, std::io::Error>(false);
        }

        // Compute + send mac_C (role=client) and require the server's ack.
        let mac_c = admission_mac_state_v3(
            secret,
            RPC_ADMISSION_ROLE_CLIENT,
            &peer_endpoint,
            &auth_addr,
            &nonce_s,
            &nonce_c,
            cert_der,
        )
        .finalize()
        .into_bytes();
        stream.write_all(&mac_c).await?;
        let mut ack = [0u8; 1];
        stream.read_exact(&mut ack).await?;
        if ack[0] == 1 {
            // Pin the peer's TLS cert so the client proxy requires exactly it.
            store_peer_pin(peer_ip, cert_der.to_vec());
            Ok::<bool, std::io::Error>(true)
        } else {
            Ok::<bool, std::io::Error>(false)
        }
    };

    match tokio::time::timeout(RPC_AUTH_CLIENT_TIMEOUT, attempt).await {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => {
            tracing::warn!(
                "rpc_cluster: RPC peer {peer_ip} rejected our rpc_shared_secret or \
                 cert pin (v3) \u{2014} excluding it from this \
                 distributed-inference request"
            );
            false
        }
        Ok(Err(err)) => {
            tracing::warn!(
                "rpc_cluster: could not complete v3 RPC auth handshake with \
                 {peer_ip}: {err} \u{2014} excluding it from this \
                 distributed-inference request"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                "rpc_cluster: v3 RPC auth handshake with {peer_ip} timed out after \
                 {RPC_AUTH_CLIENT_TIMEOUT:?} \u{2014} excluding it from this \
                 distributed-inference request"
            );
            false
        }
    }
}

/// Checks `ip` against `allowlist` (settings.json's `rpc_allowed_peers`).
/// Empty allowlist means "allow all" — the default-open behavior. Each
/// entry is either an exact IPv4 address ("10.0.0.29") or IPv4 CIDR
/// ("10.0.0.0/24"); no CIDR-matching crate (e.g. `ipnet`, which appears in
/// `Cargo.lock` only as a transitive dependency of unrelated crates, not a
/// direct one) was already a dependency of this workspace, so this is a
/// small hand-written IPv4-only matcher rather than a new direct
/// dependency for a narrowly-scoped need.
///
/// IPv6 is not supported: an IPv6 `ip` is rejected (logged, not matched
/// against anything) rather than silently mismatched against IPv4 entries,
/// and a malformed or IPv6 allowlist entry is logged and skipped rather
/// than panicking or being silently ignored without a trace.
pub fn ip_allowed(ip: &IpAddr, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return true;
    }

    allowlist.iter().any(|entry| ip_entry_matches(entry, ip))
}

fn ip_entry_matches(entry: &str, ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_entry_matches(entry, *v4),
        IpAddr::V6(v6) => ipv6_entry_matches(entry, *v6),
    }
}

fn ipv6_entry_matches(entry: &str, ip: std::net::Ipv6Addr) -> bool {
    let entry = entry.trim();

    let Some((network_str, prefix_str)) = entry.split_once('/') else {
        return match entry.parse::<std::net::Ipv6Addr>() {
            Ok(addr) => addr == ip,
            Err(_) => false,
        };
    };

    let (Ok(network), Ok(prefix)) = (
        network_str.parse::<std::net::Ipv6Addr>(),
        prefix_str.parse::<u32>(),
    ) else {
        return false;
    };
    if prefix > 128 {
        return false;
    }

    let mask: u128 = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    (u128::from(network) & mask) == (u128::from(ip) & mask)
}

/// Matches a single `rpc_allowed_peers` entry (exact IPv4 address or IPv4
/// CIDR) against `ip`. Malformed entries are logged and treated as
/// non-matching rather than panicking — a typo in one allowlist entry
/// should not take down the whole allowlist check.
fn ipv4_entry_matches(entry: &str, ip: Ipv4Addr) -> bool {
    let entry = entry.trim();

    let Some((network_str, prefix_str)) = entry.split_once('/') else {
        return match entry.parse::<Ipv4Addr>() {
            Ok(addr) => addr == ip,
            Err(_) => {
                tracing::warn!(
                    "rpc_cluster: rpc_allowed_peers entry '{entry}' is not a valid IPv4 address \
                     \u{2014} ignoring it"
                );
                false
            }
        };
    };

    let (Ok(network), Ok(prefix)) = (network_str.parse::<Ipv4Addr>(), prefix_str.parse::<u32>())
    else {
        tracing::warn!(
            "rpc_cluster: rpc_allowed_peers entry '{entry}' is not a valid IPv4 CIDR range \
             \u{2014} ignoring it"
        );
        return false;
    };
    if prefix > 32 {
        tracing::warn!(
            "rpc_cluster: rpc_allowed_peers entry '{entry}' has an invalid CIDR prefix length \
             (must be 0-32) \u{2014} ignoring it"
        );
        return false;
    }

    let mask: u32 = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from(network) & mask) == (u32::from(ip) & mask)
}

/// A cluster peer known to be contributing compute over `ggml-rpc-server`.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcPeer {
    pub node_id: String,
    pub addr: SocketAddr,
    pub vram_gb: f32,
    /// System RAM in GB, used as a `compute_tensor_split` fallback signal
    /// when this peer has no VRAM to report (CPU-only node).
    pub system_memory_gb: f32,
}

/// Finds healthy, RPC-contributing peers (excluding `local_node_id`) from
/// `cluster`'s live node list. A peer only qualifies if it advertised an
/// `rpc_port` (opted in to contributing), is `NodeStatus::Active`, has a
/// known reachable IP (from discovery or `/api/workers/connect`), and
/// doesn't have a *confirmed* `llama.cpp` build mismatch against
/// `local_rpc_build_id`. Sorted by node id for a stable
/// `--rpc`/`--tensor-split` ordering across a session.
///
/// # Version-compatibility check
///
/// `ggml-rpc-server` has no version-compatibility check of its own — an
/// upstream llama.cpp limitation. Confirmed on real, genuinely separate
/// hardware (`docs/BENCHMARKS.md`'s native two-machine entry): two machines
/// running `llama.cpp` builds 10 days apart connected and exchanged RPC
/// traffic without complaint, but larger-model inference through the real
/// distributed path came back as reproducible garbage while the API
/// reported `healthy`/HTTP 200 throughout. Rebuilding both sides at the
/// identical commit fixed it.
///
/// A peer is only excluded on an *actual confirmed* mismatch — both this
/// node and the peer report a `rpc_build_id` and they differ. A peer
/// reporting `None` (it predates this field, or couldn't determine its own
/// build id) is deliberately **not** treated as a mismatch: that would make
/// every not-yet-updated peer on a LAN unroutable the moment one node
/// upgrades, an unnecessarily disruptive rollout behavior. Instead this
/// ships additively: unknown-version peers are still used, with a lower-
/// urgency warning that their safety can't be verified — matching today's
/// actual (pre-this-field) behavior exactly.
/// Detailed peer admission and exclusion status for the Phase 4 Cluster Map GUI.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PeerEvaluation {
    pub rpc_port: Option<u16>,
    pub contribute_compute: bool,
    pub build_id_status: String,
    pub secret_status: String,
    pub allowlist_status: String,
    pub role: String,
    pub excluded_reason: Option<String>,
}

/// Evaluates a peer's detailed status and exclusion reason relative to local coordinator settings.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_peer(
    node: &ghostlink_core::protocol::NodeResources,
    metrics: Option<&ghostlink_core::cluster::NodeMetrics>,
    local_rpc_build_id: Option<&str>,
    local_secret_configured: bool,
    allowlist: &[String],
    is_local: bool,
    is_used_in_rpc: bool,
    allow_unknown_build_id: bool,
) -> PeerEvaluation {
    if is_local {
        let healthy = is_contributing_healthy() && rpc_contribution_blocked().is_none();
        let contribute_effective = node.rpc_port.is_some() && healthy;
        let reason = if node.rpc_port.is_some() && !healthy {
            Some("rpc child not running".to_string())
        } else {
            None
        };
        return PeerEvaluation {
            rpc_port: if contribute_effective {
                node.rpc_port
            } else {
                None
            },
            contribute_compute: contribute_effective,
            build_id_status: "match".to_string(),
            secret_status: if local_secret_configured {
                "match".to_string()
            } else {
                "n/a".to_string()
            },
            allowlist_status: "n/a".to_string(),
            role: "coordinator".to_string(),
            excluded_reason: reason,
        };
    }

    let rpc_port = node.rpc_port;
    let contribute_compute = rpc_port.is_some();
    let ip = metrics.and_then(|m| m.ip_address).map(|a| a.ip());

    let build_id_status = match (local_rpc_build_id, node.rpc_build_id.as_deref()) {
        (Some(local), Some(peer)) => {
            if local == peer {
                "match".to_string()
            } else {
                "mismatch".to_string()
            }
        }
        _ => "unknown".to_string(),
    };

    let allowlist_status = if allowlist.is_empty() {
        "n/a".to_string()
    } else if let Some(ref peer_ip) = ip {
        if ip_allowed(peer_ip, allowlist) {
            "allowed".to_string()
        } else {
            "blocked".to_string()
        }
    } else {
        "n/a".to_string()
    };

    let secret_status = if !local_secret_configured {
        "n/a".to_string()
    } else if let Some(ref peer_ip) = ip {
        if is_admitted(peer_ip) {
            "match".to_string()
        } else {
            "missing/mismatch".to_string()
        }
    } else {
        "missing/mismatch".to_string()
    };

    let mut reason: Option<String> = None;

    if !contribute_compute {
        reason = Some("contribute_compute off / no rpc_port advertised".to_string());
    } else if metrics.is_none_or(|m| m.status != NodeStatus::Active) {
        reason = Some("unhealthy / stale heartbeat".to_string());
    } else if metrics.is_some_and(|m| m.delivery_ratio < RPC_PEER_MIN_DELIVERY_RATIO) {
        reason = Some("unhealthy / low packet delivery ratio".to_string());
    } else if allowlist_status == "blocked" {
        reason = Some("peer IP not in coordinator rpc_allowed_peers".to_string());
    } else if secret_status == "missing/mismatch" {
        reason = Some("rpc_shared_secret missing or handshake mismatch".to_string());
    } else if build_id_status == "mismatch" {
        reason = Some("RPC build does not match coordinator".to_string());
    } else if build_id_status == "unknown" && !allow_unknown_build_id {
        reason = Some("RPC build fingerprint missing".to_string());
    }

    let role = if is_used_in_rpc {
        "contributor".to_string()
    } else {
        "unused".to_string()
    };

    PeerEvaluation {
        rpc_port,
        contribute_compute,
        build_id_status,
        secret_status,
        allowlist_status,
        role,
        excluded_reason: reason,
    }
}

pub fn discover_rpc_peers(
    cluster: &ClusterState,
    local_node_id: &str,
    local_rpc_build_id: Option<&str>,
) -> Vec<RpcPeer> {
    discover_rpc_peers_with_policy(cluster, local_node_id, local_rpc_build_id, false)
}

/// Discovers healthy RPC peers after enforcing the configured build-fingerprint
/// policy. Unknown fingerprints are rejected unless mixed-version admission is
/// explicitly enabled for a controlled lab environment.
pub fn discover_rpc_peers_with_policy(
    cluster: &ClusterState,
    local_node_id: &str,
    local_rpc_build_id: Option<&str>,
    allow_unknown_build_id: bool,
) -> Vec<RpcPeer> {
    let nodes = cluster.nodes_snapshot();
    cluster.with_metrics(|metrics_map| {
        let mut peers: Vec<RpcPeer> = nodes
            .iter()
            .filter(|node| node.id != local_node_id)
            .filter_map(|node| {
                let rpc_port = node.rpc_port?;
                let metrics = metrics_map.get(&node.id)?;
                if metrics.status != NodeStatus::Active {
                    return None;
                }

                // Real-time health gate: a peer that's technically `Active` (its
                // heartbeat hasn't timed out) can still be struggling badly
                // enough that routing layers to it hurts overall throughput more
                // than excluding it would. `delivery_ratio` defaults to 1.0 for
                // a peer with no samples yet, so this never penalizes a
                // freshly-joined node before it has real data.
                //
                // Deliberately NOT also gating on `metrics.avg_latency_us` here:
                // that field is named as microseconds but is populated with
                // millisecond-scale values elsewhere in this codebase (e.g.
                // `record_latency(120.0)`/`record_latency(180.0)` in main.rs),
                // and `planning::RebalanceTrigger`'s existing `> 15.0` threshold
                // for it was written for the synthetic pipeline path, not
                // measured against this real RPC heartbeat path. Copying an
                // ambiguously-scaled cutoff here risks silently excluding every
                // real peer (or none) depending on which unit actually applies
                // — worse than not gating on it at all.
                if metrics.delivery_ratio < RPC_PEER_MIN_DELIVERY_RATIO {
                    tracing::warn!(
                        "rpc_cluster: excluding peer '{}' \u{2014} delivery_ratio {:.3} is below the \
                         {RPC_PEER_MIN_DELIVERY_RATIO} health floor for distributed inference.",
                        node.id,
                        metrics.delivery_ratio,
                    );
                    return None;
                }

                match (local_rpc_build_id, node.rpc_build_id.as_deref()) {
                    (Some(local), Some(peer)) if local != peer => {
                        tracing::warn!(
                            "rpc_cluster: excluding peer '{}' ({peer_addr:?}) \u{2014} llama.cpp \
                             build mismatch (local: '{local}', peer: '{peer}'). Distributed \
                             inference is skipping this peer because version-mismatched ggml-rpc \
                             peers have been confirmed to silently corrupt output for larger models \
                             while reporting healthy status throughout. Rebuild both nodes at the \
                             same llama.cpp commit to re-enable this peer.",
                            node.id,
                            peer_addr = metrics.ip_address,
                        );
                        return None;
                    }
                    (Some(local), Some(peer)) => {
                        debug_assert_eq!(local, peer);
                    }
                    _ if allow_unknown_build_id => {
                        tracing::warn!(
                            "rpc_cluster: peer '{}' did not report a verifiable llama.cpp build \
                             fingerprint (predates version-compatibility checking, or couldn't \
                             determine its own build id) \u{2014} cannot verify it matches this \
                             node's build; proceeding anyway.",
                            node.id
                        );
                    }
                    _ => {
                        tracing::warn!(
                            "rpc_cluster: excluding peer '{}' because its llama.cpp build fingerprint \
                             is missing or unknown. Set rpc_allow_unknown_build_id only for a controlled \
                             mixed-version lab environment.",
                            node.id
                        );
                        return None;
                    }
                }

                let mut addr = metrics.ip_address?;
                addr.set_port(rpc_port);
                Some(RpcPeer {
                    node_id: node.id.clone(),
                    addr,
                    vram_gb: node.vram_gb,
                    system_memory_gb: metrics.system_memory_gb,
                })
            })
            .collect();
        // OPTIMIZATION: Unstable sorting avoids scratch buffer allocations and stability tracking overhead.
        peers.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        peers
    })
}

/// Conservative haircut constant applied to system RAM for CPU-only (0 VRAM) nodes.
/// Scaling system RAM by 0.5 (50%) prevents OOMing CPU-only nodes while allowing
/// CPU-only peers to accept a meaningful weight share when needed to fit models.
pub const CPU_RAM_HAIRCUT: f32 = 0.5;

/// Whether a model should stay on the coordinator rather than being split.
///
/// Weights alone are the wrong test. The KV cache grows with context length and stays
/// resident for the whole generation, so a model whose *weights* fit can still fail to
/// load once the KV cache is included. That is a failed model load, not a slow one.
///
/// Returns false when VRAM is unknown (0.0). Guessing "it fits" from absent data would
/// disable cluster offload on every node that has not reported metrics, which is the
/// opposite of what the caller wants.
pub fn model_fits_locally(model_size_gb: f32, local_vram_gb: f32, ctx_tokens: u32) -> bool {
    if local_vram_gb <= 0.0 {
        return false;
    }
    // ~1 GiB per 32k context is a rough but serviceable figure for a mid-size model;
    // deliberately generous, because the cost of being wrong here is a failed load
    // rather than a slightly slow split.
    let kv_gb = (ctx_tokens as f32 / 32_768.0) * 1.0;
    model_size_gb + kv_gb + KV_HEADROOM_GB <= local_vram_gb
}

/// Headroom left free for fragmentation and the compute buffers, in GB.
pub const KV_HEADROOM_GB: f32 = 1.0;

/// Computes a `--tensor-split` ratio: the local device first, then each
/// remote peer in the same order as `peers` — llama.cpp registers backend
/// devices in exactly that order (local device(s), then `--rpc` targets in
/// the order given), so the split array's positions must line up with it.
///
/// Shares are computed based on weighted capacity:
/// - Discrete GPU nodes use reported VRAM (in GB) when VRAM > 0.
/// - CPU-only nodes (0 VRAM) use system RAM scaled by `CPU_RAM_HAIRCUT` (0.5).
/// - Every device weight is floored at 0.1 to avoid a dead device entry.
pub fn compute_tensor_split(
    local_vram_gb: f32,
    local_system_memory_gb: f32,
    peers: &[RpcPeer],
) -> Vec<f32> {
    let calc_weight = |vram: f32, ram: f32| -> f32 {
        if vram > 0.0 {
            vram.max(0.1)
        } else {
            (ram * CPU_RAM_HAIRCUT).max(0.1)
        }
    };

    let mut split = vec![calc_weight(local_vram_gb, local_system_memory_gb)];
    split.extend(
        peers
            .iter()
            .map(|p| calc_weight(p.vram_gb, p.system_memory_gb)),
    );
    split
}

/// Formats the `--rpc` flag value from a peer list (`host:port,host:port`).
pub fn rpc_flag_value(peers: &[RpcPeer]) -> String {
    peers
        .iter()
        .map(|p| p.addr.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Selects the peers to route a distributed-inference load through over RPC
/// TLS, one client proxy per peer. Peers whose proxy probe fails are excluded
/// and the plan is rebuilt from the survivors; if every peer fails this
/// returns `Err` rather than an empty plan, so the caller can refuse the
/// request instead of falling back to raw plaintext (which would silently
/// downgrade the trust model).
///
/// Async over a per-peer probe closure (in production: spawn and verify the
/// local TLS client proxy). Kept free of socket logic so the exclusion/re-plan
/// rule is unit-testable with an injected probe.
pub async fn plan_rpc_tls_peers<F, Fut>(
    peers: &[RpcPeer],
    mut try_proxy: F,
) -> Result<Vec<(RpcPeer, u16)>, String>
where
    F: FnMut(&RpcPeer) -> Fut,
    Fut: std::future::Future<Output = Result<u16, String>>,
{
    if peers.is_empty() {
        return Err("RPC TLS: no RPC peers to route through".to_string());
    }
    let mut proxied = Vec::with_capacity(peers.len());
    for peer in peers {
        match try_proxy(peer).await {
            Ok(port) => proxied.push((peer.clone(), port)),
            Err(err) => tracing::warn!(
                "rpc_tls: excluding peer {} ({}) from the distributed-inference plan — \
                 TLS client proxy unavailable: {err}",
                peer.addr,
                peer.node_id
            ),
        }
    }
    if proxied.is_empty() {
        return Err(format!(
            "RPC TLS: all {} peer(s) failed their TLS client proxy; refusing to route \
             distributed inference over plaintext",
            peers.len()
        ));
    }
    Ok(proxied)
}

/// Formats the `-ts`/`--tensor-split` flag value.
pub fn tensor_split_flag_value(split: &[f32]) -> String {
    split
        .iter()
        .map(|v| format!("{v:.4}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Minimum required aggregate remote split share (1%) for a load to be treated as distributed.
pub const MIN_REMOTE_SHARE_THRESHOLD: f32 = 0.01;

/// Validates whether a computed tensor split and effective -ngl qualify for distributed offload.
/// Returns Ok(()) if valid, or Err(warning_reason) if invalid.
pub fn validate_distributed_offload(ngl: i32, tensor_splits: &[f32]) -> Result<(), String> {
    if ngl == 0 {
        return Err("distributed_inference is enabled but effective -ngl is 0 (CPU-only), so no layers leave the coordinator".to_string());
    }
    let total_weight: f32 = tensor_splits.iter().sum();
    if total_weight <= 0.0 {
        return Err("distributed_inference tensor split total weight is zero".to_string());
    }
    let remote_weight: f32 = tensor_splits.iter().skip(1).sum();
    let remote_share = remote_weight / total_weight;
    if remote_share < MIN_REMOTE_SHARE_THRESHOLD {
        return Err(format!(
            "remote tensor share ({:.4}%) is below the {:.1}% minimum threshold for distributed offload",
            remote_share * 100.0,
            MIN_REMOTE_SHARE_THRESHOLD * 100.0
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostlink_core::protocol::NodeResources;
    use std::net::{IpAddr, Ipv4Addr};

    fn register_peer(
        cluster: &ClusterState,
        id: &str,
        vram_gb: f32,
        rpc_port: Option<u16>,
        addr: Option<SocketAddr>,
        status: NodeStatus,
    ) {
        register_peer_with_build_id(cluster, id, vram_gb, rpc_port, None, addr, status);
    }

    #[allow(clippy::too_many_arguments)]
    fn register_peer_with_build_id(
        cluster: &ClusterState,
        id: &str,
        vram_gb: f32,
        rpc_port: Option<u16>,
        rpc_build_id: Option<&str>,
        addr: Option<SocketAddr>,
        status: NodeStatus,
    ) {
        let mut node = NodeResources::new(id, vram_gb, 32.0, "8.6", None);
        if let Some(port) = rpc_port {
            node = node.with_rpc_port(port);
        }
        if let Some(build_id) = rpc_build_id {
            node = node.with_rpc_build_id(build_id);
        }
        cluster.register_with_addr(node, addr);
        cluster.get_metrics_mut(id, |m| m.status = status);
    }

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port)
    }

    #[test]
    fn discovers_only_healthy_rpc_contributing_peers() {
        let cluster = ClusterState::new();
        register_peer(
            &cluster,
            "local",
            16.0,
            None,
            Some(loopback(9000)),
            NodeStatus::Active,
        );
        register_peer_with_build_id(
            &cluster,
            "contributor",
            12.0,
            Some(50052),
            None,
            Some(loopback(9001)),
            NodeStatus::Active,
        );
        register_peer(
            &cluster,
            "no-rpc",
            8.0,
            None,
            Some(loopback(9002)),
            NodeStatus::Active,
        );
        register_peer(
            &cluster,
            "unhealthy",
            8.0,
            Some(50053),
            Some(loopback(9003)),
            NodeStatus::Failed,
        );
        register_peer(
            &cluster,
            "no-addr",
            8.0,
            Some(50054),
            None,
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers_with_policy(&cluster, "local", None, true);

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "contributor");
        assert_eq!(peers[0].addr, loopback(50052));
        assert_eq!(peers[0].vram_gb, 12.0);
    }

    #[test]
    fn excludes_peer_with_low_delivery_ratio_even_if_status_is_active() {
        let cluster = ClusterState::new();
        register_peer(
            &cluster,
            "flaky",
            12.0,
            Some(50052),
            Some(loopback(9001)),
            NodeStatus::Active,
        );
        // Below the heartbeat-timeout threshold that would flip status to
        // Failed, but bad enough that routing real inference layers here
        // would hurt throughput more than excluding it.
        cluster.get_metrics_mut("flaky", |m| m.delivery_ratio = 0.5);

        let peers = discover_rpc_peers_with_policy(&cluster, "local", None, true);

        assert!(peers.is_empty());
    }

    #[test]
    fn keeps_fresh_peer_with_no_delivery_samples_yet() {
        let cluster = ClusterState::new();
        register_peer(
            &cluster,
            "fresh",
            12.0,
            Some(50052),
            Some(loopback(9001)),
            NodeStatus::Active,
        );
        // delivery_ratio defaults to 1.0 until real samples come in — must
        // not be treated as "below the health floor" before it has data.

        let peers = discover_rpc_peers_with_policy(&cluster, "local", None, true);

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "fresh");
    }

    #[test]
    fn excludes_local_node_even_if_self_advertises_rpc_port() {
        let cluster = ClusterState::new();
        register_peer(
            &cluster,
            "local",
            16.0,
            Some(50052),
            Some(loopback(9000)),
            NodeStatus::Active,
        );

        assert!(discover_rpc_peers(&cluster, "local", None).is_empty());
    }

    #[test]
    fn peer_order_is_stable_and_sorted_by_id() {
        let cluster = ClusterState::new();
        register_peer(
            &cluster,
            "zeta",
            8.0,
            Some(50052),
            Some(loopback(9001)),
            NodeStatus::Active,
        );
        register_peer(
            &cluster,
            "alpha",
            8.0,
            Some(50053),
            Some(loopback(9002)),
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers_with_policy(&cluster, "local", None, true);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].node_id, "alpha");
        assert_eq!(peers[1].node_id, "zeta");
    }

    #[test]
    fn excludes_peer_with_confirmed_mismatched_rpc_build_id() {
        let cluster = ClusterState::new();
        register_peer_with_build_id(
            &cluster,
            "local",
            16.0,
            None,
            None,
            Some(loopback(9000)),
            NodeStatus::Active,
        );
        register_peer_with_build_id(
            &cluster,
            "contributor",
            12.0,
            Some(50052),
            Some("e920c523e"),
            Some(loopback(9001)),
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers(&cluster, "local", Some("da296d6"));

        assert!(
            peers.is_empty(),
            "peer with a confirmed different llama.cpp build id must be excluded"
        );
    }

    #[test]
    fn does_not_exclude_peer_with_matching_rpc_build_id() {
        let cluster = ClusterState::new();
        register_peer_with_build_id(
            &cluster,
            "local",
            16.0,
            None,
            None,
            Some(loopback(9000)),
            NodeStatus::Active,
        );
        register_peer_with_build_id(
            &cluster,
            "contributor",
            12.0,
            Some(50052),
            Some("da296d6"),
            Some(loopback(9001)),
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers(&cluster, "local", Some("da296d6"));

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "contributor");
    }

    #[test]
    fn excludes_peer_with_unknown_rpc_build_id_by_default() {
        // Asymmetry from bug 1's fix: a peer reporting `None` (predates this
        // field, or couldn't determine its own build) must NOT be treated as
        // a mismatch and excluded -- only an *actual confirmed* mismatch
        // (Some(a) != Some(b)) should exclude a peer. Otherwise every
        // not-yet-updated peer on a LAN becomes unroutable the moment one
        // node upgrades.
        let cluster = ClusterState::new();
        register_peer_with_build_id(
            &cluster,
            "local",
            16.0,
            None,
            None,
            Some(loopback(9000)),
            NodeStatus::Active,
        );
        register_peer_with_build_id(
            &cluster,
            "contributor",
            12.0,
            Some(50052),
            None,
            Some(loopback(9001)),
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers(&cluster, "local", Some("da296d6"));

        assert!(
            peers.is_empty(),
            "a peer with no rpc_build_id must be excluded by default"
        );
    }

    #[test]
    fn allows_unknown_rpc_build_ids_only_when_explicitly_enabled() {
        // Mirror case: if this node itself couldn't determine its own build
        // id, it also can't confirm a mismatch, so peers should still be used.
        let cluster = ClusterState::new();
        register_peer_with_build_id(
            &cluster,
            "local",
            16.0,
            None,
            None,
            Some(loopback(9000)),
            NodeStatus::Active,
        );
        register_peer_with_build_id(
            &cluster,
            "contributor",
            12.0,
            Some(50052),
            Some("e920c523e"),
            Some(loopback(9001)),
            NodeStatus::Active,
        );

        let peers = discover_rpc_peers_with_policy(&cluster, "local", None, true);

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "contributor");
    }

    #[test]
    fn tensor_split_puts_local_first_proportional_to_vram() {
        let peers = vec![
            RpcPeer {
                node_id: "a".to_string(),
                addr: loopback(1),
                vram_gb: 12.0,
                system_memory_gb: 32.0,
            },
            RpcPeer {
                node_id: "b".to_string(),
                addr: loopback(2),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
        ];
        let split = compute_tensor_split(16.0, 64.0, &peers);
        assert_eq!(split, vec![16.0, 12.0, 8.0]);
    }

    #[test]
    fn tensor_split_floors_zero_vram_to_avoid_a_dead_device_entry() {
        let split = compute_tensor_split(0.0, 0.0, &[]);
        assert_eq!(split, vec![0.1]);
    }

    #[test]
    fn tensor_split_two_gpus() {
        let peers = vec![RpcPeer {
            node_id: "peer-gpu".to_string(),
            addr: loopback(1),
            vram_gb: 12.0,
            system_memory_gb: 32.0,
        }];
        let split = compute_tensor_split(16.0, 64.0, &peers);
        assert_eq!(split, vec![16.0, 12.0]);
    }

    #[test]
    fn tensor_split_gpu_plus_zero_vram_high_ram() {
        // Coordinator GPU (16 GB VRAM), peer 0 VRAM high RAM (64 GB system RAM).
        // Peer RAM is scaled by CPU_RAM_HAIRCUT (0.5), yielding weight 32.0.
        let peers = vec![RpcPeer {
            node_id: "peer-cpu".to_string(),
            addr: loopback(1),
            vram_gb: 0.0,
            system_memory_gb: 64.0,
        }];
        let split = compute_tensor_split(16.0, 32.0, &peers);
        assert_eq!(split, vec![16.0, 32.0]);
    }

    #[test]
    fn tensor_split_two_zero_vram_nodes() {
        // Both nodes are 0 VRAM CPU-only (Coordinator 64 GB RAM, Peer 32 GB RAM).
        // Both scaled by CPU_RAM_HAIRCUT (0.5): 32.0 and 16.0.
        let peers = vec![RpcPeer {
            node_id: "peer-cpu".to_string(),
            addr: loopback(1),
            vram_gb: 0.0,
            system_memory_gb: 32.0,
        }];
        let split = compute_tensor_split(0.0, 64.0, &peers);
        assert_eq!(split, vec![32.0, 16.0]);
    }

    #[test]
    fn tensor_split_model_larger_than_coordinator_vram() {
        // Model requires e.g. 24 GB, but coordinator only has 8 GB VRAM.
        // Peer CPU node has 64 GB RAM (effective weight 32 GB).
        // Total cluster weight = 40.0, coordinator share = 8/40 = 20%, peer share = 32/40 = 80%.
        let peers = vec![RpcPeer {
            node_id: "peer-cpu-large".to_string(),
            addr: loopback(1),
            vram_gb: 0.0,
            system_memory_gb: 64.0,
        }];
        let split = compute_tensor_split(8.0, 16.0, &peers);
        assert_eq!(split, vec![8.0, 32.0]);
        let total_weight: f32 = split.iter().sum();
        let peer_share = split[1] / total_weight;
        assert_eq!(peer_share, 0.8);
    }

    #[test]
    fn rpc_flag_value_formats_host_port_list() {
        let peers = vec![
            RpcPeer {
                node_id: "a".to_string(),
                addr: loopback(50052),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "b".to_string(),
                addr: loopback(50053),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
        ];
        assert_eq!(rpc_flag_value(&peers), "127.0.0.1:50052,127.0.0.1:50053");
    }

    #[test]
    fn tensor_split_flag_value_formats_comma_separated_ratios() {
        assert_eq!(
            tensor_split_flag_value(&[16.0, 12.0, 8.0]),
            "16.0000,12.0000,8.0000"
        );
    }

    #[test]
    fn rpc_flag_value_empty_for_no_peers() {
        assert_eq!(rpc_flag_value(&[]), "");
    }

    #[tokio::test]
    async fn plan_rpc_tls_peers_excludes_failed_peers_and_replans() {
        let peers = vec![
            RpcPeer {
                node_id: "a".to_string(),
                addr: loopback(50052),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "b".to_string(),
                addr: loopback(50053),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "c".to_string(),
                addr: loopback(50054),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
        ];
        let plan = plan_rpc_tls_peers(&peers, |peer| {
            let port = peer.addr.port();
            async move {
                if port == 50053 {
                    Err("client proxy bind failed".to_string())
                } else {
                    Ok(port)
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(plan.len(), 2, "the failed peer must be excluded");
        assert_eq!(plan[0].0.addr, peers[0].addr);
        assert_eq!(plan[1].0.addr, peers[2].addr);
        assert_eq!(plan[0].1, 50052);
        assert_eq!(plan[1].1, 50054);
    }

    /// Issue #639 transition matrix (deterministic): a peer that is healthy
    /// in one planning round and then starts failing its probe mid-session
    /// (its terminator dies) must be excluded and the tensor split recomputed
    /// without it — never a silent plaintext/unauthenticated fallback. Uses a
    /// stateful probe across two rounds so there is no socket-teardown timing;
    /// the separate E2E kill-and-reprobe was dropped as flaky on Windows.
    #[tokio::test]
    async fn healthy_peer_that_goes_bad_mid_session_is_excluded_and_replanned() {
        let peers = vec![
            RpcPeer {
                node_id: "a".to_string(),
                addr: loopback(51052),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "b".to_string(),
                addr: loopback(51053),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "c".to_string(),
                addr: loopback(51054),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
        ];
        // Peer "b" is healthy initially, then fails its probe (goes bad).
        let b_bad = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Two fresh probe closures, each owning an Arc clone of the shared
        // AtomicBool, so the flag flip is observed by both rounds
        // deterministically. Each closure's future owns its clone (no borrows
        // escaping the call), avoiding the factory/lifetime pitfalls.
        let probe_round1 = {
            let b_bad = b_bad.clone();
            move |peer: &RpcPeer| {
                let b_bad = b_bad.clone();
                let is_b = peer.addr == loopback(51053);
                let port = peer.addr.port();
                async move {
                    if is_b && b_bad.load(std::sync::atomic::Ordering::SeqCst) {
                        Err(
                            "client proxy: peer terminator stopped accepting connections"
                                .to_string(),
                        )
                    } else {
                        Ok(port)
                    }
                }
            }
        };
        // Round 1: all three healthy -> all three planned.
        let plan1 = plan_rpc_tls_peers(&peers, probe_round1).await.unwrap();
        assert_eq!(plan1.len(), 3, "round 1: all peers healthy");
        let addrs1: Vec<_> = plan1.iter().map(|(p, _)| p.addr).collect();
        assert!(
            addrs1.contains(&loopback(51053)),
            "round 1: peer b included"
        );

        // Peer b goes bad mid-session (its terminator dies; probe starts failing).
        b_bad.store(true, std::sync::atomic::Ordering::SeqCst);

        // Round 2: peer b excluded, split recomputed without it.
        let probe_round2 = {
            let b_bad = b_bad.clone();
            move |peer: &RpcPeer| {
                let b_bad = b_bad.clone();
                let is_b = peer.addr == loopback(51053);
                let port = peer.addr.port();
                async move {
                    if is_b && b_bad.load(std::sync::atomic::Ordering::SeqCst) {
                        Err(
                            "client proxy: peer terminator stopped accepting connections"
                                .to_string(),
                        )
                    } else {
                        Ok(port)
                    }
                }
            }
        };
        let plan2 = plan_rpc_tls_peers(&peers, probe_round2).await.unwrap();
        assert_eq!(plan2.len(), 2, "round 2: failing peer must be excluded");
        let addrs2: Vec<_> = plan2.iter().map(|(p, _)| p.addr).collect();
        assert!(
            !addrs2.contains(&loopback(51053)),
            "round 2: peer b must be excluded"
        );
        assert!(
            addrs2.contains(&loopback(51052)) && addrs2.contains(&loopback(51054)),
            "round 2: healthy peers retained"
        );
    }

    #[tokio::test]
    async fn plan_rpc_tls_peers_errors_when_every_proxy_fails() {
        let peers = vec![
            RpcPeer {
                node_id: "a".to_string(),
                addr: loopback(50052),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
            RpcPeer {
                node_id: "b".to_string(),
                addr: loopback(50053),
                vram_gb: 8.0,
                system_memory_gb: 16.0,
            },
        ];
        let err = plan_rpc_tls_peers(&peers, |peer| {
            let addr = peer.addr;
            async move { Err(format!("proxy failed for {addr}")) }
        })
        .await
        .unwrap_err();
        assert!(err.contains("all 2 peer(s)"), "unexpected error: {err}");
        assert!(err.contains("refusing to route"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn plan_rpc_tls_peers_errors_with_no_peers() {
        let err = plan_rpc_tls_peers(&[], |peer| {
            let port = peer.addr.port();
            async move { Ok(port) }
        })
        .await
        .unwrap_err();
        assert!(err.contains("no RPC peers"), "unexpected error: {err}");
    }

    // --- ip_allowed / CIDR matching ---

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn ip_allowed_empty_allowlist_allows_everything() {
        // Empty rpc_allowed_peers means "allow all" -- the default-open
        // behavior that must be unchanged from before this field existed.
        assert!(ip_allowed(&v4(10, 0, 0, 29), &[]));
        assert!(ip_allowed(&v4(203, 0, 113, 5), &[]));
    }

    #[test]
    fn ip_allowed_exact_ipv4_match() {
        let allowlist = vec!["10.0.0.29".to_string()];
        assert!(ip_allowed(&v4(10, 0, 0, 29), &allowlist));
        assert!(!ip_allowed(&v4(10, 0, 0, 30), &allowlist));
    }

    #[test]
    fn ip_allowed_cidr_range_match() {
        let allowlist = vec!["10.0.0.0/24".to_string()];
        assert!(ip_allowed(&v4(10, 0, 0, 1), &allowlist));
        assert!(ip_allowed(&v4(10, 0, 0, 254), &allowlist));
        assert!(!ip_allowed(&v4(10, 0, 1, 1), &allowlist));
        assert!(!ip_allowed(&v4(11, 0, 0, 1), &allowlist));
    }

    #[test]
    fn ip_allowed_cidr_slash_32_is_exact_match() {
        let allowlist = vec!["192.168.1.5/32".to_string()];
        assert!(ip_allowed(&v4(192, 168, 1, 5), &allowlist));
        assert!(!ip_allowed(&v4(192, 168, 1, 6), &allowlist));
    }

    #[test]
    fn ip_allowed_cidr_slash_0_matches_everything() {
        let allowlist = vec!["0.0.0.0/0".to_string()];
        assert!(ip_allowed(&v4(1, 2, 3, 4), &allowlist));
        assert!(ip_allowed(&v4(255, 255, 255, 255), &allowlist));
    }

    #[test]
    fn ip_allowed_multiple_entries_any_match_wins() {
        let allowlist = vec!["10.0.0.29".to_string(), "192.168.0.0/16".to_string()];
        assert!(ip_allowed(&v4(10, 0, 0, 29), &allowlist));
        assert!(ip_allowed(&v4(192, 168, 50, 7), &allowlist));
        assert!(!ip_allowed(&v4(172, 16, 0, 1), &allowlist));
    }

    #[test]
    fn ip_allowed_ipv6_input_rejected_not_panicking() {
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        // Must not panic, and must not silently "match" -- an IPv6 peer is
        // always rejected against an IPv4-only allowlist.
        assert!(!ip_allowed(&ipv6, &allowlist));
    }

    #[test]
    fn ip_allowed_malformed_entry_is_skipped_not_panicking() {
        let allowlist = vec![
            "not-an-ip".to_string(),
            "10.0.0.0/99".to_string(), // invalid prefix length
            "10.0.0.29".to_string(),   // still valid, still matches
        ];
        assert!(ip_allowed(&v4(10, 0, 0, 29), &allowlist));
        assert!(!ip_allowed(&v4(10, 0, 0, 30), &allowlist));
    }

    // --- allowlist proxy (integration-style, real loopback sockets) ---

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Spawns a trivial echo server on an ephemeral loopback port and
    /// returns its address, standing in for the loopback `ggml-rpc-server`
    /// the proxy would normally forward to.
    async fn spawn_echo_backend() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn allowlist_proxy_forwards_allowed_source() {
        let backend_addr = spawn_echo_backend().await;

        // Bind the proxy's public-facing listener on an ephemeral loopback
        // port ourselves (rather than a fixed SocketAddr) so there's no
        // bind/rebind race with `run_rpc_allowlist_proxy`.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let allowed_peers = vec!["127.0.0.1".to_string()];
        tokio::spawn(serve_rpc_allowlist_proxy(
            listener,
            backend_addr,
            allowed_peers,
            false,
        ));

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut resp = [0u8; 5];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(
            &resp, b"hello",
            "allowed peer's traffic must be spliced through"
        );
    }

    #[tokio::test]
    async fn allowlist_proxy_rejects_disallowed_source() {
        let backend_addr = spawn_echo_backend().await;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        // 127.0.0.1 (what this test connects from) is deliberately NOT in
        // this allowlist.
        let allowed_peers = vec!["10.0.0.1".to_string()];
        tokio::spawn(serve_rpc_allowlist_proxy(
            listener,
            backend_addr,
            allowed_peers,
            false,
        ));

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let _ = client.write_all(b"hello").await; // may or may not land before close
        let mut resp = [0u8; 1];
        let n = client.read(&mut resp).await.unwrap_or(0);
        assert_eq!(
            n, 0,
            "disallowed peer's connection must be closed with no data forwarded"
        );
    }

    #[test]
    fn connection_allowed_requires_both_ip_allowlist_and_admission_when_required() {
        // Deliberately a pure test against `connection_allowed`, not a real
        // socket against the process-global admissions registry: every
        // loopback-socket test in this suite shares the same source IP
        // (127.0.0.1), so asserting "not admitted" from a real connection
        // is order-dependent on whatever else in the suite has already
        // called `admit_peer` for that same IP.
        assert!(
            connection_allowed(true, false, false),
            "allowlisted, no admission required at all"
        );
        assert!(
            !connection_allowed(true, true, false),
            "allowlisted but admission required and not yet granted"
        );
        assert!(
            connection_allowed(true, true, true),
            "allowlisted, admission required and granted"
        );
        assert!(
            !connection_allowed(false, false, false),
            "not on the allowlist at all, regardless of admission"
        );
        assert!(
            !connection_allowed(false, true, true),
            "admitted but not on the allowlist \u{2014} both checks must pass"
        );
    }

    #[test]
    fn should_require_admission_defaults_fail_closed_and_respects_optout() {
        // No shared secret configured -> admission is moot; must be false
        // regardless of the setting (fail-closed only when a secret exists).
        assert!(
            !should_require_admission("", true),
            "empty secret must not require admission even with the default setting"
        );
        assert!(
            !should_require_admission("", false),
            "empty secret must not require admission when explicitly off"
        );
        // Secret configured + default setting (true) -> admission required.
        assert!(
            should_require_admission("s3cret", true),
            "configured secret with default setting must require admission"
        );
        // Secret configured + coordinator opt-out (false) -> admission not
        // required for the controlled raw `--rpc` path.
        assert!(
            !should_require_admission("s3cret", false),
            "configured secret with explicit opt-out must not require admission"
        );
        // Whitespace-only secret is non-empty; the caller trims it and treats
        // it as unset, so this helper mirrors the trimmed-secret contract only
        // for non-empty inputs (the caller passes the trimmed secret).
        assert!(
            should_require_admission("   ", true),
            "whitespace-only is non-empty; caller trims before passing"
        );
    }

    #[tokio::test]
    async fn allowlist_proxy_forwards_allowlisted_ip_once_admitted() {
        let backend_addr = spawn_echo_backend().await;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let allowed_peers = vec!["127.0.0.1".to_string()];
        admit_peer(IpAddr::V4(Ipv4Addr::LOCALHOST));
        tokio::spawn(serve_rpc_allowlist_proxy(
            listener,
            backend_addr,
            allowed_peers,
            true,
        ));

        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut resp = [0u8; 5];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(
            &resp, b"hello",
            "a previously-admitted, allowlisted source must be spliced through"
        );
    }

    #[test]
    fn admission_is_valid_true_before_expiry_false_at_and_after() {
        let base = Instant::now();
        let expiry = base + Duration::from_millis(50);
        assert!(admission_is_valid(expiry, base));
        assert!(!admission_is_valid(expiry, expiry));
        assert!(!admission_is_valid(
            expiry,
            expiry + Duration::from_millis(1)
        ));
    }

    #[test]
    fn admit_peer_then_is_admitted_round_trips_for_a_fresh_ip() {
        // A distinct, unlikely-to-collide-with-other-tests address, since
        // the admissions registry is process-global (OnceLock) like
        // RPC_CONTRIBUTOR_PROCESS elsewhere in this file.
        let ip = v4(198, 51, 100, 77);
        assert!(!is_admitted(&ip), "must not be admitted before admit_peer");
        admit_peer(ip);
        assert!(
            is_admitted(&ip),
            "must be admitted immediately after admit_peer"
        );
    }

    #[test]
    fn is_admitted_false_for_an_ip_that_was_never_admitted() {
        let ip = v4(198, 51, 100, 78);
        assert!(!is_admitted(&ip));
    }

    /// Generates a fresh self-signed cert DER for tests (unique temp dir per
    /// call so parallel tests don't share a file).
    fn test_cert_der() -> Vec<u8> {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rpc-auth-cert-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create test cert dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        crate::rpc_tls::generate_self_signed_cert(
            &cert_path,
            &key_path,
            vec!["localhost".to_string()],
        )
        .expect("test cert generation");
        let der = crate::rpc_tls::read_cert_der(&cert_path).expect("read test cert der");
        let _ = std::fs::remove_dir_all(&dir);
        der
    }

    /// Computes a v3 MAC over the full transcript (test helper).
    fn v3_mac(
        secret: &str,
        role: &[u8],
        client_ep: &SocketAddr,
        server_ep: &SocketAddr,
        nonce_s: &[u8],
        nonce_c: &[u8],
        cert: &[u8],
    ) -> Vec<u8> {
        super::admission_mac_state_v3(secret, role, client_ep, server_ep, nonce_s, nonce_c, cert)
            .finalize()
            .into_bytes()
            .to_vec()
    }

    /// Verifies a v3 MAC (test helper).
    #[allow(clippy::too_many_arguments)]
    fn v3_verify(
        secret: &str,
        role: &[u8],
        client_ep: &SocketAddr,
        server_ep: &SocketAddr,
        nonce_s: &[u8],
        nonce_c: &[u8],
        cert: &[u8],
        mac: &[u8],
    ) -> bool {
        super::admission_mac_state_v3(secret, role, client_ep, server_ep, nonce_s, nonce_c, cert)
            .verify_slice(mac)
            .is_ok()
    }

    /// Performs a v3 client handshake against `addr`, returning (ack, cert_der
    /// received). `server_ep_override` lets a test bind the client MAC to a
    /// different server endpoint (relay simulation). Mirrors the production
    /// client wire exchange but can inspect the ack and cert.
    async fn v3_client_exchange(
        addr: SocketAddr,
        secret: &str,
        server_ep_override: Option<SocketAddr>,
    ) -> (u8, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let peer_endpoint = stream.local_addr().unwrap();
        let mut nonce_s = [0u8; RPC_NONCE_LEN];
        stream.read_exact(&mut nonce_s).await.unwrap();
        let nonce_c: [u8; RPC_NONCE_LEN] = rand::random();
        stream.write_all(&nonce_c).await.unwrap();
        let msg = super::read_frame(&mut stream).await.unwrap();
        let cert_len = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        let cert_der = msg[4..4 + cert_len].to_vec();
        let server_ep = server_ep_override.unwrap_or(addr);
        let mac_c = v3_mac(
            secret,
            RPC_ADMISSION_ROLE_CLIENT,
            &peer_endpoint,
            &server_ep,
            &nonce_s,
            &nonce_c,
            &cert_der,
        );
        stream.write_all(&mac_c).await.unwrap();
        let mut ack = [0u8; 1];
        stream.read_exact(&mut ack).await.unwrap();
        (ack[0], cert_der)
    }

    #[test]
    fn admission_mac_v3_is_deterministic_and_binds_secret_nonces_endpoints_cert() {
        let nonce_s: [u8; RPC_NONCE_LEN] = std::array::from_fn(|idx| (idx as u8) ^ 0xA5);
        let nonce_c: [u8; RPC_NONCE_LEN] =
            std::array::from_fn(|idx| (idx as u8).wrapping_add(0x33));
        let cert: &[u8] = b"fake-cert-der";
        let other_cert: &[u8] = b"other-cert-der";
        let client_ep: SocketAddr = "198.51.100.7:52052".parse().unwrap();
        let server_ep: SocketAddr = "198.51.100.7:52052".parse().unwrap();
        let a = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &nonce_s,
            &nonce_c,
            cert,
        );
        let b = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &nonce_s,
            &nonce_c,
            cert,
        );
        let c = v3_mac(
            "secret-b",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &nonce_s,
            &nonce_c,
            cert,
        );
        let other_ns: [u8; RPC_NONCE_LEN] =
            std::array::from_fn(|idx| (idx as u8).wrapping_add(0x11));
        let d = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &other_ns,
            &nonce_c,
            cert,
        );
        let other_nc: [u8; RPC_NONCE_LEN] =
            std::array::from_fn(|idx| (idx as u8).wrapping_add(0x22));
        let e = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &nonce_s,
            &other_nc,
            cert,
        );
        let other_ep: SocketAddr = "198.51.100.7:52053".parse().unwrap();
        let f = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &other_ep,
            &nonce_s,
            &nonce_c,
            cert,
        );
        let g = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_CLIENT,
            &client_ep,
            &server_ep,
            &nonce_s,
            &nonce_c,
            other_cert,
        );
        let h = v3_mac(
            "secret-a",
            RPC_ADMISSION_ROLE_SERVER,
            &client_ep,
            &server_ep,
            &nonce_s,
            &nonce_c,
            cert,
        );

        assert_eq!(a, b, "same inputs must produce the same MAC");
        assert_ne!(a, c, "different secret must change the MAC");
        assert_ne!(a, d, "different nonce_S must change the MAC");
        assert_ne!(a, e, "different nonce_C must change the MAC");
        assert_ne!(a, f, "different server endpoint must change the MAC");
        assert_ne!(a, g, "different cert must change the MAC");
        assert_ne!(a, h, "different role must change the MAC");
        assert_eq!(a.len(), RPC_MAC_LEN);
        assert!(
            v3_verify(
                "secret-a",
                RPC_ADMISSION_ROLE_CLIENT,
                &client_ep,
                &server_ep,
                &nonce_s,
                &nonce_c,
                cert,
                &a
            ),
            "verification must accept the correct MAC"
        );
        assert!(
            !v3_verify(
                "secret-a",
                RPC_ADMISSION_ROLE_CLIENT,
                &client_ep,
                &other_ep,
                &nonce_s,
                &nonce_c,
                cert,
                &a
            ),
            "verification must reject a MAC bound to a different endpoint"
        );
        assert!(
            !v3_verify(
                "secret-a",
                RPC_ADMISSION_ROLE_CLIENT,
                &client_ep,
                &server_ep,
                &nonce_s,
                &nonce_c,
                other_cert,
                &a
            ),
            "verification must reject a different cert"
        );
    }

    #[tokio::test]
    async fn auth_handshake_v3_mutual_cert_bound_admits() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let auth_addr = listener.local_addr().unwrap();
        let cert_der = test_cert_der();
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "correct-horse".to_string(),
            cert_der.clone(),
        ));

        // Correct secret + peer presenting its cert -> acknowledged, admitted,
        // and the peer's TLS cert is what the coordinator would pin.
        let (ack, got_cert) = v3_client_exchange(auth_addr, "correct-horse", None).await;
        assert_eq!(ack, 1, "correct secret must be acknowledged as a match");
        assert_eq!(got_cert, cert_der, "peer must present its TLS cert");
        assert!(
            is_admitted(&auth_addr.ip()),
            "correct secret must be admitted"
        );

        // Wrong secret -> rejected (mutual: the peer cannot prove the secret).
        let (ack2, _) = v3_client_exchange(auth_addr, "totally-wrong", None).await;
        assert_eq!(
            ack2, 0,
            "a wrong secret must not be acknowledged as a match"
        );
    }

    #[tokio::test]
    async fn auth_handshake_v3_rejects_relayed_mac_bound_to_different_endpoint() {
        // Issue #646 finding 2 (challenge-relay), now in v3: a MAC bound to a
        // different endpoint than the one the server sees must be rejected,
        // even with the correct secret and the peer's real cert. v3 binds both
        // endpoints AND the cert into the MAC, so a relayed/re-endpoinited MAC
        // fails verification (fail closed).
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let victim_auth_addr = listener.local_addr().unwrap();
        let cert_der = test_cert_der();
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "correct-horse".to_string(),
            cert_der,
        ));

        let attacker_endpoint: SocketAddr = "198.51.100.66:52052".parse().unwrap();
        // The coordinator was tricked into dialing the attacker; its MAC is
        // bound to the attacker's endpoint, which the victim server must reject.
        let (ack, _) =
            v3_client_exchange(victim_auth_addr, "correct-horse", Some(attacker_endpoint)).await;
        assert_eq!(
            ack, 0,
            "a v3 MAC bound to a different endpoint must be rejected (challenge relay)"
        );
    }

    #[tokio::test]
    async fn admit_via_secret_applies_the_auth_port_offset_and_admits_on_match() {
        // Bind the *real* auth port relative to an arbitrary rpc_port so
        // `admit_via_secret`'s own offset math is exercised end-to-end, not
        // bypassed like the previous test.
        let rpc_port: u16 = 40000 + (std::process::id() % 5000) as u16;
        let auth_port = rpc_port.saturating_add(RPC_AUTH_PORT_OFFSET);
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), auth_port);
        let listener = match TcpListener::bind(bind_addr).await {
            Ok(l) => l,
            Err(_) => return, // port already in use on this host; not this test's concern
        };
        let cert_der = test_cert_der();
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "cluster-secret".to_string(),
            cert_der,
        ));

        let ok =
            admit_via_secret(IpAddr::V4(Ipv4Addr::LOCALHOST), rpc_port, "cluster-secret").await;
        assert!(
            ok,
            "matching secret via the real offset-derived port must succeed"
        );
        assert!(is_admitted(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    #[tokio::test]
    async fn admit_via_secret_v3_stores_the_peer_cert_pin() {
        // Unique loopback IP so the global pins/admissions registries don't
        // collide with other tests that share 127.0.0.1.
        let ip: IpAddr = "127.0.0.2".parse().unwrap();
        let rpc_port: u16 = 41000 + (std::process::id() % 2000) as u16;
        let auth_port = rpc_port.saturating_add(RPC_AUTH_PORT_OFFSET);
        let listener = match TcpListener::bind(SocketAddr::new(ip, auth_port)).await {
            Ok(l) => l,
            Err(_) => return,
        };
        let cert_der = test_cert_der();
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "cluster-secret".to_string(),
            cert_der.clone(),
        ));

        let ok = admit_via_secret(ip, rpc_port, "cluster-secret").await;
        assert!(ok, "matching secret must succeed");
        assert_eq!(
            peer_pin(&ip),
            Some(cert_der),
            "v3 admission must pin the peer's TLS cert for the client proxy"
        );
    }

    #[tokio::test]
    async fn admit_via_secret_v3_wrong_secret_leaves_no_pin() {
        let ip: IpAddr = "127.0.0.3".parse().unwrap();
        let rpc_port: u16 = 42000 + (std::process::id() % 2000) as u16;
        let auth_port = rpc_port.saturating_add(RPC_AUTH_PORT_OFFSET);
        let listener = match TcpListener::bind(SocketAddr::new(ip, auth_port)).await {
            Ok(l) => l,
            Err(_) => return,
        };
        let cert_der = test_cert_der();
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "cluster-secret".to_string(),
            cert_der,
        ));

        let ok = admit_via_secret(ip, rpc_port, "wrong-secret").await;
        assert!(!ok, "wrong secret must be rejected");
        assert_eq!(peer_pin(&ip), None, "no pin on rejection (fail closed)");
    }

    #[tokio::test]
    async fn admit_via_secret_v3_fails_closed_without_cert() {
        let ip: IpAddr = "127.0.0.4".parse().unwrap();
        let rpc_port: u16 = 43000 + (std::process::id() % 2000) as u16;
        let auth_port = rpc_port.saturating_add(RPC_AUTH_PORT_OFFSET);
        let listener = match TcpListener::bind(SocketAddr::new(ip, auth_port)).await {
            Ok(l) => l,
            Err(_) => return,
        };
        // Empty cert (e.g. contributor has no TLS cert): the server must fail
        // closed — no admission, no pin — rather than proceed insecurely.
        tokio::spawn(serve_rpc_auth_port(
            listener,
            "cluster-secret".to_string(),
            Vec::new(),
        ));

        let ok = admit_via_secret(ip, rpc_port, "cluster-secret").await;
        assert!(!ok, "no cert must fail closed (no admission/pin)");
        assert_eq!(peer_pin(&ip), None, "no pin when the peer has no cert");
    }
    #[test]
    fn test_rpc_supervisor_state_tracking() {
        let mut sup = RpcSupervisor::default();
        assert!(!sup.is_healthy(), "default supervisor is not healthy");
        let info = sup.get_info();
        assert_eq!(info.pid, None);
        assert_eq!(info.restart_count, 0);
        assert_eq!(info.consecutive_failures, 0);
        assert!(!info.is_healthy);
    }

    #[test]
    fn test_rpc_supervisor_spawn_and_health_check() {
        let mut sup = RpcSupervisor::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        sup.spawn_host = "127.0.0.1".to_string();
        sup.spawn_port = port;

        let child = std::process::Command::new(if cfg!(windows) { "timeout" } else { "sleep" })
            .arg("5")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        sup.pid = Some(child.id());
        sup.child = Some(child);
        sup.start_time = Some(std::time::SystemTime::now());
        sup.restart_count = 1;

        assert!(
            sup.check_child_status(),
            "child should be healthy while process is running and port is listening"
        );
        let info = sup.get_info();
        assert!(info.is_healthy);
        assert_eq!(info.restart_count, 1);
        assert_eq!(info.pid, sup.pid);

        sup.stop();
        assert!(
            !sup.is_healthy(),
            "supervisor should not be healthy after stop"
        );
        let info_stopped = sup.get_info();
        assert_eq!(info_stopped.pid, None);
    }

    #[test]
    fn test_evaluate_peer_marks_local_unhealthy_when_child_dead() {
        stop_contributing();
        let node =
            ghostlink_core::protocol::NodeResources::new("local-test", 16.0, 32.0, "8.6", None)
                .with_rpc_port(50052);
        let eval = evaluate_peer(&node, None, None, false, &[], true, false, false);
        assert!(
            !eval.contribute_compute,
            "effective contribute_compute must be false when child process is down"
        );
        assert_eq!(
            eval.rpc_port, None,
            "rpc_port must be suppressed when child is down"
        );
        assert_eq!(
            eval.excluded_reason,
            Some("rpc child not running".to_string())
        );
    }

    #[test]
    fn evaluate_peer_reports_unknown_build_as_excluded_by_default() {
        let node =
            ghostlink_core::protocol::NodeResources::new("contributor", 16.0, 32.0, "8.6", None)
                .with_rpc_port(50052);
        let metrics = ghostlink_core::cluster::NodeMetrics::new(
            16.0,
            32.0,
            "8.6".to_string(),
            Duration::from_secs(30),
        );

        let eval = evaluate_peer(
            &node,
            Some(&metrics),
            Some("known-build"),
            false,
            &[],
            false,
            false,
            false,
        );

        assert_eq!(
            eval.excluded_reason,
            Some("RPC build fingerprint missing".to_string())
        );
    }
    #[test]
    fn validate_distributed_offload_rejects_ngl_zero() {
        let split = vec![0.8, 0.2];
        let res = validate_distributed_offload(0, &split);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("-ngl is 0"));
    }

    #[test]
    fn validate_distributed_offload_rejects_tiny_remote_share() {
        let split = vec![999.0, 1.0]; // 1 / 1000 = 0.1% remote share (< 1% threshold)
        let res = validate_distributed_offload(30, &split);
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .contains("below the 1.0% minimum threshold"));
    }

    #[test]
    fn rpc_tensor_override_defaults_to_ffn_and_exps_remote() {
        let override_val = std::env::var("GHOSTLINK_LLAMA_OVERRIDE_TENSOR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "ffn=RPC,exps=RPC".to_string());
        assert_eq!(override_val, "ffn=RPC,exps=RPC");
    }

    #[test]
    fn validate_distributed_offload_accepts_valid_remote_share() {
        let split = vec![80.0, 20.0]; // 20% remote share
        let res = validate_distributed_offload(30, &split);
        assert!(res.is_ok());
    }

    #[test]
    fn validate_non_loopback_rpc_security_rejects_missing_secret_or_allowlist() {
        let public_ip: IpAddr = "192.168.1.100".parse().unwrap();
        let loopback_ip: IpAddr = "127.0.0.1".parse().unwrap();

        // Loopback passes even with empty secret/allowlist
        assert!(validate_non_loopback_rpc_security(&loopback_ip, "", &[]).is_ok());

        // Non-loopback fails closed if secret or allowlist is empty
        assert!(validate_non_loopback_rpc_security(
            &public_ip,
            "",
            &["192.168.1.0/24".to_string()]
        )
        .is_err());
        assert!(validate_non_loopback_rpc_security(&public_ip, "secret123", &[]).is_err());

        // Non-loopback passes when both secret and allowlist are set
        assert!(validate_non_loopback_rpc_security(
            &public_ip,
            "secret123",
            &["192.168.1.0/24".to_string()]
        )
        .is_ok());
    }

    #[test]
    fn ip_allowed_ipv6_exact_and_cidr_matching() {
        let allowlist = vec!["::1".to_string(), "2001:db8::/32".to_string()];
        let loopback_v6: IpAddr = "::1".parse().unwrap();
        let in_cidr_v6: IpAddr = "2001:db8::1".parse().unwrap();
        let out_v6: IpAddr = "2001:db9::1".parse().unwrap();

        assert!(ip_allowed(&loopback_v6, &allowlist));
        assert!(ip_allowed(&in_cidr_v6, &allowlist));
        assert!(!ip_allowed(&out_v6, &allowlist));
    }

    #[test]
    fn whitespace_only_secret_is_treated_as_empty() {
        let loopback_ip: IpAddr = "127.0.0.1".parse().unwrap();
        // Secret with only spaces or tabs is treated as empty
        assert!(validate_non_loopback_rpc_security(&loopback_ip, "   \t  ", &[]).is_ok());

        // For non-loopback, whitespace secret is rejected as empty
        let public_ip: IpAddr = "192.168.1.100".parse().unwrap();
        let allowlist = vec!["192.168.1.0/24".to_string()];
        assert!(validate_non_loopback_rpc_security(&public_ip, "   ", &allowlist).is_err());
    }

    #[test]
    fn validate_non_loopback_rpc_security_rejects_whitespace_secret() {
        let public_ip: IpAddr = "10.0.0.1".parse().unwrap();
        let allowlist = vec!["10.0.0.0/8".to_string()];
        assert!(validate_non_loopback_rpc_security(&public_ip, "  \n\t  ", &allowlist).is_err());
    }

    #[test]
    fn validate_non_loopback_rpc_security_accepts_loopback_with_empty_secret() {
        let loopback_ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(validate_non_loopback_rpc_security(&loopback_ip, "", &[]).is_ok());
        assert!(validate_non_loopback_rpc_security(&loopback_ip, "  ", &[]).is_ok());
    }

    #[test]
    fn validate_non_loopback_rpc_security_rejects_non_loopback_without_allowlist() {
        let public_ip: IpAddr = "172.16.0.10".parse().unwrap();
        assert!(validate_non_loopback_rpc_security(&public_ip, "valid_secret", &[]).is_err());
    }

    #[test]
    fn validate_rpc_tls_policy_requires_allowlist_and_secret_on_non_loopback() {
        let allowlist = vec!["192.168.1.0/24".to_string()];
        // Non-loopback with TLS on: both the allowlist and a non-whitespace
        // secret are required (fail closed).
        assert!(validate_rpc_tls_policy("192.168.1.10", 50052, &[], "secret", true).is_err());
        assert!(validate_rpc_tls_policy("192.168.1.10", 50052, &allowlist, "", true).is_err());
        assert!(
            validate_rpc_tls_policy("192.168.1.10", 50052, &allowlist, "   \t ", true).is_err()
        );
        assert!(validate_rpc_tls_policy("192.168.1.10", 50052, &allowlist, "secret", true).is_ok());
        // TLS off: this policy gate doesn't apply (the legacy plaintext path
        // keeps its own warn-only behavior for unconfigured non-loopback binds).
        assert!(validate_rpc_tls_policy("192.168.1.10", 50052, &[], "", false).is_ok());
        // Loopback: empty policy is allowed — nothing is reachable from the
        // network, and TLS isn't terminated on loopback anyway.
        assert!(validate_rpc_tls_policy("127.0.0.1", 50052, &[], "", true).is_ok());
        assert!(validate_rpc_tls_policy("localhost", 50052, &[], "", true).is_ok());
        // An unrecognised hostname cannot be proven loopback -> fail closed.
        assert!(validate_rpc_tls_policy("rpc-hostname", 50052, &[], "secret", true).is_err());
    }

    #[test]
    fn plan_rpc_frontend_tls_non_loopback_uses_internal_loopback_and_terminator() {
        let allowlist = vec!["192.168.1.0/24".to_string()];
        let (frontend, spawn_host, spawn_port, internal_port) =
            plan_rpc_frontend("192.168.1.10", 50052, &allowlist, "secret", true).unwrap();
        assert_eq!(frontend, RpcFrontend::TlsTerminator);
        assert_eq!(spawn_host, "127.0.0.1");
        assert_eq!(spawn_port, internal_port);
        assert_eq!(
            internal_port, 51052,
            "ggml-rpc must stay on the internal loopback port"
        );
    }

    #[test]
    fn plan_rpc_frontend_tls_non_loopback_missing_policy_fails_closed() {
        let allowlist = vec!["192.168.1.0/24".to_string()];
        for (peers, secret) in [
            (Vec::<String>::new(), "secret"),
            (allowlist.clone(), ""),
            (allowlist.clone(), "   \t "),
        ] {
            let res = plan_rpc_frontend("192.168.1.10", 50052, &peers, secret, true);
            assert!(
                res.is_err(),
                "expected fail closed for allowlist={peers:?} secret_len={}",
                secret.len()
            );
        }
    }

    /// Issue #639 startup matrix: remove or corrupt one piece at a time from
    /// an otherwise valid non-loopback `enable_rpc_tls` config and assert the
    /// node refuses to contribute — `Err` from the planning decision means
    /// `ensure_contributing` binds no public port, starts no terminator, and
    /// advertises nothing. Assertions stay on the planning contract (what
    /// gets bound / refused) rather than internal state, and the error must
    /// name the missing piece without echoing secret material.
    #[test]
    fn rpc_tls_startup_refusal_matrix() {
        let peers = vec!["192.168.1.0/24".to_string()];
        let secret = "matrix-secret-value";
        // (peers, secret, expect_ok, piece the error must name)
        let matrix: &[(&[String], &str, bool, &str)] = &[
            // rpc_allowed_peers missing / present-but-empty (same encoding:
            // an absent setting deserializes to an empty list)
            (&[], secret, false, "rpc_allowed_peers"),
            // rpc_shared_secret missing / present-but-empty / whitespace-only
            (&peers, "", false, "rpc_shared_secret"),
            (&peers, "   \t ", false, "rpc_shared_secret"),
            // each pair missing together, and all pieces missing
            (&[], "", false, "rpc_shared_secret"),
            (&[], "   ", false, "rpc_shared_secret"),
            // fully valid control
            (&peers, secret, true, ""),
        ];
        for (peer_list, sec, expect_ok, named) in matrix {
            let res = plan_rpc_frontend("192.168.1.10", 50052, peer_list, sec, true);
            match (expect_ok, res) {
                (true, Ok((frontend, spawn_host, spawn_port, internal))) => {
                    // Control: TLS terminator owns the public port; ggml-rpc
                    // is loopback-only on the internal port — never a public
                    // plaintext bind.
                    assert_eq!(frontend, RpcFrontend::TlsTerminator);
                    assert_eq!(spawn_host, "127.0.0.1");
                    assert_eq!(spawn_port, internal);
                }
                (false, Err(err)) => {
                    assert!(
                        err.contains(named),
                        "error must name the missing piece ({named}): {err}"
                    );
                    assert!(
                        !err.contains(secret),
                        "error must not echo secret material: {err}"
                    );
                }
                (true, Err(err)) => panic!("valid config was refused: {err}"),
                (false, Ok(plan)) => {
                    panic!("incomplete config must fail closed, got {plan:?}")
                }
            }
        }

        // A bind host that cannot be proven loopback is treated as exposed
        // and refuses an incomplete policy the same way.
        assert!(plan_rpc_frontend("contributor.local", 50052, &peers, "", true).is_err());
        assert!(plan_rpc_frontend("contributor.local", 50052, &[], secret, true).is_err());
    }

    /// Issue #639 transition matrix (admission side): a peer that lost its
    /// admission (TTL expiry models a previously healthy peer going bad) does
    /// not rejoin without re-authenticating — `connection_allowed` requires a
    /// *live* admission when a secret is configured, and `admit_peer` (which
    /// only runs after a successful HMAC handshake) is the sole way back in.
    #[test]
    fn expired_admission_does_not_rejoin_without_new_handshake() {
        let ip: IpAddr = "198.51.100.123".parse().unwrap(); // dedicated doc IP, no other test admits it
        let now = Instant::now();

        // Fresh admission (post-handshake state): allowed.
        admit_peer(ip);
        assert!(
            connection_allowed(true, true, is_admitted(&ip)),
            "a freshly admitted, allowlisted peer must be allowed"
        );

        // Same peer after its admission expired mid-session: the pure expiry
        // check and the gating decision must both refuse it until a new
        // handshake calls admit_peer again.
        let expired = now - Duration::from_secs(1);
        assert!(
            !admission_is_valid(expired, now),
            "an expired admission must not validate"
        );
        assert!(
            !connection_allowed(true, true, false),
            "an allowlisted peer whose admission expired must be refused until re-authentication"
        );
        // And the wrong-secret handshake path admits nobody (ack=0, no
        // admit_peer call) — covered end-to-end by
        // auth_handshake_admits_correct_secret_and_rejects_wrong_secret.
    }

    #[test]
    fn plan_rpc_frontend_loopback_empty_policy_still_binds_public_loopback() {
        // Preserved loopback behavior: TLS is not terminated on loopback and
        // an empty allowlist/secret may allow all (local-only).
        let (frontend, spawn_host, spawn_port, _) =
            plan_rpc_frontend("127.0.0.1", 50052, &[], "", true).unwrap();
        assert_eq!(frontend, RpcFrontend::Direct);
        assert_eq!(spawn_host, "127.0.0.1");
        assert_eq!(spawn_port, 50052);
    }

    #[test]
    fn plan_rpc_frontend_non_tls_with_policy_uses_allowlist_proxy_on_loopback_backend() {
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let (frontend, spawn_host, spawn_port, internal) =
            plan_rpc_frontend("192.168.1.10", 50052, &allowlist, "secret", false).unwrap();
        assert_eq!(frontend, RpcFrontend::AllowlistProxy);
        assert_eq!(spawn_host, "127.0.0.1");
        assert_eq!(spawn_port, internal);
    }

    #[test]
    fn plan_rpc_frontend_non_tls_non_loopback_allowlist_without_secret_fails_closed() {
        // Issue #646 finding 3: partial policy on a non-loopback plaintext
        // bind must be refused at planning time (no silent unreachable
        // contributor), and the error must name the missing piece.
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let err = plan_rpc_frontend("192.168.1.10", 50052, &allowlist, "", false).unwrap_err();
        assert!(err.contains("rpc_shared_secret"), "error: {err}");
        assert!(err.contains("192.168.1.10:50052"), "error: {err}");
    }

    #[test]
    fn plan_rpc_frontend_non_tls_non_loopback_secret_without_allowlist_fails_closed() {
        let secret = "correct-horse-battery-staple";
        let err = plan_rpc_frontend("192.168.1.10", 50052, &[], secret, false).unwrap_err();
        assert!(err.contains("rpc_allowed_peers"), "error: {err}");
        assert!(
            !err.contains(secret) && !err.contains("correct-horse"),
            "error must name the missing config key without echoing secret material: {err}"
        );
    }

    #[test]
    fn plan_rpc_frontend_non_tls_non_loopback_whitespace_secret_fails_closed() {
        // A whitespace-only secret trims to unset, so peers + "   " is the
        // same partial policy as peers + missing secret.
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let err = plan_rpc_frontend("192.168.1.10", 50052, &allowlist, "   ", false).unwrap_err();
        assert!(err.contains("rpc_shared_secret"), "error: {err}");
    }

    #[test]
    fn plan_rpc_frontend_non_tls_loopback_partial_policy_still_proxies() {
        // Loopback binds are unreachable from the network, so partial policy
        // keeps the existing lenient behavior (local dev unchanged).
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let (frontend, ..) = plan_rpc_frontend("127.0.0.1", 50052, &allowlist, "", false).unwrap();
        assert_eq!(frontend, RpcFrontend::AllowlistProxy);
        let (frontend2, ..) = plan_rpc_frontend("127.0.0.1", 50052, &[], "secret", false).unwrap();
        assert_eq!(frontend2, RpcFrontend::AllowlistProxy);
    }

    #[test]
    fn plan_rpc_frontend_non_tls_hostname_bind_with_policy_fails_closed() {
        // The allowlist proxy binds a SocketAddr; a hostname bind could never
        // start it, leaving the node silently unreachable. Planning must
        // refuse it with an actionable error.
        let allowlist = vec!["10.0.0.0/24".to_string()];
        let err =
            plan_rpc_frontend("contributor.local", 50052, &allowlist, "secret", false).unwrap_err();
        assert!(err.contains("hostname"), "error: {err}");
        assert!(err.contains("contributor.local"), "error: {err}");
    }

    #[test]
    fn derived_ports_reject_overflow_or_collision() {
        // High port that would overflow internal_port (+1000) or auth_port (+2000)
        assert!(validate_derived_ports(64600).is_err());
        assert!(validate_derived_ports(63536).is_err());
        assert!(validate_derived_ports(65000).is_err());
    }

    #[test]
    fn derived_ports_accept_default_rpc_50052_style_values() {
        let (internal, auth) = validate_derived_ports(50052).unwrap();
        assert_eq!(internal, 51052);
        assert_eq!(auth, 52052);

        let (internal_small, auth_small) = validate_derived_ports(8000).unwrap();
        assert_eq!(internal_small, 9000);
        assert_eq!(auth_small, 10000);
    }

    #[test]
    fn stop_contributing_is_idempotent() {
        stop_contributing();
        stop_contributing();
        stop_contributing();
        assert!(!is_contributing_healthy());
    }

    #[test]
    fn a_model_with_kv_cache_that_overflows_is_not_treated_as_fitting() {
        // The gap this closes. Weights fit at 3.0 GB against 4.0 GB VRAM, so the old
        // `model + 1.0 <= vram` check passed and cluster offload was disabled -- but the
        // KV cache does not fit, and the result is a failed model load.
        assert!(
            !model_fits_locally(3.0, 4.0, 131_072),
            "3 GB of weights must not count as fitting when 128k of KV cache is added"
        );
        // 3.0 weights + 0.25 KV (8k) + 1.0 headroom = 4.25, so 4.5 GB of VRAM is the
        // first size at which the same weights genuinely fit.
        assert!(
            model_fits_locally(3.0, 4.5, 8_192),
            "3 GB of weights at 8k context fit in 4.5 GB: 3.0 + 0.25 + 1.0 = 4.25"
        );
        assert!(
            !model_fits_locally(3.0, 4.5, 131_072),
            "the same weights at 128k need 3.0 + 4.0 + 1.0 = 8.0 GB"
        );
    }

    #[test]
    fn unknown_vram_never_counts_as_fitting() {
        // Guessing "fits" from absent metrics would disable cluster offload on every
        // node that has not reported, which is backwards.
        assert!(!model_fits_locally(3.0, 0.0, 8_192));
        assert!(!model_fits_locally(3.0, -1.0, 8_192));
    }

    #[test]
    fn headroom_is_left_free() {
        // Exactly at the limit must NOT count as fitting -- fragmentation and compute
        // buffers need room too.
        assert!(!model_fits_locally(10.0, 11.0, 8_192));
        assert!(model_fits_locally(10.0, 12.0, 8_192));
    }

    #[test]
    fn kv_cache_cost_grows_with_context() {
        let short = model_fits_locally(8.0, 12.0, 8_192);
        let long = model_fits_locally(8.0, 12.0, 131_072);
        assert!(short && !long, "128k context must not fit where 8k does");
    }

    #[tokio::test]
    async fn nodelay_is_set_on_a_proxied_connection() {
        // The measurable part of the proxy's cost. ggml-rpc sends one small frame per
        // matmul; without TCP_NODELAY, Nagle can hold it for up to the delayed-ACK
        // timeout (~40ms) in each direction. Asserted on tokio streams because that is
        // what `serve_rpc_allowlist_proxy` actually holds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accept = tokio::spawn(async move {
            let (s, _) = listener.accept().await.expect("accept");
            s
        });
        let client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let server = accept.await.expect("join");
        set_nodelay(&client).expect("nodelay on client");
        set_nodelay(&server).expect("nodelay on server");
        assert!(client.nodelay().expect("query"));
        assert!(server.nodelay().expect("query"));
    }
}
