//! SQL and KV backups use the database's encrypted Limebase archive.
//! The latest confirmed native checkpoint and log are authoritative. A single
//! JSON object records the reason and time for display. The holder marker
//! prevents an old server from continuing to back up a moved database.

#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use limebase::Database;
use object_store::{ObjectStore, ObjectStoreExt, path::Path as ObjectPath};
use serde::{Deserialize, Serialize};
use tako_core::{
    DatabaseBackupStatus, DatabaseEngine, DatabaseSnapshot, SnapshotReason, StorageBinding,
};
use tako_db::DatabaseId;
use tako_kv::StoreId;

use super::now_unix_secs;
use super::objects::{METADATA_TIMEOUT, backup_store, put_json_object, with_deadline};
use super::work::{fresh_work_dir, keeping_fresh, remove_stale_work_dirs};
use crate::ServerState;
use crate::state_store::StoredDatabase;

const SCHEDULER_TICK: Duration = Duration::from_secs(10);
const HOUSEKEEPING_TICKS: u64 = 6;
const CONCURRENCY: usize = 8;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
const DELETE_BATCH: usize = 1000;

/// What `status` reports about a database's backups. The object store is
/// the record; this is what this process last saw.
#[derive(Clone, Default)]
pub(crate) struct BackupState {
    archive: Option<Arc<CachedArchive>>,
    pub last_snapshot: Option<DatabaseSnapshot>,
    pub replicated_at_unix_secs: Option<u64>,
    pub last_attempt_unix_secs: Option<u64>,
    pub last_error: Option<String>,
}

/// A database's prefix in its backup storage. The generation keeps a
/// database created again under an earlier one's name from seeing its
/// backups.
fn prefix(stored: &StoredDatabase) -> String {
    format!("_tako/databases/{}/{}", stored.name, stored.generation)
}

/// Names the server that holds the database. A copy a move left behind sees
/// another server there and stops uploading, even when it was unreachable
/// during the move.
fn holder_key(stored: &StoredDatabase) -> String {
    format!("{}/holder", prefix(stored))
}

// Each restore publishes to a fresh namespace. An earlier upload can
// finish only in its original namespace, even on the same server.
const DELETED_HOLDER: &str = "(deleted)";
const UNCLAIMED_HOLDER: &str = "(none)";

#[derive(Clone, Serialize, Deserialize)]
struct Owner {
    server: String,
    suffix: String,
}

