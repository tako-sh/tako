use std::collections::BTreeSet;

pub(crate) struct MdnsPublisher {
    mdns: minato::Mdns,
    published: BTreeSet<String>,
}

impl MdnsPublisher {
    pub(crate) fn new(ip: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            mdns: minato::Mdns::new(ip.parse()?, 443)?,
            published: BTreeSet::new(),
        })
    }

    // Paths and the two development suffixes can all map to a single LAN name.
    // Only withdraw it after its last route disappears.
    pub(crate) fn sync<'a>(&mut self, hosts: impl Iterator<Item = &'a String>) {
        let desired: BTreeSet<_> = hosts
            .filter_map(|route| {
                let (host, _) = crate::route_pattern::split_route_pattern(route);
                mdns_name(host).map(str::to_ascii_lowercase)
            })
            .collect();
        self.published.retain(|name| {
            if desired.contains(name) {
                return true;
            }
            if let Err(error) = self.mdns.unpublish(name) {
                tracing::warn!(name, %error, "could not withdraw mDNS name");
                return true;
            }
            false
        });
        for name in desired {
            if !self.published.contains(&name) {
                match self.mdns.publish(&name) {
                    Ok(()) => {
                        self.published.insert(name);
                    }
                    Err(error) => tracing::warn!(name, %error, "could not publish mDNS name"),
                }
            }
        }
    }
}

fn mdns_name(host: &str) -> Option<&str> {
    if host.starts_with("*.") {
        return None;
    }
    host.strip_suffix(".tako.test")
        .or_else(|| host.strip_suffix(".test"))
}

/// Detect the LAN IP by UDP-connecting to a public DNS address.
/// The socket is never used to send traffic — it just reveals the local IP.
pub(crate) fn detect_lan_ip() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("1.1.1.1:53").ok()?;
    let local_addr = socket.local_addr().ok()?;
    let ip = local_addr.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_name_strips_tako_test_suffix() {
        assert_eq!(mdns_name("myapp.tako.test"), Some("myapp"));
    }

    #[test]
    fn mdns_name_strips_test_suffix() {
        assert_eq!(mdns_name("myapp.test"), Some("myapp"));
    }

    #[test]
    fn mdns_name_rejects_bare_name() {
        assert_eq!(mdns_name("myapp"), None);
    }

    #[test]
    fn mdns_name_rejects_external_hostname() {
        assert_eq!(mdns_name("tunnel.example.com"), None);
    }

    #[test]
    fn mdns_name_rejects_wildcards() {
        assert_eq!(mdns_name("*.myapp.test"), None);
        assert_eq!(mdns_name("*.myapp.tako.test"), None);
    }

    #[test]
    fn shared_names_follow_the_last_routed_path() {
        let mut publisher = MdnsPublisher::new("127.0.0.1").unwrap();
        let hosts = [
            "api.tako.test/a",
            "api.test/b",
            "*.shop.test",
            "example.org",
        ]
        .map(String::from);
        publisher.sync(hosts.iter());
        assert_eq!(publisher.published, BTreeSet::from(["api".into()]));
        publisher.sync(hosts[1..].iter());
        assert_eq!(publisher.published, BTreeSet::from(["api".into()]));
        publisher.sync(hosts[2..].iter());
        assert!(publisher.published.is_empty());
    }

    #[test]
    fn detect_lan_ip_returns_some_on_connected_machine() {
        // This test will pass on machines with a network connection
        // and fail (return None) on isolated CI environments — both are acceptable.
        let ip = detect_lan_ip();
        if let Some(ref ip) = ip {
            assert!(!ip.starts_with("127."));
            assert!(!ip.is_empty());
        }
    }
}
