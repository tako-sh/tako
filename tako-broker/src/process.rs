//! Reconcile a committed placement with local processes. During promotion
//! stop the old writer, reopen its data only on an isolated port and restore
//! verified snapshots into a separate directory. Never mutate the old store
//! into a new cluster or publish a partially restored generation.
use crate::{
    Bus, Result,
    config::{config, repair_key},
    control::{BrokerId, Phase},
    service::Work,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    net::{IpAddr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
/// Private listeners assigned by the workspace admission policy. The
/// network helper only exposes the production assignments to server peers.
#[derive(Clone, Copy)]
pub(crate) struct Ports {
    pub client: u16,
    pub route: u16,
}
pub(crate) const PRIMARY_PORTS: Ports = Ports {
    client: 9852,
    route: 9853,
};

mod unit;

// The raw subprocess harness is built only for local multi-replica tests.
#[cfg(any(test, feature = "testing"))]
struct Server(std::process::Child);
#[cfg(any(test, feature = "testing"))]
impl Drop for Server {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // SAFETY: this is our live, unreaped child. Let JetStream flush.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let _ = self.0.wait();
        }
    }
}

pub(crate) struct Executor {
    root: PathBuf,
    network: String,
    ports: Ports,
    id: u64,
    ip: IpAddr,
    bus: Bus,
    #[cfg(any(test, feature = "testing"))]
    host: Option<Server>,
    unit: unit::Unit,
    generation: u64,
    routes: Routes,
}

fn server_name(id: u64) -> String {
    format!("t{id:016x}")
}
fn url(ip: IpAddr, port: u16) -> String {
    format!("nats://{}", SocketAddr::new(ip, port))
}
fn program(name: &str) -> PathBuf {
    let installed = Path::new("/usr/local/libexec/tako").join(name);
    if installed.is_file() {
        installed
    } else {
        PathBuf::from(name)
    }
}

// The source is reopened with a different connection token during expansion.
// Its JetStream encryption key must remain stable across that transition.
fn storage_key(root: &Path) -> Result<String> {
    let path = root.join("storage.key");
    if !path.exists() {
        if root.join("store").exists() {
            return Err("missing broker storage key".into());
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| e.to_string())?;
        let temp = root.join("storage.pending");
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(&key)?;
        f.sync_all()?;
        fs::rename(temp, &path)?;
        fs::File::open(root)?.sync_all()?;
    }
    let bytes = fs::read(path)?;
    if bytes.len() != 32 {
        return Err("invalid broker storage key".into());
    }
    Ok(hex::encode(bytes))
}

fn write_config(root: &Path, config: &str) -> Result<PathBuf> {
    fs::create_dir_all(root)?;
    let config = config.replace("@STORAGE_KEY@", &storage_key(root)?);
    let path = root.join("server.conf.pending");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(config.as_bytes())?;
    f.sync_all()?;
    let target = root.join("server.conf");
    fs::rename(path, &target)?;
    fs::File::open(root)?.sync_all()?;
    Ok(target)
}

#[cfg(any(test, feature = "testing"))]
fn start(root: &Path, config: &str) -> Result<Server> {
    let path = write_config(root, config)?;
    let mut cmd = Command::new(program("nats-server"));
    cmd.arg("-c")
        .arg(path)
        .current_dir(root)
        .stdin(Stdio::null())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GOMAXPROCS", "2");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id();
        // SAFETY: only async-signal-safe calls in the child after fork.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                }
                Ok(())
            });
        }
    }
    Ok(Server(
        cmd.spawn().map_err(|e| format!("start nats-server: {e}"))?,
    ))
}

fn cluster_config(
    name: &str,
    ip: IpAddr,
    route: u16,
    password: &str,
    others: impl Iterator<Item = IpAddr>,
) -> Result<String> {
    let routes = others
        .map(|peer| {
            format!(
                r#""nats://broker:{password}@{}""#,
                SocketAddr::new(peer, route)
            )
        })
        .collect::<Vec<_>>();
    if routes.is_empty() {
        return Err("waiting for broker peer addresses".into());
    }
    Ok(format!(
        r#"cluster {{
 name: "{name}"
 listen: "{}"
 authorization {{user: broker, password: "{password}"}}
 routes: [{}]
}}
"#,
        SocketAddr::new(ip, route),
        routes.join(",")
    ))
}

#[cfg(any(test, feature = "testing"))]
pub mod testing;

