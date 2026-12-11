//! mDNS-based peer discovery — an alternative path to the UDP broadcast
//! fallback in `discovery.rs` for networks where broadcast traffic is
//! filtered but multicast is not (some managed VLANs, cloud VPCs). Runs
//! alongside UDP discovery rather than replacing it: callers typically merge
//! results from both.
//!
//! A Ghostlink node advertises itself as an instance of `_ghostlink._tcp.local.`
//! with its `NodeResources` encoded as TXT record key/value pairs. Peers
//! browse for that service type and decode the TXT records back into
//! `NodeResources`.
//!
//! # Security model (spoofing / replay)
//!
//! mDNS itself is unauthenticated: anyone on the link can answer a query or
//! re-announce an instance name with a chosen IP address, and a captured TXT
//! record can be re-sent with a different address. The UDP path in
//! `discovery.rs` mitigates this with an HMAC-SHA256 token; mDNS has no
//! equivalent by default, so a zero-config deployment is only as strong as
//! the trust of its L2 segment.
//!
//! When a shared token is configured, use the authenticated variants
//! (`ensure_advertised_verified*` / `discover_verified`). Records then carry:
//!
//! * `_gl_addrs` — comma-separated list of the source addresses the advertiser
//!   is reachable at, and
//! * `_gl_auth` — `v2|<unix_secs>|<nonce_hex32>|<mac_hex64>`, where the MAC is
//!   HMAC-SHA256 over the domain separator `GLMDNSv2`, the service port, the
//!   `v2|<unix_secs>|<nonce_hex32>` prefix, and every other TXT property
//!   (length-prefixed, sorted by key; `_gl_addrs` included, `_gl_auth`
//!   excluded).
//!
//! Because the port and the full property set (including `_gl_addrs`) are
//! inside the MAC, a responder cannot re-use a valid TXT with its own IP or
//! port: the verifier requires the resolved address to be a member of the
//! MAC-signed address list, so a re-pointed copy fails with
//! [`MdnsAuthError::AddressNotSigned`] (or `AuthTagMismatch` if any property,
//! including the address list, was altered). The timestamp bounds how long a
//! captured record remains usable (`MDNS_AUTH_MAX_AGE_SECS`, with a 60s future
//! skew), and the advertiser re-registers with a fresh timestamp every
//! `MDNS_READVERTISE_SECS` so its own record does not age out.
//!
//! Guarantees / gaps, precisely:
//! * Authenticated mode: integrity + authenticity of the TXT set and of the
//!   (address list, port) it advertises. A peer without the token cannot
//!   forge or modify a record, and cannot re-point a captured record to a
//!   different IP/port. Replay of a captured record *from its signed address*
//!   is still possible within the timestamp window by an on-path attacker —
//!   indistinguishable from the legitimate node without a nonce/cache — so
//!   there is deliberately no mDNS nonce cache (legitimate periodic
//!   re-announcements must keep working). mDNS responses are not rate
//!   limited; a flooding peer can consume browse window/buffer but cannot
//!   inject a verified record without the token.
//! * Unsigned mode (default `ensure_advertised`/`discover`, no token): no
//!   authenticity, integrity, freshness or address binding. This is the
//!   zero-config default and is unchanged; only use it on a trusted L2.
//! * `discover()` (unsigned) still returns whatever the network provides;
//!   callers needing assurance must use `discover_verified()`.
//! * Mixed-version networks: peers running a build without `_gl_auth` will
//!   be rejected by `discover_verified()` (fail closed). Enable verified
//!   mode only when all peers run the authenticated build.
//! * Address binding covers the addresses in `_gl_addrs` as signed; a node
//!   with more than `MDNS_AUTH_MAX_ADDRESSES` (4) routable addresses must
//!   pass an explicit curated list via
//!   `ensure_advertised_verified_with_addrs` (auto-detection returns the
//!   default-route source address per family, at most 2 in practice).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;

use crate::protocol::NodeResources;

/// mDNS service type Ghostlink nodes advertise themselves under.
pub const MDNS_SERVICE_TYPE: &str = "_ghostlink._tcp.local.";

/// TXT key holding the HMAC-SHA256 auth trailer. Trailing keys like this are
/// ignored by older decoders (they only read the fields they know), so adding
/// it does not break peers running older builds — they simply see an extra
/// unknown key and, if they enforce auth, reject the record as unsigned.
const MDNS_AUTH_KEY: &str = "_gl_auth";
/// TXT key holding the comma-separated list of addresses MAC-bound to the
/// record (see `MDNS_AUTH_KEY`).
const MDNS_ADDRS_KEY: &str = "_gl_addrs";

const MDNS_AUTH_VERSION: &str = "v2";
const MDNS_AUTH_DOMAIN: &[u8] = b"GLMDNSv2";
const MDNS_AUTH_TAG_LEN: usize = 32;
/// How long a signed record remains usable after its timestamp. Re-advertisement
/// refreshes it well before this expires.
const MDNS_AUTH_MAX_AGE_SECS: u64 = 300;
/// Clock-skew tolerance for timestamps *ahead* of the verifier. Past the
/// window is capped tighter (60s) so a forged future-dated record cannot
/// extend its life by years; age uses the full max-age window.
const MDNS_AUTH_MAX_FUTURE_SKEW_SECS: u64 = 60;
/// Max addresses signed into one record (also the TXT value length limit is
/// ~255 bytes per string; 4x IPv6 textual form plus separators fits).
const MDNS_AUTH_MAX_ADDRESSES: usize = 4;
/// Re-register with a fresh timestamp so the record never ages out.
const MDNS_READVERTISE_SECS: u64 = 120;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdnsAuthError {
    /// No `_gl_auth` property (record is unsigned, or enforcement is on and
    /// the peer runs a build without authentication).
    MissingAuthRecord,
    /// `_gl_auth`/`_gl_addrs` is malformed, truncated, or over the TXT limit.
    MalformedAuthRecord,
    /// Timestamp outside the allowed age/future-skew window.
    AuthTimestampOutsideWindow,
    /// HMAC-SHA256 verification failed (modified property, wrong token, or
    /// wrong port/address list).
    AuthTagMismatch,
    /// MAC is valid but the resolved address is not in the MAC-signed address
    /// list — a re-pointed copy of a valid TXT.
    AddressNotSigned,
    /// The signed properties did not decode into a usable `NodeResources`.
    InvalidNodeResources,
}

