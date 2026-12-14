package tako

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tako.sh/internal"
)

func TestGetDatabaseReadsBootstrapBindings(t *testing.T) {
	previous := bootstrap
	t.Cleanup(func() { bootstrap = previous })
	bootstrap = &internal.Bootstrap{
		Token:   "tok",
		Secrets: map[string]string{},
		Databases: map[string]internal.DatabaseConnection{
			"main":  {URL: "http://127.0.0.1:9845", AuthToken: "secret-token"},
			"audit": {URL: "http://127.0.0.1:9845", AuthToken: "other"},
		},
	}

	main, ok := GetDB("main")
	if !ok || main.URL != "http://127.0.0.1:9845" || main.AuthToken != "secret-token" {
		t.Fatalf("GetDB(main) = %v, %v", main, ok)
	}
	if got := main.DSN(); got != "http://127.0.0.1:9845?authToken=secret-token" {
		t.Fatalf("DSN() = %q", got)
	}
	encoded, err := json.Marshal(map[string]DB{"main": main})
	if err != nil {
		t.Fatalf("json.Marshal: %v", err)
	}
	for _, text := range []string{main.String(), fmt.Sprintf("%v", main), fmt.Sprintf("%#v", main), string(encoded)} {
		if strings.Contains(text, "secret-token") {
			t.Fatalf("formatted database leaks its token: %s", text)
		}
	}
	if !strings.Contains(string(encoded), "http://127.0.0.1:9845") {
		t.Fatalf("encoded database lost its URL: %s", encoded)
	}
	if _, ok := GetDB("missing"); ok {
		t.Fatal("GetDB(missing) must report false")
	}
	if got := DBNames(); strings.Join(got, ",") != "audit,main" {
		t.Fatalf("DBNames() = %v", got)
	}
}

func TestGetDatabaseWithoutBootstrap(t *testing.T) {
	previous := bootstrap
	t.Cleanup(func() { bootstrap = previous })
	bootstrap = nil
	if _, ok := GetDB("main"); ok {
		t.Fatal("no bootstrap means no databases")
	}
	if DBNames() != nil {
		t.Fatal("no bootstrap means no names")
	}
}

func TestContainerDatabaseBindings(t *testing.T) {
	previous := bootstrap
	t.Cleanup(func() { bootstrap = previous })
	const url = "unix:///run/tako/db.sock"
	bootstrap = &internal.Bootstrap{Databases: map[string]internal.DatabaseConnection{
		"main":  {URL: url, AuthToken: "first"},
		"audit": {URL: url, AuthToken: "second"},
	}}
	main, ok := GetDB("main")
	if !ok || !strings.HasPrefix(main.URL, "http://127.0.0.1:") || main.AuthToken != "first" {
		t.Fatalf("invalid container binding %v", main)
	}
	audit, ok := GetDB("audit")
	if !ok || audit.URL != main.URL || audit.AuthToken != "second" {
		t.Fatalf("invalid container binding %v", audit)
	}
}

func TestDatabaseRelay(t *testing.T) {
	path := filepath.Join(t.TempDir(), "db.sock")
	socket, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer socket.Close()
	server := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.WriteString(w, r.URL.Path+" "+r.Header.Get("Authorization"))
	})}
	defer server.Close()
	go server.Serve(socket)
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	go serveDatabase(listener, path)
	request, err := http.NewRequest("POST", "http://"+listener.Addr().String()+"/v3/pipeline", nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer token")
	response, err := (&http.Client{Timeout: 3 * time.Second}).Do(request)
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	data, err := io.ReadAll(response.Body)
	if err != nil || string(data) != "/v3/pipeline Bearer token" {
		t.Fatalf("database relay returned %q, %v", data, err)
	}
}
