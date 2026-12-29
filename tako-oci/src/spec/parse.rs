use super::{Mount, Secret, Spec, limits};
use crate::network::{Network, PublishedPort};
use crate::service;
use std::{collections::HashSet, path::Path};

// Three fixed resolver/hosts/hostname bind mounts are added before these
// user mounts and secrets, and the native runtime rejects more than 1024.
pub(super) const MAX_MOUNTS: usize = 1021;
pub(super) const MAX_PORTS: usize = 1024;

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with(['-', '.'])
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

pub(super) fn octal(v: &str, max: u32) -> Result<u32, String> {
    u32::from_str_radix(v, 8)
        .ok()
        .filter(|n| *n <= max)
        .ok_or_else(|| "Invalid octal mode".into())
}

fn check_targets(spec: &Spec) -> Result<(), String> {
    let mut targets = Vec::with_capacity(spec.mounts.len() + spec.secrets.len());
    for (target, tmpfs) in spec
        .mounts
        .iter()
        .map(|m| (m.target.as_str(), m.kind == "tmpfs"))
        .chain(spec.secrets.iter().map(|s| (s.target.as_str(), false)))
    {
        let path = Path::new(target);
        if target.contains('\0')
            || !path.is_absolute()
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
        let parts = target[1..].split('/').collect::<Vec<_>>();
        targets.push((parts, tmpfs));
    }
    // Component-wise sorting puts every ancestor immediately before its
    // descendants. Track the active ancestor chain instead of comparing all
    // target pairs, which would be quadratic in attacker-controlled counts.
    targets.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ancestors: Vec<(Vec<&str>, bool)> = Vec::new();
    let mut non_tmpfs_ancestors = 0usize;
    for (parts, tmpfs) in targets {
        while let Some((prefix, _)) = ancestors.last() {
            let is_ancestor = prefix.len() <= parts.len()
                && prefix
                    .iter()
                    .zip(parts.iter())
                    .all(|(left, right)| left == right);
            if is_ancestor {
                break;
            }
            let (_, was_tmpfs) = ancestors.pop().unwrap();
            if !was_tmpfs {
                non_tmpfs_ancestors -= 1;
            }
        }
        if let Some((prefix, _)) = ancestors.last()
            && prefix.len() == parts.len()
        {
            return Err("Overlapping container mount targets".into());
        }
        // A subsequent bind below a writable volume could otherwise create
        // directories or files in another application's persistent data.
        // Only a tmpfs ancestor may contain a nested mount target.
        if non_tmpfs_ancestors > 0 {
            return Err("Overlapping container mount targets".into());
        }
        if !tmpfs {
            non_tmpfs_ancestors += 1;
        }
        ancestors.push((parts, tmpfs));
    }
    Ok(())
}

impl TryFrom<service::Mount> for Mount {
    type Error = String;

    fn try_from(request: service::Mount) -> Result<Self, String> {
        Ok(match request {
            service::Mount::Bind {
                source,
                target,
                read_only,
            } => {
                // The actual source is also opened under the managed root
                // without following symlinks when constructing the bundle.
                if !Path::new(&source).is_absolute()
                    || source.chars().any(|c| c == ',' || c.is_control())
                {
                    return Err("Invalid bind source".into());
                }
                Self {
                    kind: "bind".into(),
                    source,
                    target,
                    read_only,
                    ..Default::default()
                }
            }
            service::Mount::Volume {
                source,
                target,
                read_only,
                nocopy,
            } => {
                if !identifier(&source) {
                    return Err("Unsafe volume name".into());
                }
                Self {
                    kind: "volume".into(),
                    source,
                    target,
                    read_only,
                    nocopy,
                    ..Default::default()
                }
            }
            service::Mount::Tmpfs {
                target,
                read_only,
                size,
                mode,
                noexec,
                uid,
                gid,
            } => {
                let mut tmpfs = Vec::new();
                if noexec {
                    tmpfs.push("noexec".into());
                }
                if let Some(mode) = mode {
                    if mode > 0o1777 {
                        return Err("Invalid tmpfs mode".into());
                    }
                    tmpfs.push(format!("mode={mode:o}"));
                }
                if let Some(size) = size {
                    tmpfs.push(format!("size={}", limits::bytes(&size)?));
                }
                for (key, owner) in [("uid", uid), ("gid", gid)] {
                    if let Some(id) = owner {
                        tmpfs.push(format!("{key}={id}"));
                    }
                }
                Self {
                    kind: "tmpfs".into(),
                    target,
                    read_only,
                    tmpfs,
                    ..Default::default()
                }
            }
        })
    }
}

