//! Private release indexes. Image bytes live in network object storage.
//! Only authenticated indexes authorize a layer for a deployment.
use futures_util::{TryStreamExt, future::BoxFuture};
use object_store::{ObjectStore, ObjectStoreExt, buffered::BufWriter, path::Path as Key};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
pub type Store = Arc<dyn ObjectStore>;
pub type Resolver = fn(&Path) -> BoxFuture<'_, Result<Store, String>>;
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
use tako_core::MAX_RELEASE_IMAGES_BYTES;

mod gc;
pub use gc::{archive_pins, collect};

const MAX_INDEX: u64 = 1024 * 1024;
// Config, manifest, up to one header and one padding block per member, EOF.
const MAX_SIDECAR: u64 = 2 * MAX_METADATA_BYTES + (MAX_IMAGE_LAYERS as u64 + 3) * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    // Never reuse a pin name, even for two uploads of the identical image.
    publication: String,
    generation: u64,
    id: String,
    size: u64,
    metadata_digest: String,
    layers: Vec<Pin>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    // The OCI diff ID identifies *uncompressed* bytes. Only the digest of
    // the stored bytes identifies a blob in the bucket.
    layer: Layer,
    zstd: bool,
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

fn blob_key(generation: u64, digest: &str) -> Result<Key, String> {
    Ok(Key::from(format!(
        "blobs/sha256/{generation}/{}",
        validate_image_id(digest)?
    )))
}

// Split out only tar headers, config and padding. The layers stay in the
// verified upload file until all their immutable objects have been published.
fn index(mut file: File, id: String, size: u64) -> Result<(File, Image, Vec<u8>), String> {
    let mut layers = archive::all(&file, &id)?;
    layers.sort_unstable_by_key(|l| l.offset);
    file.rewind().map_err(error)?;
    let mut metadata = Vec::new();
    let mut hash = Sha256::new();
    let mut pins = Vec::new();
    let mut pos = 0;
    for layer in layers {
        let gap = layer
            .offset
            .checked_sub(pos)
            .ok_or("Overlapping image layers")?;
        if metadata.len() as u64 + gap > MAX_SIDECAR {
            return Err(error("oversized metadata"));
        }
        copy(&mut file, &mut metadata, gap, &mut hash)?;
        pos = layer.offset + layer.length;
        let mut layer_hash = Sha256::new();
        let mut magic = [0u8; 4];
        let n = layer.length.min(4) as usize;
        file.read_exact(&mut magic[..n]).map_err(error)?;
        layer_hash.update(&magic[..n]);
        copy(
            &mut file,
            &mut io::sink(),
            layer.length - n as u64,
            &mut layer_hash,
        )?;
        pins.push(Pin {
            layer,
            digest: digest(layer_hash),
            zstd: magic == [0x28, 0xb5, 0x2f, 0xfd],
        });
    }
    let rest = size.checked_sub(pos).ok_or("truncated archive")?;
    if metadata.len() as u64 + rest > MAX_SIDECAR {
        return Err(error("oversized metadata"));
    }
    copy(&mut file, &mut metadata, rest, &mut hash)?;
    Ok((
        file,
        Image {
            publication: nanoid::nanoid!(),
            generation: 0,
            id,
            size,
            metadata_digest: digest(hash),
            layers: pins,
        },
        metadata,
    ))
}

async fn exists(store: &Store, key: &Key, size: u64) -> Result<bool, String> {
    match store.head(key).await {
        Ok(meta) if meta.size == size => Ok(true),
        Ok(_) => Err(error("stored object has unexpected length")),
        Err(object_store::Error::NotFound { .. }) => Ok(false),
        Err(e) => Err(error(e)),
    }
}

async fn put_small(store: &Store, key: Key, bytes: Vec<u8>) -> Result<(), String> {
    if !exists(store, &key, bytes.len() as u64).await? {
        store.put(&key, bytes.into()).await.map_err(error)?;
    }
    Ok(())
}

async fn publish_image(
    store: &Store,
    file: File,
    id: String,
    size: u64,
    target: &Path,
    owner: &str,
) -> Result<(), String> {
    let (file, mut image, metadata) = tokio::task::spawn_blocking(move || index(file, id, size))
        .await
        .map_err(error)??;
    let bytes = gc::pin(store, owner, &mut image).await?;
    let mut file = tokio::fs::File::from_std(file);
    for pin in &image.layers {
        let key = blob_key(image.generation, &pin.digest)?;
        if exists(store, &key, pin.layer.length).await? {
            continue;
        }
        file.seek(std::io::SeekFrom::Start(pin.layer.offset))
            .await
            .map_err(error)?;
        let mut writer =
            BufWriter::with_capacity(store.clone(), key, 8 * 1024 * 1024).with_max_concurrency(2);
        let mut range = (&mut file).take(pin.layer.length);
        let result = async {
            if tokio::io::copy(&mut range, &mut writer)
                .await
                .map_err(error)?
                != pin.layer.length
            {
                return Err(error("upload layer truncated"));
            }
            writer.shutdown().await.map_err(error)
        }
        .await;
        if let Err(e) = result {
            let _ = writer.abort().await;
            return Err(e);
        }
    }
    put_small(
        store,
        blob_key(image.generation, &image.metadata_digest)?,
        metadata,
    )
    .await?;
    let dir = private_dir(target)?;
    let mut index = File::create_new(target.join("index.json")).map_err(error)?;
    index.write_all(&bytes).map_err(error)?;
    seal(&index)?;
    dir.sync_all().map_err(error)
}