impl Owner {
    fn root(&self, stored: &StoredDatabase) -> String {
        let root = prefix(stored);
        if self.suffix.is_empty() {
            root
        } else {
            format!("{root}/moves/{}", self.suffix)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Holder {
    #[serde(flatten)]
    owner: Owner,
    // A repeated claim by the same server gets a different epoch. This
    // also prevents ABA when the store compares object contents by ETag.
    epoch: String,
    pending: bool,
    previous: Option<Owner>,
}

impl Holder {
    fn active(owner: Owner) -> Self {
        Self {
            owner,
            epoch: nanoid::nanoid!(),
            pending: false,
            previous: None,
        }
    }

    fn check_writer(&self, stored: &StoredDatabase, own: Option<&str>) -> Result<(), String> {
        match self.owner.server.as_str() {
            DELETED_HOLDER => Err(format!(
                "database {} was deleted. This copy no longer uploads backups.",
                stored.name
            )),
            server if server != UNCLAIMED_HOLDER && Some(server) != own => Err(format!(
                "database {} was moved to another server ({server}). This copy no longer uploads backups.",
                stored.name
            )),
            _ if self.pending => Err(format!("database {} is being moved", stored.name)),
            _ => Ok(()),
        }
    }
}

struct Claim {
    key: ObjectPath,
    holder: Holder,
    version: Option<object_store::UpdateVersion>,
}

impl Claim {
    async fn read(remote: &dyn ObjectStore, stored: &StoredDatabase) -> Result<Self, String> {
        let key = ObjectPath::parse(holder_key(stored)).map_err(|e| e.to_string())?;
        with_deadline(METADATA_TIMEOUT, async {
            let object = match remote.get(&key).await {
                Ok(object) => object,
                Err(object_store::Error::NotFound { .. }) => {
                    return Ok(Self {
                        key,
                        holder: Holder {
                            owner: Owner {
                                server: UNCLAIMED_HOLDER.into(),
                                suffix: String::new(),
                            },
                            epoch: String::new(),
                            pending: false,
                            previous: None,
                        },
                        version: None,
                    });
                }
                Err(error) => return Err(format!("read the database's holder: {error}")),
            };
            let version = Some(object_store::UpdateVersion {
                e_tag: object.meta.e_tag.clone(),
                version: object.meta.version.clone(),
            });
            let bytes = object
                .bytes()
                .await
                .map_err(|e| format!("read the database's holder: {e}"))?;
            let holder = serde_json::from_slice::<Holder>(&bytes)
                .map_err(|e| format!("invalid database holder: {e}"))?;
            Ok(Self {
                key,
                holder,
                version,
            })
        })
        .await
    }

    async fn verify(
        &self,
        remote: &dyn ObjectStore,
        stored: &StoredDatabase,
    ) -> Result<(), String> {
        let current = Self::read(remote, stored).await?;
        if current.holder.epoch != self.holder.epoch {
            return Err(format!(
                "The backup holder of {} changed during the operation.",
                stored.name
            ));
        }
        Ok(())
    }

    /// Change exactly the observed version, keeping its successor's version
    /// so rollback cannot undo a later claim.
    async fn switch(&mut self, remote: &dyn ObjectStore, next: Holder) -> Result<(), String> {
        let body = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        let options = object_store::PutOptions {
            mode: self
                .version
                .clone()
                .map_or(object_store::PutMode::Create, object_store::PutMode::Update),
            ..Default::default()
        };
        let result = with_deadline(METADATA_TIMEOUT, async {
            remote
                .put_opts(&self.key, body.into(), options)
                .await
                .map_err(|e| format!("change the database's backup holder: {e}"))
        })
        .await?;
        self.version = Some(result.into());
        self.holder = next;
        Ok(())
    }

    /// Fence another server before selecting a receipt. For an in-place
    /// restore the caller already holds the local database lock.
    async fn reserve(&mut self, remote: &dyn ObjectStore, own: Option<&str>) -> Result<(), String> {
        if self.holder.owner.server == DELETED_HOLDER {
            return Err("The database backups have been deleted.".into());
        }
        let Some(server) = own else {
            if self.holder.owner.server != UNCLAIMED_HOLDER {
                return Err("The database backups are held by another server.".into());
            }
            return Ok(());
        };
        if self.holder.owner.server == server && !self.holder.pending {
            return Ok(());
        }
        let previous = if self.holder.pending {
            self.holder
                .previous
                .clone()
                .ok_or("missing previous backup holder")?
        } else {
            self.holder.owner.clone()
        };
        let next = Holder {
            owner: Owner {
                server: server.to_owned(),
                suffix: previous.suffix.clone(),
            },
            epoch: nanoid::nanoid!(),
            pending: true,
            previous: Some(previous),
        };
        self.switch(remote, next).await
    }

    async fn release(&mut self, remote: &dyn ObjectStore) -> Result<(), String> {
        let previous = self
            .holder
            .previous
            .clone()
            .ok_or("missing previous backup holder")?;
        self.switch(remote, Holder::active(previous)).await
    }

    async fn rollback(
        &mut self,
        remote: &dyn ObjectStore,
        mut source: Holder,
    ) -> Result<(), String> {
        if source.pending {
            return self.release(remote).await;
        }
        // Restore the complete pre-reservation claim. The previous holder
        // may itself belong to a move still awaiting network publication.
        if self.holder.epoch != source.epoch {
            source.epoch = nanoid::nanoid!();
            self.switch(remote, source).await?;
        }
        Ok(())
    }
}

/// A new database may start an empty archive. A move must restore first,
/// even if its configured bucket contains no confirmed backup.
#[derive(Serialize, Deserialize)]
struct InitialPrimary {
    inode: u64,
    recovery: bool,
}

fn unrestored_marker(state: &ServerState, name: &str) -> PathBuf {
    state.databases.database_dir(name).join("unrestored")
}

fn primary_inode(state: &ServerState, stored: &StoredDatabase) -> Result<u64, String> {
    use std::os::unix::fs::MetadataExt as _;
    let path = match stored.engine {
        DatabaseEngine::Sql => state.databases.database_path(&stored.name),
        // The KV owner keeps its lock files and exchanges only data/.
        DatabaseEngine::Kv => state.databases.kv_path(&stored.name).join("data"),
    };
    std::fs::metadata(path)
        .map(|metadata| metadata.ino())
        .map_err(|e| format!("read the primary directory of {}: {e}", stored.name))
}

pub(super) fn mark_unrestored(
    state: &ServerState,
    stored: &StoredDatabase,
    recovery: bool,
) -> Result<(), String> {
    let primary = InitialPrimary {
        inode: primary_inode(state, stored)?,
        recovery,
    };
    let bytes = serde_json::to_vec(&primary).map_err(|e| e.to_string())?;
    write_durably(&unrestored_marker(state, &stored.name), &bytes)
        .map_err(|e| format!("mark the new copy of {}: {e}", stored.name))
}

fn initial_primary(
    state: &ServerState,
    stored: &StoredDatabase,
) -> Result<Option<InitialPrimary>, String> {
    let name = &stored.name;
    let bytes = match std::fs::read(unrestored_marker(state, name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("read the restore marker of {name}: {error}")),
    };
    let primary: InitialPrimary = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid restore marker of {name}: {error}"))?;
    if primary.inode != primary_inode(state, stored)? {
        // A restore swapped the directory but stopped before clearing its marker.
        clear_unrestored(state, name)?;
        return Ok(None);
    }
    Ok(Some(primary))
}

/// Writes `bytes` to `path` through a synced temporary file renamed over
/// it, then syncs the directory, so a crash leaves the old contents or the
/// new ones, never a truncated file.
fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the path has no directory"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    std::fs::File::open(dir)?.sync_all()
}

fn clear_unrestored(state: &ServerState, name: &str) -> Result<(), String> {
    let marker = unrestored_marker(state, name);
    let removed = match std::fs::remove_file(&marker) {
        Ok(()) => marker
            .parent()
            .map_or(Ok(()), |dir| std::fs::File::open(dir)?.sync_all()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    removed.map_err(|error| format!("clear the restore marker of {name}: {error}"))
}

/// Gives up this server's claim on the database's backups, when it holds
/// it: removing a copy that an unfinished move left here lets the copy the
/// network names back up again.
pub(crate) async fn release_holder(
    state: &ServerState,
    stored: &StoredDatabase,
) -> Result<(), String> {
    let (Some(backup), Some(own)) = (&stored.secrets.backup, state.databases.server_id()) else {
        return Ok(());
    };
    let remote = store(backup)?;
    let mut claim = Claim::read(remote.as_ref(), stored).await?;
    if claim.holder.owner.server != own {
        return Ok(());
    }
    claim.release(remote.as_ref()).await
}

#[cfg(not(test))]
fn store(binding: &StorageBinding) -> Result<Arc<dyn ObjectStore>, String> {
    Ok(Arc::new(backup_store(binding)?))
}

/// Tests keep backups in memory, one store per bucket.
#[cfg(test)]
fn store(binding: &StorageBinding) -> Result<Arc<dyn ObjectStore>, String> {
    let _ = backup_store;
    test_store(binding.bucket.as_deref().unwrap_or_default())
}

/// The bucket `unreachable` fails at once; writes to `stalled` never finish,
/// like storage that accepts connections but stops answering.
#[cfg(test)]
pub(crate) fn test_store(bucket: &str) -> Result<Arc<dyn ObjectStore>, String> {
    if bucket == "unreachable" || DOWN.lock().contains(bucket) {
        return Err("backup storage is unreachable".into());
    }
    static STORES: std::sync::OnceLock<
        parking_lot::Mutex<HashMap<String, Arc<object_store::memory::InMemory>>>,
    > = std::sync::OnceLock::new();
    let store = STORES
        .get_or_init(Default::default)
        .lock()
        .entry(bucket.to_owned())
        .or_insert_with(|| Arc::new(object_store::memory::InMemory::new()))
        .clone();
    if bucket == "stalled" {
        return Ok(Arc::new(StalledStore(store, None)));
    }
    Ok(store)
}

/// Buckets a test has taken down, which fail like `unreachable` until it
/// brings them back.
#[cfg(test)]
static DOWN: parking_lot::Mutex<std::collections::BTreeSet<String>> =
    parking_lot::Mutex::new(std::collections::BTreeSet::new());

#[cfg(test)]
pub(crate) fn set_down(bucket: &str, down: bool) {
    if down {
        DOWN.lock().insert(bucket.to_owned());
    } else {
        DOWN.lock().remove(bucket);
    }
}

/// Serves reads from the store it wraps; writes wait forever.
#[cfg(test)]
#[derive(Debug)]
struct StalledStore(
    Arc<object_store::memory::InMemory>,
    Option<Arc<DelayedConfirmation>>,
);

#[cfg(test)]
#[derive(Debug, Default)]
struct DelayedConfirmation {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[cfg(test)]
impl std::fmt::Display for StalledStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StalledStore")
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl ObjectStore for StalledStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        let Some(delay) = &self.1 else {
            return std::future::pending().await;
        };
        if location.as_ref().contains("/through/") {
            delay.reached.notify_one();
            delay.resume.notified().await;
        }
        self.0.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        _location: &ObjectPath,
        _opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        std::future::pending().await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.0.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>> {
        self.0.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.0.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.0.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        _from: &ObjectPath,
        _to: &ObjectPath,
        _options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        std::future::pending().await
    }
}

fn archive(
    remote: Arc<dyn ObjectStore>,
    stored: &StoredDatabase,
    root: &str,
) -> Result<Database, String> {
    let path = ObjectPath::parse(format!("{root}/native")).map_err(|e| e.to_string())?;
    let key = super::decode_backup_key(&stored.secrets.backup_key_base64)?;
    Ok(Database::new(remote, path, key))
}

// Clones of a Limebase archive share the last authenticated confirmation
// number. Reuse it across backup, status and restore requests.
struct CachedArchive {
    db: Database,
    root: String,
    epoch: String,
    secrets: crate::state_store::DatabaseSecrets,
}

fn cached_archive(
    state: &ServerState,
    stored: &StoredDatabase,
    remote: Arc<dyn ObjectStore>,
    holder: &Holder,
) -> Result<Arc<CachedArchive>, String> {
    let root = holder.owner.root(stored);
    let mut backups = state.databases.backups.lock();
    let slot = &mut backups.entry(stored.name.clone()).or_default().archive;
    if let Some(cached) = slot
        && cached.root == root
        && cached.epoch == holder.epoch
        && cached.secrets == stored.secrets
    {
        return Ok(cached.clone());
    }
    let cached = Arc::new(CachedArchive {
        db: archive(remote, stored, &root)?,
        root,
        epoch: holder.epoch.clone(),
        secrets: stored.secrets.clone(),
    });
    *slot = Some(cached.clone());
    Ok(cached)
}

async fn open_database(path: PathBuf) -> Result<Arc<Database>, String> {
    tokio::task::spawn_blocking(move || tako_db::open(&path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("open native database: {e:#}"))
}

async fn confirmed(archive: &Database) -> Result<Option<(u64, u64)>, String> {
    with_deadline(METADATA_TIMEOUT, read_confirmation(archive)).await
}

// On a cold start Limebase may need to page through the whole archive.
// Give that scan the transfer budget before pausing the live database.
// Rechecks while paused still use the shorter metadata deadline.
async fn scan_archive(archive: &Database) -> Result<Option<(u64, u64)>, String> {
    with_deadline(TRANSFER_TIMEOUT, read_confirmation(archive)).await
}

async fn read_confirmation(archive: &Database) -> Result<Option<(u64, u64)>, String> {
    archive
        .backup_info()
        .await
        .map_err(|e| format!("read confirmed backup: {e:#}"))
}

fn metadata_key(root: &str) -> String {
    format!("{root}/latest.json")
}

// A process can stop after confirmation but before publishing the display
// metadata. Never use stale metadata to select a backup for restore.
async fn metadata(
    remote: &dyn ObjectStore,
    root: &str,
    revision: u64,
    bytes: u64,
) -> Result<DatabaseSnapshot, String> {
    let path = ObjectPath::parse(metadata_key(root)).map_err(|e| e.to_string())?;
    let displayed = with_deadline(METADATA_TIMEOUT, async {
        match remote.get(&path).await {
            Ok(object) => {
                let body = object.bytes().await.map_err(|e| e.to_string())?;
                Ok(serde_json::from_slice::<DatabaseSnapshot>(&body).ok())
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(format!("read backup metadata: {error}")),
        }
    })
    .await?;
    let id = revision.to_string();
    let mut snapshot = displayed
        .filter(|s| s.id == id)
        .unwrap_or(DatabaseSnapshot {
            id,
            created_at_unix_secs: 0,
            reason: SnapshotReason::Scheduled,
            full: true,
            stored_bytes: bytes,
        });
    snapshot.stored_bytes = bytes;
    Ok(snapshot)
}

/// Starts the periodic backup of every database, and housekeeping.
pub(crate) fn spawn_scheduler(state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEDULER_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Owned by this task, so stopping the scheduler stops its jobs.
        let mut jobs = BackupJobs::new(CONCURRENCY);
        let mut ticks: u64 = 0;
        loop {
            interval.tick().await;
            if ticks.is_multiple_of(HOUSEKEEPING_TICKS) {
                housekeeping(&state).await;
            }
            ticks = ticks.wrapping_add(1);
            schedule(&state, &mut jobs);
        }
    })
}

/// Retries failed registrations, refreshes routes, expires transfers, and
/// removes interrupted work directories.
pub(crate) async fn housekeeping(state: &Arc<ServerState>) {
    if state.is_draining() {
        return;
    }
    state.refresh_database_routes();
    super::transfer::expire(state);
    let databases = match state.state_store.list_databases() {
        Ok(databases) => databases,
        Err(error) => {
            tracing::warn!(%error, "Database housekeeping could not read databases");
            return;
        }
    };
    for stored in databases {
        // A database whose registration failed at startup (or later) is
        // retried, so a transient error does not keep it unavailable until
        // the next restart.
        state.retry_database_registration(&stored.name).await;
        let work = state.databases.work_dir(&stored.name);
        let removed = tokio::task::spawn_blocking(move || {
            remove_stale_work_dirs(&work, std::time::SystemTime::now())
        })
        .await
        .unwrap_or(0);
        if removed > 0 {
            tracing::info!(database = %stored.name, removed, "Removed interrupted database work directories");
        }
    }
}

/// Start independent jobs for all databases with backup storage.
pub(crate) fn schedule(state: &Arc<ServerState>, jobs: &mut BackupJobs) {
    jobs.reap();
    if state.is_draining() {
        return;
    }
    let databases = match state.state_store.list_databases() {
        Ok(databases) => databases,
        Err(error) => {
            tracing::warn!(%error, "Backup scheduler could not read databases");
            return;
        }
    };
    for stored in databases {
        if stored.secrets.backup.is_some() {
            jobs.start(state, stored.name);
        }
    }
}

/// The scheduler's backup jobs in progress. Each database's job runs as its
/// own task, at most `limit` at once; dropping this aborts them.
pub(crate) struct BackupJobs {
    tasks: tokio::task::JoinSet<()>,
    permits: Arc<tokio::sync::Semaphore>,
    /// Databases with a job waiting or running, so a slow one is not queued
    /// again on every tick.
    pending: Arc<parking_lot::Mutex<HashSet<String>>>,
}

impl BackupJobs {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            permits: Arc::new(tokio::sync::Semaphore::new(limit)),
            pending: Arc::default(),
        }
    }

    fn reap(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            if let Err(error) = result
                && error.is_panic()
            {
                tracing::error!(%error, "Database backup job panicked");
            }
        }
    }

    fn start(&mut self, state: &Arc<ServerState>, name: String) {
        if !self.pending.lock().insert(name.clone()) {
            return;
        }
        let state = state.clone();
        let permits = self.permits.clone();
        let pending = self.pending.clone();
        self.tasks.spawn(async move {
            let _pending = Pending {
                pending,
                name: name.clone(),
            };
            let Ok(_permit) = permits.acquire().await else {
                return;
            };
            back_up(&state, &name).await;
        });
    }

    #[cfg(test)]
    pub(crate) fn is_pending(&self, name: &str) -> bool {
        self.pending.lock().contains(name)
    }
}

struct Pending {
    pending: Arc<parking_lot::Mutex<HashSet<String>>>,
    name: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.name);
    }
}

