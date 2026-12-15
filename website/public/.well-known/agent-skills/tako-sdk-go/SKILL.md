---
name: tako-sdk-go
description: >-
  tako.sh Go SDK: ListenAndServe for http.Handler, Listener for custom servers,
  typed secrets via tako generate, authenticated presence and live Stores with cached offline reads.
type: framework
library: tako.sh
sources:
  - tako-sh/tako:sdk/go/tako.go
  - tako-sh/tako:sdk/go/presence.go
  - tako-sh/tako:sdk/go/store.go
  - tako-sh/tako:sdk/go/internal
  - tako-sh/tako:sdk/go/schema
  - tako-sh/tako:sdk/go/workflow
---

# Tako SDK (`tako.sh` Go module)

Runtime SDK for Go apps deployed with Tako.

> **CRITICAL**: The Go SDK is **required** — your app must call `tako.ListenAndServe()` or use `tako.Listener()` to speak the Tako protocol (health checks, graceful shutdown). Secrets are loaded from the Tako bootstrap envelope at init time: fd 3 first for native processes, then `TAKO_BOOTSTRAP_DATA` for containers.

> **CRITICAL**: Any framework that implements `http.Handler` works directly with `ListenAndServe`. Use `Listener` for frameworks that own their server loop, such as Fiber (fasthttp), and retain authenticated Tako protocol handling.

## Core Concept: http.Handler

Tako wraps any standard `http.Handler`:

```go
package main

import (
	"net/http"
	"tako.sh"
)

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("Hello from Tako!"))
	})
	tako.ListenAndServe(mux)
}
```

This is a complete Tako app. `ListenAndServe` handles:

- Binding to the correct address (from Tako environment or `0.0.0.0:3000`)
- Intercepting `Host: <app>.tako` requests for health checks and channel auth
- Graceful shutdown on SIGTERM/SIGINT (10-second grace period)

## API

### `tako.ListenAndServe(handler http.Handler) error`

Wraps the handler with Tako protocol and starts serving. Blocks until shutdown.

Works with any `http.Handler`:

```go
// net/http
mux := http.NewServeMux()
tako.ListenAndServe(mux)

// Gin
r := gin.Default()
tako.ListenAndServe(r)

// Echo
e := echo.New()
tako.ListenAndServe(e)

// Chi
r := chi.NewRouter()
tako.ListenAndServe(r)
```

### `tako.Listener() (net.Listener, error)`

Returns a `net.Listener` for frameworks that manage their own server:

```go
// Fiber (fasthttp — does not implement http.Handler)
ln, err := tako.Listener()
if err != nil {
    log.Fatal(err)
}
app := fiber.New()
app.Listener(ln)
```

**Important:** When using `Listener()` directly, your app must handle the Tako protocol itself (authenticated health checks on `Host: <app>.tako`). Most apps should use `ListenAndServe` instead.

### `tako.InstanceID() string`

Returns the 8-char instance identifier assigned by tako-server. Empty in dev mode.

```go
slog.Info("request handled", "instance", tako.InstanceID())
```

### `tako.Version() string`

Returns the deploy version string. Empty in dev mode.

### `tako.Uptime() time.Duration`

Returns time since process start.

### `tako.GetSecret(name string) string`

Returns a secret value by name. Prefer the generated `Secrets` struct instead of calling this directly.

### `tako.GetDB(name string) (tako.DB, bool)`

Returns the hosted database bound as `name` in `[envs.<env>].db`, or `false` when the environment does not bind it. `tako.DBNames()` lists bound names.

### `tako.GetKV(name string) (*tako.KV, bool)`

Returns the KV store bound as `name` in `[envs.<env>].kv`, or `false` when the environment does not bind it. `tako.KVNames()` lists bound names, sorted.

## Databases

