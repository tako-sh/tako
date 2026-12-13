use super::{
    MAX_BYTES, Result, SSH, STATE, WIREGUARD,
    command::{Commands, Runner},
    config::{Address, Config, interface},
    dns::DnsSettings,
    files::{Directory, nonce},
    policy, require, root, service_user,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
pub struct State {
    pub owner: String,
    pub networks: BTreeMap<String, Network>,
}

// Keep the installed journal format across upgrades. The creation group and
// retiring routes record ownership while a host mutation is in progress.
#[derive(Serialize, Deserialize)]
pub struct Network {
    #[serde(flatten)]
    pub config: Config,
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_group: Option<u32>,
    #[serde(default)]
    pub managed_addresses: BTreeSet<Address>,
    #[serde(default)]
    pub retiring_routes: BTreeSet<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_settings: Option<DnsSettings>,
}

impl State {
    fn load(dir: &Directory) -> Result<Self> {
        let Some(text) = dir.read_optional("state.json", &[0], true)? else {
            return Ok(Self {
                owner: format!("tako-network-{}", nonce()?),
                networks: BTreeMap::new(),
            });
        };
        let mut state: Self = serde_json::from_str(&text)?;
        require(
            state
                .owner
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && state.networks.len() <= 32,
            "invalid host state",
        )?;
        for (id, network) in &mut state.networks {
            network.config.validate(id)?;
        }
        Ok(state)
    }
    fn bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        require(bytes.len() <= MAX_BYTES, "host state too large")?;
        Ok(bytes)
    }
}

pub struct Host<'a> {
    pub runner: &'a dyn Runner,
    pub state: State,
    pub dir: Directory,
    pub ssh: Directory,
    pub wireguard: &'a Path,
}

