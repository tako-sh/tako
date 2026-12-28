//! Native PostgreSQL bindings over deployment sockets and private peer connections.
//! The separate HTTP transport is internal to channel replay and workflow storage.

#[cfg(feature = "client")]
pub mod client;
mod engine;
mod exec;
mod host;
pub mod http;
pub mod migrate;
pub mod postgres;
pub mod proto;
mod response_budget;
#[cfg(feature = "testing")]
pub mod testing;

pub use engine::{EngineConfig, create_with_key, local_path, open, reset, restore};
pub use host::{
    AdminQuery, Binding, DatabaseHost, DatabaseId, Home, HostConfig, HostError, PauseGuard,
    TokenHash, generate_token, hash_token,
};
pub use migrate::{Migration, MigrationReport};
pub use proto::Value;
