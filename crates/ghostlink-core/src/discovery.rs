//! UDP discovery fallback for mixed LAN environments.
//!
//! This module provides a lightweight broadcast path that can coexist with
//! raw L2 discovery. Frames retain the same binary payload format.
//!
//! # Security model (spoofing / replay)
//!
//! * **v2 auth (HMAC-SHA256).** When an `auth_token` is configured, the wire
//!   format is `frame || "GL" || version(1) || timestamp_le(u64) ||
//!   nonce(16) || HMAC-SHA256(32)`. The MAC covers the frame bytes plus the
//!   marker, protocol version, timestamp and nonce, and is verified with a
//!   constant-time comparison. A peer without the token cannot forge, modify
//!   or replay-with-modification a datagram.
//! * **Timestamp skew.** Datagrams older or newer than
//!   `DISCOVERY_AUTH_MAX_SKEW_SECS` (30s) in either direction are rejected
//!   before the MAC is checked (the timestamp itself is MAC'd, so this only
//!   bounds how long a captured datagram stays usable). It bounds replay; it
//!   does not provide freshness beyond that window.
//! * **Replay.** Each decoder instance owns a `ReplayCache` of up to
//!   `DISCOVERY_NONCE_CACHE_CAPACITY` (4096) nonces, FIFO-evicted. The nonce
//!   is inserted only *after* the MAC verifies, so forged datagrams cannot
//!   poison or pre-fill the cache. Scope: the cache is per call/process and
//!   per listener instance (`broadcast_and_collect`, `respond_once`, or one
//!   `serve_discovery*` loop) — it is not shared across sockets, processes or
//!   restarts. A long-lived listener rejects repeats; a process restart (or
//!   a second listener) has empty nonce state, so a datagram captured within
//!   the 30s window can be replayed then. Closing that fully needs
//!   durable/shared nonce state (or a session/timestamp-based protocol),
//!   which is deliberately out of scope here.
//! * **Legacy CRC32.** Opt-in (`allow_legacy_crc32`, default `false`) for
//!   migration only. It is a 32-bit checksum keyed with the token, not a
//!   cryptographic MAC: it is linear and not collision/PRF resistant, so it
//!   must not be treated as authentication. When enabled it is a downgrade
//!   path and should be removed once all peers speak v2.
//! * **Max datagram.** `max_datagram_size` (default 2048) is enforced before
//!   any parsing, and the receive buffer is sized `max + 1` so an oversized
//!   datagram is rejected rather than truncated into something that might
//!   decode. Truncated datagrams fail the auth-length/CRC checks.
//! * **Rate limiting: none.** There is no per-source or global token bucket.
//!   The replay cache bounds some abuse but a peer flooding *valid* datagrams
//!   (or a compromised sender) can still evict FIFO entries and consume CPU;
//!   forged datagrams are rejected before touching the cache. This is a
//!   residual DoS risk, not a spoofing protection.
//! * **Default (no token).** `enforce_auth` defaults to `false`, so unauthenticated
//!   frames are accepted — the zero-config/dev behavior, preserved. Setting
//!   `enforce_auth = true` without a token is a hard config error (fail
//!   closed), as is a `max_datagram_size` outside 1..=65535.
//!
//! Replay protection is only as strong as the nonce cache's lifetime: keep a
//! single long-lived listener per node rather than starting a new
//! `respond_once`/`serve_discovery` per request if replay resistance matters.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;

use crc32fast::Hasher;

use crate::protocol::{DiscoveryFrame, FrameKind, NodeResources};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryDropCounters {
    pub malformed: usize,
    pub auth_mismatch: usize,
    pub unsupported_kind: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryServeStats {
    pub replies_sent: usize,
    pub drops: DiscoveryDropCounters,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DatagramDecodeError {
    DatagramTooShortForAuth,
    DatagramTooLarge,
    InvalidAuthTrailerLength,
    UnsupportedAuthProtocolVersion(u8),
    AuthTimestampOutsideWindow,
    ReplayNonceDetected,
    AuthTagMismatch,
    FrameDecode(String),
}

impl std::fmt::Display for DatagramDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DatagramTooShortForAuth => {
                write!(f, "discovery datagram too short for auth trailer")
            }
            Self::DatagramTooLarge => write!(f, "discovery datagram exceeds max_datagram_size"),
            Self::InvalidAuthTrailerLength => write!(f, "invalid auth trailer length"),
            Self::UnsupportedAuthProtocolVersion(version) => {
                write!(f, "unsupported discovery auth protocol version {version}")
            }
            Self::AuthTimestampOutsideWindow => {
                write!(
                    f,
                    "discovery datagram auth timestamp outside allowed window"
                )
            }
            Self::ReplayNonceDetected => {
                write!(f, "discovery datagram replay nonce detected")
            }
            Self::AuthTagMismatch => write!(f, "discovery datagram auth tag mismatch"),
            Self::FrameDecode(message) => write!(f, "{message}"),
        }
    }
}

const DISCOVERY_AUTH_PROTOCOL_VERSION: u8 = 2;
const DISCOVERY_AUTH_MARKER: [u8; 2] = *b"GL";
const DISCOVERY_AUTH_TAG_LEN: usize = 32;
const DISCOVERY_NONCE_LEN: usize = 16;
const DISCOVERY_AUTH_TRAILER_LEN: usize = 2 + 1 + 8 + DISCOVERY_NONCE_LEN + DISCOVERY_AUTH_TAG_LEN;
const DISCOVERY_AUTH_MAX_SKEW_SECS: u64 = 30;
const DISCOVERY_NONCE_CACHE_CAPACITY: usize = 4096;
/// Largest UDP payload we are willing to buffer/allocate for a single
/// datagram (IPv4 UDP length field is 16 bits; 65535 is the wire maximum,
/// and no legitimate discovery frame is anywhere near it). Configured values
/// above this are rejected instead of risking a huge allocation or silently
/// truncating a datagram into a bogus frame.
const MAX_DISCOVERY_DATAGRAM_CONFIG: usize = 65535;

