use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Join `base/subpath` and verify the result stays within `base`.
/// Rejects `..` components and absolute subpaths.
pub(crate) fn safe_subdir(base: &Path, subpath: &str) -> Result<PathBuf, String> {
    if subpath.is_empty() {
        return Ok(base.to_path_buf());
    }
    let joined = base.join(subpath);
    // Lexical normalization: resolve away `.` and `..` without touching the filesystem.
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "manifest subpath '{}' escapes release directory",
                        subpath
                    ));
                }
            }
            c => normalized.push(c.as_os_str()),
        }
    }
    if !normalized.starts_with(base) {
        return Err(format!(
            "manifest subpath '{}' escapes release directory",
            subpath
        ));
    }
    Ok(normalized)
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct ReleaseManifest {
    pub protocol_version: u32,
    #[serde(default)]
    pub release_kind: ReleaseKind,
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub native: Option<tako_core::native_release::NativeRelease>,
    #[serde(default)]
    pub workflow_run: Option<Vec<String>>,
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

#[derive(Debug, Clone, Copy, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReleaseKind {
    #[default]
    Native,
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
    let manifest: ReleaseManifest = serde_json::from_str(&content).map_err(|e| {
        format!(
            "failed to parse deploy manifest {}: {}",
            manifest_path.display(),
            e
        )
    })?;
    match manifest.release_kind {
        ReleaseKind::Native if manifest.native.is_none() => Err(format!(
            "Native release {} is missing its executable contract. Rebuild with the current Tako CLI. Deploy Node apps with Docker or Compose.",
            manifest_path.display()
        )),
        ReleaseKind::Container | ReleaseKind::Compose if manifest.native.is_some() => {
            Err("Container and Compose manifests cannot contain a native role table".into())
        }
        ReleaseKind::Container => {
            match (&manifest.container_image_id, &manifest.container_image) {
                (Some(id), None) => {
                    tako_compose::image_bundle::validate_image_id(id)?;
                }
                (None, Some(reference)) => {
                    crate::container_runtime::validate_registry_image(reference)?;
                }
                _ => {
                    return Err(
                        "Container release must contain exactly one image ID or registry reference"
                            .into(),
                    );
                }
            }
            Ok(manifest)
        }
        _ => Ok(manifest),
    }
}

impl ReleaseManifest {
    pub(crate) fn native(&self) -> Result<&tako_core::native_release::NativeRelease, String> {
        self.native
            .as_ref()
            .ok_or_else(|| "Missing native executable contract".into())
    }

    pub(crate) fn working_dir(&self, release_dir: &Path) -> Result<PathBuf, String> {
        let path = if self.release_kind == ReleaseKind::Native {
            tako_core::native_release::resolve_release_path(release_dir, &self.app_dir)?
        } else {
            safe_subdir(release_dir, &self.app_dir)?
        };
        if !path.is_dir() {
            return Err(format!(
                "Release working directory '{}' is missing",
                path.display()
            ));
        }
        Ok(path)
    }

    pub(crate) fn validate_native(&self, release_dir: &Path) -> Result<(), String> {
        let native = self.native()?;
        if Some(native.target) != tako_core::native_release::NativeTarget::host() {
            return Err(format!(
                "Native release target {} is incompatible with this server ({})",
                native.target.label(),
                tako_core::native_release::NativeTarget::host()
                    .map_or("unsupported", |target| target.label())
            ));
        }
        if native.bun_version.is_some() && host_bun_target() != Some(native.target.bun_target()) {
            return Err(format!(
                "Host cannot run Bun target {}. It requires glibc 2.28 or later and SSE4.2 on x86-64.",
                native.target.bun_target()
            ));
        }
        self.working_dir(release_dir)?;
        native.validate(release_dir)
    }
}

pub(crate) fn host_bun_target() -> Option<&'static str> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use tako_core::native_release::NativeTarget;
        let target = NativeTarget::host()?;
        let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
        let (major, minor) = version.to_str().ok()?.split_once('.')?;
        if (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?) < (2, 28) {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        if !std::is_x86_feature_detected!("sse4.2") {
            return None;
        }
        Some(target.bun_target())
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn checks_all_native_roles_and_preserves_literal_arguments() {
        use tako_core::native_release::{NativeCommand, NativeRelease, NativeTarget, NativeWorker};

        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::copy("/bin/true", bin.join("app")).unwrap();
        let command = NativeCommand {
            executable: "bin/app".into(),
            args: vec!["--".into(), "$HOME; with spaces".into(), "".into()],
        };
        let mut native = NativeRelease {
            target: NativeTarget::host().unwrap(),
            http: command.clone(),
            bun_version: None,
            hook: Some(command.clone()),
            server_workers: Default::default(),
            workers: [(
                "background".into(),
                NativeWorker {
                    command: command.clone(),
                    workers: 0,
                    concurrency: 10,
                },
            )]
            .into(),
        };

        let load = |native: &NativeRelease| {
            std::fs::write(
                dir.path().join("app.json"),
                json!({
                    "protocol_version": 0, "release_kind": "native", "idle_timeout": 300,
                    "native": native,
                })
                .to_string(),
            )
            .unwrap();
            load_release_manifest(dir.path()).unwrap()
        };
        let manifest = load(&native);
        manifest.validate_native(dir.path()).unwrap();
        let resolved = manifest
            .native()
            .unwrap()
            .http
            .resolve(dir.path(), native.target)
            .unwrap();
        assert_eq!(&resolved[1..], &command.args);

        native
            .workers
            .get_mut("background")
            .unwrap()
            .command
            .executable = "bin/missing".into();
        let error = load(&native).validate_native(dir.path()).unwrap_err();
        assert!(error.contains("Workflow group 'background'") && error.contains("missing"));
        native.workers.clear();
        native.target = match native.target {
            NativeTarget::LinuxX86_64Glibc => NativeTarget::LinuxAarch64Glibc,
            NativeTarget::LinuxAarch64Glibc => NativeTarget::LinuxX86_64Glibc,
        };
        assert!(
            load(&native)
                .validate_native(dir.path())
                .unwrap_err()
                .contains("incompatible")
        );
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
        assert!(error.contains("Rebuild with the current Tako CLI"));
        let error = write(json!({
            "protocol_version": 0, "release_kind": "container", "container_file": "Dockerfile",
            "idle_timeout": 300,
        }))
        .unwrap_err();
        assert!(error.contains("exactly one image ID or registry reference"));
        let container = write(json!({
            "protocol_version": 0, "release_kind": "container", "container_image": "docker.io/library/alpine:latest",
            "workflow_run": ["node", "worker.js", "a b"], "idle_timeout": 300,
        }))
        .unwrap();
        assert_eq!(container.release_kind, ReleaseKind::Container);
        assert_eq!(
            container.workflow_run.unwrap(),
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
