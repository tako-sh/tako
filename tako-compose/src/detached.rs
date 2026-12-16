//! HTTP instances and workflow workers outlive their server-side observers.
//! Only explicit removal, always by immutable ID, ends a detached generation.

use crate::{Service, service_env};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV;
use tako_oci::client;

const GENERATION: &str = "sh.tako.detached";
// Deliberately no Debug. Neither the SDK token nor the application's
// environment is included in the runtime's labels or diagnostics.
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
    service: &mut Service,
    env: &HashMap<String, String>,
    name: &str,
    labels: &HashMap<String, String>,
    root: &Path,
) -> Result<tempfile::TempDir, String> {
    if service
        .name
        .as_deref()
        .is_some_and(|existing| existing != name)
        || service.job
    {
        return Err("Inconsistent detached container request".into());
    }
    service.name = Some(name.to_owned());
    for (key, value) in labels {
        if !key.starts_with("sh.tako.") || key.starts_with(GENERATION) || key.contains('=') {
            return Err("Invalid detached container label".into());
        }
        if let Some((_, existing)) = service.labels.iter().find(|(k, _)| k == key) {
            if existing != value {
                return Err("Conflicting detached container label".into());
            }
        } else {
            service.labels.push((key.clone(), value.clone()));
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
    service.labels.push((GENERATION.into(), generation.into()));
    if let Some(value) = env.get(TAKO_BOOTSTRAP_DATA_ENV) {
        let token = serde_json::from_str::<Token>(value)
            .map_err(|_| "Invalid SDK bootstrap envelope")?
            .token;
        crate::write_private(&directory.path().join("token"), token.as_bytes())?;
    }
    service_env::prepare(service, env)?;
    Ok(directory)
}

pub async fn start(
    mut service: Service,
    env: &HashMap<String, String>,
    name: &str,
    labels: &HashMap<String, String>,
) -> Result<String, String> {
    let directory = prepare(&mut service, env, name, labels, &runtime_dir())?;
    let id = client::create(service).await?;
    // Bind the private identity to the runtime's immutable ID. Labels alone
    // (including any inherited from an image) cannot grant token access.
    if let Err(error) = crate::write_private(&directory.path().join("owner"), id.as_bytes()) {
        remove(&id, 0)
            .await
            .map_err(|e| format!("{error}. Cleanup failed: {e}"))?;
        return Err(error);
    }
    let _ = directory.keep();
    if let Err(error) = client::start(&id).await {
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
        Err(io::Error::other("Expected a full runtime container ID"))
    }
}

async fn metadata(id: &str) -> io::Result<Option<Container>> {
    validate_id(id)?;
    let value = client::inspect(id).await.map_err(io::Error::other)?;
    if value.is_null() {
        return Ok(None);
    }
    let item: Container = serde_json::from_value(value).map_err(io::Error::other)?;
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
    let filters = labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>();
    let mut containers = Vec::new();
    for metadata in client::list(&filters).await? {
        let id = metadata["id"].as_str().ok_or("Missing task ID")?;
        if let Some(item) = inspect(id).await?
            && labels
                .iter()
                .all(|(key, value)| item.labels.get(key) == Some(value))
        {
            containers.push(item)
        }
    }
    Ok(containers)
}

pub async fn logs(id: &str) -> io::Result<crate::LogFollower> {
    validate_id(id)?;
    crate::LogFollower::new(&[id.into()])
        .await
        .map_err(io::Error::other)
}

pub async fn wait(id: &str) -> io::Result<i32> {
    validate_id(id)?;
    client::wait(id).await.map_err(io::Error::other)
}

pub async fn terminate(id: &str) -> io::Result<()> {
    validate_id(id)?;
    client::terminate(id).await.map_err(io::Error::other)
}

pub async fn remove(id: &str, grace_seconds: u64) -> io::Result<()> {
    let Some(item) = metadata(id).await? else {
        return Ok(());
    };
    client::stop(id, grace_seconds)
        .await
        .map_err(io::Error::other)?;
    client::remove(id).await.map_err(io::Error::other)?;
    if let Some(generation) = item.labels.get(GENERATION)
        && let Some(directory) = task_dir(&runtime_dir(), generation)
    {
        if std::fs::read_to_string(directory.join("owner")).is_ok_and(|owner| owner != id) {
            return Ok(());
        }
        match std::fs::remove_dir_all(directory) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => (),
        }
    }
    Ok(())
}