impl std::fmt::Display for MdnsAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingAuthRecord => {
                write!(
                    f,
                    "mDNS record is missing the _gl_auth authentication property"
                )
            }
            Self::MalformedAuthRecord => write!(f, "mDNS auth record is malformed"),
            Self::AuthTimestampOutsideWindow => {
                write!(
                    f,
                    "mDNS auth record timestamp is outside the allowed window"
                )
            }
            Self::AuthTagMismatch => write!(f, "mDNS auth tag verification failed"),
            Self::AddressNotSigned => {
                write!(
                    f,
                    "mDNS record address is not in the MAC-signed address list"
                )
            }
            Self::InvalidNodeResources => {
                write!(f, "mDNS record properties are not valid node resources")
            }
        }
    }
}

impl std::error::Error for MdnsAuthError {}

/// Advertiser state. Unsigned and signed advertisement modes are kept
/// distinct so a process cannot accidentally end up with an authenticated
/// token configured but unsigned records on the wire (fail closed).
///
/// The daemon handles are retained (not read) for the process lifetime:
/// dropping a `ServiceDaemon` shuts its responder down and silently stops
/// advertising, so holding it in the static is what keeps the record live.
#[allow(dead_code)]
enum Advertiser {
    Unsigned(ServiceDaemon),
    Signed(SignedAdvertiser),
}

struct SignedAdvertiser {
    daemon: Arc<ServiceDaemon>,
    node: NodeResources,
    port: u16,
    token: String,
    addrs: Vec<IpAddr>,
}

static ADVERTISER: OnceLock<Advertiser> = OnceLock::new();
static ADVERTISER_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Registers this node under [`MDNS_SERVICE_TYPE`] so LAN peers can find it
/// via mDNS browsing, idempotently (subsequent calls are no-ops). Best-effort:
/// a failure (e.g. multicast unavailable in a sandboxed/headless environment)
/// is logged and otherwise ignored — mirrors how UDP discovery failures never
/// block server startup elsewhere in this crate.
///
/// This is the **unsigned** path (zero-config default): the TXT records carry
/// no authentication and are not bound to an address. Use
/// [`ensure_advertised_verified`] when a shared auth token is configured.
pub fn ensure_advertised(node: &NodeResources, port: u16) {
    if let Err(err) = ensure_advertised_with_auth(node, port, None) {
        tracing::warn!("mdns: failed to advertise local node, continuing without it: {err}");
    }
}

/// Registers this node with an authenticated `_gl_addrs`/`_gl_auth` TXT pair,
/// signing the local addresses discovered via the default route. Idempotent
/// per auth mode: calling this after [`ensure_advertised`] (or vice versa)
/// returns an error rather than silently downgrading to unsigned records.
///
/// Returns an error if no local address can be determined (pass explicit
/// addresses with [`ensure_advertised_verified_with_addrs`] in that case).
pub fn ensure_advertised_verified(
    node: &NodeResources,
    port: u16,
    token: &str,
) -> Result<(), String> {
    ensure_advertised_with_auth(node, port, Some(token))
}

/// Same as [`ensure_advertised_verified`] but with an explicit address list to
/// sign. Use this when automatic default-route detection is unavailable or
/// when the node should advertise only a curated subset of its addresses.
pub fn ensure_advertised_verified_with_addrs(
    node: &NodeResources,
    port: u16,
    token: &str,
    addrs: &[IpAddr],
) -> Result<(), String> {
    ensure_advertised_with_auth_addrs(node, port, Some(token), addrs)
}

fn ensure_advertised_with_auth(
    node: &NodeResources,
    port: u16,
    token: Option<&str>,
) -> Result<(), String> {
    ensure_advertised_with_auth_addrs(node, port, token, &local_addresses())
}

fn ensure_advertised_with_auth_addrs(
    node: &NodeResources,
    port: u16,
    token: Option<&str>,
    addrs: &[IpAddr],
) -> Result<(), String> {
    let _guard = ADVERTISER_INIT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(existing) = ADVERTISER.get() {
        return match (existing, token) {
            (Advertiser::Unsigned(_), None) | (Advertiser::Signed(_), Some(_)) => Ok(()),
            _ => Err(
                "mdns: already advertised with a different auth mode; refusing to mix \
                 authenticated and unauthenticated advertisements (call \
                 ensure_advertised_verified* when a token is configured, or restart with \
                 a single path)"
                    .to_string(),
            ),
        };
    }

    let advertiser = match token {
        Some(token) => Advertiser::Signed(build_signed_advertiser(node, port, token, addrs)?),
        None => Advertiser::Unsigned(advertise_unsigned(node, port)?),
    };
    let _ = ADVERTISER.set(advertiser);
    Ok(())
}

fn advertise_unsigned(node: &NodeResources, port: u16) -> Result<ServiceDaemon, String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("failed to start mDNS daemon: {e}"))?;
    let properties = node_to_txt_properties(node);
    register(&daemon, node, port, &properties)?;
    Ok(daemon)
}

fn build_signed_advertiser(
    node: &NodeResources,
    port: u16,
    token: &str,
    addrs: &[IpAddr],
) -> Result<SignedAdvertiser, String> {
    if addrs.is_empty() {
        return Err(
            "mdns: refusing to advertise an authenticated record without at least one signed address".to_string(),
        );
    }
    if addrs.len() > MDNS_AUTH_MAX_ADDRESSES {
        return Err(format!(
            "mdns: {} addresses exceeds the signed-address limit of {MDNS_AUTH_MAX_ADDRESSES}",
            addrs.len()
        ));
    }

    let properties = signed_properties(node, port, token, addrs)?;
    let daemon =
        Arc::new(ServiceDaemon::new().map_err(|e| format!("failed to start mDNS daemon: {e}"))?);
    register(&daemon, node, port, &properties)?;

    let advertiser = SignedAdvertiser {
        daemon: Arc::clone(&daemon),
        node: node.clone(),
        port,
        token: token.to_string(),
        addrs: addrs.to_vec(),
    };
    spawn_readvertisement_heartbeat(
        Arc::clone(&advertiser.daemon),
        advertiser.node.clone(),
        advertiser.port,
        advertiser.token.clone(),
        advertiser.addrs.clone(),
    );
    Ok(advertiser)
}

