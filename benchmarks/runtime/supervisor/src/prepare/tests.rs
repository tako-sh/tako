use super::*;
use std::{
    fs::{self, Permissions},
    io::Seek,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::Command,
};
use tempfile::{TempDir, tempfile};

const PAYLOAD: &[u8] = b"benchmark payload";

fn fixture() -> Result<(TempDir, PathBuf, String)> {
    let out = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    fs::write(out.path().join(PROGRAM), PAYLOAD)?;
    // Exercise the actual packager so a change in its format fails this test.
    let package = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../workloads/scratch.py"
        ))
        .arg(out.path())
        .args(["go", platform()?])
        .output()?;
    assert!(
        package.status.success(),
        "{}",
        String::from_utf8_lossy(&package.stderr)
    );
    let layout = out.path().join("go-oci");
    let index: ImageIndex = serde_json::from_slice(&fs::read(layout.join("index.json"))?)?;
    let digest = index.manifests()[0].digest().to_string();
    Ok((out, layout, digest))
}

#[test]
fn accepts_packager_and_never_replaces_an_existing_root() -> Result<()> {
    let (out, layout, pin) = fixture()?;
    let root = out.path().join("rootfs");
    assert!(prepare(&layout, out.path(), &format!("sha256:{}", "a".repeat(64))).is_err());
    assert!(!root.exists());
    prepare(&layout, out.path(), &pin)?;
    let program = root.join(PROGRAM);
    assert_eq!(fs::read(&program)?, PAYLOAD);
    assert_eq!(fs::metadata(&program)?.mode() & 0o777, 0o500);
    for path in ["run/bench", "dev", "proc"] {
        assert!(root.join(path).is_dir());
    }
    let inode = fs::metadata(&root)?.ino();
    assert_eq!(
        prepare(&layout, out.path(), &pin).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(fs::metadata(root)?.ino(), inode);
    Ok(())
}

#[test]
fn rejects_symlinked_blob_tree_and_tampered_content_before_publication() -> Result<()> {
    let (out, layout, pin) = fixture()?;
    let layer = verified_layer(&directory(&layout)?, &pin)?;
    let blobs = layout.join("blobs");
    let elsewhere = out.path().join("other");
    fs::rename(&blobs, &elsewhere)?;
    symlink(&elsewhere, &blobs)?;
    assert!(prepare(&layout, out.path(), &pin).is_err());
    fs::remove_file(&blobs)?;
    fs::rename(&elsewhere, &blobs)?;
    let path = blobs.join("sha256").join(layer.digest().digest());
    let mut bytes = fs::read(&path)?;
    bytes[512] ^= 1;
    fs::write(&path, &bytes)?;
    assert_eq!(
        prepare(&layout, out.path(), &pin).unwrap_err().to_string(),
        "layer digest mismatch"
    );
    File::options()
        .write(true)
        .open(&path)?
        .set_len(LAYER_LIMIT + 1)?;
    assert!(prepare(&layout, out.path(), &pin).is_err());
    assert!(!out.path().join("rootfs").exists());
    assert_eq!(
        fs::read_dir(out.path())?.count(),
        3,
        "failed preparation left temporary files"
    );
    Ok(())
}

#[test]
fn rejects_a_rehashed_config_with_different_entrypoint() -> Result<()> {
    let (out, layout, pin) = fixture()?;
    let blobs = layout.join("blobs/sha256");
    let manifest = fs::read(blobs.join(&pin[7..]))?;
    let image: ImageManifest = serde_json::from_slice(&manifest)?;
    let original = image.config().digest().digest();
    let config = fs::read_to_string(blobs.join(original))?.replacen("/go-http", "/unsafe!", 1);
    let digest = hex::encode(Sha256::digest(config.as_bytes()));
    fs::write(blobs.join(&digest), config)?;
    let manifest = String::from_utf8(manifest)
        .unwrap()
        .replace(original, &digest);
    let digest = hex::encode(Sha256::digest(manifest.as_bytes()));
    fs::write(blobs.join(&digest), manifest)?;
    let index = layout.join("index.json");
    fs::write(
        &index,
        fs::read_to_string(&index)?.replace(&pin[7..], &digest),
    )?;
    let err = prepare(&layout, out.path(), &format!("sha256:{digest}")).unwrap_err();
    assert_eq!(err.to_string(), "unexpected image config or diff ID");
    assert!(!out.path().join("rootfs").exists());
    Ok(())
}

#[test]
fn rejects_unexpected_tar_entries_even_if_digest_matches() -> Result<()> {
    fn checksum(bytes: &mut [u8]) {
        bytes[148..156].fill(b' ');
        let sum: u32 = bytes[..512].iter().map(|&v| u32::from(v)).sum();
        bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    }
    let mut data = header(PAYLOAD.len() as u64)?.as_bytes().to_vec();
    data.extend_from_slice(PAYLOAD);
    data.resize(RECORD as usize, 0);
    let try_extract = |bytes: &[u8]| -> Result<()> {
        let mut source = tempfile()?;
        source.write_all(bytes)?;
        source.rewind()?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let layer = Descriptor::new(
            MediaType::ImageLayer,
            bytes.len() as u64,
            digest.parse::<oci_spec::image::Digest>().unwrap(),
        );
        extract(source, &layer, &mut tempfile()?)
    };
    try_extract(&data)?;
    // Duplicate member, nonzero padding, traversal, links, devices, PAX, GNU extensions.
    let mut duplicate = data.clone();
    duplicate[1024..2048].copy_from_slice(&data[..1024]);
    assert!(try_extract(&duplicate).is_err());
    let mut traversal = data.clone();
    traversal[..7].copy_from_slice(b"../evil");
    checksum(&mut traversal);
    assert!(try_extract(&traversal).is_err());
    for kind in b"123456xLS" {
        let mut special = data.clone();
        special[156] = *kind;
        checksum(&mut special);
        assert!(try_extract(&special).is_err());
    }
    data[512 + PAYLOAD.len()] = 1;
    assert!(try_extract(&data).is_err());
    Ok(())
}
