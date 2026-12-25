# Tako Rust SDK

Runtime helpers for Rust apps deployed with Tako.

## Axum

Enable the `axum` and `schema` features and return your router from `#[tako::axum::main]`:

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

The app may also return `Result<Router, E>` so startup can use `?`. A startup
error exits unsuccessfully before the SDK binds a listener or reports
readiness. The generated entry point starts Tokio, awaits your function, and
passes the router to `tako::axum::serve`.

Rust has no framework preset catalog. `tako dev` runs `cargo run` by default
and supplies `HOST`, `PORT`, app variables, SDK metadata and a readiness pipe. To choose a Cargo
binary or use another command, pass it explicitly or set `dev` in `tako.toml`:

```bash
tako dev -- cargo run --bin my-app
```

`tako::axum::serve` binds the listener, reports readiness when Tako provides
fd 4, and handles Tako's internal `/status` probe.
All `serve*` helpers stop accepting connections on SIGTERM or SIGINT, wait for
in-flight requests, then return so the application can finish its cleanup.
Tako enforces the process's shutdown grace period. The `router*` and listener
helpers leave signal handling to the application's own server loop.

## Network handlers

Declare a direct handler with `#[tako::handler("name")]`. The literal is the
public primitive name, so renaming the Rust function does not change the
`users.lookup` address. The function stays callable as an ordinary async
function in tests. Put it in `src/handlers.rs`:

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

The macro keeps `lookup` and adds a typed descriptor `lookup_handler()` for one
shared registration list. Define it in the library target so the binary and the
schema example can both use it:

```rust src/lib.rs
mod handlers;

pub fn handlers() -> Result<tako::handler::Registry, tako::handler::RegistryError> {
    tako::handler::Registry::new([handlers::lookup_handler()])
}
```

```rust src/main.rs
use std::sync::Arc;
use std::io;

#[tako::axum::main]
async fn main() -> Result<axum::Router, io::Error> {
    let registry = Arc::new(users::handlers().map_err(io::Error::other)?);
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "users" }));
    Ok(tako::axum::router_with_handlers(app, registry))
}
```

Duplicate or invalid names fail while building the registry, before serving.
Use the same `users::handlers()` from `examples/tako_schema.rs` to export the
contract:

```rust
fn main() {
    tako::schema::Application::new("users")
        .handlers(&users::handlers().unwrap())
        .print()
        .unwrap();
}
```

`tako gen` runs that example with the `schema` feature enabled on the `tako`
dependency; derive `schemars::JsonSchema` on both DTOs. Serde attributes define the wire field names, and the input and
successful output keep separate deserialization and serialization contracts.
The manual `Application::handler::<I, O>()` exporter remains available.

Tako delivers direct calls as authenticated `POST /network` requests to the
internal app host. The HTTP dispatcher accepts the `call` operation, dispatches the
registered descriptor once, and returns `{status:"ok",data}`. Inputs that fail
to deserialize return `400` with `code: "invalid_request"`; unknown handlers
return `404`; application failures return a private `500` without the error
value. Requests and responses are limited to 1 MiB, and direct calls are never
retried. An application-owned public `/network` route keeps serving ordinary
traffic. Compose the adapter with presence or stores by wrapping their router:
`tako::axum::router_with_handlers(tako::axum::router_with_presence(app, presence), registry)`.
For a custom server loop, use `router_with_handlers`; `serve_with_handlers`
adds Tako's listener and shutdown behavior.

## Presence

Register spaces in a `PresenceRegistry` and pass it to the Axum adapter:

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
        // Your helper verifies the credential and access to input.params["chatId"].
        authorize_chat_presence(&input).await.map(PresenceGrant::new)
    }));