/// Build the TXT properties (including `_gl_addrs`) plus the `_gl_auth`
/// trailer for one advertisement. The MAC is computed over the properties
/// *before* `_gl_auth` is appended.
fn signed_properties(
    node: &NodeResources,
    port: u16,
    token: &str,
    addrs: &[IpAddr],
) -> Result<Vec<(String, String)>, String> {
    if addrs.is_empty() {
        return Err("mdns: authenticated advertisement requires at least one address".to_string());
    }
    if addrs.len() > MDNS_AUTH_MAX_ADDRESSES {
        return Err(format!(
            "mdns: {} addresses exceeds the signed-address limit of {MDNS_AUTH_MAX_ADDRESSES}",
            addrs.len()
        ));
    }

    let mut properties = node_to_txt_properties(node);
    let addrs_csv = addrs
        .iter()
        .map(|addr| addr.to_string())
        .collect::<Vec<_>>()
        .join(",");
    properties.push((MDNS_ADDRS_KEY.to_string(), addrs_csv));

    let auth = build_mdns_auth_value(
        port,
        token,
        &properties,
        current_unix_timestamp_secs(),
        random_nonce(),
    )
    .map_err(|err| format!("mdns: failed to build auth record: {err}"))?;
    properties.push((MDNS_AUTH_KEY.to_string(), auth));
    Ok(properties)
}

/// Re-announce with a fresh timestamp/nonce so the record does not age out of
/// the verifier's max-age window. mDNS daemons re-send the *same* TXT
/// periodically; a static timestamp would stop verifying after
/// `MDNS_AUTH_MAX_AGE_SECS` on a long-running node, so the authenticated
/// advertiser refreshes it.
fn spawn_readvertisement_heartbeat(
    daemon: Arc<ServiceDaemon>,
    node: NodeResources,
    port: u16,
    token: String,
    addrs: Vec<IpAddr>,
) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(MDNS_READVERTISE_SECS));
        let properties = match signed_properties(&node, port, &token, &addrs) {
            Ok(properties) => properties,
            Err(err) => {
                tracing::warn!("mdns: re-advertisement auth build failed: {err}");
                continue;
            }
        };
        if let Err(err) = register(&daemon, &node, port, &properties) {
            tracing::warn!("mdns: re-advertisement failed: {err}");
        }
    });
}

fn register(
    daemon: &ServiceDaemon,
    node: &NodeResources,
    port: u16,
    properties: &[(String, String)],
) -> Result<(), String> {
    let service = build_service_info(node, port, properties)?;
    daemon
        .register(service)
        .map_err(|e| format!("failed to register mDNS service: {e}"))
}

fn build_service_info(
    node: &NodeResources,
    port: u16,
    properties: &[(String, String)],
) -> Result<ServiceInfo, String> {
    let borrowed_properties: Vec<(&str, &str)> = properties
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let instance_name = sanitize_instance_name(&node.id);
    let host_name = format!("{instance_name}.local.");

    // Empty ip + enable_addr_auto() lets the daemon discover and advertise
    // this host's real interface addresses instead of us guessing one.
    ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &instance_name,
        &host_name,
        "",
        port,
        borrowed_properties.as_slice(),
    )
    .map_err(|e| format!("failed to build mDNS service info: {e}"))
    .map(|service| service.enable_addr_auto())
}

/// Browses for other Ghostlink nodes over mDNS for up to `timeout`, returning
/// each resolved peer's advertised resources and the address to reach it on.
/// Blocks the calling thread for up to `timeout` — callers on an async
/// runtime should run this via `spawn_blocking`, same as
/// `discovery::broadcast_and_collect`.
///
/// This is the **unsigned** path: records are not verified, so a rogue
/// responder can claim any node id/IP. Use [`discover_verified`] when a
/// shared token is configured.
pub fn discover(timeout: Duration) -> Result<Vec<(NodeResources, SocketAddr)>, String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("failed to start mDNS daemon: {e}"))?;
    let receiver = daemon
        .browse(MDNS_SERVICE_TYPE)
        .map_err(|e| format!("failed to browse {MDNS_SERVICE_TYPE}: {e}"))?;

    // Keyed by node id so a peer re-announcing during the browse window
    // (mDNS resends resolved records periodically) doesn't produce
    // duplicate entries.
    let mut peers = std::collections::HashMap::new();
    let deadline = Instant::now() + timeout;

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if let (Some(node), Some(addr)) =
                    (node_from_service_info(&info), first_socket_addr(&info))
                {
                    peers.insert(node.id.clone(), (node, addr));
                }
            }
            Ok(_) => {}
            Err(_) => break, // timed out or the channel closed
        }
    }

    let _ = daemon.stop_browse(MDNS_SERVICE_TYPE);
    let _ = daemon.shutdown();

    Ok(peers.into_values().collect())
}

/// Browses for Ghostlink nodes and returns only cryptographically verified
/// records (see the module security model). Unsigned records, records with a
/// bad MAC, records signed for a different port, and re-pointed records
/// (resolved address not in the MAC-signed `_gl_addrs`) are dropped and
/// logged — a rogue responder cannot override a verified peer with the same
/// node id because rejected candidates are never inserted.
///
/// Requires all peers to run an authenticated build (or to have been
/// configured with the same token); mixed networks yield fewer/no peers
/// rather than unauthenticated ones.
pub fn discover_verified(
    timeout: Duration,
    token: &str,
) -> Result<Vec<(NodeResources, SocketAddr)>, String> {
    discover_verified_with_options(timeout, token, MDNS_AUTH_MAX_AGE_SECS)
}

