use super::{Mount, Secret, Spec, limits};
use crate::network::{Network, PublishedPort};
use std::{collections::BTreeMap, path::Path};

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with(['-', '.'])
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn fields(value: &str) -> Result<BTreeMap<&str, &str>, String> {
    let mut map = BTreeMap::new();
    for pair in value.split(',') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.is_empty() || map.insert(key, value).is_some() {
            return Err("Invalid mount field".into());
        }
    }
    Ok(map)
}

pub(super) fn octal(v: &str, max: u32) -> Result<u32, String> {
    u32::from_str_radix(v, 8)
        .ok()
        .filter(|n| *n <= max)
        .ok_or_else(|| "Invalid octal mode".into())
}

fn secret(value: &str, values: &mut BTreeMap<String, String>) -> Result<Secret, String> {
    let (name, flags) = value.split_once(',').ok_or("Missing secret options")?;
    let mut opts = fields(flags)?;
    if !identifier(name) || opts.remove("type") != Some("mount") {
        return Err("Invalid secret reference".into());
    }
    let secret = Secret {
        name: name.to_owned(),
        target: opts
            .remove("target")
            .ok_or("Missing secret target")?
            .to_owned(),
        uid: opts
            .remove("uid")
            .unwrap_or("0")
            .parse()
            .map_err(|_| "Invalid secret uid")?,
        gid: opts
            .remove("gid")
            .unwrap_or("0")
            .parse()
            .map_err(|_| "Invalid secret gid")?,
        mode: octal(opts.remove("mode").unwrap_or("0444"), 0o777)?,
        value: values.remove(name).ok_or("Missing secret payload")?,
    };
    // (uid_t)-1 and (gid_t)-1 mean "leave unchanged" to fchown.
    if secret.uid == u32::MAX || secret.gid == u32::MAX {
        return Err("Invalid secret owner".into());
    }
    if !opts.is_empty() {
        return Err("Unknown secret option".into());
    }
    Ok(secret)
}

fn tmpfs_option(mount: &mut Mount, key: &str, value: &str) -> Result<(), String> {
    match (key, value) {
        ("ro", "") => mount.read_only = true,
        ("rw" | "nosuid" | "nodev", "") => (),
        ("noexec", "") => mount.tmpfs.push("noexec".into()),
        ("mode", _) => mount
            .tmpfs
            .push(format!("mode={:o}", octal(value, 0o1777)?)),
        ("size", _) => mount.tmpfs.push(format!("size={}", limits::bytes(value)?)),
        ("uid" | "gid", _) => mount.tmpfs.push(format!(
            "{key}={}",
            value.parse::<u32>().map_err(|_| "Invalid tmpfs owner")?
        )),
        _ => return Err("Unsupported tmpfs option".into()),
    }
    Ok(())
}

fn mount(flag: &str, value: &str) -> Result<Mount, String> {
    if flag == "tmpfs" {
        let (target, flags) = value.split_once(':').unwrap_or((value, ""));
        let mut mount = Mount {
            kind: "tmpfs".into(),
            target: target.into(),
            ..Default::default()
        };
        if !flags.is_empty() {
            for (key, value) in fields(flags)? {
                tmpfs_option(&mut mount, key, value)?
            }
        }
        return Ok(mount);
    }
    let mut opts = fields(value)?;
    for key in ["ro", "volume-nocopy"] {
        if opts.get(key).is_some_and(|value| !value.is_empty()) {
            return Err("Unexpected value on boolean mount option".into());
        }
    }
    let mut mount = Mount {
        kind: opts.remove("type").ok_or("Missing mount type")?.into(),
        target: opts.remove("target").ok_or("Missing mount target")?.into(),
        read_only: opts.remove("ro") == Some(""),
        ..Default::default()
    };
    match mount.kind.as_str() {
        "bind" | "volume" => {
            mount.source = opts.remove("source").ok_or("Missing mount source")?.into();
            if mount.kind == "volume" {
                mount.nocopy = opts.remove("volume-nocopy") == Some("");
                if !identifier(&mount.source) {
                    return Err("Unsafe volume name".into());
                }
            }
            if !opts.is_empty() {
                return Err("Unknown mount option".into());
            }
        }
        "tmpfs" => {
            for (key, value) in opts {
                tmpfs_option(
                    &mut mount,
                    key.strip_prefix("tmpfs-").ok_or("Invalid tmpfs option")?,
                    value,
                )?;
            }
        }
        _ => return Err("Unknown mount type".into()),
    }
    Ok(mount)
}

