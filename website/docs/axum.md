---
title: Rust and Axum
description: "Serve an Axum application with Tako's Rust SDK, configure bootstrap and authenticated status handling, and package it for container deployment."
---

The Rust SDK crate is `tako`. Its `axum` feature integrates the router with Tako's listener, readiness signal, and authenticated internal status endpoint. The guide also enables `schema` so the network-handler exporter compiles under `cargo test`.

## Connect the router

```toml Cargo.toml
[dependencies]
axum = "0.8"
schemars = "1.2"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
tako = { version = "0.2.2", features = ["axum", "schema"] }
```

```rust src/main.rs
use axum::{routing::get, Router};

#[tako::axum::main]
async fn main() -> Router {
    Router::new().route("/", get(|| async { "Hello from Tako" }))
}
```

`#[tako::axum::main]` starts Tokio, awaits your function, and serves the
returned router. It also accepts `Result<Router, E>` so startup can use `?`; an
error exits unsuccessfully before the SDK reports readiness. The generated
entry point uses the same `tako::axum::serve` implementation as explicit
apps, including listener binding, readiness, authenticated `/status`, and
graceful shutdown.

Keep existing routes and middleware on the router. The SDK binds from Tako's `HOST` and `PORT` and reads bootstrap from fd 3 or container `TAKO_BOOTSTRAP_DATA`. Read private values with `tako::secret("NAME")`; see [Secrets](/secrets/).

For custom Axum server loops, wrap the router with `tako::axum::router` and use the SDK listener. `std_listener` and `listener` alone report readiness but do not install HTTP status handling. Use `tako::axum::serve(app).await` when the application owns the Tokio runtime but not the server loop. See the [Rust SDK skill](https://tako.sh/.well-known/agent-skills/tako-sdk-rust/SKILL.md) for those APIs and [Presence](/presence/) / [Stores](/stores/) for native backend registries.

For other Rust HTTP servers, call `tako::internal_http::dispatch(request, registry).await` before routing. Pass `None` for internal status probes or `Some(&handlers)` for both status and direct network calls. Send the response from `Dispatch::Handled`. Route the original request from `Dispatch::PassThrough` with its extensions and unread body. The [Hyper example](https://github.com/tako-sh/tako/blob/master/sdk/rust/examples/hyper.rs) uses this API with an application-owned accept loop and graceful shutdown.

## Direct network handlers

Put the public name on the handler declaration and keep the function callable
in ordinary Rust tests:

```rust src/handlers.rs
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

Register descriptors once in the library target so the binary and the schema
exporter share the same list:

```rust src/lib.rs
mod handlers;

pub fn handlers() -> Result<tako::handler::Registry, tako::handler::RegistryError> {
    tako::handler::Registry::new([handlers::lookup_handler()])
}
```

```rust src/main.rs
use std::sync::Arc;
use axum::Router;

#[tako::axum::main]
async fn main() -> Result<Router, std::io::Error> {
    let registry = Arc::new(users::handlers().map_err(std::io::Error::other)?);
    let app = Router::new().route("/", axum::routing::get(|| async { "users" }));
    Ok(tako::axum::router_with_handlers(app, registry))
}
```

```rust examples/tako_schema.rs
fn main() {
    tako::schema::Application::new("users")
        .handlers(&users::handlers().unwrap())
        .print()
        .unwrap();
}
```

The literal `"lookup"` is the address, so renaming the Rust function preserves
`users.lookup`. Duplicate or invalid names fail before serving. The descriptor
creates a typed runtime adapter and a `schemars` schema adapter from the same
signature; Serde attributes define the wire names and the input and successful
output keep separate contracts. Tako accepts direct calls as authenticated
`POST /network` requests to the internal app host: `call` executes once,
unknown handlers return `404`, malformed input returns `400 invalid_request`,
application errors stay private, and requests and responses are capped at
1 MiB. A public app-owned `/network` route is unaffected. Wrap a presence or
stores router with `router_with_handlers` to compose adapters, or use
`serve_with_handlers` for Tako's listener and shutdown behavior. See
[Network Primitives](/network-primitives/) for the wire contract.

## Package and verify

Run `cargo check` and `cargo test`. Package the binary with the Rust [Dockerfile](/dockerfile/) and configure a [Docker release](/docker/). The SDK handles `0.0.0.0:3000` inside the container.

Select `runtime = "rust"` for a generated production image and commit `Cargo.lock`. Set `main = "my-app"` in `tako.toml` to select the same binary for development and production. By default, `tako dev` runs `cargo run --bin <name>` for the configured or inferred binary and supplies Tako’s local runtime bindings.

```bash
tako dev
tako dev -- cargo run --bin my-app
```

Pass an explicit command or set `dev = ["cargo", "run", "--bin", "my-app"]` in `tako.toml` to select another Cargo binary. A custom Dockerfile can supply additional system dependencies.

After deployment, request the public route and inspect finite logs. Check protected Presence/Store routes when used. Upstream: [Axum](https://docs.rs/axum/latest/axum/).
