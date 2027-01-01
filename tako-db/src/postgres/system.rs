//! Installed servers use the same rootless runtime as project containers.
//! The instance owns its volume. Task IDs and loopback ports are disposable.
use super::{
    Identity,
    cluster::{Cluster, IMAGE, Managed, write_private},
};
use anyhow::{Context, Result, ensure};
use roka_oci::{
    client,
    service::{Mount, Network, PublishedPort, Secret, Service},
};
use serde_json::Value;
use std::{fs, path::Path};

const GRACE: u64 = 90;
const DATA: &str = "/var/lib/postgresql";
fn runtime(error: String) -> anyhow::Error {
    anyhow::anyhow!("PostgreSQL runtime: {error}")
}

fn service(instance: &str, role: &str) -> Service {
    let name = format!("{instance}-{role}-{}", &crate::generate_token()[..12]);
    let mut task = Service::new(IMAGE, Some(&name));
    task.labels.extend([
        ("sh.tako.managed".into(), "true".into()),
        ("sh.tako.kind".into(), "system".into()),
        ("sh.tako.system.instance".into(), instance.into()),
        ("sh.tako.service".into(), role.into()),
        ("sh.tako.version".into(), IMAGE.into()),
    ]);
    task.networks.push(Network {
        internal: true,
        ..Network::named(instance.into())
    });
    task.volume_project = Some(instance.into());
    task.cap_drop.push("ALL".into());
    task.umask = Some(0o077);
    task
}

fn data_mount(instance: &str) -> Mount {
    Mount::Volume {
        source: format!("{instance}_data"),
        target: DATA.into(),
        read_only: false,
        nocopy: false,
    }
}

fn writer(instance: &str) -> Service {
    let mut task = service(instance, "postgres");
    task.mounts.push(data_mount(instance));
    task.networks[0].aliases.push("writer".into());
    task.ports.push(PublishedPort {
        host: None,
        target: 5432,
    });
    task.program.entrypoint = Some(vec!["/usr/bin/tini".into(), "--".into()]);
    task.program.command = [
        "postgres",
        "-c",
        "listen_addresses=*",
        "-c",
        "shared_preload_libraries=pg_stat_statements",
        "-c",
        "shared_buffers=128MB",
        "-c",
        "jit=off",
    ]
    .map(String::from)
    .into();
    task.restart = Some("unless-stopped".into());
    // Direct PostgreSQL (without Patroni) uses SIGINT for a fast, clean
    // checkpoint even with idle clients. tini forwards it to the postmaster.
    task.stop_signal = Some("SIGINT".into());
    task.stop_timeout = Some(GRACE);
    task.limits.shm_size = Some("256m".into());
    task.limits.memory = Some("1536m".into());
    task.limits.pids = Some("256".into());
    task.health.command = Some(vec![
        "pg_isready".into(),
        "-q".into(),
        "-U".into(),
        "postgres".into(),
    ]);
    task.health.interval = Some("10s".into());
    task.health.timeout = Some("4s".into());
    task
}

fn bootstrap(saved: &Managed) -> Service {
    let mut task = service(&saved.container, "initdb");
    task.mounts.push(data_mount(&saved.container));
    task.secrets.push(Secret {
        target: "/run/init-password".into(),
        value: saved.password.clone(),
        uid: 999,
        gid: 999,
        mode: 0o400,
    });
    task.program.entrypoint = Some(vec!["/bin/sh".into(), "-ec".into()]);
    task.program.command = vec![
        r#"
        test ! -e "$PGDATA/PG_VERSION"
        initdb -D "$PGDATA" --locale=C.UTF-8 --encoding=UTF8 --data-checksums \
          --auth-host=scram-sha-256 --auth-local=peer --pwfile=/run/init-password
        echo 'host all all all scram-sha-256' >> "$PGDATA/pg_hba.conf"
    "#
        .into(),
    ];
    task
}

async fn job(mut task: Service) -> Result<()> {
    task.job = true;
    let id = client::create(task).await.map_err(runtime)?;
    let result = async {
        client::start(&id).await.map_err(runtime)?;
        ensure!(
            client::wait(&id).await.map_err(runtime)? == 0,
            "PostgreSQL job failed"
        );
        Ok(())
    }
    .await;
    let removed = client::remove(&id).await.map_err(runtime);
    result.and(removed)
}

