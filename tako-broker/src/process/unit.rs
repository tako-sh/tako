//! Rootless OCI replicas outlive the server that created them. The controller's
//! owner lease serializes replacement and migration across server takeovers.
use super::*;
use roka_oci::{
    client,
    service::{Mount, Network, PublishedPort, Secret, Service},
};
use sha2::{Digest, Sha256};

use crate::config::IMAGE;
const GRACE: u64 = 90;

pub(super) struct Unit {
    name: String,
    ip: IpAddr,
    checked: Option<(String, Instant)>,
    stopped: bool,
}

// Called on the dedicated placement thread. OCI RPCs need asynchronous IO,
// including while a server upgrade is waiting for ownership to transfer.
fn run<T: Send + 'static>(future: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    tokio::runtime::Handle::current().spawn(async move {
        let _ = tx.send(future.await);
    });
    rx.recv()?
}

fn volume(name: &str, root: &Path) -> String {
    format!(
        "{name}_{}",
        &roka_oci::install_scope(&root.to_string_lossy())[..32]
    )
}

fn version(root: &Path, conf: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(IMAGE);
    hash.update(root.as_os_str().as_encoded_bytes());
    // Routes are connection seeds. The set visible in a membership refresh
    // may shrink while a peer is down. Restarting both surviving voters at
    // that moment would turn a tolerable loss into a quorum outage. A new
    // placement has a different generation directory and route credentials.
    for line in conf
        .lines()
        .filter(|line| !line.trim_start().starts_with("routes:"))
    {
        hash.update(line);
        hash.update(b"\n");
    }
    hex::encode(hash.finalize())
}

async fn fetch() -> Result<()> {
    if client::inspect_image(IMAGE).await.is_err() {
        let id = client::pull(IMAGE, None).await?;
        client::image_tag(&id, IMAGE).await?;
    }
    Ok(())
}

