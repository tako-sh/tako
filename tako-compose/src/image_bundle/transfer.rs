//! Image-only release transport. A big-endian u32 length and bounded JSON
//! control record precede one canonical image per distinct config ID in sorted
//! order. There is no file list, client-selected image path or extraction step.
use super::{MAX_IMAGE_BYTES, open_archive, validate_image_id, verify_bundle};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tako_core::compose::ComposeConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const MAX_CONTROL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_IMAGES: usize = 128;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    manifest: Manifest,
    compose: Option<Value>,
    sizes: Vec<u64>,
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
            || tako_core::split_deployment_app_id(app)
                != Some((self.app_name.as_str(), self.environment.as_str()))
            || self.version != version
            || self.settings.keys().any(|name| {
                !matches!(
                    name.as_str(),
                    "hook"
                        | "workers"
                        | "server_workers"
                        | "public_dir"
                        | "workflow_retention_ms"
                        | "idle_timeout"
                        | "env_vars"
                        | "images"
                        | "commit_message"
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

    fn check_size(&self, header_len: u64) -> Result<u64, String> {
        let mut size = 4 + header_len;
        for bytes in &self.sizes {
            if *bytes == 0 || *bytes > tako_core::MAX_RELEASE_IMAGES_BYTES - size {
                return Err("Invalid image size or release exceeds the image upload limit".into());
            }
            size += bytes;
        }
        Ok(size)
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

/// The exact header and open file handles used for signing and sending.
pub struct Upload {
    pub header: Vec<u8>,
    pub images: Vec<File>,
    pub size: u64,
}

impl Upload {
    /// Sign the exact bytes that will be streamed from the same descriptors.
    pub fn sha256(&mut self) -> io::Result<String> {
        use sha2::{Digest, Sha256};
        use std::io::Seek;

        let mut digest = Sha256::new();
        digest.update(&self.header);
        let mut remaining = self.size - self.header.len() as u64;
        let mut buf = vec![0; 128 * 1024];
        for file in &mut self.images {
            loop {
                let read = file.read(&mut buf)?;
                if read == 0 {
                    break;
                }
                remaining = remaining
                    .checked_sub(read as u64)
                    .ok_or_else(|| io::Error::other("Image grew during upload preparation"))?;
                digest.update(&buf[..read]);
            }
            file.rewind()?;
        }
        if remaining != 0 {
            return Err(io::Error::other(
                "Image truncated during upload preparation",
            ));
        }
        Ok(hex::encode(digest.finalize()))
    }
}

pub fn prepare(root: &Path, app: &str, version: &str) -> Result<Upload, String> {
    let manifest: Manifest = read_metadata(root, &root.join("app.json"))?;
    manifest.check(app, version)?;
    let compose = manifest
        .compose
        .as_ref()
        .map(|cfg| read_metadata(root, &root.join("app").join(&cfg.file)))
        .transpose()?;
    let mut control = Control {
        manifest,
        compose,
        sizes: Vec::new(),
    };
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
        control
            .sizes
            .push(file.metadata().map_err(|e| e.to_string())?.len());
        images.push(file);
    }
    let bytes = serde_json::to_vec(&control).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_CONTROL_BYTES {
        return Err("Image control record too large".into());
    }
    let size = control.check_size(bytes.len() as u64)?;
    let mut header = (bytes.len() as u32).to_be_bytes().to_vec();
    header.extend(bytes);
    Ok(Upload {
        header,
        images,
        size,
    })
}

/// Private incoming images still require digest, platform and layer checks.
pub struct PendingImages(BTreeSet<String>);

impl PendingImages {
    pub fn verify(self, root: &Path, cancel: &std::sync::atomic::AtomicBool) -> Result<(), String> {
        let platform = super::host_platform()?;
        let mut remaining = MAX_IMAGE_BYTES;
        for id in self.0 {
            let file = open_archive(&image_path(root, &id)?)?;
            remaining = verify_bundle(&file, &id, platform, remaining, Some(cancel))?;
        }
        Ok(())
    }
}

/// Stream into a new, private directory. Registry references consume no payload.
/// Reading to EOF also drives the transport's final authenticated digest check.
pub async fn receive(
    mut reader: impl AsyncRead + Unpin,
    staging: &tempfile::TempDir,
    app: &str,
    version: &str,
    size: u64,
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
        || control.check_size(length.into()).map_err(invalid)? != size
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
    for (id, len) in ids.iter().zip(control.sizes) {
        let mut image = tokio::fs::File::create_new(image_path(root, id).map_err(invalid)?).await?;
        if tokio::io::copy(&mut (&mut reader).take(len), &mut image).await? != len {
            return Err(invalid("Truncated image".into()));
        }
        image.flush().await?;
    }
    if reader.read(&mut [0]).await? != 0 {
        return Err(invalid("Unexpected data after images".into()));
    }
    Ok(PendingImages(ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    fn image(dir: &Path, layer: &[u8]) -> String {
        let arch = super::super::host_platform()
            .unwrap()
            .strip_prefix("linux/")
            .unwrap();
        let config = serde_json::to_vec(&json!({
            "os": "linux", "architecture": arch,
            "rootfs": {"type":"layers","diff_ids":[format!("sha256:{}", hex::encode(Sha256::digest(layer)))]}
        })).unwrap();
        let digest = hex::encode(Sha256::digest(&config));
        let manifest = serde_json::to_vec(&[super::super::manifest_for_layers(1)]).unwrap();
        fs::create_dir_all(dir.join("images")).unwrap();
        let file = File::create(dir.join(format!("images/{digest}.tar"))).unwrap();
        let mut builder = tar::Builder::new(&file);
        for (name, data) in [
            ("manifest.json", manifest.as_slice()),
            ("config.json", config.as_slice()),
            ("layers/0.tar", layer),
        ] {
            super::super::append(&mut builder, Path::new(name), data.len() as u64, data).unwrap();
        }
        builder.finish().unwrap();
        digest
    }

    fn payload(mut upload: Upload) -> Vec<u8> {
        let expected = upload.sha256().unwrap();
        let mut data = upload.header;
        for mut image in upload.images {
            image.read_to_end(&mut data).unwrap();
        }
        assert_eq!(data.len() as u64, upload.size);
        assert_eq!(expected, hex::encode(Sha256::digest(&data)));
        data
    }

    async fn receive_payload(dir: &TempDir, data: &[u8]) -> Result<(), String> {
        let images = receive(data, dir, "demo/prod", "v1", data.len() as u64)
            .await
            .map_err(|e| e.to_string())?;
        images.verify(dir.path(), &AtomicBool::new(false))
    }

    fn manifest() -> Value {
        json!({"protocol_version":0, "release_kind":"container", "app_name":"demo", "environment":"prod",
            "version":"v1", "idle_timeout":300, "container_image":"registry.example/demo:latest"})
    }

    #[tokio::test]
    async fn compose_roundtrip_only_sends_referenced_distinct_images_and_runtime_model() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        let a = image(root, b"service A");
        let b = image(root, b"service B");
        let unused = image(root, b"unrelated image");
        let mut descriptor = manifest();
        descriptor
            .as_object_mut()
            .unwrap()
            .remove("container_image");
        descriptor["release_kind"] = json!("compose");
        descriptor["app_dir"] = json!("app");
        descriptor["compose"] = json!({"file":"etc/services.yaml"});
        fs::write(root.join("app.json"), descriptor.to_string()).unwrap();
        fs::create_dir_all(root.join("app/etc")).unwrap();
        fs::write(root.join("app/.env"), b"must not be uploaded").unwrap();
        let model = json!({"services":{
            "one": {"image": format!("tako-bundle/{b}:release")},
            "two": {"image": format!("tako-bundle/{a}:release")},
            "three": {"image": format!("tako-bundle/{b}:release")},
            "four": {"image": "registry.example/remote:1"}
        }});
        fs::write(root.join("app/etc/services.yaml"), model.to_string()).unwrap();
        let upload = prepare(root, "demo/prod", "v1").unwrap();
        assert_eq!(upload.images.len(), 2);
        let data = payload(upload);
        let dest = tempfile::tempdir().unwrap();
        receive_payload(&dest, &data).await.unwrap();
        for digest in [a, b] {
            let name = format!("images/{digest}.tar");
            assert_eq!(
                fs::read(root.join(&name)).unwrap(),
                fs::read(dest.path().join(name)).unwrap()
            );
        }
        assert_eq!(
            fs::read_to_string(dest.path().join("app/etc/services.yaml")).unwrap(),
            model.to_string()
        );
        assert!(!dest.path().join(format!("images/{unused}.tar")).exists());
        assert!(!dest.path().join("app/.env").exists());
    }

    #[tokio::test]
    async fn images_must_match_config_layers_and_exact_framing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let digest = image(root, b"secret-layer-test");
        let mut contract = manifest();
        contract.as_object_mut().unwrap().remove("container_image");
        contract["container_image_id"] = json!(format!("sha256:{digest}"));
        fs::write(root.join("app.json"), contract.to_string()).unwrap();
        let mut data = payload(prepare(root, "demo/prod", "v1").unwrap());
        receive_payload(&tempfile::tempdir().unwrap(), &data)
            .await
            .unwrap();
        let at = data
            .windows(17)
            .position(|w| w == b"secret-layer-test")
            .unwrap();
        data[at] ^= 1;
        let err = receive_payload(&tempfile::tempdir().unwrap(), &data)
            .await
            .unwrap_err();
        assert!(err.contains("digest verification"), "{err}");
        data[at] ^= 1;
        data.push(0);
        assert!(
            receive_payload(&tempfile::tempdir().unwrap(), &data)
                .await
                .is_err()
        );
        data.truncate(data.len() - 2);
        assert!(
            receive_payload(&tempfile::tempdir().unwrap(), &data)
                .await
                .is_err()
        );
        // Even correctly signed and framed excess data inside a tar is invalid.
        let path = root.join(format!("images/{digest}.tar"));
        let mut tar = fs::read(&path).unwrap();
        tar.extend([0; 512]);
        fs::write(path, tar).unwrap();
        let data = payload(prepare(root, "demo/prod", "v1").unwrap());
        assert!(
            receive_payload(&tempfile::tempdir().unwrap(), &data)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_legacy_uploads_unreferenced_files_wrong_destinations_and_server_builds() {
        let valid = json!({"manifest":manifest(),"compose":null,"sizes":[]});
        for (pointer, bad) in [
            ("/manifest/release_kind", json!("native")),
            ("/manifest/environment", json!("dev")),
            ("/manifest/version", json!("v2")),
            ("/manifest/protocol_version", json!(1)),
            ("/manifest/container_image", json!("")),
            ("/sizes", json!([123])),
        ] {
            let mut control = valid.clone();
            *control.pointer_mut(pointer).unwrap() = bad;
            assert_rejected(control).await;
        }
        let mut control = valid.clone();
        control["manifest"]["app_dir"] = json!("../traversal");
        assert_rejected(control).await;
        let mut control = valid.clone();
        control["manifest"]["native"] = json!({"run":["/bin/app"]});
        assert_rejected(control).await;
        let mut control = valid.clone();
        control["files"] = json!({"name":"hello.txt","size":5});
        assert_rejected(control).await;
        let mut control = valid;
        control["manifest"]
            .as_object_mut()
            .unwrap()
            .remove("container_image");
        control["manifest"]["release_kind"] = json!("compose");
        control["manifest"]["app_dir"] = json!("app");
        control["manifest"]["compose"] = json!({"file":"compose.yaml"});
        control["compose"] = json!({"services":{"api":{"build":".","image":"api"}}});
        assert_rejected(control.clone()).await;
        control["manifest"]["compose"]["file"] = json!("../../outside");
        control["compose"] = json!({"services":{"api":{"image":"api"}}});
        assert_rejected(control).await;
        for data in [&b"\x28\xb5\x2f\xfdold archive"[..], b"\x7fELF", &[0xff; 8]] {
            assert!(
                receive_payload(&tempfile::tempdir().unwrap(), data)
                    .await
                    .is_err()
            );
        }
    }

    async fn assert_rejected(control: Value) {
        let bytes = serde_json::to_vec(&control).unwrap();
        let mut data = (bytes.len() as u32).to_be_bytes().to_vec();
        data.extend(bytes);
        assert!(
            receive_payload(&tempfile::tempdir().unwrap(), &data)
                .await
                .is_err(),
            "{control}"
        );
    }
}
