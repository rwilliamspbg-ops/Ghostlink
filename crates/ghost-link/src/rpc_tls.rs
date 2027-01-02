//! TLS proxy for the ggml-rpc compute protocol.
//!
//! `ggml-rpc-server` speaks a proprietary binary protocol with no built-in
//! authentication or encryption (upstream llama.cpp limitation). The existing
//! `rpc_cluster.rs` module provides admission control via `rpc_shared_secret`
//! (HMAC handshake → IP allowlist), but the actual ggml-rpc byte stream
//! remains plain TCP.
//!
//! This module adds a **dual TCP proxy** that terminates TLS on the
//! contributor side and forwards decrypted traffic to the local
//! `ggml-rpc-server` over plaintext loopback. The coordinator connects to
//! the contributor's TLS port instead of the raw ggml-rpc port.
//!
//! The TLS terminator enforces the same trust policy as the plaintext
//! allowlist proxy: after the TLS handshake it rejects any peer whose IP is
//! not in `rpc_allowed_peers` and, when a shared secret is configured, any
//! peer that does not hold a live `rpc_shared_secret` admission. The
//! contributor wires it up from `rpc_cluster::ensure_contributing` (backend
//! on loopback, terminator on the public port) and `main.rs` (terminator
//! ownership of the public port).
//!
//! The TLS termination reuses the same `aws-lc-rs` crypto provider with
//! ML-KEM-768 hybrid key exchange preference as the HTTP API's TLS (see
//! `tls.rs`), and the same self-signed cert generation via `rcgen`.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

/// Decision logic: should this node run a TLS proxy for its ggml-rpc?
///
/// TLS is used when:
/// - `enable_tls` is true (explicit opt-in via settings), AND
/// - the bind address is non-loopback (LAN/remote scenario)
///
/// Loopback-only binds don't need encryption (local dev), and the feature
/// is always opt-in for backward compatibility.
pub fn should_use_tls_proxy(enable_tls: bool, bind_host: &str) -> bool {
    if !enable_tls {
        return false;
    }
    !crate::rpc_cluster::is_loopback_host(bind_host)
}

/// Writes a private key PEM file with owner-only (`0600`) permissions on Unix.
fn write_private_key(key_path: &Path, pem: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(key_path)?;
        file.write_all(pem.as_bytes())?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(key_path, pem)
    }
}

/// Generates a self-signed cert+key pair if they don't already exist.
/// Idempotent — an existing pair is reused across restarts.
pub fn generate_self_signed_cert(
    cert_path: &Path,
    key_path: &Path,
    san_names: Vec<String>,
) -> Result<(), String> {
    if cert_path.exists() && key_path.exists() {
        return Ok(());
    }

    let certified_key = rcgen::generate_simple_self_signed(san_names)
        .map_err(|e| format!("failed to generate self-signed certificate: {e}"))?;

    std::fs::write(cert_path, certified_key.cert.pem())
        .map_err(|e| format!("failed to write TLS cert to {}: {e}", cert_path.display()))?;
    let key_pem = certified_key.signing_key.serialize_pem();
    write_private_key(key_path, &key_pem)
        .map_err(|e| format!("failed to write TLS key to {}: {e}", key_path.display()))?;

    Ok(())
}

/// Builds a TLS client config that trusts the given self-signed cert.
/// Used by the coordinator to connect to a contributor's TLS proxy.
#[cfg(test)]
pub fn build_tls_client_config(cert_path: &Path) -> rustls::ClientConfig {
    let cert_pem = std::fs::read(cert_path).expect("read cert PEM");
    let cert_der_bytes = pem_to_der(&cert_pem).expect("parse cert PEM");
    let cert_der = rustls::pki_types::CertificateDer::from(cert_der_bytes);

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der).expect("add root cert");

    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Builds a TLS server config from the cert/key pair.
