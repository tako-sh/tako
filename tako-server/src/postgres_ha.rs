//! The opt-in Patroni profile uses the same private OCI API as the single writer.
//! This code runs in a one-shot service-account command, never a host daemon.
use roka_oci::{
    client,
    service::{Mount, Network, PublishedPort, Secret, Service},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{error::Error, fs, net::Ipv6Addr, path::Path, time::Duration};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const PG: &str = include_str!("../../tako-db/postgres.image");
const ETCD: &str = include_str!("../../tako-db/etcd.image");
const ROUTER: &str = include_str!("../../tako-db/haproxy.image");
const GRACE: u64 = 90;
const WRITER: &str =
    "SELECT NOT pg_is_in_recovery() AND NOT current_setting('transaction_read_only')::boolean";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    scope: String,
    node: usize,
    hosts: [Ipv6Addr; 3],
}

impl Node {
    fn validate(&self) -> Result<()> {
        if !(1..=3).contains(&self.node)
            || self.scope.len() != 24
            || !self.scope.bytes().all(|c| c.is_ascii_hexdigit())
            || self
                .hosts
                .iter()
                .enumerate()
                .any(|(i, ip)| !ip.is_unique_local() || self.hosts[..i].contains(ip))
        {
            return Err("Expected a three-server WireGuard deployment".into());
        }
        Ok(())
    }

