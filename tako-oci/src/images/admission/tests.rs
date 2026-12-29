use super::*;

fn mapping() -> Mapping {
    Mapping {
        uid: "0 1000 1".into(),
        gid: "0 1000 1".into(),
    }
}

fn layer(change: impl FnOnce(&mut tar::Header)) -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_ustar();
    h.set_path("hello")?;
    h.set_uid(0);
    h.set_gid(0);
    h.set_mode(0o755);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_size(0);
    change(&mut h);
    h.set_cksum();
    tar.append(&h, &[][..])?;
    tar.into_inner()
}

fn inspect_bytes(bytes: &[u8], map: &Mapping) -> Result<()> {
    inspect_layer(bytes, map, &mut BTreeSet::new())
}

fn inspect_layer(bytes: &[u8], map: &Mapping, links: &mut BTreeSet<PathBuf>) -> Result<()> {
    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    file.rewind()?;
    let mut left = 100;
    inspect(&mut file, map, &mut left, links).map(|_| ())
}

#[test]
fn rejects_unmapped_ids_traversal_privilege_and_extended_headers() -> Result<()> {
    let mut map = mapping();
    inspect_bytes(&layer(|_| {})?, &map)?;
    let uid = layer(|h| h.set_uid(12))?;
    assert!(inspect_bytes(&uid, &map).is_err());
    map.uid.push_str("\n1 100000 65536");
    inspect_bytes(&uid, &map)?;
    assert!(inspect_bytes(&layer(|h| h.set_uid(u64::from(u32::MAX) + 1))?, &map).is_err());
    inspect_bytes(&layer(|h| h.set_mode(0o4755))?, &map)?;
    assert!(
        inspect_bytes(
            &layer(|h| h.as_old_mut().name[..5].copy_from_slice(b"../ab"))?,
            &map
        )
        .is_err()
    );
    assert!(
        inspect_bytes(
            &layer(|h| {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name("../../etc").unwrap()
            })?,
            &map
        )
        .is_err()
    );
    for kind in b"346SLxg" {
        assert!(
            inspect_bytes(
                &layer(|h| h.set_entry_type(tar::EntryType::new(*kind)))?,
                &map
            )
            .is_err()
        );
    }
    let mut extra = layer(|_| {})?;
    extra.extend_from_slice(&layer(|_| {})?);
    assert!(inspect_bytes(&extra, &map).is_err());
    assert!(ranges("0 0 4294967295").is_err());
    Ok(())
}

#[test]
fn checks_layer_order_expansion_and_digests() -> Result<()> {
    let root = tempfile::tempdir()?;
    let objects = root.path().join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let base = layer(|_| {})?;
    let top = layer(|h| h.set_path(".wh.hello").unwrap())?;
    let zstd = zstd::encode_all(&top[..], 1)?;
    let put = |raw: &[u8], kind: MediaType| -> Result<Descriptor> {
        let hex = hex::encode(Sha256::digest(raw));
        fs::write(objects.join(&hex), raw)?;
        Ok(Descriptor::new(
            kind,
            raw.len() as u64,
            format!("sha256:{hex}").parse::<Digest>().unwrap(),
        ))
    };
    let lower = put(&base, MediaType::ImageLayer)?;
    let upper = put(&zstd, MediaType::ImageLayerZstd)?;
    let plan = |diff: &str| -> Result<String> {
        let config = write_json(
            &objects,
            &json!({
                "architecture": if cfg!(target_arch="x86_64") {"amd64"} else {"arm64"},
                "os":"linux","rootfs":{"type":"layers","diff_ids":[lower.digest(),diff]}
            }),
            MediaType::ImageConfig,
        )?;
        Ok(write_json(
            &objects,
            &json!({
                "schemaVersion":2,"mediaType":MediaType::ImageManifest,
                "config":config,"layers":[lower,upper]
            }),
            MediaType::ImageManifest,
        )?
        .digest()
        .to_string())
    };
    let top_digest = format!("sha256:{}", hex::encode(Sha256::digest(&top)));
    let valid = plan(&top_digest)?;
    let image = root.path().join("staged");
    stage(root.path(), &image, &valid, &mapping())?;
    assert_eq!(
        fs::read(image.join("blobs/sha256").join(&top_digest[7..]))?,
        top
    );
    let retry = root.path().join("other");
    assert!(
        stage(
            root.path(),
            &retry,
            &plan(lower.digest().as_ref())?,
            &mapping()
        )
        .is_err()
    );
    fs::write(objects.join(upper.digest().digest()), vec![0; zstd.len()])?;
    assert!(stage(root.path(), &retry, &valid, &mapping()).is_err());
    let mut temp = tempfile::tempfile()?;
    assert!(stream(&top[..], &mut temp, 64, &top_digest).is_err());
    Ok(())
}

