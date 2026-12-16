package ratelimit

import (
	"fmt"
	"net/http/httptest"
	"testing"
	"time"
)

func TestAllowUnderLimit(t *testing.T) {
	l := New(3, time.Minute)
	for i := 0; i < 3; i++ {
		if !l.Allow("client-a") {
			t.Fatalf("request %d should be allowed under a limit of 3", i+1)
		}
	}
}

func TestAllowBlocksOverLimit(t *testing.T) {
	l := New(2, time.Minute)
	l.Allow("client-a")
	l.Allow("client-a")
	if l.Allow("client-a") {
		t.Fatal("3rd request should be blocked at a limit of 2")
	}
}

func TestAllowIsolatesClients(t *testing.T) {
	l := New(1, time.Minute)
	if !l.Allow("client-a") {
		t.Fatal("client-a's first request should be allowed")
	}
	if !l.Allow("client-b") {
		t.Fatal("client-b should have its own independent limit")
	}
	if l.Allow("client-a") {
		t.Fatal("client-a's second request should still be blocked")
	}
}

func TestAllowResetsAfterWindowExpires(t *testing.T) {
	l := New(1, 20*time.Millisecond)
	if !l.Allow("client-a") {
		t.Fatal("first request should be allowed")
	}
	if l.Allow("client-a") {
		t.Fatal("second request within the window should be blocked")
	}
	time.Sleep(30 * time.Millisecond)
	if !l.Allow("client-a") {
		t.Fatal("request after the window expires should be allowed again")
	}
}

func TestClientKeyIgnoresForwardedFor(t *testing.T) {
	r := httptest.NewRequest("GET", "/", nil)
	r.RemoteAddr = "10.0.0.1:1234"
	r.Header.Set("X-Forwarded-For", "203.0.113.5, 10.0.0.1")

	if got := ClientKey(r); got != "10.0.0.1" {
		t.Errorf("X-Forwarded-For must be ignored; expected peer IP 10.0.0.1, got %q", got)
	}
}

func TestClientKeyStripsPortAndFallsBackToRemoteAddr(t *testing.T) {
	r := httptest.NewRequest("GET", "/", nil)
	r.RemoteAddr = "10.0.0.1:1234"
	if got := ClientKey(r); got != "10.0.0.1" {
		t.Errorf("expected peer IP without port, got %q", got)
	}

	bare := httptest.NewRequest("GET", "/", nil)
	bare.RemoteAddr = "10.0.0.1"
	if got := ClientKey(bare); got != "10.0.0.1" {
		t.Errorf("expected raw RemoteAddr fallback when no port is present, got %q", got)
	}
}

func TestClientKeyIPv6(t *testing.T) {
	r := httptest.NewRequest("GET", "/", nil)
	r.RemoteAddr = "[::1]:12345"

	if got := ClientKey(r); got != "::1" {
		t.Errorf("expected ::1, got %q", got)
	}
}

func TestClientKeySameIPDifferentPortsOneBucket(t *testing.T) {
	l := New(2, time.Minute)
	a := httptest.NewRequest("GET", "/", nil)
	a.RemoteAddr = "10.0.0.5:40000"
	b := httptest.NewRequest("GET", "/", nil)
	b.RemoteAddr = "10.0.0.5:40001"

	if !l.Allow(ClientKey(a)) || !l.Allow(ClientKey(b)) {
		t.Fatal("first two requests should be allowed")
	}
	if l.Allow(ClientKey(a)) {
		t.Fatal("same IP with different source ports must share a bucket")
	}
}

func TestClientKeyXFFRotationNoBypass(t *testing.T) {
	l := New(2, time.Minute)
	for i := 0; i < 5; i++ {
		r := httptest.NewRequest("GET", "/", nil)
		r.RemoteAddr = "10.0.0.5:40000"
		r.Header.Set("X-Forwarded-For", fmt.Sprintf("127.0.0.%d", i))
		allowed := l.Allow(ClientKey(r))
		if i < 2 && !allowed {
			t.Fatalf("request %d should be allowed under limit of 2", i)
		}
		if i >= 2 && allowed {
			t.Fatalf("X-Forwarded-For rotation bypassed rate limit at i=%d", i)
		}
	}
}

func TestClientKeyIPv6LinkLocalZone(t *testing.T) {
	r := httptest.NewRequest("GET", "/", nil)
	r.RemoteAddr = "[fe80::1%eth0]:54321"

	if got := ClientKey(r); got != "fe80::1%eth0" {
		t.Errorf("expected fe80::1%%eth0, got %q", got)
	}
}