type HmacSha256 = Hmac<Sha256>;

#[derive(Default)]
struct ReplayCache {
    nonces: std::collections::HashSet<u128>,
    order: std::collections::VecDeque<u128>,
}

impl ReplayCache {
    fn check_and_insert(&mut self, nonce: u128) -> bool {
        if self.nonces.contains(&nonce) {
            return false;
        }

        self.nonces.insert(nonce);
        self.order.push_back(nonce);
        while self.order.len() > DISCOVERY_NONCE_CACHE_CAPACITY {
            if let Some(evicted) = self.order.pop_front() {
                self.nonces.remove(&evicted);
            }
        }

        true
    }
}

/// Default UDP discovery port.
pub const DEFAULT_DISCOVERY_PORT: u16 = 45885;

/// UDP fallback configuration for discovery broadcast and reply collection.
#[derive(Clone, Debug)]
pub struct UdpDiscoveryConfig {
    /// Local bind address used for sending and receiving replies.
    pub bind_addr: SocketAddr,
    /// Target broadcast address for join/discovery datagrams.
    pub broadcast_addr: SocketAddr,
    /// How long to wait for discovery responses.
    pub response_timeout: Duration,
    /// Optional shared token used to authenticate datagrams.
    pub auth_token: Option<String>,
    /// Require HMAC-SHA256 authentication for all incoming datagrams.
    pub enforce_auth: bool,
    /// Allow decode fallback to legacy CRC32 auth tags during migration.
    pub allow_legacy_crc32: bool,
    /// Maximum datagram size expected during receive.
    pub max_datagram_size: usize,
}

impl Default for UdpDiscoveryConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            broadcast_addr: SocketAddr::from(([255, 255, 255, 255], DEFAULT_DISCOVERY_PORT)),
            response_timeout: Duration::from_millis(750),
            auth_token: None,
            enforce_auth: false,
            allow_legacy_crc32: false,
            max_datagram_size: 2048,
        }
    }
}

/// Reject configurations that would make receive buffering ambiguous or
/// unbounded. `max_datagram_size` is the hard cap for a single datagram: the
/// receive buffer is sized `max_datagram_size + 1` so a datagram larger than
/// the cap is still read in full (and rejected) rather than truncated into
/// something that might decode as a valid frame.
fn validate_receive_config(config: &UdpDiscoveryConfig) -> Result<(), String> {
    if config.max_datagram_size == 0 || config.max_datagram_size > MAX_DISCOVERY_DATAGRAM_CONFIG {
        return Err(format!(
            "discovery config error: max_datagram_size {} is outside 1..={MAX_DISCOVERY_DATAGRAM_CONFIG}",
            config.max_datagram_size
        ));
    }
    Ok(())
}

/// True when the OS rejected `recv_from` because the datagram exceeded the
/// buffer (WSAEMSGSIZE/EMSGSIZE). On Windows this is returned as an error
/// rather than a truncated length, so callers must treat it as "drop this
/// datagram", not a fatal socket error. On Unix the read simply returns the
/// buffer length, which the caller checks separately.
fn is_datagram_too_large_error(err: &io::Error) -> bool {
    // WSAEMSGSIZE (Windows: 10040) / EMSGSIZE (Linux: 90, macOS/BSD: 40).
    // On Windows this is returned as an error rather than a truncated length,
    // so callers must treat it as "drop this datagram", not a fatal socket
    // error. On Unix the read simply returns the buffer length, which the
    // caller checks separately.
    matches!(err.raw_os_error(), Some(10040) | Some(90) | Some(40))
}

