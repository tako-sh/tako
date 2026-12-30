use super::super::config::Kind;
use super::*;
use base64::prelude::*;
use std::{cell::RefCell, fs, os::unix::fs::MetadataExt};
use tempfile::tempdir;

const ID: &str = "abababababababababababababababab";
const DEV: &str = "takoababababab";
const PEER: &str = "fd00:1234:5678::2/128";

fn desired_json() -> Value {
    let blob = [&b"\0\0\0\x0bssh-ed25519\0\0\0\x20"[..], &[7; 32]].concat();
    json!({
        "network_id":ID,"device_id":"12".repeat(32),"address":"fd00:1234:5678::1/128",
        "private_key":BASE64_STANDARD.encode([1;32]),
        "peers":[{
            "key_generation": "de".repeat(16),"key_expires_at":crate::linux::config::now().unwrap().as_secs()+150,
            "preshared_key":BASE64_STANDARD.encode([3;32]),
            "device_id":"34".repeat(32),"name":"laptop","kind":"laptop","address":PEER,
            "public_key":BASE64_STANDARD.encode([2;32]),"endpoint":"8.8.8.8:51820",
            "ssh_user":"tako","ssh_public_key":format!("ssh-ed25519 {}",BASE64_STANDARD.encode(blob))
        }]
    })
}

fn config() -> Config {
    Config::desired(desired_json().to_string().as_bytes(), ID)
        .unwrap()
        .0
}

#[test]
fn rejects_untrusted_desired_state_and_noncanonical_keys() {
    let valid = |data: &Value| Config::desired(data.to_string().as_bytes(), ID).is_ok();
    assert!(valid(&desired_json()));
    for patch in [
        json!({"network_id":ID.to_uppercase()}),
        json!({"device_id":"x".repeat(64)}),
        json!({"address":"::/0"}),
        json!({"address":"::/128"}),
        json!({"address":"::1/128"}),
        json!({"address":"127.0.0.1/128"}),
        json!({"address":"8.8.8.8/128"}),
        json!({"address":"fc::1/128"}),
        json!({"address":"fd00::::1/128"}),
        json!({"address":"2001:4860::1/128"}),
        json!({"address":"fd00::1%lo/128"}),
        json!({"address":"fd00::1/48"}),
        json!({"private_key":BASE64_STANDARD.encode([0;32])}),
        json!({"private_key":"x\nPostUp=bad"}),
        json!({"PostUp":"bad"}),
        json!({"peers":{}}),
        json!({"peers":vec![desired_json()["peers"][0].clone();257]}),
    ] {
        let mut data = desired_json();
        data.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert!(!valid(&data));
    }
    for (field, values) in [
        (
            "ssh_port",
            json!([
                0, 53, 80, 443, 9845, 9847, 9848, 9849, 9850, 9851, 9852, 9853, 9854, 9855, 9856,
                9857, 9858, 65536, true, "22"
            ]),
        ),
        ("listen_port", json!([0, 80, 1023, 65536, true, "51820\n"])),
    ] {
        for value in values.as_array().unwrap() {
            let mut data = desired_json();
            data[field] = value.clone();
            assert!(!valid(&data));
        }
    }
    for (field, values) in [
        ("address", json!(["fd01::2/128", "fd00:1234:5678::1/128"])),
        ("device_id", json!(["12".repeat(32)])),
        ("public_key", json!(["x", "bad\n"])),
        ("kind", json!(["admin"])),
        ("name", json!(["a\nb", "\u{200b}", "x".repeat(129)])),
        ("ssh_user", json!(["root", null])),
        (
            "ssh_public_key",
            json!(["ssh-ed25519 AAAA", "command=\"sh\" ssh-ed25519 AAAA", null]),
        ),
        ("allowed_ips", json!(["::/0"])),
        (
            "endpoint",
            json!([
                "localhost:22",
                "169.254.169.254:80",
                "[fd00:1234:5678::2]:1",
                "[fe80::1]:80",
                "[::1]:80",
                "[::ffff:7f00:1]:80",
                "224.0.0.1:80",
                "127.0.0.1:80",
                "8.8.8.8:0",
                "8.8.8.8:80\nPostUp=sh",
                null
            ]),
        ),
    ] {
        for value in values.as_array().unwrap() {
            let mut data = desired_json();
            data["peers"][0][field] = value.clone();
            assert!(!valid(&data), "{field}");
        }
    }
    for field in ["ssh_user", "ssh_public_key"] {
        let mut data = desired_json();
        data["peers"][0].as_object_mut().unwrap().remove(field);
        assert!(!valid(&data));
    }
    let mut data = desired_json();
    data["peers"] = json!([data["peers"][0], data["peers"][0]]);
    assert!(!valid(&data));
    let duplicate = desired_json()
        .to_string()
        .replace("\"name\":", "\"name\":\"other\",\"name\":");
    assert!(Config::desired(duplicate.as_bytes(), ID).is_err());
    for endpoint in [
        "10.0.0.1:51820",
        "172.16.0.1:1",
        "192.168.1.1:443",
        "100.64.1.2:1",
        "[fd12::2]:1",
        "[2606:4700:4700::1111]:51820",
    ] {
        let mut data = desired_json();
        data["peers"][0]["endpoint"] = json!(endpoint);
        data["listen_port"] = json!(443);
        assert!(valid(&data));
    }
}

