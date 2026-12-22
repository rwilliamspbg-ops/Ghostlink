package proxy

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
)

// bufferPool reuses 4KB forwarding buffers to eliminate per-request heap
// allocations on the hot path. Without this, every proxied request allocates
// a fresh 4KB buffer that becomes garbage immediately after the response
// body is drained.
var bufferPool = sync.Pool{
	New: func() interface{} {
		return make([]byte, 4096)
	},
}

// resolveBackendCertPath picks ghost-link's self-signed certificate.
//
// Resolution order:
//  1. GHOSTLINK_TLS_CERT_PATH (explicit; wins even if the file is missing, so a
//     deployment typo fails loudly instead of silently trusting another file)
//  2. <dir containing the control-plane binary>/tls_cert.pem (release bundles
//     ship the binary and gui/dist together; the cwd is not reliable under
//     systemd/docker)
//  3. ./tls_cert.pem (dev: `go run .` from the repo root, where the API wrote it)
//
// The old behaviour only checked the cwd, which made every proxied request fail
// with a bare 503 whenever the gateway was started from any other directory.
func resolveBackendCertPath() string {
	if p := os.Getenv("GHOSTLINK_TLS_CERT_PATH"); p != "" {
		return p
	}
	if exe, err := os.Executable(); err == nil {
		cand := filepath.Join(filepath.Dir(exe), "tls_cert.pem")
		if info, err := os.Stat(cand); err == nil && !info.IsDir() {
			return cand
		}
	}
	if wd, err := os.Getwd(); err == nil {
		return filepath.Join(wd, "tls_cert.pem")
	}
	return "tls_cert.pem"
}

// loadPinnedCert loads the certificate the control-plane will trust for HTTPS
// backends. The pin is the exact leaf certificate, not a CA: ghost-link uses a
// self-signed cert per installation, so there is no chain to build.
func loadPinnedCert() (cert *x509.Certificate, leafDER []byte, pool *x509.CertPool, path string, err error) {
	path = resolveBackendCertPath()
	pemBytes, err := os.ReadFile(path)
	if err != nil {
		return nil, nil, nil, path, fmt.Errorf("reading pinned TLS cert %s: %w (set GHOSTLINK_TLS_CERT_PATH or place tls_cert.pem next to the control-plane binary)", path, err)
	}
	block, _ := pem.Decode(pemBytes)
	if block == nil {
		return nil, nil, nil, path, fmt.Errorf("pinned TLS cert %s contains no PEM block", path)
	}
	parsed, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		return nil, nil, nil, path, fmt.Errorf("parsing pinned TLS cert %s: %w", path, err)
	}
	cert = parsed
	pool = x509.NewCertPool()
	pool.AddCert(cert)
	return cert, block.Bytes, pool, path, nil
}

// corsHeaders are owned by the gateway's corsMiddleware, not the upstream
// backend — see the skip in forward() below.
var corsHeaders = map[string]bool{
	http.CanonicalHeaderKey("Access-Control-Allow-Origin"):      true,
	http.CanonicalHeaderKey("Access-Control-Allow-Methods"):     true,
	http.CanonicalHeaderKey("Access-Control-Allow-Headers"):     true,
	http.CanonicalHeaderKey("Access-Control-Allow-Credentials"): true,
	http.CanonicalHeaderKey("Access-Control-Expose-Headers"):    true,
}

// newBackendClient builds the HTTP client used for upstream requests.
//
// For HTTPS it pins the exact self-signed certificate loaded from
// loadPinnedCert and verifies the presented leaf against that pin. Hostname
// verification is disabled only for this pinned certificate: ghost-link's cert
// is generated for the bind address (localhost/127.0.0.1, or the non-loopback
// bind host), which may not match a container/service alias, and pinning the
// leaf is a stronger guarantee than trusting a public CA store for a private
// install. A peer presenting any other certificate is rejected.
func newBackendClient(backendURL string) (*http.Client, string, error) {
	parsed, err := url.Parse(backendURL)
	if err != nil {
		return nil, "", fmt.Errorf("parsing backend URL %s: %w", backendURL, err)
	}
	if !strings.EqualFold(parsed.Scheme, "https") {
		return &http.Client{}, "", nil
	}
	_, leafDER, pool, certPath, err := loadPinnedCert()
	if err != nil {
		return nil, "", err
	}
	client := &http.Client{Transport: &http.Transport{
		TLSClientConfig: &tls.Config{
			RootCAs:    pool,
			MinVersion: tls.VersionTLS12,
			// Required so Go does not reject the peer on name mismatch before
			// VerifyPeerCertificate runs; the pin below is the actual check.
			InsecureSkipVerify: true,
			VerifyPeerCertificate: func(raw [][]byte, _ [][]*x509.Certificate) error {
				if len(raw) == 0 {
					return fmt.Errorf("backend presented no certificate")
				}
				if !bytes.Equal(raw[0], leafDER) {
					return fmt.Errorf("presented certificate does not match pinned %s", certPath)
				}
				return nil
			},
		},
	}}
	return client, certPath, nil
}