// Compute one local target from the latest snapshot. No previous instruction
// or successful delivery is required, including on a cold agent restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Fence,
    Withdraw,
    Preflight,
    Stage,
    Initialize,
    Migrate,
    Repair,
    Serve,
    Route,
}

impl Work {
    pub(crate) fn action(&self, node: u64, ip: IpAddr) -> Action {
        let p = &self.plan;
        let coordinator = node == p.source;
        if self.peers.get(&node) != Some(&ip) {
            return Action::Fence;
        }
        match p.phase {
            Phase::Absent => Action::Withdraw,
            Phase::Expanding if p.source_token.is_some() && coordinator => Action::Preflight,
            Phase::Expanding if p.source_token.is_none() && coordinator => Action::Migrate,
            Phase::Starting if coordinator => Action::Initialize,
            Phase::Starting | Phase::Expanding => Action::Stage,
            Phase::Serving if coordinator && !p.retiring.is_empty() => Action::Repair,
            Phase::Serving if p.hosts.contains(&node) => Action::Serve,
            Phase::Serving => Action::Route,
        }
    }
}

// A staged host can serve a different generation from the one it is
// preparing. An unchanged address alone does not prove that a link is current.
#[derive(Default, Debug, PartialEq, Eq)]
struct Routes {
    generation: u64,
    endpoints: Vec<String>,
}

impl Routes {
    fn difference(&self, desired: Self, online: bool) -> Option<Self> {
        (!online || *self != desired).then_some(desired)
    }
}

#[test]
fn reconnect_on_drift_or_generation_change_even_at_the_same_address() {
    let route = |generation| Routes {
        generation,
        endpoints: vec!["local".into()],
    };
    let local = route(1);
    assert_eq!(local.difference(route(1), true), None);
    assert_eq!(local.difference(route(1), false), Some(route(1)));
    assert_eq!(local.difference(route(2), true), Some(route(2)));
}

