//! Split DNS for services and scoped hosts entries for short server names.
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::{Configuration, Result, ServerName, network};

fn resolver(network: &str) -> Result<minato::SplitDns> {
    Ok(minato::SplitDns::new(
        tako_network::services::PRIVATE_DOMAIN,
        "Tako",
        network,
    )?)
}

pub(super) fn validate(
    network: &str,
    logical: &str,
    names: &[ServerName],
    config: &Configuration,
) -> Result<()> {
    let id: tako_network::NetworkId = network.parse()?;
    if super::super::interface_name(&id) != logical {
        return Err("Resolver network does not match the tunnel".into());
    }
    let mut unique = BTreeSet::new();
    for record in names {
        let _: tako_network::DeviceName = record.name.parse()?;
        if !unique.insert(record.name.to_ascii_lowercase()) {
            return Err("Server names must be unique to connect using short names".into());
        }
        if !config
            .peers
            .iter()
            .any(|peer| peer.address == record.address)
        {
            return Err("Resolver address is not an approved server route".into());
        }
    }
    Ok(())
}

pub(super) fn preflight(network: &str) -> Result<()> {
    resolver(network)?.preflight().map_err(|error| {
        format!(
            "Private DNS is unavailable: {error:#}. Use `tako ssh` for SSH without changing system networking."
        ).into()
    })
}

pub(super) fn install(
    network: &str,
    logical: &str,
    actual: &str,
    names: &[ServerName],
    config: &Configuration,
) -> Result<()> {
    let state = super::runtime_directory()?.join(format!("{logical}.dns"));
    network::write_bytes(&state, network.as_bytes(), true)?;
    let servers: Vec<_> = config
        .peers
        .iter()
        .map(|peer| peer.address.into())
        .collect();
    resolver(network)?.apply(actual, &servers)?;
    update_hosts(Path::new("/etc/hosts"), network, names)?;
    Ok(())
}

pub(super) fn cleanup(logical: &str) -> Result<()> {
    let state = super::runtime_directory()?.join(format!("{logical}.dns"));
    let file = match network::private_file(&state, false) {
        Ok(file) => file,
        Err(error) if super::is_not_found(error.as_ref()) => return Ok(()),
        Err(error) => return Err(error),
    };
    let bytes = super::read_bounded(file, super::MAX_MESSAGE)?;
    let network = std::str::from_utf8(&bytes)?;
    let id: tako_network::NetworkId = network.parse()?;
    if super::super::interface_name(&id) != logical {
        return Err("Saved resolver network does not match the tunnel".into());
    }
    // A resolver conflict must not leave short names pointing at a stopped
    // tunnel. Keep the state for a retry if either cleanup fails.
    let dns = resolver(network)?.cleanup();
    update_hosts(Path::new("/etc/hosts"), network, &[])?;
    dns?;
    super::remove_name(&state)
}

fn update_hosts(path: &Path, network: &str, names: &[ServerName]) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    file.lock()?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o022 != 0
    {
        return Err("The hosts file must be owned by root and not writable by others".into());
    }
    let mut previous = String::new();
    (&mut file)
        .take(4 * 1024 * 1024 + 1)
        .read_to_string(&mut previous)?;
    if previous.len() > 4 * 1024 * 1024 {
        return Err("The hosts file exceeds 4 MiB".into());
    }
    let contents = hosts_contents(&previous, network, names)?;
    if contents != previous {
        file.rewind()?;
        file.write_all(contents.as_bytes())?;
        file.set_len(contents.len() as u64)?;
        file.sync_all()?;
    }
    Ok(())
}

fn qualified(name: &str) -> String {
    format!("{name}.{}", tako_network::services::PRIVATE_DOMAIN)
}

fn hosts_contents(previous: &str, network: &str, names: &[ServerName]) -> Result<String> {
    let begin = format!("# BEGIN TAKO NETWORK {network}\n");
    let end = format!("# END TAKO NETWORK {network}\n");
    let mut contents = previous.to_string();
    if let Some(start) = contents.find(&begin) {
        let finish = contents[start..]
            .find(&end)
            .ok_or("Incomplete Tako hosts block")?
            + start
            + end.len();
        contents.replace_range(start..finish, "");
    }
    if contents.contains(&begin) || contents.contains(&end) {
        return Err("Duplicate or incomplete Tako hosts block".into());
    }
    for record in names {
        let aliases = [record.name.clone(), qualified(&record.name)];
        for line in contents.lines() {
            let words: Vec<_> = line
                .split('#')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            if words
                .iter()
                .skip(1)
                .any(|word| aliases.iter().any(|name| name.eq_ignore_ascii_case(word)))
            {
                return Err(format!("The server name '{}' already exists in the hosts file or another active network", record.name).into());
            }
        }
    }
    if !names.is_empty() {
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(&begin);
        for record in names {
            contents.push_str(&format!(
                "{} {} {}\n",
                record.address,
                record.name,
                qualified(&record.name)
            ));
        }
        contents.push_str(&end);
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::wireguard;

    #[test]
    fn resolver_names_are_bound_to_this_tunnel_and_its_peers() {
        let fixture = network::tests::fixture();
        let id = &fixture.profile.snapshot().network.id;
        let network = id.to_string();
        let logical = wireguard::interface_name(id);
        let text = wireguard::configuration(&fixture.profile, &fixture.keys).unwrap();
        let config = Configuration::parse(&text).unwrap();
        let mut names = wireguard::server_names(&fixture.profile).unwrap();
        resolver(&network).unwrap();
        validate(&network, &logical, &names, &config).unwrap();
        assert!(validate(&network, "other", &names, &config).is_err());
        names[0].address = std::net::Ipv6Addr::LOCALHOST;
        assert!(validate(&network, &logical, &names, &config).is_err());
    }

    #[test]
    fn hosts_are_scoped_idempotent_and_removed_without_losing_other_entries() {
        let original = "127.0.0.1 localhost\n# user's entries\n192.0.2.1 existing\n";
        let records = [ServerName {
            name: "foobar".into(),
            address: "fd42::1".parse().unwrap(),
        }];
        let installed = hosts_contents(original, "a", &records).unwrap();
        assert!(installed.contains("fd42::1 foobar foobar.tako\n"));
        assert_eq!(
            hosts_contents(&installed, "a", &records).unwrap(),
            installed
        );
        assert!(hosts_contents(&installed, "b", &records).is_err());
        let modified = format!("{installed}192.0.2.2 added-later\n");
        assert_eq!(
            hosts_contents(&modified, "a", &[]).unwrap(),
            format!("{original}192.0.2.2 added-later\n")
        );
    }
}