fn check_targets(spec: &Spec) -> Result<(), String> {
    let mut seen = Vec::<(&Path, bool)>::new();
    for (target, tmpfs) in spec
        .mounts
        .iter()
        .map(|m| (m.target.as_str(), m.kind == "tmpfs"))
        .chain(spec.secrets.iter().map(|s| (s.target.as_str(), false)))
    {
        let path = Path::new(target);
        if !path.is_absolute()
            || target[1..].split('/').any(|s| matches!(s, "" | "." | ".."))
            || [
                "/proc",
                "/sys",
                "/dev",
                "/etc/hostname",
                "/etc/hosts",
                "/etc/resolv.conf",
            ]
            .iter()
            .any(|reserved| path.starts_with(reserved) || Path::new(reserved).starts_with(path))
        {
            return Err("Unsafe or reserved container mount target".into());
        }
        // A subsequent bind below a writable volume could otherwise create
        // directories or files in another application's persistent data.
        if seen.iter().any(|&(other, is_tmpfs)| {
            path == other
                || (!is_tmpfs && path.starts_with(other))
                || (!tmpfs && other.starts_with(path))
        }) {
            return Err("Overlapping container mount targets".into());
        }
        seen.push((path, tmpfs));
    }
    Ok(())
}

fn network(value: &str) -> Result<Network, String> {
    let (name, flags) = value.split_once(':').unwrap_or((value, ""));
    if !identifier(name) {
        return Err("Invalid network name".into());
    }
    let mut net = Network {
        name: name.into(),
        dns: !name.starts_with("tako-app-"),
        ..Default::default()
    };
    if !flags.is_empty() {
        for option in flags.split(',') {
            match option.split_once('=') {
                Some(("alias", alias)) if identifier(alias) => net.aliases.push(alias.into()),
                Some(("internal", "true")) => net.internal = true,
                Some(("ipv6", "true")) => net.ipv6 = true,
                _ => return Err("Invalid network option".into()),
            }
        }
    }
    Ok(net)
}

fn port(value: &str) -> Result<PublishedPort, String> {
    let (host, target) = value
        .strip_prefix("127.0.0.1:")
        .and_then(|s| s.strip_suffix("/tcp"))
        .and_then(|s| s.split_once(':'))
        .ok_or("Only loopback TCP ports can be published")?;
    let number = |v: &str| {
        v.parse::<u16>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or("Invalid published port")
    };
    Ok(PublishedPort {
        host: if host.is_empty() { 0 } else { number(host)? },
        target: number(target)?,
    })
}

