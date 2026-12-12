//! Layers are indexed in place. Only canonical zstd members of image archives
//! qualify for reuse, and the receiving side always verifies the restored image.
use super::{MAX_IMAGES, image_path};
use crate::image_bundle::{
    ImageConfig, MAX_IMAGE_LAYERS, archive_members, manifest_for_layers, metadata, open_archive,
    validate_image_id,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Layer {
    pub id: String,
    pub offset: u64,
    pub length: u64,
}

pub(super) fn index(file: &File, id: &str) -> Result<Vec<Layer>, String> {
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
        let mut magic = [0; 4];
        if length >= 4 {
            file.read_exact_at(&mut magic, offset)
                .map_err(|e| e.to_string())?;
            if magic == [0x28, 0xb5, 0x2f, 0xfd] {
                layers.push(Layer { id, offset, length });
            }
        }
    }
    layers.sort_unstable_by_key(|layer| layer.offset);
    Ok(layers)
}

struct Source {
    file: Arc<File>,
    offset: u64,
    length: u64,
}

#[derive(Default)]
pub(super) struct Cache(BTreeMap<String, Source>);

impl Cache {
    fn add(&mut self, file: File, layers: Vec<Layer>) {
        let file = Arc::new(file);
        for layer in layers {
            self.0.insert(
                layer.id,
                Source {
                    file: file.clone(),
                    offset: layer.offset,
                    length: layer.length,
                },
            );
        }
    }

    fn retained(root: &Path) -> Result<Self, String> {
        let dir = root.join("images");
        match dir.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Ok(metadata) if metadata.is_dir() => (),
            _ => return Err("Invalid retained image directory".into()),
        }
        let mut cache = Self::default();
        let mut total = 0;
        for (i, entry) in dir.read_dir().map_err(|e| e.to_string())?.enumerate() {
            if i >= MAX_IMAGES {
                return Err("Too many retained images".into());
            }
            let name = entry.map_err(|e| e.to_string())?.file_name();
            let digest = name
                .to_str()
                .and_then(|s| s.strip_suffix(".tar"))
                .ok_or("Invalid image name")?;
            let id = format!("sha256:{digest}");
            let file = open_archive(&image_path(root, &id)?)?;
            let len = file.metadata().map_err(|e| e.to_string())?.len();
            if len > tako_core::MAX_RELEASE_IMAGES_BYTES - total {
                return Err("Retained images exceed the size limit".into());
            }
            total += len;
            let layers = index(&file, &id)?;
            cache.add(file, layers);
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
        retained: &mut Option<&Path>,
        layer: &Layer,
        image: &mut tokio::fs::File,
    ) -> io::Result<()> {
        // Repeated layers within an upload do not depend on retained state.
        // A full retry therefore succeeds even if the active archive is broken.
        if !self.0.contains_key(&layer.id)
            && let Some(root) = retained.take()
        {
            let root = root.to_path_buf();
            let mut cache = tokio::task::spawn_blocking(move || Self::retained(&root))
                .await?
                .map_err(cache_miss)?;
            cache.0.append(&mut self.0);
            *self = cache;
        }
        let source = self
            .0
            .get(&layer.id)
            .filter(|source| source.length == layer.length)
            .ok_or_else(|| cache_miss("layer missing or changed"))?;
        let mut file = tokio::fs::File::from_std(source.file.try_clone().map_err(cache_miss)?);
        file.seek(SeekFrom::Start(source.offset))
            .await
            .map_err(cache_miss)?;
        let copied = tokio::io::copy(&mut file.take(layer.length), image)
            .await
            .map_err(cache_miss)?;
        if copied != layer.length {
            return Err(cache_miss("truncated layer"));
        }
        Ok(())
    }
}

pub(super) const CACHE_MISS: &str = "Image layer cache miss";

pub(super) fn cache_miss(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{CACHE_MISS}: {error}"))
}

/// Advertise only layer identities and compressed lengths. The retained image
/// archives are the cache and never need separate extracted layer files.
pub fn cached_layers(root: &Path) -> Result<BTreeMap<String, u64>, String> {
    Ok(Cache::retained(root)?
        .0
        .into_iter()
        .map(|(id, source)| (id, source.length))
        .collect())
}
