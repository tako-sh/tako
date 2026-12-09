package internal

import (
	"os"
)

// Config holds runtime configuration parsed from environment variables and the bootstrap envelope.
type Config struct {
	// AppName is the Tako app identity from TAKO_APP_NAME.
	AppName string
	// InstanceID is the 8-char instance identifier assigned by tako-server.
	InstanceID string
	// Version is the deploy version string from TAKO_BUILD.
	Version string
	// Host is the address to bind to. Defaults to "0.0.0.0".
	Host string
	// Port is the TCP port to listen on. Defaults to "3000".
	Port string
	// InternalToken authenticates Host:<app>.tako requests from tako-server.
	// Delivered on the fd 3 bootstrap envelope. Empty in dev mode (no auth required).
	InternalToken string
}

// ParseConfig reads configuration from environment variables
// and the given bootstrap envelope (may be nil in dev mode).
func ParseConfig(bootstrap *Bootstrap) Config {
	return ParseConfigFrom(os.Getenv, bootstrap)
}

// ParseConfigFrom reads configuration from the given env lookup and bootstrap envelope.
func ParseConfigFrom(getenv func(string) string, bootstrap *Bootstrap) Config {
	cfg := Config{
		Host: "0.0.0.0",
		Port: "3000",
	}

	cfg.InstanceID = getenv("TAKO_INSTANCE_ID")
	cfg.Version = getenv("TAKO_BUILD")
	cfg.AppName = getenv("TAKO_APP_NAME")
	if host := getenv("HOST"); host != "" {
		cfg.Host = host
	}
	if port := getenv("PORT"); port != "" {
		cfg.Port = port
	}

	if bootstrap != nil {
		cfg.InternalToken = bootstrap.Token
	}

	return cfg
}
