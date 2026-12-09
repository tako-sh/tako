use std::sync::Arc;

use axum::Router;

#[tako::axum::main]
async fn main() -> Result<Router, std::io::Error> {
    let handlers = Arc::new(users::handlers().map_err(std::io::Error::other)?);
    Ok(tako::axum::router_with_handlers(
        users::public_router(),
        handlers,
    ))
}