/// Used by the contributor's TLS proxy to terminate TLS connections.
fn build_tls_server_config(
    cert_path: &Path,
    key_path: &Path,
) -> Result<rustls::ServerConfig, String> {
    let cert_pem = std::fs::read(cert_path).map_err(|e| format!("read cert: {e}"))?;
    let key_pem = std::fs::read(key_path).map_err(|e| format!("read key: {e}"))?;

    let cert_der_bytes = pem_to_der(&cert_pem)?;
    let key_der_bytes = pem_to_der(&key_pem)?;

    let cert_der = rustls::pki_types::CertificateDer::from(cert_der_bytes);
    let private_key = rustls::pki_types::PrivateKeyDer::try_from(key_der_bytes)
        .map_err(|e| format!("parse private key: {e}"))?;

    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], private_key)
        .map_err(|e| format!("build server config: {e}"))?;

    Ok(config)
}

/// Converts PEM-encoded data to raw DER bytes.
fn pem_to_der(pem: &[u8]) -> Result<Vec<u8>, String> {
    let pem_str =
        String::from_utf8(pem.to_vec()).map_err(|e| format!("PEM is not valid UTF-8: {e}"))?;
    let pem = pem::parse(&pem_str).map_err(|e| format!("parse PEM: {e}"))?;
    Ok(pem.contents().to_vec())
}

/// Runs the RPC TLS proxy. Accepts TLS connections on `listener`, decrypts
/// them, enforces the allowlist/admission policy, and forwards the plaintext
/// to `backend_addr` (the local `ggml-rpc-server`). Returns only on a bind
/// failure.
///
/// `allowed_peers` is the contributor's `rpc_allowed_peers` and
/// `require_admission` is true when a `rpc_shared_secret` is configured. The
/// policy is applied after the TLS handshake, so a rejected peer is closed
/// before any ggml-rpc bytes cross — same rule as the plaintext allowlist
/// proxy (`connection_allowed` + `is_admitted`).
pub async fn run_tls_proxy(
    listener: TcpListener,
    cert_path: PathBuf,
    key_path: PathBuf,
    backend_addr: SocketAddr,
    allowed_peers: Vec<String>,
    require_admission: bool,
) {
    let server_config = match build_tls_server_config(&cert_path, &key_path) {
        Ok(config) => Arc::new(config),
        Err(err) => {
            tracing::error!("rpc_tls: failed to build TLS server config: {err}");
            return;
        }
    };

    let acceptor = tokio_rustls::TlsAcceptor::from(server_config);

    // Share the allowlist across per-connection tasks without cloning it per
    // connection (the spawned task needs its own owned copy for `async move`).
    let allowed_peers = Arc::new(allowed_peers);

    tracing::info!(
        "rpc_tls: TLS proxy listening on {}, forwarding to backend {}",
        listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| "unknown".to_string()),
        backend_addr
    );

    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!("rpc_tls: accept() failed: {err}");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let allowed_peers_conn = Arc::clone(&allowed_peers);

        tokio::spawn(async move {
            // The TLS acceptor itself rejects plaintext connections during
            // the handshake (the first bytes must be a valid TLS ClientHello).
            let tls_stream = match acceptor.accept(stream).await {
                Ok(s) => s,
                Err(_err) => {
                    return;
                }
            };

            // Enforce the contributor's RPC trust policy after the TLS
            // handshake: the peer IP must be allowlisted and, when a shared
            // secret is configured, hold a live rpc_shared_secret admission.
            // Rejected connections are dropped before any ggml-rpc bytes are
            // forwarded (the TLS acceptor already rejected plaintext).
            let ip_ok = crate::rpc_cluster::ip_allowed(&peer_addr.ip(), &allowed_peers_conn);
            let admitted = crate::rpc_cluster::is_admitted(&peer_addr.ip());
            if !crate::rpc_cluster::connection_allowed(ip_ok, require_admission, admitted) {
                tracing::warn!(
                    "rpc_tls: rejecting connection from {} — {}",
                    peer_addr.ip(),
                    if !ip_ok {
                        "not in rpc_allowed_peers"
                    } else if require_admission {
                        "no live rpc_shared_secret admission for this source IP"
                    } else {
                        "not permitted by the RPC TLS policy"
                    }
                );
                return;
            }

            // Connect to backend
            let mut backend = match TcpStream::connect(backend_addr).await {
                Ok(s) => s,
                Err(_err) => {
                    return;
                }
            };

            // Set TCP_NODELAY on both legs (same as the allowlist proxy)
            let _ = tls_stream.get_ref().0.set_nodelay(true);
            let _ = backend.set_nodelay(true);

            // Proxy data bidirectionally
            let (mut tls_read, mut tls_write) = tokio::io::split(tls_stream);
            let (mut backend_read, mut backend_write) = backend.split();

            let client_to_server = async move {
                let _ = tokio::io::copy(&mut tls_read, &mut backend_write).await;
                let _ = backend_write.shutdown().await;
            };

            let server_to_client = async move {
                let _ = tokio::io::copy(&mut backend_read, &mut tls_write).await;
                let _ = tls_write.shutdown().await;
            };

            tokio::join!(client_to_server, server_to_client);
            tracing::debug!("rpc_tls: proxied connection from {peer_addr} ended");
        });
    }
}

