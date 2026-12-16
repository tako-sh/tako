use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::sync::atomic::AtomicBool;
use tempfile::TempDir;

fn image(dir: &Path, layer: &[u8]) -> String {
    build_image(dir, &[layer], false)
}

fn build_image(dir: &Path, layers: &[&[u8]], compress: bool) -> String {
    let arch = super::super::host_platform()
        .unwrap()
        .strip_prefix("linux/")
        .unwrap();
    let ids: Vec<_> = layers
        .iter()
        .map(|layer| format!("sha256:{}", hex::encode(Sha256::digest(layer))))
        .collect();
    let config = serde_json::to_vec(&json!({
        "os": "linux", "architecture": arch,
        "rootfs": {"type":"layers","diff_ids":ids}
    }))
    .unwrap();
    let digest = hex::encode(Sha256::digest(&config));
    let manifest = serde_json::to_vec(&[super::super::manifest_for_layers(layers.len())]).unwrap();
    fs::create_dir_all(dir.join("images")).unwrap();
    let file = File::create(dir.join(format!("images/{digest}.tar"))).unwrap();
    let mut builder = tar::Builder::new(&file);
    for (name, data) in [
        ("manifest.json", manifest.as_slice()),
        ("config.json", config.as_slice()),
    ] {
        super::super::append(&mut builder, Path::new(name), data.len() as u64, data).unwrap();
    }
    for (index, layer) in layers.iter().enumerate() {
        let data = if compress {
            zstd::stream::encode_all(*layer, 3).unwrap()
        } else {
            layer.to_vec()
        };
        let name = format!("layers/{index}.tar");
        super::super::append(
            &mut builder,
            Path::new(&name),
            data.len() as u64,
            data.as_slice(),
        )
        .unwrap();
    }
    builder.finish().unwrap();
    digest
}

async fn payload(mut upload: Upload) -> Vec<u8> {
    let expected = upload.sha256().unwrap();
    let mut data = upload.header;
    for image in upload.images {
        image.into_reader().read_to_end(&mut data).await.unwrap();
    }
    assert_eq!(data.len() as u64, upload.size);
    assert_eq!(expected, hex::encode(Sha256::digest(&data)));
    data
}

async fn receive_payload(dir: &TempDir, data: &[u8]) -> Result<(), String> {
    receive_with_cache(dir, data, None, data.len() as u64).await
}

async fn receive_with_cache(
    dir: &TempDir,
    data: &[u8],
    cache: Option<&Path>,
    expanded: u64,
) -> Result<(), String> {
    let images = receive(
        data,
        dir,
        "demo/prod",
        "v1",
        data.len() as u64,
        cache,
        expanded,
    )
    .await
    .map_err(|e| e.to_string())?;
    images.verify(dir.path(), &AtomicBool::new(false))
}

fn manifest() -> Value {
    json!({"protocol_version":0, "release_kind":"container", "app_name":"demo", "environment":"prod",
        "version":"v1", "idle_timeout":300, "container_image":"registry.example/demo:latest"})
}

#[tokio::test]
async fn compose_roundtrip_only_sends_referenced_distinct_images_and_runtime_model() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    let a = build_image(root, &[b"service A", b"shared base"], true);
    let b = build_image(root, &[b"shared base", b"service B"], true);
    let unused = image(root, b"unrelated image");
    let mut descriptor = manifest();
    descriptor
        .as_object_mut()
        .unwrap()
        .remove("container_image");
    descriptor["release_kind"] = json!("compose");
    descriptor["app_dir"] = json!("app");
    descriptor["compose"] = json!({"file":"etc/services.yaml"});
    fs::write(root.join("app.json"), descriptor.to_string()).unwrap();
    fs::create_dir_all(root.join("app/etc")).unwrap();
    fs::write(root.join("app/.env"), b"must not be uploaded").unwrap();
    let model = json!({"services":{
        "one": {"image": format!("tako-bundle/{b}:release")},
        "two": {"image": format!("tako-bundle/{a}:release")},
        "three": {"image": format!("tako-bundle/{b}:release")},
        "four": {"image": "registry.example/remote:1"}
    }});
    fs::write(root.join("app/etc/services.yaml"), model.to_string()).unwrap();
    let upload = prepare(root, "demo/prod", "v1").unwrap();
    assert_eq!(upload.images.len(), 2);
    let expanded = upload.expanded_size;
    assert_eq!(
        expanded - upload.size,
        zstd::stream::encode_all(&b"shared base"[..], 3)
            .unwrap()
            .len() as u64
    );
    let data = payload(upload).await;
    let dest = tempfile::tempdir().unwrap();
    // An unrelated, unreadable active release must not break an uncached retry.
    let stale = tempfile::tempdir().unwrap();
    fs::write(stale.path().join("images"), "not a directory").unwrap();
    receive_with_cache(&dest, &data, Some(stale.path()), expanded)
        .await
        .unwrap();
    for digest in [a, b] {
        let name = format!("images/{digest}.tar");
        assert_eq!(
            fs::read(root.join(&name)).unwrap(),
            fs::read(dest.path().join(name)).unwrap()
        );
    }
    assert_eq!(
        fs::read_to_string(dest.path().join("app/etc/services.yaml")).unwrap(),
        model.to_string()
    );
    assert!(!dest.path().join(format!("images/{unused}.tar")).exists());
    assert!(!dest.path().join("app/.env").exists());
}

