//! One lazy JetStream container shared by local commands and the dev daemon.
//! The file lock covers discovery through authenticated readiness. No caller
//! retries a data operation after it may have reached JetStream.
use crate::{
    Bus, Result,
    config::{IMAGE, config},
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Write,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

pub(crate) struct Local {
    root: PathBuf,
    startup: Mutex<Option<(Instant, String)>>,
}

impl Local {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            startup: Mutex::default(),
        }
    }

    pub(crate) fn ensure(&self, bus: &Bus) -> Result<()> {
        let mut last = self.startup.lock();
        if bus.online() {
            return Ok(());
        }
        // Avoid launching runtime probes per waiting client during an outage.
        if let Some((at, error)) = last.as_ref()
            && at.elapsed() < Duration::from_secs(2)
        {
            return Err(error.clone().into());
        }
        match start(&self.root, bus) {
            Ok(()) => {
                *last = None;
                Ok(())
            }
            Err(e) => {
                let error = format!("local JetStream: {e}");
                *last = Some((Instant::now(), error.clone()));
                Err(error.into())
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Instance {
    runtime: String,
    id: String,
    token: String,
    key: String,
}

fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(hex::encode(bytes))
}

fn cli(runtime: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(runtime).args(args).output()?;
    if !output.status.success() {
        // Do not print runtime arguments or container logs containing credentials.
        return Err(format!(
            "{runtime} {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist(path)?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn instance(root: &Path) -> Result<Instance> {
    let path = root.join("instance.json");
    let data = root.join("data");
    if path.try_exists()? {
        let instance: Instance = serde_json::from_slice(&fs::read(path)?)?;
        if !matches!(instance.runtime.as_str(), "docker" | "podman")
            || [&instance.id, &instance.token, &instance.key]
                .iter()
                .any(|v| v.len() != 64 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("invalid local broker metadata".into());
        }
        if !data.is_dir() {
            return Err("missing JetStream data directory. Restore it before reconnecting".into());
        }
        return Ok(instance);
    }
    if data.try_exists()? && fs::read_dir(&data)?.next().is_some() {
        return Err(
            "missing local broker credentials. Restore instance.json before reconnecting".into(),
        );
    }
    let runtime = ["docker", "podman"]
        .into_iter()
        .find(|r| cli(r, &["info"]).is_ok())
        .ok_or("start Docker or Podman to use local KV, workflows or durable channels")?;
    let instance = Instance {
        runtime: runtime.into(),
        id: secret()?,
        token: secret()?,
        key: secret()?,
    };
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(data)?;
    private_file(&path, &serde_json::to_vec(&instance)?)?;
    Ok(instance)
}

fn start(root: &Path, bus: &Bus) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(root)?;
    let root = root.canonicalize()?;
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(root.join("start.lock"))?;
    lock.lock()?;
    let instance = instance(&root)?;
    let runtime = &instance.runtime;
    let name = format!("tako-nats-{}", &instance.id[..20]);
    let conf = config(&name, "0.0.0.0:9852".parse()?, &instance.token, 1)
        .replace("@STORAGE_KEY@", &instance.key);
    let version = hex::encode(Sha256::digest(format!("{IMAGE}\n{conf}")));
    let status = cli(
        runtime,
        &[
            "container",
            "inspect",
            "--format",
            r#"{{.State.Running}} {{index .Config.Labels "sh.tako.broker.revision"}}"#,
            &name,
        ],
    );
    match status {
        Ok(state) => {
            if state != format!("true {version}") && state != format!("false {version}") {
                return Err(format!("local broker configuration changed. Stop and remove container {name} to apply the pinned image. Data is stored in {}", root.display()).into());
            }
            if state.starts_with("false ") {
                cli(runtime, &["start", &name])?;
            }
        }
        Err(_) => {
            let conf_path = root.join("server.conf");
            private_file(&conf_path, conf.as_bytes())?;
            let owner = fs::metadata(&conf_path)?;
            // Rootless engines map container root to the invoking user.
            let rootless = runtime == "podman"
                || cli(runtime, &["info", "--format", "{{json .SecurityOptions}}"])?
                    .contains("rootless");
            let user = if rootless {
                "0:0".into()
            } else {
                format!("{}:{}", owner.uid(), owner.gid())
            };
            let data = root.join("data");
            cli(
                runtime,
                &[
                    "run",
                    "-d",
                    "--name",
                    &name,
                    "--label",
                    "sh.tako.service=broker",
                    "--label",
                    &format!("sh.tako.broker.revision={version}"),
                    "--restart",
                    "unless-stopped",
                    "--stop-signal",
                    "SIGTERM",
                    "--stop-timeout",
                    "90",
                    "--read-only",
                    "--cap-drop",
                    "ALL",
                    "--security-opt",
                    "no-new-privileges",
                    "--user",
                    &user,
                    "--pids-limit",
                    "128",
                    "--memory",
                    "768m",
                    "-e",
                    "GOMAXPROCS=2",
                    "-e",
                    "GOMEMLIMIT=512MiB",
                    "--health-cmd",
                    "printf 'QUIT\\r\\n' | nc -w 2 127.0.0.1 9852 | grep -q '^INFO '",
                    "--health-interval",
                    "10s",
                    "--health-timeout",
                    "4s",
                    "-p",
                    "127.0.0.1::9852",
                    "-w",
                    "/data",
                    "-v",
                    &format!("{}:/data:Z", data.display()),
                    "-v",
                    &format!("{}:/run/broker.conf:ro,Z", conf_path.display()),
                    "--entrypoint",
                    "/usr/local/bin/nats-server",
                    IMAGE,
                    "-c",
                    "/run/broker.conf",
                ],
            )?;
        }
    }
    let addr: SocketAddr = cli(runtime, &["port", &name, "9852/tcp"])?.parse()?;
    if !addr.ip().is_loopback() {
        return Err("broker listener must be private".into());
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match bus.connect(vec![format!("nats://{addr}")], instance.token.clone(), 1) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("broker {name} failed readiness: {e}").into());
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_bus_needs_no_runtime_and_missing_state_never_reseeds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("broker");
        let bus = Bus::local(root.clone());
        assert!(!bus.online());
        assert!(!root.exists());
        fs::create_dir_all(root.join("data/store")).unwrap();
        assert!(
            instance(&root)
                .err()
                .unwrap()
                .to_string()
                .contains("credentials")
        );
        assert!(!root.join("instance.json").exists());
        fs::write(
            root.join("instance.json"),
            r#"{"runtime":"shell","id":"not-a-container","key":"","token":""}"#,
        )
        .unwrap();
        assert!(instance(&root).is_err());
    }

    #[test]
    #[ignore = "requires Docker or Podman and the pinned NATS image"]
    fn concurrent_clients_recover_all_accounts_after_container_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        struct Cleanup<'a>(&'a Path);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                if let Ok(inst) = instance(self.0) {
                    let _ = cli(
                        &inst.runtime,
                        &["rm", "-f", &format!("tako-nats-{}", &inst.id[..20])],
                    );
                }
            }
        }
        let _cleanup = Cleanup(root);
        let open = || {
            let bus = Bus::local(root.into());
            bus.stream_names().unwrap();
            bus
        };
        let (first, second) = std::thread::scope(|s| {
            let one = s.spawn(open);
            let two = open();
            (one.join().unwrap(), two)
        });
        let inst = instance(root).unwrap();
        let name = format!("tako-nats-{}", &inst.id[..20]);
        let streams = |bus: &Bus| {
            [
                bus.namespace("kv"),
                bus.channels("room"),
                bus.workflows("workflow"),
            ]
        };
        for stream in streams(&first) {
            stream.ensure().unwrap();
            stream
                .append("entry", b"durable".to_vec(), Some(0), None)
                .unwrap();
        }
        assert_eq!(second.stream_names().unwrap().len(), 3);
        let config = fs::read_to_string(root.join("server.conf")).unwrap();
        assert!(config.contains("sync_interval: always"));
        assert!(!config.contains("@STORAGE_KEY@"));
        assert_eq!(
            fs::metadata(root.join("instance.json")).unwrap().mode() & 0o777,
            0o600
        );
        let inspect = cli(&inst.runtime, &["inspect", &name]).unwrap();
        assert!(!inspect.contains(&inst.token) && !inspect.contains(&inst.key));
        cli(&inst.runtime, &["rm", "-f", &name]).unwrap();
        let recovered = open();
        for stream in streams(&recovered) {
            assert_eq!(stream.last("entry").unwrap().unwrap().bytes, b"durable");
        }
    }
}
