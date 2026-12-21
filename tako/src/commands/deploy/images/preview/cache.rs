//! Only the installer mounts a writable package volume. Keep the usage
//! record and lock outside that volume, where lifecycle scripts can't edit it.
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use tako_compose::{docker_command, engine_output};

const IDLE: Duration = Duration::from_secs(48 * 3600);

pub(super) struct PackageCache {
    pub mount: String,
    lock: File,
}

impl Drop for PackageCache {
    fn drop(&mut self) {
        let _ = self.lock.set_modified(SystemTime::now());
        let _ = self.lock.unlock();
    }
}

async fn directory() -> Result<PathBuf, String> {
    // `docker context use` can switch daemons without changing the environment.
    // Aliases for the same daemon must also share the same volume lock.
    let mut info = docker_command();
    info.args(["info", "--format", "{{.ID}}"]);
    let output = engine_output(info, Duration::from_secs(10)).await?;
    let engine = output.trim_ascii();
    if engine.is_empty() || engine == b"<no value>" {
        return Err("Docker did not report a daemon ID for the preview cache".into());
    }
    let dir = crate::paths::tako_cache_dir()
        .map_err(|e| e.to_string())?
        .join("preview-volumes")
        .join(hex::encode(Sha256::digest(engine)));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

pub(super) async fn acquire(
    project: &Path,
    user: &str,
    architecture: &str,
) -> Result<PackageCache, String> {
    let dir = directory().await?;
    collect(&dir).await;
    let key = Sha256::new()
        .chain_update(super::super::package_cache_scope(project))
        .chain_update([0])
        .chain_update(user)
        .chain_update([0])
        .chain_update(architecture)
        .finalize();
    let id = hex::encode(key);
    let marker = dir.join(&id);
    loop {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&marker)
            .map_err(|e| e.to_string())?;
        match lock.try_lock() {
            Ok(()) => {
                // An older lease may have been collected between open and lock.
                if lock.metadata().map_err(|e| e.to_string())?.nlink() == 0 {
                    continue;
                }
                lock.set_modified(SystemTime::now())
                    .map_err(|e| e.to_string())?;
                return Ok(PackageCache {
                    mount: format!(
                        "type=volume,src=tako-preview-cache-{id},dst=/tako/cache,volume-nocopy"
                    ),
                    lock,
                });
            }
            Err(TryLockError::WouldBlock) => {
                tako_compose::check_cancellation().map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(TryLockError::Error(error)) => return Err(error.to_string()),
        }
    }
}

// Docker reports decimal human-readable sizes for volumes. Only charge
// volumes for which this client has a usage record.
fn docker_bytes(raw: &str) -> Option<u64> {
    let (amount, unit) = raw.split_at(raw.find(|c: char| c.is_ascii_alphabetic())?);
    let scale = match unit {
        "B" => 1.,
        "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((amount.parse::<f64>().ok()? * scale) as u64)
}

async fn volume_sizes() -> HashMap<String, u64> {
    let mut usage = docker_command();
    usage.args([
        "system",
        "df",
        "--verbose",
        "--format",
        "{{range .Volumes}}{{.Name}} {{println .Size}}{{end}}",
    ]);
    let output = engine_output(usage, Duration::from_secs(10))
        .await
        .unwrap_or_default();
    String::from_utf8_lossy(&output)
        .lines()
        .filter_map(|line| {
            let (key, size) = line.strip_prefix("tako-preview-cache-")?.split_once(' ')?;
            Some((key.to_owned(), docker_bytes(size)?))
        })
        .collect()
}

async fn collect(dir: &Path) {
    // Scanning every Docker volume is expensive. Coalesce checks from bursts
    // of previews, including concurrent clients in other worktrees.
    let stamp = dir.join(".sweep");
    let Ok(sweep) = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(stamp)
    else {
        return;
    };
    if sweep.try_lock().is_err()
        || sweep
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|used| used.elapsed().unwrap_or_default() < Duration::from_secs(300))
    {
        return;
    }
    let _ = sweep.set_modified(SystemTime::now());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let sizes = volume_sizes().await;
    let mut candidates = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(used) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let size = sizes.get(&id).copied().unwrap_or_default();
        total = total.saturating_add(size);
        candidates.push((used, id, size));
    }
    let target = if total >= 4 << 30 { 3 << 30 } else { total };
    candidates.sort_by_key(|(used, ..)| *used);
    for (used, id, size) in candidates {
        if used.elapsed().unwrap_or_default() < IDLE && total <= target {
            break;
        }
        let marker = dir.join(&id);
        let Ok(lock) = File::open(&marker) else {
            continue;
        };
        if lock.try_lock().is_err() || lock.metadata().and_then(|m| m.modified()).ok() != Some(used)
        {
            continue;
        }
        let mut remove = docker_command();
        remove.args(["volume", "rm", &format!("tako-preview-cache-{id}")]);
        let result = engine_output(remove, Duration::from_secs(10)).await;
        if result.is_ok() || result.is_err_and(|error| error.contains("no such volume")) {
            let _ = fs::remove_file(marker);
            total = total.saturating_sub(size);
        }
    }
}
