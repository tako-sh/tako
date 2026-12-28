mod public_assets;

use crate::app_command::{ReleaseKind, load_release_manifest};
use crate::container_runtime::{prepare_release_image, release_image};
use crate::instances::{ProjectConfig, ProjectLaunch};
use crate::socket::{BuildStatus, InstanceState, InstanceStatus, ProjectState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const TAKO_APP_DATA_DIR_ENV: &str = "TAKO_DATA_DIR";
pub(crate) const TAKO_SHARED_DATA_DIR_ENV: &str = "TAKO_SHARED_DATA_DIR";

/// Descriptive `app.json` fields reported with a release. None of them
/// affects how the release runs.
#[derive(Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct ReleaseManifestMetadata {
    #[serde(default)]
    pub commit_message: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub git_dirty: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_release_sdk")]
    pub sdk: Option<tako_core::ReleaseSdk>,
}

/// An unreadable `sdk` entry is reported as unknown instead of hiding the
/// rest of the release's metadata.
fn deserialize_release_sdk<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<tako_core::ReleaseSdk>, D::Error> {
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppRuntimeDataPaths {
    pub root: PathBuf,
    pub app: PathBuf,
    pub tako: PathBuf,
    pub shared: PathBuf,
}

pub(crate) fn collect_running_build_statuses(app: &crate::instances::Project) -> Vec<BuildStatus> {
    let mut instances_by_build: HashMap<String, Vec<InstanceStatus>> = HashMap::new();
    for instance in app.get_instances() {
        instances_by_build
            .entry(instance.build_version().to_string())
            .or_default()
            .push(instance.status());
    }

    let mut builds: Vec<BuildStatus> = instances_by_build
        .into_iter()
        .map(|(version, instances)| BuildStatus {
            state: derive_build_state(&instances),
            version,
            instances,
        })
        .collect();

    let current_version = app.version();
    builds.sort_by(|a, b| a.version.cmp(&b.version));
    if let Some(index) = builds.iter().position(|b| b.version == current_version) {
        let current = builds.remove(index);
        builds.insert(0, current);
    }

    builds
}

pub(crate) fn current_release_version(app_root: &Path) -> Option<String> {
    let current_link = app_root.join("current");
    let target = std::fs::read_link(current_link).ok()?;
    target.file_name()?.to_str().map(|value| value.to_string())
}

/// Existing components below the trusted data directory must be plain
/// directories. This applies equally to policy checks and cached releases.
pub(crate) fn validate_managed_directories(data_dir: &Path, relative: &Path) -> Result<(), ()> {
    let mut path = std::fs::canonicalize(data_dir).map_err(|_| ())?;
    for component in relative.components() {
        let std::path::Component::Normal(segment) = component else {
            return Err(());
        };
        path.push(segment);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Err(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

pub(crate) fn app_root(data_dir: &Path, app_name: &str) -> PathBuf {
    data_dir.join("apps").join(app_name)
}

pub(crate) fn app_runtime_data_paths(data_dir: &Path, app_name: &str) -> AppRuntimeDataPaths {
    let root = app_root(data_dir, app_name).join("data");
    AppRuntimeDataPaths {
        shared: data_dir.join("shared/data/app"),
        app: root.join("app"),
        tako: root.join("tako"),
        root,
    }
}

pub(crate) fn ensure_app_runtime_data_dirs(
    data_dir: &Path,
    app_name: &str,
) -> Result<AppRuntimeDataPaths, String> {
    #[cfg(target_os = "linux")]
    {
        crate::isolation::provision_app_data(data_dir, app_name)?;
        Ok(app_runtime_data_paths(data_dir, app_name))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let paths = app_runtime_data_paths(data_dir, app_name);
        std::fs::create_dir_all(&paths.app)
            .map_err(|e| format!("create app data dir {}: {e}", paths.app.display()))?;
        std::fs::create_dir_all(&paths.tako)
            .map_err(|e| format!("create tako data dir {}: {e}", paths.tako.display()))?;
        std::fs::create_dir_all(&paths.shared).map_err(|e| e.to_string())?;
        prepare_app_runtime_data_permissions(&paths)
            .map_err(|e| format!("prepare app data permissions {}: {e}", paths.root.display()))?;
        Ok(paths)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn prepare_app_runtime_data_permissions(paths: &AppRuntimeDataPaths) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    const DATA_ROOT_MODE: u32 = 0o710;
    const APP_DATA_DIR_MODE: u32 = 0o2770;
    const TAKO_DATA_DIR_MODE: u32 = 0o700;

    std::fs::set_permissions(&paths.root, std::fs::Permissions::from_mode(DATA_ROOT_MODE))?;
    std::fs::set_permissions(
        &paths.app,
        std::fs::Permissions::from_mode(APP_DATA_DIR_MODE),
    )?;
    std::fs::set_permissions(
        &paths.tako,
        std::fs::Permissions::from_mode(TAKO_DATA_DIR_MODE),
    )?;
    repair_app_data_tree_permissions(&paths.app)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn repair_app_data_tree_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::symlink_metadata(path)?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Ok(());
    }

    if file_type.is_dir() {
        set_permissions_if_allowed(path, 0o2770)?;
        for entry in std::fs::read_dir(path)? {
            repair_app_data_tree_permissions(&entry?.path())?;
        }
        return Ok(());
    }

    let current_mode = metadata.permissions().mode();
    set_permissions_if_allowed(path, current_mode | 0o060)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_permissions_if_allowed(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // App-created files may be owned by `tako-app`; the service user cannot
    // chmod those, and they are already writable by their owner.
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn prepare_app_runtime_data_permissions(_paths: &AppRuntimeDataPaths) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn inject_app_data_dir_env(
    env: &mut HashMap<String, String>,
    paths: &AppRuntimeDataPaths,
) {
    env.insert(
        TAKO_SHARED_DATA_DIR_ENV.to_string(),
        paths.shared.display().to_string(),
    );
    env.insert(
        TAKO_APP_DATA_DIR_ENV.to_string(),
        paths.app.display().to_string(),
    );
}

pub(crate) fn app_release_root(data_dir: &Path, app_name: &str, version: &str) -> PathBuf {
    app_root(data_dir, app_name).join("releases").join(version)
}

pub(crate) fn release_app_path(data_dir: &Path, config: &ProjectConfig) -> PathBuf {
    app_root(data_dir, &config.deployment_id())
        .join("releases")
        .join(&config.version)
}

pub(crate) fn apply_release_runtime_to_config(
    config: &mut ProjectConfig,
    release_path: PathBuf,
) -> Result<(), String> {
    // Release metadata can fail validation part-way through. Apply it to a
    // checkpoint so callers keep the previous runtime configuration on error.
    let mut next = config.clone();
    apply_release_runtime_to_config_inner(&mut next, release_path)?;
    *config = next;
    Ok(())
}

fn apply_release_runtime_to_config_inner(
    config: &mut ProjectConfig,
    release_path: PathBuf,
) -> Result<(), String> {
    let manifest = load_release_manifest(&release_path)?;
    if config.compose.is_some() && manifest.release_kind != ReleaseKind::Compose {
        config.max_instances = crate::instances::default_max_instances_for_host();
        config.startup_timeout = ProjectConfig::default().startup_timeout;
    }
    if manifest.release_kind != ReleaseKind::Compose {
        config.compose_replicas.clear();
        config.compose_stopped.clear();
    }
    config.compose = None;
    config.health_check_path = "/status".into();
    config.health_check_host.clear();
    if manifest.release_kind == ReleaseKind::Compose {
        let compose = manifest
            .compose
            .clone()
            .ok_or("Compose release is missing compose settings")?;
        compose.validate()?;
        config.launch = ProjectLaunch::Compose;
        config.container_options = Default::default();
        // Compose owns health checks; no application HTTP path is assumed.
        config.health_check_path.clear();
        config.compose = Some(compose);
        config.min_instances = 1;
        config.max_instances = 128;
        config.startup_timeout = Duration::from_secs(150);
    } else {
        manifest.container_options.validate()?;
        config.container_options = manifest.container_options.clone();
        config.health_check_path = if manifest.container_options.tcp_port.is_some() {
            String::new()
        } else {
            manifest.container_options.health_path.clone()
        };
        config.health_check_host = manifest
            .container_options
            .health_host
            .clone()
            .unwrap_or_default();
        config.launch = ProjectLaunch::Container {
            image: release_image(&manifest)?,
            port: manifest.container_options.port,
        };
    }
    config.path = manifest.working_dir(&release_path)?;
    if let Some(path) = public_assets::cache_root(&release_path, &manifest)? {
        config.path = path;
    }
    #[cfg(test)]
    if manifest.container_image_id.as_deref() == Some(crate::container_runtime::TEST_IMAGE) {
        let fixture =
            std::fs::read(release_path.join("test-command.json")).map_err(|e| e.to_string())?;
        config.command = serde_json::from_slice(&fixture).map_err(|e| e.to_string())?;
        config.launch = ProjectLaunch::TestProcess;
    }
    config.env_vars = manifest.env_vars;
    config.images = manifest.images;
    config.idle_timeout = Duration::from_secs(u64::from(manifest.idle_timeout));
    Ok(())
}

pub(crate) fn read_release_manifest_metadata(path: &Path) -> ReleaseManifestMetadata {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn directory_modified_unix_secs(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let unix = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(unix.as_secs()).ok()
}

fn derive_build_state(instances: &[InstanceStatus]) -> ProjectState {
    if instances
        .iter()
        .any(|i| i.state == InstanceState::Healthy || i.state == InstanceState::Ready)
    {
        return ProjectState::Running;
    }
    if instances
        .iter()
        .any(|i| i.state == InstanceState::Starting || i.state == InstanceState::Draining)
    {
        return ProjectState::Deploying;
    }
    if instances
        .iter()
        .any(|i| i.state == InstanceState::Unhealthy)
    {
        return ProjectState::Error;
    }
    ProjectState::Stopped
}

pub(crate) async fn prepare_release_runtime(
    release_dir: &Path,
    env: &HashMap<String, String>,
    allow_mutable_pull: bool,
) -> Result<(), String> {
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    let manifest = load_release_manifest(release_dir)?;
    match manifest.release_kind {
        ReleaseKind::Container => {
            let version = release_dir.file_name().ok_or("Missing release version")?;
            let retained = release_dir
                .parent()
                .ok_or("Missing releases directory")?
                .with_file_name("archives")
                .join(version);
            prepare_release_image(&retained, &manifest, allow_mutable_pull).await?;
            let data = env
                .get(TAKO_APP_DATA_DIR_ENV)
                .ok_or("Missing application data path")?;
            crate::container_runtime::install_release(release_dir, &manifest, data).await?;
            public_assets::prepare(release_dir, &manifest).await
        }
        ReleaseKind::Compose => crate::compose_runtime::prepare(release_dir, &manifest, env).await,
    }
}

pub(crate) async fn restore_public_cache(
    data_dir: &Path,
    config: &ProjectConfig,
) -> Result<(), String> {
    if config.compose.is_some() || config.path.is_dir() {
        return Ok(());
    }
    let release_dir = release_app_path(data_dir, config);
    let manifest = load_release_manifest(&release_dir)?;
    if manifest.public_dir.is_some() {
        crate::container_runtime::ensure_release_image(
            data_dir,
            &config.deployment_id(),
            &config.version,
            &release_image(&manifest)?,
            config.install_key.as_deref(),
        )
        .await?;
        public_assets::prepare(&release_dir, &manifest).await?;
    }
    Ok(())
}

pub(crate) fn is_private_local_hostname(domain: &str) -> bool {
    let host = domain
        .split(':')
        .next()
        .unwrap_or(domain)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    if !host.contains('.') {
        return true;
    }

    host.ends_with(".local")
        || host.ends_with(".test")
        || host.ends_with(".invalid")
        || host.ends_with(".example")
        || host.ends_with(".home.arpa")
}

pub(crate) fn should_use_self_signed_route_cert(domain: &str) -> bool {
    is_private_local_hostname(domain)
}

fn validate_app_name_segment(app_name: &str) -> Result<(), String> {
    if app_name.is_empty() {
        return Err("Invalid app name: must not be empty".to_string());
    }
    if app_name.len() > 63 {
        return Err("Invalid app name: must be 63 characters or fewer".to_string());
    }
    if !app_name
        .chars()
        .next()
        .map(|c| c.is_ascii_lowercase())
        .unwrap_or(false)
    {
        return Err("Invalid app name: must start with a lowercase letter".to_string());
    }
    if app_name.ends_with('-') {
        return Err("Invalid app name: must not end with '-'".to_string());
    }
    if !app_name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(
            "Invalid app name: only lowercase letters, digits, and '-' are allowed".to_string(),
        );
    }
    Ok(())
}

pub(crate) fn validate_app_name(app_name: &str) -> Result<(), String> {
    let project = app_name.split('/').next().unwrap_or_default();
    if tako_network::services::reserved_network_name(project) {
        return Err("Invalid project name: broker is reserved by Tako".into());
    }
    if let Some((app, env)) = tako_core::split_project_deployment_id(app_name) {
        validate_app_name_segment(app)?;
        validate_app_name_segment(env)?;
        return Ok(());
    }

    validate_app_name_segment(app_name)
}

pub(crate) fn requested_deployment_identity(app_id: &str) -> (String, String) {
    if let Some((name, environment)) = tako_core::split_project_deployment_id(app_id) {
        return (name.to_string(), environment.to_string());
    }
    (app_id.to_string(), "production".to_string())
}

pub(crate) fn validate_release_version(version: &str) -> Result<(), String> {
    if version.is_empty() {
        return Err("Invalid release version: must not be empty".to_string());
    }
    if version.len() > 128 {
        return Err("Invalid release version: must be 128 characters or fewer".to_string());
    }
    if version == "." || version == ".." {
        return Err("Invalid release version: '.' and '..' are not allowed".to_string());
    }
    if version.contains('/') || version.contains('\\') {
        return Err("Invalid release version: path separators are not allowed".to_string());
    }
    if let Some(prefix) = INTERNAL_RELEASE_PREFIXES
        .iter()
        .find(|prefix| version.starts_with(**prefix))
    {
        return Err(format!(
            "Invalid release version: names beginning with internal temporary prefix '{prefix}' are reserved"
        ));
    }
    if !version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(
            "Invalid release version: only letters, digits, '.', '_' and '-' are allowed"
                .to_string(),
        );
    }
    Ok(())
}

/// Staging/removal directories created by release preparation and cleanup.
pub(crate) const INTERNAL_RELEASE_PREFIXES: [&str; 3] = [".upload-", ".extract-", ".remove-"];

pub(crate) fn validate_release_path_for_app(
    data_dir: &Path,
    app_name: &str,
    path: &str,
) -> Result<PathBuf, String> {
    let release_path = std::fs::canonicalize(Path::new(path))
        .map_err(|e| format!("Invalid release path: {} ({})", path, e))?;
    if !release_path.is_dir() {
        return Err(format!(
            "Invalid release path: '{}' must be an existing directory",
            release_path.display()
        ));
    }

    let expected_root = data_dir.join("apps").join(app_name).join("releases");
    let expected_root = std::fs::canonicalize(&expected_root).unwrap_or(expected_root);
    if !release_path.starts_with(&expected_root) {
        return Err(format!(
            "Invalid release path: '{}' must stay under '{}'",
            release_path.display(),
            expected_root.display()
        ));
    }

    Ok(release_path)
}

pub(crate) fn validate_deploy_routes(routes: &[String]) -> Result<(), String> {
    if routes.is_empty() {
        return Err("Deploy rejected: app must define at least one route".to_string());
    }
    if routes.iter().any(|r| r.trim().is_empty()) {
        return Err("Deploy rejected: routes must be non-empty values".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for route in routes {
        if !seen.insert(route) {
            return Err(format!("Deploy rejected: duplicate route '{route}'"));
        }
        let host = route.split('/').next().unwrap_or(route);
        if !is_safe_cert_host(host) {
            return Err(format!("Deploy rejected: invalid route host '{host}'"));
        }
        if let Err(error) = tako_core::routes::validate_route(route) {
            return Err(format!("Deploy rejected: invalid route '{route}': {error}"));
        }
    }
    Ok(())
}

fn is_safe_cert_host(host: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && std::path::Path::new(host)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests;
