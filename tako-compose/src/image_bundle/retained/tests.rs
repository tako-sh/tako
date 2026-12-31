use super::*;
use crate::image_bundle::{MAX_IMAGE_BYTES, append, manifest_for_layers, verify_bundle};

const RAW: &[u8] = b"one layer, different representations";

fn packed() -> Vec<u8> {
    zstd::encode_all(RAW, 3).unwrap()
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// Write the layer members in reverse order to exercise physical offsets
// independently of the config's logical diff ID order.
fn upload(root: &Path, layers: &[&[u8]]) -> (String, Vec<u8>) {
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
    publish(src.path(), old.path(), &store).await.unwrap();
    publish(src.path(), new.path(), &store).await.unwrap();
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
            .join("test-bucket/blobs/sha256")
            .read_dir()
            .unwrap()
            .count(),
        3
    );
    let pin = &index.layers[0];
    let key = blob_key(&pin.digest).unwrap();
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
        publish(src.path(), a.path(), &store),
        publish(src.path(), b.path(), &store)
    );
    x.unwrap();
    y.unwrap();
    drop(src);
    for (archive, image, bytes) in [(a.path(), &id, expected), (b.path(), &empty, zero)] {
        let file = reconstruct(archive, image, &store).await.unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), bytes);
    }
}
