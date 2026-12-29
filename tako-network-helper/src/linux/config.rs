use super::{Result, require};
use base64::prelude::*;
use ipnet::Ipv6Net;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    net::{Ipv6Addr, SocketAddr},
};
use unicode_general_category::get_general_category;
use zeroize::Zeroizing;
pub fn now() -> Result<std::time::Duration> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "invalid system clock".into())
}

pub fn hex_id(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub fn interface(id: &str) -> String {
    format!("tako{}", &id[..10])
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Address(pub Ipv6Addr);
impl TryFrom<String> for Address {
    type Error = &'static str;
    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value
            .strip_suffix("/128")
            .and_then(|s| s.parse::<Ipv6Addr>().ok())
            .filter(Ipv6Addr::is_unique_local)
            .map(Self)
            .ok_or("expected ULA /128")
    }
}
impl From<Address> for String {
    fn from(address: Address) -> String {
        format!("{}/128", address.0)
    }
}
impl Address {
    pub fn prefix(self) -> Ipv6Net {
        Ipv6Net::new(self.0, 48).unwrap().trunc()
    }
    pub fn cidr(self) -> String {
        self.into()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Server,
    Laptop,
}

fn present<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub device_id: String,
    pub name: String,
    pub public_key: String,
    pub address: Address,
    pub kind: Kind,
    pub key_generation: String,
    pub key_expires_at: u64,
    #[serde(default, skip_serializing)]
    pub preshared_key: Zeroizing<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub key_fingerprint: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub endpoint: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh_user: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub ssh_public_key: Option<String>,
}

fn listen_port() -> u16 {
    51820
}
fn ssh_port() -> u16 {
    22
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub network_id: String,
    pub device_id: String,
    pub address: Address,
    #[serde(default, skip_serializing)]
    private_key: Zeroizing<String>,
    #[serde(default = "listen_port")]
    pub listen_port: u16,
    #[serde(default = "ssh_port")]
    pub ssh_port: u16,
    pub peers: Vec<Peer>,
}

fn wireguard_key(value: &str) -> bool {
    BASE64_STANDARD
        .decode(value)
        .is_ok_and(|bytes| bytes.len() == 32 && bytes.iter().any(|&b| b != 0))
}

fn ssh_key(value: &str) -> bool {
    const PREFIX: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
    value
        .strip_prefix("ssh-ed25519 ")
        .and_then(|s| BASE64_STANDARD.decode(s).ok())
        .is_some_and(|blob| blob.len() == PREFIX.len() + 32 && blob.starts_with(PREFIX))
}

// Only numeric unicast public, VPC, CGNAT and ULA endpoints. In particular,
// never route WireGuard through its own overlay, link-local or mapped addresses.
fn endpoint(value: &str, prefix: Ipv6Net) -> Result<String> {
    let bad = "expected unicast numeric endpoint";
    require(
        value.len() <= 80
            && !value.contains('%')
            && value
                .rsplit_once(':')
                .is_some_and(|(_, port)| port.len() <= 5),
        bad,
    )?;
    let socket: SocketAddr = value.parse().map_err(|_| bad)?;
    let valid = match socket {
        SocketAddr::V4(addr) => {
            let ip = addr.ip();
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(
                    ip.octets(),
                    [0 | 224..=255, ..]
                        | [192, 0, 0 | 2, ..]
                        | [192, 88, 99, ..]
                        | [198, 18 | 19, ..]
                )
        }
        SocketAddr::V6(addr) => {
            let ip = addr.ip();
            let [first, second, ..] = ip.segments();
            (ip.is_unique_local() || (0x2000..=0x3fff).contains(&first))
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
                && !prefix.contains(ip)
        }
    };
    require(valid && socket.port() != 0, bad)?;
    Ok(socket.to_string())
}

impl Config {
    pub fn desired(bytes: &[u8], id: &str) -> Result<(Self, Zeroizing<String>)> {
        // Deserialize directly into deny_unknown_fields structs so duplicates
        // are rejected before any field is used as a host command argument.
        let mut config: Self = serde_json::from_slice(bytes)?;
        let key = std::mem::take(&mut config.private_key);
        require(wireguard_key(&key), "invalid WireGuard key")?;
        config.validate(id)?;
        let now = now()?.as_secs();
        for p in &mut config.peers {
            require(
                wireguard_key(&p.preshared_key) && p.key_fingerprint.is_none(),
                "invalid tunnel key",
            )?;
            require(
                (1..=300).contains(&p.key_expires_at.saturating_sub(now)),
                "invalid tunnel key deadline",
            )?;
            p.key_fingerprint = Some(hex::encode(Sha256::digest(p.preshared_key.as_bytes())));
        }
        Ok((config, key))
    }

    pub fn validate(&mut self, id: &str) -> Result<()> {
        require(
            hex_id(id, 32) && self.network_id == id && hex_id(&self.device_id, 64),
            "invalid network or device ID",
        )?;
        require(
            matches!(self.listen_port, 443 | 1024..=65535),
            "invalid or reserved WireGuard port",
        )?;
        require(
            !matches!(
                self.ssh_port,
                0 | 53
                    | 80
                    | 443
                    | 9845
                    | 9847
                    | 9848
                    | 9849
                    | 9850
                    | 9851
                    | 9852
                    | 9853
                    | 9854
                    | 9855
                    | 9856
                    | 9857
            ),
            "invalid or reserved SSH port",
        )?;
        require(self.peers.len() <= 256, "too many peers")?;
        let prefix = self.address.prefix();
        let mut ids = BTreeSet::from([self.device_id.as_str()]);
        let mut addresses = BTreeSet::from([self.address]);
        let mut keys = BTreeSet::new();
        for p in &mut self.peers {
            require(
                hex_id(&p.device_id, 64)
                    && hex_id(&p.key_generation, 32)
                    && wireguard_key(&p.public_key),
                "invalid peer ID or key",
            )?;
            require(
                (1..=128).contains(&p.name.chars().count())
                    && p.name.chars().all(|c| {
                        c == ' '
                            || !get_general_category(c)
                                .abbreviation()
                                .starts_with(['C', 'Z'])
                    }),
                "invalid peer name",
            )?;
            require(p.address.prefix() == prefix, "peer outside network /48")?;
            require(
                ids.insert(&p.device_id)
                    && addresses.insert(p.address)
                    && keys.insert(&p.public_key),
                "duplicate peer identity, address or key",
            )?;
            if let Some(value) = &mut p.endpoint {
                *value = endpoint(value, prefix)?;
            }
            match (p.ssh_user.as_deref(), p.ssh_public_key.as_deref()) {
                (None, None) => (),
                (Some("tako"), Some(key)) if ssh_key(key) => (),
                _ => return Err("invalid SSH grant".into()),
            }
        }
        Ok(())
    }

    pub fn routes(&self) -> BTreeSet<Address> {
        self.peers.iter().map(|p| p.address).collect()
    }

    pub fn wireguard(&self, key: &str) -> Zeroizing<String> {
        use std::fmt::Write;
        let mut text = Zeroizing::new(format!(
            "[Interface]\nPrivateKey = {key}\nListenPort = {}\n",
            self.listen_port
        ));
        for p in &self.peers {
            writeln!(
                text,
                "[Peer]\nPublicKey = {}\nPresharedKey = {}\nAllowedIPs = {}",
                p.public_key,
                p.preshared_key.as_str(),
                p.address.cidr()
            )
            .unwrap();
            if let Some(endpoint) = &p.endpoint {
                writeln!(text, "Endpoint = {endpoint}\nPersistentKeepalive = 25").unwrap();
            }
        }
        text
    }
}
