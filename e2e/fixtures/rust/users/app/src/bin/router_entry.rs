use std::sync::Arc;

use axum::{Router, routing::get};

#[tako::axum::main]
async fn main() -> Router {
    let handlers = Arc::new(users::handlers().expect("unique handler names"));
    tako::axum::router_with_handlers(
        Router::new().route("/router-entry", get(|| async { "router" })),
        handlers,
    )
}