fn connection(saved: &Managed, task: &Value) -> Result<Cluster> {
    let port = &task["ports"][0];
    let host = port["host"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .context("missing PostgreSQL listener")?;
    ensure!(
        port["target"] == 5432 && host > 0,
        "invalid PostgreSQL listener"
    );
    Ok(Cluster {
        address: ([127, 0, 0, 1], host).into(),
        user: "postgres".into(),
        password: saved.password.clone(),
        container: Some(("roka-oci".into(), saved.container.clone())),
    })
}

async fn fetch() -> Result<()> {
    if client::inspect_image(IMAGE).await.is_err() {
        let id = client::pull(IMAGE, None).await.map_err(runtime)?;
        // Pull returns the platform config ID. Create resolves local aliases.
        client::image_tag(&id, IMAGE).await.map_err(runtime)?;
    }
    Ok(())
}

fn id(task: &Value) -> Result<&str> {
    task["id"].as_str().context("missing PostgreSQL task ID")
}

struct Writers<'a> {
    active: Option<&'a Value>,
    candidate: Option<&'a Value>,
}

fn writers<'a>(tasks: &'a [Value], instance: &str) -> Result<Writers<'a>> {
    let mut active = None;
    let mut candidate = None;
    for task in tasks {
        let mount = &task["mounts"][0];
        ensure!(
            mount["kind"] == "volume"
                && mount["target"] == DATA
                && mount["source"] == format!("{instance}_data"),
            "unexpected PostgreSQL storage"
        );
        if task["running"] == true || task["state"] == "restarting" {
            ensure!(
                active.replace(task).is_none(),
                "multiple active PostgreSQL tasks"
            );
        }
        if task["labels"]["sh.tako.version"] == IMAGE {
            ensure!(
                candidate.replace(task).is_none(),
                "duplicate PostgreSQL version"
            );
        }
    }
    Ok(Writers { active, candidate })
}

// Called under cluster.lock. Finish interrupted replacements by inspecting
// both tasks. Never bootstrap an existing cluster or run two writers.
pub(super) async fn start(
    saved: &Managed,
    initialize: Option<&Path>,
    upgrade: bool,
) -> Result<Cluster> {
    let instance = &saved.container;
    let tasks = client::list(&[
        "sh.tako.kind=system".into(),
        "sh.tako.service=postgres".into(),
        format!("sh.tako.system.instance={instance}"),
    ])
    .await
    .map_err(runtime)?;
    if let Some(path) = initialize {
        ensure!(tasks.is_empty(), "PostgreSQL instance already exists");
        fetch().await?;
        job(bootstrap(saved)).await?;
        write_private(path, saved)?;
    }
    let Writers { active, candidate } = writers(&tasks, instance)?;
    if let Some(current) = active
        && (!upgrade || current["labels"]["sh.tako.version"] == IMAGE)
    {
        let cluster = connection(saved, current)?;
        if upgrade {
            cluster.admin().await?;
            retire(&tasks, id(current)?).await?;
        }
        return Ok(cluster);
    }
    // Preparing the task resolves the image, network and volume before
    // interrupting any active sessions. A failed pull leaves the writer up.
    let next = if let Some(task) = candidate {
        id(task)?.to_owned()
    } else {
        fetch().await?;
        client::create(writer(instance)).await.map_err(runtime)?
    };
    let previous = active.or_else(|| tasks.iter().find(|t| t["id"] != next));
    if let Some(current) = active {
        client::stop(id(current)?, GRACE).await.map_err(runtime)?;
    }
    let result: Result<Cluster> = async {
        client::start(&next).await.map_err(runtime)?;
        let task = client::inspect(&next).await.map_err(runtime)?;
        let cluster = connection(saved, &task)?;
        cluster.admin().await?;
        Ok(cluster)
    }
    .await;
    match result {
        Ok(cluster) => {
            retire(&tasks, &next).await?;
            Ok(cluster)
        }
        Err(error) => {
            // A timeout is ambiguous. Confirm the replacement is gone
            // before allowing the previous writer to touch this volume.
            client::stop(&next, GRACE).await.map_err(runtime)?;
            client::remove(&next).await.map_err(runtime)?;
            if let Some(old) = previous {
                client::start(id(old)?).await.map_err(runtime)?;
                connection(saved, old)?.admin().await?;
            }
            Err(error.context("could not activate PostgreSQL service"))
        }
    }
}

async fn retire(tasks: &[Value], keep: &str) -> Result<()> {
    for old in tasks {
        if id(old)? != keep {
            client::remove(id(old)?).await.map_err(runtime)?;
        }
    }
    Ok(())
}

// The runtime will only mount service-owned 0700 volume directories.
fn transfer_volume(root: &Path, instance: &str) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = tempfile::Builder::new()
        .prefix(&format!("{instance}_transfer-"))
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir.path().join("_data"))?;
    Ok(dir)
}