impl Host<'_> {
    pub fn save(&self) -> Result<()> {
        self.dir.replace("state.json", &self.state.bytes()?, 0o600)
    }

    fn write_ssh(&self) -> Result<()> {
        self.ssh.replace(
            "authorized_keys",
            policy::authorizations(&self.state, policy::forwarding_options()).as_bytes(),
            0o644,
        )
    }

    pub fn owned_link(&self, id: &str) -> Result<Option<Value>> {
        let dev = interface(id);
        let links = self
            .runner
            .list(&["ip", "-j", "-N", "-d", "link", "show"])?;
        let link = links.into_iter().find(|l| l["ifname"] == dev);
        if let Some(link) = &link {
            let previous = self.state.networks.get(id).ok_or("foreign interface")?;
            let recovering = (link["ifalias"].is_null() || link["ifalias"] == "")
                && previous.creation_group.is_some_and(|group| {
                    link["group"] == group
                        || link["group"].as_str().and_then(|v| v.parse::<u32>().ok()) == Some(group)
                });
            require(
                link["linkinfo"]["info_kind"] == "wireguard"
                    && (link["ifalias"] == previous.alias || recovering),
                "foreign interface",
            )?;
        }
        Ok(link)
    }

    fn apply(&mut self, mut config: Config, key: &str) -> Result<Value> {
        let id = config.network_id.clone();
        let dev = interface(&id);
        let previous = self.state.networks.get(&id);
        require(
            previous.is_some() || self.state.networks.len() < 32,
            "too many networks",
        )?;
        for (other, network) in &self.state.networks {
            if other == &id {
                continue;
            }
            require(interface(other) != dev, "interface name collision")?;
            require(
                network.config.listen_port != config.listen_port,
                "listen port already managed",
            )?;
            require(
                network.config.address.prefix() != config.address.prefix(),
                "network /48 already managed",
            )?;
        }
        let exists = self.owned_link(&id)?.is_some();
        for line in self
            .runner
            .run(&["wg", "show", "all", "listen-port"])?
            .lines()
        {
            let mut fields = line.split_whitespace();
            let name = fields.next().ok_or("invalid WireGuard inventory")?;
            let port = fields
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or("invalid WireGuard inventory")?;
            require(
                name == dev || port != config.listen_port,
                "WireGuard listen port in use",
            )?;
        }
        self.firewall_exists()?;
        let inventory = self.inspect(&config, exists)?;
        let wanted = config.routes();
        let public = self
            .runner
            .execute(&["wg", "pubkey"], &format!("{key}\n"))?;
        require(
            !config.peers.iter().any(|p| p.public_key == public.trim()),
            "peer uses local WireGuard key",
        )?;
        let mut managed_addresses = BTreeSet::from([config.address]);
        let mut retiring_routes = BTreeSet::new();
        if let Some(old) = previous {
            managed_addresses.extend(&old.managed_addresses);
            retiring_routes.extend(old.config.routes());
            retiring_routes.extend(&old.retiring_routes);
            retiring_routes.retain(|route| !wanted.contains(route));
        }
        let wg_text = config.wireguard(key);
        for peer in &mut config.peers {
            peer.preshared_key = Zeroizing::default();
        }
        let network = Network {
            alias: match previous {
                Some(old) => old.alias.clone(),
                None => format!("tako-network:{id}:{}", nonce()?),
            },
            creation_group: if exists {
                previous.and_then(|n| n.creation_group)
            } else {
                Some(1 + getrandom::u32().map_err(|_| "randomness unavailable")? % i32::MAX as u32)
            },
            dns_settings: previous.and_then(|n| n.dns_settings.clone()),
            config,
            managed_addresses,
            retiring_routes,
        };
        let prior = self.state.networks.insert(id.clone(), network);
        let commit = || -> Result<()> {
            let bytes = self.state.bytes()?;
            // Close superseded sessions before publishing a longer lease. Recovery
            // must never mistake an old kernel session for the new generation.
            if exists && let Some(old) = &prior {
                for p in &self.state.networks[&id].config.peers {
                    if old.config.peers.iter().any(|o| {
                        o.public_key == p.public_key
                            && (o.key_generation != p.key_generation
                                || o.key_expires_at != p.key_expires_at
                                || o.key_fingerprint != p.key_fingerprint)
                    }) {
                        self.runner
                            .run(&["wg", "set", &dev, "peer", &p.public_key, "remove"])?;
                    }
                }
            }
            self.dir.replace("state.json", &bytes, 0o600)
        };
        if let Err(e) = commit() {
            self.state.networks.remove(&id);
            if let Some(prior) = prior {
                self.state.networks.insert(id, prior);
            }
            return Err(e);
        }

        // Guard access before creating the link or changing any peer. On a
        // partial failure only an interface we proved we own may be stopped.
        let mut owned = exists;
        let result = (|| {
            self.install_firewall()?;
            self.write_ssh()?;
            let network = self.state.networks.get_mut(&id).unwrap();
            if let Some(group) = network.creation_group {
                if !exists {
                    self.runner.run(&[
                        "ip",
                        "link",
                        "add",
                        "dev",
                        &dev,
                        "group",
                        &group.to_string(),
                        "type",
                        "wireguard",
                    ])?;
                    owned = true;
                }
                self.runner.run(&[
                    "ip",
                    "link",
                    "set",
                    "dev",
                    &dev,
                    "alias",
                    &network.alias,
                    "group",
                    "0",
                ])?;
                network.creation_group = None;
            }
            super::pipe::syncconf(self.runner, self.wireguard, &dev, &wg_text)?;
            inventory.apply(self.runner, &network.config)?;
            self.open_firewall(&id)?;
            self.runner
                .run(&["systemctl", "enable", &format!("tako-network@{id}.service")])?;
            let mut reply = self.configure_dns(&id);
            let network = self.state.networks.get_mut(&id).unwrap();
            network.managed_addresses = BTreeSet::from([network.config.address]);
            network.retiring_routes.clear();
            reply["address"] = json!(network.config.address.0);
            reply["applied_device_ids"] = json!(
                network
                    .config
                    .peers
                    .iter()
                    .map(|p| &p.device_id)
                    .collect::<Vec<_>>()
            );
            self.save()?;
            Ok(reply)
        })();
        if result.is_err() && owned {
            self.runner
                .run(&["ip", "link", "set", "dev", &dev, "down"])?;
        }
        result
    }

    fn remove(&mut self, id: &str) -> Result<Value> {
        let exists = self.owned_link(id)?.is_some();
        self.firewall_exists()?;
        let reply = json!({"applied_device_ids":[]});
        let Some(network) = self.state.networks.get(id) else {
            return Ok(reply);
        };
        self.inspect(&network.config, exists)?;

        if exists {
            self.restore_dns(id)?;
            let dev = interface(id);
            self.runner
                .run(&["ip", "link", "set", "dev", &dev, "down"])?;
            self.runner.run(&["ip", "link", "delete", "dev", &dev])?;
        }
        self.runner.run(&[
            "systemctl",
            "disable",
            &format!("tako-network@{id}.service"),
        ])?;
        self.state.networks.remove(id);
        self.write_ssh()?;
        self.install_firewall()?;
        self.save()?;
        Ok(reply)
    }
}

