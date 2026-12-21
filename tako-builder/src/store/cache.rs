//! Cache ownership is by digest. A receipt or registry reference owns blobs,
//! a mount or extracted tree owns its directory. Builds pin their live inputs.
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    Layer, Store, allocated, free_disk_bytes, min_free_bytes, tree_size, validate_digest,
    write_json_atomic,
};
use crate::Result;

const RETIRED: &str = "retired-";
const DEFAULT_LIMIT: u64 = 5 * 1024 * 1024 * 1024;

fn budget() -> u64 {
    std::env::var("TAKO_BUILDER_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_LIMIT)
}

// In eviction order. Age breaks ties within a class.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CacheKind {
    Application,
    Compilation,
    Dependencies,
    Downloads,
    ExtractedRuntime,
    ExtractedBuilder,
    Runtime,
    Builder,
}

impl CacheKind {
    fn lifetime(self) -> Duration {
        let hours = match self {
            Self::Application => 1,
            Self::Compilation => 6,
            Self::Dependencies | Self::ExtractedRuntime => 12,
            Self::ExtractedBuilder => 24,
            Self::Downloads => 48,
            Self::Runtime => 7 * 24,
            Self::Builder => 14 * 24,
        };
        Duration::from_secs(hours * 3600)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct BaseRecord {
    pub kind: CacheKind,
    pub manifest_digest: String,
    pub blobs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StepRecord {
    kind: CacheKind,
    layer: Option<Layer>,
}

#[derive(Serialize, Deserialize)]
struct TreeUsage {
    kind: CacheKind,
    bytes: Option<u64>,
}

#[derive(Debug)]
pub(super) struct BuildLease {
    store: Store,
    name: String,
    pins: File,
}

impl BuildLease {
    // All paths are generated store keys. Store relative paths so helpers
    // and concurrent clients can use different aliases for the store root.
    pub(super) fn record(&self, path: &Path) -> Result<()> {
        let relative = path.strip_prefix(&self.store.root).expect("store path");
        (&self.pins).write_all(format!("{}\n", relative.display()).as_bytes())?;
        Ok(())
    }
}

impl Drop for BuildLease {
    fn drop(&mut self) {
        let _ = self.pins.unlock();
        self.store.maybe_maintenance();
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn expired(path: &Path, kind: CacheKind) -> bool {
    path.metadata()
        .and_then(|meta| meta.modified())
        .is_ok_and(|time| time.elapsed().unwrap_or_default() >= kind.lifetime())
}

fn touch(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

impl Store {
    fn lock_file(path: &Path) -> Result<File> {
        Ok(File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?)
    }

    pub(crate) fn begin_build(self) -> Result<Self> {
        // Sweep before the first build following an idle period or low-space
        // failure. The completion sweep runs even for rapid consecutive builds.
        if !self
            .root
            .join(".maintenance")
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|time| {
                time.elapsed()
                    .is_ok_and(|age| age < CacheKind::Application.lifetime())
            })
            || free_disk_bytes(&self.root).is_some_and(|n| n < 2 * min_free_bytes())
        {
            self.maybe_maintenance();
        }
        let _guard = self.guard_gc()?;
        let lease = tempfile::NamedTempFile::new_in(self.root.join("leases"))?;
        let name = lease
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        lease.keep().map_err(|e| e.error)?;
        self.join_build(name)
    }

    // The parent holds the lease while a rootless helper adds its pins.
    // The helper can only join a lease that already exists in this store.
    pub(crate) fn join_build(mut self, name: String) -> Result<Self> {
        if Path::new(&name).file_name() != Some(name.as_ref()) {
            return Err("Invalid build lease name".into());
        }
        let pins = File::options()
            .read(true)
            .append(true)
            .open(self.root.join("leases").join(&name))?;
        pins.lock_shared()?;
        self.lease = Some(Arc::new(BuildLease {
            store: self.clone(),
            name,
            pins,
        }));
        Ok(self)
    }

    pub(crate) fn lease_name(&self) -> &str {
        &self.lease.as_ref().expect("active build").name
    }

    // A pin is recorded before checking or publishing a path. Collection
    // excludes new pins only during the sweep, never for a RUN or download.
    pub(super) fn guard_gc(&self) -> Result<File> {
        let lock = Self::lock_file(&self.root.join(".lock"))?;
        lock.lock_shared()?;
        Ok(lock)
    }

    pub(crate) fn pin(&self, path: &Path) -> Result<()> {
        if let Some(lease) = &self.lease {
            let _guard = self.guard_gc()?;
            lease.record(path)?;
        }
        Ok(())
    }

    pub(crate) fn pin_blob(&self, digest: &str) -> Result<()> {
        self.pin(&self.blobs_dir().join(validate_digest(digest)?))
    }

    // An export needs the final image only. Release build intermediates,
    // mounts and extracted trees before the potentially long push starts.
    pub(crate) fn retain_output(&self, layers: &[Layer]) -> Result<()> {
        let lease = self.lease.as_ref().expect("active build");
        let _guard = self.guard_gc()?;
        lease.pins.set_len(0)?;
        for layer in layers {
            lease.record(&self.blobs_dir().join(layer.digest_hex()?))?;
        }
        Ok(())
    }

    // OS locks disappear on process death, so interrupted builds never
    // need a timeout or a PID check to reclaim their pins.
    fn active_pins(&self) -> Result<Option<HashSet<PathBuf>>> {
        let mut active = None;
        for entry in fs::read_dir(self.root.join("leases"))? {
            let path = entry?.path();
            let file = File::open(&path)?;
            match file.try_lock() {
                Ok(()) => fs::remove_file(path)?,
                Err(std::fs::TryLockError::WouldBlock) => {
                    let pins = active.get_or_insert_with(HashSet::new);
                    pins.extend(fs::read_to_string(path)?.lines().map(|p| self.root.join(p)));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(active)
    }

    // After a rootless build, only the helper's user namespace may be able
    // to remove files owned by subordinate UIDs.
    pub(crate) fn retry_retired(&self) {
        let Ok(_guard) = self.guard_gc() else {
            return;
        };
        let Ok(entries) = fs::read_dir(self.root.join("tmp")) else {
            return;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(RETIRED.as_bytes())
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(crate) fn lock_entry(&self, kind: &str, key: &str) -> Result<File> {
        let lock = Self::lock_file(&self.lock_path(&format!("{kind}-{key}")))?;
        lock.lock()?;
        Ok(lock)
    }

    pub(crate) fn read_base(&self, key: &str) -> Option<BaseRecord> {
        let _guard = self.guard_gc().ok()?;
        let path = self.ref_path(key);
        let record: BaseRecord = read(&path)?;
        if expired(&path, record.kind) {
            return None;
        }
        if let Some(lease) = &self.lease {
            // Keep the entire pull usable offline if a sweep runs while
            // the registry client is still parsing the cached manifest.
            for digest in std::iter::once(&record.manifest_digest).chain(&record.blobs) {
                let hex = validate_digest(digest).ok()?;
                lease.record(&self.blobs_dir().join(hex)).ok()?;
            }
        }
        touch(&path);
        Some(record)
    }

    pub(crate) fn write_base(&self, key: &str, record: &BaseRecord) -> Result<()> {
        let _guard = self.guard_gc()?;
        write_json_atomic(&self.ref_path(key), record)
    }

    pub fn read_step(&self, key: &str) -> Option<Option<Layer>> {
        // Pin the result in the same critical section as the lookup. A
        // concurrent sweep may then evict the receipt without racing reuse.
        let _guard = self.guard_gc().ok()?;
        let path = self.step_path(key);
        let record: StepRecord = read(&path)?;
        if expired(&path, record.kind) {
            return None;
        }
        if let (Some(lease), Some(layer)) = (&self.lease, &record.layer) {
            lease
                .record(&self.blobs_dir().join(layer.digest_hex().ok()?))
                .ok()?;
        }
        touch(&path);
        Some(record.layer)
    }

    pub(crate) fn write_step(
        &self,
        key: &str,
        layer: Option<&Layer>,
        kind: CacheKind,
    ) -> Result<()> {
        let _guard = self.guard_gc()?;
        write_json_atomic(
            &self.step_path(key),
            &StepRecord {
                kind,
                layer: layer.cloned(),
            },
        )
    }

    // Called with the per-base lock held. Keep oversized trees private so
    // they can be used directly without allocating a second writable copy.
    pub(crate) fn publish_lower(&self, key: &str, kind: CacheKind, path: &Path) -> Result<bool> {
        let Ok(bytes) = tree_size(path) else {
            return Ok(false);
        };
        if bytes > budget().saturating_mul(3) / 5
            || free_disk_bytes(path)
                .is_some_and(|free| free < bytes.saturating_add(min_free_bytes()))
        {
            return Ok(false);
        }
        fs::rename(path, self.lower_path(key))?;
        self.touch_lower_usage(key, kind, Some(bytes));
        Ok(true)
    }

    pub(crate) fn touch_lower_usage(&self, key: &str, kind: CacheKind, bytes: Option<u64>) {
        // A tree is disposable even when its compressed layers are valuable.
        let kind = match kind {
            CacheKind::Builder => CacheKind::ExtractedBuilder,
            CacheKind::Runtime => CacheKind::ExtractedRuntime,
            kind => kind,
        };
        let marker = self.usage_marker("lower", key);
        let usage = read::<TreeUsage>(&marker);
        if bytes.is_none() && usage.as_ref().is_some_and(|u| u.kind >= kind) {
            touch(&marker);
        } else {
            let bytes = bytes.or_else(|| usage.and_then(|u| u.bytes));
            let _ = write_json_atomic(&marker, &TreeUsage { kind, bytes });
        }
    }

    pub(crate) fn touch_cache_usage(&self, key: &str, kind: CacheKind) {
        // A writable mount can grow during this RUN. Measure it on the next
        // collection, and reuse that measurement while the mount stays idle.
        let _ = write_json_atomic(
            &self.usage_marker("cache-mounts", key),
            &TreeUsage { kind, bytes: None },
        );
    }

    pub fn maybe_maintenance(&self) {
        if let Err(error) = self.maintenance(budget()) {
            tracing::warn!("Builder cache collection failed: {error}");
        }
    }

    pub fn maintenance(&self, max_bytes: u64) -> Result<()> {
        let lock = Self::lock_file(&self.root.join(".lock"))?;
        lock.lock()?;
        let active = self.active_pins()?;
        let idle = active.is_none();
        let pins = active.unwrap_or_default();
        self.clean_scratch(idle, &pins)?;
        let mut entries = self.entries(&pins)?;
        let mut owners = HashMap::<String, usize>::new();
        let mut total = 0u64;
        for entry in &entries {
            total = total.saturating_add(entry.bytes);
            for hex in &entry.blobs {
                *owners.entry(hex.clone()).or_default() += 1;
            }
        }
        for item in fs::read_dir(self.blobs_dir())? {
            let file = item?;
            let name = file.file_name();
            // A download or compressor can be writing a temporary blob.
            if !idle && name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            if !file.file_type()?.is_file() {
                continue;
            }
            if pins.contains(&file.path()) {
                *owners
                    .entry(name.to_string_lossy().into_owned())
                    .or_default() += 1;
            }
            let size = allocated(&file.metadata()?);
            if owners.contains_key(name.to_string_lossy().as_ref())
                || fs::remove_file(file.path()).is_err()
            {
                total = total.saturating_add(size);
            }
        }
        self.evict(&mut entries, owners, total, max_bytes);
        fs::write(self.root.join(".maintenance"), b"")?;
        Ok(())
    }

    fn clean_scratch(&self, idle: bool, pins: &HashSet<PathBuf>) -> Result<()> {
        for dir in ["tmp", "locks"] {
            // Replacing a lock inode could let a new caller bypass waiters.
            if !idle && dir == "locks" {
                continue;
            }
            for item in fs::read_dir(self.root.join(dir))? {
                let entry = item?;
                if pins.contains(&entry.path()) {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    if fs::remove_dir_all(entry.path()).is_err()
                        && dir == "tmp"
                        && let Some(name) = entry.file_name().to_str()
                        && name.starts_with("build-")
                    {
                        let _ = fs::rename(
                            entry.path(),
                            entry.path().with_file_name(format!("{RETIRED}{name}")),
                        );
                    }
                } else if idle {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    fn evict(
        &self,
        entries: &mut [Entry],
        mut owners: HashMap<String, usize>,
        mut total: u64,
        max_bytes: u64,
    ) {
        let now = SystemTime::now();
        let expired = |entry: &Entry| {
            now.duration_since(entry.used).unwrap_or_default() >= entry.kind.lifetime()
        };
        entries.sort_by_key(|entry| (!expired(entry), entry.kind, entry.used));
        let low_space =
            (2 * min_free_bytes()).saturating_sub(free_disk_bytes(&self.root).unwrap_or(u64::MAX));
        let target = if total >= max_bytes.saturating_mul(4) / 5 || low_space > 0 {
            (max_bytes.saturating_mul(3) / 5).min(total.saturating_sub(low_space))
        } else {
            total
        };
        for entry in entries {
            if !expired(&entry) && total <= target {
                break;
            }
            if !entry.remove(&self.root.join("tmp")) {
                continue;
            }
            total = total.saturating_sub(entry.bytes);
            for hex in &entry.blobs {
                let count = owners.get_mut(hex).expect("counted receipt");
                *count -= 1;
                if *count == 0 {
                    let path = self.blobs_dir().join(hex);
                    if let Ok(meta) = path.metadata()
                        && fs::remove_file(path).is_ok()
                    {
                        total = total.saturating_sub(allocated(&meta));
                    }
                }
            }
        }
    }

    fn entries(&self, pins: &HashSet<PathBuf>) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for dir in ["steps", "refs"] {
            for item in fs::read_dir(self.root.join(dir))? {
                let path = item?.path();
                let meta = path.symlink_metadata()?;
                if !meta.is_file() {
                    continue;
                }
                let record = if dir == "steps" {
                    read::<StepRecord>(&path).map(|record| {
                        (
                            record.kind,
                            record.layer.into_iter().map(|layer| layer.digest).collect(),
                        )
                    })
                } else {
                    read::<BaseRecord>(&path).map(|mut record| {
                        record.blobs.push(record.manifest_digest);
                        (record.kind, record.blobs)
                    })
                };
                let Some((kind, digests)) = record else {
                    let _ = fs::remove_file(path);
                    continue;
                };
                let blobs = digests
                    .iter()
                    .filter_map(|digest| validate_digest(digest).ok().map(str::to_owned))
                    .collect();
                entries.push(Entry {
                    path,
                    marker: None,
                    kind,
                    used: meta.modified()?,
                    bytes: allocated(&meta),
                    blobs,
                });
            }
        }
        for dir in ["lower", "cache-mounts"] {
            for item in fs::read_dir(self.root.join(dir))? {
                let item = item?;
                if !item.file_type()?.is_dir() {
                    continue;
                }
                let path = item.path();
                if pins.contains(&path) {
                    continue;
                }
                let marker = self.usage_marker(dir, &item.file_name().to_string_lossy());
                let mut used = marker.metadata().or_else(|_| path.metadata())?.modified()?;
                let mut usage = read::<TreeUsage>(&marker).unwrap_or(TreeUsage {
                    kind: CacheKind::Application,
                    bytes: None,
                });
                let bytes = match usage.bytes {
                    Some(bytes) => bytes,
                    None if let Ok(size) = tree_size(&path) => {
                        usage.bytes = Some(size);
                        write_json_atomic(&marker, &usage)?;
                        File::open(&marker)?.set_modified(used)?;
                        size
                    }
                    // An unreadable subtree must not block collection of
                    // the rest of the store or be cached as zero bytes.
                    None => {
                        used = SystemTime::UNIX_EPOCH;
                        0
                    }
                };
                let bytes = bytes
                    .saturating_add(marker.metadata().map(|m| allocated(&m)).unwrap_or_default());
                entries.push(Entry {
                    path,
                    marker: Some(marker),
                    kind: usage.kind,
                    used,
                    bytes,
                    blobs: Vec::new(),
                });
            }
        }
        Ok(entries)
    }
}

struct Entry {
    path: PathBuf,
    marker: Option<PathBuf>,
    kind: CacheKind,
    used: SystemTime,
    bytes: u64,
    blobs: Vec<String>,
}

impl Entry {
    fn remove(&self, tmp: &Path) -> bool {
        if let Some(marker) = &self.marker {
            // Detach first. An interrupted recursive delete must never leave
            // a partially populated lower directory available to the next RUN.
            let Ok(trash) = tempfile::Builder::new().prefix(RETIRED).tempdir_in(tmp) else {
                return false;
            };
            if fs::rename(&self.path, trash.path().join("retired")).is_err() {
                return false;
            }
            let _ = fs::remove_file(marker);
            trash.close().is_ok()
        } else {
            fs::remove_file(&self.path).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(store: &Store, value: u8) -> Layer {
        let (digest, size) = store.put_blob_bytes(&[value; 8192]).unwrap();
        Layer {
            diff_id: digest.clone(),
            digest,
            size,
            media_type: super::super::MEDIA_TAR.into(),
        }
    }

    fn age(path: &Path, hours: u64) {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    // Trigger the 80% high-water mark from measured usage so these tests
    // work with different filesystem block sizes and directory layouts.
    fn collect_under_pressure(store: &Store) {
        let entries = store.entries(&HashSet::new()).unwrap();
        let records: u64 = entries.iter().map(|e| e.bytes).sum();
        let digests: HashSet<_> = entries.iter().flat_map(|e| &e.blobs).collect();
        let blobs: u64 = digests
            .into_iter()
            .map(|d| allocated(&store.blobs_dir().join(d).metadata().unwrap()))
            .sum();
        store.maintenance((records + blobs) * 5 / 4).unwrap();
    }

    #[test]
    fn hits_refresh_idle_time_and_shared_blobs_survive_one_expired_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let shared = layer(&store, 1);
        for (key, kind) in [
            ("old", CacheKind::Application),
            ("hot", CacheKind::Application),
            ("deps", CacheKind::Dependencies),
        ] {
            store.write_step(key, Some(&shared), kind).unwrap();
            if key != "hot" {
                age(&store.step_path(key), 2);
            }
        }
        let past = SystemTime::now() - Duration::from_secs(3500);
        File::open(store.step_path("hot"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(store.read_step("hot"), Some(Some(shared.clone())));
        assert!(
            store
                .step_path("hot")
                .metadata()
                .unwrap()
                .modified()
                .unwrap()
                > past
        );
        assert_eq!(store.read_step("old"), None);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert_eq!(store.read_step("old"), None);
        assert!(store.step_path("hot").exists());
        assert!(store.step_path("deps").exists());
        assert!(store.blob_exists(&shared));
        age(&store.step_path("hot"), 2);
        age(&store.step_path("deps"), 13);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.blob_exists(&shared));
    }

    #[test]
    fn pressure_prefers_builder_and_clears_orphans_without_a_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let base = layer(&store, 1);
        let deps = layer(&store, 2);
        let app = layer(&store, 3);
        let orphan = layer(&store, 4);
        let manifest = store.put_blob_bytes(b"manifest").unwrap().0;
        store
            .write_base(
                "base",
                &BaseRecord {
                    kind: CacheKind::Builder,
                    manifest_digest: manifest.clone(),
                    blobs: vec![base.digest.clone()],
                },
            )
            .unwrap();
        age(&store.ref_path("base"), 24);
        store
            .write_step("deps", Some(&deps), CacheKind::Dependencies)
            .unwrap();
        store
            .write_step("app", Some(&app), CacheKind::Application)
            .unwrap();
        collect_under_pressure(&store);
        assert!(store.blob_exists(&base));
        assert!(store.blob_exists(&deps));
        assert!(!store.blob_exists(&app));
        assert!(!store.blob_exists(&orphan));
        collect_under_pressure(&store);
        assert!(store.blob_exists(&base));
        assert!(!store.blob_exists(&deps));
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&base));
        assert!(!store.blob_path(&manifest).exists());
    }

    #[test]
    fn extracted_and_compressed_bases_expire_independently() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let shared = layer(&store, 1);
        for (key, kind) in [
            ("runtime", CacheKind::Runtime),
            ("builder", CacheKind::Builder),
        ] {
            let manifest = store.put_blob_bytes(key.as_bytes()).unwrap().0;
            store
                .write_base(
                    key,
                    &BaseRecord {
                        kind,
                        manifest_digest: manifest,
                        blobs: vec![shared.digest.clone()],
                    },
                )
                .unwrap();
            fs::create_dir(store.lower_path(key)).unwrap();
            store.touch_lower_usage(key, kind, None);
            age(&store.usage_marker("lower", key), 13);
            age(&store.ref_path(key), 13);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.lower_path("runtime").exists());
        assert!(store.lower_path("builder").exists());
        assert!(store.ref_path("runtime").exists());
        age(&store.usage_marker("lower", "builder"), 25);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.lower_path("builder").exists());
        assert!(store.ref_path("builder").exists());
        assert!(store.blob_exists(&shared));
        for key in ["runtime", "builder"] {
            age(&store.ref_path(key), 7 * 24 + 1);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.ref_path("runtime").exists());
        assert!(store.ref_path("builder").exists());
        assert!(store.blob_exists(&shared));
        age(&store.ref_path("builder"), 14 * 24 + 1);
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.blob_exists(&shared));
    }

    #[test]
    fn pressure_reclaims_extractions_before_older_compressed_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let blob = layer(&store, 1);
        store
            .write_base(
                "runtime",
                &BaseRecord {
                    kind: CacheKind::Runtime,
                    manifest_digest: store.put_blob_bytes(b"manifest").unwrap().0,
                    blobs: vec![blob.digest.clone()],
                },
            )
            .unwrap();
        age(&store.ref_path("runtime"), 72);
        for (key, kind) in [
            ("runtime", CacheKind::Runtime),
            ("builder", CacheKind::Builder),
        ] {
            let tree = tempfile::tempdir_in(dir.path()).unwrap();
            fs::write(tree.path().join("data"), [1; 8192]).unwrap();
            assert!(store.publish_lower(key, kind, tree.path()).unwrap());
        }
        store.touch_lower_usage("builder", CacheKind::Runtime, None);
        // Each pass should remove one tree.
        collect_under_pressure(&store);
        assert!(!store.lower_path("runtime").exists());
        assert!(store.lower_path("builder").exists());
        assert!(store.blob_exists(&blob));
        collect_under_pressure(&store);
        assert!(!store.lower_path("builder").exists());
        assert!(store.blob_exists(&blob));
    }

    #[test]
    fn mutable_mounts_are_remeasured_and_expire_before_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        for (key, kind) in [
            ("go", CacheKind::Compilation),
            ("npm", CacheKind::Downloads),
        ] {
            fs::create_dir(store.cache_mount_path(key)).unwrap();
            store.touch_cache_usage(key, kind);
            age(&store.usage_marker("cache-mounts", key), 7);
        }
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!store.cache_mount_path("go").exists());
        assert!(store.cache_mount_path("npm").exists());
        store.touch_cache_usage("npm", CacheKind::Downloads);
        fs::write(store.cache_mount_path("npm").join("file"), [0; 1024]).unwrap();
        store.maintenance(1000).unwrap();
        assert!(!store.cache_mount_path("npm").exists());
    }

    #[test]
    fn a_helper_and_export_only_protect_their_live_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let parent = store.clone().begin_build().unwrap();
        let helper = store
            .clone()
            .join_build(parent.lease_name().to_owned())
            .unwrap();
        let output = layer(&helper, 1);
        let intermediate = layer(&helper, 2);
        let lower = helper.lower_path("base");
        let mount = helper.cache_mount_path("deps");
        for path in [&lower, &mount] {
            helper.pin(path).unwrap();
            fs::create_dir(path).unwrap();
        }
        let temp = tempfile::NamedTempFile::new_in(store.blobs_dir()).unwrap();
        let workspace = helper.workdir().unwrap();
        let abandoned = store.root.join("tmp/build-abandoned");
        fs::create_dir(&abandoned).unwrap();
        let unrelated = layer(&store, 3);
        store
            .write_step("unrelated", Some(&unrelated), CacheKind::Dependencies)
            .unwrap();
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&unrelated));
        assert!(store.blob_exists(&intermediate));
        assert!(lower.exists() && mount.exists());
        assert!(workspace.path().exists() && temp.path().exists());
        assert!(!abandoned.exists());
        drop(workspace);
        drop(helper);
        assert!(store.blob_exists(&output));
        parent.retain_output(std::slice::from_ref(&output)).unwrap();
        store.maintenance(0).unwrap();
        assert!(store.blob_exists(&output));
        assert!(!store.blob_exists(&intermediate));
        assert!(!lower.exists() && !mount.exists());
        drop(parent);
        assert!(!store.blob_exists(&output));
        assert_eq!(fs::read_dir(store.root.join("leases")).unwrap().count(), 0);
    }

    #[test]
    fn registry_hit_keeps_manifest_config_and_layers_through_concurrent_gc() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let layer = layer(&store, 1);
        let manifest = store.put_blob_bytes(b"manifest").unwrap().0;
        let config = store.put_blob_bytes(b"config").unwrap().0;
        store
            .write_base(
                "base",
                &BaseRecord {
                    kind: CacheKind::Builder,
                    manifest_digest: manifest.clone(),
                    blobs: vec![config.clone(), layer.digest.clone()],
                },
            )
            .unwrap();
        let reader = store.clone().begin_build().unwrap();
        assert!(reader.read_base("base").is_some());
        store.maintenance(0).unwrap();
        assert!(!store.ref_path("base").exists());
        assert!(store.blob_path(&manifest).exists());
        assert!(store.blob_path(&config).exists());
        assert!(store.blob_exists(&layer));
        drop(reader);
        assert_eq!(fs::read_dir(store.blobs_dir()).unwrap().count(), 0);
    }

    #[test]
    fn abandoned_lease_does_not_keep_blobs_alive() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let blob = layer(&store, 1);
        let lease = store.root.join("leases/abandoned");
        fs::write(
            &lease,
            format!("blobs/sha256/{}\n", blob.digest_hex().unwrap()),
        )
        .unwrap();
        store.maintenance(DEFAULT_LIMIT).unwrap();
        assert!(!lease.exists() && !store.blob_exists(&blob));
    }

    #[test]
    fn small_files_trigger_pressure_even_with_few_logical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let mount = store.cache_mount_path("small-files");
        fs::create_dir(&mount).unwrap();
        for n in 0..64 {
            fs::write(mount.join(n.to_string()), b"x").unwrap();
        }
        store.touch_cache_usage("small-files", CacheKind::Downloads);
        store.maintenance(32 * 1024).unwrap();
        assert!(!mount.exists());
    }

    #[test]
    fn helper_retries_only_detached_trees() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into())
            .unwrap()
            .begin_build()
            .unwrap();
        let active = store.workdir().unwrap();
        let retired = store.root.join("tmp/retired-old");
        fs::create_dir(&retired).unwrap();
        fs::write(retired.join("file"), "old").unwrap();
        store.retry_retired();
        assert!(!retired.exists());
        assert!(active.path().exists());
    }

    #[test]
    fn concurrent_builds_protect_exports_and_serialize_only_matching_steps() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into()).unwrap();
        let first = store.clone().begin_build().unwrap();
        let second = store.clone().begin_build().unwrap();
        let output = layer(&first, 1);
        let step = first.lock_entry("run", "install").unwrap();
        let other = second.lock_entry("run", "other-lockfile").unwrap();
        let lower = second.lock_entry("lower", "install").unwrap();
        let other_lower = File::open(first.lock_path("lower-install")).unwrap();
        assert!(matches!(
            other_lower.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lower);
        other_lower.try_lock().unwrap();
        drop(other_lower);
        let contender = File::open(second.lock_path("run-install")).unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        first
            .write_step("install", Some(&output), CacheKind::Dependencies)
            .unwrap();
        drop(step);
        contender.try_lock().unwrap();
        assert_eq!(second.read_step("install"), Some(Some(output.clone())));
        drop((other, contender, second));
        let export = first.clone();
        drop(first);
        store.maintenance(0).unwrap();
        assert!(store.blob_exists(&output));
        drop(export);
        store.maintenance(0).unwrap();
        assert!(!store.blob_exists(&output));
    }
}