tako::axum::serve_with_presence(app, presence).await?;
```

`authorize_chat_presence` is an app-owned auth helper returning `Option<String>`
with the verified user ID. Return `None` to deny. `Some(PresenceGrant::default())`
allows anonymous access. Omit `.auth(...)` for public presence. Cookie-only auth
uses `PresenceAuth { header_name: None, cookie_name: Some("session".into()) }`.

For a custom Axum server loop, use `tako::axum::router_with_presence(app, registry)`.
It preserves internal status handling and adds authenticated `/channels/registry`
and `/channels/authorize` endpoints. Other frameworks can use `registry.metadata()`
and `registry.authorize(input).await` behind the same internal host and bootstrap
token checks.

The browser uses `usePresence("chat", { params: { chatId }, authorization: token,
data: { typing: false } })` from `tako.sh/react`. The proxy controls connection IDs,
trusted subjects, room isolation, heartbeats, and expiry. `PresenceMember<T>` and
`PresenceSnapshot<T>` expose the shared wire types. Native Rust does not add a
separate WebSocket client.

Servers of a native network share presence. Native registrations are not
detected by the JavaScript-directory deploy preflight.

## Stores

Stores serve live reads from your existing database. Register async loaders and
authorization in a `StoreRegistry`, then use the Stores-aware Axum adapter:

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

// After a database write commits:
messages.invalidate(json!({"chatId": chat_id})).await?;

tako::axum::serve_with_stores(app, stores).await?;
```

`load_messages` is your database helper returning `Result<serde_json::Value,
YourError>` from `StoreLoadInput { store, params, subject }`.
`authorize_messages` checks credentials and access and returns `Option<String>`
with the verified user ID. Omit `.auth(...)` for public reads. Reads and
subscriptions authorize independently, and loader snapshots are never broadcast.

Use `router_with_stores` for custom Axum loops. When also using presence, use
`serve_with_realtime(app, presence, stores)` or `router_with_realtime` to merge
registries. `StoreHandle::invalidate` is async with the `tokio` feature;
`invalidate_blocking` is available to synchronous callers. Invalidate exact params
after commit; an empty object is an unparameterized scope, not a wildcard.
Publication failure does not roll back the write. Use an application outbox for
durable commit-and-notify, and explicitly invalidate changes from external writers.

React uses `useStore` from `tako.sh/react`; non-React clients use `Store` from
`tako.sh/client`. Cached offline reads require `.offline(max_age_ms)` plus a
client `cacheScope` identifying the user/tenant. The default cache version is
`"1"`; set `.offline_version(...)` after `.offline(...)` and match the client
`cacheVersion` after incompatible schema changes. The browser enforces bounded
IndexedDB storage and expiry, with a maximum age of seven days. Clear the scope
with `clearStoreCache` on logout. Offline reads cannot learn of remote revocation
while disconnected. This is cached-read support; no service worker or offline
write queue is installed.

Store invalidations use the environment's channel replay database; native
registrations are not discovered by the JS directory preflight. See the
[Stores guide](https://tako.sh/docs/stores/) for frontend examples and limits.

## Custom Servers

Use `tako::std_listener()` or, with the `tokio` feature, `tako::listener().await`
to bind the listener and report readiness. The application owns the accept loop
and shutdown. In a custom Axum loop, wrap the app with `tako::axum::router` or
`router_with_handlers`.

Other servers can call `tako::internal_http::dispatch(request, registry).await`
before application routing. Pass `None` for internal `/status` only, or
`Some(&handlers)` to also serve internal `/network` using the same registry as
the schema exporter. Send a `Dispatch::Handled(response)` directly.
`Dispatch::PassThrough(request)` gives the application its original request,
including extensions and an unread body.

Run the [Hyper example](examples/hyper.rs) from the repository root with Axum disabled:

```sh
cargo run -p tako --no-default-features --features tokio --example hyper
```

The example prints its bound address. A public request to `/status` returns
`Application route: /status`. Under Tako, an authenticated internal probe at
the same path returns the SDK health response.

Run the SDK tests from the repository root with `cargo test -p tako --all-features`.

Tako exports app secrets as strings. Read `std::env::var("NAME")`,
`tako::secret("NAME")` or `tako::bootstrap()?.secret("NAME")`.
Child processes inherit app variables by default. The SDK reads the
declared names and service bindings from `TAKO_BOOTSTRAP_DATA`.
When container metadata exceeds 60 KiB,
Tako sets this variable to `file:/run/tako-bootstrap.json` and the SDK reads
the payload from the read-only mount.
