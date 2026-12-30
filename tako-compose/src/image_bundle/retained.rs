//! Private server storage for verified image archives. A release owns a hard
//! link to each distinct blob it references. Publishing or losing a release
//! therefore never requires updating a separate reference-count database.

use super::transfer::{
    MAX_IMAGES,
    layers::{self as archive, Layer},
};
use super::{MAX_IMAGE_LAYERS, MAX_METADATA_BYTES, validate_image_id};
use rustix::fs::{self as at, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tako_core::MAX_RELEASE_IMAGES_BYTES;
use tempfile::NamedTempFile;

const MAX_INDEX: u64 = 1024 * 1024;
// Config, manifest, up to one header and one padding block per member, EOF.
const MAX_SIDECAR: u64 = 2 * MAX_METADATA_BYTES + (MAX_IMAGE_LAYERS as u64 + 3) * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    id: String,
    size: u64,
    metadata_digest: String,
    layers: Vec<Pin>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    // The OCI diff ID identifies *uncompressed* bytes. Only the digest of
    // the stored bytes is a safe filename for the canonical hard link.
    layer: Layer,
    digest: String,
}

fn error(e: impl std::fmt::Display) -> String {
    format!("Retained image storage: {e}")
}

fn directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn owned(meta: &fs::Metadata, permissions: u32) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == permissions
}

fn private(file: File) -> Result<File, String> {
    if !owned(&file.metadata().map_err(error)?, 0o700) {
        return Err(error("expected a service-owned directory with mode 0700"));
    }
    Ok(file)
}

/// Create the last path component under a trusted parent. Older service
/// directories can be made private via their checked descriptor. Never
/// adopt a directory that other users were able to populate.
pub fn private_dir(path: &Path) -> Result<File, String> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(error(e)),
        _ => (),
    }
    let dir = directory(path).map_err(error)?;
    let meta = dir.metadata().map_err(error)?;
    if meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o722 == 0o700
        && meta.mode() & 0o7777 != 0o700
    {
        dir.set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(error)?;
    }
    private(dir)
}

fn child(parent: &File, name: &str, options: OFlags) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    Ok(at::openat(parent, name, flags | options, Mode::empty())?.into())
}

fn regular(parent: &File, name: &str, sealed: bool) -> Result<(File, u64), String> {
    let file = child(parent, name, OFlags::empty()).map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || (sealed && !owned(&meta, 0o400)) {
        return Err(error("invalid image file type, ownership or permissions"));
    }
    Ok((file, meta.len()))
}

fn seal(file: &File) -> Result<(), String> {
    file.set_permissions(fs::Permissions::from_mode(0o400))
        .map_err(error)?;
    file.sync_all().map_err(error)
}

fn digest(hash: Sha256) -> String {
    format!("sha256:{}", hex::encode(hash.finalize()))
}

fn copy(
    source: &mut File,
    dest: &mut impl Write,
    mut size: u64,
    hash: &mut Sha256,
) -> Result<(), String> {
    let mut buf = [0; 64 * 1024];
    while size != 0 {
        let len = size.min(buf.len() as u64) as usize;
        source.read_exact(&mut buf[..len]).map_err(error)?;
        dest.write_all(&buf[..len]).map_err(error)?;
        hash.update(&buf[..len]);
        size -= len as u64;
    }
    Ok(())
}

/// An existing verified blob is immutable. A damaged inode may still be
/// pinned by an older release, so repair replaces only its canonical name.
fn reuse_or_repair(
    store: &Path,
    hex: &str,
    size: u64,
    replacement: NamedTempFile,
) -> Result<(), String> {
    let dir = directory(store).map_err(error)?;
    loop {
        let (mut current, length) = regular(&dir, hex, true)?;
        if length == size {
            let mut hash = Sha256::new();
            copy(&mut current, &mut io::sink(), length, &mut hash)?;
            if hex::encode(hash.finalize()) == hex {
                return Ok(());
            }
        }
        // Writers already hold the shared GC lock. Serialize only other
        // repairs of this inode, then recheck after a competing rename.
        current.lock().map_err(error)?;
        let damaged = current.metadata().map_err(error)?;
        let canonical = store.join(hex);
        let live = canonical.symlink_metadata().map_err(error)?;
        if (damaged.dev(), damaged.ino()) != (live.dev(), live.ino()) {
            continue;
        }
        replacement.persist(canonical).map_err(error)?;
        return Ok(());
    }
}

