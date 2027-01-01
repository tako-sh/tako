//! One PostgreSQL cluster per data root. An operator can instead supply the
//! local write endpoint of a Patroni cluster. Never pass its credentials to apps.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio_postgres::{Client, Config, NoTls, config::Host};

pub const IMAGE: &str = include_str!("../../postgres.image").trim_ascii();

#[derive(Serialize, Deserialize)]
pub(super) struct Managed {
    pub(super) container: String,
    pub(super) password: String,
    pub(super) runtime: String,
}

#[derive(Clone)]
pub(super) struct Cluster {
    pub address: std::net::SocketAddr,
    pub(super) user: String,
    pub(super) password: String,
    pub container: Option<(String, String)>,
}

pub(super) fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    let mut f = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut f, value)?;
    f.as_file().sync_all()?;
    f.persist_noclobber(path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}

fn cli(program: &str, args: &[&str]) -> Result<String> {
    let result = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("start {program} for Tako PostgreSQL"))?;
    ensure!(
        result.status.success(),
        "{}: {}",
        program,
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

/// Only the incoming primary may change the installed writer version. A client
/// opening a connection during the handoff must never roll it back.
pub fn reconcile(data: &Path) -> Result<()> {
    if std::env::var_os("TAKO_POSTGRES_URL").is_some() {
        return Ok(());
    }
    let root = Cluster::root_override()?.unwrap_or_else(|| data.join("postgres"));
    let path = root.join("cluster.json");
    if !path.try_exists()? {
        return Ok(());
    }
    let lock = fs::File::options()
        .write(true)
        .open(root.join("cluster.lock"))?;
    lock.lock()?;
    let saved: Managed = serde_json::from_slice(&fs::read(path)?)?;
    saved.validate()?;
    if saved.runtime == "roka-oci" {
        crate::engine::block_on(super::system::start(&saved, None, true))?;
    }
    Ok(())
}

impl Managed {
    fn validate(&self) -> Result<()> {
        let runtime = &self.runtime;
        let name = &self.container;
        ensure!(
            matches!(runtime.as_str(), "docker" | "podman" | "roka-oci")
                && name
                    .strip_prefix("tako-pg-")
                    .is_some_and(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid PostgreSQL container metadata"
        );
        Ok(())
    }

    fn start(&self, initialize: Option<&Path>) -> Result<Cluster> {
        self.validate()?;
        let runtime = &self.runtime;
        let name = &self.container;
        if runtime == "roka-oci" {
            return crate::engine::block_on(super::system::start(self, initialize, false));
        }
        let volume = format!("{name}:/var/lib/postgresql");
        let image = std::env::var("TAKO_POSTGRES_IMAGE").unwrap_or_else(|_| IMAGE.into());
        let state = if let Some(metadata) = initialize {
            // Never put the initial password in arguments, image layers, or
            // inspectable container environment variables. Bootstrap only once.
            let mut init = Command::new(runtime)
                .args([
                    "run",
                    "--rm",
                    "-i",
                    "--network",
                    "none",
                    "-v",
                    &volume,
                    "--entrypoint",
                    "sh",
                    &image,
                    "-ec",
                    r#"
                umask 077
                test ! -e "$PGDATA/PG_VERSION"
                cat >/tmp/init-password
                initdb -D "$PGDATA" --locale=C.UTF-8 --encoding=UTF8 --data-checksums \
                  --auth-host=scram-sha-256 --auth-local=peer --pwfile=/tmp/init-password
                echo 'host all all all scram-sha-256' >> "$PGDATA/pg_hba.conf"
                "#,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .with_context(|| format!("start {runtime} to initialize PostgreSQL 19"))?;
            writeln!(init.stdin.take().unwrap(), "{}", self.password)?;
            ensure!(init.wait()?.success(), "PostgreSQL initialization failed");
            // The initialized volume is durable even if starting its first
            // container fails. Save its credentials before trying to run it.
            write_private(metadata, self)?;
            None
        } else {
            cli(
                runtime,
                &[
                    "container",
                    "inspect",
                    "--format",
                    "{{.State.Running}}",
                    name,
                ],
            )
            .ok()
        };
        if state.as_deref() != Some("true") {
            // A removed container is disposable. Its volume is not. Never
            // initialize a replacement cluster when metadata already exists.
            cli(runtime, &["volume", "inspect", name]).with_context(|| {
                format!("cannot access PostgreSQL volume {name}. Restore the original volume before reconnecting")
            })?;
            if state.is_some() {
                cli(runtime, &["start", name])?;
            } else {
                cli(
                    runtime,
                    &[
                        "run",
                        "-d",
                        "--name",
                        name,
                        "--restart",
                        "unless-stopped",
                        "--stop-signal",
                        "SIGINT",
                        "--stop-timeout",
                        "90",
                        "--security-opt",
                        "no-new-privileges",
                        "--cap-drop",
                        "ALL",
                        "--shm-size",
                        "256m",
                        "-p",
                        "127.0.0.1::5432",
                        "-v",
                        &volume,
                        "--entrypoint",
                        "/usr/bin/tini",
                        &image,
                        "--",
                        "postgres",
                        "-c",
                        "listen_addresses=*",
                        "-c",
                        "shared_preload_libraries=pg_stat_statements",
                        "-c",
                        "shared_buffers=128MB",
                        "-c",
                        "jit=off",
                    ],
                )?;
            }
        }
        let address = cli(runtime, &["port", name, "5432/tcp"])?.parse::<std::net::SocketAddr>()?;
        ensure!(address.ip().is_loopback(), "PostgreSQL must be private");
        let cluster = Cluster {
            address,
            user: "postgres".into(),
            password: self.password.clone(),
            container: Some((runtime.clone(), name.clone())),
        };
        if state.as_deref() != Some("true") && initialize.is_none() {
            // Wait for crash recovery before passing a restarted writer to a driver.
            crate::engine::block_on(cluster.admin())?;
        }
        Ok(cluster)
    }
}

impl Cluster {
    fn root_override() -> Result<Option<PathBuf>> {
        if let Some(dir) = std::env::var_os("TAKO_POSTGRES_ROOT") {
            let dir = PathBuf::from(dir);
            ensure!(
                dir.is_absolute(),
                "TAKO_POSTGRES_ROOT must be an absolute path"
            );
            return Ok(Some(dir));
        }
        Ok(None)
    }
    pub(super) fn root(path: &Path) -> Result<PathBuf> {
        if let Some(dir) = Self::root_override()? {
            return Ok(dir);
        }
        // Hosted databases live at databases/<name>/database.pg. Development
        // bindings share one server across the CLI, dev daemon and projects.
        if path.file_name().is_some_and(|s| s == "database.pg")
            && path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .is_some_and(|s| s == "databases")
        {
            return Ok(path
                .ancestors()
                .nth(3)
                .context("invalid server data root")?
                .join("postgres"));
        }
        Ok(
            PathBuf::from(std::env::var_os("HOME").context("missing HOME for local PostgreSQL")?)
                .join(".tako/postgres"),
        )
    }

    pub fn load(root: &Path, create: bool) -> Result<Self> {
        if let Ok(url) = std::env::var("TAKO_POSTGRES_URL") {
            let config = url
                .parse::<Config>()
                .map_err(|_| anyhow::anyhow!("invalid TAKO_POSTGRES_URL"))?;
            let [Host::Tcp(host)] = config.get_hosts() else {
                bail!("use one loopback PostgreSQL writer endpoint")
            };
            let address = std::net::SocketAddr::new(
                host.parse()
                    .context("expected a loopback IP for PostgreSQL")?,
                config.get_ports().first().copied().unwrap_or(5432),
            );
            ensure!(
                address.ip().is_loopback(),
                "use a loopback writer endpoint for PostgreSQL"
            );
            ensure!(
                config.get_ssl_mode() != tokio_postgres::config::SslMode::Require,
                "use a local TLS proxy for an encrypted upstream"
            );
            return Ok(Self {
                address,
                user: config
                    .get_user()
                    .context("missing PostgreSQL administrator")?
                    .into(),
                password: String::from_utf8(
                    config
                        .get_password()
                        .context("missing PostgreSQL administrator password")?
                        .to_vec(),
                )?,
                container: None,
            });
        }
        // Amortize runtime discovery across connection bursts. Refresh after a
        // restart, when the runtime may have reassigned the published port.
        static LAST: std::sync::Mutex<Option<(PathBuf, Instant, Cluster)>> =
            std::sync::Mutex::new(None);
        if !create
            && let Some((dir, at, cluster)) = &*LAST.lock().unwrap()
            && dir == root
            && at.elapsed() < Duration::from_secs(5)
        {
            return Ok(cluster.clone());
        }
        if create {
            private_dir(root)?;
        }
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("cluster.lock"))?;
        lock.lock()?;
        let path = root.join("cluster.json");
        if path.try_exists()? {
            let saved: Managed = serde_json::from_slice(&fs::read(path)?)?;
            let cluster = saved.start(None)?;
            *LAST.lock().unwrap() = Some((root.to_owned(), Instant::now(), cluster.clone()));
            return Ok(cluster);
        }
        ensure!(
            create,
            "missing PostgreSQL cluster metadata. Restore the original cluster before reconnecting"
        );
        let runtime = if std::env::var("TAKO_SYSTEM_SERVICES").as_deref() == Ok("1") {
            "roka-oci"
        } else if Command::new("docker")
            .arg("info")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            "docker"
        } else if Command::new("podman")
            .arg("info")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            "podman"
        } else {
            bail!(
                "Start Docker or rootless Podman, or set TAKO_POSTGRES_URL to a local PostgreSQL 19 writer"
            )
        };
        let saved = Managed {
            container: format!("tako-pg-{}", &crate::generate_token()[..20]),
            password: crate::generate_token(),
            runtime: runtime.into(),
        };
        let result = saved.start(Some(&path))?;
        *LAST.lock().unwrap() = Some((root.to_owned(), Instant::now(), result.clone()));
        Ok(result)
    }

    pub async fn connect(&self, role: &str, password: &str, database: &str) -> Result<Client> {
        let (client, connection) = Config::new()
            .host(self.address.ip().to_string())
            .port(self.address.port())
            .user(role)
            .password(password)
            .dbname(database)
            .connect_timeout(Duration::from_secs(4))
            .ssl_mode(tokio_postgres::config::SslMode::Disable)
            .connect(NoTls)
            .await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(client)
    }

    pub async fn admin(&self) -> Result<Client> {
        let start = Instant::now();
        loop {
            match self.connect(&self.user, &self.password, "postgres").await {
                Ok(client) => {
                    let version: i32 = client
                        .query_one("select current_setting('server_version_num')::int", &[])
                        .await?
                        .get(0);
                    ensure!(version / 10000 == 19, "Tako requires PostgreSQL 19");
                    return Ok(client);
                }
                Err(_) if self.container.is_some() && start.elapsed() < Duration::from_secs(15) => {
                    tokio::time::sleep(Duration::from_millis(200)).await
                }
                Err(e) => return Err(e.context("connect to PostgreSQL writer")),
            }
        }
    }
}
