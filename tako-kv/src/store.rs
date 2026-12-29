//! Local development storage. Network namespaces use JetStream directly.
//! Snapshots use the same logical export on both paths.
mod owner;
use crate::export;
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
pub use owner::remove_hosted_directory;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

pub struct Store {
    path: PathBuf,
    turn: owner::Turn,
    db: Mutex<Option<Connection>>,
    cipher: Aes256Gcm,
    clock: Clock,
    saved: Mutex<Option<u64>>,
}
fn revision(db: &Connection) -> Result<u64> {
    db.query_row("SELECT revision FROM meta", [], |row| row.get::<_, i64>(0))
        .map(|r| r as u64)
        .map_err(storage)
}
impl Store {
    pub fn open(path: &Path, clock: Clock) -> Result<Self> {
        Self::init(path, clock, None)
    }
    fn init(path: &Path, clock: Clock, key: Option<[u8; 32]>) -> Result<Self> {
        let (turn, key) = owner::Turn::init(path, key)?;
        let db=turn.guarded(||{
 let db=Connection::open(path.join("data/kv.db")).map_err(storage)?;
 db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
 BEGIN IMMEDIATE;
 CREATE TABLE IF NOT EXISTS entries(id BLOB PRIMARY KEY, expires INTEGER NOT NULL, payload BLOB NOT NULL) WITHOUT ROWID;
 CREATE INDEX IF NOT EXISTS expiry ON entries(expires) WHERE expires>0;
 CREATE TABLE IF NOT EXISTS meta(revision INTEGER NOT NULL);
 INSERT INTO meta SELECT 0 WHERE NOT EXISTS(SELECT 1 FROM meta);
 COMMIT;").map_err(storage)?;
 Ok(db)
 })?;
        Ok(Self {
            path: path.to_owned(),
            turn,
            db: Mutex::new(Some(db)),
            cipher: Aes256Gcm::new((&key).into()),
            clock,
            saved: Mutex::default(),
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn close(&self) {
        self.db.lock().take();
    }
    fn access<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut lock = self.db.lock();
        self.turn
            .guarded(|| f(lock.as_mut().ok_or(StoreError::Closed)?))
    }
    fn change<T>(&self, f: impl FnOnce(&Connection, u64) -> Result<(T, bool)>) -> Result<T> {
        self.access(|db| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            let now = (self.clock)();
            tx.execute(
                "DELETE FROM entries WHERE expires>0 AND expires<=?1",
                [now as i64],
            )
            .map_err(storage)?;
            let (value, changed) = f(&tx, now)?;
            if changed {
                tx.execute("UPDATE meta SET revision=revision+1", [])
                    .map_err(storage)?;
            }
            tx.commit().map_err(storage)?;
            Ok(value)
        })
    }
    fn write(&self, db: &Connection, key: &str, json: &[u8], expires: u64) -> Result<()> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(storage)?;
        let body = serde_json::to_vec(&(key, std::str::from_utf8(json).map_err(storage)?))
            .map_err(storage)?;
        let id = Sha256::digest(key.as_bytes());
        let aad = [&id[..], &expires.to_be_bytes()].concat();
        let bytes = self
            .cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &body,
                    aad: &aad,
                },
            )
            .map_err(storage)?;
        db.execute(
            "INSERT OR REPLACE INTO entries VALUES(?1,?2,?3)",
            rusqlite::params![
                &id[..],
                i64::try_from(expires).map_err(storage)?,
                [&nonce[..], &bytes].concat()
            ],
        )
        .map_err(storage)?;
        Ok(())
    }
    fn decode(&self, id: &[u8], expires: u64, bytes: Vec<u8>) -> Result<(String, Vec<u8>)> {
        let (nonce, body) = bytes
            .split_at_checked(12)
            .ok_or_else(|| storage("truncated KV record"))?;
        let aad = [id, &expires.to_be_bytes()].concat();
        let plain = self
            .cipher
            .decrypt(
                &Nonce::from(<[u8; 12]>::try_from(nonce).map_err(storage)?),
                Payload {
                    msg: body,
                    aad: &aad,
                },
            )
            .map_err(storage)?;
        let (key, value): (String, String) = serde_json::from_slice(&plain).map_err(storage)?;
        Ok((key, value.into_bytes()))
    }
    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.access(|db| {
            let id = Sha256::digest(key.as_bytes());
            let row = db
                .query_row(
                    "SELECT expires,payload FROM entries WHERE id=?1 AND (expires=0 OR expires>?2)",
                    rusqlite::params![&id[..], (self.clock)() as i64],
                    |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)),
                )
                .optional()
                .map_err(storage)?;
            row.map(|(expires, bytes)| self.decode(&id, expires, bytes).map(|(_, json)| json))
                .transpose()
        })
    }
    pub fn put(&self, key: &str, json: Vec<u8>, ttl_ms: Option<u64>) -> Result<()> {
        self.change(|db, now| {
            let expires = ttl_ms.map_or(0, |ttl| now.saturating_add(ttl).min(i64::MAX as u64));
            self.write(db, key, &json, expires)?;
            Ok(((), true))
        })
    }
    pub fn delete(&self, key: &str) -> Result<bool> {
        self.change(|db, _| {
            let removed = db
                .execute(
                    "DELETE FROM entries WHERE id=?1",
                    [&Sha256::digest(key.as_bytes())[..]],
                )
                .map_err(storage)?
                != 0;
            Ok((removed, removed))
        })
    }
    pub fn stats(&self) -> Result<Stats> {
        self.snapshot(None).map(|r| r.0)
    }
    pub fn export(&self, path: &Path) -> Result<Stats> {
        self.snapshot(Some(path)).map(|r| r.0)
    }
    pub(crate) fn snapshot(&self, path: Option<&Path>) -> Result<(Stats, u64)> {
        self.access(|db| {
            let tx = db.transaction().map_err(storage)?;
            let rev = revision(&tx)?;
            let now = (self.clock)();
            let mut writer = path.map(export::Writer::create).transpose()?;
            let mut stmt = tx
                .prepare("SELECT id,expires,payload FROM entries WHERE expires=0 OR expires>?1")
                .map_err(storage)?;
            let mut rows = stmt.query([now as i64]).map_err(storage)?;
            let mut stats = Stats::default();
            while let Some(row) = rows.next().map_err(storage)? {
                let id: Vec<u8> = row.get(0).map_err(storage)?;
                let expires = row.get::<_, i64>(1).map_err(storage)? as u64;
                let (key, json) = self.decode(&id, expires, row.get(2).map_err(storage)?)?;
                if let Some(w) = writer.as_mut() {
                    w.insert(&key, expires, &json)?;
                }
                stats.keys += 1;
                stats.bytes += weight(&key, json.len());
                stats.expires += u64::from(expires != 0);
            }
            if let Some(w) = writer {
                w.finish(now)?;
            }
            Ok((stats, rev))
        })
    }
    pub(crate) fn confirm(&self, revision: u64) {
        *self.saved.lock() = Some(revision);
    }
    pub fn mark_changed(&self) {
        *self.saved.lock() = None;
    }
    pub fn mark_new(&self) {
        self.confirm(0);
    }
    pub fn has_changes(&self) -> bool {
        let Some(rev) = *self.saved.lock() else {
            return true;
        };
        self.access(|db| revision(db)).ok() != Some(rev)
    }
    pub fn import(&self, path: &Path) -> Result<Stats> {
        let input = export::Reader::open(path)?;
        input.check()?;
        self.change(|db, now| {
            db.execute("DELETE FROM entries", []).map_err(storage)?;
            let mut stats = Stats::default();
            for entry in input.entries()? {
                let (key, expires, json) = entry?;
                if expires != 0 && expires <= now {
                    continue;
                }
                self.write(db, &key, &json, expires)?;
                stats.keys += 1;
                stats.bytes += weight(&key, json.len());
                stats.expires += u64::from(expires != 0);
            }
            Ok((stats, true))
        })
    }
}
pub fn create_with_key(path: &Path, key: [u8; 32]) -> Result<()> {
    Store::init(path, system_clock(), Some(key)).map(drop)
}
pub fn create(path: &Path) -> Result<()> {
    Store::open(path, system_clock()).map(drop)
}
#[cfg(test)]
mod tests;
