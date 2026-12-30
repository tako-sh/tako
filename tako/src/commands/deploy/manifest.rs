use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path};

use crate::build::{BuildAdapter, PresetGroup};
use crate::config::TakoToml;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct ImageReleaseManifest {
    pub(super) protocol_version: u32,
    pub(super) release_kind: DeployReleaseKind,
    pub(super) app_name: String,
    pub(super) environment: String,
    pub(super) version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) hook: Option<Vec<String>>,
    /// Explicit images can override the image's install label. An empty argv opts out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) install: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) workers: BTreeMap<String, tako_core::container::ContainerWorker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) server_workers:
        BTreeMap<String, BTreeMap<String, tako_core::container::ContainerWorker>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) public_dir: Option<String>,
    #[serde(default = "default_workflow_retention_ms")]
    pub(super) workflow_retention_ms: Option<i64>,
    pub(super) idle_timeout: u32,
    pub(super) env_vars: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) images: tako_images::ImagesConfig,
    /// The deploying checkout's revision, even when the image comes from CI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) commit_message: Option<String>,
    pub(super) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_dirty: Option<bool>,
    /// Compose model directory relative to the staged metadata root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) app_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) container_image_id: Option<String>,
    /// Offer local image bundles to network peers of this architecture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cache_platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) container_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) compose: Option<tako_core::compose::ComposeConfig>,
    #[serde(default)]
    pub(super) container_options: tako_core::container::ContainerOptions,
    /// The Tako SDK the app is built against. Omitted when none is detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sdk: Option<tako_core::ReleaseSdk>,
}

fn default_workflow_retention_ms() -> Option<i64> {
    Some(tako_workflows::DEFAULT_RETENTION_MS)
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum DeployReleaseKind {
    Container,
    Compose,
}

fn resolve_release_description(
    description: Option<&str>,
    commit_message: Option<&str>,
    git_dirty: Option<bool>,
) -> String {
    if let Some(description) = description {
        return description.to_string();
    }
    match commit_message {
        Some(subject) if git_dirty == Some(true) => {
            format!("Uncommitted changes based on: {subject}")
        }
        Some(subject) => subject.to_string(),
        None => "Local source snapshot".to_string(),
    }
}

pub(super) fn resolve_git_commit(source_root: &Path) -> Option<(String, Option<String>)> {
    // Read both fields from the same commit even if HEAD moves during a build.
    let output = std::process::Command::new("git")
        .args(["log", "-1", "--no-show-signature", "--pretty=%H%x00%s"])
        .current_dir(source_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let (commit, message) = text.split_once('\0')?;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let message = message.trim();
    Some((
        commit.to_owned(),
        (!message.is_empty()).then(|| message.to_owned()),
    ))
}

pub(super) fn normalize_main_path(value: &str, source: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{source} main is empty"));
    }

    let raw_path = Path::new(trimmed);
    if raw_path.is_absolute() {
        return Err(format!(
            "{source} main '{trimmed}' must be relative to project root"
        ));
    }

    let mut normalized = trimmed.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    if normalized.starts_with('/') {
        return Err(format!(
            "{source} main '{trimmed}' must be relative to project root"
        ));
    }
    if Path::new(&normalized)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("{source} main '{trimmed}' must not contain '..'"));
    }
    if normalized.is_empty() {
        return Err(format!("{source} main is empty"));
    }
    Ok(normalized)
}

fn js_entrypoint_extension_for_index_paths(main: &str) -> Option<&str> {
    let extension = if let Some(value) = main.strip_prefix("index.") {
        value
    } else {
        main.strip_prefix("src/index.")?
    };

    if matches!(extension, "ts" | "tsx" | "js" | "jsx") {
        Some(extension)
    } else {
        None
    }
}

fn resolve_js_preset_main_for_project(
    project_dir: &Path,
    runtime_adapter: BuildAdapter,
    preset_main: &str,
) -> Option<String> {
    if runtime_adapter.preset_group() != PresetGroup::Js {
        return None;
    }

    let extension = js_entrypoint_extension_for_index_paths(preset_main)?;
    let candidates = [
        format!("index.{extension}"),
        format!("src/index.{extension}"),
    ];
    candidates
        .into_iter()
        .find(|candidate| project_dir.join(candidate).is_file())
}