#[derive(Default)]
struct Machine {
    link: Option<Value>,
    addresses: Vec<Value>,
    other: Vec<Value>,
    routes: Vec<Value>,
    v4: Vec<Value>,
    hops: Vec<Value>,
    ports: String,
    owner: Option<String>,
    policy: String,
    wg: String,
    calls: Vec<String>,
    fail: String,
    dns: Option<BTreeMap<String, String>>,
    host_firewall: bool,
}

type Fake = RefCell<Machine>;
impl Runner for Fake {
    fn available(&self, name: &str) -> bool {
        let m = self.borrow();
        match name {
            "resolvectl" => m.dns.is_some(),
            "ufw" | "firewall-cmd" => m.host_firewall,
            _ => false,
        }
    }
    fn execute(&self, args: &[&str], input: &str) -> Result<String> {
        let mut m = self.borrow_mut();
        let command = args.join(" ");
        m.calls.push(command.clone());
        if !m.fail.is_empty() && command.starts_with(&m.fail) {
            return Err("simulated failure".into());
        }
        match args {
            ["ip", "-j", "-N", "-d", "link", "show"] | ["ip", "-j", "-d", "link", "show"] => {
                let links: Vec<_> = m.link.clone().into_iter().collect();
                return Ok(json!(links).to_string());
            }
            ["ip", "-j", "-N", "nexthop", "show"] => return Ok(json!(m.hops).to_string()),
            ["ip", "-j", "-N", "-4", "route", "show", "table", "all"] => {
                return Ok(json!(m.v4).to_string());
            }
            ["ip", "-j", "-N", "-6", "route", "show", "table", "all"] => {
                return Ok(json!(m.routes).to_string());
            }
            ["ip", "-j", "address", "show", "dev", DEV] => {
                return Ok(json!([{"ifname":DEV,"addr_info":m.addresses}]).to_string());
            }
            ["ip", "-j", "address", "show"] | ["ip", "-j", "-6", "address", "show"] => {
                let mut addresses = m.other.clone();
                addresses.push(json!({"ifname":DEV,"addr_info":m.addresses}));
                return Ok(json!(addresses).to_string());
            }
            ["nft", "-j", "list", "tables"] => {
                return Ok(if m.owner.is_some() {
                    json!({"nftables":[{"table":{"family":"inet","name":"tako_network"}}]})
                } else {
                    json!({"nftables":[]})
                }
                .to_string());
            }
            ["nft", "-j", "list", "table", "inet", "tako_network"] => {
                return Ok(json!({"nftables":[{"table":{"comment":m.owner}}]}).to_string());
            }
            ["nft", "-f", "-"] => {
                m.policy = input.into();
                m.owner = Some(
                    input
                        .split("comment \"")
                        .nth(1)
                        .unwrap()
                        .split('"')
                        .next()
                        .unwrap()
                        .into(),
                );
            }
            ["wg", "show", "all", "listen-port"] => return Ok(m.ports.clone()),
            ["wg", "pubkey"] => return Ok(BASE64_STANDARD.encode([1; 32])),
            ["wg", "set", DEV, "peer", _, "remove"] => (),
            ["wg", "syncconf", DEV, path] => {
                assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
                m.wg = fs::read_to_string(path).unwrap();
            }
            [
                "ip",
                "link",
                "add",
                "dev",
                DEV,
                "group",
                group,
                "type",
                "wireguard",
            ] => {
                assert!(m.link.is_none());
                m.link =
                    Some(json!({"ifname":DEV,"group":group,"linkinfo":{"info_kind":"wireguard"}}));
            }
            [
                "ip",
                "link",
                "set",
                "dev",
                DEV,
                "alias",
                alias,
                "group",
                "0",
            ] => m.link.as_mut().unwrap()["ifalias"] = json!(alias),
            ["ip", "link", "set", "dev", DEV, state] => {
                m.link.as_mut().unwrap()["operstate"] = json!(state)
            }
            ["ip", "link", "delete", "dev", DEV] => {
                m.link = None;
                m.routes.clear();
                m.addresses.clear();
            }
            [
                "ip",
                "-6",
                "address",
                "replace",
                address,
                "dev",
                DEV,
                "nodad",
                "noprefixroute",
            ] => {
                m.addresses = vec![
                    json!({"local":address.strip_suffix("/128").unwrap(),"prefixlen":128,"scope":"global"}),
                ];
            }
            ["ip", "-6", "address", "del", ..] => m.addresses.clear(),
            [
                "ip",
                "-6",
                "route",
                op,
                dst,
                "dev",
                DEV,
                "proto",
                "242",
                "metric",
                "42760",
            ] => {
                assert_eq!(m.link.as_ref().unwrap()["operstate"], "up");
                m.routes.retain(|route| route["dst"] != *dst);
                if *op == "replace" {
                    m.routes
                        .push(json!({"dev":DEV,"dst":dst,"protocol":242,"metric":42760}));
                }
            }
            ["systemctl", "show", ..] => return Ok("active".into()),
            ["systemctl", "enable" | "disable", _] => (),
            ["ufw", "status"] => return Ok("Status: active".into()),
            ["ufw", "allow", ..] | ["firewall-cmd", ..] => (),
            ["resolvectl", setting, DEV] => {
                return Ok(format!(
                    "Link 10 ({DEV}): {}",
                    m.dns.as_ref().unwrap()[*setting]
                ));
            }
            ["resolvectl", setting, DEV, value] => {
                m.dns
                    .as_mut()
                    .unwrap()
                    .insert(setting.to_string(), value.to_string());
            }
            _ => panic!("unexpected command {command}"),
        }
        Ok(String::new())
    }
}