/// Serialize backup, replacement and configuration for each database.
pub(crate) async fn back_up(state: &ServerState, name: &str) {
    let lock = state.databases.lock(name);
    let Ok(_guard) = lock.try_lock() else {
        return;
    };
    scheduled(state, name).await;
}

pub(super) async fn has_changes(state: &ServerState, stored: &StoredDatabase) -> bool {
    match stored.engine {
        DatabaseEngine::Sql => {
            DatabaseId::parse(&stored.name).is_ok_and(|id| state.databases.host.has_changes(&id))
        }
        DatabaseEngine::Kv => {
            let Ok(id) = StoreId::parse(&stored.name) else {
                return false;
            };
            // The KV owner can be waiting for a process handoff.
            let kv = state.databases.kv.clone();
            tokio::task::spawn_blocking(move || kv.has_changes(&id))
                .await
                .unwrap_or(true)
        }
    }
}

async fn scheduled(state: &ServerState, name: &str) {
    let Ok(stored) = state.hosted_database(name) else {
        return;
    };
    if stored.secrets.backup.is_none() || !state.databases.is_registered(name, stored.engine) {
        return;
    }
    // Always check once after startup or a destination change. A process
    // crash may have left local commits newer than the last confirmation.
    if !has_changes(state, &stored).await
        && state
            .databases
            .backups
            .lock()
            .get(name)
            .is_some_and(|previous| {
                previous.last_snapshot.is_some() && previous.last_error.is_none()
            })
    {
        return;
    }
    if let Err(error) = backup_locked(state, &stored, SnapshotReason::Scheduled).await {
        tracing::warn!(database = %name, %error, "Database backup failed");
    }
}

