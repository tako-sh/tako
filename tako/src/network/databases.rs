//! Database records in the network state, for SQL databases and KV
//! stores alike.
//!
//! A database's name identifies it within the network. Each database has two
//! records under its name: a directory record with its home server, which
//! every member that may deploy can read, and its snapshot key,
//! which only administrators can read. Deleting a database publishes
//! tombstones for both.

use super::{
    Result,
    records::{Expected, mutate, read},
};
use crate::config::LocalNetwork;
use serde::{Deserialize, Serialize};
use tako_network::ProjectEnv;
use tako_network::shared::{DATABASE_SCOPE, RecordAddress, RecordKind};
use zeroize::Zeroizing;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DatabaseRecord {
    pub name: String,
    /// Device ID of the server that hosts the database.
    pub server: String,
    /// Tells this database apart from earlier ones with the same name.
    pub generation: String,
    pub created_at_unix_secs: u64,
    /// SQL database or a KV store. Both share the network's names.
    #[serde(default, skip_serializing_if = "tako_core::DatabaseEngine::is_sql")]
    pub engine: tako_core::DatabaseEngine,
}

fn scope() -> Result<ProjectEnv> {
    Ok(DATABASE_SCOPE.parse()?)
}

/// The network's databases, sorted by name.
pub(crate) fn list(alias: &LocalNetwork) -> Result<Vec<DatabaseRecord>> {
    list_from(alias, false)
}

/// Dry runs consult the authenticated cache without contacting a server.
pub(crate) fn list_from(alias: &LocalNetwork, cached: bool) -> Result<Vec<DatabaseRecord>> {
    let mut records = Vec::new();
    for (name, value) in read(alias, RecordKind::Database, cached)? {
        let record: DatabaseRecord = serde_json::from_str(&value)?;
        if record.name != name {
            return Err(format!(
                "Database directory entry for '{name}' contains a different name."
            )
            .into());
        }
        records.push(record);
    }
    Ok(records)
}

/// The key record of a database is named after its name and generation.
/// Two records cannot be published together, so when the same name is
/// created twice at once, each create's key keeps its own address and the
/// directory record that wins still finds the key that matches it.
fn key_name(record: &DatabaseRecord) -> String {
    format!("{}.{}", record.name, record.generation)
}

/// The key that encrypts a database's snapshots. Administrators only.
pub(crate) fn backup_key(
    alias: &LocalNetwork,
    record: &DatabaseRecord,
) -> Result<Zeroizing<String>> {
    read(alias, RecordKind::DatabaseKey, false)?
        .remove(&key_name(record))
        .ok_or_else(|| {
            format!(
                "The snapshot key of database '{}' is not available to this device; it needs full access.",
                record.name
            )
            .into()
        })
}

/// A create is conditional on a *particular* vacancy. Reusing a name
/// after deletion has a different revision, even on another server.
pub(crate) fn vacancy(alias: &LocalNetwork, name: &str) -> Result<u64> {
    tako_core::validate_database_name(name)?;
    let scope = scope()?;
    let (_, cache) = super::state::pull(alias, Some(scope.clone()))?;
    let address = RecordAddress {
        scope,
        kind: RecordKind::Database,
        name: name.into(),
    };
    let latest = cache.latest()?;
    match latest.get(&address) {
        Some(record) if record.plaintext.is_some() => {
            Err(format!("The network already has a database or KV store named '{name}'.").into())
        }
        Some(record) => Ok(record.revision),
        None => Ok(0),
    }
}

pub(crate) fn publish_key(alias: &LocalNetwork, record: &DatabaseRecord, key: &str) -> Result<()> {
    mutate(
        alias,
        RecordKind::DatabaseKey,
        &key_name(record),
        Some(key),
        Expected::Key,
    )
}

pub(crate) fn publish_create(
    alias: &LocalNetwork,
    record: &DatabaseRecord,
    vacancy: u64,
) -> Result<()> {
    mutate(
        alias,
        RecordKind::Database,
        &record.name,
        Some(&serde_json::to_string(record)?),
        Expected::Vacant(vacancy),
    )
}

pub(crate) fn publish_move(
    alias: &LocalNetwork,
    previous: &DatabaseRecord,
    record: &DatabaseRecord,
) -> Result<()> {
    mutate(
        alias,
        RecordKind::Database,
        &record.name,
        Some(&serde_json::to_string(record)?),
        Expected::Home(previous),
    )
}

pub(crate) fn remove(alias: &LocalNetwork, record: &DatabaseRecord) -> Result<()> {
    tako_core::validate_database_name(&record.name)?;
    mutate(
        alias,
        RecordKind::Database,
        &record.name,
        None,
        Expected::Home(record),
    )?;
    remove_key(alias, record)
}

pub(crate) fn remove_key(alias: &LocalNetwork, record: &DatabaseRecord) -> Result<()> {
    mutate(
        alias,
        RecordKind::DatabaseKey,
        &key_name(record),
        None,
        Expected::Key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_reject_unknown_fields() {
        let record = DatabaseRecord {
            name: "main".into(),
            server: "a".repeat(64),
            generation: "0123456789abcdef0123456789abcdef".into(),
            created_at_unix_secs: 1,
            engine: tako_core::DatabaseEngine::Sql,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(
            serde_json::from_str::<DatabaseRecord>(&json).unwrap(),
            record
        );
        assert!(!json.contains("engine"), "SQL records keep their shape");
        let kv = DatabaseRecord {
            engine: tako_core::DatabaseEngine::Kv,
            ..record.clone()
        };
        let kv_json = serde_json::to_string(&kv).unwrap();
        assert!(kv_json.contains(r#""engine":"kv""#));
        assert_eq!(
            serde_json::from_str::<DatabaseRecord>(&kv_json).unwrap(),
            kv
        );
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["extra"] = true.into();
        assert!(serde_json::from_value::<DatabaseRecord>(value).is_err());
        assert!(
            scope().is_ok(),
            "the database scope is a valid address scope"
        );
        // The longest name and its generation still make a valid address.
        let longest = DatabaseRecord {
            name: "a".repeat(63),
            ..record
        };
        RecordAddress {
            scope: scope().unwrap(),
            kind: RecordKind::DatabaseKey,
            name: key_name(&longest),
        }
        .validate()
        .unwrap();
    }
}
