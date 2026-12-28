//! Consistent, portable copies for manual import and export.

use crate::ServerState;
use crate::state_store::StoredDatabase;
use std::path::{Path, PathBuf};
use tako_core::{DatabaseEngine, SnapshotReason};
use tako_db::DatabaseId;

/// File extension for a PostgreSQL custom dump or a redb KV export.
pub(crate) fn extension(stored: &StoredDatabase) -> &'static str {
    match stored.engine {
        DatabaseEngine::Sql => "dump",
        DatabaseEngine::Kv => "redb",
    }
}

/// Records that the database differs from its last snapshot.
pub(crate) fn mark_changed(state: &ServerState, stored: &StoredDatabase) {
    match stored.engine {
        DatabaseEngine::Sql => {
            if let Ok(id) = DatabaseId::parse(&stored.name) {
                state.databases.host.mark_changed(&id);
            }
        }
        DatabaseEngine::Kv => {
            if let Ok(id) = tako_kv::StoreId::parse(&stored.name) {
                state.databases.kv.mark_changed(&id);
            }
        }
    }
}

/// The size of the database's file on disk.
pub(crate) fn size_bytes(state: &ServerState, stored: &StoredDatabase) -> u64 {
    match stored.engine {
        DatabaseEngine::Sql => DatabaseId::parse(&stored.name)
            .ok()
            .and_then(|id| state.databases.host.size_bytes(&id)),
        DatabaseEngine::Kv => tako_kv::StoreId::parse(&stored.name)
            .ok()
            .and_then(|id| state.databases.kv.size_bytes(&id)),
    }
    .unwrap_or(0)
}

pub(super) async fn copy_contents(
    state: &ServerState,
    stored: &StoredDatabase,
    dest: &Path,
) -> Result<(), String> {
    match stored.engine {
        DatabaseEngine::Sql => {
            let id = DatabaseId::parse(&stored.name)?;
            state
                .databases
                .host
                .export(&id, dest)
                .await
                .map_err(|e| format!("copy database: {e}"))
        }
        DatabaseEngine::Kv => {
            let id = tako_kv::StoreId::parse(&stored.name)?;
            let kv = state.databases.kv.clone();
            let dest = dest.to_owned();
            tokio::task::spawn_blocking(move || kv.export(&id, &dest))
                .await
                .map_err(|e| e.to_string())?
                .map(drop)
                .map_err(|e| format!("export KV store: {e}"))
        }
    }
}

/// Apply a verified redb export without retaining a plaintext copy.
pub(crate) async fn replace_locked(
    state: &ServerState,
    stored: &StoredDatabase,
    replacement: PathBuf,
) -> Result<Vec<String>, String> {
    let id = tako_kv::StoreId::parse(&stored.name)?;
    // The caller read `stored` before it took the lock; a delete and create
    // of the same name meanwhile leaves a different store under it.
    let current = state.hosted_database(&stored.name)?;
    if current.generation != stored.generation {
        return Err(format!(
            "KV store {} was replaced by a new store of the same name meanwhile; nothing was changed.",
            stored.name
        ));
    }
    let mut warnings = Vec::new();
    if current.secrets.backup.is_some()
        && let Err(error) =
            super::backups::backup_locked(state, &current, SnapshotReason::Restore).await
    {
        warnings.push(format!("could not back up the replaced contents: {error}"));
    }
    let kv = state.databases.kv.clone();
    tokio::task::spawn_blocking(move || kv.import(&id, &replacement))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("replace KV store {}: {e}", stored.name))?;
    Ok(warnings)
}