pub fn parse(args: &[String], env: &[(String, String)]) -> Result<Spec, String> {
    let split = args
        .iter()
        .position(|v| v == "--")
        .ok_or("Missing OCI image delimiter")?;
    let (image, command) = args[split + 1..].split_first().ok_or("Missing OCI image")?;
    if image.is_empty() || args.iter().any(|s| s.contains('\0')) {
        return Err("Invalid runtime arguments".into());
    }
    let mut spec = Spec {
        image: image.clone(),
        command: command.to_vec(),
        ..Default::default()
    };
    let mut values = BTreeMap::new();
    for (key, value) in env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            return Err("Invalid environment".into());
        }
        let duplicate = if let Some(name) = key.strip_prefix("__TAKO_OCI_SECRET_") {
            values.insert(name.into(), value.clone())
        } else {
            spec.env.insert(key.clone(), value.clone())
        };
        if duplicate.is_some() {
            return Err("Duplicate environment variable".into());
        }
    }
    for arg in &args[..split] {
        let Some(option) = arg.strip_prefix("--") else {
            return Err("Invalid runtime flag".into());
        };
        let (key, value) = match option.split_once('=') {
            Some(pair) => pair,
            None if matches!(option, "read-only" | "no-healthcheck") => (option, "true"),
            None => return Err("Missing runtime option value".into()),
        };
        match key {
            "read-only" | "no-healthcheck" if value == "true" => {}
            "pull" if value == "never" => continue,
            "image-volume" if value == "ignore" => continue,
            "http-proxy" if value == "false" => continue,
            "security-opt" if value == "no-new-privileges" => continue,
            "tako-prepared" | "tako-install-cache" if crate::valid_id(value) => {}
            "group-add" if value == "keep-groups" => {}
            "name" if identifier(value) && spec.name.is_empty() => {
                spec.name = value.to_owned();
                continue;
            }
            "label" => {
                let (k, v) = value.split_once('=').ok_or("Invalid runtime label")?;
                if spec.labels.insert(k.into(), v.into()).is_some() {
                    return Err("Duplicate runtime label".into());
                }
                continue;
            }
            "network" => {
                spec.network.networks.push(network(value)?);
                continue;
            }
            "publish" => {
                spec.network.ports.push(port(value)?);
                continue;
            }
            "dns" => {
                spec.network.dns.push(value.into());
                continue;
            }
            "dns-option" => {
                spec.network.dns_options.push(value.into());
                continue;
            }
            "dns-search" => {
                spec.network.dns_search.push(value.into());
                continue;
            }
            "add-host" => {
                spec.network.extra_hosts.push(value.into());
                continue;
            }
            "hostname" if identifier(value) => spec.network.hostname = Some(value.to_owned()),
            "secret" => {
                spec.secrets.push(secret(value, &mut values)?);
                continue;
            }
            "mount" | "tmpfs" => {
                spec.mounts.push(mount(key, value)?);
                continue;
            }
            "cap-drop" if identifier(value) => {
                spec.cap_drop.push(super::process::drop_capability(value)?);
                continue;
            }
            "entrypoint" if spec.entrypoint.is_none() => {
                spec.entrypoint =
                    Some(serde_json::from_str(value).map_err(|_| "Invalid entrypoint")?);
                continue;
            }
            "user"
            | "umask"
            | "workdir"
            | "cpus"
            | "memory"
            | "memory-swap"
            | "pids-limit"
            | "ulimit"
            | "log-driver"
            | "log-opt"
            | "restart"
            | "stop-signal"
            | "stop-timeout"
            | "cpuset-cpus"
            | "cpu-period"
            | "cpu-quota"
            | "cpu-shares"
            | "memory-reservation"
            | "shm-size"
            | "oom-score-adj"
            | "health-cmd"
            | "health-interval"
            | "health-timeout"
            | "health-retries"
            | "health-start-period" => {}
            _ => return Err(format!("Unsupported or unsafe OCI service flag --{key}")),
        }
        if let Some(old) = spec.options.insert(key.into(), value.into())
            && old != value
        {
            return Err(format!("Conflicting --{key} values"));
        }
    }
    if spec.name.is_empty() {
        return Err("Missing task name".into());
    }
    if !values.is_empty() {
        return Err("Unreferenced secret payload".into());
    }
    for network in &mut spec.network.networks {
        if let Some(suffix) = network.name.strip_prefix("tako-svc-") {
            let id = spec
                .labels
                .get("sh.tako.network")
                .ok_or("Missing native network ID")?;
            crate::network::native_gateway(id)?;
            if suffix != &id[..12] {
                return Err("Native network ID mismatch".into());
            }
            network.native_id = Some(id.clone());
            network.internal = true;
            network.dns = false;
        }
    }
    if spec.option("group-add").is_some() && !spec.mounts.iter().any(|m| m.kind == "bind") {
        return Err("Supplementary groups require managed data".into());
    }
    for volume in spec.mounts.iter().filter(|m| m.kind == "volume") {
        let project = spec
            .labels
            .get("sh.tako.compose.project")
            .ok_or("Missing volume project")?;
        if !identifier(project)
            || !volume
                .source
                .strip_prefix(&format!("{project}_"))
                .is_some_and(identifier)
        {
            return Err("Named volume is outside the service project".into());
        }
    }
    if spec.option("tako-install-cache").is_some()
        && (spec.option("tako-prepared").is_some()
            || !spec.mounts.is_empty()
            || !spec.secrets.is_empty()
            || !spec.network.networks.is_empty()
            || !spec.network.ports.is_empty())
    {
        return Err("An installer can only mount its download cache".into());
    }
    check_targets(&spec)?;
    limits::resources(&spec)?;
    Ok(spec)
}