#[tokio::test]
async fn images_must_match_config_layers_and_exact_framing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let digest = image(root, b"secret-layer-test");
    assert!(
        cached_layers(root).unwrap().is_empty(),
        "raw layers must never be advertised"
    );
    let mut contract = manifest();
    contract.as_object_mut().unwrap().remove("container_image");
    contract["container_image_id"] = json!(format!("sha256:{digest}"));
    fs::write(root.join("app.json"), contract.to_string()).unwrap();
    let mut data = payload(prepare(root, "demo/prod", "v1").unwrap()).await;
    receive_payload(&tempfile::tempdir().unwrap(), &data)
        .await
        .unwrap();
    let at = data
        .windows(17)
        .position(|w| w == b"secret-layer-test")
        .unwrap();
    data[at] ^= 1;
    let err = receive_payload(&tempfile::tempdir().unwrap(), &data)
        .await
        .unwrap_err();
    assert!(err.contains("digest verification"), "{err}");
    data[at] ^= 1;
    data.push(0);
    assert!(
        receive_payload(&tempfile::tempdir().unwrap(), &data)
            .await
            .is_err()
    );
    data.truncate(data.len() - 2);
    assert!(
        receive_payload(&tempfile::tempdir().unwrap(), &data)
            .await
            .is_err()
    );
    // Even correctly signed and framed excess data inside a tar is invalid.
    let path = root.join(format!("images/{digest}.tar"));
    let mut tar = fs::read(&path).unwrap();
    tar.extend([0; 512]);
    fs::write(path, &tar).unwrap();
    assert!(prepare(root, "demo/prod", "v1").is_err());
    let mut forged = serde_json::from_slice::<Control>(
        &data[4..4 + u32::from_be_bytes(data[..4].try_into().unwrap()) as usize],
    )
    .unwrap();
    forged.sizes[0] = tar.len() as u64;
    let bytes = serde_json::to_vec(&forged).unwrap();
    let mut wire = (bytes.len() as u32).to_be_bytes().to_vec();
    wire.extend(bytes);
    wire.extend(tar);
    let err = receive_payload(&tempfile::tempdir().unwrap(), &wire)
        .await
        .unwrap_err();
    assert!(err.contains("trailing payload"), "{err}");
}

