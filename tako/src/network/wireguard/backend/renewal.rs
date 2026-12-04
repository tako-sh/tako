use super::{Configuration, Result, network, socket_path, uapi};
use network::transport::{Credentials, Renewals};
use std::{collections::BTreeMap, time::Duration};
use tako_network::transport::PresharedKey;
use tako_network::{DeviceId, RequestId};
use zeroize::Zeroizing;

pub(super) fn validate(
    credentials: &Credentials,
    config: &Configuration,
    network: &str,
) -> Result<()> {
    let keys = credentials.validate()?;
    let profile = credentials.profile();
    let id = &profile.snapshot().network.id;
    if id.to_string() != network
        || config.public_key() != keys.wg_public_key()?.to_string()
        || config.address != id.address(&keys.wg_public_key()?)
    {
        return Err("Tunnel identity does not match its configuration".into());
    }
    let members = network::server_members(profile)?;
    if members.len() != config.peers.len() || members.len() > 256 {
        return Err("Tunnel server roster does not match its profile".into());
    }
    for peer in &config.peers {
        let expected = members.values().find(|member| {
            member.request.wg_public_key.to_string() == super::STANDARD.encode(peer.key)
        });
        let Some(member) = expected else {
            return Err("Untrusted tunnel peer".into());
        };
        let tako_network::MemberKind::Server(info) = &member.kind else {
            unreachable!();
        };
        if peer.address != id.address(&member.request.wg_public_key)
            || peer.endpoint != info.wireguard_endpoint
        {
            return Err("Tunnel peer route does not match its profile".into());
        }
    }
    Ok(())
}

use base64::Engine as _;

struct CloseOnDrop(String);
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(socket_path(&self.0));
    }
}

pub(super) fn run(actual: String, config: Configuration, credentials: Credentials) {
    let _close = CloseOnDrop(actual.clone());
    let result = (|| -> Result<()> {
        let ids: BTreeMap<[u8; 32], DeviceId> = network::server_members(credentials.profile())?
            .into_iter()
            .map(|(id, member)| {
                Ok((
                    network::ssh_tunnel::decode_key(&member.request.wg_public_key.to_string())?,
                    id,
                ))
            })
            .collect::<Result<_>>()?;
        let mut renewals = Renewals::new(credentials, None)?;
        let mut applied = BTreeMap::new();
        while socket_path(&actual).exists() {
            renewals.tick()?;
            let next: BTreeMap<_, _> = ids
                .iter()
                .filter_map(|(key, id)| {
                    renewals
                        .leases()
                        .get(id)
                        .map(|lease| (*key, (lease.generation.clone(), lease.key.clone())))
                })
                .collect();
            if next != applied {
                let request = update(&config, &ids, renewals.leases(), &applied);
                uapi(&actual, &request)?;
                for peer in &config.peers {
                    if next
                        .get(&peer.key)
                        .is_some_and(|generation| applied.get(&peer.key) != Some(generation))
                    {
                        // Trigger the first authenticated handshake immediately.
                        if let Ok(socket) = std::net::UdpSocket::bind("[::]:0") {
                            let _ = socket.send_to(&[0; 12], (peer.address, 53));
                        }
                    }
                }
                applied = next;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    })();
    if let Err(error) = result {
        tracing::error!(%error, "post-quantum tunnel stopped");
    }
}

fn update(
    config: &Configuration,
    ids: &BTreeMap<[u8; 32], DeviceId>,
    leases: &BTreeMap<DeviceId, tako_network::transport::Lease>,
    applied: &BTreeMap<[u8; 32], (RequestId, PresharedKey)>,
) -> Zeroizing<String> {
    let mut text = Zeroizing::new("set=1\n".to_owned());
    for peer in &config.peers {
        let lease = ids.get(&peer.key).and_then(|id| leases.get(id));
        if lease.map(|lease| (&lease.generation, &lease.key))
            == applied
                .get(&peer.key)
                .map(|(generation, key)| (generation, key))
        {
            continue;
        }
        if applied.contains_key(&peer.key) {
            text.push_str(&format!(
                "public_key={}\nremove=true\n",
                hex::encode(peer.key)
            ));
        }
        if let Some(lease) = lease {
            text.push_str(&format!(
                "public_key={}\npreshared_key=",
                hex::encode(peer.key)
            ));
            let secret = Zeroizing::new(hex::encode(lease.key.as_bytes()));
            text.push_str(&secret);
            text.push_str(&format!("\nreplace_allowed_ips=true\nallowed_ip={}/128\nendpoint={}\npersistent_keepalive_interval=25\n",
                peer.address, peer.endpoint));
        }
    }
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_lease_removes_peer_and_rotation_replaces_its_data_session() {
        let fixture = network::tests::fixture();
        let text = super::super::super::configuration(&fixture.profile, &fixture.keys).unwrap();
        let config = Configuration::parse(&text).unwrap();
        let credentials = Credentials::new(&fixture.profile, &fixture.keys).unwrap();
        validate(
            &credentials,
            &config,
            &fixture.profile.snapshot().network.id.to_string(),
        )
        .unwrap();
        let members = network::server_members(&fixture.profile).unwrap();
        let id = members.keys().next().unwrap().clone();
        let key = config.peers[0].key;
        let ids = BTreeMap::from([(key, id.clone())]);
        let old =
            tako_network::transport::Lease::issue(RequestId::random().unwrap(), 1, None).unwrap();
        let applied = BTreeMap::from([(key, (old.generation.clone(), old.key.clone()))]);
        let removed = update(&config, &ids, &BTreeMap::new(), &applied);
        assert!(removed.contains("remove=true"));
        assert!(!removed.contains("allowed_ip="));
        let lease = tako_network::transport::Lease::issue(old.generation, 1, None).unwrap();
        let secret = Zeroizing::new(hex::encode(lease.key.as_bytes()));
        let leases = BTreeMap::from([(id, lease)]);
        let replaced = update(&config, &ids, &leases, &applied);
        assert!(replaced.find("remove=true").unwrap() < replaced.find("preshared_key=").unwrap());
        assert!(replaced.contains(secret.as_str()));
        assert_eq!(
            update(&config, &ids, &BTreeMap::new(), &BTreeMap::new()).as_str(),
            "set=1\n\n"
        );
    }
}
