//! Image-only release transport. A big-endian u32 length and bounded JSON
//! control record precede the non-cached ranges of each distinct image, in
//! config ID order. Only complete, checked layer members can be omitted.
pub(crate) mod layers;
mod sender;

use super::{MAX_IMAGE_BYTES, open_archive, validate_image_id, verify_bundle};
pub use layers::{cached_layers, cached_layers_for_releases};

use layers::{Cache, Inventory, Layer, cache_miss};
pub use sender::{Upload, UploadImage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tako_core::compose::ComposeConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub const MAX_CONTROL_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_IMAGES: usize = 128;

/// A client can retry once without the retained layer inventory.
pub fn is_cache_miss(message: &str) -> bool {
    message.starts_with(layers::CACHE_MISS)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    manifest: Manifest,
    compose: Option<Value>,
    sizes: Vec<u64>,
    omitted: Vec<Vec<Layer>>,
}

// Only these fields affect framing. The server validates the remaining app
// settings using its release manifest before publishing the staged images.
#[derive(Serialize, Deserialize)]
struct Manifest {
    protocol_version: u32,
    release_kind: String,
    app_name: String,
    environment: String,
    version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    app_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_image_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compose: Option<ComposeConfig>,
    #[serde(flatten)]
    settings: BTreeMap<String, Value>,
}

impl Manifest {
    fn check(&self, app: &str, version: &str) -> Result<(), String> {
        if self.protocol_version != tako_core::PROTOCOL_VERSION
            || tako_core::split_project_deployment_id(app)
                != Some((self.app_name.as_str(), self.environment.as_str()))
            || self.version != version
            || self.settings.keys().any(|name| {
                !matches!(
                    name.as_str(),
                    "hook"
                        | "install"
                        | "workers"
                        | "server_workers"
                        | "public_dir"
                        | "workflow_retention_ms"
                        | "idle_timeout"
                        | "env_vars"
                        | "images"
                        | "commit_message"
                        | "git_commit"
                        | "description"
                        | "git_dirty"
                        | "container_options"
                        | "sdk"
                )
            })
        {
            return Err("Image manifest does not match the release destination or protocol".into());
        }
        match (
            &*self.release_kind,
            &*self.app_dir,
            &self.compose,
            &self.container_image_id,
            &self.container_image,
        ) {
            ("container", "", None, Some(id), None) => {
                validate_image_id(id)?;
            }
            ("container", "", None, None, Some(reference)) => {
                tako_core::container::validate_registry_image(reference)?;
            }
            ("compose", "app", Some(config), None, None) => config.validate()?,
            _ => {
                return Err(
                    "Expected a single container image or an image-only Compose release".into(),
                );
            }
        }
        Ok(())
    }
}

impl Control {
    fn image_ids(&self, root: &Path) -> Result<BTreeSet<String>, String> {
        let mut ids = BTreeSet::new();
        match (&self.manifest.compose, &self.compose) {
            (None, None) => ids.extend(self.manifest.container_image_id.clone()),
            (Some(config), Some(model)) => {
                crate::validation::validate_source(model, &root.join("app"), None)?;
                if crate::config::service_configs(model)? != config.services {
                    return Err("Compose x-tako settings differ from the release".into());
                }
                crate::validation::validate_tako_services(model, config)?;
                let services = model["services"]
                    .as_object()
                    .filter(|s| !s.is_empty())
                    .ok_or("Compose release requires services")?;
                for service in services.values() {
                    let image = service["image"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("Compose release requires images for all services")?;
                    ids.extend(crate::bundled_image_id(image)?);
                }
            }
            _ => return Err("Compose metadata and model disagree".into()),
        }
        if ids.len() > MAX_IMAGES {
            return Err("Too many images in this release".into());
        }
        Ok(ids)
    }

    fn sizes(&self, header_len: u64) -> Result<(u64, u64), String> {
        if self.omitted.len() != self.sizes.len() {
            return Err("Invalid image layer list".into());
        }
        // Count every archive before subtracting shared or retained layers.
        // Staging needs room for the entire reconstructed release.
        let expanded = self.sizes.iter().try_fold(4 + header_len, |total, size| {
            total.checked_add(*size).ok_or("Invalid image release size")
        })?;
        let limit = tako_core::MAX_RELEASE_IMAGES_BYTES;
        if expanded > limit {
            return Err(format!(
                "Reconstructed image release is {expanded} bytes. The limit is {} MiB ({limit} bytes), including cached layers. Reduce the final image contents or use registry references for prebuilt services.",
                limit / (1024 * 1024)
            ));
        }
        let mut saved = 0;
        for (&size, omitted) in self.sizes.iter().zip(&self.omitted) {
            if size == 0 {
                return Err("Invalid image size".into());
            }
            if omitted.len() > super::MAX_IMAGE_LAYERS {
                return Err("Too many omitted image layers".into());
            }
            // Even adjacent members have an intervening tar header. The actual
            // boundaries and identities are rechecked after reconstruction.
            let mut previous_end = 0;
            for layer in omitted {
                validate_image_id(&layer.id)?;
                if layer.length < 4
                    || layer.offset < previous_end + 512
                    || !layer.offset.is_multiple_of(512)
                    || layer.offset > size
                    || layer.length > (size - layer.offset).saturating_sub(1024)
                {
                    return Err("Invalid image layer offset or length".into());
                }
                previous_end = layer.offset + layer.length;
                saved += layer.length;
            }
        }
        Ok((expanded - saved, expanded))
    }
}

fn image_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    Ok(root
        .join("images")
        .join(format!("{}.tar", validate_image_id(id)?)))
}

fn read_metadata<T: serde::de::DeserializeOwned>(root: &Path, path: &Path) -> Result<T, String> {
    let mut file = open_archive(path)?;
    if !path
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(root.canonicalize().map_err(|e| e.to_string())?)
    {
        return Err("Release metadata escapes the staging directory".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_CONTROL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_CONTROL_BYTES {
        return Err("Image control record too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("Invalid release metadata: {e}"))
}

fn read_control(root: &Path, app: &str, version: &str) -> Result<Control, String> {
    let manifest: Manifest = read_metadata(root, &root.join("app.json"))?;
    manifest.check(app, version)?;
    let compose = manifest
        .compose
        .as_ref()
        .map(|cfg| read_metadata(root, &root.join("app").join(&cfg.file)))
        .transpose()?;
    Ok(Control {
        manifest,
        compose,
        sizes: Vec::new(),
        omitted: Vec::new(),
    })
}

pub(super) fn archive_image_ids(
    root: &Path,
    app: &str,
    version: &str,
) -> Result<BTreeSet<String>, String> {
    read_control(root, app, version)?.image_ids(root)
}

pub fn prepare(root: &Path, app: &str, version: &str) -> Result<Upload, String> {
    prepare_with_cache(root, app, version, &BTreeMap::new())
}

pub fn prepare_with_cache(
    root: &Path,
    app: &str,
    version: &str,
    cached: &BTreeMap<String, u64>,
) -> Result<Upload, String> {
    let mut available = cached.clone();
    let mut control = read_control(root, app, version)?;
    let mut images = Vec::new();
    let ids = control.image_ids(root)?;
    if !ids.is_empty()
        && !root
            .join("images")
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
    {
        return Err("Missing or unsafe image staging directory".into());
    }
    for id in ids {
        let file = open_archive(&image_path(root, &id)?)?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let layers = layers::index(&file, &id)?;
        let mut omitted = Vec::new();
        for layer in &layers {
            if available.get(&layer.id) == Some(&layer.length) {
                omitted.push(layer.clone());
            }
        }
        // An image becomes a layer source only after it has been fully written.
        available.extend(layers.into_iter().map(|layer| (layer.id, layer.length)));
        control.sizes.push(size);
        images.push(UploadImage::new(file, size, &omitted));
        control.omitted.push(omitted);
    }
    let bytes = serde_json::to_vec(&control).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_CONTROL_BYTES {
        return Err("Image control record too large".into());
    }
    let (size, expanded_size) = control.sizes(bytes.len() as u64)?;
    let mut header = (bytes.len() as u32).to_be_bytes().to_vec();
    header.extend(bytes);
    Ok(Upload {
        header,
        images,
        size,
        expanded_size,
    })
}

/// Private incoming images still require digest, platform and layer checks.
pub struct PendingImages {
    ids: BTreeSet<String>,
    reused: BTreeSet<String>,
}

impl PendingImages {
    pub fn verify(self, root: &Path, cancel: &std::sync::atomic::AtomicBool) -> Result<(), String> {
        let platform = super::host_platform()?;
        let mut remaining = MAX_IMAGE_BYTES;
        for id in self.ids {
            let file = open_archive(&image_path(root, &id)?)?;
            remaining =
                verify_bundle(&file, &id, platform, remaining, Some(cancel)).map_err(|e| {
                    if self.reused.contains(&id)
                        && !cancel.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        cache_miss(e).to_string()
                    } else {
                        e
                    }
                })?;
        }
        Ok(())
    }
}

/// Receive against a single staging source, including a local raw image archive.
pub async fn receive(
    reader: impl AsyncRead + Unpin,
    staging: &tempfile::TempDir,
    app: &str,
    version: &str,
    size: u64,
    cached_root: Option<&Path>,
    expanded_size: u64,
) -> io::Result<PendingImages> {
    receive_inner(
        reader,
        staging,
        app,
        version,
        size,
        cached_root.map(|path| Inventory::Local(path.to_owned())),
        expanded_size,
    )
    .await
}

/// Only the caller's authorized, retained releases can supply omitted layers.
/// Their order sets preference, normally with the active release first.
pub async fn receive_from_releases(
    reader: impl AsyncRead + Unpin,
    staging: &tempfile::TempDir,
    app: &str,
    version: &str,
    size: u64,
    roots: &[PathBuf],
    store: super::retained::Store,
    expanded_size: u64,
) -> io::Result<PendingImages> {
    receive_inner(
        reader,
        staging,
        app,
        version,
        size,
        Some(Inventory::Retained(roots.to_vec(), store)),
        expanded_size,
    )
    .await
}

/// Stream into a new, private directory. Registry references consume no payload.
/// Reading to EOF also drives the transport's final authenticated digest check.
async fn receive_inner(
    mut reader: impl AsyncRead + Unpin,
    staging: &tempfile::TempDir,
    app: &str,
    version: &str,
    size: u64,
    inventory: Option<Inventory>,
    expanded_size: u64,
) -> io::Result<PendingImages> {
    let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let root = staging.path();
    let length = reader.read_u32().await?;
    if u64::from(length) > MAX_CONTROL_BYTES || u64::from(length) + 4 > size {
        return Err(invalid("Invalid image control length".into()));
    }
    let mut bytes = vec![0; length as usize];
    reader.read_exact(&mut bytes).await?;
    let control: Control =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid image metadata".into()))?;
    control.manifest.check(app, version).map_err(invalid)?;
    let ids = control.image_ids(root).map_err(invalid)?;
    if control.sizes.len() != ids.len()
        || control.sizes(length.into()).map_err(invalid)? != (size, expanded_size)
    {
        return Err(invalid(
            "Image count or length does not match release".into(),
        ));
    }
    tokio::fs::write(
        root.join("app.json"),
        serde_json::to_vec(&control.manifest)?,
    )
    .await?;
    if let (Some(config), Some(model)) = (&control.manifest.compose, control.compose) {
        let path = root.join("app").join(&config.file);
        tokio::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| invalid("Invalid Compose path".into()))?,
        )
        .await?;
        tokio::fs::write(path, serde_json::to_vec(&model)?).await?;
    }
    if !ids.is_empty() {
        tokio::fs::create_dir(root.join("images")).await?;
    }
    let mut body = (&mut reader).take(size - u64::from(length) - 4);
    let result = receive_images(
        &mut body,
        root,
        ids,
        control.sizes,
        control.omitted,
        inventory,
    )
    .await;
    if let Err(error) = &result {
        if !is_cache_miss(&error.to_string()) {
            return result;
        }
        // A retryable miss can happen before a large upload finishes. Drain
        // only the signed length, then drive the transport's digest check.
        tokio::io::copy(&mut body, &mut tokio::io::sink()).await?;
    }
    if body.limit() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Truncated image",
        ));
    }
    if reader.read(&mut [0]).await? != 0 {
        return Err(invalid("Unexpected data after images".into()));
    }
    result
}

