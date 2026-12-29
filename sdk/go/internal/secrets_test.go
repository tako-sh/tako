package internal

import (
	"os"
	"strings"
	"sync"
	"testing"
)

func TestSecretStoreGetEmpty(t *testing.T) {
	s := NewSecretStore()
	if got := s.Get("missing"); got != "" {
		t.Errorf("Get(missing) = %q, want empty", got)
	}
}

func TestSecretStoreInjectAndGet(t *testing.T) {
	s := NewSecretStore()
	s.Inject(map[string]string{"DB_URL": "postgresql://...", "API_KEY": "secret123"})

	if got := s.Get("DB_URL"); got != "postgresql://..." {
		t.Errorf("Get(DB_URL) = %q, want %q", got, "postgresql://...")
	}
	if got := s.Get("API_KEY"); got != "secret123" {
		t.Errorf("Get(API_KEY) = %q, want %q", got, "secret123")
	}
}

func TestSecretStoreString(t *testing.T) {
	s := NewSecretStore()
	s.Inject(map[string]string{"KEY": "value"})

	if got := s.String(); got != "[REDACTED]" {
		t.Errorf("String() = %q, want %q", got, "[REDACTED]")
	}
}

func TestSecretStoreConcurrent(t *testing.T) {
	s := NewSecretStore()
	s.Inject(map[string]string{"KEY": "initial"})

	var wg sync.WaitGroup
	for i := 0; i < 100; i++ {
		wg.Add(2)
		go func() {
			defer wg.Done()
			_ = s.Get("KEY")
		}()
		go func() {
			defer wg.Done()
			s.Inject(map[string]string{"KEY": "updated"})
		}()
	}
	wg.Wait()
}

func TestBootstrapFromEnvRemovesEnv(t *testing.T) {
	t.Setenv(BootstrapDataEnv, `{"token":"env-token","secretNames":["KEY","EMPTY"]}`)
	t.Setenv("KEY", "value")
	t.Setenv("EMPTY", "")
	t.Setenv("UNRELATED", "private")

	b := BootstrapFromRuntime()
	if len(b.Secrets) != 2 || os.Getenv("KEY") != "value" || BootstrapFromRuntime() != nil {
		t.Fatal("expected only named secrets and one-time consumption of metadata")
	}
	if b == nil {
		t.Fatal("bootstrapFromEnv() returned nil, want envelope")
	}
	if b.Token != "env-token" {
		t.Errorf("Token = %q, want %q", b.Token, "env-token")
	}
	if got := b.Secrets["KEY"]; got != "value" {
		t.Errorf("KEY = %q, want %q", got, "value")
	}
	if got := os.Getenv(BootstrapDataEnv); got != "" {
		t.Errorf("%s still set after read: %q", BootstrapDataEnv, got)
	}
}

func TestBootstrapFromMountedEnvelope(t *testing.T) {
	t.Setenv(BootstrapDataEnv, "file:/run/tako-bootstrap.json")
	secret := strings.Repeat("界", 65536)
	b := readContainerBootstrap(func(path string) ([]byte, error) {
		if path != "/run/tako-bootstrap.json" {
			t.Fatalf("unexpected mount path %s", path)
		}
		return []byte(`{"token":"mounted","secretNames":[],"kv":{"cache":{"token":"` + secret + `"}}}`), nil
	})
	if b == nil || b.Token != "mounted" || b.KV["cache"].Token != secret {
		t.Fatal("mounted bootstrap was not delivered intact")
	}
	if _, ok := os.LookupEnv(BootstrapDataEnv); ok {
		t.Fatal("bootstrap marker was inherited")
	}
}

func TestInvalidBootstrapReturnsNoPartialSecrets(t *testing.T) {
	for _, data := range []string{`{"token":"private",`, `{"token":"private","secretNames":false}`} {
		if b, err := parseBootstrap([]byte(data)); b != nil || err == nil {
			t.Fatal("expected a malformed envelope to fail without returning data")
		}
	}
}
