//! A missed pin could make registry rollback impossible. Never publish a
//! partial inventory due to permissions, malformed records or read errors.
use crate::app_command::{ReleaseKind, load_release_manifest};
use crate::release::{validate_app_name, validate_release_version};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tako_compose::image_bundle::{transfer, validate_image_id};

fn directories(root: &Path) -> Result<Vec<PathBuf>, String> {
    match root.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        _ => {
            return Err(format!(
                "Invalid release inventory directory {}",
                root.display()
            ));
        }
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        if ty.is_symlink() {
            return Err("Unexpected symlink in release inventory".into());
        }
        if ty.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Invalid release inventory name".into())
}

pub(super) struct Pins {
    pub images: Vec<String>,
    pub installs: Vec<String>,
}

pub(super) fn pins(data: &Path) -> Result<Pins, String> {
    let mut installs = Vec::new();
    let mut pins = BTreeSet::new();
    for app in directories(&data.join("apps"))? {
        for environment in directories(&app)? {
            let app_name = name(&app)?;
            let env = name(&environment)?;
            let deployment = format!("{app_name}/{env}");
            validate_app_name(&deployment)?;
            // Discover Compose preparations even for a deployment without a
            // current release. Each record stays live until it is removed.
            pins.extend(tako_compose::retained_image_aliases(
                &environment.join("data/app"),
            )?);
            for tree in ["archives", "releases"] {
                for root in directories(&environment.join(tree))? {
                    let version = name(&root)?;
                    if [".upload-", ".extract-", ".remove-"]
                        .iter()
                        .any(|p| version.starts_with(p))
                    {
                        continue;
                    }
                    validate_release_version(version)?;
                    let meta = root
                        .join("app.json")
                        .symlink_metadata()
                        .map_err(|e| e.to_string())?;
                    if !meta.is_file() || meta.len() > transfer::MAX_CONTROL_BYTES {
                        return Err("Invalid retained release metadata".into());
                    }
                    let manifest = load_release_manifest(&root)?;
                    if manifest.app_name != app_name
                        || manifest.environment != env
                        || manifest.version != version
                    {
                        return Err("Retained image release identity mismatch".into());
                    }
                    if manifest.release_kind == ReleaseKind::Container {
                        pins.insert(crate::container_runtime::release_image(&manifest)?);
                        // Historical archives pin image inputs only. Compaction
                        // drops the expanded tree after the last task drains.
                        if tree == "releases"
                            && let Some(key) = crate::container_runtime::install::read_key(&root)?
                        {
                            installs.push(key);
                        }
                    }
                }
            }
        }
    }
    Ok(Pins {
        images: pins.into_iter().collect(),
        installs,
    })
}

// Every stored blob has a single canonical digest name. Its hard links in
// per-release archives are pins and must not be charged once per release.
pub(super) fn stored_bytes(store: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let name = entry.file_name();
        if validate_image_id(&format!("sha256:{}", name.to_string_lossy())).is_err() {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.is_file() {
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn release(data: &Path, tree: &str, version: &str, registry: bool) -> PathBuf {
        let root = data.join("apps/demo/production").join(tree).join(version);
        fs::create_dir_all(&root).unwrap();
        let mut manifest = serde_json::json!({
            "protocol_version":tako_core::PROTOCOL_VERSION,
            "release_kind":"container","app_name":"demo","environment":"production",
            "version":version,"idle_timeout":300
        });
        if registry {
            manifest["container_image"] = serde_json::json!("docker.io/library/busybox:latest");
        } else {
            manifest["container_image_id"] =
                serde_json::json!(format!("sha256:{}", "a".repeat(64)));
        }
        fs::write(root.join("app.json"), manifest.to_string()).unwrap();
        root
    }

    #[test]
    fn protects_history_pending_and_extracted_images_and_refuses_partial_inventory() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path();
        let old = release(root, "archives", "old", true);
        let pending = release(root, "archives", "next", true);
        fs::write(pending.join("pending"), []).unwrap();
        let expanded = release(root, "releases", "active", false);
        let key = "e".repeat(64);
        let marker = crate::container_runtime::install::MARKER;
        fs::write(expanded.join(marker), &key).unwrap();
        fs::write(old.join(marker), "f".repeat(64)).unwrap();
        assert_eq!(pins(root).unwrap().installs, [key]);
        fs::remove_file(expanded.join(marker)).unwrap();
        assert!(pins(root).unwrap().installs.is_empty());
        release(root, "archives", "active", false);
        let ids = pins(root).unwrap().images;
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&format!("sha256:{}", "a".repeat(64))));
        for archive in [old, pending.clone()] {
            let manifest = load_release_manifest(&archive).unwrap();
            assert!(ids.contains(&crate::container_runtime::release_image(&manifest).unwrap()));
        }
        fs::write(pending.join("app.json"), "{}").unwrap();
        assert!(pins(root).is_err());
        fs::remove_file(pending.join("app.json")).unwrap();
        symlink("../../active/app.json", pending.join("app.json")).unwrap();
        assert!(pins(root).is_err());
    }

    #[test]
    fn counts_shared_blob_storage_once() {
        let data = tempfile::tempdir().unwrap();
        let store = data.path().join("image-store");
        fs::create_dir(&store).unwrap();
        let file = store.join("a".repeat(64));
        fs::write(&file, vec![42; 8192]).unwrap();
        for name in ["one", "two"] {
            fs::hard_link(&file, data.path().join(name)).unwrap();
        }
        assert_eq!(
            stored_bytes(&store).unwrap(),
            fs::metadata(file).unwrap().blocks() * 512
        );
    }
}
