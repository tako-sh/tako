//! Network broker. The placement log and its transport are independent of
//! JetStream so recovery never depends on a running data plane.
#[cfg(feature = "server")]
mod control;
#[cfg(feature = "server")]
pub use control::Phase;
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
pub use service::{Broker, Brokers, PeerMap, Status, node_id};
pub use stream::Bus;