#[test]
fn validates_embedded_config_and_its_size() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = File::open(dir.path())?;
    let mut desc = write_json(dir.path(), &json!({}), MediaType::ImageConfig)?;
    desc.set_data(Some(STANDARD.encode(b"{}")));
    assert_eq!(configuration(&root, &desc)?, b"{}");
    desc.set_data(Some(STANDARD.encode(b"[]")));
    assert!(configuration(&root, &desc).is_err());
    desc.set_data(Some("!".into()));
    assert!(configuration(&root, &desc).is_err());
    desc.set_data(Some(STANDARD.encode(b"{}")));
    desc.set_size(1);
    assert!(configuration(&root, &desc).is_err());
    Ok(())
}

#[test]
fn resolves_symlinks_in_image_and_rejects_alias_writes() -> Result<()> {
    let link = |name: &str, target: &str, kind| {
        layer(|h| {
            h.set_entry_type(kind);
            h.set_path(name).unwrap();
            h.set_link_name(target).unwrap();
        })
    };
    for (path, target) in [
        ("etc/alternatives/awk", "/usr/bin/mawk"),
        ("etc/os-release", "../usr/lib/os-release"),
        ("etc/mtab", "../proc/mounts"),
        ("etc/mtab", "/proc/mounts"),
        ("etc/mtab", "../proc/self/mounts"),
        ("etc/mtab", "/proc/self/mounts"),
        ("usr/lib/systemd/system/hwclock.service", "/dev/null"),
        (
            "etc/systemd/system-generators/systemd-gpt-auto-generator",
            "/dev/null",
        ),
        ("run/shm", "/dev/shm"),
        ("var/log/nginx/access.log", "/dev/stdout"),
        ("var/log/nginx/error.log", "/dev/stderr"),
    ] {
        inspect_bytes(&link(path, target, tar::EntryType::Symlink)?, &mapping())?;
    }
    assert!(!symlink_target(
        Path::new("etc/mtab"),
        Path::new("../proc/self/fd/3")
    ));
    assert!(!symlink_target(
        Path::new("run/shm"),
        Path::new("/dev/shm/x")
    ));
    assert!(!symlink_target(
        Path::new("usr/lib/systemd/system/hwclock.service"),
        Path::new("/dev/fd/3")
    ));
    for target in [
        "../../host",
        "/../host",
        "/proc/self/fd/3",
        "/dev/fd/1",
        "/dev/stdout/child",
        "/dev/stderr/../fd/3",
        "/dev/stdin",
        "/dev/null",
        "/dev/shm",
        "../proc/mounts",
        "../proc/self/mounts",
    ] {
        assert!(
            inspect_bytes(
                &link("etc/test", target, tar::EntryType::Symlink)?,
                &mapping()
            )
            .is_err()
        );
    }
    let pair = |a: Vec<u8>, b: Vec<u8>| {
        let mut data = a[..512].to_vec();
        data.extend_from_slice(&b);
        inspect_bytes(&data, &mapping())
    };
    let symlink = || link("hello", "/usr/lib", tar::EntryType::Symlink);
    let hard = |target| link("other", target, tar::EntryType::Link);
    pair(layer(|_| {})?, hard("hello")?)?;
    assert!(pair(symlink()?, hard("hello")?).is_err());
    let stdout = || link("hello", "/dev/stdout", tar::EntryType::Symlink);
    assert!(pair(stdout()?, hard("hello")?).is_err());
    assert!(pair(stdout()?, layer(|h| h.set_path("hello/child").unwrap())?).is_err());
    assert!(pair(layer(|_| {})?, hard("/hello")?).is_err());
    assert!(pair(symlink()?, layer(|h| h.set_path("hello/child").unwrap())?).is_err());
    Ok(())
}