/// Client-side: connects to a contributor's TLS proxy and returns a
/// TLS stream that can be used to send ggml-rpc protocol data.
/// The coordinator uses this instead of a raw TCP connection.
/// Client-side verifier that accepts any certificate. Used for the RPC TLS
/// proxy: the contributor's cert is self-signed and not distributed out of
/// band, so we rely on the HMAC admission handshake (rpc_shared_secret) for
/// authentication and use TLS only for confidentiality against passive
/// eavesdroppers. Matches the existing trust-the-LAN posture.
/// Reads a PEM certificate file and returns its DER encoding.
pub(crate) fn read_cert_der(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("read cert {}: {e}", path.display()))?;
    pem_to_der(&pem)
}

/// Builds a rustls client config that trusts ONLY `pinned_der` — the TLS
/// certificate captured during the v3 mutual admission handshake (#649). The
/// default webpki verifier chains the server's leaf to this single root, so
/// any other certificate is rejected. This replaces the old `InsecureVerifier`
/// that accepted ANY certificate (issue #649 / #646 finding 1). Pinning is
/// fail-closed: no pin means the peer is not proxied at all.
pub fn pinned_client_config(pinned_der: Vec<u8>) -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(pinned_der))
        .expect("pinned cert is a valid DER certificate");
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Runs a client-side TLS proxy: accepts plaintext connections on
/// `listener` (from the local `llama-server`'s `--rpc`), wraps each in TLS,
/// and forwards to `contributor_addr` (the contributor's TLS proxy). Returns
/// only on a bind/accept failure.
async fn run_client_proxy_with_config(
    listener: TcpListener,
    contributor_addr: SocketAddr,
    config: rustls::ClientConfig,
) {
    let connector = TlsConnector::from(Arc::new(config));

    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!("rpc_tls: client proxy accept() failed: {err}");
                continue;
            }
        };

        let connector = connector.clone();
        let domain = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
        tokio::spawn(async move {
            let tcp = match TcpStream::connect(contributor_addr).await {
                Ok(s) => s,
                Err(_) => return,
            };
            let tls_stream = match connector.connect(domain, tcp).await {
                Ok(s) => s,
                Err(_) => return,
            };

            let (mut local_read, mut local_write) = tokio::io::split(stream);
            let (mut tls_read, mut tls_write) = tokio::io::split(tls_stream);

            let c2s = async {
                let _ = tokio::io::copy(&mut local_read, &mut tls_write).await;
                let _ = tls_write.shutdown().await;
            };
            let s2c = async {
                let _ = tokio::io::copy(&mut tls_read, &mut local_write).await;
                let _ = local_write.shutdown().await;
            };
            tokio::join!(c2s, s2c);
        });
    }
}

