//! Network broker. The placement log and its transport are independent of
//! JetStream so recovery never depends on a running data plane.
#[cfg(feature = "server")]
mod catalog;
#[cfg(any(feature = "server", feature = "local"))]
mod config;
#[cfg(feature = "server")]
mod database;
#[cfg(feature = "server")]
mod decisions;
#[cfg(feature = "server")]
pub use decisions::Decision;
#[cfg(feature = "local")]
mod local;
#[cfg(feature = "server")]
mod projects;
#[cfg(feature = "server")]
pub use catalog::Inventory;
#[cfg(feature = "server")]
mod control;
#[cfg(feature = "server")]
pub use control::Phase;
#[cfg(feature = "server")]
pub mod rollout;
pub mod stream;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
#[cfg(feature = "server")]
mod process;
#[cfg(all(feature = "server", any(test, feature = "testing")))]
pub use process::testing;
#[cfg(feature = "server")]
mod service;
#[cfg(feature = "server")]
pub use service::{Broker, Brokers, Membership, PeerMap, Status};
pub use stream::Bus;

pub fn node_id(device: &str) -> Result<u64> {
    let id = u64::from_str_radix(device.get(..16).ok_or("short server id")?, 16)?;
    if id == 0 {
        return Err("reserved Raft id".into());
    }
    Ok(id)
}

// A JSON array of decimal bytes makes a large Raft snapshot several times
// larger on disk and on the wire. Encode opaque protobufs once instead.
#[cfg(feature = "server")]
mod binary {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(data))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(<&str>::deserialize(d)?)
            .map_err(D::Error::custom)
    }
}
