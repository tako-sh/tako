//! Private task networks. Only the service account talks to the host-side
//! listener broker. The runtime and Netavark run inside the owner namespaces.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NetworkSpec {
    pub disabled: bool,
    pub networks: Vec<Network>,
    pub ports: Vec<PublishedPort>,
    pub dns: Vec<String>,
    pub dns_search: Vec<String>,
    pub dns_options: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub hostname: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Network {
    pub name: String,
    pub aliases: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
    pub dns: bool,
    pub native_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PublishedPort {
    pub peer_address: Option<std::net::Ipv6Addr>,
    /// Zero requests an ephemeral host port.
    pub host: u16,
    pub target: u16,
}

/// Host and runtime must agree on this address even before any task exists.
pub fn native_gateway(id: &str) -> Result<Ipv4Addr, String> {
    if id.len() != 32 || !id.bytes().all(|b| matches!(b,b'0'..=b'9' | b'a'..=b'f')) {
        return Err("native network ID must be 32 lowercase hex characters".into());
    }
    let bytes = hex::decode(id).map_err(|e| e.to_string())?;
    let octet = 64 + bytes[6] % 32;
    let octet = if octet >= 88 { octet - 32 } else { octet };
    Ok(Ipv4Addr::new(10, octet, bytes[7], 1))
}

#[cfg(target_os = "linux")]
mod manager;
#[cfg(target_os = "linux")]
mod owner;
#[cfg(target_os = "linux")]
mod plan;
#[cfg(target_os = "linux")]
mod ports;
#[cfg(target_os = "linux")]
pub use manager::NetworkManager;
#[cfg(target_os = "linux")]
pub use owner::serve_owner;
#[cfg(target_os = "linux")]
pub use plan::NetworkState;
#[cfg(target_os = "linux")]
pub use ports::check_owner;
