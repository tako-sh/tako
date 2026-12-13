//! Verify link and route ownership before any mutation, including on removal.
use super::{
    Result,
    command::Runner,
    config::{Address, Config, interface},
    host::Host,
    require,
};
use serde_json::Value;
use std::{collections::BTreeSet, net::Ipv6Addr};

pub struct Inventory {
    addresses: Vec<String>,
    routes: Vec<Address>,
}

pub fn entries<'a>(item: &'a Value, key: &str) -> Result<&'a [Value]> {
    match item.get(key) {
        None => Ok(&[]),
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err("invalid host inventory".into()),
    }
}

pub fn touches(route: &Value, dev: &str) -> Result<bool> {
    Ok(route["dev"] == dev
        || route["iif"] == dev
        || entries(route, "nexthops")?
            .iter()
            .any(|hop| hop["dev"] == dev))
}

pub fn simple(route: &Value, dev: &str) -> bool {
    route["dev"] == dev
        && ["gateway", "via", "encap", "nexthops", "nhid", "iif"]
            .iter()
            .all(|k| route.get(k).is_none())
}

pub fn matches(value: &Value, number: u32, name: &str) -> bool {
    value == number
        || value.as_str().and_then(|v| v.parse::<u32>().ok()) == Some(number)
        || value == name
}
pub fn main_table(route: &Value) -> bool {
    route.get("table").is_none() || matches(&route["table"], 254, "main")
}
pub fn local_table(route: &Value) -> bool {
    matches(&route["table"], 255, "local")
}
pub fn unicast(route: &Value) -> bool {
    route.get("type").is_none() || matches(&route["type"], 1, "unicast")
}

impl Host<'_> {
    pub fn inspect(&self, config: &Config, exists: bool) -> Result<Inventory> {
        let dev = interface(&config.network_id);
        let previous = self.state.networks.get(&config.network_id);
        let mut owned = BTreeSet::new();
        let mut local = BTreeSet::new();
        let mut inventory = Inventory {
            addresses: vec![],
            routes: vec![],
        };
        if let Some(old) = previous {
            owned = old.config.routes();
            owned.extend(&old.retiring_routes);
            local.extend(old.managed_addresses.iter().map(|addr| addr.0));
        }
        if exists {
            for item in self
                .runner
                .list(&["ip", "-j", "address", "show", "dev", &dev])?
            {
                for entry in entries(&item, "addr_info")? {
                    let ip = parse_ipv6(entry)?;
                    let kernel = ip.is_unicast_link_local()
                        && entry["scope"] == "link"
                        && entry["prefixlen"] == 64;
                    require(
                        kernel || (entry["prefixlen"] == 128 && local.contains(&ip)),
                        "foreign interface address",
                    )?;
                    if !kernel && ip != config.address.0 {
                        inventory.addresses.push(format!("{ip}/128"));
                    }
                    local.insert(ip);
                }
            }
        }
        let hops = self.runner.list(&["ip", "-j", "-N", "nexthop", "show"])?;
        require(hops.iter().all(|hop| hop["dev"] != dev), "foreign nexthop")?;
        let wanted = config.routes();
        for family in ["-4", "-6"] {
            for route in self
                .runner
                .list(&["ip", "-j", "-N", family, "route", "show", "table", "all"])?
            {
                let dst = route["dst"].as_str().unwrap_or_default();
                let ip = dst
                    .strip_suffix("/128")
                    .unwrap_or(dst)
                    .parse::<Ipv6Addr>()
                    .ok();
                let main = main_table(&route);
                if !touches(&route, &dev)? {
                    require(
                        !(family == "-6"
                            && main
                            && ip.is_some_and(|ip| wanted.contains(&Address(ip)))),
                        "foreign route",
                    )?;
                    continue;
                }
                require(family == "-6" && simple(&route, &dev), "foreign route")?;
                let kind = &route["type"];
                let protocol = &route["protocol"];
                if main
                    && unicast(&route)
                    && matches(protocol, 242, "242")
                    && route["metric"] == 42760
                    && let Some(address) = ip.map(Address).filter(|addr| owned.contains(addr))
                {
                    inventory.routes.push(address);
                    continue;
                }
                let link = main && dst == "fe80::/64" && unicast(&route);
                let local_route = local_table(&route)
                    && ((matches(kind, 2, "local") && ip.is_some_and(|ip| local.contains(&ip)))
                        || (matches(kind, 5, "multicast") && dst == "ff00::/8"));
                require(
                    matches(protocol, 2, "kernel") && (link || local_route),
                    "foreign route",
                )?;
            }
        }
        for item in self.runner.list(&["ip", "-j", "-6", "address", "show"])? {
            if item["ifname"] != dev {
                for entry in entries(&item, "addr_info")? {
                    let address = Address(parse_ipv6(entry)?);
                    require(
                        address != config.address && !wanted.contains(&address),
                        "address belongs to another interface",
                    )?;
                }
            }
        }
        Ok(inventory)
    }
}

fn parse_ipv6(entry: &Value) -> Result<Ipv6Addr> {
    entry["local"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or("foreign interface address".into())
}

impl Inventory {
    pub fn apply(&self, runner: &dyn Runner, config: &Config) -> Result<()> {
        let dev = interface(&config.network_id);
        for old in &self.addresses {
            runner.run(&["ip", "-6", "address", "del", old, "dev", &dev])?;
        }
        runner.run(&[
            "ip",
            "-6",
            "address",
            "replace",
            &config.address.cidr(),
            "dev",
            &dev,
            "nodad",
            "noprefixroute",
        ])?;
        runner.run(&["ip", "link", "set", "dev", &dev, "up"])?;
        let wanted = config.routes();
        let route = |action: &str, addr: Address| {
            runner.run(&[
                "ip",
                "-6",
                "route",
                action,
                &addr.cidr(),
                "dev",
                &dev,
                "proto",
                "242",
                "metric",
                "42760",
            ])
        };
        for &old in &self.routes {
            if !wanted.contains(&old) {
                route("del", old)?;
            }
        }
        for address in wanted {
            route("replace", address)?;
        }
        Ok(())
    }
}
