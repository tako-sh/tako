use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::builder::BuiltImage;
use crate::store::{
    MEDIA_DOCKER_TAR, MEDIA_DOCKER_TAR_GZIP, MEDIA_TAR, MEDIA_TAR_GZIP, MEDIA_TAR_ZSTD, sha256_hex,
};
use crate::{BuildError, Result};

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";

pub(crate) fn oci_layer_media_type(layer: &crate::store::Layer) -> &'static str {
    match layer.media_type.as_str() {
        MEDIA_TAR | MEDIA_DOCKER_TAR => MEDIA_TAR,
        MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP => MEDIA_TAR_GZIP,
        MEDIA_TAR_ZSTD => MEDIA_TAR_ZSTD,
        other if other.contains("zstd") => MEDIA_TAR_ZSTD,
        other if other.contains("gzip") => MEDIA_TAR_GZIP,
        _ => MEDIA_TAR,
    }
}

pub fn export_oci_layout(image: &BuiltImage, destination: &Path, tag: &str) -> Result<()> {
    let blobs = destination.join("blobs/sha256");
    fs::create_dir_all(&blobs)?;
    let config_hex = image.config_hex()?.to_string();
    fs::write(blobs.join(&config_hex), &image.config_bytes)?;
    let mut layer_descriptors = Vec::new();
    for layer in &image.layers {
        let path = image.store.blob_path(&layer.digest);
        let meta = fs::metadata(&path)
            .map_err(|e| BuildError::new(format!("read layer {}: {e}", layer.digest)))?;
        if !meta.is_file() || meta.len() != layer.size {
            return Err(BuildError::new(format!(
                "layer blob {} is missing or has the wrong size",
                layer.digest
            )));
        }
        let hex = layer
            .digest
            .strip_prefix("sha256:")
            .ok_or_else(|| BuildError::new("invalid layer digest"))?;
        let target = blobs.join(hex);
        if !target.is_file() || fs::metadata(&target)?.len() != layer.size {
            let _ = fs::remove_file(&target);
            fs::copy(&path, &target)?;
        }
        layer_descriptors.push(json!({
            "mediaType": oci_layer_media_type(layer),
            "digest": layer.digest,
            "size": layer.size,
        }));
    }
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST,
        "config": {
            "mediaType": OCI_CONFIG,
            "digest": image.config_id,
            "size": image.config_bytes.len(),
        },
        "layers": layer_descriptors,
    });
    let manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|e| BuildError::new(e.to_string()))?;
    let manifest_hex = sha256_hex(&manifest_bytes);
    fs::write(blobs.join(&manifest_hex), &manifest_bytes)?;
    fs::write(
        destination.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    let index = json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": OCI_MANIFEST,
            "digest": format!("sha256:{manifest_hex}"),
            "size": manifest_bytes.len(),
            "annotations": {
                "org.opencontainers.image.ref.name": tag,
                "io.containerd.image.name": tag,
            },
        }],
    });
    fs::write(
        destination.join("index.json"),
        serde_json::to_vec(&index).map_err(|e| BuildError::new(e.to_string()))?,
    )?;
    Ok(())
}

pub fn export_docker_archive(
    image: &BuiltImage,
    destination: &Path,
    repo_tags: &[String],
) -> Result<()> {
    write_bundle_tar(image, destination, repo_tags)
}

pub fn export_tako_bundle(image: &BuiltImage, staging_root: &Path) -> Result<PathBuf> {
    let images = staging_root.join("images");
    fs::create_dir_all(&images)?;
    let hex = image.config_hex()?.to_string();
    let destination = images.join(format!("{hex}.tar"));
    write_bundle_tar(image, &destination, &[])?;
    Ok(destination)
}

fn write_bundle_tar(image: &BuiltImage, destination: &Path, repo_tags: &[String]) -> Result<()> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    let writer = temp.as_file().try_clone()?;
    let mut builder = tar::Builder::new(writer);
    let layers: Vec<String> = (0..image.layers.len())
        .map(|index| format!("layers/{index}.tar"))
        .collect();
    let manifest_bytes = serde_json::to_vec(&json!([{
        "Config": "config.json",
        "RepoTags": repo_tags,
        "Layers": layers,
    }]))
    .map_err(|e| BuildError::new(e.to_string()))?;
    append_bytes(&mut builder, "manifest.json", &manifest_bytes)?;
    append_bytes(&mut builder, "config.json", &image.config_bytes)?;
    for (index, layer) in image.layers.iter().enumerate() {
        let path = image.store.blob_path(&layer.digest);
        let mut file = File::open(&path)
            .map_err(|e| BuildError::new(format!("open layer {}: {e}", layer.digest)))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != layer.size {
            return Err(BuildError::new(format!(
                "layer blob {} is missing or has the wrong size",
                layer.digest
            )));
        }
        let name = format!("layers/{index}.tar");
        append_reader(&mut builder, &name, layer.size, &mut file)?;
    }
    builder.finish()?;
    let file = builder.into_inner()?;
    file.sync_data()?;
    drop(file);
    temp.persist(destination).map_err(|e| {
        BuildError::new(format!(
            "write image archive {}: {}",
            destination.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn append_bytes<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    data: &[u8],
) -> Result<()> {
    let mut reader = Cursor::new(data);
    append_reader(builder, name, data.len() as u64, &mut reader)
}

fn append_reader<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    size: u64,
    reader: &mut impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    builder
        .append_data(&mut header, name, reader)
        .map_err(|e| BuildError::new(format!("write archive member {name}: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use serde_json::Value;

    fn fake_image(dir: &tempfile::TempDir) -> BuiltImage {
        let store = Store::new(dir.path().join("store")).unwrap();
        let raw = dir.path().join("layer.tar");
        fs::write(&raw, b"0123456789".repeat(100)).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&fs::read(&raw).unwrap()));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        let config = json!({
            "architecture": "arm64",
            "os": "linux",
            "config": {"Cmd": ["/bin/sh"]},
            "rootfs": {"type": "layers", "diff_ids": [diff_id]},
        });
        let config_bytes = serde_json::to_vec(&config).unwrap();
        BuiltImage {
            store,
            config_id: format!("sha256:{}", sha256_hex(&config_bytes)),
            config,
            config_bytes,
            layers: vec![layer],
            platform: crate::Platform::parse("linux/arm64").unwrap(),
        }
    }

    #[test]
    fn writes_oci_layout_and_bundle_archives() {
        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let layout = dir.path().join("layout");
        export_oci_layout(&image, &layout, "example/app:test").unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(layout.join("index.json")).unwrap()).unwrap();
        let manifest_hex = index["manifests"][0]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        assert!(layout.join("blobs/sha256").join(manifest_hex).is_file());
        assert_eq!(
            index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
            "example/app:test"
        );

        let staging = dir.path().join("staging");
        let bundle = export_tako_bundle(&image, &staging).unwrap();
        assert!(bundle.ends_with(format!("{}.tar", image.config_hex().unwrap())));
        let mut archive = tar::Archive::new(File::open(&bundle).unwrap());
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["manifest.json", "config.json", "layers/0.tar"]);

        let docker = dir.path().join("docker.tar");
        export_docker_archive(&image, &docker, &["example/app:test".into()]).unwrap();
        let mut archive = tar::Archive::new(File::open(&docker).unwrap());
        let manifest = archive.entries().unwrap().next().unwrap().unwrap();
        let value: Value = serde_json::from_reader(manifest).unwrap();
        assert_eq!(value[0]["RepoTags"][0], "example/app:test");
        assert_eq!(value[0]["Layers"][0], "layers/0.tar");
    }
}
