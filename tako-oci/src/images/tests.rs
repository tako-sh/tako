use super::*;
use std::time::SystemTime;

fn mapping() -> Mapping {
    Mapping {
        uid: "0 1000 1".into(),
        gid: "0 1000 1".into(),
    }
}

fn store(root: &Path) -> Store {
    Store::at(root.join("store"), mapping()).unwrap()
}

fn seed(root: &Path, command: &str) -> io::Result<String> {
    let config = serde_json::to_vec(&json!({
        "architecture":"amd64","os":"linux",
        "rootfs":{"type":"layers","diff_ids":[]},
        "config":{"Cmd":[command],"ExposedPorts":{"8080/tcp":{}}}
    }))?;
    let hex = sha(&config);
    let path = store(root).objects.join(&hex);
    fs::create_dir_all(path.join("rootfs"))?;
    write(&path.join("config.json"), &config)?;
    write(
        &path.join("record.json"),
        &serde_json::to_vec(&Record {
            version: 0,
            mapping: mapping(),
            allocated_bytes: 8192,
            source_digest: format!("sha256:{hex}"),
        })?,
    )?;
    File::open(&path)?.set_modified(SystemTime::UNIX_EPOCH)?;
    Ok(format!("sha256:{hex}"))
}

#[test]
fn aliases_are_immutable_and_collection_honors_pins_and_open_leases() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = seed(root, "first")?;
    let other = seed(root, "second")?;
    let alias = "localhost/tako-release:ref";
    store(root).alias(&id, alias)?;
    assert!(store(root).alias(&other, alias).is_err());
    File::open(store(root).alias_path(alias))?.set_modified(SystemTime::UNIX_EPOCH)?;
    store(root).collect(&[alias.to_owned()], None)?;
    let current = store(root).acquire(alias)?;
    assert_eq!(current.id, id);
    assert_eq!(
        current.inspect()["Config"]["ExposedPorts"]["8080/tcp"],
        json!({})
    );
    assert_eq!(current.inspect()["Size"], 8192);
    assert!(store(root).acquire(&other).is_err());
    store(root).collect(&[], None)?;
    assert!(current.rootfs.exists());
    assert!(store(root).collect(&[], Some(alias)).is_err());
    drop(current);
    assert!(
        store(root)
            .collect(std::slice::from_ref(&id), Some(alias))
            .is_err()
    );
    store(root).collect(&[], None)?;
    assert!(store(root).acquire(&id).is_err());
    assert!(!store(root).alias_path(alias).exists());
    Ok(())
}

#[test]
fn ignores_active_stage_and_counts_hard_links_once() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let active = store(root).stage()?;
    let abandoned = store(root).staging.join("incoming-crash");
    fs::create_dir(&abandoned)?;
    store(root).collect(&[], None)?;
    assert!(active.path().exists());
    assert!(!abandoned.exists());
    let file = active.path().join("a");
    fs::write(&file, vec![42; 16384])?;
    fs::hard_link(&file, active.path().join("b"))?;
    let expected = (active.path().metadata()?.blocks() + file.metadata()?.blocks()) * 512;
    assert_eq!(collect::allocated(active.path())?, expected);
    Ok(())
}

#[test]
fn docker_save_zstd_verifies_config_and_uses_the_original_diff_id() -> io::Result<()> {
    fn append(builder: &mut tar::Builder<File>, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut h = tar::Header::new_ustar();
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(bytes.len() as u64);
        builder.append_data(&mut h, name, bytes)
    }
    let mut layer = tar::Builder::new(tempfile::tempfile()?);
    append(&mut layer, "hello", b"hello")?;
    let mut reader = layer.into_inner()?;
    use std::io::Seek;
    reader.rewind()?;
    let mut raw = Vec::new();
    reader.read_to_end(&mut raw)?;
    let config = serde_json::to_vec(&json!({
        "os":"linux","architecture":if cfg!(target_arch="aarch64"){"arm64"}else{"amd64"},
        "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&raw))]}
    }))?;
    let mut tar = tar::Builder::new(tempfile::tempfile()?);
    append(
        &mut tar,
        "manifest.json",
        br#"[{"Config":"config.json","RepoTags":[],"Layers":["layers/0.tar"]}]"#,
    )?;
    append(&mut tar, "config.json", &config)?;
    append(&mut tar, "layers/0.tar", &zstd::encode_all(&raw[..], 3)?)?;
    let mut file = tar.into_inner()?;
    let dir = tempfile::tempdir()?;
    let layout = dir.path().join("input");
    file.rewind()?;
    assert!(archive::convert(file.try_clone()?, &layout, &"0".repeat(64)).is_err());
    file.rewind()?;
    let manifest = archive::convert(file, &layout, &sha(&config))?;
    let synthetic = dir.path().join("prepared");
    let admitted = admission::stage(&layout, &synthetic, &manifest, &mapping())?;
    assert_eq!(config, admitted);
    assert_eq!(
        fs::read(synthetic.join("blobs/sha256").join(sha(&raw)))?,
        raw
    );
    Ok(())
}
