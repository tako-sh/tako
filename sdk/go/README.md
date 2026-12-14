# Go SDK

The `tako.sh` Go module is the Tako SDK for Go. It handles the Tako protocol
(TCP serving, health checks, secrets) and exposes channels, presence, stores,
databases, KV, network calls, and schema export. Workflow APIs live in the
[`workflow`](./workflow/) package.

Most Go frameworks implement `http.Handler` and work directly with
`ListenAndServe`:

```go
import (
    "net/http"

    "tako.sh"
)

func main() {
    mux := http.NewServeMux()
    mux.HandleFunc("/", handler)
    tako.ListenAndServe(mux)
}
```

Secrets are accessed through a generated `Secrets` struct in `tako_secrets.go`.
Run `tako generate` to create it from the project's secret definitions.

Run the tests from this directory with `go test ./...`. Releases are tagged
`sdk/go/vX.Y.Z`.
