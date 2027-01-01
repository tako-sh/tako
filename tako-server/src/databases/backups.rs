//! PostgreSQL logical backups and KV checkpoints share a conditional holder.
//! A former home cannot publish backups after a move.

mod archive;

#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use object_store::{ObjectStore, ObjectStoreExt, path::Path as ObjectPath};
use serde::{Deserialize, Serialize};
use tako_core::{
    DatabaseBackupStatus, DatabaseEngine, DatabaseRestoreTarget, DatabaseSnapshot, SnapshotReason,
    StorageBinding,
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
    pub last_snapshot: Option<DatabaseSnapshot>,
    pub replicated_at_unix_secs: Option<u64>,
    pub last_attempt_unix_secs: Option<u64>,
    pub last_error: Option<String>,
    // Shared by all databases checked on one tick. A restart or changed
    // membership triggers another sweep, independent of activation retries.
    checked_revocations: Arc<Vec<String>>,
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
    prepared_for: Option<String>,
    previous: Option<Owner>,
}

impl Holder {
    fn active(owner: Owner) -> Self {
        Self {
            owner,
            epoch: nanoid::nanoid!(),
            pending: false,
            prepared_for: None,
            previous: None,
        }
    }

    // The directory can still name the fenced source even after activation.
    // Retain its identity for the retry, but use the latest confirmed archive.
    fn redirect(
        &self,
        source: &str,
        target: &str,
        revoked: impl FnOnce(&str) -> bool,
    ) -> Option<Self> {
        let old = self.previous.as_ref()?;
        if old.server != source || self.owner.server == source || !revoked(&self.owner.server) {
            return None;
        }
        let mut next = Self::active(Owner {
            server: target.to_owned(),
            suffix: self.owner.suffix.clone(),
        });
        next.previous = Some(old.clone());
        next.pending = true;
        Some(next)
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
                            prepared_for: None,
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
            prepared_for: None,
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
    identity: Primary,
    recovery: bool,
}

fn unrestored_marker(db: &super::Databases, name: &str) -> PathBuf {
    db.database_dir(name).join("unrestored")
}

#[derive(Serialize, Deserialize, PartialEq)]
enum Primary {
    Local(u64),
    Broker(Option<String>),
}

async fn primary(state: &ServerState, stored: &StoredDatabase) -> Result<Primary, String> {
    if stored.engine == DatabaseEngine::Kv && state.databases.kv.uses_broker() {
        let host = state.databases.kv.clone();
        let id = StoreId::parse(&stored.name)?;
        return tokio::task::spawn_blocking(move || host.primary_bucket(&id))
            .await
            .map_err(|e| e.to_string())?
            .map(Primary::Broker)
            .map_err(|e| e.to_string());
    }
    use std::os::unix::fs::MetadataExt as _;
    let path = match stored.engine {
        DatabaseEngine::Sql => state.databases.database_path(&stored.name),
        // The KV owner keeps its lock files and exchanges only data/.
        DatabaseEngine::Kv => state.databases.kv_path(&stored.name).join("data"),
    };
    std::fs::metadata(path)
        .map(|metadata| Primary::Local(metadata.ino()))
        .map_err(|e| format!("read the primary directory of {}: {e}", stored.name))
}

pub(super) async fn mark_unrestored(
    state: &ServerState,
    stored: &StoredDatabase,
    recovery: bool,
    creating: bool,
) -> Result<(), String> {
    let primary = InitialPrimary {
        identity: if creating
            && stored.engine == DatabaseEngine::Kv
            && state.databases.kv.uses_broker()
        {
            Primary::Broker(None)
        } else {
            primary(state, stored).await?
        },
        recovery,
    };
    let bytes = serde_json::to_vec(&primary).map_err(|e| e.to_string())?;
    write_durably(&unrestored_marker(&state.databases, &stored.name), &bytes)
        .map_err(|e| format!("mark the new copy of {}: {e}", stored.name))
}

fn read_unrestored(db: &super::Databases, name: &str) -> Result<Option<InitialPrimary>, String> {
    let bytes = match std::fs::read(unrestored_marker(db, name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("read the restore marker of {name}: {error}")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("invalid restore marker of {name}: {error}"))
}

pub(super) fn awaiting_namespace(db: &super::Databases, name: &str) -> Result<bool, String> {
    Ok(matches!(
        read_unrestored(db, name)?,
        Some(InitialPrimary {
            identity: Primary::Broker(None),
            recovery: true
        })
    ))
}

async fn initial_primary(
    state: &ServerState,
    stored: &StoredDatabase,
) -> Result<Option<InitialPrimary>, String> {
    let name = &stored.name;
    let Some(primary) = read_unrestored(&state.databases, name)? else {
        return Ok(None);
    };
    if primary.identity != self::primary(state, stored).await? {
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
    let marker = unrestored_marker(&state.databases, name);
    let removed = match std::fs::remove_file(&marker) {
        Ok(()) => marker
            .parent()
            .map_or(Ok(()), |dir| std::fs::File::open(dir)?.sync_all()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    removed.map_err(|error| format!("clear the restore marker of {name}: {error}"))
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
        return Ok(Arc::new(StalledStore(store)));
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
struct StalledStore(Arc<object_store::memory::InMemory>);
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
        let _ = (location, payload, opts);
        std::future::pending().await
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
            // PostgreSQL uses full logical snapshots. Coalesce changes from
            // pooled connections into a 15-minute interval. Check on startup.
            schedule(
                &state,
                &mut jobs,
                ticks.is_multiple_of(900 / SCHEDULER_TICK.as_secs()),
            );
            ticks = ticks.wrapping_add(1);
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
    let revoked = revoked_servers(state);
    for stored in databases {
        // A database whose registration failed at startup (or later) is
        // retried, so a transient error does not keep it unavailable until
        // the next restart.
        state.retry_database_registration(&stored.name).await;
        if stored.engine == DatabaseEngine::Kv
            && state.databases.kv.uses_broker()
            && let Ok(id) = StoreId::parse(&stored.name)
        {
            let host = state.databases.kv.clone();
            if let Ok(Err(error)) =
                tokio::task::spawn_blocking(move || host.reconcile_namespace(&id)).await
            {
                tracing::warn!(%error,"Failed to reconcile staged KV bucket");
            }
            let lock = state.databases.lock(&stored.name);
            if let Ok(_guard) = lock.try_lock() {
                retire_revoked_copies(state, &stored, &revoked).await;
            }
        }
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
pub(crate) fn schedule(state: &Arc<ServerState>, jobs: &mut BackupJobs, include_postgres: bool) {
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
        if stored.secrets.backup.is_some()
            && (include_postgres || stored.engine != DatabaseEngine::Sql)
        {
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
            // Other HA gateways can accept writes without the home seeing a socket.
            state.databases.ha.read().is_some()
                || DatabaseId::parse(&stored.name)
                    .is_ok_and(|id| state.databases.host.has_changes(&id))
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

async fn require_backup(
    state: &ServerState,
    stored: &StoredDatabase,
) -> Result<StorageBinding, String> {
    let destination = stored
        .secrets
        .backup
        .as_ref()
        .ok_or_else(|| format!("Backups are not configured for database {}.", stored.name))?;
    crate::network_storage::backup_credentials(state, destination).await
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
    let backup = require_backup(state, stored).await?;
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
        if fenced(&state.databases, &stored.name)? {
            return Err("database was moved to another server".into());
        }
        archive::save(state, stored, remote, claim, reason).await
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
    let remote = store(&require_backup(state, &stored).await?)?;
    let claim = Claim::read(remote.as_ref(), &stored).await?;
    let snapshots: Vec<_> = archive::latest(remote.as_ref(), &stored, &claim.holder.owner)
        .await?
        .into_iter()
        .collect();
    claim.verify(remote.as_ref(), &stored).await?;
    Ok(serde_json::json!({"database":stored.name,"snapshots":snapshots}))
}

pub(crate) async fn delete_all(
    state: &ServerState,
    stored: &StoredDatabase,
) -> Result<usize, String> {
    let Some(backup) = &stored.secrets.backup else {
        return Ok(0);
    };
    let remote = store(&crate::network_storage::backup_credentials(state, backup).await?)?;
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

pub(crate) fn fenced(state: &super::Databases, id: &str) -> Result<bool, String> {
    state
        .database_dir(id)
        .join("fenced")
        .try_exists()
        .map_err(|e| e.to_string())
}

async fn fence_namespace(
    state: &ServerState,
    stored: &StoredDatabase,
    home: String,
    after_broker_loss: bool,
) -> Result<(), String> {
    let kv = state.databases.kv.clone();
    let id = StoreId::parse(&stored.name)?;
    let generation = stored.generation.clone();
    tokio::task::spawn_blocking(move || {
        if after_broker_loss {
            kv.fence_after_broker_loss(&home, &id, &generation)
        } else {
            kv.fence_namespace(&home, &id, &generation)
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// While recovery is in progress only the installer may use this copy.
/// This guard is durable across a process restart and a database swap.
fn recovering(db: &super::Databases, id: &str) -> Result<bool, String> {
    Ok(read_unrestored(db, id)?.is_some_and(|marker| marker.recovery))
}

pub(super) fn unavailable(db: &super::Databases, id: &str) -> Result<bool, String> {
    Ok(fenced(db, id)? || recovering(db, id)?)
}

#[derive(Serialize, Deserialize)]
struct PreparedCopy {
    source: String,
    generation: String,
    suffix: String,
    primary: Primary,
    snapshot: DatabaseSnapshot,
}

// An expired directory entry or an unreachable host is not proof of revocation.
pub(super) fn source_revoked(state: &ServerState, source: &str) -> bool {
    state
        .databases
        .proxy
        .read()
        .as_ref()
        .is_some_and(|proxy| proxy.server_revoked(source))
}

fn revoked_servers(state: &ServerState) -> Arc<Vec<String>> {
    Arc::new(
        state
            .databases
            .proxy
            .read()
            .as_ref()
            .map(|proxy| proxy.revoked_servers(Duration::ZERO))
            .unwrap_or_default(),
    )
}

// Called under the database lock. A prepared receipt is durable before
// handoff, but only activation clears the recovery guard. A fenced source
// must never retire its successor, even if the latter is later revoked.
pub(crate) async fn retire_revoked_copies(
    state: &ServerState,
    stored: &StoredDatabase,
    revoked: &Arc<Vec<String>>,
) {
    let db = &state.databases;
    let name = &stored.name;
    if revoked.is_empty()
        || db
            .backups
            .lock()
            .get(name)
            .is_some_and(|b| b.checked_revocations == *revoked)
        || !db.database_dir(name).join("prepared-move").is_file()
        || !matches!(unavailable(db, name), Ok(false))
    {
        return;
    }
    let Ok(id) = StoreId::parse(name) else { return };
    let kv = db.kv.clone();
    let generation = stored.generation.clone();
    let homes = revoked.clone();
    match tokio::task::spawn_blocking(move || {
        kv.retire_revoked_namespaces(&id, &generation, &homes)
    })
    .await
    {
        Ok(Ok(())) => {
            db.backups
                .lock()
                .entry(name.clone())
                .or_default()
                .checked_revocations = revoked.clone()
        }
        error => tracing::warn!(?error, %name, "Revoked KV copy cleanup will retry"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MoveStep {
    Prepare,
    Activate,
    PrepareAfterLoss,
    ActivateAfterLoss,
}

/// Prepare the actual database, including pg_restore or the broker import,
/// before the old writer is touched. Promotion needs only the holder CAS.
async fn move_copy(
    state: &ServerState,
    id: &str,
    generation: &str,
    source: &str,
    key: Option<&str>,
    step: MoveStep,
) -> Result<serde_json::Value, String> {
    let activate = matches!(step, MoveStep::Activate | MoveStep::ActivateAfterLoss);
    let after_broker_loss = matches!(
        step,
        MoveStep::PrepareAfterLoss | MoveStep::ActivateAfterLoss
    );
    tako_core::validate_database_name(id)?;
    let lock = state.databases.lock(id);
    let _operation = lock.lock().await;
    let stored = state.hosted_database(id)?;
    let own = state
        .databases
        .server_id()
        .ok_or("missing move destination")?;
    if stored.generation != generation
        || source == own
        || source.is_empty()
        || fenced(&state.databases, id)?
    {
        return Err("Invalid database move destination or generation.".into());
    }
    if after_broker_loss
        && (stored.engine != DatabaseEngine::Kv
            || !state.databases.kv.uses_broker()
            || !source_revoked(state, source))
    {
        return Err("KV recovery after broker loss requires a revoked source server.".into());
    }
    if let Some(key) = key
        && super::decode_backup_key(key)?
            != super::decode_backup_key(&stored.secrets.backup_key_base64)?
    {
        return Err("The restore key differs from the database's encryption key.".into());
    }
    let _exclusive = state.databases.start_deleting(id)?;
    let remote = store(&require_backup(state, &stored).await?)?;
    let mut claim = Claim::read(remote.as_ref(), &stored).await?;
    let path = state.databases.database_dir(id).join("prepared-move");
    let owner = &claim.holder.owner;
    if owner.server == own || claim.holder.prepared_for.as_ref() == Some(&own) {
        let receipt: PreparedCopy = serde_json::from_slice(
            &std::fs::read(&path).map_err(|e| format!("Missing prepared move receipt: {e}"))?,
        )
        .map_err(|e| e.to_string())?;
        if receipt.source != source
            || receipt.generation != generation
            || receipt.primary != primary(state, &stored).await?
            || ((claim.holder.pending || owner.server != own) && receipt.suffix != owner.suffix)
        {
            return Err("Prepared copy does not match this move.".into());
        }
        // A pending or completed transfer is durable proof of the handoff.
        // The source may have gone offline before its reply reached the CLI.
        let handed_off = owner.server == own;
        let prior = if handed_off {
            claim
                .holder
                .previous
                .as_ref()
                .ok_or("Missing previous database owner.")?
        } else {
            owner
        };
        if prior.server != source {
            return Err("Prepared copy belongs to another source.".into());
        }
        let needs_fence = !handed_off && !source_revoked(state, source);
        if !activate {
            return Ok(serde_json::json!({"needs_fence": needs_fence}));
        }
        if needs_fence {
            return Err(
                "Fence the current database owner before activating the prepared copy.".into(),
            );
        }
        if !handed_off {
            // Recovery after explicit revocation still uses the verified copy
            // and closes the old broker namespace before changing ownership.
            if stored.engine == DatabaseEngine::Kv {
                fence_namespace(state, &stored, source.to_owned(), after_broker_loss).await?;
            }
            claim.reserve(remote.as_ref(), Some(&own)).await?;
        }
        if claim.holder.pending {
            let mut next = Holder::active(claim.holder.owner.clone());
            next.previous = claim.holder.previous.clone();
            claim.switch(remote.as_ref(), next).await?;
        }
        let restored = archive::finish(state, &stored, receipt.snapshot).await?;
        if stored.engine == DatabaseEngine::Kv && state.databases.kv.uses_broker() {
            retire_revoked_copies(state, &stored, &revoked_servers(state)).await;
        }
        return Ok(restored);
    }
    let redirect = claim
        .holder
        .redirect(source, &own, |target| source_revoked(state, target));
    if activate
        || (redirect.is_none() && (owner.server != source || claim.holder.pending))
        || !recovering(&state.databases, id)?
    {
        return Err("Move requires an isolated destination and an active source.".into());
    }
    let info = state.database_info(&stored)?;
    if !info.bindings.is_empty() || !info.remote_grants.is_empty() {
        return Err("Cannot stage a move over a bound database.".into());
    }
    let snapshot = archive::install(
        state,
        &stored,
        remote.clone(),
        &mut claim,
        archive::Install::PrepareMove,
    )
    .await?;
    mark_unrestored(state, &stored, true, false).await?;
    let receipt = PreparedCopy {
        source: source.to_owned(),
        generation: generation.to_owned(),
        suffix: claim.holder.owner.suffix.clone(),
        primary: primary(state, &stored).await?,
        snapshot,
    };
    write_durably(
        &path,
        &serde_json::to_vec(&receipt).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if let Some(next) = redirect {
        // Publish only after the replacement has its own durable receipt.
        // The CAS rejects a concurrent activation or a second replacement.
        if !claim.holder.pending && stored.engine == DatabaseEngine::Kv {
            fence_namespace(
                state,
                &stored,
                claim.holder.owner.server.clone(),
                after_broker_loss,
            )
            .await?;
        }
        claim.switch(remote.as_ref(), next).await?;
        return Ok(serde_json::json!({"needs_fence": false}));
    }
    let mut prepared = claim.holder.clone();
    prepared.epoch = nanoid::nanoid!();
    prepared.prepared_for = Some(own);
    claim.switch(remote.as_ref(), prepared).await?;
    Ok(serde_json::json!({"needs_fence": !source_revoked(state, source)}))
}

/// The pending claim is proof of a completed physical fence, never an intent
/// to fence later. A lost reply can be retried at either end of the handoff.
pub(super) async fn fence_for_move(
    state: &ServerState,
    id: &str,
    generation: &str,
    target: &str,
) -> Result<(), String> {
    state.hosted_database(id)?;
    let lock = state.databases.lock(id);
    let _guard = lock.lock().await;
    let stored = state.hosted_database(id)?;
    let own = state
        .databases
        .server_id()
        .ok_or("missing database owner")?;
    if stored.generation != generation
        || target.is_empty()
        || target == own
        || state
            .databases
            .proxy
            .read()
            .as_ref()
            .is_some_and(|p| p.server_address(target).is_none())
    {
        return Err("invalid database generation or move target".into());
    }
    let remote = store(&require_backup(state, &stored).await?)?;
    let mut claim = Claim::read(remote.as_ref(), &stored).await?;
    if claim.holder.owner.server == target && fenced(&state.databases, id)? {
        return Ok(());
    }
    if let Ok(destination) =
        std::fs::read_to_string(state.databases.database_dir(id).join("fenced"))
        && destination != target
        && !source_revoked(state, &destination)
    {
        return Err("The existing move must be completed on its original destination.".into());
    }
    if claim.holder.owner.server != own || claim.holder.pending {
        return Err("this server does not own a confirmed backup".into());
    }
    if claim.holder.prepared_for.as_deref() != Some(target) {
        return Err("The destination has not restored the current backup. Retry the move.".into());
    }
    write_durably(
        &state.databases.database_dir(id).join("fenced"),
        target.as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    match stored.engine {
        DatabaseEngine::Sql => {
            let _pause = state
                .databases
                .host
                .pause(&DatabaseId::parse(id)?, "database is moving")
                .await
                .map_err(|e| e.to_string())?;
            state.sync_sql_grants().await?;
            tako_db::postgres::ha::disable(state.databases.database_path(id))
                .await
                .map_err(|e| format!("disable previous database: {e:#}"))?;
        }
        DatabaseEngine::Kv => fence_namespace(state, &stored, own, false).await?,
    }
    claim.reserve(remote.as_ref(), Some(target)).await
}

/// Claim the archive before choosing the latest confirmed backup. Release
/// the claim on failure only if no one has replaced it in the meantime.
pub(crate) async fn restore(
    state: &ServerState,
    id: &str,
    target: DatabaseRestoreTarget,
    key_override: Option<&str>,
) -> Result<serde_json::Value, String> {
    use DatabaseRestoreTarget::*;
    let lost_generation = match &target {
        Latest => None,
        AfterBrokerLoss {
            generation,
            source: None,
        } => Some(generation),
        PrepareMove { source, generation }
        | ActivateMove { source, generation }
        | AfterBrokerLoss {
            generation,
            source: Some(source),
        } => {
            let run = |step| move_copy(state, id, generation, source, key_override, step);
            return match target {
                PrepareMove { .. } => run(MoveStep::Prepare).await,
                ActivateMove { .. } => run(MoveStep::Activate).await,
                _ => {
                    // Both phases verify revocation. Never ask a lost broker
                    // to participate or relax the ordinary handoff protocol.
                    run(MoveStep::PrepareAfterLoss).await?;
                    run(MoveStep::ActivateAfterLoss).await
                }
            };
        }
    };
    state.hosted_database(id)?;
    let lock = state.databases.lock(id);
    let _operation = lock.lock().await;
    // Read under the lock: a delete and create, or a change of backups, may
    // have finished while this waited for it.
    let stored = state.hosted_database(id)?;
    if let Some(key) = key_override
        && super::decode_backup_key(key)?
            != super::decode_backup_key(&stored.secrets.backup_key_base64)?
    {
        return Err("The restore key differs from the database's encryption key.".into());
    }
    let backup = require_backup(state, &stored).await?;
    if fenced(&state.databases, id)? {
        return Err("this copy was fenced for a move. Remove it before recovering here".into());
    }
    let remote = store(&backup)?;
    let mut claim = Claim::read(remote.as_ref(), &stored).await?;
    let source = claim.holder.clone();
    if source.pending {
        return Err(
            "A database move is pending. Resume the move on its prepared destination.".into(),
        );
    }
    let owner = &source.owner.server;
    if owner != UNCLAIMED_HOLDER
        && owner != DELETED_HOLDER
        && Some(owner) != state.databases.server_id().as_ref()
    {
        return Err(format!(
            "Fence the current database owner {owner} before restoring to a different server."
        ));
    }
    if let Some(generation) = lost_generation {
        // A missing catalog cannot supply a primary for the normal rollback
        // check. Keep ownership unchanged and publish only to a vacant address.
        if stored.engine != DatabaseEngine::Kv
            || !state.databases.kv.uses_broker()
            || &stored.generation != generation
            || Some(owner) != state.databases.server_id().as_ref()
            || source.prepared_for.is_some()
            || recovering(&state.databases, id)?
        {
            return Err(
                "Recovery requires the active KV backup owner and matching generation.".into(),
            );
        }
        state
            .databases
            .brokers
            .primary()
            .ensure()
            .await
            .map_err(|e| e.to_string())?;
        let snapshot = archive::install(
            state,
            &stored,
            remote,
            &mut claim,
            archive::Install::AfterBrokerLoss,
        )
        .await?;
        return archive::finish(state, &stored, snapshot).await;
    }
    let original = primary(state, &stored).await?;
    claim
        .reserve(remote.as_ref(), state.databases.server_id().as_deref())
        .await?;
    let restored = archive::restore(state, &stored, remote.clone(), &mut claim).await;
    if let Err(error) = &restored {
        // If the filesystem could not undo an exchange, the live primary
        // may already be on the new history. Never point it at the old one.
        if claim.holder.epoch != source.epoch && primary(state, &stored).await != Ok(original) {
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

/// Install an import under the existing database lock.
pub(crate) async fn replace_locked(
    state: &ServerState,
    stored: &StoredDatabase,
    replacement: PathBuf,
    pause_reason: &str,
) -> Result<Vec<String>, String> {
    if stored.engine == tako_core::DatabaseEngine::Kv {
        return super::snapshots::replace_locked(state, stored, replacement).await;
    }

    let (_, warnings) =
        replace_postgres(state, stored, Some(replacement), None, vec![], pause_reason).await?;
    Ok(warnings)
}

pub(super) async fn replace_postgres(
    state: &ServerState,
    stored: &StoredDatabase,
    import: Option<PathBuf>,
    owner: Option<String>,
    files: Vec<tako_db::Migration>,
    reason: &str,
) -> Result<(tako_db::MigrationReport, Vec<String>), String> {
    let stored = current(state, stored)?;
    if fenced(&state.databases, &stored.name)? {
        return Err("database was moved to another server".into());
    }
    let id = DatabaseId::parse(&stored.name)?;
    let guard = state
        .databases
        .host
        .pause(&id, reason)
        .await
        .map_err(|e| e.to_string())?;
    let fence = state.fence_sql(&stored.name).await?;
    if stored.secrets.backup.is_some() {
        backup_locked(state, &stored, SnapshotReason::Restore)
            .await
            .map_err(|e| format!("Could not back up the live database before replacement: {e}"))?;
    }
    let report = tokio::task::spawn_blocking(move || {
        let _fence = fence;
        let report =
            tako_db::postgres::replace(guard.path(), import.as_deref(), owner.as_deref(), &files)?;
        guard.mark_changed();
        Ok::<_, String>(report)
    })
    .await
    .map_err(|e| e.to_string())??;
    state.sync_sql_grants().await?;
    Ok((report, vec![]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn only_unpopulated_recovery_targets_can_resume_namespace_creation() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::databases::Databases::new(root.path());
        let path = unrestored_marker(&db, "main");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(!awaiting_namespace(&db, "main").unwrap());
        for (identity, recovery, expected) in [
            (Primary::Local(1), true, false),
            (Primary::Broker(Some("imported".into())), true, false),
            (Primary::Broker(None), false, false),
            (Primary::Broker(None), true, true),
        ] {
            let marker = InitialPrimary { identity, recovery };
            std::fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
            assert_eq!(awaiting_namespace(&db, "main").unwrap(), expected);
        }
        std::fs::write(path, b"invalid").unwrap();
        assert!(awaiting_namespace(&db, "main").is_err());
    }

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
    async fn replacing_a_revoked_pending_destination_preserves_the_fence_and_archive() {
        let remote = object_store::memory::InMemory::new();
        let stored = fixture();
        let mut claim = Claim::read(&remote, &stored).await.unwrap();
        claim
            .switch(
                &remote,
                Holder::active(Owner {
                    server: "a".into(),
                    suffix: "verified".into(),
                }),
            )
            .await
            .unwrap();
        claim.reserve(&remote, Some("b")).await.unwrap();
        let mut late = Claim::read(&remote, &stored).await.unwrap();
        assert!(claim.holder.redirect("a", "c", |_| false).is_none());
        assert!(claim.holder.redirect("other", "c", |_| true).is_none());
        let next = claim.holder.redirect("a", "c", |id| id == "b").unwrap();
        claim.switch(&remote, next).await.unwrap();
        assert!(
            late.switch(&remote, Holder::active(late.holder.owner.clone()))
                .await
                .is_err()
        );
        let current = Claim::read(&remote, &stored).await.unwrap().holder;
        assert_eq!(current.owner.server, "c");
        assert_eq!(current.owner.suffix, "verified");
        assert_eq!(current.previous.as_ref().unwrap().server, "a");
        assert!(current.pending);

        // Activation succeeded and another snapshot was published before
        // the client could change the directory from a to c.
        let mut activated = current;
        activated.pending = false;
        activated.owner.suffix = "newest".into();
        assert!(activated.redirect("a", "d", |_| false).is_none());
        let replacement = activated.redirect("a", "d", |id| id == "c").unwrap();
        assert_eq!(replacement.owner.suffix, "newest");
        assert_eq!(replacement.previous.unwrap().server, "a");
        assert!(replacement.pending);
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
        let remote = object_store::memory::InMemory::new();
        let stored = fixture();
        let mut old = Claim::read(&remote, &stored).await.unwrap();
        old.reserve(&remote, Some("old")).await.unwrap();
        let first = Holder::active(Owner {
            server: "old".into(),
            suffix: "initial".into(),
        });
        old.switch(&remote, first).await.unwrap();
        let mut new = Claim::read(&remote, &stored).await.unwrap();
        new.reserve(&remote, Some("new")).await.unwrap();
        let moved = Holder::active(Owner {
            server: "new".into(),
            suffix: "new-snapshot".into(),
        });
        new.switch(&remote, moved).await.unwrap();
        let delayed = Holder::active(Owner {
            server: "old".into(),
            suffix: "delayed".into(),
        });
        assert!(old.switch(&remote, delayed).await.is_err());
        new.verify(&remote, &stored).await.unwrap();
    }
}
