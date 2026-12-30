//! Database records in the network state, for SQL databases and KV
//! stores alike.
//!
//! A database's name identifies it within the network. Each database has two
//! records under its name: a directory record with its home server, which
//! every member that may deploy can read, and its snapshot key,
//! which only administrators can read. Deleting a database publishes
//! tombstones for both.

use serde::{Deserialize, Serialize};
use tako_network::api::{RpcRequest, RpcResponse};
use tako_network::sealed::SealedValue;
use tako_network::shared::{
    DATABASE_SCOPE, RecordAddress, RecordContent, RecordKind, RecordMutation,
};
use tako_network::{LocalDeviceKeys, ProjectEnv, RequestId};
use zeroize::Zeroizing;

use super::Result;
use crate::config::LocalNetwork;

/// How long a publication may be retried before it expires.
const PUBLICATION_SECONDS: u64 = 10 * 60;

/// Where a database lives.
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

/// Decrypts the readable records of `kind`, by name.
fn read(
    alias: &LocalNetwork,
    kind: RecordKind,
    cached: bool,
) -> Result<std::collections::BTreeMap<String, Zeroizing<String>>> {
    let scope = scope()?;
    let (profile, cache) = if cached {
        let Some(cache) = super::state::read_cache(alias)? else {
            return Ok(Default::default());
        };
        (super::load_profile(alias)?, cache)
    } else {
        super::state::pull(alias, Some(scope.clone()))?
    };
    let keys = LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
    let device = profile.request().device_id_for(&cache.network)?;
    let mut values = std::collections::BTreeMap::new();
    for record in cache.latest()?.values() {
        if record.address.scope != scope || record.address.kind != kind {
            continue;
        }
        // Only a tombstone is absent. A missing recipient key must never
        // turn an existing database into a candidate for automatic creation.
        let Some(bytes) = record.open(&cache, &keys, &device)? else {
            continue;
        };
        let content: RecordContent = serde_json::from_slice(&bytes)?;
        values.insert(record.address.name.clone(), content.value);
    }
    Ok(values)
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

enum Expected<'a> {
    Key,
    Vacant(u64),
    Home(&'a DatabaseRecord),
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

fn mutate(
    alias: &LocalNetwork,
    kind: RecordKind,
    name: &str,
    value: Option<&str>,
    expected: Expected<'_>,
) -> Result<()> {
    let scope = scope()?;
    let (profile, cache) = super::state::pull(alias, Some(scope.clone()))?;
    let network = profile.snapshot().network.id.clone();
    let issuer = super::client::available_server(&profile)?;
    let members = profile.snapshot().effective_members(super::now()?)?;
    let recipient = &members
        .get(&issuer)
        .ok_or("The publishing server is no longer a network member")?
        .request
        .encryption_public_key;
    let address = RecordAddress {
        scope: scope.clone(),
        kind,
        name: name.to_owned(),
    };
    let latest = cache.latest()?;
    let current = latest.get(&address);
    let observed_revision = current.map_or(0, |record| record.revision);
    let existing = current
        .and_then(|r| r.plaintext.as_ref())
        .map(|v| v.value.as_str());
    if !matches!(expected, Expected::Key) && existing == value {
        return Ok(());
    }
    let matches = match expected {
        Expected::Key => true,
        Expected::Vacant(revision) => observed_revision == revision && existing.is_none(),
        Expected::Home(previous) => {
            existing
                .map(serde_json::from_str::<DatabaseRecord>)
                .transpose()?
                .as_ref()
                == Some(previous)
        }
    };
    if !matches {
        return Err(format!(
            "The directory entry for {name} changed. Refresh the network before retrying."
        )
        .into());
    }
    let mut mutation = RecordMutation {
        id: RequestId::random()?,
        observed_revision,
        expires_at: super::now()?
            .checked_add(PUBLICATION_SECONDS)
            .ok_or("Publication deadline overflow")?,
        address,
        value: None,
    };
    if let Some(value) = value {
        let content = RecordContent {
            bindings: Default::default(),
            value: Zeroizing::new(value.to_owned()),
            expires_on: None,
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&content)?);
        mutation.value = Some(SealedValue::seal(
            recipient,
            &bytes,
            &mutation.context(&network)?,
        )?);
    }
    let RpcResponse::RecordPublished(receipt) = super::client::call(
        &profile,
        &issuer,
        RpcRequest::PublishRecord(Box::new(mutation.clone())),
    )?
    else {
        return Err("Unexpected database record publication response".into());
    };
    if receipt.id != mutation.id || receipt.address != mutation.address {
        return Err("Database record publication response does not match the request".into());
    }
    // A receipt confirms publication. Losing the cache refresh cannot undo it.
    if let Err(error) = super::state::pull(alias, Some(scope)) {
        tracing::warn!(%error, "Database record published, local refresh deferred");
    }
    Ok(())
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
