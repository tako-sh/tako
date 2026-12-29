//! Tako-hosted key-value stores: JSON values by key, with an optional TTL.
//!
//! Deployed and development namespaces use JetStream. The host can also
//! stage encrypted snapshots for backup and recovery.

pub mod export;
mod host;
mod network;
mod peer;
mod store;

pub use host::{
    Binding, Home, HostConfig, HostError, KvError, KvHost, StoreId, TokenHash, generate_token,
    hash_token,
};
pub use peer::serve_peers;
pub use store::{Clock, KEY_OVERHEAD, Stats, StoreError, remove_hosted_directory, system_clock};