    fn task(&self, dir: &Path, role: &str, bootstrap: bool) -> Result<Service> {
        self.validate()?;
        let instance = format!("tako-pg-{}-{}", self.scope, self.node);
        let name = format!("{instance}-{role}");
        let (image, memory, ports): (&str, &str, &[u16]) = match role {
            "etcd" => (ETCD, "512m", &[9854, 9855]),
            "postgres" => (PG, "2g", &[9856, 9857]),
            "postgres_router" => (ROUTER, "128m", &[15432]),
            "postgres_recovery" => (PG, "2g", &[]),
            _ => return Err("Unknown system role".into()),
        };
        let image = image.trim();
        let mut task = Service::new(image, Some(&name));
        task.volume_project = Some(instance.clone());
        task.labels.extend([
            ("sh.tako.managed".into(), "true".into()),
            ("sh.tako.kind".into(), "system".into()),
            ("sh.tako.system.instance".into(), instance.clone()),
            ("sh.tako.service".into(), role.into()),
            ("sh.tako.version".into(), image.into()),
        ]);
        task.networks.push(Network {
            ipv6: true,
            ..Network::named(instance.clone())
        });
        task.user = Some("999:999".into());
        task.cap_drop.push("ALL".into());
        task.umask = Some(0o077);
        task.limits.memory = Some(memory.into());
        task.limits.pids = Some("256".into());
        task.stop_signal = Some("SIGTERM".into());
        task.stop_timeout = Some(GRACE);
        if role != "postgres_recovery" && !(role == "postgres" && bootstrap) {
            task.restart = Some("unless-stopped".into());
        }
        task.ports = ports
            .iter()
            .map(|&port| PublishedPort {
                host: Some(port),
                target: port,
            })
            .collect();
        let ip = self.hosts[self.node - 1];
        if matches!(role, "postgres" | "etcd") {
            task.peer_address = Some(ip);
        }
        task.env = vec![
            ("NO_PROXY".into(), "*".into()),
            ("no_proxy".into(), "*".into()),
        ];
        let secret = |source: &str, target: &str| -> Result<Secret> {
            let path = dir.join(source);
            let info = path.symlink_metadata()?;
            if !info.is_file() || info.len() > 65536 {
                return Err("Invalid HA configuration file".into());
            }
            Ok(Secret {
                target: target.into(),
                value: fs::read_to_string(path)?,
                uid: 999,
                gid: 999,
                mode: 0o400,
            })
        };
        let volume = |suffix: &str, target: &str| Mount::Volume {
            source: format!("{instance}_{suffix}"),
            target: target.into(),
            read_only: false,
            nocopy: false,
        };
        let health: &[&str] = match role {
            "etcd" => {
                task.mounts.push(volume("consensus", "/tmp"));
                for file in ["ca.crt", "node.crt", "node.key"] {
                    task.secrets
                        .push(secret(&format!("etcd/{file}"), &format!("/tls/{file}"))?);
                }
                let peers = self
                    .hosts
                    .iter()
                    .enumerate()
                    .map(|(i, host)| format!("etcd{}=https://[{host}]:9855", i + 1))
                    .collect::<Vec<_>>()
                    .join(",");
                for (key, value) in [
                    ("NAME", format!("etcd{}", self.node)),
                    ("DATA_DIR", "/tmp/data".into()),
                    ("INITIAL_CLUSTER", peers),
                    ("INITIAL_CLUSTER_TOKEN", self.scope.clone()),
                    (
                        "INITIAL_CLUSTER_STATE",
                        if bootstrap { "new" } else { "existing" }.into(),
                    ),
                    ("LISTEN_CLIENT_URLS", "https://0.0.0.0:9854".into()),
                    ("ADVERTISE_CLIENT_URLS", format!("https://[{ip}]:9854")),
                    ("LISTEN_PEER_URLS", "https://0.0.0.0:9855".into()),
                    (
                        "INITIAL_ADVERTISE_PEER_URLS",
                        format!("https://[{ip}]:9855"),
                    ),
                    ("AUTO_COMPACTION_RETENTION", "1h".into()),
                    ("LOG_LEVEL", "warn".into()),
                ] {
                    task.env.push((format!("ETCD_{key}"), value));
                }
                for prefix in ["ETCD_", "ETCD_PEER_"] {
                    for (key, value) in [
                        ("TRUSTED_CA_FILE", "/tls/ca.crt"),
                        ("CERT_FILE", "/tls/node.crt"),
                        ("KEY_FILE", "/tls/node.key"),
                        ("CLIENT_CERT_AUTH", "true"),
                    ] {
                        task.env.push((format!("{prefix}{key}"), value.into()));
                    }
                }
                &[
                    "/usr/local/bin/etcdctl",
                    "--endpoints=https://127.0.0.1:9854",
                    "--cacert=/tls/ca.crt",
                    "--cert=/tls/node.crt",
                    "--key=/tls/node.key",
                    "endpoint",
                    "health",
                ]
            }
            "postgres_router" => {
                for file in ["ca.crt", "client.pem", "haproxy.cfg"] {
                    task.secrets.push(secret(
                        &format!("router/{file}"),
                        &format!("/usr/local/etc/haproxy/{file}"),
                    )?);
                }
                task.read_only = true;
                &["haproxy", "-c", "-f", "/usr/local/etc/haproxy/haproxy.cfg"]
            }
            _ => {
                let recovery = role == "postgres_recovery";
                task.mounts.push(volume(
                    if recovery { "restore" } else { "data" },
                    "/var/lib/postgresql",
                ));
                task.limits.shm_size = Some("256m".into());
                task.secrets.push(secret(
                    "postgres/pgbackrest.conf",
                    "/etc/pgbackrest/pgbackrest.conf",
                )?);
                for file in ["ca.crt", "node.crt", "node.key"] {
                    task.secrets.push(secret(
                        &format!("postgres/{file}"),
                        &format!("/etc/patroni/{file}"),
                    )?);
                }
                if recovery {
                    task.secrets.push(secret("restore.sh", "/run/restore.sh")?);
                    task.program.entrypoint = Some(strings(&[
                        "/usr/bin/tini",
                        "--",
                        "/bin/sh",
                        "/run/restore.sh",
                    ]));
                    task.stop_signal = Some("SIGINT".into());
                    task.env.push(("PGPORT".into(), "9856".into()));
                } else {
                    if bootstrap && self.node != 1 {
                        return Err("Only node 1 can bootstrap PostgreSQL".into());
                    }
                    let config = if bootstrap {
                        "postgres/bootstrap.yml"
                    } else {
                        "postgres/patroni.yml"
                    };
                    task.secrets
                        .push(secret(config, "/etc/patroni/patroni.yml")?);
                    task.program.command = vec!["/etc/patroni/patroni.yml".into()];
                }
                if recovery {
                    &["pg_isready", "-q", "-U", "postgres"]
                } else {
                    // pg_isready also succeeds during the temporary bootstrap
                    // postmaster, before Patroni installs the replication role.
                    &[
                        "/bin/sh",
                        "-ec",
                        r#"psql -p 9856 -XAtqw -c "SELECT pg_is_in_recovery() OR current_setting('synchronous_standby_names') <> '' FROM pg_roles WHERE rolname = 'replicator' AND rolcanlogin AND rolreplication" | grep -qx t"#,
                    ]
                }
            }
        };
        task.health.command = Some(strings(health));
        task.health.interval = Some("5s".into());
        task.health.timeout = Some("3s".into());
        task.health.retries = Some("6".into());
        Ok(task)
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

async fn find(task: &Service) -> Result<Option<String>> {
    let labels = task
        .labels
        .iter()
        .filter(|(k, _)| k != "sh.tako.version")
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>();
    let list = client::list(&labels).await?;
    match &list[..] {
        [] => Ok(None),
        [item] => Ok(Some(item["id"].as_str().ok_or("Missing task ID")?.into())),
        _ => Err("Multiple containers own this role. Check the network before proceeding".into()),
    }
}

// Reuse a live task only when the entire profile matches. Changes are
// explicit, so a health check or a backup cannot trigger a restart.
async fn start(mut task: Service, fresh: bool) -> Result<String> {
    let revision = hex::encode(Sha256::digest(serde_json::to_vec(&task)?));
    let key = "sh.tako.postgres.revision";
    let id = if let Some(id) = find(&task).await? {
        if fresh {
            return Err("The system service already exists".into());
        }
        let old = client::inspect(&id).await?;
        if old["labels"][key] != revision {
            return Err(
                "Profile changed. Replace this member explicitly during maintenance".into(),
            );
        }
        if old["running"] == true {
            return Ok(id);
        }
        id
    } else {
        if client::inspect_image(&task.image).await.is_err() {
            let id = client::pull(&task.image, None).await?;
            client::image_tag(&id, &task.image).await?;
        }
        task.labels.push((key.into(), revision));
        client::create(task).await?
    };
    client::start(&id).await?;
    Ok(id)
}

async fn ready(id: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(150);
    while Instant::now() < deadline {
        let info = client::inspect(id).await?;
        if info["running"] == true && info["health"] == "healthy" {
            return Ok(());
        }
        if info["state"] == "exited" {
            break;
        }
        sleep(Duration::from_secs(1)).await;
    }
    Err(format!("System task {id} failed readiness. Inspect its logs before continuing").into())
}

async fn exec(id: &str, args: &[&str]) -> Result<String> {
    let result = timeout(
        Duration::from_secs(15),
        client::exec(id, &strings(args), vec![]),
    )
    .await??;
    if result["exit_code"] != 0 {
        return Err(format!("{} failed. Check system task {id}", args[0]).into());
    }
    Ok(result["stdout"].as_str().unwrap_or_default().trim().into())
}

async fn pgbackrest(id: &str, args: &[&str], deadline: Duration) -> Result<()> {
    let status = timeout(
        deadline,
        Command::new("/usr/local/bin/roka")
            .args(["exec", "--stream", id, "pgbackrest", "--stanza=tako"])
            .args(args)
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    if !status.success() {
        return Err(format!("pgbackrest failed in system task {id}: {status}").into());
    }
    Ok(())
}

pub(super) async fn run(args: &[String]) -> Result<()> {
    let dir = Path::new(".");
    let node: Node = serde_json::from_slice(&fs::read("node.json")?)?;
    node.validate()?;
    let command = args
        .first()
        .ok_or("Expected a PostgreSQL profile operation")?
        .as_str();
    let load = |role: &str, boot: bool| node.task(dir, role, boot);
    let lock = fs::File::open(dir)?;
    lock.try_lock()
        .map_err(|_| "Another profile operation is active")?;
    if let [_, backup, target] = args
        && command == "recover"
    {
        let mut task = load("postgres_recovery", false)?;
        task.env.extend([
            ("BACKUP".into(), backup.clone()),
            ("TARGET".into(), target.clone()),
        ]);
        println!("{}", start(task, true).await?);
        return Ok(());
    }
    if args.len() != 1 {
        return Err("Invalid profile arguments".into());
    }
    let etcd = load("etcd", true)?;
    if command == "init" {
        // Never wait for quorum while the operator is still creating peers.
        println!("{}", start(etcd, true).await?);
        return Ok(());
    }
    let id = match find(&etcd).await? {
        Some(id) => id,
        None if command == "start" => start(load("etcd", false)?, false).await?,
        None => return Err("Missing etcd member".into()),
    };
    ready(&id).await?;
    if matches!(command, "seed" | "start") {
        if command == "seed" {
            let id = start(load("postgres", true)?, true).await?;
            ready(&id).await?;
            pgbackrest(&id, &["stanza-create"], Duration::from_secs(300)).await?;
            client::stop(&id, GRACE).await?;
            client::remove(&id).await?;
        }
        let id = start(load("postgres", false)?, false).await?;
        ready(&id).await?;
        let router = start(load("postgres_router", false)?, false).await?;
        ready(&router).await?;
        return Ok(());
    }
    let pg = find(&load("postgres", false)?)
        .await?
        .ok_or("Missing PostgreSQL member")?;
    let writer = exec(
        &pg,
        &[
            "psql",
            "-p",
            "9856",
            "-XAtqw",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            WRITER,
        ],
    )
    .await?;
    match command {
        "check" => {
            println!(
                "{}",
                exec(
                    &pg,
                    &["patronictl", "-c", "/etc/patroni/patroni.yml", "list"]
                )
                .await?
            );
            let router = find(&load("postgres_router", false)?)
                .await?
                .ok_or("Missing writer router")?;
            ready(&router).await?;
            if writer == "t" {
                pgbackrest(&pg, &["check"], Duration::from_secs(300)).await?;
            }
        }
        "full" | "incr" => match writer.as_str() {
            "t" => {
                // Leave room for runtime cleanup inside the six-hour systemd deadline.
                pgbackrest(
                    &pg,
                    &[&format!("--type={command}"), "backup"],
                    Duration::from_secs(6 * 3600 - 120),
                )
                .await?;
            }
            "f" => (),
            _ => return Err("Cannot establish PostgreSQL role".into()),
        },
        _ => {
            return Err(
                "Expected init, seed, start, check, full, incr or recover BACKUP TIMESTAMP".into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use roka_oci::spec::Spec;
    fn node() -> Node {
        Node {
            scope: "a".repeat(24),
            node: 1,
            hosts: ["fd00::1", "fd00::2", "fd00::3"].map(|s| s.parse().unwrap()),
        }
    }

    #[test]
    fn refuses_ambiguous_or_public_membership() {
        let mut n = node();
        n.hosts[1] = n.hosts[2];
        assert!(n.validate().is_err());
        n.hosts[1] = "2001:db8::1".parse().unwrap();
        assert!(n.validate().is_err());
        n.node = 0;
        assert!(n.validate().is_err());
    }

    #[test]
    fn independent_profiles_use_private_pinned_services_without_host_mounts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for folder in ["etcd", "postgres", "router"] {
            fs::create_dir(dir.join(folder)).unwrap();
            for file in [
                "ca.crt",
                "node.crt",
                "node.key",
                "client.pem",
                "haproxy.cfg",
                "patroni.yml",
                "bootstrap.yml",
                "pgbackrest.conf",
            ] {
                fs::write(dir.join(folder).join(file), "fixture-secret").unwrap();
            }
        }
        fs::write(dir.join("restore.sh"), "fixture-secret").unwrap();
        let mut n = node();
        let mut volumes = std::collections::BTreeSet::new();
        for role in ["etcd", "postgres", "postgres_router", "postgres_recovery"] {
            let task = n.task(dir, role, false).unwrap();
            assert!(task.image.contains("@sha256:"));
            assert_eq!(task.stop_timeout, Some(90));
            assert_eq!(task.user.as_deref(), Some("999:999"));
            assert!(task.health.command.is_some() && task.limits.memory.is_some());
            assert_eq!(
                task.peer_address.is_some(),
                matches!(role, "postgres" | "etcd")
            );
            assert!(!task.program.command.join(" ").contains("fixture-secret"));
            assert!(task.secrets.iter().all(|s| s.mode == 0o400 && s.uid == 999));
            for mount in &task.mounts {
                let Mount::Volume { source, .. } = mount else {
                    panic!("expected a named volume")
                };
                assert!(volumes.insert(source.clone()));
            }
            if role == "postgres_recovery" {
                assert!(task.ports.is_empty() && task.restart.is_none());
            }
            if role == "postgres_router" {
                assert_eq!(task.ports[0].host, Some(15432));
            }
            if task.peer_address.is_some() {
                assert!(task.ports.iter().all(|port| port.host == Some(port.target)));
            }
            Spec::try_from(Service {
                peer_address: None,
                ..task
            })
            .unwrap();
        }
        assert_eq!(volumes.len(), 3);
        let seed = n.task(dir, "postgres", true).unwrap();
        assert!(seed.restart.is_none());
        n.node = 2;
        assert!(n.task(dir, "postgres", true).is_err());
    }
}