/// After aborting scheduled work, give outstanding local changes one
/// final chance to reach storage. All databases share the deadline.
pub(crate) async fn stop_all(state: &ServerState) {
    use futures_util::StreamExt;
    let databases = match state.state_store.list_databases() {
        Ok(databases) => databases,
        Err(error) => {
            tracing::warn!(%error, "Cannot list databases for final backup");
            return;
        }
    };
    let jobs = futures_util::stream::iter(databases)
        .filter(|stored| std::future::ready(stored.secrets.backup.is_some()))
        .for_each_concurrent(CONCURRENCY, |stored| async move {
            let lock = state.databases.lock(&stored.name);
            let _guard = lock.lock().await;
            scheduled(state, &stored.name).await;
        });
    if tokio::time::timeout(STOP_TIMEOUT, jobs).await.is_err() {
        tracing::warn!("Final database backups timed out. They resume on the next start");
    }
}

/// Records the outcome of a backup attempt for `status`.
fn record(state: &ServerState, name: &str, error: Option<String>) {
    let mut backups = state.databases.backups.lock();
    let current = backups.entry(name.to_owned()).or_default();
    let now = now_unix_secs();
    current.last_attempt_unix_secs = Some(now);
    match error {
        None => {
            current.replicated_at_unix_secs = Some(now);
            current.last_error = None;
        }
        Some(error) => current.last_error = Some(error),
    }
}

