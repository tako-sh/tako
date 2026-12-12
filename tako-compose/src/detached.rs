//! HTTP instances and workflow workers outlive their server-side observers.
//! Only explicit removal, always by immutable ID, ends a detached generation.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tako_core::bootstrap::{
    CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, TAKO_BOOTSTRAP_DATA_ENV,
};
use tokio::process::Child;

use crate::service_env::{self, ServiceEnv, podman_command};

const GENERATION: &str = "sh.tako.detached";
const SECRETS: &str = "sh.tako.detached.secrets";
const PROJECT: &str = "tako-instance";
const TIMEOUT: Duration = Duration::from_secs(30);

// Deliberately no Debug. Neither the SDK token nor the application's
// environment is included in Podman's labels or diagnostics.
#[derive(Deserialize)]
pub struct Container {
    pub id: String,
    pub labels: HashMap<String, String>,
    pub running: bool,
    pub exit_code: i32,
    pub pid: u32,
    pub started_at: i64,
    #[serde(skip)]
    pub token: Option<String>,
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
}

fn task_dir(root: &Path, generation: &str) -> Option<PathBuf> {
    if generation.len() != 24 || !generation.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let path = root.join(format!("tako-task-{generation}"));
    let meta = path.symlink_metadata().ok()?;
    (meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o700)
        .then_some(path)
}

#[derive(Deserialize)]
struct Token {
    token: String,
}

fn prepare(
    args: &[impl AsRef<OsStr>],
    env: &HashMap<String, String>,
    name: &str,
    labels: &HashMap<String, String>,
    root: &Path,
) -> Result<(Vec<String>, ServiceEnv, tempfile::TempDir), String> {
    let mut args = args
        .iter()
        .map(|arg| {
            arg.as_ref()
                .to_str()
                .map(str::to_owned)
                .ok_or("Invalid Podman argument")
        })
        .collect::<Result<Vec<_>, _>>()?;
    if args.get(1..3).is_none_or(|v| v != ["container", "create"]) {
        return Err("Expected detached Podman container create".into());
    }
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or("Missing Podman image")?;
    let mut flags = vec![];
    if let Some(existing) = args[..end]
        .iter()
        .find_map(|arg| arg.strip_prefix("--name="))
    {
        if existing != name {
            return Err("Inconsistent detached container name".into());
        }
    } else {
        flags.push(format!("--name={name}"));
    }
    for (key, value) in labels {
        if !key.starts_with("sh.tako.") || key.starts_with(GENERATION) || key.contains('=') {
            return Err("Invalid detached container label".into());
        }
        let label = format!("--label={key}={value}");
        if !args[..end].contains(&label) {
            flags.push(label);
        }
    }

    // Use a fresh namespace BEFORE claiming a deterministic replica name.
    // Concurrent attempts cannot overwrite or remove a winner's secrets.
    let directory = tempfile::Builder::new()
        .prefix("tako-task-")
        .rand_bytes(24)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|e| format!("Create private container runtime directory: {e}"))?;
    let generation = directory
        .path()
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix("tako-task-"))
        .ok_or("Invalid task directory")?;
    flags.push(format!("--label={GENERATION}={generation}"));
    let mut transport = ServiceEnv::default();
    for (key, value) in env {
        if key != TAKO_BOOTSTRAP_DATA_ENV {
            transport.insert(&mut flags, PROJECT, generation, key, value, false)?;
            continue;
        }
        let token = serde_json::from_str::<Token>(value)
            .map_err(|_| "Invalid SDK bootstrap envelope")?
            .token;
        crate::write_private(&directory.path().join("token"), token.as_bytes())?;
        if value.len() <= CONTAINER_BOOTSTRAP_INLINE_LIMIT {
            transport.secret(
                &mut flags,
                PROJECT,
                generation,
                value,
                &format!("type=env,target={key}"),
            )?;
        } else {
            // Podman secrets are capped at 511999 bytes. Preserve the SDK's
            // larger file transport and bind only the file, never its parent.
            flags.push(
                service_env::bootstrap_mount(directory.path(), value).map_err(|e| e.to_string())?,
            );
            transport.insert(
                &mut flags,
                PROJECT,
                generation,
                key,
                CONTAINER_BOOTSTRAP_MARKER,
                false,
            )?;
        }
    }
    flags.push(format!("--label={SECRETS}={}", transport.secrets.len()));
    args.splice(3..3, flags);
    Ok((args, transport, directory))
}