#[tokio::test]
async fn rejects_legacy_uploads_unreferenced_files_wrong_destinations_and_server_builds() {
    let valid = json!({"manifest":manifest(),"compose":null,"sizes":[], "omitted":[]});
    for (pointer, bad) in [
        ("/manifest/release_kind", json!("native")),
        ("/manifest/environment", json!("dev")),
        ("/manifest/version", json!("v2")),
        ("/manifest/protocol_version", json!(1)),
        ("/manifest/container_image", json!("")),
        ("/sizes", json!([123])),
    ] {
        let mut control = valid.clone();
        *control.pointer_mut(pointer).unwrap() = bad;
        assert_rejected(control).await;
    }
    let mut control = valid.clone();
    control["manifest"]["app_dir"] = json!("../traversal");
    assert_rejected(control).await;
    let mut control = valid.clone();
    control["manifest"]["native"] = json!({"run":["/bin/app"]});
    assert_rejected(control).await;
    let mut control = valid.clone();
    control["files"] = json!({"name":"hello.txt","size":5});
    assert_rejected(control).await;
    let mut control = valid;
    control["manifest"]
        .as_object_mut()
        .unwrap()
        .remove("container_image");
    control["manifest"]["release_kind"] = json!("compose");
    control["manifest"]["app_dir"] = json!("app");
    control["manifest"]["compose"] = json!({"file":"compose.yaml"});
    control["compose"] = json!({"services":{"api":{"build":".","image":"api"}}});
    assert_rejected(control.clone()).await;
    control["manifest"]["compose"]["file"] = json!("../../outside");
    control["compose"] = json!({"services":{"api":{"image":"api"}}});
    assert_rejected(control).await;
    for data in [&b"\x28\xb5\x2f\xfdold archive"[..], b"\x7fELF", &[0xff; 8]] {
        assert!(
            receive_payload(&tempfile::tempdir().unwrap(), data)
                .await
                .is_err()
        );
    }
}

async fn assert_rejected(control: Value) {
    let bytes = serde_json::to_vec(&control).unwrap();
    let mut data = (bytes.len() as u32).to_be_bytes().to_vec();
    data.extend(bytes);
    assert!(
        receive_payload(&tempfile::tempdir().unwrap(), &data)
            .await
            .is_err(),
        "{control}"
    );
}

fn release(root: &Path, layers: &[&[u8]]) -> PathBuf {
    let digest = build_image(root, layers, true);
    let mut contract = manifest();
    contract.as_object_mut().unwrap().remove("container_image");
    contract["container_image_id"] = json!(format!("sha256:{digest}"));
    fs::write(root.join("app.json"), contract.to_string()).unwrap();
    root.join(format!("images/{digest}.tar"))
}