/// Broadcast a discovery frame over UDP and collect any valid replies with their source addresses.
pub fn broadcast_and_collect(
    frame: &DiscoveryFrame,
    config: &UdpDiscoveryConfig,
) -> Result<Vec<(DiscoveryFrame, SocketAddr)>, String> {
    if config.enforce_auth && config.auth_token.is_none() {
        return Err(
            "discovery config error: enforce_auth is true but no auth_token is configured; \
             refusing to run with authentication silently disabled"
                .to_string(),
        );
    }
    validate_receive_config(config)?;

    let socket = UdpSocket::bind(config.bind_addr)
        .map_err(|e| format!("failed to bind UDP discovery socket: {e}"))?;
    socket
        .set_broadcast(true)
        .map_err(|e| format!("failed to enable UDP broadcast: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| format!("failed to configure UDP read timeout: {e}"))?;

    let packet = encode_datagram(frame, config.auth_token.as_deref());
    socket
        .send_to(&packet, config.broadcast_addr)
        .map_err(|e| format!("failed to send UDP discovery datagram: {e}"))?;

    let mut peers = Vec::new();
    // +1 so an oversized datagram is read to its (capped) full length and
    // rejected by the decoder instead of being truncated into a frame that
    // might still validate.
    let mut recv_buf = vec![0_u8; config.max_datagram_size + 1];
    let deadline = Instant::now() + config.response_timeout;
    let mut replay_cache = ReplayCache::default();

    while Instant::now() < deadline {
        match socket.recv_from(&mut recv_buf) {
            Ok((read, addr)) => {
                if read > config.max_datagram_size {
                    if config.enforce_auth {
                        tracing::warn!(
                            "Secure Discovery: Dropping oversized datagram ({} bytes > max {}): {}",
                            read,
                            config.max_datagram_size,
                            addr
                        );
                    }
                    continue;
                }
                let datagram = &recv_buf[..read];

                // If enforce_auth is true but no token is provided, this is a config error.
                // In secure mode, we only accept authenticated frames from peers.
                let decode_result = decode_datagram_with_options(
                    datagram,
                    config.auth_token.as_deref(),
                    config.allow_legacy_crc32,
                    Some(&mut replay_cache),
                    config.max_datagram_size,
                );

                match decode_result {
                    Ok(decoded) => peers.push((decoded, addr)),
                    Err(err) => {
                        if config.enforce_auth {
                            tracing::warn!(
                                "Secure Discovery: Rejecting unauthenticated frame from {}: {}",
                                addr,
                                err
                            );
                        }
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(err) if is_datagram_too_large_error(&err) => continue,
            Err(err) => return Err(format!("failed while receiving UDP discovery reply: {err}")),
        }
    }

    Ok(peers)
}

/// Listen for one discovery request and reply with local node resources.
///
/// Returns the peer socket address that was replied to when a valid request is
/// received before timeout, or `None` when the wait timed out.
pub fn respond_once(
    local_node: &NodeResources,
    config: &UdpDiscoveryConfig,
) -> Result<Option<SocketAddr>, String> {
    if config.enforce_auth && config.auth_token.is_none() {
        return Err(
            "discovery config error: enforce_auth is true but no auth_token is configured; \
             refusing to run with authentication silently disabled"
                .to_string(),
        );
    }
    validate_receive_config(config)?;

    let socket = UdpSocket::bind(config.bind_addr)
        .map_err(|e| format!("failed to bind UDP discovery listener socket: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| format!("failed to configure UDP listener timeout: {e}"))?;

    let mut recv_buf = vec![0_u8; config.max_datagram_size + 1];
    let deadline = Instant::now() + config.response_timeout;
    let mut replay_cache = ReplayCache::default();

    while Instant::now() < deadline {
        let (read, peer_addr) = match socket.recv_from(&mut recv_buf) {
            Ok(parts) => parts,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(err) if is_datagram_too_large_error(&err) => continue,
            Err(err) => {
                return Err(format!(
                    "failed while waiting for UDP discovery datagram: {err}"
                ));
            }
        };

        if read > config.max_datagram_size {
            if config.enforce_auth {
                tracing::warn!(
                    "Secure Responder: Dropping oversized datagram ({} bytes > max {}): {}",
                    read,
                    config.max_datagram_size,
                    peer_addr
                );
            }
            continue;
        }

        let decode_result = decode_datagram_with_options(
            &recv_buf[..read],
            config.auth_token.as_deref(),
            config.allow_legacy_crc32,
            Some(&mut replay_cache),
            config.max_datagram_size,
        );

        let incoming = match decode_result {
            Ok(frame) => frame,
            Err(err) => {
                if config.enforce_auth {
                    tracing::warn!(
                        "Secure Responder: Dropping invalid frame from {}: {}",
                        peer_addr,
                        err
                    );
                }
                continue;
            }
        };

        if !matches!(incoming.kind, FrameKind::Join | FrameKind::Discovery) {
            continue;
        }

        let reply = DiscoveryFrame {
            kind: FrameKind::Discovery,
            node: local_node.clone(),
        };
        let encoded = encode_datagram(&reply, config.auth_token.as_deref());
        socket
            .send_to(&encoded, peer_addr)
            .map_err(|e| format!("failed to send UDP discovery reply: {e}"))?;

        return Ok(Some(peer_addr));
    }

    Ok(None)
}

/// Serve discovery requests and respond with local node resources.
///
/// When `max_replies` is `Some(n)`, the function returns after `n` successful
/// replies. When `None`, it runs indefinitely.
pub fn serve_discovery(
    local_node: &NodeResources,
    config: &UdpDiscoveryConfig,
    max_replies: Option<usize>,
) -> Result<usize, String> {
    serve_discovery_with_stats(local_node, config, max_replies).map(|stats| stats.replies_sent)
}

pub fn serve_discovery_with_stats(
    local_node: &NodeResources,
    config: &UdpDiscoveryConfig,
    max_replies: Option<usize>,
) -> Result<DiscoveryServeStats, String> {
    if config.enforce_auth && config.auth_token.is_none() {
        return Err(
            "discovery config error: enforce_auth is true but no auth_token is configured; \
             refusing to run with authentication silently disabled"
                .to_string(),
        );
    }
    validate_receive_config(config)?;

    let socket = UdpSocket::bind(config.bind_addr)
        .map_err(|e| format!("failed to bind UDP discovery listener socket: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| format!("failed to configure UDP listener timeout: {e}"))?;

    let reply = DiscoveryFrame {
        kind: FrameKind::Discovery,
        node: local_node.clone(),
    };

    let mut stats = DiscoveryServeStats::default();
    // +1 so an oversized datagram is read to its (capped) full length and
    // rejected by the decoder instead of being truncated into a frame that
    // might still validate.
    let mut recv_buf = vec![0_u8; config.max_datagram_size + 1];
    let mut replay_cache = ReplayCache::default();

    loop {
        if let Some(limit) = max_replies {
            if stats.replies_sent >= limit {
                return Ok(stats);
            }
        }

        match socket.recv_from(&mut recv_buf) {
            Ok((read, peer_addr)) => {
                if read > config.max_datagram_size {
                    stats.drops.malformed += 1;
                    continue;
                }
                match decode_datagram_with_options(
                    &recv_buf[..read],
                    config.auth_token.as_deref(),
                    config.allow_legacy_crc32,
                    Some(&mut replay_cache),
                    config.max_datagram_size,
                ) {
                    Ok(incoming)
                        if matches!(incoming.kind, FrameKind::Join | FrameKind::Discovery) =>
                    {
                        // Encode per reply so v2 auth gets a fresh timestamp and nonce.
                        let reply_bytes = encode_datagram(&reply, config.auth_token.as_deref());
                        if socket.send_to(&reply_bytes, peer_addr).is_ok() {
                            stats.replies_sent += 1;
                        }
                    }
                    Ok(_) => {
                        stats.drops.unsupported_kind += 1;
                    }
                    Err(DatagramDecodeError::AuthTagMismatch) => {
                        stats.drops.auth_mismatch += 1;
                    }
                    Err(_) => {
                        stats.drops.malformed += 1;
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(err) if is_datagram_too_large_error(&err) => {
                stats.drops.malformed += 1;
            }
            Err(err) => {
                return Err(format!(
                    "failed while receiving UDP discovery request: {err}"
                ));
            }
        }
    }
}

fn encode_datagram(frame: &DiscoveryFrame, auth_token: Option<&str>) -> Vec<u8> {
    let frame_bytes = frame.encode();
    if let Some(token) = auth_token {
        let mut datagram = frame_bytes;
        let timestamp_secs = current_unix_timestamp_secs();
        let nonce = random_nonce();
        let tag = auth_tag_v2(&datagram, token, timestamp_secs, nonce);
        datagram.extend_from_slice(&DISCOVERY_AUTH_MARKER);
        datagram.push(DISCOVERY_AUTH_PROTOCOL_VERSION);
        datagram.extend_from_slice(&timestamp_secs.to_le_bytes());
        datagram.extend_from_slice(&nonce.to_le_bytes());
        datagram.extend_from_slice(&tag);
        datagram
    } else {
        frame_bytes
    }
}

/// Test helper: encode a v2 datagram with a caller-chosen timestamp/nonce so
/// skew and replay can be exercised deterministically without sleeping.
#[cfg(test)]
fn encode_datagram_with_auth(
    frame: &DiscoveryFrame,
    auth_token: &str,
    timestamp_secs: u64,
    nonce: u128,
) -> Vec<u8> {
    let mut datagram = frame.encode();
    let tag = auth_tag_v2(&datagram, auth_token, timestamp_secs, nonce);
    datagram.extend_from_slice(&DISCOVERY_AUTH_MARKER);
    datagram.push(DISCOVERY_AUTH_PROTOCOL_VERSION);
    datagram.extend_from_slice(&timestamp_secs.to_le_bytes());
    datagram.extend_from_slice(&nonce.to_le_bytes());
    datagram.extend_from_slice(&tag);
    datagram
}

#[cfg(test)]
fn decode_datagram(
    datagram: &[u8],
    auth_token: Option<&str>,
) -> Result<DiscoveryFrame, DatagramDecodeError> {
    decode_datagram_with_options(datagram, auth_token, false, None, 2048)
}

fn decode_datagram_with_options(
    datagram: &[u8],
    auth_token: Option<&str>,
    allow_legacy_crc32: bool,
    replay_cache: Option<&mut ReplayCache>,
    max_datagram_size: usize,
) -> Result<DiscoveryFrame, DatagramDecodeError> {
    // Hard cap before any parsing: a datagram larger than the configured
    // maximum is never decoded, even if its prefix would happen to validate.
    if datagram.len() > max_datagram_size {
        return Err(DatagramDecodeError::DatagramTooLarge);
    }

    if let Some(token) = auth_token {
        let v2_result = decode_v2_auth_datagram(datagram, token, replay_cache);
        if v2_result.is_ok() {
            return v2_result;
        }

        if !allow_legacy_crc32 {
            return v2_result;
        }

        tracing::warn!(
            "Discovery auth fallback enabled: accepting legacy CRC32 checksum mode; this mode is compatibility-only and does not provide cryptographic authentication"
        );
        decode_legacy_crc32_checksum_datagram(datagram, token)
    } else {
        DiscoveryFrame::decode(datagram).map_err(DatagramDecodeError::FrameDecode)
    }
}

fn decode_v2_auth_datagram(
    datagram: &[u8],
    token: &str,
    replay_cache: Option<&mut ReplayCache>,
) -> Result<DiscoveryFrame, DatagramDecodeError> {
    if datagram.len() < DISCOVERY_AUTH_TRAILER_LEN {
        return Err(DatagramDecodeError::DatagramTooShortForAuth);
    }

    let (frame_bytes, trailer) = datagram.split_at(datagram.len() - DISCOVERY_AUTH_TRAILER_LEN);

    let marker = trailer
        .get(0..2)
        .ok_or(DatagramDecodeError::InvalidAuthTrailerLength)?;
    if marker != DISCOVERY_AUTH_MARKER {
        return Err(DatagramDecodeError::InvalidAuthTrailerLength);
    }

    let version = *trailer
        .get(2)
        .ok_or(DatagramDecodeError::InvalidAuthTrailerLength)?;
    if version != DISCOVERY_AUTH_PROTOCOL_VERSION {
        return Err(DatagramDecodeError::UnsupportedAuthProtocolVersion(version));
    }

    let timestamp_bytes: [u8; 8] = trailer
        .get(3..11)
        .ok_or(DatagramDecodeError::InvalidAuthTrailerLength)?
        .try_into()
        .map_err(|_| DatagramDecodeError::InvalidAuthTrailerLength)?;
    let timestamp_secs = u64::from_le_bytes(timestamp_bytes);
    if !timestamp_in_window(timestamp_secs) {
        return Err(DatagramDecodeError::AuthTimestampOutsideWindow);
    }

    let nonce_bytes: [u8; 16] = trailer
        .get(11..27)
        .ok_or(DatagramDecodeError::InvalidAuthTrailerLength)?
        .try_into()
        .map_err(|_| DatagramDecodeError::InvalidAuthTrailerLength)?;
    let nonce = u128::from_le_bytes(nonce_bytes);

    let received_tag = trailer
        .get(27..)
        .ok_or(DatagramDecodeError::InvalidAuthTrailerLength)?;
    // Verify the MAC before consuming the nonce from the replay cache. A
    // forged datagram must not be able to burn a nonce (which would let an
    // on-path attacker either deny service to a legitimate datagram that
    // happens to reuse it, or evict legitimate entries from the bounded
    // cache by flooding forged nonces).
    verify_auth_tag_v2(frame_bytes, token, timestamp_secs, nonce, received_tag)?;

    if let Some(cache) = replay_cache {
        if !cache.check_and_insert(nonce) {
            return Err(DatagramDecodeError::ReplayNonceDetected);
        }
    }

    DiscoveryFrame::decode(frame_bytes).map_err(DatagramDecodeError::FrameDecode)
}

fn decode_legacy_crc32_checksum_datagram(
    datagram: &[u8],
    token: &str,
) -> Result<DiscoveryFrame, DatagramDecodeError> {
    if datagram.len() < 12 {
        return Err(DatagramDecodeError::DatagramTooShortForAuth);
    }

    let (frame_bytes, tag_bytes) = datagram.split_at(datagram.len() - 4);
    let expected = legacy_crc32_checksum_tag(frame_bytes, token);
    let received = u32::from_le_bytes(
        tag_bytes
            .try_into()
            .map_err(|_| DatagramDecodeError::InvalidAuthTrailerLength)?,
    );
    if expected != received {
        return Err(DatagramDecodeError::AuthTagMismatch);
    }
    DiscoveryFrame::decode(frame_bytes).map_err(DatagramDecodeError::FrameDecode)
}

fn legacy_crc32_checksum_tag(frame_bytes: &[u8], token: &str) -> u32 {
    // Compatibility-only checksum mode for migration windows.
    // This is not a cryptographic MAC and should not be treated as strong auth.
    let mut hasher = Hasher::new();
    hasher.update(frame_bytes);
    hasher.update(token.as_bytes());
    hasher.finalize()
}

fn verify_auth_tag_v2(
    frame_bytes: &[u8],
    token: &str,
    timestamp_secs: u64,
    nonce: u128,
    received_tag: &[u8],
) -> Result<(), DatagramDecodeError> {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes())
        .expect("HMAC key setup for discovery auth failed");
    mac.update(frame_bytes);
    mac.update(&DISCOVERY_AUTH_MARKER);
    mac.update(&[DISCOVERY_AUTH_PROTOCOL_VERSION]);
    mac.update(&timestamp_secs.to_le_bytes());
    mac.update(&nonce.to_le_bytes());
    mac.verify_slice(received_tag)
        .map_err(|_| DatagramDecodeError::AuthTagMismatch)
}

fn auth_tag_v2(frame_bytes: &[u8], token: &str, timestamp_secs: u64, nonce: u128) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes())
        .expect("HMAC key setup for discovery auth failed");
    mac.update(frame_bytes);
    mac.update(&DISCOVERY_AUTH_MARKER);
    mac.update(&[DISCOVERY_AUTH_PROTOCOL_VERSION]);
    mac.update(&timestamp_secs.to_le_bytes());
    mac.update(&nonce.to_le_bytes());
    mac.finalize().into_bytes().into()
}

fn current_unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn timestamp_in_window(timestamp_secs: u64) -> bool {
    let now = current_unix_timestamp_secs();
    if now >= timestamp_secs {
        now - timestamp_secs <= DISCOVERY_AUTH_MAX_SKEW_SECS
    } else {
        timestamp_secs - now <= DISCOVERY_AUTH_MAX_SKEW_SECS
    }
}

fn random_nonce() -> u128 {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    u128::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{FrameKind, NodeResources};
    use std::thread;

    #[test]
    fn broadcast_fallback_can_send_without_responses() {
        // Bind a sink socket on loopback so send_to succeeds without requiring a
        // broadcast-capable physical interface (which may be absent on CI runners,
        // especially macOS, where sending to 255.255.255.255 returns EHOSTUNREACH).
        let sink = UdpSocket::bind("127.0.0.1:0").expect("bind sink");
        let port = sink.local_addr().expect("local addr").port();

        let frame = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-a", 24.0, 64.0, "8.9", None),
        };

        let config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(10),
            ..UdpDiscoveryConfig::default()
        };

        let result = broadcast_and_collect(&frame, &config);
        drop(sink);
        assert!(result.is_ok());
    }

    #[test]
    fn enforce_auth_without_token_is_rejected_as_config_error() {
        // enforce_auth=true with no auth_token previously fell through to the
        // unauthenticated decode path, silently accepting any well-formed frame
        // with zero authentication. That contradicts the documented contract
        // ("Require HMAC-SHA256 authentication for all incoming datagrams") and
        // must fail closed instead.
        let config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            enforce_auth: true,
            auth_token: None,
            ..UdpDiscoveryConfig::default()
        };

        let frame = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-config-error", 8.0, 16.0, "8.0", None),
        };
        assert!(broadcast_and_collect(&frame, &config).is_err());

        let node = NodeResources::new("node-config-error-listener", 8.0, 16.0, "8.0", None);
        assert!(respond_once(&node, &config).is_err());
        assert!(serve_discovery(&node, &config, Some(1)).is_err());
    }

    #[test]
    fn datagram_auth_validation_rejects_modified_data() {
        let frame = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-b", 12.0, 32.0, "8.6", None),
        };

        let mut packet = encode_datagram(&frame, Some("secret"));
        packet[3] ^= 0x1;

        let result = decode_datagram(&packet, Some("secret"));
        assert!(result.is_err());
    }

    #[test]
    fn responder_replies_to_join_request() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(400),
            auth_token: Some("token".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let sender_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(400),
            auth_token: Some("token".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let responder_cfg = responder_config.clone();
        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            respond_once(&node, &responder_cfg)
        });

        // Give the responder thread time to actually reach its socket recv
        // loop before traffic starts. 50ms was observed to be too tight under
        // system load (e.g. `cargo test --workspace` scheduling many
        // concurrent tests/processes), intermittently causing early packets
        // to arrive before the responder was listening.
        thread::sleep(Duration::from_millis(200));

        let join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-sender", 12.0, 32.0, "8.0", None),
        };
        let replies =
            broadcast_and_collect(&join, &sender_config).expect("broadcast should succeed");
        assert!(!replies.is_empty());
        assert!(replies.iter().any(
            |(reply, _)| reply.node.id == "node-listener" && reply.kind == FrameKind::Discovery
        ));

        let responded = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");
        assert!(responded.is_some());
    }

    #[test]
    fn respond_once_ignores_auth_mismatch_then_accepts_valid_request() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(700),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let responder_cfg = responder_config.clone();
        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            respond_once(&node, &responder_cfg)
        });

        // Give the responder thread time to actually reach its socket recv
        // loop before traffic starts. 50ms was observed to be too tight under
        // system load (e.g. `cargo test --workspace` scheduling many
        // concurrent tests/processes), intermittently causing early packets
        // to arrive before the responder was listening.
        thread::sleep(Duration::from_millis(200));

        let mismatch_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(100),
            auth_token: Some("wrong".to_string()),
            ..UdpDiscoveryConfig::default()
        };
        let valid_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(250),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-sender", 12.0, 32.0, "8.0", None),
        };

        let mismatch_replies =
            broadcast_and_collect(&join, &mismatch_sender).expect("mismatch send should succeed");
        assert!(mismatch_replies.is_empty());

        let valid_replies =
            broadcast_and_collect(&join, &valid_sender).expect("valid send should succeed");
        assert!(valid_replies
            .iter()
            .any(|(reply, _)| reply.node.id == "node-listener"));

        let responded = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");
        assert!(responded.is_some());
    }

    #[test]
    fn broadcast_collects_multiple_replies_in_single_window() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder = thread::spawn(move || {
            let socket = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], port)))
                .expect("bind burst responder");
            socket
                .set_read_timeout(Some(Duration::from_millis(700)))
                .expect("set timeout");

            let mut recv_buf = vec![0_u8; 1024];
            let (read, peer_addr) = socket.recv_from(&mut recv_buf).expect("recv request");
            let incoming = decode_datagram(&recv_buf[..read], Some("secret"))
                .expect("decode incoming datagram");
            assert_eq!(incoming.kind, FrameKind::Join);

            for node_id in ["node-a", "node-b"] {
                let reply = DiscoveryFrame {
                    kind: FrameKind::Discovery,
                    node: NodeResources::new(node_id, 16.0, 32.0, "8.6", None),
                };
                let packet = encode_datagram(&reply, Some("secret"));
                socket
                    .send_to(&packet, peer_addr)
                    .expect("send reply datagram");
            }
        });

        // Give the responder thread time to actually reach its socket recv
        // loop before traffic starts. 50ms was observed to be too tight under
        // system load (e.g. `cargo test --workspace` scheduling many
        // concurrent tests/processes), intermittently causing early packets
        // to arrive before the responder was listening.
        thread::sleep(Duration::from_millis(200));

        let sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(250),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };
        let join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-sender", 12.0, 24.0, "8.0", None),
        };

        let replies = broadcast_and_collect(&join, &sender).expect("broadcast should succeed");
        assert!(replies.iter().any(|(reply, _)| reply.node.id == "node-a"));
        assert!(replies.iter().any(|(reply, _)| reply.node.id == "node-b"));

        responder.join().expect("responder join");
    }

    #[test]
    fn serve_discovery_with_stats_tracks_drop_reasons() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(1500),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let responder_cfg = responder_config.clone();
        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            serve_discovery_with_stats(&node, &responder_cfg, Some(1))
        });

        // Give the responder thread time to actually reach its socket recv
        // loop before traffic starts. 50ms was observed to be too tight under
        // system load (e.g. `cargo test --workspace` scheduling many
        // concurrent tests/processes), intermittently causing early packets
        // to arrive before the responder was listening.
        thread::sleep(Duration::from_millis(200));

        let raw_sender =
            UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind raw sender");
        raw_sender
            .send_to(
                &[0xaa, 0xbb, 0xcc],
                SocketAddr::from(([127, 0, 0, 1], port)),
            )
            .expect("send malformed datagram");

        let mismatch_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(120),
            auth_token: Some("wrong".to_string()),
            ..UdpDiscoveryConfig::default()
        };
        let valid_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(200),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let mismatch_join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-mismatch", 8.0, 16.0, "8.0", None),
        };
        let unsupported = DiscoveryFrame {
            kind: FrameKind::Attestation,
            node: NodeResources::new("node-unsupported", 8.0, 16.0, "8.0", None),
        };
        let valid_join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-valid", 8.0, 16.0, "8.0", None),
        };

        let mismatch_replies =
            broadcast_and_collect(&mismatch_join, &mismatch_sender).expect("send mismatch join");
        assert!(mismatch_replies.is_empty());

        let unsupported_replies =
            broadcast_and_collect(&unsupported, &valid_sender).expect("send unsupported frame");
        assert!(unsupported_replies.is_empty());

        let valid_replies = broadcast_and_collect(&valid_join, &valid_sender).expect("send join");
        assert!(!valid_replies.is_empty());

        let stats = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");

        assert_eq!(stats.replies_sent, 1);
        assert!(stats.drops.malformed >= 1);
        assert!(stats.drops.auth_mismatch >= 1);
        assert!(stats.drops.unsupported_kind >= 1);
    }

    #[test]
    fn respond_once_survives_mixed_traffic_soak_before_valid_join() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(6000),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let responder_cfg = responder_config.clone();
        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            respond_once(&node, &responder_cfg)
        });

        // Give the responder thread time to actually reach its socket recv
        // loop before traffic starts. 50ms was observed to be too tight under
        // system load (e.g. `cargo test --workspace` scheduling many
        // concurrent tests/processes), intermittently causing early packets
        // to arrive before the responder was listening.
        thread::sleep(Duration::from_millis(200));

        let raw_sender =
            UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind raw sender");
        for _ in 0..24 {
            raw_sender
                .send_to(&[0xde, 0xad], SocketAddr::from(([127, 0, 0, 1], port)))
                .expect("send malformed datagram");
        }

        let wrong_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            // Was 45ms; bumped for headroom under system load. This waits
            // out the full timeout each call (no reply is expected for a
            // bad-auth frame), so a tighter value only saved wall-clock time
            // in the success case at the cost of false failures under load.
            response_timeout: Duration::from_millis(150),
            auth_token: Some("wrong".to_string()),
            ..UdpDiscoveryConfig::default()
        };
        let valid_sender = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            broadcast_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            // Was 260ms; bumped alongside the startup sleep/wrong_sender
            // timeout above for the same load-headroom reason.
            response_timeout: Duration::from_millis(500),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let wrong_join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-wrong", 8.0, 16.0, "8.0", None),
        };
        for _ in 0..4 {
            let replies =
                broadcast_and_collect(&wrong_join, &wrong_sender).expect("send wrong join frame");
            assert!(replies.is_empty());
        }

        let valid_join = DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new("node-valid", 8.0, 16.0, "8.0", None),
        };
        let valid_replies =
            broadcast_and_collect(&valid_join, &valid_sender).expect("send valid join frame");
        assert!(valid_replies
            .iter()
            .any(|(reply, _)| reply.node.id == "node-listener"));

        let responded = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");
        assert!(responded.is_some());
    }
}

