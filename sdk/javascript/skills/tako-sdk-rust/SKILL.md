---
name: tako-sdk-rust
description: >-
  tako.sh Rust SDK: runtime secrets, listener binding, Axum entry serving and
  direct network handlers with Tako internal status handling, authenticated
  presence, and live Stores with cached offline reads.
type: framework
library: tako.sh
library_version: "0.2.2"
sources:
  - tako-sh/tako:sdk/rust
---

# Tako Rust SDK

Runtime SDK for Rust apps deployed with Tako.

Use the SDK for native and container releases. Do not tell users to manually
bind from `PORT` or implement `/status`; the SDK owns the runtime contract.

## Axum

```toml
[dependencies]
axum = "0.8"
schemars = "1.2"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
tako = { version = "0.2.2", features = ["axum", "schema"] }
```

```rust
use axum::{routing::get, Router};

#[tako::axum::main]
async fn main() -> Router {
    Router::new().route("/", get(|| async { "Hello from Tako" }))
}
```

`#[tako::axum::main]` starts Tokio, awaits the function, and passes the router
to `tako::axum::serve`. It also accepts `Result<Router, E>` so startup can use
`?`; an error exits unsuccessfully before the SDK binds or reports readiness.
Keep `tako::axum::serve(app).await` when the application owns the runtime, and
use the `router*` or listener helpers for a custom server loop.

The `serve*` helpers handle SIGTERM and SIGINT by stopping new connections,
finishing in-flight requests, and returning for application cleanup. Tako
enforces the process shutdown grace period. Router and listener helpers leave
signal handling to the application's own server loop.

## Custom Servers

Use `tako::std_listener()` or `tako::listener().await` with the `tokio` feature
to bind the listener and report readiness. For a custom Axum loop, wrap the
app with `tako::axum::router(app)` or `router_with_handlers`. Other servers
can call `tako::internal_http::dispatch(request, registry).await` before
application routing. Pass `None` for internal status probes or `Some(&handlers)`
to also handle network calls. Send `Dispatch::Handled(response)` directly and
route the original `Dispatch::PassThrough(request)` with its body unread.
The application controls shutdown.

Secrets are available through `tako::secret("NAME")` or
`tako::bootstrap()?.secret("NAME")`.

## Direct network handlers

Declare a handler with the public primitive name as a literal. The function
keeps its normal Rust name and stays callable in tests; renaming it does not
change the address. Put it in `src/handlers.rs`:

```rust
use serde::{Deserialize, Serialize};

#[derive(Deserialize, schemars::JsonSchema)]
struct LookupInput {
    #[serde(rename = "userId")]
    user_id: String,
}

#[derive(Serialize, schemars::JsonSchema)]
struct LookupOutput {
    #[serde(rename = "displayName")]
    display_name: String,
}

#[derive(Debug)]
struct LookupError;

#[tako::handler("lookup")]
async fn lookup(input: LookupInput) -> Result<LookupOutput, LookupError> {
    Ok(LookupOutput { display_name: format!("user:{}", input.user_id) })
}
```

The macro generates `lookup_handler()` returning a typed descriptor. Put one
explicit registration list in `src/lib.rs` so the binary and schema example can
both use it; duplicate names fail before serving.

```rust src/lib.rs
mod handlers;

pub fn handlers() -> Result<tako::handler::Registry, tako::handler::RegistryError> {
    tako::handler::Registry::new([handlers::lookup_handler()])
}
```

```rust src/main.rs
#[tako::axum::main]
async fn main() -> Result<axum::Router, std::io::Error> {
    let registry = std::sync::Arc::new(users::handlers().map_err(std::io::Error::other)?);
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "users" }));
    Ok(tako::axum::router_with_handlers(app, registry))
}
```

```rust
// examples/tako_schema.rs
fn main() {
    tako::schema::Application::new("users")
        .handlers(&users::handlers().unwrap())
        .print()
        .unwrap();
}
```