fn pin(store: &Path, target: &Path, source: &mut File, layer: Layer) -> Result<Pin, String> {
    let mut temp = NamedTempFile::new_in(target).map_err(error)?;
    let mut hash = Sha256::new();
    copy(source, temp.as_file_mut(), layer.length, &mut hash)?;
    let digest = digest(hash);
    let hex = validate_image_id(&digest)?;
    let canonical = store.join(hex);
    seal(temp.as_file())?;
    if let Err(e) = temp.persist_noclobber(&canonical) {
        if e.error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error(e));
        }
        reuse_or_repair(store, hex, layer.length, e.file)?;
    }
    match fs::hard_link(&canonical, target.join(hex)) {
        Ok(()) => (),
        // A Docker image may reference the same layer more than once.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let a = canonical.symlink_metadata().map_err(error)?;
            let b = target.join(hex).symlink_metadata().map_err(error)?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Err(error("conflicting image layer pin"));
            }
        }
        Err(e) => return Err(error(e)),
    }
    Ok(Pin { layer, digest })
}

fn retain_image(
    mut source: File,
    id: String,
    size: u64,
    target: &Path,
    store: &Path,
) -> Result<(), String> {
    let mut layers = archive::all(&source, &id)?;
    layers.sort_unstable_by_key(|layer| layer.offset);
    source.rewind().map_err(error)?;
    let target_dir = private_dir(target)?;
    let mut metadata = File::create_new(target.join("metadata")).map_err(error)?;
    let mut hash = Sha256::new();
    let mut pos = 0;
    let mut pins = Vec::with_capacity(layers.len());
    for layer in layers {
        let gap = layer
            .offset
            .checked_sub(pos)
            .ok_or("Overlapping image layers")?;
        copy(&mut source, &mut metadata, gap, &mut hash)?;
        pos = layer.offset + layer.length; // archive::all checked member bounds
        pins.push(pin(store, target, &mut source, layer)?);
    }
    copy(
        &mut source,
        &mut metadata,
        size.checked_sub(pos).ok_or("Truncated image")?,
        &mut hash,
    )?;
    seal(&metadata)?;
    let index = Image {
        id,
        size,
        metadata_digest: digest(hash),
        layers: pins,
    };
    let mut file = File::create_new(target.join("index.json")).map_err(error)?;
    file.write_all(&serde_json::to_vec(&index).map_err(error)?)
        .map_err(error)?;
    seal(&file)?;
    target_dir.sync_all().map_err(error)
}

/// Split the authenticated, verified upload before publishing the release.
/// The shared lock covers both CAS publication and creation of the last pin.
pub fn retain(source: &Path, dest: &Path, store: &Path) -> Result<(), String> {
    let source_root = directory(source).map_err(error)?;
    let images = match child(&source_root, "images", OFlags::DIRECTORY) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(error(e)),
    };
    let dest_dir = directory(dest).map_err(error)?;
    let lock = private_dir(store)?;
    lock.lock_shared().map_err(error)?;
    let staged = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dest)
        .map_err(error)?;
    let mut remaining = MAX_RELEASE_IMAGES_BYTES;
    for (i, entry) in source.join("images").read_dir().map_err(error)?.enumerate() {
        if i >= MAX_IMAGES {
            return Err(error("too many images"));
        }
        let name = entry.map_err(error)?.file_name();
        let name = name.to_str().ok_or("Invalid image archive name")?;
        let hex = name
            .strip_suffix(".tar")
            .ok_or("Expected an image archive")?;
        let id = format!("sha256:{hex}");
        validate_image_id(&id)?;
        let (file, size) = regular(&images, name, false)?;
        remaining = remaining
            .checked_sub(size)
            .ok_or("Retained images exceed the release size limit")?;
        retain_image(file, id, size, &staged.path().join(hex), store)?;
    }
    lock.sync_all().map_err(error)?;
    directory(staged.path())
        .map_err(error)?
        .sync_all()
        .map_err(error)?;
    at::renameat_with(
        &dest_dir,
        staged.path().file_name().unwrap(),
        &dest_dir,
        "images",
        at::RenameFlags::NOREPLACE,
    )
    .map_err(error)?;
    dest_dir.sync_all().map_err(error)
}

