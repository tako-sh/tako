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
        #[cfg(test)]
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

use tako_compose::image_bundle::retained::Store;

pub(crate) async fn images(data: &Path) -> Result<Store, String> {
    #[cfg(test)]
    if data.join("test-bucket").is_dir() {
        return Ok(std::sync::Arc::new(tako_storage::local(
            &data.join("test-bucket"),
        )?));
    }
    let binding = resolve(data).await?;
    let store = tako_storage::s3(&binding)?;
    let prefix = format!("tako/{}/images", tako_storage::network_id(&binding)?);
    Ok(std::sync::Arc::new(object_store::prefix::PrefixStore::new(
        store, prefix,
    )))
}

/// Both standalone and Compose cold imports receive an agent-owned path
/// <data>/apps/<project>/<environment>/archives/<version>.
pub(crate) fn archive_store(
    archive: &Path,
) -> futures_util::future::BoxFuture<'_, Result<Store, String>> {
    Box::pin(async move {
        let mut ancestors = archive.ancestors().skip(1);
        let archives = ancestors.next().ok_or("Missing archive root")?;
        let apps = ancestors.nth(2).ok_or("Missing apps root")?;
        if archives.file_name() != Some("archives".as_ref())
            || apps.file_name() != Some("apps".as_ref())
        {
            return Err("Invalid release archive location".into());
        }
        images(apps.parent().ok_or("Missing server root")?).await
    })
}
