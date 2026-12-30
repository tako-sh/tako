use redb::{ReadTransaction, ReadableTable, TableDefinition, WriteTransaction};

use super::{STATE_SCHEMA_VERSION, StateStoreError};

pub(super) type BlobTable = TableDefinition<'static, &'static str, &'static [u8]>;
pub(super) const SECRETS: BlobTable = TableDefinition::new("app_secrets");
pub(super) const TOKENS: BlobTable = TableDefinition::new("app_compose_tokens");
pub(super) const STORAGES: BlobTable = TableDefinition::new("app_storages");
pub(super) const BINDINGS: BlobTable = TableDefinition::new("app_databases");
pub(super) const SSL: BlobTable = TableDefinition::new("app_ssl");
pub(super) const GRANTS: BlobTable = TableDefinition::new("database_grants");

pub(super) const FORMAT: TableDefinition<(), i32> = TableDefinition::new("format");
pub(super) const APPS: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("apps");
pub(super) const ROUTING: TableDefinition<(&str, &str), &str> =
    TableDefinition::new("release_routing");
pub(super) const DATABASES: TableDefinition<&str, (&str, u64, &str, &[u8])> =
    TableDefinition::new("databases");
pub(super) const REVISIONS: TableDefinition<&str, i64> = TableDefinition::new("schedule_revisions");
pub(super) const PENDING: TableDefinition<&str, &str> = TableDefinition::new("compose_pending");
pub(super) const DELETING: TableDefinition<&str, ()> = TableDefinition::new("deleting");
pub(super) const PENDING_HTTP: TableDefinition<&str, &str> = TableDefinition::new("http_pending");
pub(super) const MODE: TableDefinition<(), &str> = TableDefinition::new("server_mode");
pub(super) const LOCK: TableDefinition<(), (&str, i64)> = TableDefinition::new("upgrade_lock");
pub(super) const DRAIN: TableDefinition<(), (bool, u64)> = TableDefinition::new("drain");

pub(super) fn validate(tx: &ReadTransaction) -> Result<(), StateStoreError> {
    let format = tx.open_table(FORMAT)?;
    let version = format
        .get(())?
        .ok_or_else(|| StateStoreError::InvalidData("missing server state format".into()))?;
    if version.value() != STATE_SCHEMA_VERSION {
        return Err(StateStoreError::UnsupportedSchemaVersion {
            found: version.value(),
        });
    }
    Ok(())
}

pub(super) fn initialize(tx: &WriteTransaction) -> Result<(), StateStoreError> {
    tx.open_table(FORMAT)?.insert((), STATE_SCHEMA_VERSION)?;
    tx.open_table(APPS)?;
    tx.open_table(ROUTING)?;
    tx.open_table(DATABASES)?;
    tx.open_table(REVISIONS)?;
    tx.open_table(PENDING)?;
    tx.open_table(PENDING_HTTP)?;
    tx.open_table(DELETING)?;
    tx.open_table(LOCK)?;
    tx.open_table(MODE)?.insert((), "normal")?;
    tx.open_table(DRAIN)?.insert((), (false, 0))?;
    for table in [SECRETS, TOKENS, STORAGES, BINDINGS, SSL, GRANTS] {
        tx.open_table(table)?;
    }
    Ok(())
}