fn image_dir(release: &Path, id: &str) -> Result<File, String> {
    let hex = validate_image_id(id)?;
    let root = directory(release).map_err(error)?;
    let images = private(child(&root, "images", OFlags::DIRECTORY).map_err(error)?)?;
    private(child(&images, hex, OFlags::DIRECTORY).map_err(error)?)
}

/// Open a retained layer for a resumable upload, anchored to its release.
pub(crate) fn open_link(release: &Path, id: &str, digest: &str) -> Result<(File, u64), String> {
    regular(&image_dir(release, id)?, validate_image_id(digest)?, true)
}

fn read_index(release: &Path, id: &str) -> Result<(File, Image, u64), String> {
    let dir = image_dir(release, id)?;
    let (file, size) = regular(&dir, "index.json", true)?;
    if size > MAX_INDEX {
        return Err(error("oversized index"));
    }
    let mut bytes = vec![0; size as usize];
    (&file).read_exact(&mut bytes).map_err(error)?;
    let image: Image = serde_json::from_slice(&bytes).map_err(error)?;
    if image.id != id
        || image.layers.len() > MAX_IMAGE_LAYERS
        || image.size > MAX_RELEASE_IMAGES_BYTES
    {
        return Err(error("invalid image index"));
    }
    validate_image_id(&image.metadata_digest)?;
    let mut metadata = image.size;
    let mut pos = 0;
    for pin in &image.layers {
        validate_image_id(&pin.layer.id)?;
        validate_image_id(&pin.digest)?;
        let layer = &pin.layer;
        if layer.offset < pos + 512
            || !layer.offset.is_multiple_of(512)
            || layer
                .offset
                .checked_add(layer.length)
                .is_none_or(|end| end > image.size)
        {
            return Err(error("invalid layer bounds"));
        }
        pos = layer.offset + layer.length;
        metadata -= layer.length;
    }
    if metadata > MAX_SIDECAR || image.size < pos + 1024 {
        return Err(error("invalid metadata size"));
    }
    Ok((dir, image, metadata))
}

fn blob(dir: &File, pin: &Pin) -> Result<File, String> {
    let (file, size) = regular(dir, validate_image_id(&pin.digest)?, true)?;
    if size != pin.layer.length {
        return Err(error("stored layer size mismatch"));
    }
    Ok(file)
}

/// Reassemble the exact upload into a private, readable scratch file. Verify
/// stored bytes here. The importer also verifies the uncompressed diff IDs.
pub fn reconstruct(release: &Path, id: &str, output: &mut File) -> Result<(), String> {
    let (dir, image, expected) = read_index(release, id)?;
    let (mut metadata, size) = regular(&dir, "metadata", true)?;
    if size != expected {
        return Err(error("truncated or oversized image metadata"));
    }
    output.set_len(0).map_err(error)?;
    output.rewind().map_err(error)?;
    let mut hash = Sha256::new();
    let mut pos = 0;
    for pin in &image.layers {
        copy(&mut metadata, output, pin.layer.offset - pos, &mut hash)?;
        let mut layer_hash = Sha256::new();
        copy(
            &mut blob(&dir, pin)?,
            output,
            pin.layer.length,
            &mut layer_hash,
        )?;
        if digest(layer_hash) != pin.digest {
            return Err(error("stored layer digest mismatch"));
        }
        pos = pin.layer.offset + pin.layer.length;
    }
    copy(&mut metadata, output, image.size - pos, &mut hash)?;
    if digest(hash) != image.metadata_digest {
        return Err(error("image metadata digest mismatch"));
    }
    let mut actual = archive::all(output, id)?;
    actual.sort_unstable_by_key(|layer| layer.offset);
    if actual.iter().ne(image.layers.iter().map(|pin| &pin.layer)) {
        return Err(error("layer index differs from the reconstructed image"));
    }
    output.rewind().map_err(error)
}

