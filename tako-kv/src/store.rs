//! Storage for one Tako KV binding. Limebase owns the encrypted native database.
//! Portable logical exports retain their independent redb container.
mod owner;
pub use owner::remove_hosted_directory;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use limebase::{Kv, kv::KvSnapshot};
use parking_lot::Mutex;

use crate::export;
use owner::{Mutation, Owner};

pub const KEY_OVERHEAD: u64 = 64;
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    })
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Storage(String),
    #[error("the store is closed")]
    Closed,
    #[error("{0}")]
    Invalid(String),
}

pub(crate) fn storage(error: impl std::fmt::Display) -> StoreError {
    StoreError::Storage(error.to_string())
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Stats {
    pub bytes: u64,
    pub keys: u64,
    pub expires: u64,
}

pub(crate) fn weight(key: &str, json_len: usize) -> u64 {
    KEY_OVERHEAD + key.len() as u64 + json_len as u64
}
fn timestamp(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

pub struct Store {
    path: PathBuf,
    owner: Owner,
    clock: Clock,
    // This process's last successful backup, compared with Limebase's durable
    // revision so writes from another owner are also visible to the scheduler.
    saved: Arc<Mutex<Option<u64>>>,
}

impl Store {
    pub fn open(path: &Path, clock: Clock) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            owner: Owner::start(path, clock.clone())?,
            clock,
            saved: Default::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn close(&self) {
        self.owner.close();
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let key = key.to_owned();
        let clock = self.clock.clone();
        self.owner.run(move |kv, runtime| {
            runtime
                .block_on(kv.get_item_at(&key, timestamp(clock())))
                .map_err(storage)
        })
    }

    pub fn put(&self, key: &str, json: Vec<u8>, ttl_ms: Option<u64>) -> Result<()> {
        self.owner
            .mutate(Mutation::Put {
                key: key.to_owned(),
                value: json,
                ttl_ms,
            })
            .map(drop)
    }

    pub fn delete(&self, key: &str) -> Result<bool> {
        self.owner.mutate(Mutation::Delete(key.to_owned()))
    }

    pub fn stats(&self) -> Result<Stats> {
        let clock = self.clock.clone();
        self.owner.run(move |kv, runtime| {
            runtime.block_on(async {
                let read = kv.snapshot_at(timestamp(clock())).await.map_err(storage)?;
                let stats = read.stats().await.map_err(storage)?;
                read.finish().await.map_err(storage)?;
                Ok(Stats {
                    bytes: stats.bytes + KEY_OVERHEAD * stats.keys,
                    keys: stats.keys,
                    expires: stats.expiring,
                })
            })
        })
    }

    pub async fn backup(
        self: &Arc<Self>,
        archive: limebase::Database,
    ) -> Result<Option<limebase::Receipt>> {
        // Acquire the lease in order with ordinary operations, then release
        // the owner queue for reads and writes. Cancellation drops the lease
        // and the transfer together without marking the store as backed up.
        let store = self.clone();
        let lease = tokio::task::spawn_blocking(move || store.owner.pin_backup())
            .await
            .map_err(storage)??;
        let receipt = lease.kv.backup(&archive).await.map_err(storage)?;
        *self.saved.lock() = Some(receipt.map_or(0, |r| r.revision));
        Ok(receipt)
    }

    pub fn restore_local(&self, staged: &Path) -> Result<()> {
        self.owner.restore(&self.path, staged, self.saved.clone())
    }

    pub fn export_to(&self, path: &Path) -> Result<Stats> {
        let path = path.to_owned();
        let clock = self.clock.clone();
        self.owner.run(move |kv, runtime| {
            runtime.block_on(async {
                let now = clock();
                let read = kv.snapshot_at(timestamp(now)).await.map_err(storage)?;
                let stats = export_snapshot(&read, &path, now).await?;
                read.finish().await.map_err(storage)?;
                Ok(stats)
            })
        })
    }

    pub fn mark_changed(&self) {
        *self.saved.lock() = None;
    }
    pub fn has_changes(&self) -> bool {
        let Some(saved) = *self.saved.lock() else {
            return true;
        };
        self.owner
            .run(|kv, runtime| runtime.block_on(revision(kv)))
            .ok()
            != Some(saved)
    }
    pub fn mark_new(&self) {
        // A write may already have landed after this store was registered.
        *self.saved.lock() = Some(0);
    }

    pub fn replace_from(&self, path: &Path) -> Result<Stats> {
        // Keep this validated read transaction pinned through import.
        let input = export::Reader::open(path)?;
        input.check()?;
        let clock = self.clock.clone();
        self.owner.run(move |kv, runtime| {
            runtime.block_on(async {
                let now = clock();
                let mut write = kv.begin_write_at(timestamp(now)).await.map_err(storage)?;
                write.clear().await.map_err(storage)?;
                let mut stats = Stats::default();
                for entry in input.entries()? {
                    let (key, expires, json) = entry?;
                    if expires != 0 && expires <= now {
                        continue;
                    }
                    stats.keys += 1;
                    stats.bytes += weight(&key, json.len());
                    stats.expires += u64::from(expires != 0);
                    write
                        .set_item_until(&key, json, (expires != 0).then(|| timestamp(expires)))
                        .await
                        .map_err(storage)?;
                }
                write.commit().await.map_err(storage)?;
                Ok(stats)
            })
        })
    }
}

async fn revision(kv: &Kv) -> Result<u64> {
    let read = kv.snapshot().await.map_err(storage)?;
    let revision = read.revision();
    read.finish().await.map_err(storage)?;
    Ok(revision)
}

async fn export_snapshot(read: &KvSnapshot, path: &Path, now: u64) -> Result<Stats> {
    let mut writer = export::Writer::create(path)?;
    let mut rows = read.entries().await.map_err(storage)?;
    while let Some(row) = rows.next().await.map_err(storage)? {
        writer.insert(&row.key, row.expires_at_ms.unwrap_or(0) as u64, &row.value)?;
    }
    writer.finish(now)
}

pub fn create_with_key(path: &Path, key: [u8; 32]) -> Result<()> {
    Owner::start_with_key(path, system_clock(), Some(key))?.close();
    Ok(())
}

pub fn create_file(path: &Path) -> Result<()> {
    Owner::start(path, system_clock())?.close();
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_archive(root: &Path) -> limebase::Database {
    let key = std::fs::read(root.join("key")).unwrap().try_into().unwrap();
    let store = limebase::open_local_store(root.with_extension("archive")).unwrap();
    limebase::Database::new_local(Arc::new(store), Default::default(), key)
}

#[cfg(test)]
mod tests;