impl Executor {
    pub fn new(
        root: &Path,
        network: &str,
        id: u64,
        ip: IpAddr,
        broker: BrokerId,
        ports: Ports,
        bus: Bus,
    ) -> Self {
        Self {
            root: root.join(format!("broker-{}", broker.0)),
            network: format!("{network}B{}", broker.0),
            ports,
            id,
            ip,
            bus,
            #[cfg(any(test, feature = "testing"))]
            host: None,
            unit: unit::Unit::new(broker, ip),
            generation: 0,
            routes: Routes::default(),
        }
    }
    pub fn reconcile(&mut self, work: &Work, action: Action) -> Result<Option<u64>> {
        let source = work.plan.serving_source();
        let active = source.as_ref().unwrap_or(&work.plan);
        // Only the two new hosts start the next generation during preflight.
        // All clients, including theirs, continue using the original writer.
        let p = if action == Action::Preflight {
            active
        } else {
            &work.plan
        };
        // An empty, expired or unreadable projection is not a committed
        // placement change. Fence clients, leaving the independent OCI task
        // (and its Raft peers) alone until membership can be verified.
        if action == Action::Fence
            || active.phase != Phase::Serving
            || self.routes.generation != active.generation
        {
            // Fence before any fallible work. Even after a skipped notification,
            // a worker must not keep routing while migration is in progress.
            self.bus.pause();
            self.routes = Routes::default();
        }
        if action == Action::Fence {
            return Ok(None);
        }
        if action == Action::Withdraw || !p.hosts.contains(&self.id) {
            #[cfg(any(test, feature = "testing"))]
            {
                self.host = None;
            }
            self.unit.withdraw()?;
        }
        if action == Action::Withdraw {
            return Ok(None);
        }
        if self.generation != p.generation {
            #[cfg(any(test, feature = "testing"))]
            {
                self.host = None;
            }
            self.generation = p.generation;
        }
        if source.is_some() && action == Action::Stage {
            self.serve(active, work)?;
        }
        if p.hosts.contains(&self.id) {
            #[cfg(any(test, feature = "testing"))]
            if let Some(child) = &mut self.host
                && child.0.try_wait()?.is_some()
            {
                self.host = None;
                return Err("nats-server exited; check the service log".into());
            }
            {
                let root = self.root.join(format!("generation-{}", p.generation));
                let mut conf = config(
                    &server_name(self.id),
                    SocketAddr::new(self.ip, self.ports.client),
                    &p.token,
                    p.hosts.len(),
                );
                if p.hosts.len() > 1 {
                    conf.push_str(&cluster_config(
                        &format!("T{}G{}", self.network, p.generation),
                        self.ip,
                        self.ports.route,
                        &p.route_key,
                        p.hosts
                            .iter()
                            .filter(|&&id| id != self.id)
                            .filter_map(|id| work.peers.get(id).copied()),
                    )?);
                }
                if self.unit.container() {
                    self.unit.ensure(&root, &conf)?;
                }
                #[cfg(any(test, feature = "testing"))]
                if !self.unit.container() && self.host.is_none() {
                    self.host = Some(start(&root, &conf)?);
                }
            }
        }
        if action == Action::Stage {
            return Ok(None);
        }
        if action == Action::Preflight {
            self.serve(active, work)?;
            // Probe each address separately. A pooled connection could
            // succeed twice against just one of the two candidate servers.
            for peer in work.plan.hosts.iter().filter(|&&id| id != self.id) {
                let ip = work.peers.get(peer).ok_or("missing broker peer")?;
                let candidate = Bus::default();
                candidate.connect(
                    vec![url(*ip, self.ports.client)],
                    work.plan.token.clone(),
                    3,
                )?;
                candidate.stream_names()?;
            }
            return Ok(Some(work.plan.revision));
        }
        if matches!(
            action,
            Action::Repair | Action::Initialize | Action::Migrate
        ) {
            for &retired in &p.retiring {
                crate::stream::remove_server(
                    url(self.ip, self.ports.client),
                    repair_key(&p.token),
                    &server_name(retired),
                )?;
            }
        }
        if matches!(action, Action::Initialize | Action::Migrate) {
            let target = Bus::default();
            target.connect(
                vec![url(self.ip, self.ports.client)],
                p.token.clone(),
                p.hosts.len(),
            )?;
            // Reserve the probe on the first server too. Expansion must fit
            // even when applications have reserved every remaining byte.
            let probe = target.workflows("@broker/health");
            probe.ensure()?;
            if p.hosts.len() == 3 {
                aligned(&target.inspect(probe.name())?)?;
            }
            if action == Action::Migrate {
                self.migrate(work, &target)?;
            }
            return Ok(Some(p.revision));
        }
        // Only the committed Serving placement allows removal of staging
        // snapshots. Retain the encrypted original as a recovery point.
        if p.source == self.id && p.generation > 1 {
            let staging = self.root.join(format!("migration-{}", p.generation));
            if staging.exists() {
                fs::remove_dir_all(staging)?;
            }
        }
        self.serve(p, work)?;
        if action == Action::Repair {
            // The replacement has joined the existing cluster. Ask the
            // metadata leader to move all stream replicas off the old peer.
            // Repeat after a crash until every stream has a current quorum.
            let local = Bus::default();
            local.connect(vec![url(self.ip, self.ports.client)], p.token.clone(), 3)?;
            for name in local.stream_names()? {
                let info = local.inspect(&name)?;
                aligned(&info)?;
                let expected = p
                    .hosts
                    .iter()
                    .copied()
                    .map(server_name)
                    .collect::<std::collections::BTreeSet<_>>();
                let cluster = &info["cluster"];
                let mut actual = std::collections::BTreeSet::new();
                actual.insert(
                    cluster["leader"]
                        .as_str()
                        .ok_or("missing stream leader")?
                        .to_string(),
                );
                for follower in cluster["replicas"]
                    .as_array()
                    .ok_or("missing stream replicas")?
                {
                    actual.insert(
                        follower["name"]
                            .as_str()
                            .ok_or("missing stream peer")?
                            .to_string(),
                    );
                }
                if actual != expected {
                    return Err("waiting for replacement replicas".into());
                }
            }
            return Ok(Some(p.revision));
        }
        Ok(None)
    }

    fn serve(&mut self, placement: &crate::control::Placement, work: &Work) -> Result<()> {
        let desired = Routes {
            generation: placement.generation,
            endpoints: placement
                .hosts
                .iter()
                .filter_map(|id| work.peers.get(id).map(|&ip| url(ip, self.ports.client)))
                .collect(),
        };
        if let Some(next) = self.routes.difference(desired, self.bus.online()) {
            self.bus.connect(
                next.endpoints.clone(),
                placement.token.clone(),
                placement.hosts.len(),
            )?;
            self.routes = next;
        }
        Ok(())
    }