pub(crate) fn resolve_deploy_main(
    project_dir: &Path,
    runtime_adapter: BuildAdapter,
    tako_config: &TakoToml,
    preset_main: Option<&str>,
) -> Result<String, String> {
    if let Some(main) = &tako_config.main {
        return normalize_main_path(main, "tako.toml");
    }

    // Try runtime entrypoint inference (candidate files like index.ts)
    if let Some(inferred) = runtime_adapter.infer_main_entrypoint_for(project_dir, tako_config) {
        return Ok(inferred);
    }

    if let Some(main) = preset_main {
        let normalized = normalize_main_path(main, "build preset")?;
        if let Some(resolved) =
            resolve_js_preset_main_for_project(project_dir, runtime_adapter, &normalized)
        {
            return Ok(resolved);
        }
        return Ok(normalized);
    }

    if runtime_adapter.preset_group() == PresetGroup::Js
        && project_dir
            .join(tako_config.js_app_root())
            .join("workflows")
            .is_dir()
    {
        return Ok(String::new());
    }

    Err("No deploy entrypoint configured. Set `main` in tako.toml or preset `main`.".to_string())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_image_manifest(
    app_name: &str,
    environment: &str,
    version: &str,
    idle_timeout: u32,
    commit_message: Option<String>,
    git_dirty: Option<bool>,
    description: Option<&str>,
    app_env_vars: HashMap<String, String>,
    images: tako_images::ImagesConfig,
    app_dir: String,
    workflow_retention_ms: Option<i64>,
) -> ImageReleaseManifest {
    let mut env_vars =
        build_manifest_env_vars(app_env_vars, HashMap::new(), environment, "container");
    env_vars.insert("TAKO_BUILD".to_string(), version.to_string());

    ImageReleaseManifest {
        protocol_version: tako_core::PROTOCOL_VERSION,
        release_kind: DeployReleaseKind::Container,
        app_name: app_name.to_string(),
        environment: environment.to_string(),
        version: version.to_string(),
        hook: None,
        install: None,
        workers: BTreeMap::new(),
        server_workers: BTreeMap::new(),
        public_dir: None,
        workflow_retention_ms,
        idle_timeout,
        env_vars,
        images,
        git_commit: None,
        description: resolve_release_description(description, commit_message.as_deref(), git_dirty),
        commit_message,
        git_dirty,
        app_dir,
        container_image_id: None,
        cache_platform: None,
        container_image: None,
        compose: None,
        container_options: Default::default(),
        sdk: None,
    }
}

/// The Tako SDK the app in `app_dir` depends on, when its dependency files
/// reveal one. Recorded in the manifest for reporting only.
pub(super) fn detect_release_sdk(
    runtime_name: &str,
    app_dir: &Path,
    source_root: &Path,
) -> Option<tako_core::ReleaseSdk> {
    let sdk = tako_runtime::detect_app_sdk(runtime_name, app_dir, source_root)?;
    tracing::debug!("Tako SDK: {} {} ({})", sdk.name, sdk.version, sdk.language);
    Some(tako_core::ReleaseSdk {
        language: sdk.language.to_string(),
        name: sdk.name,
        version: sdk.version,
    })
}

pub(super) fn build_manifest_env_vars(
    app_env_vars: HashMap<String, String>,
    runtime_env_vars: HashMap<String, String>,
    environment: &str,
    runtime_name: &str,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();

    // 1. Runtime defaults for this environment (lowest priority)
    if let Some(def) = tako_runtime::runtime_def_for(runtime_name, None)
        && let Some(env_defaults) = def.envs.environments.get(environment)
    {
        for (key, value) in env_defaults {
            merged.insert(key.clone(), value.clone());
        }
    }

    // 2. App-level env vars from tako.toml [vars] + [vars.<env>]
    for (key, value) in app_env_vars {
        merged.insert(key, value);
    }

    // 3. Runtime env vars (from runtime detection)
    for (key, value) in runtime_env_vars {
        merged.insert(key, value);
    }

    // 4. Derived env markers always set (highest priority)
    merged.insert("ENV".to_string(), environment.to_string());
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TakoToml;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[test]
    fn release_description_defaults_and_overrides() {
        let cases = [
            (
                None,
                Some("feat: live stores"),
                Some(false),
                "feat: live stores",
            ),
            (
                None,
                Some("feat: live stores"),
                Some(true),
                "Uncommitted changes based on: feat: live stores",
            ),
            (None, None, None, "Local source snapshot"),
            (None, None, Some(true), "Local source snapshot"),
            (
                Some("Fix reconnect handling"),
                Some("feat: live stores"),
                Some(true),
                "Fix reconnect handling",
            ),
            (Some("Snapshot for QA"), None, None, "Snapshot for QA"),
        ];
        for (description, subject, dirty, expected) in cases {
            assert_eq!(
                resolve_release_description(description, subject, dirty),
                expected
            );
        }
    }

    #[test]
    fn build_image_manifest_marks_container_release() {
        let manifest = build_image_manifest(
            "my-app",
            "production",
            "v123",
            300,
            Some("feat: ship it".to_string()),
            Some(false),
            Some("Ship container update"),
            HashMap::from([("APP_ENV".to_string(), "prod".to_string())]),
            tako_images::ImagesConfig::default(),
            "apps/web".to_string(),
            Some(tako_workflows::DEFAULT_RETENTION_MS),
        );

        assert_eq!(manifest.description, "Ship container update");
        assert_eq!(manifest.release_kind, DeployReleaseKind::Container);
        assert_eq!(manifest.container_image_id, None);
        assert_eq!(manifest.container_options.port, 3000);
        assert_eq!(manifest.app_dir, "apps/web");
        assert_eq!(
            manifest.workflow_retention_ms,
            Some(tako_workflows::DEFAULT_RETENTION_MS)
        );

        assert_eq!(
            manifest.env_vars.get("TAKO_BUILD"),
            Some(&"v123".to_string())
        );
        assert_eq!(
            manifest.env_vars.get("ENV"),
            Some(&"production".to_string())
        );
        assert_eq!(manifest.env_vars.get("APP_ENV"), Some(&"prod".to_string()));
    }

    #[test]
    fn manifest_records_the_detected_sdk_and_omits_an_unknown_one() {
        let temp = TempDir::new().unwrap();
        let mut manifest = build_image_manifest(
            "my-app",
            "production",
            "v123",
            300,
            None,
            None,
            None,
            HashMap::new(),
            tako_images::ImagesConfig::default(),
            String::new(),
            None,
        );
        manifest.sdk = detect_release_sdk("container", temp.path(), temp.path());
        assert_eq!(manifest.sdk, None);
        let json = serde_json::to_value(&manifest).unwrap();
        assert!(json.get("sdk").is_none());

        std::fs::write(
            temp.path().join("go.mod"),
            "module app\n\nrequire tako.sh v0.4.1\n",
        )
        .unwrap();
        manifest.sdk = detect_release_sdk("go", temp.path(), temp.path());
        let json = serde_json::to_value(&manifest).unwrap();
        assert_eq!(
            json["sdk"],
            serde_json::json!({"language":"go","name":"tako.sh","version":"v0.4.1"})
        );
        let parsed: ImageReleaseManifest = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, manifest);
    }

    #[test]
    fn build_manifest_env_vars_overrides_configured_env_with_derived_environment() {
        let env_vars = build_manifest_env_vars(
            HashMap::from([("ENV".to_string(), "custom".to_string())]),
            HashMap::new(),
            "production",
            "bun",
        );

        assert_eq!(env_vars.get("ENV"), Some(&"production".to_string()));
    }

    #[test]
    fn resolve_deploy_main_prefers_tako_toml_main() {
        let temp = TempDir::new().unwrap();
        let config = TakoToml {
            main: Some("server/custom.mjs".to_string()),
            ..Default::default()
        };
        let resolved = resolve_deploy_main(
            temp.path(),
            BuildAdapter::Bun,
            &config,
            Some("preset-default.ts"),
        )
        .unwrap();
        assert_eq!(resolved, "server/custom.mjs");
    }

    #[test]
    fn resolve_deploy_main_uses_preset_default_main_when_tako_main_is_missing() {
        let temp = TempDir::new().unwrap();
        let resolved = resolve_deploy_main(
            temp.path(),
            BuildAdapter::Bun,
            &TakoToml::default(),
            Some("./dist/server/entry.mjs"),
        )
        .unwrap();
        assert_eq!(resolved, "dist/server/entry.mjs");
    }

    #[test]
    fn resolve_deploy_main_errors_when_tako_and_preset_main_are_missing() {
        let temp = TempDir::new().unwrap();
        let err = resolve_deploy_main(temp.path(), BuildAdapter::Bun, &TakoToml::default(), None)
            .unwrap_err();
        assert!(
            err.contains("Set `main` in tako.toml or preset `main`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_deploy_main_rejects_parent_directory_segments_from_tako_toml() {
        let temp = TempDir::new().unwrap();
        let config = TakoToml {
            main: Some("../outside.js".to_string()),
            ..Default::default()
        };
        let err = resolve_deploy_main(temp.path(), BuildAdapter::Bun, &config, None).unwrap_err();
        assert!(
            err.contains("must not contain '..'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_deploy_main_rejects_empty_tako_toml_main() {
        let temp = TempDir::new().unwrap();
        let config = TakoToml {
            main: Some("  ".to_string()),
            ..Default::default()
        };
        let err = resolve_deploy_main(temp.path(), BuildAdapter::Bun, &config, None).unwrap_err();
        assert!(err.contains("main is empty"), "unexpected error: {err}");
    }

    #[test]
    fn resolve_deploy_main_rejects_invalid_preset_main() {
        let temp = TempDir::new().unwrap();
        let err = resolve_deploy_main(
            temp.path(),
            BuildAdapter::Bun,
            &TakoToml::default(),
            Some("../outside.js"),
        )
        .unwrap_err();
        assert!(
            err.contains("must not contain '..'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_deploy_main_prefers_root_index_for_js_presets() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("index.tsx"), "export {};\n").unwrap();

        let resolved = resolve_deploy_main(
            temp.path(),
            BuildAdapter::Bun,
            &TakoToml::default(),
            Some("src/index.tsx"),
        )
        .unwrap();

        assert_eq!(resolved, "index.tsx");
    }

    #[test]
    fn resolve_deploy_main_falls_back_to_src_index_when_root_index_is_missing() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/index.js"), "export {};\n").unwrap();

        let resolved = resolve_deploy_main(
            temp.path(),
            BuildAdapter::Bun,
            &TakoToml::default(),
            Some("index.js"),
        )
        .unwrap();

        assert_eq!(resolved, "src/index.js");
    }
}