#[cfg(test)]
mod auth_hardening_tests {
    use super::*;
    use std::thread;

    fn frame(id: &str) -> DiscoveryFrame {
        DiscoveryFrame {
            kind: FrameKind::Join,
            node: NodeResources::new(id, 12.0, 32.0, "8.6", None),
        }
    }

    fn valid_datagram(token: &str) -> Vec<u8> {
        encode_datagram(&frame("node-valid"), Some(token))
    }

    #[test]
    fn valid_v2_datagram_is_accepted() {
        let datagram = valid_datagram("correct horse battery staple");
        let decoded = decode_datagram(&datagram, Some("correct horse battery staple"))
            .expect("valid v2 datagram must decode");
        assert_eq!(decoded.node.id, "node-valid");
        assert_eq!(decoded.kind, FrameKind::Join);
    }

    #[test]
    fn replayed_nonce_is_rejected() {
        let datagram = valid_datagram("secret");
        let mut cache = ReplayCache::default();

        assert!(decode_datagram_with_options(
            &datagram,
            Some("secret"),
            false,
            Some(&mut cache),
            2048
        )
        .is_ok());

        match decode_datagram_with_options(&datagram, Some("secret"), false, Some(&mut cache), 2048)
        {
            Err(DatagramDecodeError::ReplayNonceDetected) => {}
            other => panic!("expected replay rejection, got {other:?}"),
        }
    }