fn host<'a>(runner: &'a Fake, dir: &'a Path) -> Host<'a> {
    Host {
        runner,
        dir: Directory::fixture(dir),
        ssh: Directory::fixture(dir),
        wireguard: dir,
        state: State {
            owner: "test-owner".into(),
            networks: BTreeMap::new(),
        },
    }
}

fn apply(host: &mut Host, config: Config) -> Result<Value> {
    host.apply(config, &BASE64_STANDARD.encode([1; 32]))
}

#[test]
fn apply_reapply_revoke_and_remove_are_idempotent() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    let keys = tmp.path().join("authorized_keys");
    let journal = tmp.path().join("state.json");
    for _ in 0..2 {
        let reply = apply(&mut h, config()).unwrap();
        assert_eq!(reply["applied_device_ids"], json!(["34".repeat(32)]));
        assert_eq!(reply["address"], "fd00:1234:5678::1");
        assert_eq!(reply["dns_supported"], false);
        assert!(runner.borrow().wg.contains("PersistentKeepalive = 25"));
        assert_eq!(runner.borrow().routes.len(), 1);
        assert!(
            fs::read_to_string(&keys)
                .unwrap()
                .starts_with("from=\"fd00:1234:5678::2\",no-agent-forwarding,no-X11-forwarding,")
        );
        assert_eq!(keys.metadata().unwrap().mode() & 0o777, 0o644);
        let content = fs::read_to_string(&journal).unwrap();
        assert!(
            !content.contains("private_key") && !content.contains(&BASE64_STANDARD.encode([1; 32]))
        );
        assert!(
            !content.contains("preshared_key")
                && !content.contains(&BASE64_STANDARD.encode([3; 32]))
        );
        assert!(content.contains("key_fingerprint"));
        assert!(runner.borrow().wg.contains(&format!(
            "PresharedKey = {}",
            BASE64_STANDARD.encode([3; 32])
        )));
        assert_eq!(journal.metadata().unwrap().mode() & 0o777, 0o600);
        h.state = serde_json::from_str(&content).unwrap();
        assert!(!fs::read_dir(tmp.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".wg-")
        }));
    }
    assert_eq!(
        runner
            .borrow()
            .calls
            .iter()
            .filter(|s| s.starts_with("ip link add"))
            .count(),
        1
    );
    let mut isolated = config();
    isolated.peers.clear();
    let reply = apply(&mut h, isolated).unwrap();
    assert_eq!(reply["applied_device_ids"], json!([]));
    assert!(fs::read(&keys).unwrap().is_empty());
    assert!(runner.borrow().routes.is_empty());
    assert!(!runner.borrow().wg.contains("[Peer]"));
    assert!(!runner.borrow().policy.contains("fd00:1234:5678::2"));
    for _ in 0..2 {
        h.remove(ID).unwrap();
    }
    assert!(runner.borrow().link.is_none());
    assert!(
        !runner
            .borrow()
            .calls
            .iter()
            .any(|c| c.starts_with("docker "))
    );
}