fn replica(name: &str, root: &Path, addr: SocketAddr, conf: &str, source: bool) -> Result<Service> {
    let role = if source { "broker-source" } else { "broker" };
    let mut task = Service::new(IMAGE, Some(&format!("{name}-{role}")));
    let clustered = conf.contains("\ncluster {");
    let mut config = conf.replace(&format!("listen: \"{addr}\""), "listen: \"0.0.0.0:9852\"");
    // Expansion runs both generations concurrently. Keep the old single-node
    // network internal even after the new generation enables peer routes.
    let mut net = Network::named(format!(
        "{name}-{}",
        if clustered { "cluster" } else { "isolated" }
    ));
    net.internal = !clustered;
    net.ipv6 = clustered;
    task.networks.push(net);
    task.ports.push(PublishedPort {
        host: Some(addr.port()),
        target: 9852,
    });
    if !source {
        let IpAddr::V6(private) = addr.ip() else {
            return Err("broker requires a WireGuard address".into());
        };
        if !private.is_unique_local() || addr.port() != 9852 {
            return Err("invalid broker listener".into());
        }
        task.peer_address = Some(private);
        config.push_str(&format!("client_advertise: \"{addr}\"\n"));
        if clustered {
            let route = SocketAddr::new(addr.ip(), 9853);
            config = config.replace(
                &format!("listen: \"{route}\""),
                &format!("listen: \"0.0.0.0:9853\"\n advertise: \"{route}\""),
            );
            task.ports.push(PublishedPort {
                host: Some(9853),
                target: 9853,
            });
        }
        task.restart = Some("unless-stopped".into());
    } else if !addr.ip().is_loopback() || clustered {
        return Err("migration source must be isolated".into());
    }
    task.labels.extend([
        ("sh.tako.managed".into(), "true".into()),
        ("sh.tako.kind".into(), "system".into()),
        ("sh.tako.service".into(), role.into()),
        ("sh.tako.system.instance".into(), name.into()),
        ("sh.tako.version".into(), IMAGE.into()),
        ("sh.tako.broker.revision".into(), version(root, conf)),
    ]);
    // Container UID 0 maps to the unprivileged runtime owner. Data is the
    // sole writable mount. Never expose cluster credentials in argv or labels.
    task.user = Some("0:0".into());
    task.cap_drop.push("ALL".into());
    task.read_only = true;
    task.umask = Some(0o077);
    task.workdir = Some("/data".into());
    task.volume_project = Some(name.into());
    task.mounts.push(Mount::Volume {
        source: volume(name, root),
        target: "/data".into(),
        read_only: false,
        nocopy: true,
    });
    task.secrets.push(Secret {
        target: "/run/broker.conf".into(),
        value: config,
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    task.program.entrypoint = Some(vec!["/usr/local/bin/nats-server".into()]);
    task.program.command = vec!["-c".into(), "/run/broker.conf".into()];
    task.env.push(("GOMAXPROCS".into(), "2".into()));
    task.limits.memory = Some("768m".into());
    task.limits.pids = Some("128".into());
    task.env.push(("GOMEMLIMIT".into(), "512MiB".into()));
    if !source {
        // The pinned official Alpine image includes BusyBox. Probe the
        // protocol directly, without enabling an unauthenticated HTTP port.
        task.health.command = Some(vec![
            "/bin/sh".into(),
            "-ec".into(),
            "printf 'QUIT\\r\\n' | nc -w 2 127.0.0.1 9852 | grep -q '^INFO '".into(),
        ]);
        task.health.interval = Some("10s".into());
        task.health.timeout = Some("4s".into());
    }
    task.stop_signal = Some("SIGTERM".into());
    task.stop_timeout = Some(GRACE);
    Ok(task)
}

async fn tasks(name: &str, role: &str) -> Result<Vec<Value>> {
    Ok(client::list(&[
        "sh.tako.kind=system".into(),
        format!("sh.tako.system.instance={name}"),
        format!("sh.tako.service={role}"),
    ])
    .await?)
}
fn id(task: &Value) -> Result<&str> {
    Ok(task["id"].as_str().ok_or("missing broker task ID")?)
}
async fn retire(tasks: &[Value]) -> Result<()> {
    for task in tasks {
        let id = id(task)?;
        if task["running"] == true || task["state"] == "restarting" {
            client::stop(id, GRACE).await?;
        }
        client::remove(id).await?;
    }
    Ok(())
}
async fn validate(mut task: Service) -> Result<()> {
    task.name = Some(format!("{}-check", task.name.take().unwrap()));
    task.labels
        .iter_mut()
        .find(|(k, _)| k == "sh.tako.service")
        .unwrap()
        .1 = "broker-check".into();
    task.program.command.insert(0, "-t".into());
    task.peer_address = None;
    task.ports.clear();
    task.networks = vec![Network {
        internal: true,
        ..Network::named("tako-broker-check".into())
    }];
    task.mounts.clear();
    task.workdir = None;
    task.job = true;
    task.restart = None;
    let id = client::create(task).await?;
    let result = async {
        client::start(&id).await?;
        if client::wait(&id).await? != 0 {
            return Err("broker image rejected configuration".into());
        }
        Ok(())
    }
    .await;
    client::remove(&id).await?;
    result
}

pub(super) struct Source(String);
impl Drop for Source {
    fn drop(&mut self) {
        let id = self.0.clone();
        if let Err(error) = run(async move {
            client::stop(&id, GRACE).await?;
            client::remove(&id).await?;
            Ok(())
        }) {
            tracing::warn!(%error,"failed to stop isolated broker snapshot reader");
        }
    }
}
impl Unit {
    pub fn new(id: BrokerId, ip: IpAddr) -> Self {
        Self {
            name: format!("tako-broker-{}", id.0),
            ip,
            checked: None,
            stopped: false,
        }
    }
    pub fn container(&self) -> bool {
        !(cfg!(any(test, feature = "testing")) && self.ip.is_loopback())
    }
    pub fn has_store(&self, root: &Path) -> bool {
        if !self.container() {
            return root.join("store").is_dir();
        }
        roka_oci::volume_root()
            .join(volume(&self.name, root))
            .join("_data/store")
            .is_dir()
    }
    pub fn withdraw(&mut self) -> Result<()> {
        if !self.container() || self.stopped {
            return Ok(());
        }
        let name = self.name.clone();
        self.checked = None;
        run(async move {
            retire(&tasks(&name, "broker-source").await?).await?;
            retire(&tasks(&name, "broker").await?).await
        })?;
        self.stopped = true;
        Ok(())
    }
    pub fn source(&self, root: &Path, addr: SocketAddr, conf: &str) -> Result<Option<Source>> {
        if !self.container() {
            return Ok(None);
        }
        // Never overwrite the original configuration or generate a fresh key.
        let key = fs::read(root.join("storage.key"))?;
        if key.len() != 32 {
            return Err("invalid broker storage key".into());
        }
        let name = self.name.clone();
        let task = replica(
            &name,
            root,
            addr,
            &conf.replace("@STORAGE_KEY@", &hex::encode(key)),
            true,
        )?;
        let id = run(async move {
            retire(&tasks(&name, "broker-source").await?).await?;
            let id = client::create(task).await?;
            client::start(&id).await?;
            Ok(id)
        })?;
        Ok(Some(Source(id)))
    }
    pub fn ensure(&mut self, root: &Path, config: &str) -> Result<()> {
        self.stopped = false;
        let present = self.has_store(root);
        if root.join("initialized").exists() && !present {
            return Err(
                "broker data volume is missing; refusing to bootstrap an empty writer".into(),
            );
        }
        if present && !root.join("storage.key").is_file() {
            return Err("missing broker storage key".into());
        }
        if present && !root.join("initialized").exists() {
            fs::File::create(root.join("initialized"))?.sync_all()?;
            fs::File::open(root)?.sync_all()?;
        }
        let desired = version(root, config);
        if self
            .checked
            .as_ref()
            .is_some_and(|(v, at)| *v == desired && at.elapsed() < Duration::from_secs(15))
        {
            return Ok(());
        }
        let name = self.name.clone();
        let addr = SocketAddr::new(self.ip, PRIMARY_PORTS.client);
        let dir = root.to_path_buf();
        let config = config.to_owned();
        run(async move {
            let current = tasks(&name, "broker").await?;
            if current.len() > 1 {
                return Err("multiple broker tasks for one placement".into());
            }
            fs::create_dir_all(&dir)?;
            let conf = config.replace("@STORAGE_KEY@", &storage_key(&dir)?);
            let rev = version(&dir, &conf);
            if let Some(t) = current.first()
                && t["labels"]["sh.tako.broker.revision"] == rev
            {
                if t["mounts"][0]["source"] != volume(&name, &dir) {
                    return Err("unexpected broker volume".into());
                }
                if t["running"] != true && t["state"] != "restarting" {
                    client::start(id(t)?).await?;
                }
                return Ok(());
            }
            // Failed pulls and rejected configurations leave the writer online.
            fetch().await?;
            let next = replica(&name, &dir, addr, &conf, false)?;
            retire(&tasks(&name, "broker-check").await?).await?;
            validate(next.clone()).await?;
            retire(&current).await?;
            write_config(&dir, &config)?;
            let id = client::create(next).await?;
            client::start(&id).await?;
            Ok(())
        })?;
        self.checked = Some((desired, Instant::now()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{cluster_config, config};

    fn clustered() -> Service {
        let ip = "fd00::1".parse().unwrap();
        let addr = SocketAddr::new(ip, 9852);
        let mut conf = config("first", addr, "private-password", 3);
        conf.push_str(
            &cluster_config(
                "cluster",
                ip,
                9853,
                "route-password",
                ["fd00::2".parse().unwrap()].into_iter(),
            )
            .unwrap(),
        );
        replica(
            "tako-broker-0",
            Path::new("/generation-1"),
            addr,
            &conf.replace("@STORAGE_KEY@", &"ac".repeat(32)),
            false,
        )
        .unwrap()
    }

    #[test]
    fn a_missing_route_cannot_restart_the_surviving_quorum() {
        let root = Path::new("/generation-1");
        let all = "listen: a\n routes: [b,c]\n";
        let missing = "listen: a\n routes: [b]\n";
        assert_eq!(version(root, all), version(root, missing));
        assert_ne!(version(root, all), version(Path::new("/generation-2"), all));
        assert_ne!(
            version(root, all),
            version(root, "listen: b\n routes: [a,c]\n")
        );
    }

    #[test]
    fn peer_listener_and_secrets_are_scoped_to_the_replica() {
        let task = clustered();
        assert_eq!(task.ports.len(), 2);
        assert_eq!(task.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(task.stop_timeout, Some(90));
        assert!(task.read_only);
        let conf = &task.secrets[0].value;
        assert!(conf.contains("client_advertise: \"[fd00::1]:9852\""));
        assert!(conf.contains("advertise: \"[fd00::1]:9853\""));
        assert!(conf.contains("listen: \"0.0.0.0:9853\""));
        assert!(!task.program.command.join(" ").contains("password"));
        assert_ne!(
            volume("tako-broker-0", Path::new("/generation-1")),
            volume("tako-broker-0", Path::new("/generation-2"))
        );
        assert!(task.peer_address.is_some());
        assert!(task.ports.iter().all(|port| port.host == Some(port.target)));
        #[cfg(target_os = "linux")]
        roka_oci::spec::Spec::try_from(Service {
            peer_address: None,
            ..task
        })
        .unwrap();
    }

    #[test]
    fn snapshot_source_is_loopback_only_and_never_restarts() {
        let addr = "127.0.0.1:11234".parse().unwrap();
        let task = replica(
            "test",
            Path::new("/g1"),
            addr,
            &config("export", addr, "local", 1),
            true,
        )
        .unwrap();
        assert!(task.networks[0].internal);
        assert!(task.restart.is_none() && task.peer_address.is_none());
        assert_eq!(task.ports[0].host, Some(11234));
        assert_eq!(task.ports[0].target, 9852);
    }

    #[test]
    #[ignore = "requires the pinned NATS image locally"]
    fn stock_oci_image_accepts_generated_configuration() {
        let task = clustered();
        let mut child = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--pull=never",
                "-i",
                "--network=none",
                "--read-only",
                "--cap-drop=ALL",
                "--entrypoint",
                "/usr/local/bin/nats-server",
                IMAGE,
                "-t",
                "-c",
                "/dev/stdin",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(task.secrets[0].value.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
}