// Keep the on-disk spec independent of the create message. Only this
// conversion can set runtime options and derived network/group privileges.
impl TryFrom<service::Service> for Spec {
    type Error = String;

    fn try_from(service: service::Service) -> Result<Self, String> {
        if service.mounts.len() > MAX_MOUNTS
            || service.secrets.len() > MAX_MOUNTS
            || service.mounts.len() + service.secrets.len() > MAX_MOUNTS
        {
            return Err("Too many container mounts".into());
        }
        if service.ports.len() > MAX_PORTS {
            return Err("Too many published ports".into());
        }
        let name = service
            .name
            .filter(|n| identifier(n))
            .ok_or("Missing or invalid task name")?;
        if service.image.is_empty()
            || service.image.contains('\0')
            || service
                .program
                .entrypoint
                .iter()
                .flatten()
                .chain(&service.program.command)
                .any(|s| s.contains('\0'))
        {
            return Err("Invalid runtime program".into());
        }
        let mut spec = Spec {
            name,
            image: service.image,
            entrypoint: service.program.entrypoint,
            command: service.program.command,
            mounts: service
                .mounts
                .into_iter()
                .map(Mount::try_from)
                .collect::<Result<_, _>>()?,
            ..Default::default()
        };
        for (index, secret) in service.secrets.into_iter().enumerate() {
            // -1 means "leave unchanged" to fchown.
            if secret.uid == u32::MAX
                || secret.gid == u32::MAX
                || secret.mode > 0o777
                || secret.value.contains('\0')
            {
                return Err("Invalid secret mount".into());
            }
            // Existing task records require a name, including on rollback.
            // The payload travels with the mount, never via an env lookup.
            spec.secrets.push(Secret {
                name: format!("resource{index}"),
                target: secret.target,
                uid: secret.uid,
                gid: secret.gid,
                mode: secret.mode,
                value: secret.value,
            });
        }
        for (key, value) in service.env {
            if key.is_empty()
                || key.contains(['=', '\0'])
                || value.contains('\0')
                || spec.env.insert(key, value).is_some()
            {
                return Err("Invalid or duplicate environment variable".into());
            }
        }
        for (key, value) in service.labels {
            if key.is_empty()
                || key.contains(['=', '\0'])
                || value.contains('\0')
                || spec.labels.insert(key, value).is_some()
            {
                return Err("Invalid or duplicate runtime label".into());
            }
        }
        if let Some(ip) = service.peer_address
            && (!ip.is_unique_local()
                || spec.labels.get("sh.tako.kind").map(String::as_str) != Some("system")
                || service.ports.is_empty()
                || !service.ports.iter().all(|p| {
                    matches!(
                        (
                            spec.labels.get("sh.tako.service").map(String::as_str),
                            p.host,
                            p.target
                        ),
                        (Some("broker"), Some(9852), 9852)
                            | (Some("broker"), Some(9853), 9853)
                            | (Some("etcd"), Some(9854), 2379)
                            | (Some("etcd"), Some(9855), 2380)
                            | (Some("postgres"), Some(9856), 5432)
                            | (Some("postgres"), Some(9857), 8008)
                    )
                }))
        {
            return Err("Invalid private system listener".into());
        }
        let mut host_ports = HashSet::new();
        for port in service.ports {
            if port.host == Some(0)
                || port.target == 0
                || port.host.is_some_and(|host| !host_ports.insert(host))
            {
                return Err("Invalid or duplicate published port".into());
            }
            spec.network.ports.push(PublishedPort {
                peer_address: service.peer_address,
                host: port.host.unwrap_or(0),
                target: port.target,
            });
        }
        if service.hostname.as_ref().is_some_and(|s| !identifier(s))
            || service
                .dns
                .iter()
                .chain(&service.dns_search)
                .chain(&service.dns_options)
                .chain(&service.extra_hosts)
                .any(|s| s.contains('\0'))
        {
            return Err("Invalid network settings".into());
        }
        spec.network.disabled = service.network_disabled;
        spec.network.hostname = service.hostname;
        spec.network.dns = service.dns;
        spec.network.dns_search = service.dns_search;
        spec.network.dns_options = service.dns_options;
        spec.network.extra_hosts = service.extra_hosts;
        for n in service.networks {
            if !identifier(&n.name) || !n.aliases.iter().all(|s| identifier(s)) {
                return Err("Invalid network name or alias".into());
            }
            let mut network = Network {
                dns: !n.name.starts_with("tako-app-"),
                name: n.name,
                aliases: n.aliases,
                internal: n.internal,
                ipv6: n.ipv6,
                native_id: None,
            };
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

            spec.network.networks.push(network);
        }
        for cap in service.cap_drop {
            if !identifier(&cap) {
                return Err("Invalid capability".into());
            }
            spec.cap_drop.push(super::process::drop_capability(&cap)?);
        }
        let limits = service.limits;
        if let Some(installation) = service.installation {
            let (option, key) = match installation {
                service::Installation::Install { cache } => {
                    if !service.job
                        || !spec.mounts.is_empty()
                        || !spec.secrets.is_empty()
                        || !spec.network.networks.is_empty()
                        || !spec.network.ports.is_empty()
                    {
                        return Err(
                            "An installer must be a one-shot job with only its download cache"
                                .into(),
                        );
                    }
                    ("tako-install-cache", cache)
                }
                service::Installation::Prepared { key } => ("tako-prepared", key),
            };
            if !crate::valid_id(&key) {
                return Err("Invalid installation key".into());
            }
            spec.options.insert(option.into(), key);
        }
        let health = service.health;
        // Check launch settings while Compose can still reject the whole plan
        // before stopping any of its current services.
        if service.umask.is_some_and(|v| v > 0o777)
            || service
                .log_bytes
                .is_some_and(|n| n == 0 || n > i64::MAX as u64)
        {
            return Err("Invalid umask or log size".into());
        }
        if let Some(signal) = &service.stop_signal {
            crate::task::stop_signal(signal).map_err(|e| e.to_string())?;
        }
        if service
            .workdir
            .as_ref()
            .is_some_and(|dir| !dir.is_empty() && !dir.starts_with('/'))
        {
            return Err("Invalid container working directory".into());
        }
        if let Some(size) = &limits.shm_size {
            limits::bytes(size)?;
        }
        if let Some(command) = &health.command
            && (command.is_empty() || command.iter().any(|v| v.contains('\0')))
        {
            return Err("Invalid health command".into());
        }
        for (key, value) in [
            ("user", service.user),
            ("workdir", service.workdir),
            ("umask", service.umask.map(|v| format!("{v:04o}"))),
            ("cpus", limits.cpus),
            ("memory", limits.memory),
            ("memory-swap", limits.swap),
            ("pids-limit", limits.pids),
            ("ulimit", limits.nofile.map(|n| format!("nofile={n}:{n}"))),
            ("cpuset-cpus", limits.cpuset),
            ("cpu-period", limits.cpu_period),
            ("cpu-quota", limits.cpu_quota),
            ("cpu-shares", limits.cpu_shares),
            ("memory-reservation", limits.memory_reservation),
            ("shm-size", limits.shm_size),
            ("oom-score-adj", limits.oom_score_adj),
            ("restart", service.restart),
            ("stop-signal", service.stop_signal),
            ("stop-timeout", service.stop_timeout.map(|s| s.to_string())),
            (
                "log-opt",
                service.log_bytes.map(|n| format!("max-size={n}")),
            ),
            ("log-driver", service.disable_logs.then(|| "none".into())),
            ("read-only", service.read_only.then(|| "true".into())),
            (
                "group-add",
                spec.mounts
                    .iter()
                    .any(|m| m.kind == "bind")
                    .then(|| "keep-groups".into()),
            ),
            ("no-healthcheck", health.disabled.then(|| "true".into())),
            (
                "health-cmd",
                health
                    .command
                    .map(|v| serde_json::to_string(&v).expect("string array")),
            ),
            ("health-interval", health.interval),
            ("health-timeout", health.timeout),
            ("health-start-period", health.start_period),
            ("health-retries", health.retries),
        ] {
            if let Some(value) = value {
                if value.contains('\0') {
                    return Err("Invalid runtime setting".into());
                }
                spec.options.insert(key.into(), value);
            }
        }
        let reserved =
            |name: &str| name.starts_with("tako-pg-") || name.starts_with("tako-broker-");
        for volume in spec.mounts.iter().filter(|m| m.kind == "volume") {
            let project = if spec
                .labels
                .get("sh.tako.kind")
                .is_some_and(|kind| kind == "system")
            {
                spec.labels
                    .get("sh.tako.system.instance")
                    .filter(|name| reserved(name))
            } else {
                spec.labels
                    .get("sh.tako.compose.project")
                    .filter(|name| !reserved(name))
            }
            .ok_or("Missing or reserved volume project")?;
            if !identifier(project)
                || !volume
                    .source
                    .strip_prefix(&format!("{project}_"))
                    .is_some_and(identifier)
            {
                return Err("Named volume is outside the service project".into());
            }
        }
        check_targets(&spec)?;
        limits::oom_score(&spec)?;
        limits::resources(&spec)?;
        Ok(spec)
    }
}