#[test]
fn reapply_recognizes_the_previous_helpers_journal() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    // The previous helper flattened desired fields into each entry, omitted
    // private keys and only added DNS settings when in use.
    let mut entry = desired_json();
    entry.as_object_mut().unwrap().remove("private_key");
    entry["peers"][0]
        .as_object_mut()
        .unwrap()
        .remove("preshared_key");
    entry["peers"][0]["key_fingerprint"] = json!(config().peers[0].key_fingerprint);
    entry["listen_port"] = json!(51820);
    entry["ssh_port"] = json!(22);
    entry["alias"] = json!(format!("tako-network:{ID}:{}", "ef".repeat(16)));
    entry["managed_addresses"] = json!([entry["address"]]);
    entry["retiring_routes"] = json!([]);
    let state = json!({
        "owner":format!("tako-network-{}", "cd".repeat(16)),
        "networks":{(ID):entry}
    });
    h.state = serde_json::from_value(state).unwrap();
    h.state
        .networks
        .get_mut(ID)
        .unwrap()
        .config
        .validate(ID)
        .unwrap();
    runner.borrow_mut().link = Some(json!({
        "ifname":DEV, "linkinfo":{"info_kind":"wireguard"}, "ifalias":entry["alias"]
    }));
    apply(&mut h, config()).unwrap();
    assert_eq!(h.state.networks[ID].alias, entry["alias"]);
    assert!(
        !runner
            .borrow()
            .calls
            .iter()
            .any(|c| c.starts_with("ip link add"))
    );
}