pub(crate) fn status(state: &ServerState, stored: &StoredDatabase) -> Option<DatabaseBackupStatus> {
    let backup = stored.secrets.backup.as_ref()?;
    let current = state
        .databases
        .backups
        .lock()
        .get(&stored.name)
        .cloned()
        .unwrap_or_default();
    Some(DatabaseBackupStatus {
        bucket: backup.bucket.clone().unwrap_or_default(),
        endpoint: backup.endpoint.clone().unwrap_or_default(),
        destination: Some(tako_core::BackupDestination::of(backup)),
        last_snapshot: current.last_snapshot,
        replicated_at_unix_secs: current.replicated_at_unix_secs,
        last_attempt_unix_secs: current.last_attempt_unix_secs,
        last_error: current.last_error,
    })
}

fn require_backup(stored: &StoredDatabase) -> Result<StorageBinding, String> {
    stored
        .secrets
        .backup
        .clone()
        .ok_or_else(|| format!("Backups are not configured for database {}.", stored.name))
}

/// Read configuration under the database lock, since a caller may have
/// obtained its copy before deletion or reconfiguration.
fn current(state: &ServerState, stored: &StoredDatabase) -> Result<StoredDatabase, String> {
    let current = state.hosted_database(&stored.name)?;
    if current.generation != stored.generation {
        return Err(format!(
            "Database {} was deleted and created again meanwhile.",
            stored.name
        ));
    }
    Ok(current)
}

pub(crate) async fn mark(
    state: &ServerState,
    stored: &StoredDatabase,
    reason: SnapshotReason,
) -> Result<DatabaseSnapshot, String> {
    let lock = state.databases.lock(&stored.name);
    let _guard = lock.lock().await;
    let current = current(state, stored)?;
    backup_locked(state, &current, reason).await
}

enum Source {
    Sql(DatabaseId),
    Kv(StoreId),
}

// An aborted job must leave its database due for retry, including when KV
// has recorded the uploaded revision but the metadata write is still pending.
struct Unconfirmed<'a> {
    state: &'a ServerState,
    source: Source,
    pending: bool,
}

impl Drop for Unconfirmed<'_> {
    fn drop(&mut self) {
        if self.pending {
            match &self.source {
                Source::Sql(id) => self.state.databases.host.mark_changed(id),
                Source::Kv(id) => self.state.databases.kv.mark_changed(id),
            }
        }
    }
}

/// The caller holds the database lock. The KV owner tracks its exact
/// saved revision. Clear SQL's change flag before sampling the head so
/// writes during upload stay pending for the next tick.
pub(super) async fn backup_locked(
    state: &ServerState,
    stored: &StoredDatabase,
    reason: SnapshotReason,
) -> Result<DatabaseSnapshot, String> {
    let backup = require_backup(stored)?;
    let source = match stored.engine {
        DatabaseEngine::Sql => {
            let id = DatabaseId::parse(&stored.name)?;
            state.databases.host.clear_changed(&id);
            Source::Sql(id)
        }
        DatabaseEngine::Kv => Source::Kv(StoreId::parse(&stored.name)?),
    };
    let mut retry = Unconfirmed {
        state,
        source,
        pending: true,
    };
    let result = with_deadline(TRANSFER_TIMEOUT, async {
        let remote = store(&backup)?;
        let claim = Claim::read(remote.as_ref(), stored).await?;
        claim
            .holder
            .check_writer(stored, state.databases.server_id().as_deref())?;
        let cached = cached_archive(state, stored, remote.clone(), &claim.holder)?;
        let archive = &cached.db;
        if let Some(primary) = initial_primary(state, stored)? {
            if primary.recovery || scan_archive(archive).await?.is_some() {
                return Err(format!(
                    "this copy of {} cannot publish backups until it is restored",
                    stored.name
                ));
            }
            clear_unrestored(state, &stored.name)?;
        }
        let receipt = match &retry.source {
            Source::Sql(_) => {
                let live = open_database(state.databases.database_path(&stored.name)).await?;
                live.backup(archive)
                    .await
                    .map_err(|e| format!("back up {}: {e:#}", stored.name))?
            }
            Source::Kv(id) => state
                .databases
                .kv
                .backup(id, archive.clone())
                .await
                .map_err(|e| format!("back up {}: {e}", stored.name))?,
        };
        let (revision, bytes) = confirmed(archive)
            .await?
            .ok_or("backup was not confirmed")?;
        if revision != receipt.map_or(0, |receipt| receipt.revision) {
            return Err("another writer changed the confirmed backup".into());
        }
        claim.verify(remote.as_ref(), stored).await?;
        // A restart or a read-only export can schedule the same revision.
        // Keep the time and reason from its original confirmation.
        if reason == SnapshotReason::Scheduled {
            let existing = metadata(remote.as_ref(), &cached.root, revision, bytes).await?;
            if existing.created_at_unix_secs != 0 {
                return Ok(existing);
            }
        }
        let snapshot = DatabaseSnapshot {
            id: revision.to_string(),
            created_at_unix_secs: now_unix_secs(),
            reason,
            full: true,
            stored_bytes: bytes,
        };
        put_json_object(remote.as_ref(), &metadata_key(&cached.root), &snapshot).await?;
        claim.verify(remote.as_ref(), stored).await?;
        Ok(snapshot)
    })
    .await;
    if let Ok(snapshot) = &result {
        retry.pending = false;
        state
            .databases
            .backups
            .lock()
            .entry(stored.name.clone())
            .or_default()
            .last_snapshot = Some(snapshot.clone());
    }
    record(state, &stored.name, result.as_ref().err().cloned());
    result
}

pub(crate) async fn list_command(
    state: &ServerState,
    id: &str,
) -> Result<serde_json::Value, String> {
    let stored = state.hosted_database(id)?;
    let remote = store(&require_backup(&stored)?)?;
    let claim = Claim::read(remote.as_ref(), &stored).await?;
    let cached = cached_archive(state, &stored, remote.clone(), &claim.holder)?;
    let snapshots = match scan_archive(&cached.db).await? {
        Some((revision, bytes)) if claim.holder.owner.server != DELETED_HOLDER => {
            vec![metadata(remote.as_ref(), &cached.root, revision, bytes).await?]
        }
        _ => Vec::new(),
    };
    claim.verify(remote.as_ref(), &stored).await?;
    Ok(serde_json::json!({
        "database": stored.name,
        "snapshots": snapshots,
    }))
}