#[tokio::test]
async fn differential_upload_restores_exact_tar_and_bounds_every_gap() {
    let active = tempfile::tempdir().unwrap();
    release(
        active.path(),
        &[b"common base", b"shared runtime", b"old app"],
    );
    let source = tempfile::tempdir().unwrap();
    let original = release(
        source.path(),
        &[b"common base", b"new app", b"shared runtime"],
    );
    let advertised = cached_layers(active.path()).unwrap();
    assert_eq!(advertised.len(), 3);
    let upload = prepare_with_cache(source.path(), "demo/prod", "v1", &advertised).unwrap();
    let expanded = upload.expanded_size;
    let header = upload.header.len();
    assert_eq!(
        expanded,
        header as u64 + fs::metadata(&original).unwrap().len()
    );
    let control: Control = serde_json::from_slice(&upload.header[4..]).unwrap();
    let omitted = &control.omitted[0];
    assert_eq!(omitted.len(), 2);
    assert_eq!(
        expanded - upload.size,
        omitted[0].length + omitted[1].length
    );
    let data = payload(upload).await;
    let dest = tempfile::tempdir().unwrap();
    receive_with_cache(&dest, &data, Some(active.path()), expanded)
        .await
        .unwrap();
    let restored = dest
        .path()
        .join("images")
        .join(original.file_name().unwrap());
    assert_eq!(fs::read(restored).unwrap(), fs::read(original).unwrap());
    assert!(
        receive_with_cache(
            &tempfile::tempdir().unwrap(),
            &data,
            Some(active.path()),
            expanded - 1
        )
        .await
        .is_err()
    );

    let mut wrong_length = advertised.clone();
    for length in wrong_length.values_mut() {
        *length += 1;
    }
    let full = prepare_with_cache(source.path(), "demo/prod", "v1", &wrong_length).unwrap();
    assert_eq!(full.size, full.expanded_size);

    // Reject overflow, second use of a range, unaligned offsets and aligned
    // offsets that do not actually name the declared layer member.
    for offset in [
        u64::MAX,
        omitted[0].offset,
        omitted[1].offset + 1,
        omitted[1].offset - 512,
    ] {
        let mut bad: Control = serde_json::from_slice(&data[4..header]).unwrap();
        bad.omitted[0][1].offset = offset;
        let bytes = serde_json::to_vec(&bad).unwrap();
        let mut wire = (bytes.len() as u32).to_be_bytes().to_vec();
        wire.extend(bytes);
        let size = expanded - header as u64 + wire.len() as u64;
        wire.extend_from_slice(&data[header..]);
        assert!(
            receive_with_cache(
                &tempfile::tempdir().unwrap(),
                &wire,
                Some(active.path()),
                size
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn stale_cache_drains_the_signed_body_and_corrupt_layers_fail_verification() {
    let active = tempfile::tempdir().unwrap();
    let tar = release(active.path(), &[b"old layer"]);
    let source = tempfile::tempdir().unwrap();
    release(source.path(), &[b"old layer", b"new layer"]);
    let advertised = cached_layers(active.path()).unwrap();
    let upload = prepare_with_cache(source.path(), "demo/prod", "v1", &advertised).unwrap();
    let expanded = upload.expanded_size;
    let data = payload(upload).await;
    let mut bytes = fs::read(&tar).unwrap();
    let at = bytes.windows(9).position(|w| w == b"old layer").unwrap();
    bytes[at] ^= 1;
    fs::write(&tar, bytes).unwrap();
    let error = receive_with_cache(
        &tempfile::tempdir().unwrap(),
        &data,
        Some(active.path()),
        expanded,
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("Image layer cache miss") && error.contains("digest verification"),
        "{error}"
    );

    fs::remove_file(&tar).unwrap();
    let mut body = data.as_slice();
    let target = tempfile::tempdir().unwrap();
    let error = receive(
        &mut body,
        &target,
        "demo/prod",
        "v1",
        data.len() as u64,
        Some(active.path()),
        expanded,
    )
    .await
    .err()
    .unwrap();
    assert!(
        error.to_string().contains("Image layer cache miss"),
        "{error}"
    );
    assert!(body.is_empty());

    // Model a signed reader which rejects the digest when polled for EOF.
    struct InvalidDigest;
    impl AsyncRead for InvalidDigest {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "digest mismatch",
            )))
        }
    }
    let unauthenticated = AsyncReadExt::chain(data.as_slice(), InvalidDigest);
    let error = receive(
        unauthenticated,
        &tempfile::tempdir().unwrap(),
        "demo/prod",
        "v1",
        data.len() as u64,
        Some(active.path()),
        expanded,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.to_string(), "digest mismatch");

    let truncated = &data[..data.len() - 1];
    let error = receive(
        truncated,
        &tempfile::tempdir().unwrap(),
        "demo/prod",
        "v1",
        data.len() as u64,
        Some(active.path()),
        expanded,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    let full = payload(prepare(source.path(), "demo/prod", "v1").unwrap()).await;
    receive_payload(&tempfile::tempdir().unwrap(), &full)
        .await
        .unwrap();
}

#[test]
fn release_limit_counts_header_and_all_archives_even_with_cached_layers() {
    let limit = tako_core::MAX_RELEASE_IMAGES_BYTES;
    let header = 1020;
    let mut control = Control {
        manifest: serde_json::from_value(manifest()).unwrap(),
        compose: None,
        sizes: vec![limit - 1024],
        omitted: vec![vec![]],
    };
    assert_eq!(control.sizes(header).unwrap(), (limit, limit));
    control.sizes[0] -= 1;
    assert_eq!(control.sizes(header).unwrap(), (limit - 1, limit - 1));

    let cached = Layer {
        id: format!("sha256:{}", "a".repeat(64)),
        offset: 512,
        length: limit - 4096,
    };
    control.omitted[0].push(cached);
    assert_eq!(control.sizes(header).unwrap(), (4095, limit - 1));
    control.sizes[0] += 2;
    let error = control.sizes(header).unwrap_err();
    assert!(error.contains(&format!("{} bytes", limit + 1)));
    // The diagnostic must include the last archive even when the previous
    // archive already exceeded the limit.
    control.sizes.extend([2048, 8192]);
    control.omitted.extend([vec![], vec![]]);
    let error = control.sizes(header).unwrap_err();
    assert!(error.contains(&format!("{} bytes", limit + 10241)));
    assert!(error.contains("512 MiB") && error.contains("cached layers"));
    assert!(error.contains("Reduce"));
    control.sizes[0] = u64::MAX;
    assert!(control.sizes(header).is_err());
}