type ChatProxy struct {
	BackendURL string
	Client     *http.Client
	// CertPath is the pinned certificate used for HTTPS backends (empty for
	// plain HTTP). Set by NewChatProxy for startup logging/debugging.
	CertPath string
}

// NewChatProxy returns a proxy for backendURL, or an error describing why the
// upstream cannot be trusted (e.g. HTTPS with no pinned certificate). Callers
// should fail fast on that error rather than serve 503s per request.
func NewChatProxy(backendURL string) (*ChatProxy, error) {
	client, certPath, err := newBackendClient(backendURL)
	if err != nil {
		return nil, err
	}
	return &ChatProxy{
		BackendURL: strings.TrimRight(backendURL, "/"),
		Client:     client,
		CertPath:   certPath,
	}, nil
}

func (p *ChatProxy) HandleChatCompletions(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "Method not allowed", http.StatusMethodNotAllowed)
		return
	}
	p.forward(w, r, "/v1/chat/completions")
}

// HandleBackendProxy reverse-proxies GUI/API paths to ghost-link.
// Prevents 404/405 when clients accidentally target the control-plane port
// for /api/models, /api/settings, /api/inference/chat, etc.
func (p *ChatProxy) HandleBackendProxy(w http.ResponseWriter, r *http.Request) {
	p.forward(w, r, r.URL.RequestURI())
}

func (p *ChatProxy) forward(w http.ResponseWriter, r *http.Request, path string) {
	if !strings.HasPrefix(path, "/") {
		path = "/" + path
	}

	url := p.BackendURL + path
	req, err := http.NewRequest(r.Method, url, r.Body)
	if err != nil {
		http.Error(w, "Failed to create backend request", http.StatusInternalServerError)
		return
	}
	req.Header = r.Header.Clone()
	// Overwrite X-Forwarded-For with the authoritative peer IP (IPv6-safe) and
	// strip alternate client-controlled forwarding headers so downstream
	// loopback checks (such as ghost-link's bootstrap endpoint) cannot be spoofed.
	if host, _, err := net.SplitHostPort(r.RemoteAddr); err == nil {
		req.Header.Set("X-Forwarded-For", host)
	} else if r.RemoteAddr != "" {
		req.Header.Set("X-Forwarded-For", r.RemoteAddr)
	} else {
		req.Header.Del("X-Forwarded-For")
	}
	req.Header.Del("X-Real-Ip")
	req.Header.Del("Forwarded")

	client := p.Client
	if client == nil {
		client = http.DefaultClient
	}
	resp, err := client.Do(req)
	if err != nil {
		log.Printf("ghostlink control-plane: upstream %s %s failed: %v", r.Method, path, err)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusServiceUnavailable)
		_ = json.NewEncoder(w).Encode(map[string]any{
			"error": map[string]any{
				"message": "backend unreachable: " + err.Error(),
				"type":    "upstream_error",
			},
		})
		return
	}
	defer resp.Body.Close()

	for k, v := range resp.Header {
		if corsHeaders[k] {
			// The gateway's own corsMiddleware already set these on w via
			// Set() before we got here. ghost-link sets its own permissive
			// CORS headers too (same-origin callers hitting it directly
			// still need them), so blindly copying would Add() a second
			// value onto an already-Set() header — e.g. two
			// Access-Control-Allow-Origin values, which browsers treat as
			// an invalid CORS response and hard-fail the request even
			// though curl/server-to-server callers don't care.
			continue
		}
		for _, vv := range v {
			w.Header().Add(k, vv)
		}
	}
	w.WriteHeader(resp.StatusCode)

	// Flush after every chunk instead of a single buffered io.Copy. Without
	// this, SSE token-by-token chat streaming (and the Ollama pull-progress
	// stream) would sit in Go's default write buffer until it filled or the
	// response ended — silently turning real-time streaming back into a
	// long wait-then-dump for anything routed through this proxy.
	flusher, canFlush := w.(http.Flusher)
	buf := bufferPool.Get().([]byte)
	defer bufferPool.Put(buf)
	for {
		n, readErr := resp.Body.Read(buf)
		if n > 0 {
			if _, writeErr := w.Write(buf[:n]); writeErr != nil {
				return
			}
			if canFlush {
				flusher.Flush()
			}
		}
		if readErr != nil {
			return
		}
	}
}