#[test]
fn firewall_separates_replies_ssh_and_server_gossip() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    runner.borrow_mut().host_firewall = true;
    let mut h = host(&runner, tmp.path());
    let mut cfg = config();
    cfg.ssh_port = 2222;
    apply(&mut h, cfg.clone()).unwrap();
    let policy = runner.borrow().policy.clone();
    let peer = format!("iifname \"{DEV}\" ip6 saddr fd00:1234:5678::2 ip6 daddr fd00:1234:5678::1");
    assert!(policy.contains(&format!("{peer} tcp dport 2222 accept")));
    assert!(!policy.contains("tcp dport 22 accept"));
    assert!(!policy.contains("8787 accept"));
    let server_ports = "{ 9847, 9848, 9849, 9850, 9851, 9852, 9853, 9854, 9855, 9856, 9857, 9858 }";
    let deny = format!("tcp dport {server_ports} drop");
    fn image_rules(policy: &str) -> Vec<&str> {
        policy
            .lines()
            .filter(|line| line.contains("tcp dport") && line.contains("9858"))
            .collect()
    }
    assert_eq!(image_rules(&policy), [deny.as_str()]);
    assert!(policy.contains("iifname \"lo\" ip6 saddr fd00:1234:5678::1 ip6 daddr fd00:1234:5678::1 tcp dport { 53, 80, 443 } accept"));
    assert!(policy.contains(&format!(
        "ip6 daddr fd00:1234:5678::1 iifname != \"{DEV}\" drop"
    )));
    for selector in [
        "udp dport 53",
        "udp sport 53 ct state established ct direction reply",
        "meta l4proto tcp ct state established ct direction reply",
        "meta l4proto 58",
        "tcp dport { 53, 80, 443 }",
    ] {
        assert!(policy.contains(&format!("{peer} {selector} accept")));
    }
    assert!(policy.contains(&format!("iifname \"{DEV}\" drop\noifname \"{DEV}\" drop")));
    for call in [
        "ufw allow 51820/udp",
        "firewall-cmd --permanent --add-port=51820/udp",
        "ufw allow in on takoababababab from fd00:1234:5678::/48 to fd00:1234:5678::1",
    ] {
        assert!(runner.borrow().calls.iter().any(|s| s.starts_with(call)));
    }
    cfg.peers[0].kind = Kind::Server;
    cfg.peers[0].ssh_user = None;
    cfg.peers[0].ssh_public_key = None;
    apply(&mut h, cfg).unwrap();
    let policy = runner.borrow().policy.clone();
    assert!(!policy.contains("2222 accept"));
    let allow = format!("{peer} tcp dport {server_ports} accept");
    assert_eq!(image_rules(&policy), [allow.as_str(), deny.as_str()]);
}

#[test]
fn foreign_interfaces_firewalls_ports_and_network_collisions_are_not_mutated() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    runner.borrow_mut().link =
        Some(json!({"ifname":DEV,"linkinfo":{"info_kind":"wireguard"},"ifalias":"admin"}));
    assert!(apply(&mut h, config()).is_err());
    assert!(h.remove(ID).is_err());
    runner.borrow_mut().link = None;
    runner.borrow_mut().owner = Some("administrator".into());
    assert!(apply(&mut h, config()).is_err());
    runner.borrow_mut().owner = None;
    runner.borrow_mut().ports = "wg0 51820\n".into();
    assert!(apply(&mut h, config()).is_err());
    runner.borrow_mut().ports.clear();
    runner
        .borrow_mut()
        .other
        .push(json!({"ifname":"eth0","addr_info":[{"local":"fd00:1234:5678::1"}]}));
    assert!(apply(&mut h, config()).is_err());
    assert!(!tmp.path().join("state.json").exists());
    runner.borrow_mut().other.clear();
    apply(&mut h, config()).unwrap();
    let before = runner.borrow().calls.len();
    let mut collision = config();
    collision.network_id = format!("{}{}", &ID[..10], "c".repeat(22));
    assert!(apply(&mut h, collision).is_err());
    assert_eq!(runner.borrow().calls.len(), before);
    runner.borrow_mut().link.as_mut().unwrap()["ifalias"] = json!("foreign");
    assert!(apply(&mut h, config()).is_err());
    assert!(h.remove(ID).is_err());
    assert_eq!(runner.borrow().link.as_ref().unwrap()["operstate"], "up");
}

