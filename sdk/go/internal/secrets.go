package internal

import (
	"encoding/json"
	"fmt"
	"os"
	"sync"
)

const BootstrapDataEnv = "TAKO_BOOTSTRAP_DATA"
const bootstrapMount = "/run/tako-bootstrap.json"

// Bootstrap contains SDK credentials and only the app secrets named by Tako.
// App secret values come from their own environment variables.
type Bootstrap struct {
	Token     string                        `json:"-"`
	Secrets   map[string]string             `json:"-"`
	Databases map[string]DatabaseConnection `json:"databases,omitempty"`
	KV        map[string]KVConnection       `json:"kv,omitempty"`
}

// DatabaseConnection is one database binding: where the app reaches the
// Tako-hosted database and the token that authorizes the binding.
type DatabaseConnection struct {
	URL       string `json:"url"`
	AuthToken string `json:"authToken"`
}

// KVConnection is one KV store binding: the token that authorizes it, which
// the SDK sends with each request through the internal socket.
type KVConnection struct {
	Token string `json:"token"`
}

// BootstrapFromRuntime consumes the metadata variable once at startup.
func BootstrapFromRuntime() *Bootstrap {
	return readContainerBootstrap(os.ReadFile)
}

func readContainerBootstrap(readFile func(string) ([]byte, error)) *Bootstrap {
	data := os.Getenv(BootstrapDataEnv)
	if data == "" {
		return nil
	}
	clearBootstrapEnv()
	if data == "file:"+bootstrapMount {
		payload, err := readFile(bootstrapMount)
		if err != nil {
			fmt.Fprintf(os.Stderr, "tako: failed to read mounted bootstrap: %v\n", err)
			os.Exit(1)
		}
		return mustParseBootstrap(payload, bootstrapMount)
	}
	return mustParseBootstrap([]byte(data), BootstrapDataEnv)
}

func clearBootstrapEnv() {
	if err := os.Unsetenv(BootstrapDataEnv); err != nil {
		fmt.Fprintf(os.Stderr, "tako: failed to clear %s: %v\n", BootstrapDataEnv, err)
		os.Exit(1)
	}
}

func mustParseBootstrap(data []byte, source string) *Bootstrap {
	b, err := parseBootstrap(data)
	if err != nil {
		// Decoder diagnostics can include bytes from the secret envelope.
		fmt.Fprintf(os.Stderr, "tako: invalid bootstrap JSON from %s\n", source)
		os.Exit(1)
	}
	return b
}

func parseBootstrap(data []byte) (*Bootstrap, error) {
	var wire struct {
		Bootstrap
		TokenValue  *string  `json:"token"`
		SecretNames []string `json:"secretNames"`
	}
	if err := json.Unmarshal(data, &wire); err != nil {
		return nil, err
	}
	if wire.TokenValue == nil || wire.SecretNames == nil {
		return nil, fmt.Errorf("missing bootstrap token or secret names")
	}
	b := &wire.Bootstrap
	b.Token = *wire.TokenValue
	b.Secrets = make(map[string]string, len(wire.SecretNames))
	for _, name := range wire.SecretNames {
		if value, ok := os.LookupEnv(name); ok {
			b.Secrets[name] = value
		}
	}
	return b, nil
}

// SecretStore is a thread-safe store for Tako-managed secrets.
type SecretStore struct {
	mu      sync.RWMutex
	secrets map[string]string
}

// NewSecretStore creates an empty secret store.
func NewSecretStore() *SecretStore {
	return &SecretStore{
		secrets: make(map[string]string),
	}
}

// Get returns a single secret value by name.
// Returns empty string if the secret doesn't exist.
func (s *SecretStore) Get(name string) string {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.secrets[name]
}

// Inject replaces all secrets with the given map.
func (s *SecretStore) Inject(secrets map[string]string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.secrets = secrets
}

// String returns "[REDACTED]" to prevent accidental logging.
func (s *SecretStore) String() string {
	return "[REDACTED]"
}