Tako-hosted Limebase (Turso) databases are created with `tako db create <name>` (administrator permission) and served over the libSQL HTTP protocol next to the app. `Database` has `URL` and `AuthToken`; `DSN()` returns the URL with `authToken` as a query parameter for the `libsql` driver of `libsql-client-go`:

```go
import (
	"database/sql"
	"log"

	_ "github.com/tursodatabase/libsql-client-go/libsql"
	"tako.sh"
)

main, ok := tako.GetDB("main")
if !ok {
	log.Fatal("no database is bound as main")
}
db, err := sql.Open("libsql", main.DSN())
```

Formatting a `Database` with `%v` or `%#v`, or encoding it as JSON, redacts the token; do not log `DSN()`. `tako dev` and `tako run` serve bindings from `.tako/data/databases/<database>.limebase`. Put SQL migrations in `migrations/` (`migrations/<binding>/` for several bindings); Tako applies pending ones on deploy, in `tako dev`, and in `tako run`. Run a custom migration tool as a release hook with temporary credentials. Tako tests `libsql-client-go` with `DSN()`; other Go drivers must speak Hrana over HTTP with JSON. Use the current SDK for SQL bindings in production. The SDK forwards a process-local libSQL HTTP URL to the deployment’s private socket. In Compose, set `x-tako.sdk: true` on each service that needs the group’s bindings.

## KV stores

Tako-hosted KV stores hold JSON values by key, each with an optional TTL, on one server of the network, reachable from apps on every server. Use them for values any server may need next: login and WebAuthn challenges, one-time tokens, sessions, and feature flags. Create one with `tako kv create <name> --server <server>` (administrator permission) and bind it with `kv = { sessions = "<name>" }` under `[envs.<env>]`; an environment can bind several stores, and several apps can bind one. `*tako.KV` has `Get`, `Put`, and `Delete`, sent through the internal socket with the binding's token:

```go
import (
	"context"
	"errors"
	"time"

	"tako.sh"
)

type Challenge struct {
	Challenge string `json:"challenge"`
}

func issue(ctx context.Context, userID, challenge string) error {
	sessions, ok := tako.GetKV("sessions")
	if !ok {
		return errors.New("no KV store bound as sessions")
	}
	// Without tako.WithTTL the key stays until deleted.
	return sessions.Put(ctx, "challenge:"+userID, Challenge{challenge}, tako.WithTTL(5*time.Minute))
}

// Reads the challenge on whichever server handles the response, then removes it.
func consume(ctx context.Context, userID string) (Challenge, bool, error) {
	var issued Challenge
	sessions, ok := tako.GetKV("sessions")
	if !ok {
		return issued, false, errors.New("no KV store bound as sessions")
	}
	found, err := sessions.Get(ctx, "challenge:"+userID, &issued)
	if err != nil || !found {
		return issued, found, err
	}
	return issued, true, sessions.Delete(ctx, "challenge:"+userID)
}
```

