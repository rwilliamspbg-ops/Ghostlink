package proxy

import (
	"bytes"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// writeTempCert writes a TLS server's certificate to a temp file and returns
// its path, so the pinned-cert path can be exercised without depending on
// ghost-link's on-disk cert being present.
func writeTempCert(t *testing.T, srv *httptest.Server) string {
	t.Helper()
	cert := srv.Certificate()
	if cert == nil {
		t.Fatal("test server has no certificate")
	}
	path := filepath.Join(t.TempDir(), "tls_cert.pem")
	if err := os.WriteFile(path, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: cert.Raw}), 0o600); err != nil {
		t.Fatalf("write temp cert: %v", err)
	}
	return path
}

// mustProxy builds a proxy and fails the test if the upstream cannot be
// trusted (e.g. HTTPS with no pinned certificate).
func mustProxy(t *testing.T, backendURL string) *ChatProxy {
	t.Helper()
	p, err := NewChatProxy(backendURL)
	if err != nil {
		t.Fatalf("NewChatProxy(%s): %v", backendURL, err)
	}
	return p
}

// newCertServer starts a TLS server with a freshly generated self-signed
// certificate (httptest reuses one shared cert, which would make a wrong-pin
// test meaningless) and returns the server and its leaf certificate.
func newCertServer(t *testing.T) (*httptest.Server, *x509.Certificate) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatalf("generate key: %v", err)
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(time.Now().UnixNano()),
		Subject:      pkix.Name{CommonName: "ghostlink-test"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     []string{"localhost"},
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatalf("create cert: %v", err)
	}
	cert, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatalf("parse cert: %v", err)
	}
	srv := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	srv.TLS = &tls.Config{Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}}}
	srv.StartTLS()
	return srv, cert
}

// newCertServerWithSANs starts a TLS server with a self-signed cert carrying
// the given SANs and returns it with the leaf.
func newCertServerWithSANs(t *testing.T, dnsNames []string, ips []net.IP) (*httptest.Server, *x509.Certificate) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatalf("generate key: %v", err)
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(time.Now().UnixNano()),
		Subject:      pkix.Name{CommonName: "ghostlink-test"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     dnsNames,
		IPAddresses:  ips,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatalf("create cert: %v", err)
	}
	cert, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatalf("parse cert: %v", err)
	}
	srv := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	srv.TLS = &tls.Config{Certificates: []tls.Certificate{{Certificate: [][]byte{der}, PrivateKey: key}}}
	srv.StartTLS()
	return srv, cert
}

func mustCert(t *testing.T, srv *httptest.Server) *x509.Certificate {
	t.Helper()
	c := srv.Certificate()
	if c == nil {
		t.Fatal("TLS server has no certificate")
	}
	return c
}

// An HTTPS backend must be proxied when its certificate is the pinned one.
// Previously this failed cert verification (and every request came back 503)
// whenever the gateway ran from a directory other than the one containing
// tls_cert.pem, or when the backend hostname didn't match the cert SANs.
func TestHTTPSBackendIsProxiedWithPinnedCert(t *testing.T) {
	backend := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer backend.Close()

	t.Setenv("GHOSTLINK_TLS_CERT_PATH", writeTempCert(t, backend))
	p := mustProxy(t, backend.URL)

	tr, ok := p.Client.Transport.(*http.Transport)
	if !ok {
		t.Fatalf("expected an *http.Transport, got %T", p.Client.Transport)
	}
	cfg := tr.TLSClientConfig
	if cfg == nil {
		t.Fatal("HTTPS backend must carry a TLS config pinning ghost-link's cert")
	}
	if cfg.VerifyPeerCertificate == nil {
		t.Fatal("expected a peer-certificate pin (VerifyPeerCertificate)")
	}
	if cfg.RootCAs == nil {
		t.Fatal("expected a pinned RootCAs pool holding ghost-link's self-signed cert")
	}
	if cfg.MinVersion < tls.VersionTLS12 {
		t.Fatalf("MinVersion too low: %x", cfg.MinVersion)
	}

	front := httptest.NewServer(http.HandlerFunc(p.HandleBackendProxy))
	defer front.Close()

	resp, err := http.Get(front.URL + "/health")
	if err != nil {
		t.Fatalf("proxied request failed: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 through the proxy, got %d", resp.StatusCode)
	}
}

// The pinned transport is not loopback-specific: the cert is generated for the
// bind address, which may not match a container/service alias, so the
// control-plane pins the leaf instead of relying on hostname verification.
func TestNonLoopbackHTTPSUsesPinnedCert(t *testing.T) {
	backend := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte("ok"))
	}))
	defer backend.Close()

	t.Setenv("GHOSTLINK_TLS_CERT_PATH", writeTempCert(t, backend))
	p := mustProxy(t, backend.URL)

	tr, ok := p.Client.Transport.(*http.Transport)
	if !ok || tr.TLSClientConfig == nil {
		t.Fatal("expected a pinned TLS transport for an HTTPS backend")
	}
	if tr.TLSClientConfig.VerifyPeerCertificate == nil {
		t.Fatal("expected the peer certificate pin")
	}
}

