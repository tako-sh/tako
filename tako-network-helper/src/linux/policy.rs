use super::{
    Result,
    config::{Kind, interface},
    host::{Host, State},
    require,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::{process::Command, sync::OnceLock};

fn forwarding(version: &str) -> &'static str {
    let parsed = version.split_once("OpenSSH_").and_then(|(_, v)| {
        let (major, minor) = v.split_once('.')?;
        let end = minor
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(minor.len());
        Some((
            major.parse::<u32>().ok()?,
            minor[..end].parse::<u32>().ok()?,
        ))
    });
    // Unsupported options invalidate the entire key. Older sshd versions
    // must continue to accept the grant with forwarding disabled.
    if parsed.is_some_and(|v| v >= (7, 8)) {
        include_str!("loopback-options").trim()
    } else {
        "no-port-forwarding"
    }
}

pub fn forwarding_options() -> &'static str {
    static OPTIONS: OnceLock<&str> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        Command::new("/usr/sbin/sshd")
            .env_clear()
            .arg("-V")
            .output()
            .map(|o| forwarding(&String::from_utf8_lossy(&[o.stdout, o.stderr].concat())))
            .unwrap_or("no-port-forwarding")
    })
}
#[test]
fn forwarding_requires_permitlisten() {
    for banner in ["OpenSSH_7.8p1", "OpenSSH_10.0"] {
        assert_eq!(forwarding(banner), include_str!("loopback-options").trim());
    }
    for banner in ["OpenSSH_7.7p1", "unknown"] {
        assert_eq!(forwarding(banner), "no-port-forwarding");
    }
}

const TABLE: &str = "tako_network";

pub fn authorizations(state: &State, forwarding: &str) -> String {
    let mut keys = BTreeSet::new();
    for network in state.networks.values() {
        for p in &network.config.peers {
            if let Some(key) = &p.ssh_public_key {
                keys.insert(format!(
                    "from=\"{}\",no-agent-forwarding,no-X11-forwarding,{forwarding} {key}\n",
                    p.address.0
                ));
            }
        }
    }
    keys.into_iter().collect()
}

fn firewall(state: &State) -> Result<String> {
    let mut rules = vec![
        format!("table inet {TABLE} {{"),
        format!("comment \"{}\"", state.owner),
    ];
    // Enforce lease expiry in the kernel even if the agent stops. Rebuilding
    // this table must never restart the lease of an existing peer.
    let now = super::config::now()?.as_millis();
    for (id, network) in &state.networks {
        rules.push(format!("set live_{id} {{ type ipv6_addr; flags timeout;"));
        let elements = network
            .config
            .peers
            .iter()
            .filter_map(|p| {
                let ms = (u128::from(p.key_expires_at) * 1000)
                    .saturating_sub(now)
                    .min(180_000);
                (ms > 0).then(|| format!("{} timeout {ms}ms", p.address.0))
            })
            .collect::<Vec<_>>();
        if !elements.is_empty() {
            rules.push(format!("elements = {{ {} }}", elements.join(", ")));
        }
        rules.push("}".into());
    }
    rules.push("chain input { type filter hook input priority -10; policy accept;".into());
    let mut forward =
        vec!["chain forward { type filter hook forward priority -10; policy accept;".to_string()];
    for (id, network) in &state.networks {
        let config = &network.config;
        let dev = interface(id);
        let local = config.address.0;
        let lo = format!("iifname \"lo\" ip6 saddr {local} ip6 daddr {local}");
        rules.extend([
            format!("{lo} tcp dport {{ 53, 80, 443 }} accept"),
            format!("{lo} tcp dport {{ 9852, 9854, 9855, 9856, 9857 }} accept"),
            format!("{lo} udp dport 53 accept"),
            format!("{lo} ct state established ct direction reply accept"),
            format!("ip6 daddr {local} iifname != \"{dev}\" drop"),
            format!("iifname \"{dev}\" ip6 saddr != @live_{id} drop"),
        ]);
        for p in &config.peers {
            let from = format!(
                "iifname \"{dev}\" ip6 saddr {} ip6 daddr {local}",
                p.address.0
            );
            rules.push(format!(
                "{from} meta l4proto tcp ct state established ct direction reply accept"
            ));
            rules.push(format!(
                "{from} udp sport 53 ct state established ct direction reply accept"
            ));
            if p.kind == Kind::Server {
                rules.push(format!(
                    "{from} tcp dport {{ 9847, 9848, 9849, 9850, 9851, 9852, 9853, 9854, 9855, 9856, 9857 }} accept"
                ));
            }
            if p.ssh_public_key.is_some() {
                rules.push(format!("{from} tcp dport {} accept", config.ssh_port));
            }
            rules.push(format!("{from} tcp dport {{ 53, 80, 443 }} accept"));
            rules.push(format!("{from} udp dport 53 accept"));
            // Minimal hosts can lack /etc/protocols, which nft consults for ipv6-icmp.
            rules.push(format!(
                "{from} meta l4proto {} accept",
                nix::libc::IPPROTO_ICMPV6
            ));
        }
        rules.push(format!("iifname \"{dev}\" drop"));
        forward.push(format!("iifname \"{dev}\" drop"));
        forward.push(format!("oifname \"{dev}\" drop"));
    }
    rules.extend([
        "tcp dport { 9847, 9848, 9849, 9850, 9851, 9852, 9853, 9854, 9855, 9856, 9857 } drop"
            .into(),
        "}".into(),
    ]);
    rules.extend(forward);
    rules.push("}\nchain output { type filter hook output priority -10; policy accept;".into());
    for id in state.networks.keys() {
        rules.push(format!(
            "oifname \"{}\" ip6 daddr != @live_{id} drop",
            interface(id)
        ));
    }
    rules.push("}\n}".into());
    Ok(rules.join("\n") + "\n")
}