`Get(ctx, key, &value)` JSON-decodes into `value` and reports whether the key was set; a missing or expired key leaves `value` unchanged. `Put` JSON-encodes the value and replaces its TTL; `Delete` succeeds for a missing key. Each call honors `ctx` and stops after 30 seconds. Keys are 1 byte to 1 KiB; values are at most 256 KiB of JSON. Rejections are `*tako.ServerError`; match them with `errors.Is(err, tako.ErrInvalidRequest)` or `tako.ErrUnavailable` (binding changed, store's server unreachable or restarting). A store has no size limit beyond its server's disk, and nothing is evicted. There are no atomic counters, compare-and-set, or transactions: concurrent read-modify-write of one key can lose an update. Formatting a `*KV` or encoding it as JSON shows only its binding name. An environment's `db` and `kv` share one set of binding names, and store names share the network's namespace with databases. Every write is on disk before it is acknowledged, and stores support encrypted Limebase backups (`[envs.<env>].backup.storage` or `[kv.<name>].backup`). `tako kv restore <store>` recovers only the latest confirmed backup. KV imports and exports use portable redb files. `tako dev` and `tako run` serve bindings from `.tako/data/kv/<store>/` through their internal sockets. SDK-enabled containers reach KV over the deployment’s private internal socket. In Compose, set `x-tako.sdk: true` on each service that needs the group’s bindings.

## Secrets

Secrets are accessed via a generated struct — type-safe with autocompletion:

```go
db := Secrets.DatabaseUrl()
key := Secrets.ApiKey()
```

Generate (or update) the typed secrets file:

```bash
tako generate
```

This reads secret names from the local secret state and published cache and generates `tako_secrets.go`:

```go
// Code generated by tako generate. DO NOT EDIT.
package main

import "tako.sh"

var Secrets = struct {
	ApiKey      func() string
	DatabaseUrl func() string
}{
	ApiKey:      func() string { return tako.GetSecret("API_KEY") },
	DatabaseUrl: func() string { return tako.GetSecret("DATABASE_URL") },
}
```

Run `tako generate` after adding or removing secrets. `tako gen` and `tako g` are aliases.

## Presence

Register presence spaces with `tako.RegisterPresence` before calling `tako.ListenAndServe`. Presence shares the channel authorization model and internal discovery endpoints. It uses a separate namespace and WebSocket transport automatically; there is no `Transport` option.

```go
import (
    "encoding/json"
    "tako.sh"
)

func registerChatPresence() {
    tako.RegisterPresence("chat", tako.PresenceDefinition{
        ParamsSchema: json.RawMessage(`{
            "type": "object",
            "properties": {"chatId": {"type": "string", "minLength": 1}},
            "required": ["chatId"]
        }`),
        Auth: &tako.ChannelAuthScheme{HeaderName: "authorization"},
        MaxConnectionLifetimeMs: 60_000,
        Verify: func(input tako.VerifyInput) tako.ChannelAuthDecision {
            var params struct { ChatID string `json:"chatId"` }
            if input.Header == nil || json.Unmarshal(input.Params, &params) != nil {
                return tako.RejectChannel()
            }
            user, err := verifyToken(input.Header.Value)
            if err != nil || !canAccessChat(user.ID, params.ChatID) {
                return tako.RejectChannel()
            }
            return tako.AllowChannel(tako.ChannelGrant{Subject: user.ID})
        },
    })
}
```

`verifyToken` and `canAccessChat` are application auth functions. `input.Channel` is the public space name (`"chat"`), and `input.Params` contains params validated by the proxy. Different validated params create separate member lists, so different `chatId` values stay isolated. Auth guards both joining and seeing members. Omit `Auth` for a public space. For cookie-only auth, set `Auth: &tako.ChannelAuthScheme{CookieName: "session"}` and inspect `input.Cookie`.

`KeepaliveIntervalMs` configures WebSocket keepalives, and `MaxConnectionLifetimeMs` bounds the interval before reconnecting clients must authorize again. A subject-only `AllowChannel` grant inherits these definition settings; nonzero lifecycle fields in a grant override the corresponding settings.

A React frontend uses `usePresence` from `tako.sh/react` with the same public name, params, and authorization token. The Go SDK registers backend policies; it does not create a browser or native WebSocket client. `tako.PresenceSnapshot` and `tako.PresenceMember` expose the wire shapes for consumers that manage their own connections. Member metadata is `json.RawMessage` and must be validated before use.

Every browser tab has its own server-assigned connection ID. The verified `Subject` identifies the user across tabs; deduplicate subjects when counting people. Presence metadata and membership are ephemeral, have no durable replay, and are scoped to the deployed app/environment. Native brokers keep server-bound presence leases in memory and exchange them with the network's trusted servers; they never enter the replay database. Local development uses in-memory state and runs the same auth callbacks as production, so private-room rejection and trusted identities can be verified with `tako dev`.

## Stores

Register live reads over your existing database with `tako.RegisterStore` before
`ListenAndServe`. It returns `*tako.Store`; invalidate exact params after a write
commits:

```go
messages := tako.RegisterStore("messages", tako.StoreDefinition{
    ParamsSchema: json.RawMessage(`{
        "type":"object",
        "properties":{"chatId":{"type":"string"}},
        "required":["chatId"]
    }`),
    Auth: &tako.ChannelAuthScheme{HeaderName: "authorization"},
    Verify: func(input tako.VerifyInput) tako.ChannelAuthDecision {
        userID, ok := authorizeMessages(input)
        if !ok { return tako.RejectChannel() }
        return tako.AllowChannel(tako.ChannelGrant{Subject: userID})
    },
    Load: func(ctx context.Context, input tako.StoreLoadInput) (any, error) {
        return loadMessages(ctx, input.Params, input.Subject)
    },
    Offline: &tako.StoreOfflineConfig{MaxAgeMs: 3_600_000, Version: "0"},
})

// Commit the database write first, then handle any publication error:
err := messages.Invalidate(ctx, map[string]any{"chatId": chatID})
```

Import `context`, `encoding/json`, and `tako.sh`. The app-owned helpers verify
credentials/chat access and read your database. Return JSON-serializable data;
loader errors are hidden from browser responses. The verifier receives the
public name in `input.Channel`; loader params are schema-validated and `Subject`
comes only from authorization. Reads and subscriptions authorize independently,
including local development. Omit `Auth` for public reads; cookie-only auth uses
`ChannelAuthScheme{CookieName: "session"}`. `KeepaliveIntervalMs` and
`MaxConnectionLifetimeMs` configure subscription lifetime.

React frontends use `useStore<Data>("messages", { params, authorization,
cacheScope: userId, cacheVersion: "0" })` from `tako.sh/react`. Go registers
backend behavior; the browser SDK manages reconnect catch-up and optional
IndexedDB caching. Persistence requires both `Offline` and a stable non-secret
scope per reader/tenant; no token is persisted. Offline version defaults to
`"1"`; match frontend `cacheVersion` and bump both after incompatible changes.
The browser bounds cache size/expiry and caps TTL at seven days. Clear the scope
with `clearStoreCache` on logout and disable/unmount readers. Offline reads cannot
learn about remote revocation, install an app shell, or queue writes.

Invalidation carries no snapshot data and affects only exact params (nil means
`{}`, not a wildcard). Every reader reloads its own authorized snapshot. External
writers must explicitly invalidate; no SQL dependency tracking is performed.
Invalidation failure does not undo or retry the committed database write. Use
an application outbox for durable commit-and-notify. Params are limited to 16 KiB
and read responses to 1 MiB. Invalidations use the environment's channel replay
database (a Tako-hosted Limebase database), so they reach every server of the
network. Because `go.mod` depends on `tako.sh`, a deploy without
`[envs.<env>.channels].db` uses a generated `channels-<slug>-<hash>` database,
created automatically on a network with exactly one trusted server; on a larger
network, create one with `tako db create <name>` and set
`[envs.<env>.channels].db` first (see
https://tako.sh/docs/channels/#deploy-replay-storage).
See https://tako.sh/docs/stores/ and verify isolation, reconnects, and cache expiry.

## Internal Protocol

The SDK transparently handles these — you don't interact with them directly:

- `GET /status` on `Host: <app>.tako` — health check (returns JSON with status, instance_id, version, pid, uptime_seconds)
- `POST /channels/authorize` on `Host: <app>.tako` — channel, presence, and Store auth callbacks for `tako-server`
- `GET /channels/registry` on `Host: <app>.tako` — channel, presence, and Store discovery metadata
- `POST /stores/load` on `Host: <app>.tako` — trusted, already authorized Store reads; a nonempty internal token is required
- Token authentication via `x-tako-internal-token` whenever bootstrap supplies a token, including managed development
- Secrets are read from the Tako bootstrap envelope at process startup, not via HTTP. Native processes use fd 3; containers use `TAKO_BOOTSTRAP_DATA`.

## Common Mistakes

### 1. CRITICAL: Not using the SDK

```go
// WRONG — app won't respond to Tako protocol
http.ListenAndServe(":3000", mux)

// CORRECT — Tako handles health checks, graceful shutdown, bootstrap secrets
tako.ListenAndServe(mux)
```

### 2. HIGH: Hardcoding the listen address

```go
// WRONG — Tako sets HOST/PORT for the instance
ln, _ := net.Listen("tcp", ":8080")

// CORRECT — let Tako choose the address
tako.ListenAndServe(mux)
// or
ln, _ := tako.Listener()
```

### 4. MEDIUM: Using Listener without protocol handling

```go
// WRONG — Listener alone doesn't add health checks
ln, _ := tako.Listener()
http.Serve(ln, mux)

// CORRECT — use ListenAndServe (adds protocol wrapping)
tako.ListenAndServe(mux)

// or if you need Listener (Fiber), the framework must handle
// Host: <app>.tako requests itself — this is an advanced path
```

## Ephemeral Channels

Register `tako.ChannelDefinition{ChannelLifecycleConfig: tako.ChannelLifecycleConfig{Ephemeral: true}}` with `tako.Channels.Register`. Leave `ReplayWindowMs` zero; registration panics if a nonzero replay window is supplied. Authorization grants cannot change the definition's delivery mode. This supports local dev, single-server production, and native server networks, in broker memory. Ephemeral events never enter replay storage, have `id: ""`, reach only connected subscribers, and use a bounded 64-message buffer that skips evicted events for slow subscribers. Native peers forward live events without per-event database access; disconnected peers miss events, and ordering is per originating broker rather than global. Test two live subscribers, then disconnect one and verify it receives only new events after reconnect. Go supports registration and WebSocket browser publishing; the JavaScript SDK provides the server-side publish and close helpers, and Go has neither. Channel params select separate streams; `Verify` must still check that the caller may use them. `ParamsSchema` properties cannot be named `from` or `last_message_id` (reserved on channel routes); `Register` panics if one is declared, and also when `ParamsSchema` is not one object schema with its params under top-level `properties` (a top-level `$ref`, or an `allOf`, `anyOf`, `oneOf`, `not`, or `if` that declares a property the top-level `properties` lacks; one that only adds constraints, such as `required` or a `const` on a declared property, is allowed). tako-server rejects channel and presence params that `ParamsSchema` does not list under `properties` unless it sets `"additionalProperties": true`; a nil `ParamsSchema` takes no params.

## Network primitive callers

The `tako.sh` HTTP SDK can call JavaScript-owned primitives in the same network and environment. Use `tako.Enqueue(ctx, "mail.send-email", payload, tako.NetworkEnqueueOptions{})` to receive `*NetworkEnqueueResult` (`ID`, `Deduplicated`), or `tako.Publish(ctx, "web.progress", params, "update", data)` to receive a JSON publication acknowledgement. Nil params become `{}`. Params select the recipient channel's stream, so only subscribers bound to the same flat string, number, or boolean params receive the message. Payloads use ordinary JSON serialization. These functions require `TAKO_INTERNAL_SOCKET` and `TAKO_APP_NAME` supplied by Tako and honor context cancellation with a 30-second maximum per call.

Enqueue options are `RunAtMs *int64`, `MaxAttempts *uint32` (total attempts), and `ID *string`. Omitted attempts inherit the recipient workflow policy. Calls attempt delivery once; use a stable ID for enqueue retries. Bare addresses select the current app. The Go HTTP and workflow packages do not implement recipient network dispatch. The `workflow` package's existing local `Enqueue` API remains local. See [Network Primitives](https://tako.sh/docs/network-primitives) for supported recipients and verification.

A rejected call returns a `*tako.ServerError` with the server's `Code`; match it with `errors.Is` against `tako.ErrRunIDConflict`, `ErrInvalidRequest`, `ErrChannelUnknown`, `ErrChannelParamsInvalid`, `ErrChannelClosed`, or `ErrUnavailable`, never against message text. The worker SDK has the same sentinels (and `ErrRunNotOwned`), so `errors.Is(err, workflow.ErrRunIDConflict)` detects an enqueue ID conflict.

Direct network calls use `tako.Call(ctx, "users.lookup", input)` and return `json.RawMessage` without enqueueing or automatic retries. `tako.Result(ctx, "reports.generate", id)` polls for a retained workflow result; cancel or set a context deadline to stop waiting without cancelling the run. `WorkflowResultError` carries the run ID and terminal status.

The Go workflow SDK (`tako.sh/workflow`) keeps the `error` handler return. Call `ctx.SetResult(value)` to set the run's result: the last call wins, values that do not JSON-encode return an error, and a run that never calls it completes with null. `workflow.Result(ctx, name, runID)` reads a Go-owned run's status, result, and error once and returns nil for a missing run; poll pending or running runs with your own deadline. The worker honors the attempt budget stored on each run. `workflow.Enqueue` stores a `WithMaxAttempts` budget only in a process that registered the workflow; pass `EnqueueOpts.MaxAttempts` elsewhere. Step names must be unique within a run: `ctx.Step.Run`, `Sleep`, and `WaitFor` share one namespace, and using a name twice in one execution returns an error that marks the run `dead` immediately, so put an index or id in names used in loops and return the error. `ctx.Step.WaitFor` timeouts count from the first time the run reached the wait. `workflow.Signal(ctx, event, payload)` wakes runs already waiting and returns the woken count; `workflow.SignalRun(ctx, runID, event, payload)` delivers to one run and keeps the payload until its `WaitFor` if it is not waiting yet, returning `SignalDelivered`, `SignalBuffered`, `SignalDuplicate`, `SignalFinished`, or `SignalMissing`. A full inbox (1,000 signals or 8 MiB) returns an error matching `workflow.ErrSignalInboxFull`. The Go worker has no automatic durable child-call API.

For cross-language DTOs, list file paths or HTTP(S) URLs in root-level `schemas` and run `tako gen` before building. It writes `tako_imports.go` in `build.cwd` or project root using the existing Go package. Names include app, primitive, kind, and field: `MailSendEmailWorkflowPayload`, `UsersLookupHandlerResult`; address constants end in `Address`, and named channel messages have `Message` constants and `Data` DTOs. Pass payload DTOs to existing SDK calls and decode results with `json.Unmarshal`. Optional fields use `tako.Optional[T]{Set:true, Value:value}`; nullable types use pointers. Generated marshalers preserve absent versus null on Go 1.21. Fixed tuples and explicit unions have generated types; unsupported structures fail generation.

Export Go JSON DTOs in `tako-schema/main.go` using `schema.New("app-name")` from `tako.sh/schema`, `schema.Handler[Input,Result](app,"name")`, `schema.Workflow[Payload,Result]`, or `schema.Channel[Params,Messages]`; write the result with `app.Write(os.Stdout)`. Messages is a struct mapping JSON message names to DTO fields. Generation runs `go run ./tako-schema` and writes `tako-schema.json` beside `tako.toml`; no exporter means an empty interface. Keep DTOs in an importable app package. JSON tags determine wire names; embedded/custom-marshaled types are rejected. Use `json:"id,string"` for 64-bit integers to preserve their values in JavaScript. Metadata export does not register a native dispatcher.

Commit the remote-content `tako-schema.lock`; ordinary generation works offline from it, and `tako gen --update-schemas` refreshes URLs explicitly. Local paths are reread, relative to `tako.toml`. Verify generation, `go test ./...`, and a real call to a managed JavaScript recipient.