// The pinned cert is generated for the bind address and may not include the
// backend URL host (e.g. a container alias); the leaf pin, not hostname
// matching, is what gates the connection.
func TestHTTPSBackendProxiedWhenURCHostNotInCert(t *testing.T) {
	// Cert has only a DNS SAN, so the 127.0.0.1 URL host does not match it.
	backend, _ := newCertServerWithSANs(t, []string{"localhost"}, nil)
	defer backend.Close()

	u, err := url.Parse(backend.URL)
	if err != nil {
		t.Fatalf("parse backend URL: %v", err)
	}
	backendURL := "https://" + u.Host
	t.Setenv("GHOSTLINK_TLS_CERT_PATH", writeTempCert(t, backend))
	p := mustProxy(t, backendURL)

	tr, ok := p.Client.Transport.(*http.Transport)
	if !ok || tr.TLSClientConfig == nil {
		t.Fatal("expected a pinned TLS transport")
	}
	if tr.TLSClientConfig.VerifyPeerCertificate == nil {
		t.Fatal("expected the peer certificate pin")
	}

	front := httptest.NewServer(http.HandlerFunc(p.HandleBackendProxy))
	defer front.Close()
	resp, err := http.Get(front.URL + "/health")
	if err != nil {
		t.Fatalf("proxied request failed: %v", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 through the proxy, got %d", resp.StatusCode)
	}
}

// A plaintext HTTP backend must be untouched.
func TestHTTPBackendHasNoTLSConfig(t *testing.T) {
	p := mustProxy(t, "http://127.0.0.1:8003")
	if tr, ok := p.Client.Transport.(*http.Transport); ok && tr.TLSClientConfig != nil {
		t.Fatal("http backend must not carry a TLS config at all")
	}
}

// Guard against the original regression: a reachable TLS backend must not
// produce the 503 that forward() emits when client.Do errors.
func TestNo503ForReachableTLSBackend(t *testing.T) {
	backend := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte("ok"))
	}))
	defer backend.Close()

	t.Setenv("GHOSTLINK_TLS_CERT_PATH", writeTempCert(t, backend))
	p := mustProxy(t, backend.URL)

	rec := httptest.NewRecorder()
	p.HandleBackendProxy(rec, httptest.NewRequest(http.MethodGet, "/api/metrics", nil))

	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", rec.Code, rec.Body.String())
	}
}

func TestForwardRewritesForwardingHeaders(t *testing.T) {
	type captured struct {
		xff       []string
		realIP    string
		forwarded string
	}
	ch := make(chan captured, 1)
	backend := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ch <- captured{
			xff:       append([]string(nil), r.Header.Values("X-Forwarded-For")...),
			realIP:    r.Header.Get("X-Real-Ip"),
			forwarded: r.Header.Get("Forwarded"),
		}
		w.WriteHeader(http.StatusOK)
	}))
	defer backend.Close()

	p := mustProxy(t, backend.URL)
	req := httptest.NewRequest(http.MethodGet, "/api/security/bootstrap", nil)
	req.RemoteAddr = "203.0.113.9:54321"
	req.Header.Set("X-Forwarded-For", "127.0.0.1")
	req.Header.Set("X-Real-Ip", "127.0.0.1")
	req.Header.Set("Forwarded", "for=127.0.0.1")

	rec := httptest.NewRecorder()
	p.HandleBackendProxy(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("proxy returned %d before reaching backend: %s", rec.Code, rec.Body.String())
	}

	got := <-ch
	if len(got.xff) != 1 || got.xff[0] != "203.0.113.9" {
		t.Fatalf("X-Forwarded-For must be exactly [203.0.113.9], got %v", got.xff)
	}
	if got.realIP != "" {
		t.Fatalf("X-Real-Ip must be stripped, got %q", got.realIP)
	}
	if got.forwarded != "" {
		t.Fatalf("Forwarded must be stripped, got %q", got.forwarded)
	}
}

func TestForwardRewritesIPv6Peer(t *testing.T) {
	ch := make(chan []string, 1)
	backend := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ch <- append([]string(nil), r.Header.Values("X-Forwarded-For")...)
		w.WriteHeader(http.StatusOK)
	}))
	defer backend.Close()

	p := mustProxy(t, backend.URL)
	req := httptest.NewRequest(http.MethodGet, "/api/security/bootstrap", nil)
	req.RemoteAddr = "[2001:db8::1]:54321"
	req.Header.Set("X-Forwarded-For", "::1")

	rec := httptest.NewRecorder()
	p.HandleBackendProxy(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("proxy returned %d before reaching backend: %s", rec.Code, rec.Body.String())
	}

	got := <-ch
	if len(got) != 1 || got[0] != "2001:db8::1" {
		t.Fatalf("X-Forwarded-For must be exactly [2001:db8::1], got %v", got)
	}
}

// A missing pin must fail at construction time, not degrade to system roots on
// every request.
func TestMissingPinFailsFast(t *testing.T) {
	t.Setenv("GHOSTLINK_TLS_CERT_PATH", filepath.Join(t.TempDir(), "missing.pem"))
	if _, err := NewChatProxy("https://127.0.0.1:8003"); err == nil {
		t.Fatal("expected NewChatProxy to fail when HTTPS backend has no pinned certificate")
	}
}

// A valid TLS endpoint presenting a different certificate than the pin must be
// rejected, not silently trusted.
func TestWrongPinnedCertIsRejected(t *testing.T) {
	pinned, _ := newCertServer(t)
	defer pinned.Close()
	other, _ := newCertServer(t)
	defer other.Close()

	if bytes.Equal(pinned.Certificate().Raw, mustCert(t, other).Raw) {
		t.Fatal("test setup: servers share a certificate, cannot test rejection")
	}

	t.Setenv("GHOSTLINK_TLS_CERT_PATH", writeTempCert(t, pinned))
	p := mustProxy(t, other.URL)

	rec := httptest.NewRecorder()
	p.HandleBackendProxy(rec, httptest.NewRequest(http.MethodGet, "/api/metrics", nil))

	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("expected 503 for a certificate that does not match the pin, got %d: %s", rec.Code, rec.Body.String())
	}
	if !strings.Contains(rec.Body.String(), "backend unreachable") {
		t.Fatalf("expected an upstream_error body, got %s", rec.Body.String())
	}
}