pub async fn start(
    args: &[impl AsRef<OsStr>],
    env: &HashMap<String, String>,
    name: &str,
    labels: &HashMap<String, String>,
) -> Result<String, String> {
    let (args, transport, directory) = prepare(args, env, name, labels, &runtime_dir())?;
    let id = transport.execute(&args).await?;
    // Bind the private identity to Podman's immutable ID. Labels alone
    // (including any inherited from an image) cannot grant token access.
    if let Err(error) = crate::write_private(&directory.path().join("owner"), id.as_bytes()) {
        remove(&id, 0)
            .await
            .map_err(|e| format!("{error}. Cleanup failed: {e}"))?;
        return Err(error);
    }
    let _ = directory.keep();
    if let Err(error) = crate::start_detached(&id).await {
        remove(&id, 0)
            .await
            .map_err(|e| format!("{error}. Cleanup failed: {e}"))?;
        return Err(error);
    }
    Ok(id)
}

pub(crate) fn validate_id(id: &str) -> io::Result<()> {
    if id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(io::Error::other("Expected a full Podman container ID"))
    }
}

async fn metadata(id: &str) -> io::Result<Option<Container>> {
    validate_id(id)?;
    // Never request Config.Env, health logs or the full inspect response.
    let format = r#"{"id":{{json .ID}},"labels":{{json .Config.Labels}},"running":{{json .State.Running}},"exit_code":{{json .State.ExitCode}},"pid":{{json .State.Pid}},"started_at":{{.State.StartedAt.Unix}}}"#;
    // Cleanup needs to work even when preparation has been cancelled.
    let output = tokio::time::timeout(
        TIMEOUT,
        podman_command()
            .args(["container", "inspect", "--format", format, "--", id])
            .output(),
    )
    .await
    .map_err(|_| io::Error::other("Timed out inspecting container"))??;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        if message.contains("no such") || message.contains("no container with") {
            return Ok(None);
        }
        return Err(io::Error::other(
            "Could not inspect detached Podman container",
        ));
    }
    let item = serde_json::from_slice::<Container>(&output.stdout)
        .map_err(|_| io::Error::other("Invalid detached container metadata"))?;
    if item.id != id {
        return Err(io::Error::other("Unexpected detached container ID"));
    }
    Ok(Some(item))
}

pub async fn inspect(id: &str) -> Result<Option<Container>, String> {
    let Some(mut item) = metadata(id).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if let Some(directory) = item
        .labels
        .get(GENERATION)
        .and_then(|generation| task_dir(&runtime_dir(), generation))
        && std::fs::read_to_string(directory.join("owner")).is_ok_and(|owner| owner == id)
    {
        match std::fs::read_to_string(directory.join("token")) {
            Ok(token) => item.token = Some(token),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("Read detached SDK identity: {e}")),
        }
    }
    Ok(Some(item))
}

/// The scope labels include the server's data path, the role and, for a
/// worker, the replica identity. Recheck exact values before adopting.
pub async fn list(labels: &HashMap<String, String>) -> Result<Vec<Container>, String> {
    let mut command = podman_command();
    command.args(["container", "ls", "--all", "--quiet", "--no-trunc"]);
    for (key, value) in labels {
        command.arg("--filter").arg(format!("label={key}={value}"));
    }
    let output = crate::engine_output(command, TIMEOUT).await?;
    let mut containers = vec![];
    for id in String::from_utf8(output)
        .map_err(|_| "Invalid Podman IDs")?
        .split_whitespace()
    {
        if let Some(item) = inspect(id).await?
            && labels
                .iter()
                .all(|(key, value)| item.labels.get(key) == Some(value))
        {
            containers.push(item);
        }
    }
    Ok(containers)
}

/// Only this Podman client is killed on drop. The container stays detached.
pub async fn logs(id: &str) -> io::Result<Child> {
    validate_id(id)?;
    podman_command()
        .args(["logs", "--follow", "--tail", "100", "--", id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

pub async fn wait(id: &str) -> io::Result<i32> {
    validate_id(id)?;
    let output = podman_command().args(["wait", "--", id]).output().await?;
    if !output.status.success() {
        return Err(io::Error::other("Podman container wait failed"));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|_| io::Error::other("Invalid Podman container exit code"))
}

/// Ask a worker to drain without starting Podman's forced-stop timer.
pub async fn terminate(id: &str) -> io::Result<()> {
    validate_id(id)?;
    service_env::cleanup(&["kill", "--signal=TERM", "--", id], TIMEOUT).await
}

pub async fn remove(id: &str, grace_seconds: u64) -> io::Result<()> {
    let Some(item) = metadata(id).await? else {
        return Ok(());
    };
    service_env::remove_container(id, grace_seconds).await?;
    if let Some(generation) = item.labels.get(GENERATION) {
        if let Some(directory) = task_dir(&runtime_dir(), generation) {
            if std::fs::read_to_string(directory.join("owner")).is_ok_and(|owner| owner != id) {
                return Ok(());
            }
            match std::fs::remove_dir_all(directory) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => (),
            }
        }
        let count = item
            .labels
            .get(SECRETS)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        service_env::remove_generation_secrets(PROJECT, generation, count).await?;
    }
    Ok(())
}
