use std::fs::{OpenOptions, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use redb::{Database, ReadableDatabase, ReadableTable, WriteTransaction, backends::FileBackend};
use schema::BlobTable;

mod app_registry;
mod bindings;
mod compose;
mod databases;
pub(crate) use databases::{AppDatabase, DatabaseSecrets, StoredDatabase};
mod credentials;
mod device_key;
mod drain;
pub(crate) use drain::{DrainLease, wait_for_lease};
mod encryption;
mod release_routing;
mod schema;
pub(crate) use release_routing::ReleaseRouting;
mod upgrade;

#[cfg(test)]
pub(crate) use app_registry::load_persisted_releases_read_only;
pub use device_key::load_or_create_device_key;

pub(crate) const STATE_FILE: &str = "state.redb";
const STATE_SCHEMA_VERSION: i32 = 0;
const WRITE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct PersistedApp {
    /// Available even when the release manifest is missing during a drain.
    pub(crate) compose: bool,
    pub config: crate::instances::ProjectConfig,
    pub routes: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedRelease {
    pub(crate) app_id: String,
    pub(crate) version: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StateStoreError {
    #[error("server state storage: {0}")]
    Storage(String),

    #[error("invalid data: {0}")]
    InvalidData(String),

    #[error("unsupported schema version: {found}")]
    UnsupportedSchemaVersion { found: i32 },

    /// An app's workflow database did not answer; a retry can succeed.
    #[error("workflow database unavailable: {0}")]
    WorkflowStoreUnavailable(String),
}

macro_rules! storage_errors {
    ($($ty:ty),+ $(,)?) => {$(
        impl From<$ty> for StateStoreError {
            fn from(error: $ty) -> Self { Self::Storage(error.to_string()) }
        }
    )+};
}
storage_errors!(
    std::io::Error,
    redb::DatabaseError,
    redb::TransactionError,
    redb::StorageError,
    redb::TableError,
    redb::CommitError
);

impl From<serde_json::Error> for StateStoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidData(error.to_string())
    }
}

pub struct StateStore {
    path: PathBuf,
    encryption_key: [u8; 32],
    db: Database,
    pub(crate) release_changes: tokio::sync::watch::Sender<()>,
    #[cfg(test)]
    fail_app_commit: std::sync::atomic::AtomicBool,
}

fn builder() -> redb::Builder {
    let mut builder = Database::builder();
    builder
        .set_concurrency_mode(redb::ConcurrencyMode::MultiWriter)
        .set_cache_size(4 * 1024 * 1024);
    builder
}

#[cfg(test)]
fn read_only(path: &Path) -> Result<redb::ReadOnlyDatabase, StateStoreError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    Ok(builder().open_read_only_with_backend(FileBackend::new(file))?)
}

fn begin_write(db: &Database) -> Result<WriteTransaction, StateStoreError> {
    let deadline = Instant::now() + WRITE_LOCK_TIMEOUT;
    let mut delay = Duration::from_millis(1);
    loop {
        match db.try_begin_write() {
            Err(redb::TransactionError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(StateStoreError::Storage(
                        "timed out waiting for the server state writer".into(),
                    ));
                }
                std::thread::sleep(delay.min(remaining));
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            result => return Ok(result?),
        }
    }
}

impl StateStore {
    pub(crate) fn replay_socket(&self) -> PathBuf {
        self.path.with_file_name("replay.sock")
    }

    pub fn open(path: PathBuf, encryption_key: [u8; 32]) -> Result<Self, StateStoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        let db = builder().create_with_backend(FileBackend::new(file))?;
        // Serialize first initialization across independently starting servers.
        let tx = begin_write(&db)?;
        if tx.list_tables()?.next().is_none() {
            schema::initialize(&tx)?;
            tx.commit()?;
        } else {
            drop(tx);
            schema::validate(&db.begin_read()?)?;
        }
        Ok(Self {
            path,
            encryption_key,
            db,
            release_changes: tokio::sync::watch::channel(()).0,
            #[cfg(test)]
            fail_app_commit: Default::default(),
        })
    }

    fn write<T>(
        &self,
        f: impl FnOnce(&WriteTransaction) -> Result<T, StateStoreError>,
    ) -> Result<T, StateStoreError> {
        let tx = begin_write(&self.db)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    fn write_app(
        &self,
        f: impl FnOnce(&WriteTransaction) -> Result<(), StateStoreError>,
    ) -> Result<(), StateStoreError> {
        self.write(|tx| {
            f(tx)?;
            #[cfg(test)]
            if self
                .fail_app_commit
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(StateStoreError::Storage(
                    "injected app commit failure".into(),
                ));
            }
            Ok(())
        })?;
        self.release_changes.send_replace(());
        Ok(())
    }

    fn get_encrypted_row(
        &self,
        table: BlobTable,
        app: &str,
    ) -> Result<Option<Vec<u8>>, StateStoreError> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(table)?;
        table
            .get(app)?
            .map(|v| encryption::decrypt_blob(&self.encryption_key, v.value()))
            .transpose()
    }

    #[cfg(test)]
    fn set_encrypted_row(
        &self,
        table: BlobTable,
        app: &str,
        plaintext: &[u8],
    ) -> Result<(), StateStoreError> {
        let bytes = encryption::encrypt_blob(&self.encryption_key, plaintext)?;
        self.write(|tx| {
            tx.open_table(table)?.insert(app, bytes.as_slice())?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub fn delete_secrets(&self, app: &str) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(schema::SECRETS)?.remove(app)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
