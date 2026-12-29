use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
};

use super::{Network, NetworkSpec, PublishedPort, native_gateway};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkState {
    pub namespace: PathBuf,
    pub ports: Vec<PublishedPort>,
    pub resolv_conf: String,
    pub hosts: String,
    pub ip: Ipv4Addr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Bridge {
    name: String,
    interface: String,
    gateway: Ipv4Addr,
    internal: bool,
    ipv6: bool,
    dns: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Attachment {
    bridge: Bridge,
    ip: Ipv4Addr,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Lease {
    pub state: NetworkState,
    pub request: Value,
    pub native: Option<String>,
    links: Vec<Attachment>,
}

impl Lease {
    pub(super) fn matches_task(&self, root: &Path, id: &str) -> bool {
        if self.state.namespace != root.join(id).join("netns") {
            return false;
        }
        // An isolated task has no netavark request. Its namespace path
        // carries its identity, and it must have no external resources.
        if self.request.is_null() {
            self.links.is_empty()
                && self.native.is_none()
                && self.state.ip.is_unspecified()
                && self.state.ports.is_empty()
                && self.state.resolv_conf.is_empty()
        } else {
            !self.links.is_empty() && self.request["container_id"] == id
        }
    }

    /// Accept only a complete status map. A helper silently omitting a link
    /// or an address would otherwise leave an unreachable task marked ready.
    pub(super) fn verify_setup(&self, output: &[u8]) -> Result<(), String> {
        let status: Value = serde_json::from_slice(output).map_err(|_| "Invalid network status")?;
        for (index, link) in self.links.iter().enumerate() {
            let network = &status[&link.bridge.name];
            let interface = &network["interfaces"][format!("eth{index}")];
            if interface["mac_address"] != mac(link.ip) {
                return Err(format!("Unexpected MAC address on {}", link.bridge.name));
            }
            let subnets = &interface["subnets"];
            let has = |cidr: String| {
                subnets
                    .as_array()
                    .is_some_and(|entries| entries.iter().any(|item| item["ipnet"] == cidr))
            };
            if !has(format!("{}/24", link.ip))
                || (link.bridge.ipv6 && !has(format!("{}/64", ula(link.ip))))
            {
                return Err(format!(
                    "Incomplete address assignment on {}",
                    link.bridge.name
                ));
            }
            if link.bridge.dns
                && !network["dns_server_ips"]
                    .as_array()
                    .is_some_and(|servers| servers.contains(&json!(link.bridge.gateway)))
            {
                return Err(format!("Missing service DNS on {}", link.bridge.name));
            }
        }
        Ok(())
    }
}

fn token(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.starts_with(['.', '-'])
}

fn address(gateway: Ipv4Addr, host: u8) -> Ipv4Addr {
    let [a, b, c, _] = gateway.octets();
    Ipv4Addr::new(a, b, c, host)
}

// A bridge can outlive hundreds of replacements. Linux and peer containers
// may still consider the previous occupant reachable when we reuse its IP.
// Keep the Ethernet address stable for the slot, including its IPv6 alias.
// 02 is locally administered and unicast. Allocation excludes all live IPs.
fn mac(ip: Ipv4Addr) -> String {
    let [a, b, c, d] = ip.octets();
    format!("02:74:{a:02x}:{b:02x}:{c:02x}:{d:02x}")
}

fn ula(ip: Ipv4Addr) -> Ipv6Addr {
    let [_, a, b, c] = ip.octets();
    Ipv6Addr::new(
        0xfd42,
        0x746b,
        u16::from_be_bytes([a, b]),
        0,
        0,
        0,
        0,
        c.into(),
    )
}

fn allocate(net: &Network, occupied: &[&Attachment]) -> Result<Attachment, String> {
    let digest = Sha256::digest(net.name.as_bytes());
    let existing = occupied.iter().find(|a| a.bridge.name == net.name);
    let (interface, gateway) = if let Some(id) = &net.native_id {
        let gateway = native_gateway(id)?;
        if net.name != format!("tako-svc-{}", &id[..12])
            || !net.internal
            || net.dns
            || net.ipv6
            || !net.aliases.is_empty()
        {
            return Err("Invalid native service network".into());
        }
        (format!("tks{}", &id[..12]), gateway)
    } else {
        if !token(&net.name)
            || net.name.starts_with("tako-svc-")
            || net.aliases.iter().any(|s| !token(s))
        {
            return Err("Invalid project network or alias".into());
        }
        let interface = format!("tkb{}", hex::encode(&digest[..6]));
        let gateway = if let Some(link) = existing {
            link.bridge.gateway
        } else {
            // Stay outside slirp's 10.0.2/24 and the managed service subnet.
            let first = u16::from_be_bytes([digest[6], digest[7]]);
            (0..32768)
                .map(|n| {
                    let [a, b] = first.wrapping_add(n).to_be_bytes();
                    Ipv4Addr::new(10, 128 + (a % 128), b, 1)
                })
                .find(|ip| !occupied.iter().any(|a| a.bridge.gateway == *ip))
                .ok_or("No free task subnet")?
        };
        (interface, gateway)
    };
    let bridge = Bridge {
        name: net.name.clone(),
        interface,
        gateway,
        internal: net.internal,
        ipv6: net.ipv6,
        dns: net.dns,
    };
    if occupied.iter().any(|a| {
        a.bridge != bridge
            && (a.bridge.name == bridge.name
                || a.bridge.interface == bridge.interface
                || a.bridge.gateway == bridge.gateway)
    }) {
        return Err(format!("Conflicting network definition for {}", net.name));
    }
    // The upper half of a native bridge belongs to private service addresses.
    let end = if net.native_id.is_some() { 127 } else { 254 };
    let ip = (2..=end)
        .map(|n| address(gateway, n))
        .find(|ip| !occupied.iter().any(|a| a.ip == *ip))
        .ok_or_else(|| format!("Network {} is full", net.name))?;
    Ok(Attachment { bridge, ip })
}

pub(super) fn build(
    id: &str,
    spec: &NetworkSpec,
    namespace: PathBuf,
    leases: &HashMap<String, Lease>,
) -> Result<Lease, String> {
    if spec.disabled {
        if !spec.networks.is_empty()
            || !spec.ports.is_empty()
            || !spec.dns.is_empty()
            || !spec.dns_options.is_empty()
            || !spec.dns_search.is_empty()
            || !spec.extra_hosts.is_empty()
        {
            return Err(
                "An isolated task cannot attach networks, publish ports or configure DNS".into(),
            );
        }
        return Ok(Lease {
            state: NetworkState {
                namespace,
                ports: Vec::new(),
                resolv_conf: String::new(),
                hosts: "127.0.0.1 localhost\n::1 localhost\n".into(),
                ip: Ipv4Addr::UNSPECIFIED,
            },
            request: Value::Null,
            native: None,
            links: vec![],
        });
    }
    let mut links = Vec::new();
    let mut networks = json!({});
    let mut info = json!({});
    let mut nameservers = Vec::new();
    let mut native = None;
    let mut native_ip = None;
    let fallback = [Network {
        name: format!("task-{id}"),
        ..Network::default()
    }];
    let specs = if spec.networks.is_empty() {
        &fallback[..]
    } else {
        &spec.networks
    };
    let mut seen = HashSet::new();
    for (idx, net) in specs.iter().enumerate() {
        if !seen.insert(&net.name) {
            return Err("Duplicate network attachment".into());
        }
        let occupied: Vec<_> = leases
            .values()
            .flat_map(|l| &l.links)
            .chain(&links)
            .collect();
        let link = allocate(net, &occupied)?;
        let b = &link.bridge;
        if let Some(ident) = &net.native_id {
            if native.replace(ident.clone()).is_some() {
                return Err("Multiple native gateways".into());
            }
            native_ip = Some(b.gateway);
        } else if b.dns {
            nameservers.push(b.gateway.to_string());
        }
        let mut ips = vec![link.ip.to_string()];
        let mut subnets =
            vec![json!({"subnet":format!("{}/24",address(b.gateway,0)),"gateway":b.gateway})];
        if b.ipv6 {
            ips.push(ula(link.ip).to_string());
            subnets.push(json!({"subnet":format!("{}/64",ula(address(b.gateway,0))),"gateway":ula(b.gateway)}));
        }
        networks[&b.name] = json!({
            "interface_name":format!("eth{idx}"), "static_ips":ips,
            "static_mac":mac(link.ip), "aliases":net.aliases
        });
        info[&b.name] = json!({
            "id":hex::encode(Sha256::digest(b.name.as_bytes())),"name":b.name,
            "network_interface":b.interface,"driver":"bridge","internal":b.internal,
            "dns_enabled":b.dns,"ipv6_enabled":b.ipv6,"subnets":subnets,
            "options":{"isolate":"true","metric":(100+idx).to_string()}
        });
        links.push(link);
    }
    let main = links
        .iter()
        .find(|link| !link.bridge.internal)
        .or_else(|| {
            links
                .iter()
                .find(|link| link.bridge.interface.starts_with("tkb"))
        })
        .ok_or("A task must have a private app network")?;
    let upstreams = if let Some(ip) = native_ip {
        vec![ip.to_string()]
    } else if spec.dns.is_empty() {
        vec!["10.0.2.3".into()]
    } else {
        spec.dns
            .iter()
            .map(|s| {
                s.parse::<IpAddr>()
                    .map(|ip| ip.to_string())
                    .map_err(|_| "Invalid DNS address")
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    if nameservers.is_empty() {
        nameservers.clone_from(&upstreams);
    }
    let hostname = spec.hostname.as_deref().unwrap_or(&id[..id.len().min(12)]);
    if !token(hostname) {
        return Err("Invalid container hostname".into());
    }
    let request = json!({"container_id":id,"container_name":id,"container_hostname":hostname,
        "networks":networks,"network_info":info,"dns_servers":upstreams});
    let state = NetworkState {
        namespace,
        ports: spec.ports.clone(),
        ip: main.ip,
        resolv_conf: resolver(spec, &nameservers)?,
        hosts: hosts(spec, hostname, main)?,
    };
    Ok(Lease {
        state,
        request,
        native,
        links,
    })
}

fn resolver(spec: &NetworkSpec, servers: &[String]) -> Result<String, String> {
    let mut out = String::new();
    for server in servers.iter().take(3) {
        out += &format!("nameserver {server}\n");
    }
    for (key, values) in [("search", &spec.dns_search), ("options", &spec.dns_options)] {
        if values.iter().any(|v| {
            v.is_empty()
                || v.bytes()
                    .any(|c| !c.is_ascii_alphanumeric() && !b"._-:".contains(&c))
        }) {
            return Err("Invalid resolver option".into());
        }
        if !values.is_empty() {
            out += &format!("{key} {}\n", values.join(" "));
        }
    }
    Ok(out)
}

fn hosts(spec: &NetworkSpec, name: &str, main: &Attachment) -> Result<String, String> {
    let mut out = format!(
        "127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n{} {name}\n",
        main.ip
    );
    for entry in &spec.extra_hosts {
        let (host, value) = entry
            .split_once(['=', ':'])
            .ok_or("Expected extra_hosts name and address")?;
        if !token(host) {
            return Err("Invalid extra_hosts name".into());
        }
        let ip = if value == "host-gateway" {
            IpAddr::V4(main.bridge.gateway)
        } else {
            value
                .trim_matches(['[', ']'])
                .parse()
                .map_err(|_| "Invalid extra_hosts address")?
        };
        out += &format!("{ip} {host}\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str) -> Network {
        Network {
            name: name.into(),
            dns: true,
            aliases: vec!["web".into()],
            ..Default::default()
        }
    }

    fn plan(id: u64, spec: &NetworkSpec, leases: &HashMap<String, Lease>) -> Result<Lease, String> {
        build(&format!("{id:064x}"), spec, PathBuf::from("/netns"), leases)
    }

    #[test]
    fn persisted_leases_recover_only_for_the_correct_task() {
        let root = Path::new("/rootless/networks");
        let id = "a".repeat(64);
        for disabled in [true, false] {
            let spec = NetworkSpec {
                disabled,
                ..Default::default()
            };
            let lease = build(&id, &spec, root.join(&id).join("netns"), &HashMap::new()).unwrap();
            let mut saved: Lease =
                serde_json::from_slice(&serde_json::to_vec(&lease).unwrap()).unwrap();
            assert!(saved.matches_task(root, &id));
            assert!(!saved.matches_task(root, &"b".repeat(64)));
            assert!(!saved.matches_task(Path::new("/another"), &id));
            if disabled {
                saved.state.ip = Ipv4Addr::LOCALHOST;
            } else {
                saved.request = Value::Null;
            }
            assert!(!saved.matches_task(root, &id));
        }
    }

    #[test]
    fn isolated_tasks_never_fall_back_to_a_bridge() {
        let mut spec = NetworkSpec {
            disabled: true,
            ..Default::default()
        };
        let lease = plan(1, &spec, &HashMap::new()).unwrap();
        assert!(lease.request.is_null() && lease.links.is_empty());
        assert!(lease.native.is_none() && lease.state.ports.is_empty());
        assert!(lease.state.resolv_conf.is_empty());
        spec.dns.push("1.1.1.1".into());
        assert!(plan(1, &spec, &HashMap::new()).is_err());
        spec.dns.clear();
        spec.networks.push(project("test"));
        assert!(plan(1, &spec, &HashMap::new()).is_err());
    }

    #[test]
    fn leases_isolate_projects_and_share_replica_aliases_without_reusing_live_ips() {
        let mut leases = HashMap::new();
        let mut spec = NetworkSpec {
            networks: vec![project("first")],
            ..Default::default()
        };
        let old = plan(1, &spec, &leases).unwrap();
        leases.insert("old".into(), old.clone());
        let new = plan(2, &spec, &leases).unwrap();
        assert_eq!(old.links[0].bridge, new.links[0].bridge);
        assert_ne!(old.state.ip, new.state.ip);
        assert_eq!(new.request["networks"]["first"]["aliases"], json!(["web"]));
        assert_eq!(
            new.request["network_info"]["first"]["options"]["isolate"],
            "true"
        );
        spec.networks[0].internal = true;
        assert!(plan(3, &spec, &leases).is_err());
        spec.networks = vec![project("unrelated")];
        let other = plan(3, &spec, &leases).unwrap();
        assert_ne!(old.links[0].bridge.gateway, other.links[0].bridge.gateway);
        assert_ne!(
            old.links[0].bridge.interface,
            other.links[0].bridge.interface
        );
    }

    #[test]
    fn managed_gateway_forwards_compose_dns_but_never_registers_shared_aliases() {
        let native = Network {
            name: "tako-svc-001122334455".into(),
            native_id: Some("00112233445566778899aabbccddeeff".into()),
            internal: true,
            ..Default::default()
        };
        let mut spec = NetworkSpec {
            networks: vec![native, project("backend")],
            dns: vec!["8.8.8.8".into()],
            ..Default::default()
        };
        let app = plan(1, &spec, &HashMap::new()).unwrap();
        assert_eq!(app.request["dns_servers"], json!(["10.70.119.1"]));
        assert_eq!(app.state.ip, app.links[1].ip);
        assert_eq!(
            app.state.resolv_conf,
            format!("nameserver {}\n", app.links[1].bridge.gateway)
        );
        spec.networks[1].dns = false;
        spec.networks[1].aliases.clear();
        let worker = plan(2, &spec, &HashMap::new()).unwrap();
        assert_eq!(worker.state.resolv_conf, "nameserver 10.70.119.1\n");
        spec.networks[0].aliases.push("spoof".into());
        assert!(plan(3, &spec, &HashMap::new()).is_err());
    }

    #[test]
    fn dual_stack_resolver_and_hosts_reject_line_injection() {
        let mut net = project("private");
        net.ipv6 = true;
        net.internal = true;
        let mut spec = NetworkSpec {
            networks: vec![net],
            dns_options: vec!["ndots:1".into()],
            dns_search: vec!["svc.test".into()],
            extra_hosts: vec!["example=[2001:db8::1]".into(), "other:127.0.0.2".into()],
            ..Default::default()
        };
        let app = plan(1, &spec, &HashMap::new()).unwrap();
        assert!(
            app.state
                .resolv_conf
                .ends_with("search svc.test\noptions ndots:1\n")
        );
        assert!(
            app.state
                .hosts
                .contains("2001:db8::1 example\n127.0.0.2 other\n")
        );
        let net = &app.request["network_info"]["private"];
        assert_eq!(net["internal"], true);
        assert_eq!(net["ipv6_enabled"], true);
        assert_eq!(net["subnets"].as_array().unwrap().len(), 2);
        assert_eq!(
            app.request["networks"]["private"]["static_ips"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        spec.dns_search
            .push("svc.test\nnameserver 127.0.0.1".into());
        assert!(plan(2, &spec, &HashMap::new()).is_err());
        spec.dns_search.clear();
        spec.extra_hosts.push("app\nother=10.0.2.2".into());
        assert!(plan(3, &spec, &HashMap::new()).is_err());
    }

    #[test]
    fn bridge_reuses_the_mac_with_the_ip_while_a_peer_stays_live() {
        let mut net = project("frontend");
        net.ipv6 = true;
        let spec = NetworkSpec {
            networks: vec![net, project("backend")],
            ..Default::default()
        };
        let mut leases = HashMap::new();
        let old = plan(1, &spec, &leases).unwrap();
        leases.insert("old".into(), old.clone());
        let peer = plan(2, &spec, &leases).unwrap();
        leases.insert("peer".into(), peer.clone());
        leases.remove("old");
        let replacement = plan(3, &spec, &leases).unwrap();
        let mut seen = HashSet::new();
        for link in &old.links {
            let name = &link.bridge.name;
            let address = &old.request["networks"][name]["static_mac"];
            assert_eq!(*address, mac(link.ip));
            assert!(seen.insert(address));
            assert_ne!(*address, peer.request["networks"][name]["static_mac"]);
            assert_eq!(
                old.request["networks"][name],
                replacement.request["networks"][name]
            );
        }
        assert_eq!(mac(Ipv4Addr::new(10, 128, 1, 254)), "02:74:0a:80:01:fe");
    }

    #[test]
    fn helper_must_return_both_families_and_service_dns() {
        let mut net = project("frontend");
        net.ipv6 = true;
        let spec = NetworkSpec {
            networks: vec![net],
            ..Default::default()
        };
        let lease = plan(1, &spec, &HashMap::new()).unwrap();
        let ip = lease.state.ip;
        let status = json!({"frontend":{
            "dns_server_ips":[lease.links[0].bridge.gateway],
            "interfaces":{"eth0":{"mac_address":mac(ip),"subnets":[
                {"ipnet":format!("{ip}/24")},{"ipnet":format!("{}/64",ula(ip))}
            ]}}
        }});
        lease.verify_setup(status.to_string().as_bytes()).unwrap();
        let mut wrong = status.clone();
        wrong["frontend"]["interfaces"]["eth0"]["mac_address"] = json!("02:00:00:00:00:00");
        assert!(lease.verify_setup(wrong.to_string().as_bytes()).is_err());
        for pointer in [
            "/frontend/dns_server_ips",
            "/frontend/interfaces/eth0/mac_address",
            "/frontend/interfaces/eth0/subnets/1",
            "/frontend/interfaces/eth0",
        ] {
            let mut partial = status.clone();
            *partial.pointer_mut(pointer).unwrap() = Value::Null;
            assert!(lease.verify_setup(partial.to_string().as_bytes()).is_err());
        }
    }
}