/// Complete the object writes before allowing the caller to publish local
/// indexes. The caller protects the pins until the archive rename commits.
pub async fn publish(source: &Path, dest: &Path, store: &Store, owner: &str) -> Result<(), String> {
    let source_root = directory(source).map_err(error)?;
    let images = match child(&source_root, "images", OFlags::DIRECTORY) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(error(e)),
    };
    let dest_dir = directory(dest).map_err(error)?;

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
        publish_image(store, file, id, size, &staged.path().join(hex), owner).await?;
    }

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

fn read_index(release: &Path, id: &str) -> Result<(File, Image, u64), String> {
    let dir = image_dir(release, id)?;
    let (file, size) = regular(&dir, "index.json", true)?;
    if size > MAX_INDEX {
        return Err(error("oversized index"));
    }
    let mut bytes = vec![0; size as usize];
    (&file).read_exact(&mut bytes).map_err(error)?;
    let image: Image = serde_json::from_slice(&bytes).map_err(error)?;
    if image.id != id {
        return Err(error("image identity mismatch"));
    }
    let metadata = validate_index(&image)?;
    Ok((dir, image, metadata))
}

fn validate_index(image: &Image) -> Result<u64, String> {
    validate_image_id(&image.id)?;
    if image.layers.len() > MAX_IMAGE_LAYERS || image.size > MAX_RELEASE_IMAGES_BYTES {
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
    Ok(metadata)
}

pub(crate) async fn download(
    store: &Store,
    generation: u64,
    digest: &str,
    length: u64,
    out: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<(), String> {
    let object = store
        .get(&blob_key(generation, digest)?)
        .await
        .map_err(error)?;
    if object.meta.size != length {
        return Err(error("stored object length mismatch"));
    }
    let mut stream = object.into_stream();
    let mut hash = Sha256::new();
    let mut remaining = length;
    while let Some(bytes) = stream.try_next().await.map_err(error)? {
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or("oversized layer")?;
        hash.update(&bytes);
        out.write_all(&bytes).await.map_err(error)?;
    }
    if remaining != 0 || format!("sha256:{}", hex::encode(hash.finalize())) != digest {
        return Err(error("image object digest mismatch"));
    }
    Ok(())
}

pub async fn reconstruct(
    release: &Path,
    id: &str,
    store: &Store,
) -> Result<tempfile::NamedTempFile, String> {
    let (_, image, expected) = read_index(release, id)?;
    let mut metadata = Vec::new();
    download(
        store,
        image.generation,
        &image.metadata_digest,
        expected,
        &mut metadata,
    )
    .await?;
    let staged = tempfile::NamedTempFile::new().map_err(error)?;
    let mut output = tokio::fs::File::from_std(staged.reopen().map_err(error)?);
    let mut pos = 0;
    let mut offset = 0;
    for pin in &image.layers {
        let next = offset + (pin.layer.offset - pos) as usize;
        output
            .write_all(&metadata[offset..next])
            .await
            .map_err(error)?;
        download(
            store,
            image.generation,
            &pin.digest,
            pin.layer.length,
            &mut output,
        )
        .await?;
        offset = next;
        pos = pin.layer.offset + pin.layer.length;
    }
    output.write_all(&metadata[offset..]).await.map_err(error)?;
    output.flush().await.map_err(error)?;
    drop(output);
    tokio::task::spawn_blocking(move || {
        let mut actual = archive::all(staged.as_file(), &image.id)?;
        actual.sort_unstable_by_key(|layer| layer.offset);
        if actual.iter().ne(image.layers.iter().map(|pin| &pin.layer)) {
            return Err(error("layer index differs from the reconstructed image"));
        }
        Ok(staged)
    })
    .await
    .map_err(error)?
}

pub(crate) fn layers(release: &Path, id: &str) -> Result<Vec<(String, u64, String, u64)>, String> {
    let (_, image, _) = read_index(release, id)?;
    Ok(image
        .layers
        .into_iter()
        .filter(|p| p.zstd)
        .map(|p| (p.layer.id, image.generation, p.digest, p.layer.length))
        .collect())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn test_store(release: &Path) -> BoxFuture<'_, Result<Store, String>> {
    Box::pin(async move {
        let root = release.parent().unwrap().join("test-bucket");
        fs::create_dir_all(&root).map_err(error)?;
        Ok(
            Arc::new(object_store::local::LocalFileSystem::new_with_prefix(root).map_err(error)?)
                as Store,
        )
    })
}