    fn migrate(&self, work: &Work, target: &Bus) -> Result<()> {
        let p = &work.plan;
        let dir = self.root.join(format!("migration-{}", p.generation));
        fs::create_dir_all(&dir)?;
        let manifest = dir.join("streams.json");
        let old = self.root.join(format!("generation-{}", p.generation - 1));
        if !self.unit.has_store(&old) {
            return Err("original broker data is missing".into());
        }
        if !manifest.is_file() {
            let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
            let addr = std::net::TcpListener::bind(SocketAddr::new(ip, 0))?.local_addr()?;
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).map_err(|e| e.to_string())?;
            let key = hex::encode(secret);
            let original = config(&server_name(self.id), addr, &key, 1);
            // The original writer must stay isolated even if the server dies
            // halfway through the copy. Its random token never leaves this host.
            let _source = self.unit.source(&old, addr, &original)?;
            #[cfg(any(test, feature = "testing"))]
            let _test_source = (!self.unit.container())
                .then(|| start(&old, &original))
                .transpose()?;
            let source = Bus::default();
            let start = Instant::now();
            while source
                .connect(vec![format!("nats://{addr}")], key.clone(), 1)
                .is_err()
            {
                if start.elapsed() > Duration::from_secs(10) {
                    return Err("cannot open isolated migration source".into());
                }
                thread::sleep(Duration::from_millis(100));
            }
            let mut streams = Vec::new();
            let probe = source.workflows("@broker/health");
            for name in source.stream_names()? {
                if name == probe.name() {
                    continue; // The target has its own health stream.
                }
                if !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                    return Err("invalid snapshot name".into());
                }
                let path = dir.join(&name);
                if path.exists() {
                    fs::remove_dir_all(&path)?;
                }
                cli(
                    addr,
                    &key,
                    &name,
                    &[
                        "stream",
                        &name,
                        path.to_str().ok_or("invalid directory")?,
                        "--check",
                        "--consumers",
                    ],
                )?;
                cli(addr, &key, &name, &["validate", path.to_str().unwrap()])?;
                let info = source.inspect(&name)?;
                streams.push((
                    name,
                    info["state"]["last_seq"]
                        .as_u64()
                        .ok_or("missing sequence")?,
                ));
            }
            let mut temp = fs::File::create(dir.join("pending"))?;
            serde_json::to_writer(&mut temp, &streams)?;
            temp.sync_all()?;
            fs::rename(dir.join("pending"), &manifest)?;
            fs::File::open(&dir)?.sync_all()?;
        }
        let streams: Vec<(String, u64)> = serde_json::from_slice(&fs::read(&manifest)?)?;
        let existing = target.stream_names()?;
        for (name, seq) in &streams {
            if !existing.contains(name) {
                cli(
                    SocketAddr::new(self.ip, self.ports.client),
                    &p.token,
                    name,
                    &[
                        "restore",
                        "stream",
                        dir.join(name).to_str().ok_or("invalid path")?,
                        "--cluster",
                        &format!("T{}G{}", self.network, p.generation),
                        "--replicas",
                        "3",
                    ],
                )?;
            }
            let info = target.inspect(name)?;
            aligned(&info)?;
            if info["state"]["last_seq"] != *seq {
                return Err("migration checkpoint mismatch".into());
            }
        }
        Ok(())
    }
}

pub(crate) fn aligned(info: &Value) -> Result<()> {
    if info["cluster"]["leader"].as_str().is_none_or(str::is_empty)
        || info["config"]["num_replicas"] != 3
        || !info["cluster"]["replicas"].as_array().is_some_and(|rs| {
            rs.len() == 2
                && rs.iter().all(|r| {
                    r["current"] == true
                        && r["offline"] != true
                        && r["lag"].as_u64().unwrap_or_default() == 0
                })
        })
    {
        return Err("waiting for JetStream replicas to catch up".into());
    }
    Ok(())
}
fn cli(addr: SocketAddr, key: &str, name: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program("nats"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("NATS_URL", format!("nats://{addr}"))
        .env("NATS_USER", crate::stream::Kind::of(name)?.user())
        .env("NATS_PASSWORD", key)
        .args(["--timeout", "2m", "backup"])
        .args(args)
        .arg("--no-progress")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err("broker snapshot operation failed".into());
    }
    Ok(())
}
