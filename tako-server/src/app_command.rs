use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tako_core::container::ContainerWorker;

/// Join `base/subpath` and verify the result stays within `base`.
/// Rejects `..` components and absolute subpaths.
pub(crate) fn safe_subdir(base: &Path, subpath: &str) -> Result<PathBuf, String> {
    // Compose keys prepared releases by the directory's spelling. Joining
    // an empty path would append a slash to an otherwise unchanged root.
    if subpath.is_empty() {
        return Ok(base.to_owned());
    }
    if Path::new(subpath).components().any(|component| {
        !matches!(
            component,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        return Err(format!(
            "manifest subpath '{subpath}' escapes release directory"
        ));
    }
    Ok(base.join(subpath))
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct ReleaseManifest {
    pub protocol_version: u32,
    pub release_kind: ReleaseKind,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub version: String,
    /// An explicit installer for an operator-supplied image. Empty disables
    /// installation, while omission honors the image's install label.
    #[serde(default)]
    pub install: Option<Vec<String>>,
    #[serde(default)]
    pub hook: Option<Vec<String>>,
    #[serde(default)]
    pub workers: BTreeMap<String, ContainerWorker>,
    #[serde(default)]
    pub server_workers: BTreeMap<String, BTreeMap<String, ContainerWorker>>,
    #[serde(default)]
    pub public_dir: Option<String>,
    #[serde(default = "default_workflow_retention_ms")]
    pub workflow_retention_ms: Option<i64>,
    pub idle_timeout: u32,
    #[serde(default)]
    pub env_vars: HashMap<String, String>,
    #[serde(default)]
    pub images: tako_images::ImagesConfig,
    /// Path from the archive root to the app directory. Empty = archive root.
    #[serde(default)]
    pub app_dir: String,
    #[serde(default)]
    pub container_image_id: Option<String>,
    #[serde(default)]
    pub container_image: Option<String>,
    #[serde(default)]
    pub compose: Option<tako_core::compose::ComposeConfig>,
    #[serde(default)]
    pub container_options: tako_core::container::ContainerOptions,
}

fn default_workflow_retention_ms() -> Option<i64> {
    Some(tako_workflows::DEFAULT_RETENTION_MS)
}

#[derive(Debug, Clone, Copy, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReleaseKind {
    Container,
    Compose,
}

pub(crate) fn load_release_manifest(release_dir: &Path) -> Result<ReleaseManifest, String> {
    let manifest_path = release_dir.join("app.json");
    let content = std::fs::read_to_string(&manifest_path).map_err(|e| {
        format!(
            "failed to read deploy manifest {}: {}",
            manifest_path.display(),
            e
        )
    })?;
    parse_release_manifest(&manifest_path, &content)
}

pub(crate) fn parse_release_manifest(
    manifest_path: &Path,
    content: &str,
) -> Result<ReleaseManifest, String> {
    let manifest: ReleaseManifest = serde_json::from_str(content).map_err(|e| {
        format!(
            "failed to parse deploy manifest {}: {}",
            manifest_path.display(),
            e
        )
    })?;
    if manifest.protocol_version != tako_core::PROTOCOL_VERSION {
        return Err(format!(
            "Protocol version mismatch: release={} server={}",
            manifest.protocol_version,
            tako_core::PROTOCOL_VERSION
        ));
    }
    match manifest.release_kind {
        ReleaseKind::Container => {
            match (&manifest.container_image_id, &manifest.container_image) {
                (Some(id), None) => {
                    tako_compose::image_bundle::validate_image_id(id)?;
                }
                (None, Some(reference)) => {
                    tako_core::container::validate_registry_image(reference)?;
                }
                _ => {
                    return Err(
                        "Container release must contain exactly one image ID or registry reference"
                            .into(),
                    );
                }
            }
            if manifest.compose.is_some() {
                return Err("Standalone images cannot specify Compose settings".into());
            }
            manifest.container_options.validate()?;
            manifest.validate_roles()?;
            Ok(manifest)
        }
        ReleaseKind::Compose => {
            if manifest.container_image_id.is_some()
                || manifest.container_image.is_some()
                || manifest.public_dir.is_some()
                || manifest.install.is_some()
                || manifest.hook.is_some()
                || !manifest.workers.is_empty()
                || !manifest.server_workers.is_empty()
            {
                return Err("Compose releases must define roles on Compose services".into());
            }
            manifest
                .compose
                .as_ref()
                .ok_or("Compose release is missing compose settings")?
                .validate()?;
            Ok(manifest)
        }
    }
}

impl ReleaseManifest {
    fn validate_roles(&self) -> Result<(), String> {
        fn validate_argv(argv: &[String]) -> Result<(), String> {
            if argv.first().is_none_or(|s| s.trim().is_empty())
                || argv.iter().any(|arg| arg.contains('\0'))
            {
                return Err(
                    "Image role requires a nonempty entrypoint and arguments without NUL".into(),
                );
            }
            Ok(())
        }
        if !self.container_options.sdk
            && (!self.workers.is_empty() || !self.server_workers.is_empty())
        {
            return Err("Workflow workers require an SDK image".into());
        }
        if let Some(command) = &self.install
            && !command.is_empty()
        {
            validate_argv(command).map_err(|error| format!("Invalid image install: {error}"))?;
        }
        if let Some(command) = &self.hook {
            validate_argv(command).map_err(|error| format!("Invalid image hook: {error}"))?;
        }
        for (name, worker) in self
            .workers
            .iter()
            .chain(self.server_workers.values().flatten())
        {
            if name.is_empty() || name.contains('\0') || worker.concurrency == 0 {
                return Err(format!("Invalid workflow group '{name}'"));
            }
            validate_argv(&worker.command)
                .map_err(|error| format!("Invalid worker '{name}': {error}"))?;
        }
        if self.public_dir.is_some()
            && self.container_image_id.is_none()
            && !self
                .container_image
                .as_deref()
                .is_some_and(crate::container_runtime::is_pinned_registry_reference)
        {
            return Err("Static assets require a verified image ID or registry digest".into());
        }
        if let Some(path) = &self.public_dir
            && (!path.starts_with('/')
                || path.trim_matches('/').is_empty()
                || path.split('/').any(|part| matches!(part, "." | ".."))
                || path.chars().any(char::is_control))
        {
            return Err("public_dir must be an absolute directory in the image".into());
        }
        Ok(())
    }

    pub(crate) fn working_dir(&self, release_dir: &Path) -> Result<PathBuf, String> {
        let path = safe_subdir(release_dir, &self.app_dir)?;
        if !path.is_dir() {
            return Err(format!(
                "Release working directory '{}' is missing",
                path.display()
            ));
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_app_dir_preserves_the_compose_preparation_key() {
        let release = Path::new("/srv/app/releases/v1");
        let directory = safe_subdir(release, "").unwrap();
        // Path equality ignores trailing separators, but the key includes them.
        assert_eq!(directory.as_os_str(), release.as_os_str());
    }

    #[test]
    fn rejects_invalid_image_role_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let mut input = json!({
            "protocol_version": 0, "release_kind": "container", "idle_timeout": 300,
            "container_image_id": format!("sha256:{}", "b".repeat(64)),
            "hook": ["bin/app", "$HOME; with spaces", ""], "public_dir": "/app/public",
            "workers": {"jobs": {"command":["bin/app"], "workers":0, "concurrency":10}}
        });
        let load = |input: &serde_json::Value| {
            std::fs::write(dir.path().join("app.json"), input.to_string()).unwrap();
            load_release_manifest(dir.path())
        };
        let manifest = load(&input).unwrap();
        assert_eq!(manifest.hook.unwrap()[1], "$HOME; with spaces");
        input["public_dir"] = json!("/app/../etc");
        assert!(load(&input).is_err());
        input["public_dir"] = json!(null);
        input["workers"]["jobs"]["concurrency"] = json!(0);
        assert!(load(&input).is_err());
        input["workers"] = json!({});
        input["hook"] = json!([]);
        assert!(load(&input).is_err());
    }

    #[test]
    fn rejects_incompatible_release_protocol() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = json!({
            "protocol_version": tako_core::PROTOCOL_VERSION + 1,
            "release_kind": "container",
            "container_image": "docker.io/library/alpine:latest",
            "idle_timeout": 300,
            "container_options": {"port": 3000},
        });
        std::fs::write(dir.path().join("app.json"), manifest.to_string()).unwrap();
        let error = load_release_manifest(dir.path()).unwrap_err();
        assert!(error.contains("Protocol version mismatch"));
        assert!(error.contains("release=1 server=0"));
    }

    #[test]
    fn rejects_legacy_native_but_reads_container_and_compose() {
        let dir = tempfile::TempDir::new().unwrap();
        let write = |manifest: serde_json::Value| {
            std::fs::write(dir.path().join("app.json"), manifest.to_string()).unwrap();
            load_release_manifest(dir.path())
        };
        let error = write(json!({
            "protocol_version": 0, "runtime": "bun", "main": "index.ts", "idle_timeout": 300,
        }))
        .unwrap_err();
        assert!(error.contains("release_kind"));
        let error = write(json!({
            "protocol_version": 0, "release_kind": "container", "container_file": "Dockerfile",
            "idle_timeout": 300,
        }))
        .unwrap_err();
        assert!(error.contains("exactly one image ID or registry reference"));
        let container = write(json!({
            "protocol_version": 0, "release_kind": "container", "container_image": "docker.io/library/alpine:latest",
            "workers": {"jobs": {"command":["node", "worker.js", "a b"], "workers":1, "concurrency":15}}, "idle_timeout": 300,
        }))
        .unwrap();
        assert_eq!(container.release_kind, ReleaseKind::Container);
        assert_eq!(
            container.workers["jobs"].command,
            ["node", "worker.js", "a b"]
        );
        let compose = write(json!({
            "protocol_version": 0, "release_kind": "compose", "idle_timeout": 300,
            "compose": {"file":"compose.yaml","services":{"web":{"http":true}}}
        }))
        .unwrap();
        assert_eq!(compose.release_kind, ReleaseKind::Compose);
        let compose = compose.compose.unwrap();
        compose.validate().unwrap();
        assert!(compose.services["web"].is_http());
    }
}