pub(crate) async fn delete_all(stored: &StoredDatabase) -> Result<usize, String> {
    let Some(backup) = &stored.secrets.backup else {
        return Ok(0);
    };
    let remote = store(backup)?;
    // First, and kept: a copy on a server the delete could not reach stops
    // uploading, also when it comes back after the delete.
    put_json_object(
        remote.as_ref(),
        &holder_key(stored),
        &Holder::active(Owner {
            server: DELETED_HOLDER.into(),
            suffix: String::new(),
        }),
    )
    .await
    .map_err(|e| format!("mark the backups deleted: {e}"))?;
    let holder = holder_key(stored);
    let root = ObjectPath::parse(prefix(stored)).map_err(|e| e.to_string())?;
    let keys: Vec<ObjectPath> = with_deadline(TRANSFER_TIMEOUT, async {
        use futures_util::TryStreamExt;
        remote
            .list(Some(&root))
            .map_ok(|meta| meta.location)
            .try_collect::<Vec<_>>()
            .await
            .map_err(|e| format!("list database backups: {e}"))
    })
    .await?
    .into_iter()
    .filter(|key| key.as_ref() != holder)
    .collect();
    let mut deleted = 0;
    for batch in keys.chunks(DELETE_BATCH) {
        with_deadline(METADATA_TIMEOUT, async {
            use futures_util::StreamExt;
            // The store takes a stream that owns its paths.
            let paths: Vec<ObjectPath> = batch.to_vec();
            let mut deletions =
                remote.delete_stream(futures_util::stream::iter(paths.into_iter().map(Ok)).boxed());
            for _ in batch {
                match deletions.next().await {
                    Some(Ok(_) | Err(object_store::Error::NotFound { .. })) => {}
                    Some(Err(error)) => return Err(format!("delete database backups: {error}")),
                    None => return Err("the store did not acknowledge every deletion".into()),
                }
            }
            Ok(())
        })
        .await?;
        deleted += batch.len();
    }
    Ok(deleted)
}

/// Claim the archive before choosing the latest confirmed backup. Release
/// the claim on failure only if no one has replaced it in the meantime.
pub(crate) async fn restore(
    state: &ServerState,
    id: &str,
    key_override: Option<String>,
) -> Result<serde_json::Value, String> {
    state.hosted_database(id)?;
    if let Some(key) = &key_override {
        super::decode_backup_key(key)?;
    }
    let lock = state.databases.lock(id);
    let _operation = lock.lock().await;
    // Read under the lock: a delete and create, or a change of backups, may
    // have finished while this waited for it.
    let stored = state.hosted_database(id)?;
    let backup = require_backup(&stored)?;
    let original_inode = primary_inode(state, &stored)?;
    let remote = store(&backup)?;
    let mut claim = Claim::read(remote.as_ref(), &stored).await?;
    let source = claim.holder.clone();
    claim
        .reserve(remote.as_ref(), state.databases.server_id().as_deref())
        .await?;
    let restored = restore_from(
        state,
        &stored,
        remote.clone(),
        &mut claim,
        key_override.as_deref(),
    )
    .await;
    if let Err(error) = &restored {
        // If the filesystem could not undo an exchange, the live primary
        // may already be on the new history. Never point it at the old one.
        if claim.holder.epoch != source.epoch && primary_inode(state, &stored) != Ok(original_inode)
        {
            return Err(format!(
                "{error} (could not verify rollback, kept the restored archive)"
            ));
        }
        if let Err(revert) = claim.rollback(remote.as_ref(), source).await {
            return Err(format!(
                "{error} (could not restore the previous holder: {revert})"
            ));
        }
    }
    restored
}

// Start the new archive with the exact recovered receipt, before preparing
// local runtime state. Even a timed-out confirmation from this same server
// can arrive after the final source check and must stay in the old archive.
async fn seed_restore(
    remote: Arc<dyn ObjectStore>,
    stored: &StoredDatabase,
    source: &Holder,
    recovered: &Database,
    snapshot: &mut DatabaseSnapshot,
) -> Result<Holder, String> {
    let mut next = source.clone();
    next.pending = false;
    next.epoch = nanoid::nanoid!();
    next.owner.suffix = nanoid::nanoid!();
    let root = next.owner.root(stored);
    let target = archive(remote.clone(), stored, &root)?;
    let expected = recovered
        .latest_receipt()
        .await
        .map_err(|e| e.to_string())?;
    let uploaded = recovered
        .backup(&target)
        .await
        .map_err(|e| format!("seed restored backup of {}: {e:#}", stored.name))?;
    let (revision, bytes) = confirmed(&target)
        .await?
        .ok_or("restored backup was not confirmed")?;
    if uploaded != expected || revision != expected.map_or(0, |receipt| receipt.revision) {
        return Err("The new backup differs from the restored database.".into());
    }
    snapshot.stored_bytes = bytes;
    put_json_object(remote.as_ref(), &metadata_key(&root), snapshot).await?;
    Ok(next)
}

