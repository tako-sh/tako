use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::tarwrite::HashingWriter;
use crate::{BuildError, Result};

const DEFAULT_MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn min_free_bytes() -> u64 {
    DEFAULT_MIN_FREE_BYTES
}

pub(crate) fn free_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        Some((stat.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub(crate) fn ensure_free_space(path: &Path, what: &str) -> Result<()> {
    let required = min_free_bytes();
    if required == 0 {
        return Ok(());
    }
    if let Some(free) = free_disk_bytes(path)
        && free < required
    {
        return Err(BuildError::new(format!(
            "{what}: {free} bytes free on {}; at least {required} bytes required",
            path.display()
        )));
    }
    Ok(())
}

pub const MEDIA_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
pub const MEDIA_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const MEDIA_TAR_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
pub const MEDIA_DOCKER_TAR_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
pub const MEDIA_DOCKER_TAR: &str = "application/vnd.docker.image.rootfs.diff.tar";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Layer {
    /// Digest of the uncompressed tar bytes (OCI diff_id).
    pub diff_id: String,
    /// Digest of the stored bytes (compressed or raw).
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

impl Layer {
    pub fn digest_hex(&self) -> Result<&str> {
        validate_digest(&self.digest)
    }

    pub fn diff_id_hex(&self) -> Result<&str> {
        validate_digest(&self.diff_id)
    }

    pub fn is_gzip(&self) -> bool {
        matches!(
            self.media_type.as_str(),
            MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP
        )
    }

    pub fn is_zstd(&self) -> bool {
        self.media_type == MEDIA_TAR_ZSTD
    }

    pub fn is_raw(&self) -> bool {
        matches!(self.media_type.as_str(), MEDIA_TAR | MEDIA_DOCKER_TAR)
    }
}

pub fn validate_digest(digest: &str) -> Result<&str> {
    let hex = digest.strip_prefix("sha256:").unwrap_or_default();
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(BuildError::new(format!("invalid sha256 digest '{digest}'")));
    }
    Ok(hex)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn from_env() -> Result<Self> {
        if let Some(path) = std::env::var_os("TAKO_BUILDER_STORE").filter(|v| !v.is_empty()) {
            return Self::new(PathBuf::from(path));
        }
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".cache"))
            })
            .unwrap_or_else(|| PathBuf::from(".tako-builder-cache"));
        Self::new(base.join("tako").join("builder"))
    }

    pub fn new(root: PathBuf) -> Result<Self> {
        let root = if root.is_absolute() {
            root
        } else {
            std::env::current_dir()?.join(root)
        };
        let store = Self { root };
        for dir in [
            "blobs/sha256",
            "refs",
            "runs",
            "lower",
            "tmp",
            "cache-mounts",
            "locks",
        ] {
            fs::create_dir_all(store.root.join(dir))?;
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs/sha256")
    }

    pub fn blob_path(&self, digest: &str) -> PathBuf {
        let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        self.blobs_dir().join(hex)
    }

    pub fn blob_exists(&self, lead: &Layer) -> bool {
        let Ok(hex) = lead.digest_hex() else {
            return false;
        };
        fs::metadata(self.blobs_dir().join(hex))
            .is_ok_and(|meta| meta.is_file() && meta.len() == lead.size)
    }

    /// Verify a cached blob's size and compressed content digest before reuse.
    pub fn verify_blob(&self, lead: &Layer) -> bool {
        let Ok(hex) = lead.digest_hex() else {
            return false;
        };
        let path = self.blobs_dir().join(hex);
        let Ok(meta) = fs::metadata(&path) else {
            return false;
        };
        if !meta.is_file() || meta.len() != lead.size {
            return false;
        }
        let Ok(mut file) = File::open(&path) else {
            return false;
        };
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buffer[..n]),
                Err(_) => return false,
            }
        }
        format!("sha256:{}", hex::encode(hasher.finalize())) == lead.digest
    }

    pub fn put_blob_bytes(&self, bytes: &[u8]) -> Result<(String, u64)> {
        let digest = format!("sha256:{}", sha256_hex(bytes));
        let hex = validate_digest(&digest)?.to_string();
        let target = self.blobs_dir().join(&hex);
        if fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64) {
            return Ok((digest, bytes.len() as u64));
        }
        let mut temp = NamedTempFile::new_in(self.blobs_dir())?;
        temp.write_all(bytes)?;
        temp.as_file().sync_data()?;
        match temp.persist_noclobber(&target) {
            Ok(_) => {}
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.error.into()),
        }
        Ok((digest, bytes.len() as u64))
    }

    pub fn read_blob_limited(&self, digest: &str, limit: u64) -> Result<Vec<u8>> {
        let path = self.blob_path(digest);
        let file = File::open(&path)
            .map_err(|e| BuildError::new(format!("read cached blob {}: {e}", path.display())))?;
        let meta = file.metadata()?;
        if meta.len() > limit {
            return Err(BuildError::new(format!(
                "blob {digest} exceeds {limit} bytes"
            )));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        let mut file = file;
        file.read_to_end(&mut bytes)?;
        if format!("sha256:{}", sha256_hex(&bytes)) != digest {
            return Err(BuildError::new(format!(
                "cached blob {digest} failed digest verification"
            )));
        }
        Ok(bytes)
    }

    pub fn open_blob(&self, digest: &str) -> Result<File> {
        let path = self.blob_path(digest);
        File::open(&path)
            .map_err(|e| BuildError::new(format!("open cached blob {}: {e}", path.display())))
    }

    /// Move a verified temporary file into the content-addressed store.
    pub fn install_blob_file(&self, temp: NamedTempFile, digest: &str, size: u64) -> Result<()> {
        let hex = validate_digest(digest)?.to_string();
        let target = self.blobs_dir().join(&hex);
        if let Ok(meta) = fs::metadata(&target) {
            if meta.is_file() && meta.len() == size {
                return Ok(());
            }
        }
        match temp.persist_noclobber(&target) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.error.into()),
        }
    }

    pub fn workdir(&self) -> Result<tempfile::TempDir> {
        tempfile::Builder::new()
            .prefix("build-")
            .tempdir_in(self.root.join("tmp"))
            .map_err(Into::into)
    }

    pub fn scratch_file(&self, prefix: &str) -> Result<(PathBuf, File)> {
        let dir = self.root.join("tmp");
        fs::create_dir_all(&dir)?;
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{prefix}-{}-{id}", std::process::id()));
        let file = File::options().write(true).create_new(true).open(&path)?;
        Ok((path, file))
    }

    /// Compress a raw layer tar into the blob store with Zstandard level 3.
    pub fn store_layer_from_tar(&self, tar_path: &Path, diff_id: &str) -> Result<Layer> {
        validate_digest(diff_id)?;
        let mut temp = NamedTempFile::new_in(self.blobs_dir())?;
        {
            let writer = HashingWriter::new(temp.as_file().try_clone()?);
            let mut encoder = zstd::stream::write::Encoder::new(writer, 3)?;
            let mut source = File::open(tar_path)?;
            io::copy(&mut source, &mut encoder)?;
            let writer = encoder.finish()?;
            let (mut file, digest, _) = writer.finish();
            file.flush()?;
            file.sync_all()?;
            let hex = hex::encode(digest);
            let size = fs::metadata(temp.path())?.len();
            let digest = format!("sha256:{hex}");
            let target = self.blobs_dir().join(&hex);
            if !fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == size) {
                match temp.persist_noclobber(&target) {
                    Ok(_) => {}
                    Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                        let _ = e.file.close();
                        temp = NamedTempFile::new_in(self.blobs_dir())?;
                        temp.path(); // keep variable live
                    }
                    Err(e) => return Err(e.error.into()),
                }
            } else {
                drop(temp);
            }
            // temp may have been moved into the store; no further use.
            return Ok(Layer {
                diff_id: diff_id.to_string(),
                digest,
                size,
                media_type: MEDIA_TAR_ZSTD.to_string(),
            });
        }
    }

    pub fn ref_path(&self, key: &str) -> PathBuf {
        self.root.join("refs").join(format!("{key}.json"))
    }

    pub fn read_ref<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let bytes = fs::read(self.ref_path(key)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn write_ref<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        write_json_atomic(&self.ref_path(key), value)
    }

    pub fn run_path(&self, key: &str) -> PathBuf {
        self.root.join("runs").join(format!("{key}.json"))
    }

    pub fn read_run(&self, key: &str) -> Option<Option<Layer>> {
        let bytes = fs::read(self.run_path(key)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn write_run(&self, key: &str, layer: Option<&Layer>) -> Result<()> {
        write_json_atomic(&self.run_path(key), &layer)
    }

    pub fn lower_path(&self, key: &str) -> PathBuf {
        self.root.join("lower").join(key)
    }

    pub fn cache_mount_path(&self, key: &str) -> PathBuf {
        self.root.join("cache-mounts").join(key)
    }

    pub fn lock_path(&self, key: &str) -> PathBuf {
        self.root.join("locks").join(format!("{key}.lock"))
    }

    fn usage_marker(&self, kind: &str, key: &str) -> PathBuf {
        self.root.join(kind).join(format!("{key}.used"))
    }

    pub fn touch_lower_usage(&self, key: &str) {
        let _ = fs::write(self.usage_marker("lower", key), b"");
    }

    pub fn touch_cache_usage(&self, key: &str) {
        let _ = fs::write(self.usage_marker("cache-mounts", key), b"");
    }

    /// Shared lock held for the whole build so maintenance never deletes
    /// blobs, lower trees, or cache mounts an active build is reading.
    pub fn lock_build(&self) -> Result<File> {
        let path = self.root.join(".lock");
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
            if result == 0 {
                return Ok(file);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error.into());
            }
        }
    }

    fn try_maintenance_lock(&self) -> Option<File> {
        let path = self.root.join(".lock");
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        (result == 0).then_some(file)
    }

    /// Run cache maintenance at most once per hour when a build completes.
    pub fn maybe_maintenance(&self) {
        self.maybe_maintenance_protected(&std::collections::HashSet::new());
    }

    /// Run cache maintenance while retaining blobs for the listed digest hex
    /// values (for example layers of an image about to be exported).
    pub fn maybe_maintenance_protected(&self, protected: &std::collections::HashSet<String>) {
        let stamp = self.root.join(".maintenance");
        if let Ok(meta) = fs::metadata(&stamp)
            && let Ok(modified) = meta.modified()
            && modified
                .elapsed()
                .is_ok_and(|elapsed| elapsed.as_secs() < 3600)
        {
            return;
        }
        let Some(_lock) = self.try_maintenance_lock() else {
            return;
        };
        let limit = std::env::var("TAKO_BUILDER_CACHE_MAX_BYTES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(10 * 1024 * 1024 * 1024);
        let _ = self.maintenance_protected(limit, protected);
        let _ = fs::write(&stamp, b"");
    }

    /// Drop stale temporary data, old run receipts, and unreferenced blobs;
    /// then evict the least-recently-used base trees and mount caches until
    /// total cache size fits `max_bytes`.
    pub fn maintenance(&self, max_bytes: u64) -> Result<()> {
        self.maintenance_protected(max_bytes, &std::collections::HashSet::new())
    }

    fn maintenance_protected(
        &self,
        max_bytes: u64,
        protected: &std::collections::HashSet<String>,
    ) -> Result<()> {
        use std::collections::HashMap;
        use std::time::SystemTime;
        let now = SystemTime::now();
        let age = |path: &Path| -> u64 {
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| now.duration_since(time).ok())
                .map_or(0, |duration| duration.as_secs())
        };

        // No active build holds the shared lock, so every temporary workspace
        // entry is abandoned.
        if let Ok(entries) = fs::read_dir(self.root.join("tmp")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let _ = fs::remove_dir_all(path);
                } else {
                    let _ = fs::remove_file(path);
                }
            }
        }

        // Expire run receipts after 30 idle days.
        if let Ok(entries) = fs::read_dir(self.root.join("runs")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if age(&path) > 30 * 24 * 3600 {
                    let _ = fs::remove_file(&path);
                }
            }
        }

        // Collect blobs referenced by registry refs, live run receipts and
        // protected in-flight outputs. Protected digests stay alive even when
        // their old run receipts are expired below.
        let mut referenced: std::collections::HashSet<String> = protected.clone();
        let add_digest = |set: &mut std::collections::HashSet<String>, digest: &str| {
            if let Some(hex) = digest.strip_prefix("sha256:")
                && hex.len() == 64
            {
                set.insert(hex.to_string());
            }
        };
        if let Ok(entries) = fs::read_dir(self.root.join("refs")) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    continue;
                };
                let Some(manifest_digest) = value.get("manifest_digest").and_then(|v| v.as_str())
                else {
                    continue;
                };
                add_digest(&mut referenced, manifest_digest);
                if let Ok(manifest) = self.read_blob_limited(manifest_digest, 16 * 1024 * 1024) {
                    if let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&manifest) {
                        if let Some(config) =
                            manifest.pointer("/config/digest").and_then(|v| v.as_str())
                        {
                            add_digest(&mut referenced, config);
                        }
                        for layer in manifest
                            .get("layers")
                            .and_then(|v| v.as_array())
                            .into_iter()
                            .flatten()
                        {
                            if let Some(digest) = layer.get("digest").and_then(|v| v.as_str()) {
                                add_digest(&mut referenced, digest);
                            }
                        }
                    }
                }
            }
        }
        let fixed_references = referenced.clone();
        // (receipt file stem, modified age seconds, blob digest hex)
        let mut run_blobs: Vec<(String, u64, String)> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.root.join("runs")) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    continue;
                };
                let Some(digest) = value.get("digest").and_then(|v| v.as_str()) else {
                    continue;
                };
                add_digest(&mut referenced, digest);
                if let Some(hex) = digest.strip_prefix("sha256:") {
                    if let Some(name) = path.file_stem().and_then(|v| v.to_str()) {
                        run_blobs.push((name.to_string(), age(&path), hex.to_string()));
                    }
                }
            }
        }

        // Remove unreferenced blobs after a one-day grace period (in-flight
        // outputs from an interrupted build).
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(self.blobs_dir()) {
            let mut stale = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let Some(hex) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                total = total.saturating_add(meta.len());
                if !referenced.contains(&hex) && age(&path) > 24 * 3600 {
                    stale.push((path, meta.len()));
                }
            }
            for (path, len) in stale {
                if fs::remove_file(&path).is_ok() {
                    total = total.saturating_sub(len);
                }
            }
        }

        let mut dir_sizes = |kind: &str| -> Vec<(String, PathBuf, u64, u64)> {
            let mut items = Vec::new();
            if let Ok(entries) = fs::read_dir(self.root.join(kind)) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if name.ends_with(".used") || !path.is_dir() {
                        continue;
                    }
                    let marker = self.usage_marker(kind, &name);
                    let used = if marker.exists() {
                        age(&marker)
                    } else {
                        age(&path)
                    };
                    let size = tree_size(&path);
                    total = total.saturating_add(size);
                    items.push((name, path, size, used));
                }
            }
            items
        };
        let mut lowers = dir_sizes("lower");
        let mut mounts = dir_sizes("cache-mounts");

        if total > max_bytes {
            let target = max_bytes / 4 * 3;
            lowers.sort_by_key(|(_, _, _, used)| std::cmp::Reverse(*used));
            for (name, path, size, _) in lowers {
                if total <= target {
                    break;
                }
                if fs::remove_dir_all(&path).is_ok() {
                    let _ = fs::remove_file(self.usage_marker("lower", &name));
                    total = total.saturating_sub(size);
                }
            }
            mounts.sort_by_key(|(_, _, _, used)| std::cmp::Reverse(*used));
            for (name, path, size, _) in mounts {
                if total <= target {
                    break;
                }
                if fs::remove_dir_all(&path).is_ok() {
                    let _ = fs::remove_file(self.usage_marker("cache-mounts", &name));
                    total = total.saturating_sub(size);
                }
            }
            let mut run_counts: HashMap<String, usize> = HashMap::new();
            for (_, _, hex) in &run_blobs {
                *run_counts.entry(hex.clone()).or_default() += 1;
            }
            run_blobs.sort_by_key(|(_, age, _)| std::cmp::Reverse(*age));
            for (receipt, _age, hex) in run_blobs {
                if total <= target {
                    break;
                }
                let receipt_path = self.root.join("runs").join(format!("{receipt}.json"));
                if fs::remove_file(&receipt_path).is_err() {
                    continue;
                }
                let remaining = run_counts.entry(hex.clone()).or_default();
                *remaining = remaining.saturating_sub(1);
                if *remaining > 0 || fixed_references.contains(&hex) {
                    continue;
                }
                let blob = self.blobs_dir().join(&hex);
                let size = fs::metadata(&blob).map(|meta| meta.len()).unwrap_or(0);
                if fs::remove_file(&blob).is_ok() {
                    total = total.saturating_sub(size);
                }
            }
        }
        Ok(())
    }

    pub fn root_size(&self) -> u64 {
        let mut total = tree_size(&self.blobs_dir());
        for kind in ["runs", "lower", "cache-mounts"] {
            total = total.saturating_add(tree_size(&self.root.join(kind)));
        }
        total
    }
    pub fn json_cache_key(parts: &serde_json::Value) -> String {
        sha256_hex(&serde_json::to_vec(parts).unwrap_or_default())
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| BuildError::new(format!("cache path has no parent: {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(&serde_json::to_vec(value).map_err(|e| BuildError::new(e.to_string()))?)?;
    temp.as_file().sync_data()?;
    temp.persist(path).map_err(|e| {
        BuildError::new(format!(
            "persist cache file {}: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total = total.saturating_add(tree_size(&entry.path()));
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_free_disk_space_for_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_disk_bytes(dir.path()).unwrap() > 0);
    }

    #[test]
    fn layers_roundtrip_and_blob_verification_catches_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let raw = dir.path().join("layer.tar");
        let bytes = b"0123456789".repeat(1024);
        fs::write(&raw, &bytes).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&bytes));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        assert!(layer.is_zstd());
        assert!(store.blob_exists(&layer));
        assert_eq!(layer.diff_id, diff_id);
        let compressed = fs::read(store.blob_path(&layer.digest)).unwrap();
        assert_eq!(compressed.len() as u64, layer.size);
        let decoded = zstd::stream::decode_all(&compressed[..]).unwrap();
        assert_eq!(decoded, bytes);
        assert!(store.verify_blob(&layer));
        // Tampering is detected by bounded reads and cache verification.
        fs::write(store.blob_path(&layer.digest), b"bad").unwrap();
        assert!(!store.verify_blob(&layer));
        assert!(store.read_blob_limited(&layer.digest, 1024).is_err());
    }

    #[test]
    fn maintenance_prunes_stale_workspaces_and_lru_trees_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store")).unwrap();
        let tmp = store.root().join("tmp").join("stale-build");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("data"), vec![0u8; 4096]).unwrap();

        let lower_a = store.lower_path("a");
        let lower_b = store.lower_path("b");
        fs::create_dir_all(&lower_a).unwrap();
        fs::create_dir_all(&lower_b).unwrap();
        fs::write(lower_a.join("blob"), vec![1u8; 60_000]).unwrap();
        fs::write(lower_b.join("blob"), vec![2u8; 60_000]).unwrap();
        store.touch_lower_usage("a");
        // Age a's marker by making b the most recently used tree.
        let marker = store.root().join("lower/a.used");
        let old = unsafe { libc::time(std::ptr::null_mut()) } - 100;
        let times = [
            libc::timespec {
                tv_sec: old,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: old,
                tv_nsec: 0,
            },
        ];
        let cpath = std::ffi::CString::new(marker.to_str().unwrap()).unwrap();
        unsafe {
            libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
        }
        store.touch_lower_usage("b");

        store.maintenance(100_000).unwrap();
        assert!(!tmp.exists(), "stale workspace should be gone");
        assert!(!lower_a.exists(), "oldest lower tree should be evicted");
        assert!(lower_b.exists(), "recent lower tree should stay");
        assert!(store.root_size() < 100_000);
    }

    #[test]
    fn maintenance_protected_retains_returned_run_layers() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("layer.tar");
        fs::write(&raw, b"payload".repeat(100)).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&fs::read(&raw).unwrap()));
        let make = |name: &str| {
            let store = Store::new(dir.path().join(name)).unwrap();
            let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
            store.write_run("run-key", Some(&layer)).unwrap();
            (store, layer)
        };
        let (store, layer) = make("protected");
        let hex = layer.digest.strip_prefix("sha256:").unwrap().to_string();
        let mut protected = std::collections::HashSet::new();
        protected.insert(hex);
        store.maintenance_protected(1, &protected).unwrap();
        assert!(
            store.blob_exists(&layer),
            "protected layer blob was evicted"
        );

        let (store, layer) = make("unprotected");
        store.maintenance(1).unwrap();
        assert!(
            !store.blob_exists(&layer),
            "unprotected layer blob should be evicted"
        );
    }

    #[test]
    fn run_receipts_distinguish_empty_and_cached_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        assert_eq!(store.read_run("a"), None);
        store.write_run("a", None).unwrap();
        assert_eq!(store.read_run("a"), Some(None));
        let layer = Layer {
            diff_id: format!("sha256:{}", "a".repeat(64)),
            digest: format!("sha256:{}", "b".repeat(64)),
            size: 7,
            media_type: MEDIA_TAR_ZSTD.into(),
        };
        store.write_run("b", Some(&layer)).unwrap();
        assert_eq!(store.read_run("b"), Some(Some(layer)));
    }
}