/// Same as [`discover_verified`] with an explicit max record age (seconds).
pub fn discover_verified_with_options(
    timeout: Duration,
    token: &str,
    max_age_secs: u64,
) -> Result<Vec<(NodeResources, SocketAddr)>, String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("failed to start mDNS daemon: {e}"))?;
    let receiver = daemon
        .browse(MDNS_SERVICE_TYPE)
        .map_err(|e| format!("failed to browse {MDNS_SERVICE_TYPE}: {e}"))?;

    let mut peers: std::collections::HashMap<String, (NodeResources, SocketAddr)> =
        std::collections::HashMap::new();
    let deadline = Instant::now() + timeout;
    let mut seen = 0usize;
    let mut rejected = 0usize;

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                seen += 1;
                let Some(addr) = first_socket_addr_any(&info) else {
                    rejected += 1;
                    continue;
                };
                let properties = service_properties(&info);
                match verify_mdns_record(&properties, addr, token, max_age_secs) {
                    Ok(node) => {
                        insert_verified_peer(&mut peers, Ok((node, addr)));
                    }
                    Err(err) => {
                        rejected += 1;
                        tracing::warn!("mdns: rejecting record from {addr}: {err}");
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    let _ = daemon.stop_browse(MDNS_SERVICE_TYPE);
    let _ = daemon.shutdown();

    if rejected > 0 {
        tracing::warn!(
            "mdns: rejected {rejected} of {seen} resolved records (missing/invalid _gl_auth, stale timestamp, or address not bound in the MAC)"
        );
    }

    Ok(peers.into_values().collect())
}

/// Insert a verified candidate into the peer map. `Err` (rejected/unverified)
/// never touches the map, so a rogue responder claiming an existing node id
/// cannot override a valid peer. A verified re-announcement with a new address
/// (same id) does update the entry — that is a legitimate refresh.
fn insert_verified_peer(
    peers: &mut std::collections::HashMap<String, (NodeResources, SocketAddr)>,
    candidate: Result<(NodeResources, SocketAddr), MdnsAuthError>,
) -> bool {
    match candidate {
        Ok((node, addr)) => {
            peers.insert(node.id.clone(), (node, addr));
            true
        }
        Err(_) => false,
    }
}

fn first_socket_addr(info: &ResolvedService) -> Option<SocketAddr> {
    // Unsigned path: IPv4-only, preserving the previous behavior.
    info.get_addresses_v4()
        .into_iter()
        .next()
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), info.get_port()))
}

fn first_socket_addr_any(info: &ResolvedService) -> Option<SocketAddr> {
    // Verified path: IPv4 first, then IPv6, so a v6-only node is not
    // rejected; the address must still be in the MAC-signed list.
    info.get_addresses_v4()
        .into_iter()
        .next()
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), info.get_port()))
        .or_else(|| {
            info.get_addresses().iter().find_map(|ip| match ip {
                mdns_sd::ScopedIp::V6(ipv6) => {
                    Some(SocketAddr::new(IpAddr::V6(*ipv6.addr()), info.get_port()))
                }
                // Non-exhaustive enum: any other scoped form is not used.
                _ => None,
            })
        })
}

fn service_properties(info: &ResolvedService) -> Vec<(String, String)> {
    info.get_properties()
        .iter()
        .map(|property| (property.key().to_string(), property.val_str().to_string()))
        .collect()
}

fn node_from_service_info(info: &ResolvedService) -> Option<NodeResources> {
    node_from_txt_lookup(|key| info.get_property_val_str(key).map(str::to_owned))
}

fn node_to_txt_properties(node: &NodeResources) -> Vec<(String, String)> {
    let mut props = vec![
        ("id".to_string(), node.id.clone()),
        ("vram_gb".to_string(), node.vram_gb.to_string()),
        (
            "system_memory_gb".to_string(),
            node.system_memory_gb.to_string(),
        ),
        (
            "compute_capability".to_string(),
            node.compute_capability.clone(),
        ),
    ];
    if let Some(gpu_name) = &node.gpu_name {
        props.push(("gpu_name".to_string(), gpu_name.clone()));
    }
    if let Some(rpc_port) = node.rpc_port {
        props.push(("rpc_port".to_string(), rpc_port.to_string()));
    }
    if let Some(rpc_build_id) = &node.rpc_build_id {
        props.push(("rpc_build_id".to_string(), rpc_build_id.clone()));
    }
    props
}

fn node_from_txt_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<NodeResources> {
    let id = lookup("id")?;
    let vram_gb = lookup("vram_gb")?.parse().ok()?;
    let system_memory_gb = lookup("system_memory_gb")?.parse().ok()?;
    let compute_capability = lookup("compute_capability").unwrap_or_default();
    let gpu_name = lookup("gpu_name");
    let rpc_port = lookup("rpc_port").and_then(|v| v.parse().ok());
    let rpc_build_id = lookup("rpc_build_id");
    Some(NodeResources {
        id,
        vram_gb,
        system_memory_gb,
        compute_capability,
        gpu_name,
        rpc_port,
        rpc_build_id,
    })
}

