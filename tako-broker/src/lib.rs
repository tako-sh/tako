//! Network broker. The placement log and its transport are independent of
//! JetStream so recovery never depends on a running data plane.
pub mod control;
pub mod stream;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
mod process;
mod service;
pub use service::{Broker, PeerMap, Status, node_id};
pub use stream::Bus;