    #[test]
    fn timestamp_outside_skew_is_rejected() {
        let now = current_unix_timestamp_secs();

        let stale = encode_datagram_with_auth(
            &frame("node-stale"),
            "secret",
            now - DISCOVERY_AUTH_MAX_SKEW_SECS - 1,
            random_nonce(),
        );
        assert!(matches!(
            decode_datagram(&stale, Some("secret")),
            Err(DatagramDecodeError::AuthTimestampOutsideWindow)
        ));

        let future = encode_datagram_with_auth(
            &frame("node-future"),
            "secret",
            now + DISCOVERY_AUTH_MAX_SKEW_SECS + 1,
            random_nonce(),
        );
        assert!(matches!(
            decode_datagram(&future, Some("secret")),
            Err(DatagramDecodeError::AuthTimestampOutsideWindow)
        ));

        // Exactly at the skew boundary is still accepted (documented
        // inclusive window); this also guards against an off-by-one that
        // would break legitimate packets under clock jitter.
        let boundary = encode_datagram_with_auth(
            &frame("node-boundary"),
            "secret",
            now - DISCOVERY_AUTH_MAX_SKEW_SECS,
            random_nonce(),
        );
        assert!(decode_datagram(&boundary, Some("secret")).is_ok());
    }

    #[test]
    fn wrong_mac_is_rejected() {
        let mut datagram = valid_datagram("secret");
        let tag_start = datagram.len() - DISCOVERY_AUTH_TAG_LEN;
        datagram[tag_start] ^= 0x01;

        assert!(matches!(
            decode_datagram(&datagram, Some("secret")),
            Err(DatagramDecodeError::AuthTagMismatch)
        ));

        // A valid datagram under a different token is also rejected.
        assert!(matches!(
            decode_datagram(&valid_datagram("secret"), Some("wrong")),
            Err(DatagramDecodeError::AuthTagMismatch)
        ));
    }