/// Verify an mDNS TXT record set against a shared token and the address it
/// was resolved from. Pure/no-network: usable in tests and by integrators who
/// already have a `ResolvedService`.
///
/// The MAC covers the port, every property except `_gl_auth`, and the
/// `_gl_addrs` list; the resolved address must appear in that list. Any
/// modification to the TXT set, the port, or the address list invalidates
/// the MAC, and a re-pointed copy fails [`MdnsAuthError::AddressNotSigned`].
pub fn verify_mdns_record(
    props: &[(String, String)],
    addr: SocketAddr,
    token: &str,
    max_age_secs: u64,
) -> Result<NodeResources, MdnsAuthError> {
    let auth_value = props
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(MDNS_AUTH_KEY))
        .map(|(_, value)| value.as_str())
        .ok_or(MdnsAuthError::MissingAuthRecord)?;

    let (prefix, mac_hex) = auth_value
        .rsplit_once('|')
        .ok_or(MdnsAuthError::MalformedAuthRecord)?;
    let claim = parse_mdns_auth_prefix(prefix)?;
    if !mdns_timestamp_in_window(claim.timestamp_secs, max_age_secs) {
        return Err(MdnsAuthError::AuthTimestampOutsideWindow);
    }

    let mac = hex_decode(mac_hex).ok_or(MdnsAuthError::MalformedAuthRecord)?;
    if mac.len() != MDNS_AUTH_TAG_LEN {
        return Err(MdnsAuthError::MalformedAuthRecord);
    }

    let signed_props: Vec<(String, String)> = props
        .iter()
        .filter(|(key, _)| !key.eq_ignore_ascii_case(MDNS_AUTH_KEY))
        .cloned()
        .collect();

    let canonical = canonical_mdns_props(&signed_props);
    let valid = verify_hmac_sha256(
        token.as_bytes(),
        &[
            MDNS_AUTH_DOMAIN,
            &addr.port().to_le_bytes(),
            prefix.as_bytes(),
            &canonical,
        ],
        &mac,
    );
    if !valid {
        return Err(MdnsAuthError::AuthTagMismatch);
    }

    let addrs = signed_props
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(MDNS_ADDRS_KEY))
        .map(|(_, value)| value.as_str())
        .ok_or(MdnsAuthError::MalformedAuthRecord)?;
    let signed_addrs = addrs
        .split(',')
        .map(|addr| addr.parse::<IpAddr>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| MdnsAuthError::MalformedAuthRecord)?;
    if signed_addrs.is_empty() || signed_addrs.len() > MDNS_AUTH_MAX_ADDRESSES {
        return Err(MdnsAuthError::MalformedAuthRecord);
    }

    // Binding: the address we actually reached must be one the signer listed.
    if !signed_addrs.iter().any(|signed| signed == &addr.ip()) {
        return Err(MdnsAuthError::AddressNotSigned);
    }

    let lookup = |key: &str| {
        if key.eq_ignore_ascii_case(MDNS_AUTH_KEY) {
            return None;
        }
        signed_props
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.clone())
    };
    node_from_txt_lookup(lookup).ok_or(MdnsAuthError::InvalidNodeResources)
}

struct MdnsAuthClaim {
    timestamp_secs: u64,
}

fn parse_mdns_auth_prefix(prefix: &str) -> Result<MdnsAuthClaim, MdnsAuthError> {
    let parts: Vec<&str> = prefix.split('|').collect();
    // `v2|<unix_secs>|<nonce_hex32>` — the MAC covers this prefix plus the
    // signed property set (which includes `_gl_addrs`) and the port.
    if parts.len() != 3 || parts[0] != MDNS_AUTH_VERSION {
        return Err(MdnsAuthError::MalformedAuthRecord);
    }
    let timestamp_secs = parts[1]
        .parse::<u64>()
        .map_err(|_| MdnsAuthError::MalformedAuthRecord)?;
    // parts[2] is the nonce hex; it is MAC-covered (it is in the prefix) and
    // is not otherwise used, so its format does not need separate validation.
    let _ = parts[2];
    Ok(MdnsAuthClaim { timestamp_secs })
}

fn mdns_timestamp_in_window(timestamp_secs: u64, max_age_secs: u64) -> bool {
    let now = current_unix_timestamp_secs();
    if now >= timestamp_secs {
        now - timestamp_secs <= max_age_secs
    } else {
        // A future-dated record may only skew slightly; otherwise a forged
        // "now + 10 years" timestamp would remain valid for a decade.
        timestamp_secs - now <= MDNS_AUTH_MAX_FUTURE_SKEW_SECS
    }
}

/// Deterministic, unambiguous encoding of the signed property set: count, then
/// each (key, value) sorted by key bytes with u32 length prefixes.
fn canonical_mdns_props(signed_props: &[(String, String)]) -> Vec<u8> {
    let mut input = Vec::with_capacity(256);
    input.extend_from_slice(&(signed_props.len() as u32).to_le_bytes());
    let mut sorted: Vec<&(String, String)> = signed_props.iter().collect();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (key, value) in sorted {
        input.extend_from_slice(&(key.len() as u32).to_le_bytes());
        input.extend_from_slice(key.as_bytes());
        input.extend_from_slice(&(value.len() as u32).to_le_bytes());
        input.extend_from_slice(value.as_bytes());
    }
    input
}

fn build_mdns_auth_value(
    port: u16,
    token: &str,
    signed_props: &[(String, String)],
    timestamp_secs: u64,
    nonce: u128,
) -> Result<String, MdnsAuthError> {
    let prefix = format!(
        "{MDNS_AUTH_VERSION}|{timestamp_secs}|{nonce_hex}",
        nonce_hex = hex_encode(&nonce.to_le_bytes())
    );
    let canonical = canonical_mdns_props(signed_props);
    let mac = hmac_sha256(
        token.as_bytes(),
        &[
            MDNS_AUTH_DOMAIN,
            &port.to_le_bytes(),
            prefix.as_bytes(),
            &canonical,
        ],
    );
    let value = format!("{prefix}|{}", hex_encode(&mac));
    if value.len() > 255 {
        return Err(MdnsAuthError::MalformedAuthRecord);
    }
    Ok(value)
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; MDNS_AUTH_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key setup for mDNS auth failed");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn verify_hmac_sha256(key: &[u8], parts: &[&[u8]], expected: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key setup for mDNS auth failed");
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(expected).is_ok()
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(input.len() / 2);
    for pair in bytes.chunks(2) {
        let high = hex_nibble(*pair.first()?)?;
        let low = hex_nibble(*pair.get(1)?)?;
        out.push((high << 4) | low);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn current_unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_nonce() -> u128 {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    u128::from_le_bytes(bytes)
}

/// Addresses the advertiser can sign: the source address the kernel would use
/// for outbound traffic per family (UDP `connect` only selects a route; no
/// packet is sent). Returns at most `MDNS_AUTH_MAX_ADDRESSES` entries, IPv4
/// first.
fn local_addresses() -> Vec<IpAddr> {
    let mut addrs = Vec::new();

    if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        // Documentation-range address: pure route selection, no traffic.
        if socket.connect(("192.0.2.1", 9)).is_ok() {
            if let Ok(local) = socket.local_addr() {
                push_unique(&mut addrs, local.ip());
            }
        }
    }

    if let Ok(socket) = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)) {
        if socket.connect(("2001:db8::1", 9)).is_ok() {
            if let Ok(local) = socket.local_addr() {
                push_unique(&mut addrs, local.ip());
            }
        }
    }

    addrs.truncate(MDNS_AUTH_MAX_ADDRESSES);
    addrs
}

