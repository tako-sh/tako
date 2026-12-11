mod container;
mod local_build;
mod native;
mod packaging;
mod prebuilt;

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use crate::build::{BuildAdapter, BuildExecutor, BuildPreset, PresetGroup};
use crate::config::TakoToml;
use crate::output;

use super::BuildPhaseResult;
use super::cache::cleanup_local_artifact_cache;
use super::format::{format_entry_point_summary, format_server_targets_summary};
use super::manifest::{
    build_container_deploy_archive_manifest, build_deploy_archive_manifest, detect_release_sdk,
    resolve_deploy_main, resolve_deploy_version, resolve_git_commit_message,
};
use super::task_tree::{ArtifactBuildGroup, DeployTaskTreeController};

pub(super) const LOCAL_ARTIFACT_CACHE_KEEP_TARGET_ARTIFACTS: usize = 90;

use local_build::{resolve_build_stages, run_local_build};

use packaging::build_target_artifacts;

#[derive(Default)]
struct DeploymentBindings {
    storages: HashMap<String, tako_core::StorageBinding>,
    ssl: tako_core::SslBinding,
}

/// The deploy's bindings without secret parts, the same for every client.
/// Servers fill access keys and the Cloudflare token from the pinned secret
/// snapshot.
fn deployment_bindings(config: &TakoToml, env: &str) -> Result<DeploymentBindings, String> {
    let ssl = tako_core::SslBinding {
        provider: config.get_ssl_provider(env),
        cloudflare_api_token: None,
    };
    Ok(DeploymentBindings {
        storages: crate::commands::storage::plain_storage_bindings(env, config)
            .map_err(|e| e.to_string())?,
        ssl,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_build_phase(
    project_dir: PathBuf,
    source_root: PathBuf,
    eff_app_dir: PathBuf,
    app_name: String,
    env: String,
    tako_config: TakoToml,
    preset_ref: String,
    runtime_adapter: BuildAdapter,
    server_targets: Vec<(String, crate::config::ServerTarget)>,
    build_groups: Vec<ArtifactBuildGroup>,
    task_tree: Option<DeployTaskTreeController>,
    description: Option<String>,
) -> Result<BuildPhaseResult, String> {
    let phase = if task_tree.is_none() {
        Some(output::PhaseSpinner::start("Building…"))
    } else {
        None
    };
    let build_phase_timer = output::timed("Build phase");

    let executor = BuildExecutor::new(&project_dir);
    let cache_dir = project_dir.join(".tako/artifacts");
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
    match cleanup_local_artifact_cache(&cache_dir, LOCAL_ARTIFACT_CACHE_KEEP_TARGET_ARTIFACTS) {
        Ok(summary) if summary.total_removed() > 0 => {
            tracing::debug!(
                "Local artifact cache cleanup: removed {} old artifact(s), {} stale metadata file(s)",
                summary.removed_target_artifacts,
                summary.removed_target_metadata
            );
        }
        Ok(_) => {}
        Err(error) => {
            if task_tree.is_none() {
                output::warning(&format!("Local artifact cache cleanup skipped: {}", error));
            } else {
                tracing::warn!("Local artifact cache cleanup skipped: {}", error);
            }
        }
    }
    let git_commit_message = resolve_git_commit_message(&source_root);
    let git_dirty = executor.is_git_dirty().ok();

    if tako_config.container.is_some()
        || tako_config.image.is_some()
        || tako_config.compose.is_some()
    {
        let mut manifest = build_container_deploy_archive_manifest(
            &app_name,
            &env,
            "",
            tako_config.get_idle_timeout(&env),
            git_commit_message.clone(),
            git_dirty,
            description.as_deref(),
            tako_config.get_merged_vars(&env),
            tako_config.images.clone(),
            "app".into(),
            resolve_configured_workflow_run(&tako_config)?,
            tako_config.workflows.retention_ms,
        );
        manifest.container_image = tako_config.image.clone();
        manifest.container_options = tako_config.container_options.clone();
        manifest.sdk = container_release_sdk(&tako_config, &eff_app_dir, &source_root);
        if let Some(compose) = &tako_config.compose {
            if server_targets.len() != 1 {
                return Err("Compose deployments require exactly one target server".into());
            }
            manifest.release_kind = super::manifest::DeployReleaseKind::Compose;
            manifest.compose = Some(compose.clone());
        }
        let DeploymentBindings {
            storages: deploy_storages,
            ssl: deploy_ssl,
        } = deployment_bindings(&tako_config, &env)?;

        let (version, artifacts_by_target) = container::build_container_target_artifacts(
            &project_dir,
            &source_root,
            &cache_dir,
            manifest,
            &tako_config,
            &build_groups,
            task_tree.as_ref(),
        )
        .await?;

        drop(build_phase_timer);
        if let Some(phase) = phase {
            phase.finish("Built");
        }

        return Ok(BuildPhaseResult {
            version,
            manifest_main: "container".to_string(),
            deploy_storages,
            deploy_ssl,
            artifacts_by_target,
        });
    }

    let is_prebuilt = prebuilt::is_prebuilt(runtime_adapter, &tako_config);
    let version = if is_prebuilt {
        // The prebuilt release derives its version from the selected output.
        String::new()
    } else {
        resolve_deploy_version(&executor, &source_root).map_err(|e| e.to_string())?
    };
    let explicit_start = explicit_start_command(&tako_config);
    let mut build_preset = if explicit_start.is_some() {
        BuildPreset {
            name: "native artifact".to_string(),
            ..Default::default()
        }
    } else {
        let (preset, resolved_preset) = {
            let _t = output::timed(&format!("Resolve preset ref {preset_ref}"));
            if task_tree.is_none() {
                output::with_spinner_async(
                    "Resolving build preset",
                    "Build preset resolved",
                    crate::build::load_build_preset(&preset_ref),
                )
                .await
                .map_err(|e| e.to_string())?
            } else {
                crate::build::load_build_preset(&preset_ref)
                    .await
                    .map_err(|e| e.to_string())?
            }
        };
        tracing::debug!(
            "Resolved preset: {} (commit {})",
            resolved_preset.preset_ref,
            super::format::shorten_commit(&resolved_preset.commit)
        );
        preset
    };

    if explicit_start.is_none() {
        crate::build::apply_adapter_base_runtime_defaults(&mut build_preset, runtime_adapter)
            .map_err(|error| error.to_string())?;
    }
    tracing::debug!("Build preset: {}", build_preset.name);

    let manifest_main = if let Some(start) = &explicit_start {
        start[0].clone()
    } else if runtime_adapter == BuildAdapter::Go && tako_config.main.is_none() {
        build_preset.main.clone().unwrap_or_else(|| "app".into())
    } else if runtime_adapter == BuildAdapter::Bun
        && tako_config.preset.is_some()
        && tako_config.main.is_none()
        && let Some(main) = &build_preset.main
    {
        super::manifest::normalize_main_path(main, "build preset")?
    } else {
        resolve_deploy_main(
            &eff_app_dir,
            runtime_adapter,
            &tako_config,
            build_preset.main.as_deref(),
        )?
    };
    tracing::debug!(
        "{}",
        format_entry_point_summary(&eff_app_dir.join(&manifest_main),)
    );

    let env_idle_timeout = tako_config.get_idle_timeout(&env);
    let app_dir = project_dir
        .strip_prefix(&source_root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut runtime_env_vars = HashMap::new();
    if runtime_adapter.preset_group() == PresetGroup::Js {
        runtime_env_vars.insert(
            "TAKO_APP_ROOT".to_string(),
            tako_config.js_app_root().to_string(),
        );
    }

    let mut manifest = build_deploy_archive_manifest(
        &app_name,
        &env,
        &version,
        runtime_adapter.id(),
        tako_config.workflows.retention_ms,
        env_idle_timeout,
        git_commit_message.clone(),
        git_dirty,
        description.as_deref(),
        tako_config.get_merged_vars(&env),
        runtime_env_vars,
        tako_config.images.clone(),
        app_dir,
    );
    manifest.sdk = detect_release_sdk(runtime_adapter.id(), &eff_app_dir, &source_root);
    let DeploymentBindings {
        storages: deploy_storages,
        ssl: deploy_ssl,
    } = deployment_bindings(&tako_config, &env)?;

    let exclude_patterns = build_artifact_exclude_patterns(&tako_config);
    let asset_roots = build_asset_roots(&build_preset, &tako_config)?;

    if let Some(server_targets_summary) = format_server_targets_summary(&server_targets, false) {
        tracing::debug!("{}", server_targets_summary);
    }

    // A target needs the default worker table only if it serves a host without overrides.
    let server_workflow_targets = server_targets
        .iter()
        .map(|(name, target)| {
            let override_name = tako_config
                .servers
                .per_server
                .get(name)
                .filter(|server| server.workflows.is_some())
                .map(|_| name.as_str());
            (target.label(), override_name)
        })
        .collect::<BTreeSet<_>>();
    if is_prebuilt {
        let (version, artifacts_by_target) = prebuilt::package_prebuilt(
            &executor,
            &source_root,
            &eff_app_dir,
            &cache_dir,
            &mut manifest,
            &tako_config,
            &env,
            &build_groups,
            &server_workflow_targets,
            &exclude_patterns,
            &asset_roots,
            task_tree.as_ref(),
        )?;
        drop(build_phase_timer);
        if let Some(phase) = phase {
            phase.finish("Built");
        }
        return Ok(BuildPhaseResult {
            version,
            manifest_main,
            deploy_storages,
            deploy_ssl,
            artifacts_by_target,
        });
    }

    let compiler = native::compiler_identity(runtime_adapter, &eff_app_dir)?;
    // Every target builds from the same files that identify this release.
    let snapshot = native::build_tempdir(&source_root, "tako-native-inputs-")?;
    let workspace = snapshot.path().join("workspace");
    crate::build::create_workdir(&source_root, &workspace)
        .map_err(|error| format!("Snapshot native build source: {error}"))?;
    packaging::snapshot_native_runtime_files(
        &eff_app_dir,
        &workspace,
        &manifest.app_dir,
        &tako_config.build.include,
        &exclude_patterns,
    )?;
    let runtime_default_build = if explicit_start.is_some() {
        None
    } else {
        native_default_build(
            runtime_adapter,
            &workspace,
            &workspace.join(&manifest.app_dir),
            &tako_config.build,
        )
    };
    let resolved_stages = resolve_build_stages(
        &tako_config.build,
        &tako_config.build_stages,
        runtime_default_build.as_deref(),
    );
    let dependencies = if runtime_adapter == BuildAdapter::Bun {
        Some(
            crate::build::BunDependencies::read(&source_root, &workspace)
                .map_err(|error| format!("Fingerprint prepared Bun dependencies: {error}"))?,
        )
    } else {
        None
    };
    let source_hash = executor
        .compute_native_source_hash(&workspace)
        .map_err(|error| error.to_string())?;

    let build_invocation =
        uncached_build_invocation(runtime_adapter, &tako_config, &resolved_stages)?;

    let secret_names = if runtime_adapter == BuildAdapter::Bun {
        crate::build::secret_names(&project_dir, Some(&tako_config), Some(&env))
            .map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    let mut identity = serde_json::to_value(&(
        "native executable release",
        source_hash,
        &compiler.fingerprint,
        &manifest_main,
        &manifest.sdk,
        &resolved_stages,
        &asset_roots,
        &exclude_patterns,
        &tako_config,
        &env,
        dependencies
            .as_ref()
            .map(|dependencies| &dependencies.fingerprint),
        &build_invocation,
        &server_workflow_targets,
        &secret_names,
    ))
    .map_err(|error| error.to_string())?;
    identity.sort_all_objects();
    let identity = serde_json::to_vec(&identity).map_err(|error| error.to_string())?;
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(identity));
    let version = format!("{version}-native-{}", &hash[..12]);
    manifest.version.clone_from(&version);
    manifest
        .env_vars
        .insert("TAKO_BUILD".into(), version.clone());
    tracing::debug!("Executable build {version} with {}", compiler.fingerprint);

    let artifacts_by_target = build_target_artifacts(
        &project_dir,
        &source_root,
        &workspace,
        dependencies.as_ref(),
        &cache_dir,
        &mut manifest,
        &version,
        runtime_adapter,
        compiler.bun_version.as_deref(),
        &manifest_main,
        &tako_config,
        &env,
        &build_groups,
        &server_workflow_targets,
        &secret_names,
        &resolved_stages,
        &exclude_patterns,
        &asset_roots,
        task_tree.clone(),
    )
    .await?;

    drop(build_phase_timer);
    if let Some(phase) = phase {
        phase.finish("Built");
    }

    Ok(BuildPhaseResult {
        version,
        manifest_main: if runtime_adapter == BuildAdapter::Bun && explicit_start.is_none() {
            "bin/app".into()
        } else {
            manifest_main
        },
        deploy_storages,
        deploy_ssl,
        artifacts_by_target,
    })
}

/// Only a container built from this source with the SDK contract enabled has
/// a detectable SDK. A prebuilt image, a plain container, and a Compose
/// project say nothing about one.
pub(super) fn container_release_sdk(
    config: &TakoToml,
    app_dir: &Path,
    source_root: &Path,
) -> Option<tako_core::ReleaseSdk> {
    if config.container.is_none() || config.compose.is_some() || !config.container_options.sdk {
        return None;
    }
    detect_release_sdk("container", app_dir, source_root)
}

fn explicit_start_command(config: &TakoToml) -> Option<Vec<String>> {
    if config.start.is_empty() {
        None
    } else {
        Some(config.start.clone())
    }
}

pub(super) fn resolve_configured_workflow_run(
    config: &TakoToml,
) -> Result<Option<Vec<String>>, String> {
    let mut runs = Vec::new();
    if let Some(run) = &config.workflows.base.run {
        runs.push(run.clone());
    }
    for group in config.workflows.groups.values() {
        if let Some(run) = &group.run {
            runs.push(run.clone());
        }
    }

    match runs.len() {
        0 => Ok(None),
        1 => Ok(Some(runs.remove(0))),
        _ => {
            Err("Container workflow releases support one workflow run command for now".to_string())
        }
    }
}

pub(super) fn build_artifact_exclude_patterns(config: &TakoToml) -> Vec<String> {
    if !config.build_stages.is_empty() {
        let mut patterns = Vec::new();
        for stage in &config.build_stages {
            for exclude in &stage.exclude {
                match &stage.cwd {
                    Some(cwd) if !cwd.is_empty() && cwd != "." => {
                        patterns.push(format!("{}/{}", cwd.trim_end_matches('/'), exclude));
                    }
                    _ => {
                        patterns.push(exclude.clone());
                    }
                }
            }
        }
        return patterns;
    }
    config.build.exclude.clone()
}

fn native_default_build(
    runtime: BuildAdapter,
    workspace: &Path,
    app: &Path,
    config: &crate::config::BuildConfig,
) -> Option<String> {
    // An explicit install stage may prepare the package or its build script.
    let installs = config
        .install
        .as_deref()
        .is_some_and(|command| !command.trim().is_empty());
    if runtime == BuildAdapter::Bun && !installs && !bun_default_build_needed(workspace, app) {
        return None;
    }
    tako_runtime::runtime_def_for(runtime.id(), Some(app)).and_then(|def| def.preset.build)
}

fn bun_default_build_needed(workspace: &Path, app: &Path) -> bool {
    for directory in app.ancestors().take_while(|dir| dir.starts_with(workspace)) {
        let package = match std::fs::read_to_string(directory.join("package.json")) {
            Ok(package) => package,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        let package: serde_json::Value =
            match jsonc_parser::parse_to_serde_value(&package, &Default::default()) {
                Ok(package) => package,
                // Let Bun diagnose an invalid manifest while executing the stage.
                Err(_) => return true,
            };
        return !package.is_object() || package["scripts"]["build"].is_string();
    }
    false
}

fn uncached_build_invocation(
    runtime: BuildAdapter,
    config: &TakoToml,
    stages: &[crate::config::BuildStage],
) -> Result<Option<String>, String> {
    // Bun's default build stage can execute a project script with access to
    // inherited environment and files outside the workspace.
    let runs_project_commands = runtime == BuildAdapter::Bun && !stages.is_empty()
        || !config.build_stages.is_empty()
        || [&config.build.run, &config.build.install]
            .into_iter()
            .flatten()
            .any(|command| !command.trim().is_empty());
    runs_project_commands
        .then(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos().to_string())
        })
        .transpose()
        .map_err(|error| error.to_string())
}

pub(super) fn build_asset_roots(
    preset: &BuildPreset,
    config: &TakoToml,
) -> Result<Vec<String>, String> {
    let mut merged = Vec::new();
    for root in preset.assets.iter().chain(config.assets.iter()) {
        let normalized = normalize_asset_root(root)?;
        if !merged.contains(&normalized) {
            merged.push(normalized);
        }
    }
    Ok(merged)
}

pub(super) fn normalize_asset_root(asset_root: &str) -> Result<String, String> {
    let trimmed = asset_root.trim();
    if trimmed.is_empty() {
        return Err("Configured assets entry cannot be empty".to_string());
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!(
            "Configured assets entry '{}' must be relative to project root",
            asset_root
        ));
    }

    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "Configured assets entry '{}' must not contain '..'",
            asset_root
        ));
    }

    Ok(trimmed.replace('\\', "/"))
}
#[cfg(test)]
mod tests;