async fn restore_from(
    state: &ServerState,
    stored: &StoredDatabase,
    remote: Arc<dyn ObjectStore>,
    claim: &mut Claim,
    key_override: Option<&str>,
) -> Result<serde_json::Value, String> {
    let key = super::decode_backup_key(&stored.secrets.backup_key_base64)?;
    if let Some(value) = key_override
        && super::decode_backup_key(value)? != key
    {
        return Err("The restore key differs from the database's encryption key.".into());
    }
    let cached = cached_archive(state, stored, remote.clone(), &claim.holder)?;
    let source = &cached.db;
    let (revision, bytes) = scan_archive(source)
        .await?
        .ok_or_else(|| format!("No confirmed backup of {}.", stored.name))?;
    let mut snapshot = metadata(remote.as_ref(), &cached.root, revision, bytes).await?;
    let available =
        crate::operations::available_bytes(&state.databases.database_dir(&stored.name))?;
    let _space = state
        .databases
        .snapshot_space
        .reserve(bytes, available, "the restore")?;
    let work = fresh_work_dir(state, &stored.name, "restore")?;
    let replacement = work.path.join("restored");
    super::create_private_dir(&replacement)?;
    let recovered = keeping_fresh(
        &work,
        with_deadline(TRANSFER_TIMEOUT, async {
            source
                .restore(&replacement.join("data"))
                .await
                .map_err(|e| format!("Cannot restore {}: {e:#}", stored.name))
        }),
    )
    .await?;
    if recovered
        .latest_receipt()
        .await
        .map_err(|e| e.to_string())?
        .map_or(0, |receipt| receipt.revision)
        != revision
    {
        return Err("The confirmed backup changed during restore. Retry the restore.".into());
    }
    let next = keeping_fresh(
        &work,
        with_deadline(
            TRANSFER_TIMEOUT,
            seed_restore(
                remote.clone(),
                stored,
                &claim.holder,
                &recovered,
                &mut snapshot,
            ),
        ),
    )
    .await?;
    // NamedTempFile creates a private file (0600) and write_durably
    // syncs the file and directory before installation.
    let key_name = match stored.engine {
        DatabaseEngine::Sql => ".key",
        DatabaseEngine::Kv => "key",
    };
    write_durably(&replacement.join(key_name), &key)
        .map_err(|e| format!("write the restored database key: {e}"))?;
    enum Install {
        Sql(tako_db::PauseGuard),
        Kv(tako_kv::KvHost, StoreId),
    }
    let install = match stored.engine {
        DatabaseEngine::Sql => {
            let id = DatabaseId::parse(&stored.name)?;
            let guard = state
                .databases
                .host
                .pause(&id, "database is being restored")
                .await
                .map_err(|e| e.to_string())?;
            let live = open_database(guard.path().to_owned()).await?;
            prepare_runtime_state(&live, &recovered).await?;
            Install::Sql(guard)
        }
        DatabaseEngine::Kv => {
            Install::Kv(state.databases.kv.clone(), StoreId::parse(&stored.name)?)
        }
    };
    drop(recovered);
    if confirmed(source).await? != Some((revision, bytes)) {
        return Err(format!(
            "The holder or backup of {} changed during this restore. Nothing was replaced.",
            stored.name
        ));
    }
    claim.switch(remote.as_ref(), next).await?;
    // Keep the pause and work directory alive even if the requester
    // disconnects during the filesystem operation.
    let previous = state.databases.database_dir(&stored.name).join("previous");
    tokio::task::spawn_blocking(move || {
        let _work = work;
        match install {
            Install::Sql(guard) => {
                tako_db::restore(guard.path(), &replacement, &previous)?;
                guard.mark_changed();
            }
            Install::Kv(kv, id) => {
                // The owner exchanges data/ with the staged directory. Put
                // that directory in its final location before the exchange
                // so cleanup can never discard the displaced store.
                stage_previous(&replacement, &previous)
                    .map_err(|e| format!("stage restored KV store: {e}"))?;
                kv.restore(&id, &previous).map_err(|e| e.to_string())?;
            }
        }
        Ok::<_, String>(())
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut warnings = Vec::new();
    if let Err(error) = clear_unrestored(state, &stored.name) {
        warnings.push(error);
    }
    let captured_at_ms = snapshot.created_at_unix_secs.saturating_mul(1000);
    state.databases.backups.lock().insert(
        stored.name.clone(),
        BackupState {
            last_snapshot: Some(snapshot),
            ..Default::default()
        },
    );
    Ok(serde_json::json!({
        "database": stored.name,
        "name": stored.name,
        "restored": {
            "transaction": revision,
            "captured_at_unix_ms": captured_at_ms,
        },
        "warnings": warnings,
    }))
}

fn stage_previous(replacement: &Path, previous: &Path) -> std::io::Result<()> {
    if previous.try_exists()? {
        std::fs::remove_dir_all(previous)?;
    }
    std::fs::rename(replacement, previous)?;
    if let Some(parent) = previous.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub(crate) async fn replace(
    state: &ServerState,
    stored: &StoredDatabase,
    replacement: PathBuf,
    pause_reason: &str,
) -> Result<Vec<String>, String> {
    let lock = state.databases.lock(&stored.name);
    let _operation = lock.lock().await;
    replace_locked(state, stored, replacement, pause_reason).await
}

/// [`replace`], for a caller that already holds the database's lock.
pub(crate) async fn replace_locked(
    state: &ServerState,
    stored: &StoredDatabase,
    replacement: PathBuf,
    pause_reason: &str,
) -> Result<Vec<String>, String> {
    if stored.engine == tako_core::DatabaseEngine::Kv {
        return super::snapshots::replace_locked(state, stored, replacement).await;
    }

    let stored = current(state, stored)?;
    let id = DatabaseId::parse(&stored.name)?;
    // A reset already has an encrypted primary with the requested migrations.
    // Validate an uploaded .db in isolation before pausing the live database.
    let (staged, directory, key) = if replacement.is_dir() {
        let directory = replacement.join("data");
        let key = tokio::fs::read(replacement.join(".key"))
            .await
            .map_err(|e| format!("read reset database key: {e}"))?
            .try_into()
            .map_err(|_| "invalid reset database key")?;
        (open_database(replacement).await?, directory, key)
    } else {
        let parent = replacement.parent().ok_or("missing import directory")?;
        let directory = parent.join("imported");
        let key = super::decode_backup_key(&stored.secrets.backup_key_base64)?;
        let db = Database::open(&directory, key)
            .await
            .map_err(|e| format!("prepare import: {e}"))?;
        db.import(&replacement, None)
            .await
            .map_err(|e| format!("The uploaded file is not a usable Turso database: {e}"))?;
        (Arc::new(db), directory, key)
    };
    let guard = state
        .databases
        .host
        .pause(&id, pause_reason)
        .await
        .map_err(|e| e.to_string())?;
    let live = open_database(guard.path().to_owned()).await?;
    prepare_runtime_state(&live, &staged).await?;
    // Limebase opens the staged primary directly, so release its writer first.
    drop(staged);
    let mut warnings = Vec::new();
    if stored.secrets.backup.is_some()
        && let Err(error) = backup_locked(state, &stored, SnapshotReason::Restore).await
    {
        warnings.push(format!("could not back up the replaced contents: {error}"));
    }
    // Keep the primary's durable archive identity and commit sequence.
    live.import(&directory, Some(key))
        .await
        .map_err(|e| format!("replace database: {e}"))?;
    guard.mark_changed();
    Ok(warnings)
}

mod runtime_state;
use runtime_state::prepare_runtime_state;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn fixture() -> StoredDatabase {
        StoredDatabase {
            name: "main".into(),
            engine: DatabaseEngine::Sql,
            generation: "0123456789abcdef0123456789abcdef".into(),
            created_at_unix_secs: 0,
            secrets: crate::state_store::DatabaseSecrets {
                backup: None,
                backup_key_base64: base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
            },
        }
    }

    #[tokio::test]
    async fn a_claim_is_given_back_only_while_it_is_unchanged() {
        let remote = object_store::memory::InMemory::new();
        let stored = fixture();
        let mut first = Claim::read(&remote, &stored).await.unwrap();
        let mut stale = Claim::read(&remote, &stored).await.unwrap();
        first.reserve(&remote, Some("server-a")).await.unwrap();
        assert!(stale.reserve(&remote, Some("server-b")).await.is_err());

        // A retry by the same server changes the epoch. The original
        // restore can neither publish a result nor roll the retry back.
        let mut resumed = Claim::read(&remote, &stored).await.unwrap();
        resumed.reserve(&remote, Some("server-a")).await.unwrap();
        assert!(first.verify(&remote, &stored).await.is_err());
        assert!(first.release(&remote).await.is_err());
        resumed.verify(&remote, &stored).await.unwrap();
        resumed.release(&remote).await.unwrap();
        let current = Claim::read(&remote, &stored).await.unwrap();
        assert_eq!(current.holder.owner.server, UNCLAIMED_HOLDER);
    }

    #[tokio::test]
    async fn a_failed_in_place_install_restores_the_archive_and_previous_owner() {
        let remote = object_store::memory::InMemory::new();
        let stored = fixture();
        let mut claim = Claim::read(&remote, &stored).await.unwrap();
        claim.reserve(&remote, Some("server-a")).await.unwrap();
        let mut active = claim.holder.clone();
        active.pending = false;
        active.epoch = nanoid::nanoid!();
        active.owner.suffix = "original".into();
        claim.switch(&remote, active.clone()).await.unwrap();

        let mut next = active.clone();
        next.epoch = nanoid::nanoid!();
        next.owner.suffix = "replacement".into();
        claim.switch(&remote, next).await.unwrap();
        claim.rollback(&remote, active.clone()).await.unwrap();

        let mut current = Claim::read(&remote, &stored).await.unwrap();
        assert_ne!(current.holder.epoch, active.epoch);
        assert_eq!(current.holder.owner.suffix, "original");
        assert_eq!(current.holder.owner.server, "server-a");

        // Another failed move must not erase server-a's ability to abandon
        // its own move and hand the archive back to the previous holder.
        let before_move = current.holder.clone();
        current.reserve(&remote, Some("server-b")).await.unwrap();
        current.rollback(&remote, before_move).await.unwrap();
        assert_eq!(current.holder.owner.server, "server-a");
        current.release(&remote).await.unwrap();
        assert_eq!(current.holder.owner.server, UNCLAIMED_HOLDER);
    }

    #[tokio::test]
    async fn delayed_confirmation_cannot_advance_a_moved_archive() {
        let dir = tempfile::tempdir().unwrap();
        let stored = fixture();
        let remote = Arc::new(object_store::memory::InMemory::new());
        let old = Database::open(dir.path().join("old"), [7; 32])
            .await
            .unwrap();
        old.execute("CREATE TABLE items (id INTEGER PRIMARY KEY)", ())
            .await
            .unwrap();
        let root = prefix(&stored);
        let origin = archive(remote.clone(), &stored, &root).unwrap();
        let initial = old.backup(&origin).await.unwrap();
        let (revision, bytes) = confirmed(&origin).await.unwrap().unwrap();
        old.execute("INSERT INTO items VALUES (1)", ())
            .await
            .unwrap();

        // Let the old primary upload its data. Stop only the final PUT
        // that makes the second revision visible.
        let delay = Arc::new(DelayedConfirmation::default());
        let stale = archive(
            Arc::new(StalledStore(remote.clone(), Some(delay.clone()))),
            &stored,
            &root,
        )
        .unwrap();
        let writer = tokio::spawn(async move { old.backup(&stale).await.unwrap() });
        tokio::time::timeout(Duration::from_secs(10), delay.reached.notified())
            .await
            .unwrap();

        let mut claim = Claim::read(remote.as_ref(), &stored).await.unwrap();
        claim
            .reserve(remote.as_ref(), Some("server-b"))
            .await
            .unwrap();
        let moved = origin.restore(&dir.path().join("moved")).await.unwrap();
        let mut snapshot = metadata(remote.as_ref(), &root, revision, bytes)
            .await
            .unwrap();
        let next = seed_restore(
            remote.clone(),
            &stored,
            &claim.holder,
            &moved,
            &mut snapshot,
        )
        .await
        .unwrap();
        claim.switch(remote.as_ref(), next).await.unwrap();

        delay.resume.notify_one();
        let stale_receipt = writer.await.unwrap();
        assert_ne!(initial, stale_receipt);
        let active = Claim::read(remote.as_ref(), &stored).await.unwrap();
        let new_root = active.holder.owner.root(&stored);
        let target = archive(remote.clone(), &stored, &new_root).unwrap();
        assert_eq!(confirmed(&target).await.unwrap().unwrap().0, revision);

        // The new primary can publish a different commit at the same
        // revision and recover that exact commit using a fresh handle.
        moved
            .execute("INSERT INTO items VALUES (2)", ())
            .await
            .unwrap();
        let latest = moved.backup(&target).await.unwrap();
        assert_ne!(stale_receipt, latest);
        let fresh = archive(remote, &stored, &new_root).unwrap();
        let restored = fresh.restore(&dir.path().join("verify")).await.unwrap();
        assert_eq!(restored.latest_receipt().await.unwrap(), latest);
    }
}