    #[test]
    fn truncated_datagram_is_rejected() {
        let datagram = valid_datagram("secret");
        for cut in [1_usize, 8, 20, 40, 56] {
            let truncated = &datagram[..datagram.len() - cut];
            assert!(
                decode_datagram(truncated, Some("secret")).is_err(),
                "truncation by {cut} bytes must be rejected"
            );
        }
    }

    #[test]
    fn oversized_datagram_is_rejected_before_parsing() {
        let datagram = valid_datagram("secret");
        let mut oversized = datagram.clone();
        oversized.extend_from_slice(&[0u8; 64]);

        assert!(matches!(
            decode_datagram_with_options(&oversized, Some("secret"), false, None, datagram.len()),
            Err(DatagramDecodeError::DatagramTooLarge)
        ));
    }

    #[test]
    fn forged_datagram_does_not_consume_replay_nonce() {
        // Regression test for the previous ordering, which inserted the nonce
        // into the replay cache *before* verifying the MAC. An on-path
        // attacker could then burn a victim's nonce (or flood the bounded
        // cache with forged nonces). With MAC-first ordering, a forged
        // datagram must leave the cache clean so the legitimate datagram
        // carrying the same nonce still verifies.
        let nonce = random_nonce();
        let now = current_unix_timestamp_secs();

        let mut forged = encode_datagram_with_auth(&frame("node-forged"), "secret", now, nonce);
        let tag_start = forged.len() - DISCOVERY_AUTH_TAG_LEN;
        forged[tag_start] ^= 0xff;

        let mut cache = ReplayCache::default();
        assert!(matches!(
            decode_datagram_with_options(&forged, Some("secret"), false, Some(&mut cache), 2048),
            Err(DatagramDecodeError::AuthTagMismatch)
        ));

        let legit = encode_datagram_with_auth(&frame("node-legit"), "secret", now, nonce);
        assert!(
            decode_datagram_with_options(&legit, Some("secret"), false, Some(&mut cache), 2048)
                .is_ok(),
            "forged datagram must not consume the replay nonce"
        );
    }

