use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    StateStore, StateStoreError,
    schema::{LOCK, MODE},
};
use redb::{ReadTransaction, ReadableDatabase, ReadableTable};
use tako_core::UpgradeMode;

fn mode(tx: &ReadTransaction) -> Result<UpgradeMode, StateStoreError> {
    let table = tx.open_table(MODE)?;
    match table.get(())?.as_ref().map(|v| v.value()) {
        Some("normal") => Ok(UpgradeMode::Normal),
        Some("upgrading") => Ok(UpgradeMode::Upgrading),
        other => Err(StateStoreError::InvalidData(format!(
            "invalid server mode: {other:?}"
        ))),
    }
}

/// Observe mode and ownership in one snapshot without opening a writable store.
pub(crate) fn promotion_allowed(path: &Path) -> Result<bool, StateStoreError> {
    let tx = super::read_only(path)?.begin_read()?;
    super::schema::validate(&tx)?;
    Ok(mode(&tx)? == UpgradeMode::Normal && tx.open_table(LOCK)?.get(())?.is_none())
}

impl StateStore {
    pub fn set_server_mode(&self, mode: UpgradeMode) -> Result<(), StateStoreError> {
        let value = match mode {
            UpgradeMode::Normal => "normal",
            UpgradeMode::Upgrading => "upgrading",
        };
        self.write(|tx| {
            tx.open_table(MODE)?.insert((), value)?;
            Ok(())
        })
    }

    pub fn server_mode(&self) -> Result<UpgradeMode, StateStoreError> {
        mode(&self.db.begin_read()?)
    }

    pub(crate) const UPGRADE_LOCK_STALE_SECS: i64 = 600;

    // A failed enter or exit must never commit the owner without its mode.
    pub fn try_acquire_upgrade_lock(&self, owner: &str) -> Result<bool, StateStoreError> {
        self.write(|tx| {
            let mut lock = tx.open_table(LOCK)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| StateStoreError::InvalidData(e.to_string()))?
                .as_secs() as i64;
            if let Some(row) = lock.get(())? {
                let (current, acquired) = row.value();
                if current == owner {
                    return Ok(true);
                }
                if now.saturating_sub(acquired) <= Self::UPGRADE_LOCK_STALE_SECS {
                    return Ok(false);
                }
            }
            lock.insert((), (owner, now))?;
            tx.open_table(MODE)?.insert((), "upgrading")?;
            Ok(true)
        })
    }

    pub fn release_upgrade_lock(&self, owner: &str) -> Result<bool, StateStoreError> {
        self.write(|tx| {
            let mut lock = tx.open_table(LOCK)?;
            if !lock.get(())?.is_some_and(|v| v.value().0 == owner) {
                return Ok(false);
            }
            lock.remove(())?;
            tx.open_table(MODE)?.insert((), "normal")?;
            Ok(true)
        })
    }

    pub fn upgrade_lock_owner(&self) -> Result<Option<String>, StateStoreError> {
        let tx = self.db.begin_read()?;
        Ok(tx
            .open_table(LOCK)?
            .get(())?
            .map(|v| v.value().0.to_owned()))
    }
}
