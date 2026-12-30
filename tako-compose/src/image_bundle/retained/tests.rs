use super::*;
use crate::image_bundle::{
    MAX_IMAGE_BYTES, append, host_platform, manifest_for_layers, verify_bundle,
};
use std::os::unix::fs::symlink;

const RAW: &[u8] = b"one layer, different representations";

fn packed() -> Vec<u8> {
    zstd::encode_all(RAW, 3).unwrap()
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn upload(root: &Path, layers: &[&[u8]]) -> (String, Vec<u8>) {
    upload_for(root, layers, host_platform().unwrap())
}

// Write the layer members in reverse order to exercise physical offsets
// independently of the config's logical diff ID order.
fn upload_for(root: &Path, layers: &[&[u8]], platform: &str) -> (String, Vec<u8>) {
    let config = serde_json::json!({
        "os":"linux","architecture":platform.strip_prefix("linux/").unwrap(),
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
    verify_bundle(&file, &id, platform, MAX_IMAGE_BYTES, None).unwrap();
    (id, fs::read(&path).unwrap())
}

fn restored(release: &Path, id: &str) -> Result<Vec<u8>, String> {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&[0; 4096]).unwrap();
    reconstruct(release, id, &mut file)?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    Ok(out)
}

fn rewrite(path: &Path, bytes: &[u8]) {
    fs::remove_file(path).unwrap();
    let mut file = File::create_new(path).unwrap();
    file.write_all(bytes).unwrap();
    seal(&file).unwrap();
}

#[test]
fn exact_archive_including_non_zstd_and_repeated_layers() {
    let source = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    let zstd = packed();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(RAW).unwrap();
    let gz = gz.finish().unwrap();
    let (id, original) = upload(source.path(), &[RAW, &zstd, &gz, &zstd]);
    let (empty, scratch) = upload(source.path(), &[]);
    retain(source.path(), dest.path(), &store).unwrap();
    assert_eq!(restored(dest.path(), &id).unwrap(), original);
    assert_eq!(restored(dest.path(), &empty).unwrap(), scratch);
    let inventory = layers(dest.path(), &id).unwrap();
    assert_eq!(inventory.len(), 2);
    assert_eq!(inventory[0], inventory[1]);
    let (diff, stored, length) = &inventory[0];
    assert_eq!(diff, &format!("sha256:{}", hash(RAW)));
    assert_eq!(*length, zstd.len() as u64);
    assert_eq!(stored, &format!("sha256:{}", hash(&zstd)));
    assert_eq!(store.read_dir().unwrap().count(), 3);
    for blob in [RAW, zstd.as_slice(), gz.as_slice()] {
        let meta = store.join(hash(blob)).metadata().unwrap();
        assert!(owned(&meta, 0o400));
        assert_eq!(meta.nlink(), 2);
    }
    assert!(retain(source.path(), dest.path(), &store).is_err());
    assert_eq!(restored(dest.path(), &id).unwrap(), original);
    assert_eq!(collect(&store).unwrap(), 0);
    drop(dest);
    assert_eq!(collect(&store).unwrap(), 3);
}

#[tokio::test]
async fn peer_stream_transfers_only_the_requested_image() {
    use tokio::io::AsyncReadExt;

    let source = tempfile::tempdir().unwrap();
    let release = tempfile::tempdir().unwrap();
    let (id, original) = upload(source.path(), &[RAW, &packed()]);
    upload(source.path(), &[]);
    retain(source.path(), release.path(), &source.path().join("store")).unwrap();
    fs::write(release.path().join("app.json"), "private metadata").unwrap();
    fs::write(release.path().join("compose.json"), "private model").unwrap();

    let dest = source.path().join("recipient");
    private_dir(&dest).unwrap();
    let store = source.path().join("receiver-store");
    let (mut tx, mut rx) = tokio::io::duplex(64);
    tokio::try_join!(
        async {
            let result = send_image(release.path(), &id, &mut tx).await;
            drop(tx);
            result
        },
        async {
            receive_image(&mut rx, &id, &dest, &store).await?;
            assert_eq!(rx.read(&mut [0]).await.unwrap(), 0);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(restored(&dest, &id).unwrap(), original);
    assert_eq!(dest.read_dir().unwrap().count(), 1);
    assert_eq!(dest.join("images").read_dir().unwrap().count(), 1);
    assert_eq!(store.read_dir().unwrap().count(), 2);

    let pin = release
        .path()
        .join("images")
        .join(validate_image_id(&id).unwrap())
        .join(hash(RAW));
    rewrite(&pin, &[0; RAW.len()]);
    let mut output = Vec::new();
    assert!(send_image(release.path(), &id, &mut output).await.is_err());
    assert!(output.is_empty());
}

#[tokio::test]
async fn peer_stream_rejects_bad_lengths_digests_and_platform_before_pinning() {
    use tokio::io::AsyncWriteExt;

    let source = tempfile::tempdir().unwrap();
    let (id, original) = upload(source.path(), &[RAW]);
    let size = original.len() as u64;
    let mut corrupt = original.clone();
    let layer = corrupt.windows(RAW.len()).position(|w| w == RAW).unwrap();
    corrupt[layer] ^= 1;
    let wrong_id = format!("sha256:{}", "0".repeat(64));
    let other = if host_platform().unwrap() == "linux/amd64" {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let (foreign_id, foreign) = upload_for(source.path(), &[RAW], other);
    let dest = source.path().join("recipient");
    private_dir(&dest).unwrap();
    let store = source.path().join("store");
    let cases: [(&str, u64, &[u8]); 6] = [
        (&id, 0, &[]),
        (&id, MAX_RELEASE_IMAGES_BYTES + 1, &[]),
        (&id, size, &original[..original.len() - 1]),
        (&id, size, &corrupt),
        (&wrong_id, size, &original),
        (&foreign_id, foreign.len() as u64, &foreign),
    ];
    for (expected, declared, bytes) in cases {
        let (mut tx, mut rx) = tokio::io::duplex(bytes.len() + 8);
        tx.write_u64(declared).await.unwrap();
        tx.write_all(bytes).await.unwrap();
        drop(tx);
        assert!(
            receive_image(&mut rx, expected, &dest, &store)
                .await
                .is_err()
        );
        assert_eq!(dest.read_dir().unwrap().count(), 0);
        assert!(!store.exists());
    }
}

#[test]
fn concurrent_publishers_and_sweeper_preserve_live_pins() {
    let source = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    let layer = packed();
    let (id, original) = upload(source.path(), &[&layer]);
    let barrier = std::sync::Barrier::new(5);
    let mut releases = std::thread::scope(|scope| {
        let jobs = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let dest = tempfile::tempdir().unwrap();
                    barrier.wait();
                    retain(source.path(), dest.path(), &store).unwrap();
                    dest
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        assert_eq!(collect(&store).unwrap(), 0);
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    let canonical = store.join(hash(&layer));
    assert_eq!(canonical.metadata().unwrap().nlink(), 5);
    for release in &releases {
        let (pin, _) = open_link(release.path(), &id, &format!("sha256:{}", hash(&layer))).unwrap();
        assert_eq!(
            pin.metadata().unwrap().ino(),
            canonical.metadata().unwrap().ino()
        );
    }
    let last = releases.pop().unwrap();
    drop(releases);
    assert_eq!(collect(&store).unwrap(), 0);
    assert_eq!(restored(last.path(), &id).unwrap(), original);
    drop(last);
    assert_eq!(collect(&store).unwrap(), 1);
}

#[test]
fn corrupt_index_sidecar_or_blob_fails_closed() {
    let source = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    let zstd = packed();
    let (id, _) = upload(source.path(), &[&zstd]);
    retain(source.path(), dest.path(), &store).unwrap();
    let root = dest
        .path()
        .join("images")
        .join(validate_image_id(&id).unwrap());
    let index = root.join("index.json");
    let original = fs::read(&index).unwrap();
    let mut tampered: Image = serde_json::from_slice(&original).unwrap();
    tampered.layers[0].layer.length = u64::MAX;
    rewrite(&index, &serde_json::to_vec(&tampered).unwrap());
    assert!(layers(dest.path(), &id).is_err());
    assert!(restored(dest.path(), &id).is_err());
    tampered.layers[0].layer.length = zstd.len() as u64;
    tampered.layers[0].layer.id = format!("sha256:{}", "1".repeat(64));
    rewrite(&index, &serde_json::to_vec(&tampered).unwrap());
    assert!(restored(dest.path(), &id).is_err());
    rewrite(&index, &original);
    let metadata = root.join("metadata");
    let mut data = fs::read(&metadata).unwrap();
    data[0] ^= 1;
    rewrite(&metadata, &data);
    assert!(restored(dest.path(), &id).is_err());
    data[0] ^= 1;
    rewrite(&metadata, &data);
    rewrite(&root.join(hash(&zstd)), &vec![0; zstd.len()]);
    assert!(restored(dest.path(), &id).is_err());
}

#[test]
fn full_reupload_repairs_only_the_canonical_name() {
    let source = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    let layer = packed();
    let (id, original) = upload(source.path(), &[&layer]);
    let old = tempfile::tempdir().unwrap();
    retain(source.path(), old.path(), &store).unwrap();
    let canonical = store.join(hash(&layer));
    let damaged = canonical.metadata().unwrap().ino();
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&canonical, vec![0; layer.len()]).unwrap();
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(restored(old.path(), &id).is_err());
    let new = tempfile::tempdir().unwrap();
    retain(source.path(), new.path(), &store).unwrap();
    assert_eq!(restored(new.path(), &id).unwrap(), original);
    assert!(restored(old.path(), &id).is_err());
    let repaired = canonical.metadata().unwrap().ino();
    assert_ne!(repaired, damaged);
    let another = tempfile::tempdir().unwrap();
    retain(source.path(), another.path(), &store).unwrap();
    assert_eq!(canonical.metadata().unwrap().ino(), repaired);
    assert_eq!(canonical.metadata().unwrap().nlink(), 3);
}

#[test]
fn symlinks_are_never_followed_or_collected() {
    let source = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    let zstd = packed();
    let (id, _) = upload(source.path(), &[&zstd]);
    retain(source.path(), dest.path(), &store).unwrap();
    let canonical = store.join(hash(&zstd));
    let pin = dest
        .path()
        .join("images")
        .join(validate_image_id(&id).unwrap())
        .join(hash(&zstd));
    fs::remove_file(&pin).unwrap();
    symlink(&canonical, &pin).unwrap();
    assert!(layers(dest.path(), &id).is_err());
    assert!(restored(dest.path(), &id).is_err());
    let other = source.path().join("other");
    fs::rename(&canonical, &other).unwrap();
    symlink(&other, &canonical).unwrap();
    let another = tempfile::tempdir().unwrap();
    assert!(retain(source.path(), another.path(), &store).is_err());
    fs::write(store.join("unexpected"), b"leave alone").unwrap();
    fs::write(store.join("a".repeat(64)), b"unsealed").unwrap();
    assert_eq!(collect(&store).unwrap(), 0);
    assert!(canonical.is_symlink());
    assert_eq!(fs::read(&other).unwrap(), zstd);
    let alias = source.path().join("alias");
    symlink(&store, &alias).unwrap();
    assert!(collect(&alias).is_err());
    assert!(private_dir(&alias).is_err());
    assert!(restored(dest.path(), "sha256:../secret").is_err());
}

#[test]
fn registry_only_upload_and_private_root_permissions() {
    let source = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let store = source.path().join("store");
    retain(source.path(), dest.path(), &store).unwrap();
    assert!(!dest.path().join("images").exists());
    assert_eq!(collect(&store).unwrap(), 0);
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    private_dir(&store).unwrap();
    assert!(owned(&store.metadata().unwrap(), 0o700));
    fs::set_permissions(&store, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(private_dir(&store).is_err());
}
