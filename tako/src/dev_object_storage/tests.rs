use super::*;
use std::{fs, sync::Arc};
use tako_compose::image_bundle::{retained, stage_archive};

#[tokio::test]
async fn multipart_image_recovers_from_object_storage_after_the_source_and_first_client_are_gone() {
    let root = tempfile::tempdir().unwrap();
    let archive = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    // Incompressible data keeps the stored layer above the multipart threshold.
    let mut layer = vec![0u8; 9 * 1024 * 1024];
    getrandom::fill(&mut layer).unwrap();
    let config = serde_json::to_vec(&serde_json::json!({
        "os":"linux","architecture":"amd64",
        "rootfs":{"diff_ids":[format!("sha256:{}",hex::encode(Sha256::digest(&layer)))]}
    }))
    .unwrap();
    let manifest = br#"[{"Config":"config.json","Layers":["base.tar"]}]"#;
    let input = source.path().join("image.tar");
    let mut builder = tar::Builder::new(fs::File::create(&input).unwrap());
    for (name, data) in [
        ("manifest.json", manifest.as_slice()),
        ("config.json", config.as_slice()),
        ("base.tar", layer.as_slice()),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, name, data).unwrap();
    }
    builder.finish().unwrap();
    drop(builder);
    let id = stage_archive(&input, "linux/amd64", source.path()).unwrap();
    let original = source.path().join(format!(
        "images/{}.tar",
        id.strip_prefix("sha256:").unwrap()
    ));
    let digest = Sha256::digest(fs::read(original).unwrap());

    {
        let (_server, store) = open_bucket(root.path()).await;
        retained::publish(source.path(), archive.path(), &store, "local")
            .await
            .unwrap();
    }
    drop(source);
    let (_server, store) = open_bucket(root.path()).await;
    let output = retained::reconstruct(archive.path(), &id, &store)
        .await
        .unwrap();
    assert_eq!(Sha256::digest(fs::read(output.path()).unwrap()), digest);
    drop(archive);
    assert_eq!(
        retained::collect(&store, "survivor", &["local".into()], async || Ok(
            Default::default()
        ))
        .await
        .unwrap(),
        2
    );
}

async fn open_bucket(root: &Path) -> (LocalObjectStorage, retained::Store) {
    let marker = serde_json::from_str(r#"{"provider":"local"}"#).unwrap();
    let mut bindings = HashMap::from([("uploads".into(), marker)]);
    let server = start(
        &mut bindings,
        root,
        Path::new("tako.toml"),
        "development",
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let b = bindings.remove("uploads").unwrap();
    let bucket = object_store::aws::AmazonS3Builder::new()
        .with_endpoint(b.endpoint.unwrap())
        .with_allow_http(true)
        .with_bucket_name(b.bucket.unwrap())
        .with_region(b.region.unwrap())
        .with_access_key_id(b.access_key_id.unwrap())
        .with_secret_access_key(b.secret_access_key.unwrap())
        .build()
        .unwrap();
    let store: retained::Store = Arc::new(object_store::prefix::PrefixStore::new(
        bucket,
        "tako/test/images",
    ));
    (server, store)
}
