//! Layers are indexed in place. Only canonical zstd members of image archives
//! qualify for reuse, and the receiving side always verifies the restored image.
use super::{MAX_IMAGES, image_path};
use crate::image_bundle::{
    ImageConfig, MAX_IMAGE_LAYERS, archive_members, manifest_for_layers, metadata, open_archive,
    retained, validate_image_id,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Layer {
    pub id: String,
    pub offset: u64,
    pub length: u64,
}

pub(crate) fn all(file: &File, id: &str) -> Result<Vec<Layer>, String> {
    let parts = archive_members(file, true, None)?;
    let config = metadata(file, &parts, Path::new("config.json"))?;
    if hex::encode(Sha256::digest(&config)) != validate_image_id(id)? {
        return Err("Image config digest does not match its release ID".into());
    }
    // The sender can target a different platform. Verification on the server
    // checks the platform in addition to every layer's uncompressed digest.
    let config: ImageConfig = serde_json::from_slice(&config).map_err(|e| e.to_string())?;
    let ids = config.rootfs.diff_ids;
    if ids.len() > MAX_IMAGE_LAYERS || parts.len() != ids.len() + 2 {
        return Err("Invalid image layer count".into());
    }
    let mut layers = Vec::new();
    for (id, path) in ids
        .into_iter()
        .zip(manifest_for_layers(parts.len() - 2).layers)
    {
        validate_image_id(&id)?;
        let &(offset, length) = parts.get(&path).ok_or("Missing image layer")?;
        layers.push(Layer { id, offset, length });
    }
    Ok(layers)
}

/// Only zstd layers can be omitted on the wire.
pub(crate) fn index(file: &File, id: &str) -> Result<Vec<Layer>, String> {
    let mut layers = Vec::new();
    for layer in all(file, id)? {
        if layer.length >= 4 {
            let mut magic = [0; 4];
            file.read_exact_at(&mut magic, layer.offset)
                .map_err(|e| e.to_string())?;
            if magic == [0x28, 0xb5, 0x2f, 0xfd] {
                layers.push(layer);
            }
        }
    }
    layers.sort_unstable_by_key(|layer| layer.offset);
    Ok(layers)
}

// Each map entry has one SHA-256 identifier and a length of at most
// MAX_RELEASE_IMAGES_BYTES. This bounds a response to less than 700 KiB.
const MAX_ADVERTISED: usize = 8192;

pub(super) enum Inventory {
    Local(PathBuf),
    Retained(Vec<PathBuf>),
}

impl Inventory {
    fn load(self) -> Result<Cache, String> {
        match self {
            Self::Local(root) => Cache::scan(&[root], true),
            Self::Retained(roots) => Cache::scan(&roots, false),
        }
    }
}

enum Source {
    Archive {
        file: Arc<File>,
        offset: u64,
    },
    // Reopen each authorized release link lazily, so an inventory of
    // thousands of layers does not exhaust the server's file descriptors.
    Blob {
        root: PathBuf,
        image: String,
        digest: String,
    },
}

impl Source {
    async fn copy(&self, length: u64, image: &mut tokio::fs::File) -> io::Result<()> {
        match self {
            Self::Archive { file, offset } => {
                let mut file = tokio::fs::File::from_std(file.try_clone()?);
                file.seek(SeekFrom::Start(*offset)).await?;
                if tokio::io::copy(&mut file.take(length), image).await? != length {
                    return Err(io::Error::other("truncated layer"));
                }
            }
            Self::Blob {
                root,
                image: id,
                digest,
            } => {
                let (root, id, stored) = (root.clone(), id.clone(), digest.clone());
                let (file, size) =
                    tokio::task::spawn_blocking(move || retained::open_link(&root, &id, &stored))
                        .await?
                        .map_err(io::Error::other)?;
                if size != length {
                    return Err(io::Error::other("Invalid retained layer length"));
                }
                let mut file = tokio::fs::File::from_std(file);
                let mut remaining = length;
                let mut hash = Sha256::new();
                let mut buffer = vec![0; length.min(128 * 1024) as usize];
                while remaining > 0 {
                    let n = remaining.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..n]).await?;
                    hash.update(&buffer[..n]);
                    image.write_all(&buffer[..n]).await?;
                    remaining -= n as u64;
                }
                if format!("sha256:{}", hex::encode(hash.finalize())) != *digest {
                    return Err(io::Error::other(
                        "retained layer digest verification failed",
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Cache(BTreeMap<String, (u64, Source)>);

impl Cache {
    fn add(&mut self, file: File, layers: Vec<Layer>) {
        let file = Arc::new(file);
        for layer in layers {
            self.0.insert(
                layer.id,
                (
                    layer.length,
                    Source::Archive {
                        file: file.clone(),
                        offset: layer.offset,
                    },
                ),
            );
        }
    }

    fn scan(roots: &[PathBuf], allow_archives: bool) -> Result<Self, String> {
        let mut cache = Self::default();
        for root in roots {
            let dir = root.join("images");
            match dir.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Ok(metadata) if metadata.is_dir() => (),
                _ => return Err("Invalid retained image directory".into()),
            }
            let mut entries = dir
                .read_dir()
                .map_err(|e| e.to_string())?
                .take(MAX_IMAGES + 1)
                .collect::<io::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?;
            if entries.len() > MAX_IMAGES {
                return Err("Too many retained images".into());
            }
            entries.sort_by_key(|entry| entry.file_name());
            let mut total = 0;
            for entry in entries {
                let name = entry.file_name();
                let name = name.to_str().ok_or("Invalid image name")?;
                if allow_archives && let Some(digest) = name.strip_suffix(".tar") {
                    let id = format!("sha256:{digest}");
                    let file = open_archive(&image_path(root, &id)?)?;
                    let len = file.metadata().map_err(|e| e.to_string())?.len();
                    reserve(&mut total, len)?;
                    let layers = index(&file, &id)?;
                    cache.add(file, layers);
                    continue;
                }
                let id = format!("sha256:{name}");
                validate_image_id(&id)?;
                if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                    return Err("Invalid retained image directory".into());
                }
                for (diff_id, digest, length) in retained::layers(root, &id)? {
                    reserve(&mut total, length)?;
                    // Earlier releases have priority, including the active one.
                    cache.0.entry(diff_id).or_insert_with(|| {
                        (
                            length,
                            Source::Blob {
                                root: root.clone(),
                                image: id.clone(),
                                digest,
                            },
                        )
                    });
                    if cache.0.len() >= MAX_ADVERTISED {
                        return Ok(cache);
                    }
                }
            }
        }
        Ok(cache)
    }

    /// Check destinations against actual member boundaries, then make those
    /// layers available to later images in this same upload.
    pub(super) async fn remember(
        &mut self,
        root: &Path,
        id: &str,
        omitted: Vec<Layer>,
    ) -> io::Result<()> {
        let path = image_path(root, id).map_err(io::Error::other)?;
        let id = id.to_owned();
        let (file, layers) = tokio::task::spawn_blocking(move || {
            let file = open_archive(&path)?;
            let layers = index(&file, &id)?;
            Ok::<_, String>((file, layers))
        })
        .await?
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut actual = layers.iter();
        for missing in omitted {
            if !actual.any(|layer| *layer == missing) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid image layer offset or digest",
                ));
            }
        }
        self.add(file, layers);
        Ok(())
    }

    pub(super) async fn restore(
        &mut self,
        inventory: &mut Option<Inventory>,
        layer: &Layer,
        image: &mut tokio::fs::File,
    ) -> io::Result<()> {
        // Repeated layers within an upload do not depend on retained state.
        // A full retry therefore succeeds even if retained files are broken.
        if !self.0.contains_key(&layer.id)
            && let Some(inventory) = inventory.take()
        {
            let mut cache = tokio::task::spawn_blocking(move || inventory.load())
                .await?
                .map_err(cache_miss)?;
            cache.0.append(&mut self.0);
            *self = cache;
        }
        let (_, source) = self
            .0
            .get(&layer.id)
            .filter(|(length, _)| *length == layer.length)
            .ok_or_else(|| cache_miss("layer missing or changed"))?;
        source.copy(layer.length, image).await.map_err(cache_miss)
    }

    fn advertised(self) -> BTreeMap<String, u64> {
        self.0
            .into_iter()
            .take(MAX_ADVERTISED)
            .map(|(id, (length, _))| (id, length))
            .collect()
    }
}

pub(super) const CACHE_MISS: &str = "Image layer cache miss";

pub(super) fn cache_miss(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{CACHE_MISS}: {error}"))
}

fn reserve(total: &mut u64, length: u64) -> Result<(), String> {
    if length > tako_core::MAX_RELEASE_IMAGES_BYTES - *total {
        return Err("Retained images exceed the size limit".into());
    }
    *total += length;
    Ok(())
}

/// Inventory one local staging or retained release.
pub fn cached_layers(root: &Path) -> Result<BTreeMap<String, u64>, String> {
    Ok(Inventory::Local(root.to_owned()).load()?.advertised())
}

/// Inventory only the release-local links authorized by the caller. Never
/// enumerate or fall back to the global content-addressed store.
pub fn cached_layers_for_releases(roots: &[PathBuf]) -> Result<BTreeMap<String, u64>, String> {
    Ok(Cache::scan(roots, false)?.advertised())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn response_is_bounded_even_when_every_layer_is_unique() {
        let mut cache = Cache::default();
        for i in 0..=MAX_ADVERTISED {
            let source = Source::Blob {
                root: PathBuf::new(),
                image: String::new(),
                digest: String::new(),
            };
            cache.0.insert(
                format!("sha256:{i:064x}"),
                (tako_core::MAX_RELEASE_IMAGES_BYTES, source),
            );
        }
        let advertised = cache.advertised();
        assert_eq!(advertised.len(), MAX_ADVERTISED);
        assert!(serde_json::to_vec(&advertised).unwrap().len() < 700 * 1024);
    }

    #[tokio::test]
    async fn restore_rechecks_links_after_inventory_and_never_falls_back_to_shared_store() {
        let temp = tempfile::tempdir().unwrap();
        let release = temp.path().join("release");
        let images = release.join("images");
        let image = images.join("a".repeat(64));
        fs::create_dir(&release).unwrap();
        retained::private_dir(&images).unwrap();
        retained::private_dir(&image).unwrap();

        let bytes = b"compressed bytes";
        let hash = hex::encode(Sha256::digest(bytes));
        let shared = temp.path().join(&hash);
        let pin = image.join(&hash);
        fs::write(&shared, bytes).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o400)).unwrap();
        fs::hard_link(&shared, &pin).unwrap();

        let layer = Layer {
            id: format!("sha256:{}", "b".repeat(64)),
            length: bytes.len() as u64,
            offset: 512,
        };
        let mut cache = Cache::default();
        let source = Source::Blob {
            root: release.clone(),
            image: format!("sha256:{}", "a".repeat(64)),
            digest: format!("sha256:{hash}"),
        };
        cache.0.insert(layer.id.clone(), (layer.length, source));
        let mut dest = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let mut inventory = None;
        cache
            .restore(&mut inventory, &layer, &mut dest)
            .await
            .unwrap();

        // Cleanup removes a release link, while another release pins the blob.
        fs::remove_file(&pin).unwrap();
        let err = cache
            .restore(&mut inventory, &layer, &mut dest)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with(CACHE_MISS));
        // A sealed replacement of identical size must still match the hash.
        fs::write(&pin, vec![0; bytes.len()]).unwrap();
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o400)).unwrap();
        let err = cache
            .restore(&mut inventory, &layer, &mut dest)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("digest verification"));

        fs::remove_file(&pin).unwrap();
        fs::hard_link(&shared, &pin).unwrap();
        let moved = release.join("moved");
        fs::rename(&images, &moved).unwrap();
        symlink(&moved, &images).unwrap();
        let err = cache
            .restore(&mut inventory, &layer, &mut dest)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with(CACHE_MISS));
    }
}
