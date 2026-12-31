//! Resolve network secrets only in the agent. Never copy them into a release,
//! database descriptor, application environment or deployment client.
use crate::ServerState;
use std::path::Path;
use tako_core::StorageBinding;
use tako_network::shared::{NETWORK_STORE, RecordKind, STORAGE_SCOPE};

const MISSING: &str =
    "Connect a private S3 bucket with `tako network storage set` before deploying.";

pub(crate) async fn resolve(data: &Path) -> Result<StorageBinding, String> {
    let scope = STORAGE_SCOPE.parse().map_err(|_| "Invalid storage scope")?;
    let snapshot = crate::secret_snapshot::read(data, &scope, &[]).await?;
    if !snapshot.caught_up || snapshot.missing_keys.iter().any(|key| key == NETWORK_STORE) {
        return Err(
            "Network storage has not finished syncing to this server. Retry shortly.".into(),
        );
    }
    let record = snapshot
        .values
        .into_iter()
        .find(|v| v.kind == RecordKind::NetworkStorage && v.name == NETWORK_STORE)
        .ok_or(MISSING)?;
    let binding: StorageBinding = serde_json::from_str(&record.content.value)
        .map_err(|_| "Malformed network storage record")?;
    crate::databases::validate_backup_storage(&binding)?;
    tako_storage::network_id(&binding)?;
    Ok(binding)
}

impl ServerState {
    pub(crate) async fn backup_destination(
        &self,
        explicit: Option<StorageBinding>,
    ) -> Result<Option<StorageBinding>, String> {
        if let Some(binding) = explicit {
            crate::databases::validate_backup_storage(&binding)?;
            return Ok(Some(binding));
        }
        if self.native_services.get().is_none() {
            return Ok(None);
        }
        let mut network = resolve(&self.runtime.data_dir).await?;
        network.access_key_id = None;
        network.secret_access_key = None;
        Ok(Some(network))
    }
}

pub(crate) async fn backup_credentials(
    state: &ServerState,
    destination: &StorageBinding,
) -> Result<StorageBinding, String> {
    if destination.access_key_id.is_some() {
        return Ok(destination.clone());
    }
    let current = resolve(&state.runtime.data_dir).await?;
    if destination.resource != current.resource
        || !tako_core::same_backup_destination(destination, &current)
    {
        return Err(
            "Network backup destination changed. Check the configured bucket before recovery."
                .into(),
        );
    }
    Ok(current)
}