/// Send one verified image as a big-endian length and the exact archive.
/// Never include release control files, even for a multi-image release.
pub async fn send_image<W: tokio::io::AsyncWrite + Unpin>(
    release: &Path,
    id: &str,
    output: &mut W,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let release = release.to_owned();
    let id = id.to_owned();
    let (file, size) = tokio::task::spawn_blocking(move || {
        let mut file = tempfile::tempfile().map_err(error)?;
        // read_index caps the size before reconstruct writes any bytes.
        reconstruct(&release, &id, &mut file)?;
        let size = file.metadata().map_err(error)?.len();
        Ok::<_, String>((file, size))
    })
    .await
    .map_err(error)??;
    output.write_u64(size).await.map_err(error)?;
    let mut file = tokio::fs::File::from_std(file);
    if tokio::io::copy(&mut file, output).await.map_err(error)? != size {
        return Err(error("short image read"));
    }
    Ok(())
}

/// Receive one image into a fresh private release directory. The caller owns
/// the deadline and publishes the directory only after this succeeds.
pub async fn receive_image<R: tokio::io::AsyncRead + Unpin>(
    input: &mut R,
    id: &str,
    dest: &Path,
    store: &Path,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let hex = validate_image_id(id)?;
    let platform = super::host_platform()?;
    let size = input.read_u64().await.map_err(error)?;
    if !(1..=MAX_RELEASE_IMAGES_BYTES).contains(&size) {
        return Err(error("invalid peer image size"));
    }
    private(directory(dest).map_err(error)?)?;
    if dest.read_dir().map_err(error)?.next().is_some() {
        return Err(error("expected empty peer image directory"));
    }
    let source = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dest)
        .map_err(error)?;
    let images = source.path().join("images");
    fs::create_dir(&images).map_err(error)?;
    let path = images.join(format!("{hex}.tar"));
    let mut file = tokio::fs::File::create_new(&path).await.map_err(error)?;
    if tokio::io::copy(&mut input.take(size), &mut file)
        .await
        .map_err(error)?
        != size
    {
        return Err(error("truncated peer image"));
    }
    file.flush().await.map_err(error)?;
    drop(file);

    // Dropping the future on a deadline must also stop layer decompression.
    struct CancelVerification(Arc<AtomicBool>);
    impl Drop for CancelVerification {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelVerification(cancel.clone());
    let (id, dest, store) = (id.to_owned(), dest.to_owned(), store.to_owned());
    tokio::task::spawn_blocking(move || {
        let file = File::open(path).map_err(error)?;
        super::verify_bundle(&file, &id, platform, super::MAX_IMAGE_BYTES, Some(&cancel))?;
        super::check_cancellation(Some(&cancel))?;
        retain(source.path(), &dest, &store)
    })
    .await
    .map_err(error)?
}

/// Only zstd blobs may be reused by the delta protocol. Raw and gzip layer
/// members are still pinned and checked on ordinary reconstruction.
pub(crate) fn layers(release: &Path, id: &str) -> Result<Vec<(String, String, u64)>, String> {
    let (dir, image, _) = read_index(release, id)?;
    let mut result = Vec::new();
    for pin in image.layers {
        let mut file = blob(&dir, &pin)?;
        let mut magic = [0; 4];
        if pin.layer.length >= 4 {
            file.read_exact(&mut magic).map_err(error)?;
            if magic == [0x28, 0xb5, 0x2f, 0xfd] {
                result.push((pin.layer.id, pin.digest, pin.layer.length));
            }
        }
    }
    Ok(result)
}

/// A successful hard link is already a durable pin. The exclusive directory
/// lock excludes the window between publication and linking in all writers.
pub fn collect(store: &Path) -> Result<u64, String> {
    let lock = match directory(store) {
        Ok(file) => private(file)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(error(e)),
    };
    lock.lock().map_err(error)?;
    let mut removed = 0;
    for entry in store.read_dir().map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        let Some(hex) = name.to_str() else { continue };
        if validate_image_id(&format!("sha256:{hex}")).is_err() {
            continue;
        }
        let meta = entry.metadata().map_err(error)?;
        if meta.is_file() && owned(&meta, 0o400) && meta.nlink() == 1 {
            at::unlinkat(&lock, hex, at::AtFlags::empty()).map_err(error)?;
            removed += 1;
        }
    }
    if removed > 0 {
        lock.sync_all().map_err(error)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