/// Binds a local plaintext listener on 127.0.0.1:0 and spawns a PINNED client
/// proxy to `contributor_addr`, trusting only `pinned_der` — the TLS certificate
/// captured during the v3 mutual admission handshake (#649). Returns the
/// assigned local port (passed to `llama-server --rpc`), or `Err` if the pinned
/// proxy can't be brought up or the pinned probe fails.
///
/// The proxy is verified with one plaintext connection through it before
/// returning: the local client proxy terminates TLS upstream with the pinned
/// certificate, so a contributor that isn't serving TLS, presents a
/// different certificate than the pin, or whose allowlist/admission policy
/// rejects this coordinator is returned as `Err` (the connection closes
/// immediately) so the coordinator can exclude that peer and re-plan instead
/// of routing a model load through a proxy that would fail at load time (or,
/// worse, silently fall back to plaintext or accept an unpinned cert). On
/// verification failure the proxy task is aborted and its listener closed, so
/// a failed peer doesn't leak a listener.
///
/// Verification treats an immediate close as a policy rejection (the
/// terminator closes rejected connections there) and silence as an accepted,
/// idle backend connection — see `TLS_PROBE_ACCEPT_TIMEOUT`.
pub async fn spawn_client_proxy_pinned(
    contributor_addr: SocketAddr,
    pinned_der: Vec<u8>,
) -> Result<u16, String> {
    let config = pinned_client_config(pinned_der);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind client proxy: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local addr: {e}"))?
        .port();
    let proxy = tokio::spawn(async move {
        run_client_proxy_with_config(listener, contributor_addr, config).await
    });

    match probe_client_proxy(port, contributor_addr).await {
        Ok(()) => Ok(port),
        Err(err) => {
            proxy.abort();
            let _ = proxy.await;
            Err(err)
        }
    }
}

/// How long the client-proxy probe waits for an accepted upstream connection
/// to stay open. The local client proxy terminates TLS upstream and rejects
/// unauthorized peers by closing; an accepted peer splices through to
/// `ggml-rpc-server`, which sends nothing until it receives a request — so
/// silence within this window means accepted, and an early close means
/// rejected (or the backend is down, which fails closed the same way).
const TLS_PROBE_ACCEPT_TIMEOUT: Duration = Duration::from_millis(250);

async fn probe_client_proxy(port: u16, contributor_addr: SocketAddr) -> Result<(), String> {
    probe_client_proxy_with_timeout(port, contributor_addr, TLS_PROBE_ACCEPT_TIMEOUT).await
}

/// Like [`spawn_client_proxy_pinned`] but with a caller-chosen probe window.
/// The fixed 250ms window can report "accepted" under heavy parallel load if
/// the upstream policy rejection has not closed the socket yet; tests that
/// assert rejection use a longer window so a slow rejection is still observed
/// while a genuinely accepted peer still fails the assertion after the window.
#[cfg(test)]
async fn spawn_client_proxy_pinned_wait(
    contributor_addr: SocketAddr,
    pinned_der: Vec<u8>,
    timeout: Duration,
) -> Result<u16, String> {
    let config = pinned_client_config(pinned_der);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind client proxy: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local addr: {e}"))?
        .port();
    let proxy = tokio::spawn(async move {
        run_client_proxy_with_config(listener, contributor_addr, config).await
    });

    match probe_client_proxy_with_timeout(port, contributor_addr, timeout).await {
        Ok(()) => Ok(port),
        Err(err) => {
            proxy.abort();
            let _ = proxy.await;
            Err(err)
        }
    }
}