async fn receive_images(
    reader: &mut (impl AsyncRead + Unpin),
    root: &Path,
    ids: BTreeSet<String>,
    sizes: Vec<u64>,
    omitted: Vec<Vec<Layer>>,
    mut inventory: Option<Inventory>,
) -> io::Result<PendingImages> {
    let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let differential = omitted.iter().any(|layers| !layers.is_empty());
    let mut cache = Cache::default();
    let mut reused = BTreeSet::new();
    for ((id, len), omitted) in ids.iter().zip(sizes).zip(omitted) {
        let mut image = tokio::fs::File::create_new(image_path(root, id).map_err(invalid)?).await?;
        let mut at = 0;
        for layer in &omitted {
            copy_range(reader, &mut image, layer.offset - at).await?;
            cache.restore(&mut inventory, layer, &mut image).await?;
            at = layer.offset + layer.length;
        }
        copy_range(reader, &mut image, len - at).await?;
        image.flush().await?;
        if differential {
            let restored = !omitted.is_empty();
            let indexed = cache.remember(root, id, omitted).await;
            if restored {
                indexed.map_err(cache_miss)?;
                reused.insert(id.clone());
            } else {
                indexed?;
            }
        }
    }
    Ok(PendingImages { ids, reused })
}

async fn copy_range(
    reader: &mut (impl AsyncRead + Unpin),
    image: &mut tokio::fs::File,
    len: u64,
) -> io::Result<()> {
    if tokio::io::copy(&mut reader.take(len), image).await? != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Truncated image",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