// Use the tools from the pinned image. A private transfer volume avoids
// putting large dumps through the runtime's bounded diagnostics protocol.
pub(super) async fn transfer(
    instance: &str,
    identity: &Identity,
    restore: bool,
    mut file: fs::File,
    flags: &[&str],
) -> Result<()> {
    fetch().await?;
    let dir = transfer_volume(&roka_oci::volume_root(), instance)?;
    let dump = dir.path().join("_data/dump");
    if restore {
        std::io::copy(&mut file, &mut fs::File::create(&dump)?)?;
    }
    let tool = if restore { "pg_restore" } else { "pg_dump" };
    let mut task = service(instance, tool);
    // Container UID 0 maps to the unprivileged runtime owner. It can only
    // access this temporary volume, never the writer's data directory.
    task.user = Some("0:0".into());
    task.mounts.push(Mount::Volume {
        source: dir.path().file_name().unwrap().to_str().unwrap().into(),
        target: "/transfer".into(),
        read_only: restore,
        nocopy: true,
    });
    let name = identity.name();
    task.secrets.push(Secret {
        target: "/run/pgpass".into(),
        value: format!("writer:5432:{name}:{name}:{}\n", identity.password),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    task.env.push(("PGPASSFILE".into(), "/run/pgpass".into()));
    task.program.entrypoint = Some(vec![tool.into()]);
    task.program.command = ["-h", "writer", "-w", "-U", &name, "-d", &name]
        .map(String::from)
        .into();
    task.program
        .command
        .extend(flags.iter().copied().map(String::from));
    if !restore {
        task.program.command.push("-f".into());
    }
    task.program.command.push("/transfer/dump".into());
    job(task).await?;
    if !restore {
        std::io::copy(&mut fs::File::open(dump)?, &mut file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const INSTANCE: &str = "tako-pg-1234567890abcdef1234";

    #[test]
    fn dump_volume_is_private_and_removed_after_transfer() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = transfer_volume(root.path(), INSTANCE).unwrap();
        let path = dir.path().to_path_buf();
        for item in [&path, &path.join("_data")] {
            assert_eq!(item.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn matching_versions_reuse_the_writer_and_staged_upgrades_keep_one_active_task() {
        let task = |id: &str, version: &str, running: bool| {
            json!({
                "id":id, "running":running, "labels":{"sh.tako.version":version},
                "ports":[{"target":5432,"host":15001}],
                "mounts":[{"kind":"volume","source":format!("{INSTANCE}_data"),"target":DATA}]
            })
        };
        let same = [task("current", IMAGE, true)];
        let plan = writers(&same, INSTANCE).unwrap();
        assert_eq!(plan.active, plan.candidate);
        let staged = [task("old", "previous", true), task("new", IMAGE, false)];
        let plan = writers(&staged, INSTANCE).unwrap();
        assert_eq!(plan.active.unwrap()["id"], "old");
        assert_eq!(plan.candidate.unwrap()["id"], "new");
        assert!(writers(&staged, "different").is_err());
        assert!(
            writers(
                &[task("a", "previous", true), task("b", IMAGE, true)],
                INSTANCE
            )
            .is_err()
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn runtime_accepts_private_bootstrap_and_fast_shutdown_on_a_shared_volume() {
        use roka_oci::spec::Spec;
        let saved = Managed {
            container: INSTANCE.into(),
            password: "only-in-the-mounted-file".into(),
            runtime: "roka-oci".into(),
        };
        let init = bootstrap(&saved);
        assert!(!init.program.command.join(" ").contains(&saved.password));
        assert!(init.env.is_empty());
        assert_eq!(init.secrets[0].value, saved.password);
        let init = Spec::try_from(init).unwrap();
        let service = writer(INSTANCE);
        assert_eq!(service.stop_signal.as_deref(), Some("SIGINT"));
        assert_eq!(service.stop_timeout, Some(90));
        assert!(service.secrets.is_empty());
        assert!(service.networks[0].internal);
        assert_eq!(service.ports[0].host, None);
        let spec = Spec::try_from(service).unwrap();
        assert_eq!(spec.mounts[0].source, init.mounts[0].source);
        assert_eq!(spec.labels["sh.tako.version"], IMAGE);
        let mut spoof = writer(INSTANCE);
        spoof.labels.retain(|(key, _)| key != "sh.tako.kind");
        spoof
            .labels
            .push(("sh.tako.compose.project".into(), INSTANCE.into()));
        assert!(Spec::try_from(spoof).is_err());
    }
}
