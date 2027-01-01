use super::*;
use crate::image_bundle::{MAX_IMAGE_BYTES, append, manifest_for_layers, verify_bundle};

pub(super) const RAW: &[u8] = b"one layer, different representations";

fn packed() -> Vec<u8> {
    zstd::encode_all(RAW, 3).unwrap()
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// Write the layer members in reverse order to exercise physical offsets
// independently of the config's logical diff ID order.
pub(super) fn upload(root: &Path, layers: &[&[u8]]) -> (String, Vec<u8>) {
    let config = serde_json::json!({
        "os":"linux","architecture":"amd64",
        "rootfs":{"diff_ids":vec![format!("sha256:{}",hash(RAW));layers.len()]}
    })
    .to_string();
    let hex = hash(config.as_bytes());
    let id = format!("sha256:{hex}");
    let manifest = serde_json::to_vec(&[manifest_for_layers(layers.len())]).unwrap();
    let images = root.join("images");
    fs::create_dir_all(&images).unwrap();
    let path = images.join(format!("{hex}.tar"));
    let file = File::create_new(&path).unwrap();
    let mut tar = tar::Builder::new(&file);
    let mut add = |name: &str, data: &[u8]| {
        append(&mut tar, Path::new(name), data.len() as u64, data).unwrap();
    };
    add("config.json", config.as_bytes());
    for (i, layer) in layers.iter().enumerate().rev() {
        add(&format!("layers/{i}.tar"), layer);
    }
    add("manifest.json", &manifest);
    tar.finish().unwrap();
    verify_bundle(&file, &id, "linux/amd64", MAX_IMAGE_BYTES, None).unwrap();
    (id, fs::read(&path).unwrap())
}

#[tokio::test]
async fn object_roundtrip_deduplicates_across_releases_and_verifies_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let (id, bytes) = upload(src.path(), &[RAW, &packed(), &packed()]);
    let old = tempfile::tempdir_in(&dir).unwrap();
    let new = tempfile::tempdir_in(&dir).unwrap();
    let store = test_store(old.path()).await.unwrap();
    publish(src.path(), old.path(), &store, "local")
        .await
        .unwrap();
    publish(src.path(), new.path(), &store, "local")
        .await
        .unwrap();
    drop(old);
    drop(src);
    let root = new
        .path()
        .join("images")
        .join(validate_image_id(&id).unwrap());
    assert_eq!(root.read_dir().unwrap().count(), 1);
    assert!(root.join("index.json").is_file());
    let restored = reconstruct(new.path(), &id, &store).await.unwrap();
    assert_eq!(fs::read(restored.path()).unwrap(), bytes);
    let (_, index, _) = read_index(new.path(), &id).unwrap();
    assert_eq!(index.layers.len(), 3);
    assert_eq!(
        dir.path()
            .join("test-bucket/blobs/sha256/0")
            .read_dir()
            .unwrap()
            .count(),
        3
    );
    let pin = &index.layers[0];
    let key = blob_key(index.generation, &pin.digest).unwrap();
    store
        .put(&key, vec![0; pin.layer.length as usize].into())
        .await
        .unwrap();
    assert!(
        reconstruct(new.path(), &id, &store)
            .await
            .unwrap_err()
            .contains("digest")
    );
    store.delete(&key).await.unwrap();
    assert!(reconstruct(new.path(), &id, &store).await.is_err());
}

#[tokio::test]
async fn concurrent_publishers_and_cold_reads_are_independent_of_source_disk() {
    let dir = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let (id, expected) = upload(src.path(), &[&packed()]);
    let (empty, zero) = upload(src.path(), &[]);
    let a = tempfile::tempdir_in(&dir).unwrap();
    let b = tempfile::tempdir_in(&dir).unwrap();
    let store = test_store(a.path()).await.unwrap();
    let (x, y) = tokio::join!(
        publish(src.path(), a.path(), &store, "local"),
        publish(src.path(), b.path(), &store, "local")
    );
    x.unwrap();
    y.unwrap();
    drop(src);
    for (archive, image, bytes) in [(a.path(), &id, expected), (b.path(), &empty, zero)] {
        let file = reconstruct(archive, image, &store).await.unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }
}