    #[test]
    fn legacy_crc32_rejected_when_not_allowed() {
        let frame_bytes = frame("node-legacy").encode();
        let mut datagram = frame_bytes.clone();
        let tag = legacy_crc32_checksum_tag(&frame_bytes, "secret");
        datagram.extend_from_slice(&tag.to_le_bytes());

        // With the legacy path disabled, the v2 parse must fail and there is
        // no downgrade to the non-cryptographic checksum.
        assert!(
            decode_datagram_with_options(&datagram, Some("secret"), false, None, 2048).is_err(),
            "legacy CRC32 must be rejected when allow_legacy_crc32 is false"
        );

        let decoded = decode_datagram_with_options(&datagram, Some("secret"), true, None, 2048)
            .expect("legacy CRC32 must decode when explicitly allowed");
        assert_eq!(decoded.node.id, "node-legacy");
    }

    #[test]
    fn unauthenticated_and_truncated_frames_are_handled() {
        let datagram = frame("node-plain").encode();
        assert_eq!(
            decode_datagram(&datagram, None)
                .expect("plain frame")
                .node
                .id,
            "node-plain"
        );
        assert!(decode_datagram(&datagram[..datagram.len() - 1], None).is_err());

        let mut oversized = datagram.clone();
        oversized.extend_from_slice(&[0u8; 64]);
        assert!(matches!(
            decode_datagram_with_options(&oversized, None, false, None, datagram.len()),
            Err(DatagramDecodeError::DatagramTooLarge)
        ));
    }