impl Host<'_> {
    pub fn firewall_exists(&self) -> Result<bool> {
        let tables = |args: &[&str]| -> Result<Vec<Value>> {
            let mut output: Value = serde_json::from_str(&self.runner.run(args)?)?;
            Ok(serde_json::from_value(output["nftables"].take())?)
        };
        let exists = tables(&["nft", "-j", "list", "tables"])?
            .iter()
            .any(|entry| entry["table"]["family"] == "inet" && entry["table"]["name"] == TABLE);
        if exists {
            let records = tables(&["nft", "-j", "list", "table", "inet", TABLE])?;
            require(
                records
                    .iter()
                    .any(|entry| entry["table"]["comment"] == self.state.owner),
                "foreign firewall table",
            )?;
        }
        Ok(exists)
    }

    pub fn install_firewall(&self) -> Result<()> {
        let mut script = String::new();
        if self.firewall_exists()? {
            script.push_str(&format!("delete table inet {TABLE}\n"));
        }
        script.push_str(&firewall(&self.state)?);
        self.runner.execute(&["nft", "-f", "-"], &script)?;
        Ok(())
    }

    // Only add scoped exceptions. Existing administrator rules are never deleted.
    pub fn open_firewall(&self, id: &str) -> Result<()> {
        let config = &self.state.networks[id].config;
        let dev = interface(id);
        let source = config.address.prefix().to_string();
        let dest = config.address.0.to_string();
        let transport = format!("{}/udp", config.listen_port);
        if self.runner.available("ufw")
            && self
                .runner
                .run(&["ufw", "status"])?
                .starts_with("Status: active")
        {
            let tag = format!("tako-network-{id}");
            self.runner
                .run(&["ufw", "allow", &transport, "comment", &tag])?;
            self.runner.run(&[
                "ufw", "allow", "in", "on", &dev, "from", &source, "to", &dest, "comment", &tag,
            ])?;
        }
        if self.runner.available("firewall-cmd") && self.runner.active("firewalld")? {
            let add = |rule: &str| -> Result<()> {
                self.runner.run(&["firewall-cmd", rule])?;
                self.runner.run(&["firewall-cmd", "--permanent", rule])?;
                Ok(())
            };
            add(&format!("--add-port={transport}"))?;
            add(&format!(
                "--add-rich-rule=rule family=\"ipv6\" source address=\"{source}\" destination address=\"{dest}\" accept"
            ))?;
        }
        Ok(())
    }
}
