//! Per-activation installs are derived data. Keep the pointer beside the
//! expanded release so compaction drops it without changing the archive.
use crate::app_command::ReleaseManifest;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::Path;
use tako_compose::ServiceRole;
use tako_core::container::{INSTALL_CACHE_ENV, image_install};
use tako_oci::client;
use tokio::sync::Mutex;

pub(crate) const MARKER: &str = ".tako-install";
/// Hold this only while publishing a layer or collecting unreferenced layers.
/// A cold start can repair an installation outside the management lock.
pub(crate) static COLLECTION: Mutex<()> = Mutex::const_new(());

pub(crate) fn read_key(root: &Path) -> Result<Option<String>, String> {
    read_record(&root.join(MARKER))
}

/// A cold-start repair belongs to the committed generation. A subsequent
/// candidate for the same version can fail before it replaces that generation.
pub(crate) fn repair_marker(root: &Path, key: &str) -> Result<std::path::PathBuf, String> {
    tako_compose::image_bundle::validate_image_id(&format!("sha256:{key}"))?;
    Ok(root.join(format!(".tako-repair-{key}")))
}

pub(crate) fn read_record(path: &Path) -> Result<Option<String>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match file {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Read installation record: {e}")),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() != 64 {
        return Err("Invalid installation record".into());
    }
    let key = io::read_to_string(file).map_err(|e| e.to_string())?;
    tako_compose::image_bundle::validate_image_id(&format!("sha256:{key}"))?;
    Ok(Some(key))
}

pub(crate) async fn publish(marker: &Path, id: &str) -> Result<(), String> {
    let root = marker.parent().ok_or("Invalid installation marker path")?;
    let mut record = tempfile::NamedTempFile::new_in(root).map_err(|e| e.to_string())?;
    record.write_all(id.as_bytes()).map_err(|e| e.to_string())?;
    record.as_file().sync_all().map_err(|e| e.to_string())?;
    let _guard = COLLECTION.lock().await;
    client::commit_install(id).await?;
    record.persist(marker).map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) async fn ensure(
    marker: &Path,
    manifest: &ReleaseManifest,
    image: &str,
    inspect: &serde_json::Value,
    data_path: &str,
    fresh: bool,
) -> Result<Option<String>, String> {
    let command = match &manifest.install {
        Some(command) => command.clone(),
        None => image_install(inspect)?,
    };
    if command.is_empty() {
        return Ok(None);
    }
    // Serialize concurrent cold starts, including workers. Contention is
    // limited to installations, never the regular request path.
    static LOCKS: [Mutex<()>; 64] = [const { Mutex::const_new(()) }; 64];
    let mut hash = DefaultHasher::new();
    data_path.hash(&mut hash);
    let _lock = LOCKS[hash.finish() as usize % LOCKS.len()].lock().await;
    let scope = tako_oci::install_scope(data_path);
    if !fresh
        && let Some(key) = read_record(marker)?
        && client::has_install(&key, image, &scope).await?
    {
        return Ok(Some(key));
    }
    let name = format!("tako-install-{}", nanoid::nanoid!(16));
    let mut service = tako_compose::single_service(
        image,
        ServiceRole::Install {
            name: &name,
            command: &command,
            cache: &scope,
        },
        &manifest.container_options,
        &Default::default(),
        None,
        None,
        tako_spawn::APP_DATA_UMASK,
    )?;
    service.env = INSTALL_CACHE_ENV
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
    let (outcome, id) = crate::release_command::run_job(service, Some(marker)).await?;
    if outcome.timed_out {
        return Err("Dependency installation timed out".into());
    }
    if !outcome.succeeded() {
        let details = if outcome.stderr.is_empty() {
            outcome.stdout
        } else {
            outcome.stderr
        };
        return Err(format!(
            "Dependency installation failed (exit {}): {}",
            outcome.exit_code.unwrap_or(-1),
            details.trim()
        ));
    }
    Ok(Some(id))
}