fn desired(id: &str, uid: u32) -> Result<(Config, Zeroizing<String>)> {
    let dir = Directory::open(&Path::new("/opt/tako/networks").join(id), &[0, uid], false)?;
    let bytes = Zeroizing::new(dir.read("desired.json", &[0, uid], true)?);
    Config::desired(bytes.as_bytes(), id)
}

fn load() -> Result<Host<'static>> {
    let dir = Directory::root(STATE)?;
    let state = State::load(&dir)?;
    Ok(Host {
        runner: &Commands,
        state,
        dir,
        ssh: Directory::root(SSH)?,
        wireguard: Path::new(WIREGUARD),
    })
}

pub fn reset() -> Result<()> {
    root()?;
    let _lock = Directory::root(STATE)?.locked("lock", 0, true)?;
    let mut host = load()?;
    for id in host.state.networks.keys().cloned().collect::<Vec<_>>() {
        host.remove(&id)?;
    }
    Ok(())
}

pub fn operation(id: &str, action: &str, uid: u32, payload: &[u8]) -> Result<Value> {
    root()?;
    let _lock = Directory::root(STATE)?.locked("lock", 0, true)?;
    let mut host = load()?;
    Directory::root(WIREGUARD)?;
    let mut reply = match action {
        "apply" => {
            let (config, key) = Config::desired(payload, id)?;
            host.apply(config, &key)?
        }
        "isolate" => {
            let (mut config, key) = desired(id, uid)?;
            config.peers.clear();
            host.apply(config, &key)?
        }
        "remove" => host.remove(id)?,
        _ => return Err("unknown action".into()),
    };
    reply["ok"] = json!(true);
    reply["network_id"] = json!(id);
    reply["action"] = json!(action);
    reply["interface"] = json!(interface(id));
    Ok(reply)
}

pub fn native_address(preferred: &str) -> Result<String> {
    root()?;
    let host = load()?;
    let uid = service_user()?.uid.as_raw();
    let mut candidates = Vec::new();
    for (id, network) in &host.state.networks {
        let (config, _) = desired(id, uid)?;
        let Some(link) = host.owned_link(id)? else {
            continue;
        };
        let address = config.address.0.to_string();
        if config.address != network.config.address
            || (!preferred.is_empty() && preferred != address)
            || !link["flags"]
                .as_array()
                .is_some_and(|flags| flags.iter().any(|flag| flag == "UP"))
        {
            continue;
        }
        let addresses =
            host.runner
                .list(&["ip", "-j", "-6", "address", "show", "dev", &interface(id)])?;
        if addresses.iter().any(|entry| {
            entry["addr_info"].as_array().is_some_and(|addrs| {
                addrs
                    .iter()
                    .any(|a| a["local"] == address && a["prefixlen"] == 128)
            })
        }) {
            candidates.push(address);
        }
    }
    require(
        candidates.len() == 1,
        "ambiguous or unavailable native management address",
    )?;
    Ok(candidates.remove(0))
}

#[cfg(test)]
mod tests;