    #[test]
    fn responder_ignores_datagram_larger_than_max_datagram_size() {
        // Socket-level check that the receive buffer/read length enforces the
        // configured cap rather than decoding a truncated datagram.
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(250),
            auth_token: Some("secret".to_string()),
            max_datagram_size: 64,
            ..UdpDiscoveryConfig::default()
        };

        let responder_cfg = responder_config.clone();
        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            respond_once(&node, &responder_cfg)
        });

        // Give the responder thread time to reach its recv loop before
        // sending (same headroom reasoning as the other socket tests).
        thread::sleep(Duration::from_millis(200));

        let datagram = encode_datagram(&frame("node-attacker"), Some("secret"));
        assert!(
            datagram.len() > 64,
            "test datagram must exceed the 64-byte cap (got {})",
            datagram.len()
        );
        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        sender
            .send_to(&datagram, SocketAddr::from(([127, 0, 0, 1], port)))
            .expect("send oversized datagram");

        let responded = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");
        assert!(
            responded.is_none(),
            "a datagram larger than max_datagram_size must not be answered"
        );
    }

    #[test]
    fn serve_discovery_emits_fresh_auth_per_reply() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("bind temp listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let responder_config = UdpDiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], port)),
            response_timeout: Duration::from_millis(1500),
            auth_token: Some("secret".to_string()),
            ..UdpDiscoveryConfig::default()
        };

        let handle = thread::spawn(move || {
            let node = NodeResources::new("node-listener", 16.0, 32.0, "8.6", None);
            serve_discovery_with_stats(&node, &responder_config, Some(2))
        });

        thread::sleep(Duration::from_millis(200));

        let client = UdpSocket::bind("127.0.0.1:0").expect("bind client");
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set read timeout");
        let target = SocketAddr::from(([127, 0, 0, 1], port));

        let mut recv_buf = vec![0_u8; 2048];
        let mut reply_cache = ReplayCache::default();
        let mut replies = Vec::new();

        for idx in 0..2 {
            let req = encode_datagram(&frame(&format!("node-req-{idx}")), Some("secret"));
            client.send_to(&req, target).expect("send join");
            let (read, _) = client.recv_from(&mut recv_buf).expect("recv reply");
            let raw = recv_buf[..read].to_vec();
            let decoded = decode_datagram_with_options(
                &raw,
                Some("secret"),
                false,
                Some(&mut reply_cache),
                2048,
            );
            let decoded = decoded.expect("each reply must carry a fresh nonce");
            assert_eq!(decoded.node.id, "node-listener");
            replies.push(raw);
        }

        assert_ne!(replies[0], replies[1]);

        let stats = handle
            .join()
            .expect("responder thread join")
            .expect("responder should return result");
        assert_eq!(stats.replies_sent, 2);
    }

    #[test]
    fn is_datagram_too_large_error_matches_platform_codes() {
        for code in [10040, 90, 40] {
            let err = io::Error::from_raw_os_error(code);
            assert!(is_datagram_too_large_error(&err));
        }
        let unrelated = io::Error::from_raw_os_error(9069);
        assert!(!is_datagram_too_large_error(&unrelated));
    }
}