fn push_unique(addrs: &mut Vec<IpAddr>, addr: IpAddr) {
    if !addrs.contains(&addr) {
        addrs.push(addr);
    }
}

/// mDNS instance names conventionally avoid raw dots (the DNS label
/// separator) — collapse them so an id containing one doesn't produce a
/// confusing on-wire label.
fn sanitize_instance_name(id: &str) -> String {
    id.replace('.', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_from(props: &[(String, String)]) -> impl Fn(&str) -> Option<String> + '_ {
        move |key: &str| props.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn txt_roundtrip_preserves_node_fields() {
        let node = NodeResources::new("node-a", 24.0, 64.0, "8.9", Some("RTX 4090".to_string()));
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.id, node.id);
        assert_eq!(decoded.vram_gb, node.vram_gb);
        assert_eq!(decoded.system_memory_gb, node.system_memory_gb);
        assert_eq!(decoded.compute_capability, node.compute_capability);
        assert_eq!(decoded.gpu_name, node.gpu_name);
    }

    #[test]
    fn txt_roundtrip_without_gpu_name() {
        let node = NodeResources::new("node-b", 8.0, 16.0, "7.5", None);
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.gpu_name, None);
    }

    #[test]
    fn txt_roundtrip_preserves_rpc_port() {
        let node = NodeResources::new("node-c", 12.0, 32.0, "8.6", None).with_rpc_port(50052);
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.rpc_port, Some(50052));
    }

    #[test]
    fn txt_roundtrip_without_rpc_port() {
        let node = NodeResources::new("node-d", 8.0, 16.0, "7.5", None);
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.rpc_port, None);
    }

    #[test]
    fn txt_roundtrip_preserves_rpc_build_id() {
        let node =
            NodeResources::new("node-e", 12.0, 32.0, "8.6", None).with_rpc_build_id("da296d6");
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.rpc_build_id, Some("da296d6".to_string()));
    }

    #[test]
    fn txt_roundtrip_without_rpc_build_id() {
        let node = NodeResources::new("node-f", 8.0, 16.0, "7.5", None);
        let props = node_to_txt_properties(&node);
        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("decode");

        assert_eq!(decoded.rpc_build_id, None);
    }

    #[test]
    fn decode_fails_gracefully_on_missing_required_field() {
        // No "id" key present.
        let props = vec![("vram_gb".to_string(), "8.0".to_string())];
        assert!(node_from_txt_lookup(lookup_from(&props)).is_none());
    }

    #[test]
    fn sanitize_instance_name_collapses_dots() {
        assert_eq!(
            sanitize_instance_name("workstation.local"),
            "workstation-local"
        );
        assert_eq!(sanitize_instance_name("node-a"), "node-a");
    }

    // ---- authenticated mDNS records ----

    fn ipv4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    /// Build a TXT set exactly as the advertiser would: node fields, the
    /// MAC-signed address list, then the `_gl_auth` trailer over them.
    fn signed_record(
        node: &NodeResources,
        addrs: &[IpAddr],
        port: u16,
        token: &str,
        timestamp_secs: u64,
        nonce: u128,
    ) -> Vec<(String, String)> {
        let mut properties = node_to_txt_properties(node);
        properties.push((
            MDNS_ADDRS_KEY.to_string(),
            addrs
                .iter()
                .map(|addr| addr.to_string())
                .collect::<Vec<_>>()
                .join(","),
        ));
        let auth = build_mdns_auth_value(port, token, &properties, timestamp_secs, nonce)
            .expect("build auth");
        properties.push((MDNS_AUTH_KEY.to_string(), auth));
        properties
    }

    #[test]
    fn mdns_verified_record_accepts_signed_address_and_fields() {
        let node = NodeResources::new("node-a", 24.0, 64.0, "8.9", Some("RTX 4090".to_string()))
            .with_rpc_port(50052)
            .with_rpc_build_id("da296d6");
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
        );
        let addr = SocketAddr::new(ipv4(192, 168, 1, 10), 50052);

        let verified = verify_mdns_record(&props, addr, "secret", MDNS_AUTH_MAX_AGE_SECS)
            .expect("signed record must verify");

        assert_eq!(verified.id, "node-a");
        assert_eq!(verified.vram_gb, 24.0);
        assert_eq!(verified.system_memory_gb, 64.0);
        assert_eq!(verified.compute_capability, "8.9");
        assert_eq!(verified.gpu_name, Some("RTX 4090".to_string()));
        assert_eq!(verified.rpc_port, Some(50052));
        assert_eq!(verified.rpc_build_id, Some("da296d6".to_string()));
    }

    #[test]
    fn mdns_verified_record_accepts_ipv6_address() {
        let node = NodeResources::new("node-v6", 8.0, 16.0, "7.5", None);
        let addr_ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let props = signed_record(
            &node,
            &[addr_ip],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0xfeed_face_dead_beef_0123_4567_89ab_cdef,
        );
        let addr = SocketAddr::new(addr_ip, 50052);

        let verified = verify_mdns_record(&props, addr, "secret", MDNS_AUTH_MAX_AGE_SECS)
            .expect("IPv6-signed record must verify");
        assert_eq!(verified.id, "node-v6");
    }

    #[test]
    fn mdns_accepts_any_signed_address_in_list() {
        let node = NodeResources::new("node-multi", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10), ipv4(192, 168, 1, 11)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00,
        );

        // Either signed address must verify when it is the one reached.
        for ip in [ipv4(192, 168, 1, 10), ipv4(192, 168, 1, 11)] {
            assert!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ip, 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                )
                .is_ok(),
                "signed address {ip} must verify"
            );
        }

        // An address that was never signed must not, even though it is on the
        // same subnet.
        assert!(matches!(
            verify_mdns_record(
                &props,
                SocketAddr::new(ipv4(192, 168, 1, 12), 50052),
                "secret",
                MDNS_AUTH_MAX_AGE_SECS
            ),
            Err(MdnsAuthError::AddressNotSigned)
        ));
    }

    #[test]
    fn mdns_rejects_unsigned_record_when_enforced() {
        let node = NodeResources::new("node-unsigned", 8.0, 16.0, "7.5", None);
        let props = node_to_txt_properties(&node);
        let addr = SocketAddr::new(ipv4(192, 168, 1, 20), 50052);

        assert!(
            matches!(
                verify_mdns_record(&props, addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::MissingAuthRecord)
            ),
            "unsigned record must be rejected when enforcement is on"
        );
    }

    #[test]
    fn mdns_rejects_txt_ip_mismatch() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x1111_2222_3333_4444_5555_6666_7777_8888,
        );
        let rogue_addr = SocketAddr::new(ipv4(192, 168, 1, 99), 50052);

        assert!(
            matches!(
                verify_mdns_record(&props, rogue_addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::AddressNotSigned)
            ),
            "re-pointed TXT must fail the address binding"
        );
    }

    #[test]
    fn mdns_rejects_modified_txt_property() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let mut props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x5566_7788_99aa_bbcc_ddee_ff00_1122_3344,
        );
        // Swap the advertised VRAM for a larger one without re-signing.
        match props.iter_mut().find(|(k, _)| k == "vram_gb") {
            Some((_, value)) => *value = "9999.0".to_string(),
            None => panic!("vram_gb missing"),
        }

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "modified property must fail the MAC"
        );
    }

    #[test]
    fn mdns_rejects_modified_address_list() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let mut props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x0a0b_0c0d_0e0f_1011_1213_1415_1617_1819,
        );
        // Attacker swaps in their own address but keeps the original MAC.
        match props.iter_mut().find(|(k, _)| k == MDNS_ADDRS_KEY) {
            Some((_, value)) => *value = ipv4(192, 168, 1, 99).to_string(),
            None => panic!("_gl_addrs missing"),
        }

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 99), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "the address list is MAC-bound"
        );
    }

    #[test]
    fn mdns_rejects_wrong_token() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "correct-token",
            current_unix_timestamp_secs(),
            0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100,
        );

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "wrong-token",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "wrong token must fail the MAC"
        );
    }

    #[test]
    fn mdns_rejects_stale_and_future_timestamps() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let now = current_unix_timestamp_secs();

        let stale = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            now - MDNS_AUTH_MAX_AGE_SECS - 1,
            0x1010_1010_1010_1010_1010_1010_1010_1010,
        );
        assert!(
            matches!(
                verify_mdns_record(
                    &stale,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTimestampOutsideWindow)
            ),
            "stale record must be rejected"
        );

        let future = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            now + MDNS_AUTH_MAX_FUTURE_SKEW_SECS + 1,
            0x2020_2020_2020_2020_2020_2020_2020_2020,
        );
        assert!(
            matches!(
                verify_mdns_record(
                    &future,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTimestampOutsideWindow)
            ),
            "far-future record must be rejected"
        );
    }

    #[test]
    fn mdns_accepts_record_just_inside_age_window() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs() - MDNS_AUTH_MAX_AGE_SECS + 1,
            0x3030_3030_3030_3030_3030_3030_3030_3030,
        );
        assert!(
            verify_mdns_record(
                &props,
                SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                "secret",
                MDNS_AUTH_MAX_AGE_SECS
            )
            .is_ok(),
            "record just inside the max-age window must verify"
        );
    }

    #[test]
    fn mdns_rejects_added_property() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let mut props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x4040_4040_4040_4040_4040_4040_4040_4040,
        );
        props.push(("extra".to_string(), "untrusted".to_string()));

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "the MAC covers the complete TXT set; adding a property invalidates it"
        );
    }

    #[test]
    fn mdns_rejects_modified_timestamp_in_auth_prefix() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let mut props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x5152_5354_5556_5758_595a_5b5c_5d5e_5f60,
        );
        if let Some((_, value)) = props.iter_mut().find(|(k, _)| k == MDNS_AUTH_KEY) {
            let mut parts = value.splitn(3, '|');
            assert_eq!(parts.next(), Some("v2"));
            let ts = parts.next().expect("timestamp");
            let rest = parts.next().expect("rest");
            // Bump the timestamp by 1s: still inside the window, so any
            // rejection must come from the MAC no longer covering it.
            let bumped = ts.parse::<u64>().expect("timestamp parses").wrapping_add(1);
            *value = format!("v2|{bumped}|{rest}");
        } else {
            panic!("_gl_auth missing");
        }

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50052),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "the timestamp is MAC-covered"
        );
    }

    #[test]
    fn mdns_rejects_malformed_auth_values() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let addr = SocketAddr::new(ipv4(192, 168, 1, 10), 50052);

        // No _gl_auth at all.
        let mut no_auth = node_to_txt_properties(&node);
        no_auth.push((
            MDNS_ADDRS_KEY.to_string(),
            ipv4(192, 168, 1, 10).to_string(),
        ));
        assert!(
            matches!(
                verify_mdns_record(&no_auth, addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::MissingAuthRecord)
            ),
            "missing _gl_auth must be rejected"
        );

        // Truncated _gl_auth trailer.
        let mut truncated_auth = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x6162_6364_6566_6061_6263_6465_6660_6162,
        );
        if let Some((_, value)) = truncated_auth.iter_mut().find(|(k, _)| k == MDNS_AUTH_KEY) {
            value.truncate(value.len() - 4);
        } else {
            panic!("_gl_auth missing");
        }
        assert!(
            matches!(
                verify_mdns_record(&truncated_auth, addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::MalformedAuthRecord)
            ),
            "truncated auth trailer must be rejected as malformed"
        );

        // Removing the signed address list invalidates the MAC.
        let mut no_addrs = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x7172_7374_7576_7778_797a_7b7c_7d7e_7f80,
        );
        no_addrs.retain(|(key, _)| key != MDNS_ADDRS_KEY);
        assert!(
            matches!(
                verify_mdns_record(&no_addrs, addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "removing the signed address list invalidates the MAC"
        );

        // A syntactically malformed address list with a valid MAC over that
        // malformed value must be rejected as malformed, not trusted.
        let mut malformed_addrs = node_to_txt_properties(&node);
        malformed_addrs.push((MDNS_ADDRS_KEY.to_string(), "not-an-ip".to_string()));
        let auth = build_mdns_auth_value(
            50052,
            "secret",
            &malformed_addrs,
            current_unix_timestamp_secs(),
            0x8283_8485_8687_8889_8a8b_8c8d_8e8f_9091,
        )
        .expect("build auth over malformed addrs");
        malformed_addrs.push((MDNS_AUTH_KEY.to_string(), auth));
        assert!(
            matches!(
                verify_mdns_record(&malformed_addrs, addr, "secret", MDNS_AUTH_MAX_AGE_SECS),
                Err(MdnsAuthError::MalformedAuthRecord)
            ),
            "malformed address list must be rejected"
        );
    }

    #[test]
    fn mdns_rejects_record_signed_for_different_port() {
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x8182_8384_8586_8788_898a_8b8c_8d8e_8f90,
        );

        assert!(
            matches!(
                verify_mdns_record(
                    &props,
                    SocketAddr::new(ipv4(192, 168, 1, 10), 50053),
                    "secret",
                    MDNS_AUTH_MAX_AGE_SECS
                ),
                Err(MdnsAuthError::AuthTagMismatch)
            ),
            "the service port is MAC-bound"
        );
    }

    #[test]
    fn mdns_auth_values_fit_txt_string_limits() {
        let addrs = vec![
            ipv4(192, 168, 1, 10),
            ipv4(192, 168, 1, 11),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6("2001:db8::1".parse().unwrap()),
        ];
        let node = NodeResources::new("node-a", 12.0, 32.0, "8.6", None);
        let props = signed_record(
            &node,
            &addrs,
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0x9192_9394_9596_9798_999a_9b9c_9d9e_9f00,
        );

        let auth = props
            .iter()
            .find(|(k, _)| k == MDNS_AUTH_KEY)
            .map(|(_, v)| v.as_str())
            .expect("_gl_auth present");
        let addrs_value = props
            .iter()
            .find(|(k, _)| k == MDNS_ADDRS_KEY)
            .map(|(_, v)| v.as_str())
            .expect("_gl_addrs present");
        assert!(
            auth.len() <= 255,
            "auth value too long for one TXT string: {}",
            auth.len()
        );
        assert!(
            addrs_value.len() <= 255,
            "address list too long for one TXT string: {}",
            addrs_value.len()
        );
    }

    #[test]
    fn mdns_legacy_decoder_ignores_auth_keys() {
        // A peer running an older build ignores unknown TXT keys, so the
        // signed record must still decode into the same node resources (and
        // the signature must not break the plain TXT round-trip).
        let node = NodeResources::new("node-old", 12.0, 32.0, "8.6", None).with_rpc_port(50052);
        let props = signed_record(
            &node,
            &[ipv4(192, 168, 1, 10)],
            50052,
            "secret",
            current_unix_timestamp_secs(),
            0xaaaaaaaa_aaaaaaaa_aaaaaaaa_aaaaaaaa,
        );

        let decoded = node_from_txt_lookup(lookup_from(&props)).expect("legacy decode");
        assert_eq!(decoded.id, "node-old");
        assert_eq!(decoded.rpc_port, Some(50052));
        assert_eq!(decoded.gpu_name, None);
    }

    #[test]
    fn unverified_duplicate_does_not_override_verified_peer() {
        let mut peers: std::collections::HashMap<String, (NodeResources, SocketAddr)> =
            std::collections::HashMap::new();
        let valid = NodeResources::new("node-a", 24.0, 64.0, "8.9", None);
        let valid_addr = SocketAddr::new(ipv4(192, 168, 1, 10), 50052);
        assert!(insert_verified_peer(&mut peers, Ok((valid, valid_addr))));

        // A rogue responder claiming the same node id but failing verification
        // (e.g. re-pointed TXT with its own IP) must not replace the valid
        // entry.
        assert!(!insert_verified_peer(
            &mut peers,
            Err(MdnsAuthError::AddressNotSigned)
        ));

        let (node, addr) = peers.get("node-a").expect("verified peer retained");
        assert_eq!(node.vram_gb, 24.0);
        assert_eq!(*addr, valid_addr);
    }

    #[test]
    fn verified_duplicate_updates_peer_address() {
        let mut peers: std::collections::HashMap<String, (NodeResources, SocketAddr)> =
            std::collections::HashMap::new();
        let first = NodeResources::new("node-a", 24.0, 64.0, "8.9", None);
        let first_addr = SocketAddr::new(ipv4(192, 168, 1, 10), 50052);
        assert!(insert_verified_peer(
            &mut peers,
            Ok((first.clone(), first_addr))
        ));

        // Legitimate re-announcement on a new address (same node id, verified).
        let second_addr = SocketAddr::new(ipv4(192, 168, 1, 11), 50052);
        assert!(insert_verified_peer(&mut peers, Ok((first, second_addr))));

        let (_, addr) = peers.get("node-a").expect("peer present");
        assert_eq!(*addr, second_addr);
    }

    #[test]
    fn local_addresses_returns_at_most_cap_and_unique() {
        let addrs = local_addresses();
        assert!(addrs.len() <= MDNS_AUTH_MAX_ADDRESSES);
        let mut sorted = addrs.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(addrs.len(), sorted.len(), "local_addresses must be unique");
    }
}
