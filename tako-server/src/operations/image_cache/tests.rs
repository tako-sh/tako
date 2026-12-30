use super::*;
use tako_core::project_deployment_id;

fn image(id: u64, digest: &str) -> ActiveImage {
    ActiveImage {
        app: project_deployment_id("web", "production"),
        version: "v1".into(),
        server: id,
        digest: digest.into(),
        manifest_sha256: hex::encode(Sha256::digest(b"{}")),
    }
}

#[test]
fn already_deployed_images_need_no_second_pin_or_transfer() {
    let one = format!("sha256:{}", "a".repeat(64));
    let two = format!("sha256:{}", "b".repeat(64));
    let images = [
        image(1, &one),
        image(2, &one),
        image(2, &two),
        image(3, &two),
    ];
    assert_eq!(
        missing_from_local_archives(&images, 1),
        BTreeMap::from([(two.as_str(), BTreeSet::from([2, 3]))])
    );
    assert!(missing_from_local_archives(&images, 2).is_empty());
    assert_eq!(missing_from_local_archives(&images, 4).len(), 2);
}

#[test]
fn withdrawals_and_failed_transfers_release_only_cache_pins() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    let release = dir.path().join("archives");
    fs::create_dir_all(&release).unwrap();
    fs::create_dir_all(root.join(".tmp123")).unwrap();
    fs::create_dir_all(root.join("a".repeat(64))).unwrap();
    fs::create_dir_all(root.join("b".repeat(64))).unwrap();
    std::os::unix::fs::symlink(&release, root.join("link")).unwrap();
    let keep = BTreeSet::from(["a".repeat(64)]);
    assert!(prune(&root, &keep).unwrap());
    assert!(!prune(&root, &keep).unwrap());
    assert!(root.join("a".repeat(64)).is_dir());
    assert!(!root.join("b".repeat(64)).exists());
    assert!(!root.join(".tmp123").exists());
    assert!(prune(&root, &BTreeSet::new()).unwrap());
    assert!(release.is_dir());
}

fn fixture(dir: &Path) -> ActiveImage {
    let raw = b"tako test layer";
    let packed = zstd::encode_all(&raw[..], 3).unwrap();
    let config = serde_json::json!({
        "os":"linux", "architecture":host_platform().unwrap().strip_prefix("linux/").unwrap(),
        "rootfs":{"diff_ids":[format!("sha256:{}", hex::encode(Sha256::digest(raw)))]},
    })
    .to_string();
    let hex = hex::encode(Sha256::digest(config.as_bytes()));
    let img = image(1, &format!("sha256:{hex}"));
    let archive = release::app_root(dir, &img.app).join("archives/v1");
    fs::create_dir_all(&archive).unwrap();
    fs::write(archive.join("app.json"), "{}").unwrap();
    let upload = tempfile::tempdir().unwrap();
    let images = upload.path().join("images");
    fs::create_dir(&images).unwrap();
    let file = fs::File::create(images.join(format!("{hex}.tar"))).unwrap();
    let mut tar = tar::Builder::new(file);
    for (name, bytes) in [
        ("config.json", config.as_bytes()),
        ("layers/0.tar", packed.as_slice()),
        (
            "manifest.json",
            br#"[{"Config":"config.json","RepoTags":[],"Layers":["layers/0.tar"]}]"#,
        ),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, name, bytes).unwrap();
    }
    tar.finish().unwrap();
    retained::retain(upload.path(), &archive, &dir.join("image-store")).unwrap();
    img
}

#[test]
fn missing_first_archive_does_not_hide_another_owner_of_the_same_build() {
    let owner = tempfile::tempdir().unwrap();
    let valid = fixture(owner.path());
    let mut removed = valid.clone();
    removed.app = project_deployment_id("gone", "production");
    let expected = release::app_root(owner.path(), &valid.app).join("archives/v1");
    let digest = valid.digest.clone();
    let cache = owner.path().join("cache");
    assert_eq!(
        source(owner.path(), &cache, &[removed, valid], 1, &digest),
        Some(expected)
    );
}

// Real TCP and real retained images. A second joiner has no access to the
// deployment host, only the first joiner's cache. No runtime is involved.
#[tokio::test]
async fn joining_peer_can_seed_another_after_the_owner_is_offline() {
    let owner = tempfile::tempdir().unwrap();
    let images = [fixture(owner.path())];
    let digest = &images[0].digest;
    let hex = validate_image_id(digest).unwrap();
    let wrong_env = project_deployment_id("web", "staging");
    let mut prior = owner;
    for server in [1, 2] {
        let cache = prior.path().join("cache");
        let src = source(prior.path(), &cache, &images, server, digest).unwrap();
        assert!(source(prior.path(), &cache, &[], server, digest).is_none());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = tempfile::tempdir().unwrap();
        let root = peer.path().join("cache");
        let dst = root.join(hex);
        retained::private_dir(&root).unwrap();
        let store = peer.path().join("image-store");
        let send = async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 32];
            conn.read_exact(&mut bytes).await.unwrap();
            assert_eq!(hex::encode(bytes), hex);
            retained::send_image(&src, digest, &mut conn).await.unwrap();
        };
        let (_, result) = tokio::join!(send, fetch(addr.ip(), addr, digest, &root, &store));
        let tmp = result.unwrap();
        assert!(roots_for_app(&root, &images, &images[0].app).is_empty());
        fs::rename(tmp.path(), &dst).unwrap();
        assert!(!dst.join("app.json").exists());
        assert!(!peer.path().join("apps").exists());
        assert!(roots_for_app(&root, &images, &wrong_env).is_empty());
        let offers = roots_for_app(&root, &images, &images[0].app);
        assert_eq!(
            transfer::cached_layers_for_releases(&offers).unwrap().len(),
            1
        );
        assert!(roots_for_app(&root, &[], &images[0].app).is_empty());
        if server == 1 {
            fs::write(src.join("app.json"), "changed").unwrap();
            assert!(source(prior.path(), &cache, &images, server, digest).is_none());
        }
        prior = peer;
    }
}

#[tokio::test]
async fn incomplete_download_does_not_publish_a_cache_entry() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let digest = format!("sha256:{}", "1".repeat(64));
    let send = async {
        let (mut conn, _) = listener.accept().await.unwrap();
        conn.read_exact(&mut [0; 32]).await.unwrap();
        conn.write_u64(20).await.unwrap();
        conn.write_all(b"partial").await.unwrap();
    };
    let store = dir.path().join("store");
    let (_, result) = tokio::join!(send, fetch(addr.ip(), addr, &digest, dir.path(), &store));
    assert!(result.is_err());
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}
