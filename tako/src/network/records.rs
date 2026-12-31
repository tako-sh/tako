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
use super::databases::DatabaseRecord;

fn scope(kind: RecordKind) -> Result<ProjectEnv> {
    Ok(match kind {
        RecordKind::NetworkStorage => tako_network::shared::STORAGE_SCOPE,
        RecordKind::Database | RecordKind::DatabaseKey => DATABASE_SCOPE,
        _ => return Err("Expected a network resource".into()),
    }
    .parse()?)
}

/// Decrypts the readable records of `kind`, by name.
pub(crate) fn read(
    alias: &LocalNetwork,
    kind: RecordKind,
    cached: bool,
) -> Result<std::collections::BTreeMap<String, Zeroizing<String>>> {
    let scope = scope(kind)?;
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
        // Only a tombstone is absent. Missing recipient keys are errors.
        let Some(bytes) = record.open(&cache, &keys, &device)? else {
            continue;
        };
        let content: RecordContent = serde_json::from_slice(&bytes)?;
        values.insert(record.address.name.clone(), content.value);
    }
    Ok(values)
}

pub(crate) enum Expected<'a> {
    Storage(&'a tako_core::StorageBinding),
    Key,
    Vacant(u64),
    Home(&'a DatabaseRecord),
}

pub(crate) fn mutate(
    alias: &LocalNetwork,
    kind: RecordKind,
    name: &str,
    value: Option<&str>,
    expected: Expected<'_>,
) -> Result<()> {
    let scope = scope(kind)?;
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
    if !matches!(expected, Expected::Key | Expected::Storage(_)) && existing == value {
        return Ok(());
    }
    let matches = match expected {
        Expected::Storage(next) => {
            if let Some(current) = current {
                let keys =
                    LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
                let device = profile.request().device_id_for(&network)?;
                if let Some(bytes) = current.open(&cache, &keys, &device)? {
                    let content: RecordContent = serde_json::from_slice(&bytes)?;
                    let previous: tako_core::StorageBinding = serde_json::from_str(&content.value)?;
                    if !tako_core::same_backup_destination(&previous, next) {
                        return Err("Changing the network bucket would orphan releases and backups. Rotate credentials for the same destination.".into());
                    }
                }
            }
            true
        }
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
        return Err("Unexpected network record publication response".into());
    };
    if receipt.id != mutation.id || receipt.address != mutation.address {
        return Err("Network record publication response does not match the request".into());
    }
    // A receipt confirms publication. Losing the cache refresh cannot undo it.
    if let Err(error) = super::state::pull(alias, Some(scope)) {
        tracing::warn!(%error, "Network record published, local refresh deferred");
    }
    Ok(())
}