#[test]
fn rewrites_only_regular_set_id_headers_and_rehashes_the_private_image() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let objects = dir.path().join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let mut raw = layer(|h| h.set_mode(0o6755))?[..512].to_vec();
    raw.extend(layer(|h| {
        h.set_entry_type(tar::EntryType::Directory);
        h.set_path("mail").unwrap();
        h.set_mode(0o2775);
    })?);
    let hash = hex::encode(Sha256::digest(&raw));
    fs::write(objects.join(&hash), &raw)?;
    let config = write_json(
        &objects,
        &json!({
            "architecture": if cfg!(target_arch="x86_64") {"amd64"} else {"arm64"},
            "os":"linux","rootfs":{"type":"layers","diff_ids":[format!("sha256:{hash}")]}
        }),
        MediaType::ImageConfig,
    )?;
    let manifest = write_json(
        &objects,
        &json!({
            "schemaVersion":2,"config":config,
            "layers":[{"mediaType":MediaType::ImageLayer,"size":raw.len(),"digest":format!("sha256:{hash}")}]
        }),
        MediaType::ImageManifest,
    )?;
    let image = dir.path().join("private");
    stage(dir.path(), &image, manifest.digest().as_ref(), &mapping())?;
    assert_eq!(fs::read(objects.join(&hash))?, raw);
    let idx: oci_spec::image::ImageIndex =
        serde_json::from_slice(&fs::read(image.join("index.json"))?)?;
    let root = File::open(&image)?;
    let staged: ImageManifest =
        serde_json::from_slice(&metadata(&root, idx.manifests()[0].digest())?)?;
    let config: ImageConfiguration =
        serde_json::from_slice(&configuration(&root, staged.config())?)?;
    let diff = staged.layers()[0].digest();
    assert_ne!(diff.digest(), hash);
    assert_eq!(config.rootfs().diff_ids(), &[diff.to_string()]);
    let clean = fs::read(image.join("blobs/sha256").join(diff.digest()))?;
    assert_eq!(hex::encode(Sha256::digest(&clean)), diff.digest());
    assert_eq!(tar::Header::from_byte_slice(&clean[..512]).mode()?, 0o755);
    assert_eq!(&clean[512..], &raw[512..]);
    inspect_bytes(&clean, &mapping())?;
    Ok(())
}

#[test]
fn bounded_path_extensions_obey_the_same_confinement_rules() -> Result<()> {
    fn archive(key: &str, value: &str) -> Result<Vec<u8>> {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_pax_extensions([(key, value.as_bytes())])?;
        let mut h = tar::Header::new_ustar();
        h.set_size(0);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mode(0o644);
        tar.append_data(&mut h, "file", &[][..])?;
        tar.into_inner()
    }
    let map = mapping();
    inspect_bytes(&archive("path", &format!("sub/{}", "a".repeat(180)))?, &map)?;
    inspect_bytes(&archive("mtime", "123.000")?, &map)?;
    for (key, val) in [
        ("path", "../outside"),
        ("SCHILY.xattr.user.overlay.opaque", "y"),
        ("uid", "4294967296"),
        ("size", "0"),
    ] {
        assert!(inspect_bytes(&archive(key, val)?, &map).is_err());
    }
    Ok(())
}

#[test]
fn whiteouts_remove_only_lower_links_and_directory_replacements_allow_children() -> Result<()> {
    use tar::EntryType::{Directory, Regular, Symlink};
    let inspect_entries = |links: &mut BTreeSet<PathBuf>, entries: &[(&str, tar::EntryType)]| {
        let mut bytes = Vec::new();
        for &(name, kind) in entries {
            let entry = layer(|h| {
                h.set_path(name).unwrap();
                h.set_entry_type(kind);
                if kind == Symlink {
                    h.set_link_name("/usr/lib").unwrap();
                }
            })?;
            bytes.extend_from_slice(&entry[..512]);
        }
        bytes.extend([0; 1024]);
        inspect_layer(&bytes, &mapping(), links)
    };
    let mut links = BTreeSet::new();
    inspect_entries(&mut links, &[("cache", Symlink), ("cache2", Symlink)])?;
    assert!(inspect_entries(&mut links, &[("cache/file", Regular)]).is_err());
    inspect_entries(&mut links, &[(".wh.cache", Regular)])?;
    assert!(!links.contains(Path::new("cache")));
    inspect_entries(&mut links, &[("cache", Directory), ("cache/file", Regular)])?;
    assert!(inspect_entries(&mut links, &[("cache2/file", Regular)]).is_err());
    inspect_entries(
        &mut links,
        &[("cache2", Directory), ("cache2/file", Regular)],
    )?;

    for marker in [".wh.cache", "cache/.wh..wh..opq", ".wh..wh..opq"] {
        let mut links = BTreeSet::new();
        inspect_entries(&mut links, &[("cache/old", Symlink)])?;
        inspect_entries(&mut links, &[("cache/new", Symlink), (marker, Regular)])?;
        inspect_entries(&mut links, &[("cache/old/file", Regular)])?;
        assert!(inspect_entries(&mut links, &[("cache/new/file", Regular)]).is_err());
    }
    assert!(
        inspect_entries(
            &mut links,
            &[
                ("cache", Symlink),
                (".wh.cache", Regular),
                ("cache/file", Regular),
            ]
        )
        .is_err()
    );
    Ok(())
}