The signature must be an async function taking one owned deserializable input
and returning `Result<Output, Error>`. Derive `schemars::JsonSchema` on both
DTOs for `tako gen`. Serde defines the wire fields and the input and output
keep separate deserialization/serialization contracts. The same registry
dispatches authenticated `POST /network` calls to the internal app host:
`call` executes once with 1 MiB request/response bounds, malformed input
returns `400 invalid_request`, unknown handlers return `404`, and application
errors return a private `500`. A public app-owned `/network` route is
unaffected. Wrapping with `router_with_handlers` or `serve_with_handlers`
composes with the presence and Stores adapters. Rust has no framework preset
catalog. By default, `tako dev` runs `cargo run --bin <name>` for the configured
or inferred binary. Set `main` in `tako.toml` to choose the same binary for
development and production. Tako supplies `HOST`, `PORT`,
app variables, SDK metadata and a readiness pipe. Pass `tako dev -- cargo run --bin <name>` or set
`dev` in `tako.toml` to override the command. See
[Network Primitives](https://tako.sh/docs/network-primitives).

## Databases

Tako-hosted Limebase (Turso) databases are created with `tako db create <name>`
(administrator permission), bound in `[envs.<env>].db`, and served over
the libSQL HTTP protocol next to the app. `tako::db("main")` returns
`Option<tako::Db>` with `url()` and `auth_token()`; `Debug` redacts the
token. `tako::bootstrap()?.databases()` lists every binding.

```rust
let main = tako::db("main").expect("a database bound as main");
// Pass main.url() and main.auth_token() to a libSQL HTTP client.
```

Tako tests the JavaScript drivers; use a Rust client that speaks Hrana over
HTTP with JSON. `tako dev` and `tako run` serve bindings from
`.tako/data/databases/<database>.limebase`. Put SQL migrations in `migrations/`
(`migrations/<binding>/` for several bindings); Tako applies pending ones on
deploy, in `tako dev`, and in `tako run`. Run a custom migration tool
as a release hook with temporary credentials. Use the current SDK in production.
It forwards a process-local libSQL HTTP URL to the deployment’s private socket.
In Compose, set `x-tako.sdk: true` on each service that needs the group’s bindings.

## KV stores

Tako-hosted KV stores hold JSON values by key, each with an optional TTL, on
the network broker, reachable from apps on every server. Use them for
values any server may need next: login and WebAuthn challenges, one-time
tokens, sessions, and feature flags. Create one with `tako kv create <name>`
(administrator permission) and bind it in `[envs.<env>].kv`, such as
`kv = { sessions = "<name>" }`; an environment can bind several stores, and
several apps can bind one. `tako::kv("sessions")` returns
`Option<tako::Kv>`; requests go through the internal socket with the
binding's token, and `Debug` never shows it. `tako::bootstrap()?.kv("sessions")`
and `.kv_stores()` read the same bindings.

```rust
use std::time::Duration;

/// Blocking calls work without features; with the SDK's `tokio` feature,
/// `get`, `put`, and `delete` are the async forms.
fn challenge(user_id: &str, challenge: &str) -> std::io::Result<Option<String>> {
    let sessions = tako::kv("sessions").expect("a KV store bound as sessions");
    let key = format!("challenge:{user_id}");
    // `None` keeps the key until it is deleted.
    sessions.put_blocking(&key, challenge, Some(Duration::from_secs(300)))?;
    // Read it on whichever server handles the response, then remove it.
    let issued: Option<String> = sessions.get_blocking(&key)?;
    sessions.delete_blocking(&key)?;
    Ok(issued)
}
```

`get_blocking::<T>(key)` returns `io::Result<Option<T>>`, `None` for a
missing or expired key. `put_blocking(key, &value, ttl)` JSON-encodes any
`Serialize` value and replaces its TTL; `delete_blocking(key)` succeeds for a
missing key. Calls stop after 30 seconds. Keys are 1 byte to 1 KiB; values are
at most 256 KiB of JSON. A rejection is an `io::Error` wrapping
`tako::KvRejected`; `tako::ErrorCode::of(&error)` is `Some(InvalidRequest)`, or
`Some(Unavailable)` when the binding changed or the network broker is
unavailable. Each namespace grows up to 512 MiB including overhead. The broker
rejects writes at capacity and keeps existing records. There are no atomic counters, compare-and-set, or
transactions: concurrent read-modify-write of one key can lose an update.

An environment's `db` and `kv` share one set of binding names, and
store names share the network's namespace with databases. Every write is on
disk before it is acknowledged, and stores support encrypted Limebase backups
(`[envs.<env>].backup.storage` or `[kv.<name>].backup`).
`tako kv restore <store>` recovers only the latest confirmed backup. KV imports
and exports use portable redb files. `tako dev` and `tako run`
serve bindings from `.tako/data/kv/<store>/` through their internal
sockets. SDK-enabled containers reach KV over the deployment’s private
internal socket. In Compose, set `x-tako.sdk: true` on each service that needs
the group’s bindings.

## Presence

Use `PresenceRegistry` and `PresenceDefinition` for a Rust backend consumed by
`usePresence` from `tako.sh/react`. No native WebSocket client is provided.

```rust
use std::sync::Arc;
use tako::{PresenceAuth, PresenceDefinition, PresenceGrant, PresenceRegistry};
use serde_json::json;

let presence = Arc::new(PresenceRegistry::new());
presence.register("chat", PresenceDefinition::new()
    .params_schema(json!({
        "type": "object",
        "properties": {"chatId": {"type": "string"}},
        "required": ["chatId"]
    }))
    .max_connection_lifetime_ms(60_000)
    .auth(PresenceAuth::default(), |input| async move {
        authorize_chat_presence(&input).await.map(PresenceGrant::new)
    }));
tako::axum::serve_with_presence(app, presence).await?;
```

The app-owned `authorize_chat_presence` helper returns `Option<String>` with a
verified user ID after checking credentials and access to `input.params["chatId"]`.
The example maps that ID to `PresenceGrant`. The `.auth(...)` callback itself
returns `Option<PresenceGrant>`: `None` denies, while
`Some(PresenceGrant::default())` allows an anonymous connection. Omit
`.auth(...)` for a public space. Cookie-only auth uses `PresenceAuth { header_name:
None, cookie_name: Some("session".into()) }`. Async verifiers receive the public
space name, operation, schema-validated params, header, and cookie. Params schema
properties cannot be named `from` or `last_message_id`; Tako reserves both on
channel routes. tako-server rejects params the schema does not declare under
`properties` unless it sets `"additionalProperties": true`; without
`.params_schema(...)` a space takes no params. The schema must be one object
schema with every param under its top-level `properties` (no top-level `$ref`, and
a top-level `allOf`, `anyOf`, `oneOf`, `not`, or `if` may only add constraints such
as `required` or a `const` on a declared property); tako-server reports any other
shape as an invalid schema.

`router_with_presence(app, registry)` wraps a custom Axum loop. Both presence
adapter helpers preserve status probes and protect internal registry/auth routes
with the bootstrap token. Other frameworks must protect `metadata()` and
`authorize(input).await` with the same internal host and token checks.

The browser connects by public name with `params: { chatId }`. Validated params
partition membership; verified subjects identify users, while each tab has its
own connection ID. Metadata is untrusted client JSON. The proxy and React hook
manage leases, disconnect cleanup, and reconnects. Every authorized member of a
scope sees its roster; permissions are checked again when the configured maximum
connection lifetime expires. Native brokers keep server-bound presence leases
in memory and exchange them with the network's trusted servers; they never enter
the replay database.

Local Presence connections run the same auth callbacks as production and use
in-memory state, so private-room rejection and trusted identities can be
verified with `tako dev`. Deduplicate subjects when counting users across tabs; connection
IDs identify sessions, not people.

## Stores

Use `StoreRegistry` and `StoreDefinition` to expose live reads from an existing
database. A `StoreHandle` invalidates exact params after a committed write:

```rust
use std::sync::Arc;
use serde_json::json;
use tako::{StoreAuth, StoreDefinition, StoreError, StoreGrant, StoreRegistry};

let stores = Arc::new(StoreRegistry::new());
let messages = stores.register("messages", StoreDefinition::new(|input| async move {
    load_messages(input).await.map_err(StoreError::loader)
})
    .params_schema(json!({
        "type": "object",
        "properties": {"chatId": {"type": "string"}},
        "required": ["chatId"]
    }))
    .auth(StoreAuth::default(), |input| async move {
        authorize_messages(&input).await.map(StoreGrant::new)
    })
    .offline(3_600_000))?;

// Commit the database write first:
messages.invalidate(json!({"chatId": chat_id})).await?;
tako::axum::serve_with_stores(app, stores).await?;
```

`load_messages` is an app-owned async helper returning `Result<serde_json::Value,
YourError>` from `StoreLoadInput { store, params, subject }`.
`authorize_messages` verifies credentials and scope access and returns
`Option<String>` with the verified subject. Omit `.auth(...)` for public reads.
Loader snapshots are private to each reader; only invalidation signals fan out.
Reads and subscriptions each enforce schema validation and authorization in dev
and production. Store names follow `^[A-Za-z0-9][A-Za-z0-9._-]{0,255}$`.

For a custom Axum loop, use `router_with_stores(app, stores)`. To combine presence
and Stores, use `serve_with_realtime(app, presence, stores)` or
`router_with_realtime`; these merge both registries. Other frameworks must protect
`metadata()`, `authorize(...).await`, and `load(...).await` with the internal host
and bootstrap token. `StoreHandle::invalidate` is async with the `tokio` feature;
use `invalidate_blocking` only in synchronous code or on a blocking pool.

React frontends use `useStore<Data>("messages", options)` from `tako.sh/react`.
`.offline(max_age_ms)` permits opt-in persisted reads; the client must also supply
a stable, non-secret `cacheScope` for the user/tenant. Cache version defaults to
`"1"`; call `.offline_version(...)` after `.offline(...)`, and match frontend
`cacheVersion` after incompatible schema changes. The default browser cache is
bounded IndexedDB with TTL capped at seven days. It stores no auth credentials.
Clear the scope with `clearStoreCache` on logout and disable/unmount readers.
Offline reads cannot detect remote revocation, install a PWA, or queue writes.

Invalidate only after commit, using the exact params; `{}` is not a wildcard.
External writers must invalidate explicitly; Tako does not inspect database
dependencies. Publication errors do not roll back or retry the database write;
use an app outbox for durable commit-and-notify. Params are capped at 16 KiB and
read responses at 1 MiB. Invalidations use the environment's channel replay
database (a Tako-hosted Limebase database), so they reach every server of the
network. Because `Cargo.toml` depends on the `tako` crate, a deploy without
`[envs.<env>.channels].db` uses a generated `channels-<slug>-<hash>` database,
created automatically on a network with exactly one trusted server; on a larger
network, create one with `tako db create <name>` and set
`[envs.<env>.channels].db` first (see
https://tako.sh/docs/channels/#deploy-replay-storage). See
https://tako.sh/docs/stores/ for the frontend lifecycle and verify scope isolation,
reconnection, and offline expiry.

Run the application's tests and exercise its routes through the Tako-provided
URL. For authenticated Stores, verify both read and subscription rejection;
unlike Presence, Store auth is enforced during local development too.

## Network primitive callers

Use `tako::network::Client::from_env()?` inside a managed process. `enqueue_blocking(address, payload, EnqueueOptions)` returns `EnqueueResult { id, deduplicated }`; `publish_blocking(address, params, message_type, data)` returns the JSON publication acknowledgement; `params` select the recipient channel's stream and must be flat string, number, or boolean values. With the `tokio` feature on Unix, async `enqueue` and `publish` take the same arguments. Payloads and params implement `serde::Serialize`; calls return `std::io::Result` and use bounded Unix-socket frames and timeouts.

Addresses such as `mail.send-email` target a JavaScript-owned primitive in the caller's environment and private network. Bare names select the current app. `EnqueueOptions` has optional `run_at_ms`, `max_attempts` (total attempts), and `id`. Omitted attempts inherit the recipient's policy. Delivery is attempted once; use a stable enqueue ID for retries. Rust does not implement workflow authoring, general channel registration, or recipient dispatch for workflows and channels; direct handlers use `#[tako::handler]` (see above). Verify calls against a managed JavaScript recipient and inspect its workflow logs or channel subscription. See [Network Primitives](https://tako.sh/docs/network-primitives).

A rejected call is an `io::Error` whose `tako::ErrorCode::of(&error)` names the server's reason: `RunIdConflict`, `InvalidRequest`, `ChannelUnknown`, `ChannelParamsInvalid`, `ChannelClosed`, `Unavailable`, or `None` when the server gave none. Branch on it, never on the message. A rejected Store invalidation is `StoreError::Rejected(Option<ErrorCode>)`.

`Client::call(address, input)` / `call_blocking` execute a private handler directly with no enqueue or automatic retries. `result(address, id)` / `result_blocking` return `Option<WorkflowResult>` once: inspect `status`, `result`, and `error`; poll pending/running states with an application deadline. None means missing or no longer retained. Async APIs require `tokio`. Rust has no workflow authoring or automatic durable child-call API.

List producer schema paths or HTTP(S) URLs in root-level `schemas` and run `tako gen`. A project with `Cargo.toml` gets `tako_imports.rs` in `build.cwd` or root. Include it from `src/lib.rs` or `src/main.rs` using `#[path = "../tako_imports.rs"] mod tako_imports;` and add `serde` with derive plus `serde_json`. Generated names include app, primitive, kind, and field (`UsersLookupHandlerInput`, `UsersLookupHandlerResult`); constants include `USERS_LOOKUP_HANDLER_ADDRESS`. DTOs implement Serde. Pass them to existing calls and deserialize returned `Value` with `serde_json::from_value`. Optional fields use `tako::network::Optional::{Missing,Value}`; nullable fields use `Option<T>`, preserving all three states when combined. Recursive objects, scalar enums, explicit unions, and fixed tuples are supported; unsupported structures fail generation.

To export native DTOs, add `schemars = "1.2"`, derive `schemars::JsonSchema` alongside Serde, and create `examples/tako_schema.rs`. Use `tako::schema::Application::new("app-name").handlers(&registry).print()?` for `#[tako::handler]` descriptors, or `.handler::<Input,Result>("lookup")` for the manual form; `.workflow::<Payload,Result>()` and `.channel::<Params,Messages>()` describe other kinds. Messages maps names to payload DTO fields. `tako gen` runs the example with `--features tako/schema` and writes `tako-schema.json` beside `tako.toml`; input and output schemas respect their separate Serde contracts. No exporter means an empty interface. Use string DTOs or matching serialization/schema annotations for large integers; unconstrained 64-bit numeric wire values are rejected. Exporting metadata does not start Tokio, bind a port, or read credentials; the same registry dispatches runtime calls when passed to the Axum adapter.

Commit `tako-schema.lock` for URL imports; it embeds hashed schemas for offline generation. Use `tako gen --update-schemas` to refresh URLs explicitly. Local files are reread relative to `tako.toml`. Generate before native builds, run `cargo test`, and verify a real call to a JavaScript or Rust recipient.