#[test]
fn both_apply_and_remove_refuse_foreign_addresses_and_routes_in_all_tables() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    apply(&mut h, config()).unwrap();
    let mut refuses = || {
        assert!(apply(&mut h, config()).is_err());
        assert!(h.remove(ID).is_err());
        assert_eq!(runner.borrow().link.as_ref().unwrap()["operstate"], "up");
    };
    for local in ["fd99::123", "192.0.2.1", "169.254.1.1"] {
        runner
            .borrow_mut()
            .addresses
            .push(json!({"local":local,"prefixlen":64,"scope":"global"}));
        refuses();
        runner.borrow_mut().addresses.pop();
    }
    for table in [254, 255, 100] {
        for v4 in [true, false] {
            let route = json!({"dev":DEV,"table":table,"dst":if v4 {"192.0.2.0/24"} else {"fd99::/64"},"protocol":4});
            if v4 {
                runner.borrow_mut().v4.push(route);
            } else {
                runner.borrow_mut().routes.push(route);
            }
            refuses();
            if v4 {
                runner.borrow_mut().v4.pop();
            } else {
                runner.borrow_mut().routes.pop();
            }
        }
    }
    for route in [
        json!({"dst":PEER,"dev":"eth0"}),
        json!({"dst":"fd99::/64","dev":DEV,"protocol":242,"metric":42760}),
        json!({"dst":PEER,"dev":DEV,"protocol":242,"metric":42760,"table":100}),
        json!({"dst":PEER,"dev":DEV,"protocol":242,"metric":42760,"gateway":"fd99::1"}),
        json!({"dst":"default","nexthops":[{"dev":DEV}]}),
        json!({"dst":"default","iif":DEV}),
    ] {
        runner.borrow_mut().routes.push(route);
        refuses();
        runner.borrow_mut().routes.pop();
    }
    runner.borrow_mut().hops.push(json!({"dev":DEV}));
    refuses();
    runner.borrow_mut().hops.clear();
    runner.borrow_mut().routes.extend([
        json!({"dst":"fe80::/64","protocol":"2","dev":DEV}),
        json!({"dst":"ff00::/8","protocol":2,"table":255,"dev":DEV,"type":5}),
        json!({"dst":"fd00:1234:5678::1","protocol":2,"table":"local","dev":DEV,"type":"local"}),
        json!({"dst":"default","dev":"eth0"}),
    ]);
    apply(&mut h, config()).unwrap();
    h.remove(ID).unwrap();
}

#[test]
fn retry_recovers_creation_address_changes_and_retiring_routes() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    for failure in [
        "ip link add",
        "ip link set dev takoababababab alias",
        "wg syncconf",
        "ip -6 route replace",
    ] {
        runner.borrow_mut().fail = failure.into();
        assert!(apply(&mut h, config()).is_err());
        if failure == "ip link add" {
            assert!(runner.borrow().link.is_none());
        } else {
            assert_eq!(runner.borrow().link.as_ref().unwrap()["operstate"], "down");
        }
        h.state =
            serde_json::from_slice(&fs::read(tmp.path().join("state.json")).unwrap()).unwrap();
    }
    runner.borrow_mut().fail.clear();
    apply(&mut h, config()).unwrap();
    let mut changed = config();
    changed.address = Address("fd00:1234:5678::3".parse().unwrap());
    changed.peers.clear();
    for failure in ["ip -6 address del", "ip -6 route del"] {
        runner.borrow_mut().fail = failure.into();
        assert!(apply(&mut h, changed.clone()).is_err());
        h.state =
            serde_json::from_slice(&fs::read(tmp.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(h.state.networks[ID].retiring_routes.len(), 1);
        assert_eq!(h.state.networks[ID].managed_addresses.len(), 2);
    }
    runner.borrow_mut().fail.clear();
    apply(&mut h, changed.clone()).unwrap();
    assert!(runner.borrow().routes.is_empty());
    assert!(h.state.networks[ID].retiring_routes.is_empty());
    *runner.borrow_mut() = Machine::default();
    apply(&mut h, changed).unwrap();
    assert_eq!(runner.borrow().link.as_ref().unwrap()["operstate"], "up");
}

#[test]
fn oversized_journal_does_not_change_existing_state() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    apply(&mut h, config()).unwrap();
    let before = fs::read(tmp.path().join("state.json")).unwrap();
    assert_eq!(before.last(), Some(&b'\n'));
    let mut too_big = config();
    too_big.peers[0].name = "x".repeat(MAX_BYTES);
    assert_eq!(
        apply(&mut h, too_big).unwrap_err().0,
        "host state too large"
    );
    assert_eq!(h.state.bytes().unwrap(), before);
    assert_eq!(fs::read(tmp.path().join("state.json")).unwrap(), before);
}