#[tokio::test]
async fn pruning_preserves_shared_layers_and_offline_rollback_then_reclaims_sidecars() {
    let store: Store = Arc::new(object_store::memory::InMemory::new());
    let src = tempfile::tempdir().unwrap();
    upload(src.path(), &[RAW, &packed()]);
    let a = tempfile::tempdir().unwrap();
    publish(src.path(), a.path(), &store, "a").await.unwrap();
    let src = tempfile::tempdir().unwrap();
    let (id, expected) = upload(src.path(), &[RAW]);
    let b = tempfile::tempdir().unwrap();
    publish(src.path(), b.path(), &store, "b").await.unwrap();
    drop(src);
    let unrelated = Key::from("backups/database");
    store.put(&unrelated, vec![1].into()).await.unwrap();
    // Server B is offline and A drops its last archive.
    drop(a);
    assert_eq!(
        collect(&store, "a", async || Ok(Default::default()))
            .await
            .unwrap(),
        2
    );
    let restored = reconstruct(b.path(), &id, &store).await.unwrap();
    assert_eq!(fs::read(restored.path()).unwrap(), expected);
    let mut pins = Default::default();
    fs::write(b.path().join("app.json"), serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION, "release_kind": "container",
        "app_name": "demo", "environment": "production", "version": "v1", "container_image_id": id
    }).to_string()).unwrap();
    archive_pins(b.path(), "demo/production", "v1", &mut pins).unwrap();
    assert_eq!(collect(&store, "b", async || Ok(pins)).await.unwrap(), 0);
    drop(b);
    assert_eq!(
        collect(&store, "b", async || Ok(Default::default()))
            .await
            .unwrap(),
        2
    );
    assert!(store.head(&unrelated).await.is_ok());
    assert_eq!(
        collect(&store, "b", async || Ok(Default::default()))
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn failed_publication_and_delayed_delete_cannot_damage_a_new_incarnation() {
    let store: Store = Arc::new(object_store::memory::InMemory::new());
    let src = tempfile::tempdir().unwrap();
    let (id, expected) = upload(src.path(), &[RAW]);
    let staging = tempfile::tempdir().unwrap();
    publish(src.path(), staging.path(), &store, "a")
        .await
        .unwrap();
    let stale: Vec<_> = store
        .list(Some(&Key::from("blobs")))
        .try_collect()
        .await
        .unwrap();
    drop(staging); // cancelled before the local commit
    assert_eq!(
        collect(&store, "a", async || Ok(Default::default()))
            .await
            .unwrap(),
        2
    );
    let next = tempfile::tempdir().unwrap();
    // Simulate a concurrent upload after the owner's remote listing.
    assert_eq!(
        collect(&store, "a", async || {
            publish(src.path(), next.path(), &store, "a").await?;
            Ok(Default::default())
        })
        .await
        .unwrap(),
        0
    );
    for meta in stale {
        store.delete(&meta.location).await.unwrap();
    }
    let file = reconstruct(next.path(), &id, &store).await.unwrap();
    assert_eq!(fs::read(file.path()).unwrap(), expected);
}

#[tokio::test]
async fn incomplete_inventory_or_invalid_peer_manifest_stops_sweep() {
    let store: Store = Arc::new(object_store::memory::InMemory::new());
    let src = tempfile::tempdir().unwrap();
    let (id, _) = upload(src.path(), &[RAW]);
    let a = tempfile::tempdir().unwrap();
    publish(src.path(), a.path(), &store, "a").await.unwrap();
    assert!(
        collect(&store, "a", async || Err("inventory failed".into()))
            .await
            .is_err()
    );
    reconstruct(a.path(), &id, &store).await.unwrap();
    let key = Key::from(format!("manifests/{}/{}", "b".repeat(64), "c".repeat(64)));
    store.put(&key, b"{}".to_vec().into()).await.unwrap();
    assert!(
        collect(&store, "a", async || Ok(Default::default()))
            .await
            .is_err()
    );
    assert!(store.head(&key).await.is_ok());
    reconstruct(a.path(), &id, &store).await.unwrap();
    store.delete(&key).await.unwrap();
    assert_eq!(
        collect(&store, "a", async || Ok(Default::default()))
            .await
            .unwrap(),
        2
    );
}
