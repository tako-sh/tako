package internal

import (
	"os"
	"reflect"
	"testing"
)

// The bootstrap envelope tako-core owns in test-support/wire/ (see its README).
const wireBootstrapFixture = "../../../test-support/wire/bootstrap.json"

func TestBootstrapFixtureParses(t *testing.T) {
	data, err := os.ReadFile(wireBootstrapFixture)
	if err != nil {
		t.Fatalf("wire fixtures not found (run from a full checkout): %v", err)
	}
	t.Setenv(BootstrapDataEnv, string(data))
	t.Setenv("DATABASE_URL", "postgresql://db/app")
	t.Setenv("API_KEY", "key-123")
	bootstrap := BootstrapFromRuntime()
	want := &Bootstrap{
		Token:   "tok-abc",
		Secrets: map[string]string{"DATABASE_URL": "postgresql://db/app", "API_KEY": "key-123"},
		Databases: map[string]DatabaseConnection{
			"main": {URL: "http://127.0.0.1:9845", AuthToken: "token-example"},
		},
		KV: map[string]KVConnection{
			"sessions": {Token: "kv-token-example"},
		},
	}
	if !reflect.DeepEqual(bootstrap, want) {
		t.Fatalf("bootstrap parsed as %#v", bootstrap)
	}
	if _, set := os.LookupEnv(BootstrapDataEnv); set {
		t.Fatalf("%s must be cleared after it is read", BootstrapDataEnv)
	}
}
