//! Resolve network secrets only in the agent. Never copy them into a release,
//! database descriptor, application environment or deployment client.
use crate::ServerState;
use std::path::Path;
use tako_compose::image_bundle::retained::Store;
use tako_core::StorageBinding;
use tako_network::shared::{NETWORK_STORE, RecordKind, STORAGE_SCOPE};

const MISSING: &str =
    "Connect a private object storage bucket with `tako network storage set` before deploying.";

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
        Ok(Some(backup_reference(
            resolve(&self.runtime.data_dir).await?,
        )))
    }
}

// Keep the exact destination for restore and fencing. Scheduled operations
// resolve the current credentials, including rotations after the last deploy.
fn backup_reference(mut binding: StorageBinding) -> StorageBinding {
    binding.access_key_id = None;
    binding.secret_access_key = None;
    binding
}

pub(crate) async fn backup_credentials(
    state: &ServerState,
    destination: &StorageBinding,
) -> Result<StorageBinding, String> {
    if destination.access_key_id.is_some() {
        return Ok(destination.clone());
    }
    check_destination(destination, resolve(&state.runtime.data_dir).await?)
}

fn check_destination(
    destination: &StorageBinding,
    current: StorageBinding,
) -> Result<StorageBinding, String> {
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

pub(crate) fn image_owner(data: &Path) -> Result<String, String> {
    #[cfg(test)]
    if data.join("test-bucket").is_dir() {
        return Ok("local".into());
    }
    Ok(tako_network::NodeConfig::load(data)
        .map_err(|e| e.to_string())?
        .server_id
        .to_string())
}

pub(crate) async fn collect_images(state: &ServerState) -> Result<usize, String> {
    let data = &state.runtime_config().data_dir;
    let store = match images(data).await {
        Err(reason) if reason == MISSING => return Ok(0),
        result => result?,
    };
    let owner = image_owner(data)?;
    // Re-evaluate durable revocations on every pass, including after restart
    // or a late upload. An unavailable membership view releases no peer pins.
    let retired = state
        .native_services
        .get()
        .and_then(std::sync::Weak::upgrade)
        .map(|network| network.revoked_servers(crate::operations::OLD_RELEASE_RETENTION))
        .unwrap_or_default();
    let data = data.to_path_buf();
    tako_compose::image_bundle::retained::collect(&store, &owner, &retired, async move || {
        let guard = state
            .image_publication
            .clone()
            .try_write_owned()
            .map_err(|_| "Release publication in progress")?;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            crate::operations::archive_inventory(&data)
        })
        .await
        .map_err(|e| e.to_string())?
    })
    .await
}

pub(crate) async fn images(data: &Path) -> Result<Store, String> {
    #[cfg(test)]
    if data.join("test-bucket").is_dir() {
        return Ok(std::sync::Arc::new(tako_storage::local(
            &data.join("test-bucket"),
        )?));
    }
    let binding = resolve(data).await?;
    let store = tako_storage::open(&binding)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_storage_rotates_backup_keys_without_redirecting_an_existing_backup() {
        let mut binding: StorageBinding = serde_json::from_value(serde_json::json!({
            "resource":"fleet","provider":"s3","bucket":"private",
            "region":"us-east-1","endpoint":"https://s3.example.test",
            "access_key_id":"example","secret_access_key":"old"
        }))
        .unwrap();
        let destination = backup_reference(binding.clone());
        assert!(destination.access_key_id.is_none() && destination.secret_access_key.is_none());
        binding.secret_access_key = Some("new".into());
        assert_eq!(
            check_destination(&destination, binding.clone()).unwrap(),
            binding
        );
        let mut other = binding.clone();
        other.resource = Some("another-network".into());
        assert!(check_destination(&destination, other).is_err());
        binding.bucket = Some("other".into());
        assert!(check_destination(&destination, binding).is_err());
    }
}