/// Opens one plaintext connection through the client proxy on `port` to
/// `contributor_addr`, then waits out the accept window and closes it.
/// Returns `Ok(())` only if the contributor did not immediately close the
/// connection (a policy rejection). The local client proxy is the TLS
/// terminator here: it connects to the contributor over TLS as soon as the
/// local connection arrives, so the probe must speak plaintext to it (a TLS
/// client would be misinterpreted as ggml-rpc bytes by the proxy's upstream
/// leg).
async fn probe_client_proxy_with_timeout(
    port: u16,
    contributor_addr: SocketAddr,
    timeout: Duration,
) -> Result<(), String> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| format!("connect to client proxy on port {port}: {e}"))?;

    let mut buf = [0u8; 1];
    match tokio::time::timeout(timeout, stream.read(&mut buf)).await {
        // Silence within the window: the upstream TLS handshake was accepted
        // and the backend is idle.
        Err(_) => Ok(()),
        // EOF/reset right away: the terminator rejected this peer (or the
        // backend is unavailable) — fail closed.
        Ok(Ok(0)) | Ok(Err(_)) => Err(format!(
            "client proxy to {contributor_addr} closed immediately after connecting \
             (policy rejection or backend unavailable)"
        )),
        Ok(Ok(_)) => Err(format!(
            "client proxy to {contributor_addr} returned unexpected data during probe"
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn tls_proxy_decision_requires_enable_flag_and_non_loopback() {
        assert!(!should_use_tls_proxy(true, "127.0.0.1"));
        assert!(!should_use_tls_proxy(true, "localhost"));
        assert!(should_use_tls_proxy(true, "0.0.0.0"));
        assert!(should_use_tls_proxy(true, "192.168.1.50"));
        assert!(should_use_tls_proxy(true, "10.0.0.1"));
        assert!(!should_use_tls_proxy(false, "0.0.0.0"));
        assert!(!should_use_tls_proxy(false, "192.168.1.50"));
    }

    #[tokio::test]
    async fn tls_proxy_generates_self_signed_cert() {
        let dir = std::env::temp_dir().join(format!("rpc-tls-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");

        let result =
            generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()]);
        assert!(
            result.is_ok(),
            "cert generation should succeed: {:?}",
            result.err()
        );
        assert!(cert_path.exists());
        assert!(key_path.exists());

        let cert_bytes_before = std::fs::read(&cert_path).expect("read cert");
        let result2 =
            generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()]);
        assert!(result2.is_ok());
        let cert_bytes_after = std::fs::read(&cert_path).expect("read cert again");
        assert_eq!(cert_bytes_before, cert_bytes_after);

        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn tls_proxy_private_key_has_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("rpc-tls-perms-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");

        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("cert generation should succeed");

        let metadata = std::fs::metadata(&key_path).expect("read key metadata");
        let mode = metadata.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "private TLS key must be owner-only (0600), got {mode:o}"
        );

        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[tokio::test]
    async fn tls_proxy_accepts_tls_and_rejects_plaintext() {
        // Install the aws-lc-rs crypto provider (same as tls.rs does for HTTP TLS)
        crate::tls::ensure_crypto_provider_installed();

        let dir = std::env::temp_dir().join(format!("rpc-tls-it-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");

        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("cert generation should succeed");

        // Start a simple TCP backend that echoes data
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match backend_listener.accept().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        // Start the TLS proxy
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let cert_path_clone = cert_path.clone();
        let key_path_clone = key_path.clone();
        let backend_addr_clone = backend_addr;
        let proxy_handle = tokio::spawn(async move {
            run_tls_proxy(
                proxy_listener,
                cert_path_clone,
                key_path_clone,
                backend_addr_clone,
                vec!["127.0.0.1".to_string()],
                false,
            )
            .await
        });

        // Test 1: Plaintext connection should be rejected — the TLS acceptor
        // must close it (EOF/reset or a rejected-handshake alert) rather than
        // leave it open or complete a handshake.
        let mut plaintext_stream = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let _ = plaintext_stream.write_all(b"hello").await;
        let mut buf = [0u8; 1024];
        let rejected = match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            plaintext_stream.read(&mut buf),
        )
        .await
        {
            Ok(Ok(0)) => true, // connection closed — rejected
            Ok(Ok(_)) => {
                // A TLS alert/error record means the handshake was rejected;
                // confirm the peer then closes.
                matches!(plaintext_stream.read(&mut buf).await, Ok(0) | Err(_))
            }
            Ok(Err(_)) => true, // connection reset — rejected
            Err(_) => false,    // timeout — not rejected
        };
        assert!(
            rejected,
            "plaintext connection to the TLS terminator was not rejected"
        );

        // Test 2: TLS connection should work
        let tls_config = build_tls_client_config(&cert_path);
        let tcp_stream = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let tls_connector = TlsConnector::from(Arc::new(tls_config));
        let domain = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls_stream = tls_connector.connect(domain, tcp_stream).await.unwrap();

        tls_stream.write_all(b"hello over tls").await.unwrap();

        let mut buf = [0u8; 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), tls_stream.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"hello over tls");

        drop(tls_stream);
        proxy_handle.abort();
        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);
        let _ = std::fs::remove_dir(&dir);
    }

    // --- policy enforcement (positive and negative) ---

    /// Echo TCP backend standing in for the loopback ggml-rpc-server.
    async fn spawn_echo_backend() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        addr
    }

    struct TlsFixture {
        proxy_addr: SocketAddr,
        cert_path: PathBuf,
        dir: PathBuf,
        /// The TLS proxy task, so cleanup can abort it and release the
        /// ephemeral port/temp dir deterministically instead of leaking a
        /// listener that a parallel test could later inherit a port from.
        proxy: tokio::task::JoinHandle<()>,
    }

    static TLS_FIXTURE_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Starts a TLS terminator with the given allowlist/admission policy in
    /// front of an echo backend, on an ephemeral loopback port.
    async fn spawn_tls_fixture(allowed_peers: Vec<String>, require_admission: bool) -> TlsFixture {
        crate::tls::ensure_crypto_provider_installed();
        let dir = std::env::temp_dir().join(format!(
            "rpc-tls-fixture-{}-{}",
            std::process::id(),
            TLS_FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("cert generation should succeed");

        let backend_addr = spawn_echo_backend().await;
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let cert_for_proxy = cert_path.clone();
        let key_for_proxy = key_path.clone();
        let proxy_handle = tokio::spawn(async move {
            run_tls_proxy(
                proxy_listener,
                cert_for_proxy,
                key_for_proxy,
                backend_addr,
                allowed_peers,
                require_admission,
            )
            .await
        });

        TlsFixture {
            proxy_addr,
            cert_path,
            dir,
            proxy: proxy_handle,
        }
    }

    impl TlsFixture {
        async fn cleanup(&self) {
            // Abort the proxy task before removing the temp dir so the
            // listener/port is released; abort is enough to drop the
            // listener and cert/key handles, and the temp dir cleanup does
            // not depend on the task being polled.
            self.proxy.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Opens a TLS connection to the fixture terminator (client trusts the
    /// fixture self-signed cert).
    async fn tls_connect(fixture: &TlsFixture) -> tokio_rustls::client::TlsStream<TcpStream> {
        let config = build_tls_client_config(&fixture.cert_path);
        let tcp = TcpStream::connect(fixture.proxy_addr).await.unwrap();
        let connector = TlsConnector::from(Arc::new(config));
        let domain = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        connector.connect(domain, tcp).await.expect("TLS handshake")
    }

    /// Reads one byte with a short timeout, reporting whether the peer closed
    /// (rejected) vs. stayed open (accepted/idle).
    async fn peer_closed_within(stream: &mut tokio_rustls::client::TlsStream<TcpStream>) -> bool {
        let mut buf = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await {
            Ok(Ok(0)) => true,
            Ok(Ok(_)) => false,
            Ok(Err(_)) => true,
            Err(_) => false,
        }
    }

    #[tokio::test]
    async fn tls_proxy_accepts_allowed_peer_and_forwards() {
        let fixture = spawn_tls_fixture(vec!["127.0.0.1".to_string()], false).await;
        let mut stream = tls_connect(&fixture).await;
        stream.write_all(b"allowed").await.unwrap();
        let mut buf = [0u8; 7];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(
            &buf, b"allowed",
            "allowlisted peer's traffic must be forwarded"
        );
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn tls_proxy_rejects_peer_outside_allowlist() {
        let fixture = spawn_tls_fixture(vec!["10.0.0.1".to_string()], false).await;
        // The loopback peer is deliberately not in the allowlist; the
        // terminator must close it right after the TLS handshake.
        let mut stream = tls_connect(&fixture).await;
        assert!(
            peer_closed_within(&mut stream).await,
            "TLS peer outside rpc_allowed_peers was not rejected"
        );
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn tls_proxy_admission_policy_uses_live_admission_for_unique_ips() {
        // The admissions registry is process-global, so use dedicated
        // documentation IPs that no other test admits (127.0.0.1 is shared by
        // the loopback proxy tests) — this keeps the accept/reject decisions
        // deterministic while still exercising the real
        // is_admitted/admissions_registry path the terminator uses.
        let admitted_ip: IpAddr = "198.51.100.10".parse().unwrap();
        let unadmitted_ip: IpAddr = "198.51.100.11".parse().unwrap();
        crate::rpc_cluster::admit_peer(admitted_ip);

        assert!(
            crate::rpc_cluster::connection_allowed(
                true,
                true,
                crate::rpc_cluster::is_admitted(&admitted_ip)
            ),
            "allowlisted peer with a live admission must pass the TLS policy"
        );
        assert!(
            !crate::rpc_cluster::connection_allowed(
                true,
                true,
                crate::rpc_cluster::is_admitted(&unadmitted_ip)
            ),
            "allowlisted peer without a live admission must be rejected"
        );
        // The allowlist still gates even when an admission exists.
        assert!(
            !crate::rpc_cluster::connection_allowed(
                false,
                true,
                crate::rpc_cluster::is_admitted(&admitted_ip)
            ),
            "an admitted but non-allowlisted peer must still be rejected"
        );
        // Without a secret, allowlisting alone is sufficient.
        assert!(
            crate::rpc_cluster::connection_allowed(
                true,
                false,
                crate::rpc_cluster::is_admitted(&unadmitted_ip)
            ),
            "without a secret, allowlisting alone must be sufficient"
        );
    }

    /// The fixture's own self-signed cert, DER-encoded — what a coordinator
    /// would have captured in the v3 handshake and pinned.
    fn pinned_cert(fixture: &TlsFixture) -> Vec<u8> {
        read_cert_der(&fixture.cert_path).expect("read fixture cert for pinning")
    }

    #[tokio::test]
    async fn spawn_client_proxy_rejects_unauthorized_contributor() {
        let fixture = spawn_tls_fixture(vec!["10.0.0.1".to_string()], false).await;
        // Pin the fixture's real cert, but the peer is outside the allowlist,
        // so the pinned proxy must still be rejected (by policy, not by pin).
        // Use a long probe window: the default 250ms can report "accepted"
        // under parallel load if the upstream rejection has not closed the
        // socket yet, which would be a false pass rather than a true accept.
        let result = spawn_client_proxy_pinned_wait(
            fixture.proxy_addr,
            pinned_cert(&fixture),
            Duration::from_secs(5),
        )
        .await;
        assert!(
            result.is_err(),
            "unauthorized contributor must fail the pinned client-proxy probe, got {result:?}"
        );
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn spawn_client_proxy_succeeds_for_authorized_contributor() {
        let fixture = spawn_tls_fixture(vec!["127.0.0.1".to_string()], false).await;
        // Pin the exact cert the contributor presents; the pinned proxy must
        // accept it and forward.
        let port = spawn_client_proxy_pinned(fixture.proxy_addr, pinned_cert(&fixture))
            .await
            .expect("authorized contributor with matching pin should verify");

        // Prove the local client proxy actually forwards through to the
        // contributor's backend, not just that the probe connected.
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn spawn_client_proxy_pinned_rejects_wrong_cert() {
        // Cert-bound negative: the contributor presents cert A, but the
        // coordinator pins cert B. The pinned proxy must reject it — a
        // different cert must never be accepted, even though a TLS handshake
        // could complete with some other key (issue #649 pinning).
        let fixture = spawn_tls_fixture(vec!["127.0.0.1".to_string()], false).await;
        let wrong_dir =
            std::env::temp_dir().join(format!("rpc-tls-wrongcert-{}", std::process::id()));
        std::fs::create_dir_all(&wrong_dir).ok();
        let wrong_cert = wrong_dir.join("cert.pem");
        let wrong_key = wrong_dir.join("key.pem");
        generate_self_signed_cert(&wrong_cert, &wrong_key, vec!["localhost".to_string()])
            .expect("wrong cert generation");
        let wrong_der = read_cert_der(&wrong_cert).expect("read wrong cert");

        let result = spawn_client_proxy_pinned(fixture.proxy_addr, wrong_der).await;
        assert!(
            result.is_err(),
            "pinned proxy must reject a contributor presenting a non-pinned cert, got {result:?}"
        );

        let _ = std::fs::remove_dir_all(&wrong_dir);
        fixture.cleanup().await;
    }

    #[tokio::test]
    async fn spawn_client_proxy_rejects_plaintext_contributor() {
        // A contributor that only speaks raw TCP must not be proxied as if it
        // were TLS: the pinned probe's handshake must fail and the caller must
        // get Err (so the coordinator excludes the peer instead of downgrading).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                });
            }
        });

        // Any pin is fine here — the plaintext peer can't complete TLS at all.
        let dir = std::env::temp_dir().join(format!("rpc-tls-pt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("plaintext-test cert");
        let der = read_cert_der(&cert_path).expect("read pt cert");

        let result = spawn_client_proxy_pinned(addr, der).await;
        assert!(
            result.is_err(),
            "plaintext contributor must not be accepted by the pinned TLS client proxy, got {result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #639 startup matrix, TLS-material rows: cert/key paths present
    /// in config but files missing or corrupt must be refused when building
    /// the terminator's server config — the proxy never starts serving.
    #[test]
    fn tls_server_config_rejects_missing_or_corrupt_key_material() {
        crate::tls::ensure_crypto_provider_installed();
        let dir = std::env::temp_dir().join(format!("rpc-tls-material-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");

        // Both files missing.
        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);
        assert!(
            build_tls_server_config(&cert_path, &key_path).is_err(),
            "missing cert/key files must be refused"
        );

        // Valid pair (control).
        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("cert generation should succeed");
        assert!(
            build_tls_server_config(&cert_path, &key_path).is_ok(),
            "a freshly generated pair must build a server config"
        );

        // Corrupt cert, valid key.
        std::fs::write(&cert_path, b"not a pem at all").unwrap();
        assert!(
            build_tls_server_config(&cert_path, &key_path).is_err(),
            "a corrupt cert must be refused"
        );

        // Valid cert, corrupt key.
        generate_self_signed_cert(&cert_path, &key_path, vec!["localhost".to_string()])
            .expect("regenerate");
        std::fs::write(
            &key_path,
            b"-----BEGIN PRIVATE KEY-----\nbm90IGEga2V5\n-----END PRIVATE KEY-----",
        )
        .unwrap();
        assert!(
            build_tls_server_config(&cert_path, &key_path).is_err(),
            "a corrupt key must be refused"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #639 startup matrix, observable behavior: when the cert/key
    /// material is unreadable, `run_tls_proxy` must return without serving —
    /// the public port ends up closed (no plaintext fallback on it).
    #[tokio::test]
    async fn run_tls_proxy_with_bad_key_material_serves_nothing() {
        crate::tls::ensure_crypto_provider_installed();
        let backend_addr = spawn_echo_backend().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let missing = PathBuf::from("/nonexistent/rpc-tls-cert.pem");

        // Returns (does not hang) once the config build fails.
        run_tls_proxy(
            listener,
            missing.clone(),
            missing,
            backend_addr,
            vec!["127.0.0.1".to_string()],
            false,
        )
        .await;

        // The listener was dropped with the task: the public port is closed,
        // not serving plaintext ggml-rpc as a fallback.
        let probe = TcpStream::connect(proxy_addr).await;
        assert!(
            probe.is_err(),
            "a terminator that failed to load key material must leave the public port closed, \
             got an accepted connection"
        );
    }

    // Issue #639 transition coverage (peer goes bad mid-session) is
    // deterministic and lives in
    // rpc_cluster::tests::healthy_peer_that_goes_bad_mid_session_is_excluded_and_replanned:
    // two plan_rpc_tls_peers rounds with a stateful probe (healthy in round
    // 1, excluded + split recomputed in round 2). The earlier E2E
    // kill-and-reprobe was removed because it is flaky on Windows — after
    // the terminator is confirmed down, the coordinator probe can still
    // return Ok against a socket being torn down, so the "must be Err"
    // assertion raced the OS socket release. The "probe fails closed"
    // primitive is covered deterministically by
    // spawn_client_proxy_rejects_plaintext_contributor,
    // spawn_client_proxy_rejects_unauthorized_contributor, and
    // plan_rpc_tls_peers_errors_when_every_proxy_fails.
}
