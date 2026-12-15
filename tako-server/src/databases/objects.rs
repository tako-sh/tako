//! Object storage transfers shared by hosted database backups.

use std::{future::Future, time::Duration};

#[cfg(test)]
use object_store::ObjectStoreExt;
use object_store::{
    Attribute, AttributeValue, Attributes, ObjectStore, PutOptions, path::Path as ObjectPath,
};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub(crate) const METADATA_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn backup_store(
    binding: &tako_core::StorageBinding,
) -> Result<object_store::aws::AmazonS3, String> {
    let options = object_store::ClientOptions::new()
        .with_timeout(TRANSFER_TIMEOUT)
        .with_read_timeout(Duration::from_secs(60))
        .with_connect_timeout(Duration::from_secs(5));
    #[cfg(test)]
    let options = options.with_root_certificate(failure_tests::fixture_store_certificate());
    tako_storage::s3_builder(binding)?
        .with_client_options(options)
        .build()
        .map_err(|e| format!("configure backup storage: {e}"))
}

pub(crate) async fn with_deadline<T>(
    timeout: Duration,
    operation: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| "backup object request timed out".to_string())?
}

pub(crate) async fn put_json_object<T: serde::Serialize>(
    store: &dyn ObjectStore,
    key: &str,
    value: &T,
) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|e| format!("serialize backup JSON: {e}"))?;
    let key = ObjectPath::parse(key).map_err(|e| e.to_string())?;
    let options = PutOptions {
        attributes: Attributes::from_iter([(
            Attribute::ContentType,
            AttributeValue::from("application/json"),
        )]),
        ..Default::default()
    };
    with_deadline(METADATA_TIMEOUT, async {
        store
            .put_opts(&key, body.into(), options)
            .await
            .map_err(|e| format!("upload backup JSON: {e}"))?;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod failure_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backup_metadata_round_trips_as_json() {
        let value = serde_json::json!({"version": 1, "backups": []});
        let json_store = object_store::memory::InMemory::new();
        put_json_object(&json_store, "app/index.json", &value)
            .await
            .unwrap();
        let object = json_store
            .get(&ObjectPath::from("app/index.json"))
            .await
            .unwrap();
        assert_eq!(
            object.attributes.get(&Attribute::ContentType),
            Some(&"application/json".into())
        );
        let bytes = object.bytes().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            value
        );
    }
}