#[test]
fn dns_restores_only_owned_values_and_reports_partial_failure() {
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let original = BTreeMap::from([
        ("domain".into(), "~corp.example".into()),
        ("dns".into(), "9.9.9.9".into()),
        ("default-route".into(), "yes".into()),
    ]);
    runner.borrow_mut().dns = Some(original.clone());
    let mut h = host(&runner, tmp.path());
    runner.borrow_mut().fail = format!("resolvectl domain {DEV} ~");
    assert_eq!(apply(&mut h, config()).unwrap()["dns_supported"], false);
    assert_eq!(runner.borrow().dns.as_ref().unwrap(), &original);
    runner.borrow_mut().fail.clear();
    for _ in 0..2 {
        assert_eq!(apply(&mut h, config()).unwrap()["dns_supported"], true);
        assert_eq!(runner.borrow().dns.as_ref().unwrap()["domain"], "~tako");
        assert_eq!(runner.borrow().dns.as_ref().unwrap()["default-route"], "no");
    }
    runner
        .borrow_mut()
        .dns
        .as_mut()
        .unwrap()
        .insert("domain".into(), "~admin".into());
    assert!(
        apply(&mut h, config()).unwrap()["dns_error"]
            .as_str()
            .unwrap()
            .contains("outside Tako")
    );
    h.remove(ID).unwrap();
    assert_eq!(runner.borrow().dns.as_ref().unwrap()["domain"], "~admin");
    assert_eq!(runner.borrow().dns.as_ref().unwrap()["dns"], "9.9.9.9");
}

#[test]
fn leases_validate_privately_rotate_and_expire_in_both_directions() {
    let mut data = desired_json();
    let parse = |v: &Value| Config::desired(v.to_string().as_bytes(), ID);
    for (key, value) in [
        ("key_generation", json!("invalid")),
        ("key_fingerprint", json!("00".repeat(32))),
        ("key_expires_at", json!(0)),
        (
            "key_expires_at",
            json!(crate::linux::config::now().unwrap().as_secs() + 500),
        ),
        ("preshared_key", json!(BASE64_STANDARD.encode([0; 32]))),
    ] {
        let mut bad = data.clone();
        bad["peers"][0][key] = value;
        assert!(parse(&bad).is_err());
    }
    let tmp = tempdir().unwrap();
    let runner = Fake::default();
    let mut h = host(&runner, tmp.path());
    for n in [3, 3, 4] {
        data["peers"][0]["preshared_key"] = json!(BASE64_STANDARD.encode([n; 32]));
        apply(&mut h, parse(&data).unwrap().0).unwrap();
    }
    assert_eq!(
        runner
            .borrow()
            .calls
            .iter()
            .filter(|c| c.starts_with("wg set "))
            .count(),
        1
    );
    assert!(
        runner
            .borrow()
            .policy
            .contains("fd00:1234:5678::2 timeout ")
    );
    h.state.networks.get_mut(ID).unwrap().config.peers[0].key_expires_at = 1;
    h.install_firewall().unwrap();
    let policy = &runner.borrow().policy;
    assert!(!policy.contains("::2 timeout "));
    for field in ["saddr", "daddr"] {
        assert!(policy.contains(&format!("ip6 {field} != @live_{ID} drop")));
    }
}
