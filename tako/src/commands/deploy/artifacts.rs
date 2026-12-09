mod local_build;
mod native;
mod packaging;

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};

use crate::build::{BuildAdapter, BuildExecutor, BuildPreset, PresetGroup};
use crate::config::TakoToml;
use crate::output;

use super::BuildPhaseResult;
use super::cache::cleanup_local_artifact_cache;
use super::format::{
    format_entry_point_summary, format_runtime_summary, format_server_targets_summary,
};
use super::manifest::{
    build_container_deploy_archive_manifest, build_deploy_archive_manifest, decrypt_deploy_secrets,
    detect_release_sdk, resolve_deploy_main, resolve_deploy_version, resolve_git_commit_message,
};
use super::task_tree::{ArtifactBuildGroup, DeployTaskTreeController};

pub(super) const LOCAL_ARTIFACT_CACHE_KEEP_TARGET_ARTIFACTS: usize = 90;

use local_build::{copy_dir_contents, resolve_build_stages, run_local_build};

use packaging::{build_container_target_artifacts, build_target_artifacts};

#[derive(Default)]
struct DeploymentBindings {
    runtime_credentials: HashMap<String, String>,
    storages: HashMap<String, tako_core::StorageBinding>,
    backup: Option<tako_core::BackupBinding>,
    ssl: tako_core::SslBinding,
}

fn deployment_bindings(
    config: &TakoToml,
    secrets: &crate::config::SecretsStore,
    env: &str,
    project: &Path,
    configure: bool,
) -> Result<DeploymentBindings, String> {
    let provider = config.get_ssl_provider(env);
    if !configure {
        // The server checks routes/provider and retains its provisioned secrets.
        return Ok(DeploymentBindings {
            ssl: tako_core::SslBinding {
                provider,
                cloudflare_api_token: None,
            },
            ..Default::default()
        });
    }
    Ok(DeploymentBindings {
        runtime_credentials: crate::commands::credentials::decrypt_runtime_credentials(
            env,
            secrets,
            Some(project),
        )
        .map_err(|e| e.to_string())?,
        storages: crate::commands::storage::decrypt_storage_bindings(
            env,
            config,
            secrets,
            Some(project),
        )
        .map_err(|e| e.to_string())?,
        backup: crate::commands::storage::decrypt_backup_binding(
            env,
            config,
            secrets,
            Some(project),
        )
        .map_err(|e| e.to_string())?,
        ssl: crate::commands::credentials::decrypt_ssl_binding(
            env,
            provider,
            &config.get_routes(env).unwrap_or_default(),
            secrets,
            Some(project),
        )
        .map_err(|e| e.to_string())?,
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
    secrets: crate::config::SecretsStore,
    configure_bindings: bool,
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
    let version = resolve_deploy_version(&executor, &source_root).map_err(|e| e.to_string())?;
    let git_commit_message = resolve_git_commit_message(&source_root);
    let git_dirty = executor.is_git_dirty().ok();
    tracing::debug!("Version: {}", version);

    if tako_config.container.is_some()
        || tako_config.image.is_some()
        || tako_config.compose.is_some()
    {
        let container_file = tako_config.container.as_deref().unwrap_or_default();
        let env_idle_timeout = tako_config.get_idle_timeout(&env);
        let app_dir = project_dir
            .strip_prefix(&source_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut manifest = build_container_deploy_archive_manifest(
            &app_name,
            &env,
            &version,
            container_file,
            env_idle_timeout,
            git_commit_message.clone(),
            git_dirty,
            description.as_deref(),
            tako_config.get_merged_vars(&env),
            secrets.get_env(&env),
            tako_config.images.clone(),
            app_dir,
            resolve_configured_workflow_run(&tako_config)?,
            tako_config.workflows.retention_ms,
        );
        manifest.container_file = tako_config.container.clone();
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
        let deploy_secrets = decrypt_deploy_secrets(&env, &secrets, Some(&project_dir))
            .map_err(|e| e.to_string())?;
        let DeploymentBindings {
            runtime_credentials: deploy_runtime_credentials,
            storages: deploy_storages,
            backup: deploy_backup,
            ssl: deploy_ssl,
        } = deployment_bindings(
            &tako_config,
            &secrets,
            &env,
            &project_dir,
            configure_bindings,
        )?;

        let app_json_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        let artifacts_by_target = build_container_target_artifacts(
            &project_dir,
            &source_root,
            &cache_dir,
            &app_json_bytes,
            &version,
            &build_groups,
            task_tree.clone(),
        )
        .await?;

        drop(build_phase_timer);
        if let Some(phase) = phase {
            phase.finish("Built");
        }

        return Ok(BuildPhaseResult {
            version,
            manifest_main: "container".to_string(),
            deploy_secrets,
            deploy_runtime_credentials,
            deploy_storages,
            deploy_ssl,
            deploy_backup,
            use_unified_target_process: true,
            artifacts_by_target,
        });
    }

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

    let plugin_ctx = tako_runtime::PluginContext {
        project_dir: &eff_app_dir,
        package_manager: tako_config.package_manager.as_deref(),
    };
    if explicit_start.is_none() {
        crate::build::apply_adapter_base_runtime_defaults(
            &mut build_preset,
            runtime_adapter,
            Some(&plugin_ctx),
        )
        .map_err(|e| e.to_string())?;
    }
    tracing::debug!("Build preset: {}", build_preset.name);
    tracing::debug!("{}", format_runtime_summary(&build_preset.name, None));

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
    let runtime_proj_root =
        tako_runtime::find_runtime_project_root(runtime_adapter.id(), &project_dir);
    let deploy_pm = tako_config
        .package_manager
        .clone()
        .or_else(|| tako_runtime::read_package_manager_spec(&eff_app_dir))
        .or_else(|| tako_runtime::read_package_manager_spec(&runtime_proj_root))
        .or_else(|| {
            tako_runtime::detect_package_manager(&eff_app_dir).map(|pm| pm.id().to_string())
        })
        .or_else(|| {
            tako_runtime::detect_package_manager(&runtime_proj_root).map(|pm| pm.id().to_string())
        });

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
        secrets.get_env(&env),
        tako_config.images.clone(),
        app_dir,
    );
    manifest.sdk = detect_release_sdk(runtime_adapter.id(), &eff_app_dir, &source_root);
    let deploy_secrets =
        decrypt_deploy_secrets(&env, &secrets, Some(&project_dir)).map_err(|e| e.to_string())?;
    let DeploymentBindings {
        runtime_credentials: deploy_runtime_credentials,
        storages: deploy_storages,
        backup: deploy_backup,
        ssl: deploy_ssl,
    } = deployment_bindings(
        &tako_config,
        &secrets,
        &env,
        &project_dir,
        configure_bindings,
    )?;

    let runtime_default_build = if explicit_start.is_some() {
        None
    } else {
        tako_runtime::runtime_def_for(runtime_adapter.id(), Some(&plugin_ctx))
            .and_then(|def| def.preset.build)
    };
    let resolved_stages = resolve_build_stages(
        &tako_config.build,
        &tako_config.build_stages,
        &build_preset,
        runtime_default_build.as_deref(),
    );

    let exclude_patterns = build_artifact_exclude_patterns(&build_preset, &tako_config);
    let asset_roots = build_asset_roots(&build_preset, &tako_config)?;

    if let Some(server_targets_summary) = format_server_targets_summary(&server_targets, false) {
        tracing::debug!("{}", server_targets_summary);
    }

    let compiler = native::compiler_identity(
        runtime_adapter,
        tako_config.runtime_version_pin.as_deref(),
        &eff_app_dir,
    )?;
    let source_hash = executor
        .compute_source_hash(&source_root)
        .map_err(|error| error.to_string())?;
    let package_manager_version = if runtime_adapter == BuildAdapter::Bun {
        Some(native::package_manager_identity(
            &runtime_proj_root,
            deploy_pm.as_deref(),
        )?)
    } else {
        None
    };
    let server_workflow_targets = server_targets
        .iter()
        .filter(|(name, _)| {
            tako_config
                .servers
                .per_server
                .get(name)
                .is_some_and(|server| server.workflows.is_some())
        })
        .map(|(name, target)| (name.as_str(), target.label()))
        .collect::<BTreeMap<_, _>>();
    let mut identity = serde_json::to_value(&(
        "native executable contract 1",
        source_hash,
        &compiler,
        &manifest_main,
        &manifest.sdk,
        &resolved_stages,
        &asset_roots,
        &exclude_patterns,
        &tako_config,
        &env,
        &deploy_pm,
        &package_manager_version,
        &server_workflow_targets,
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
    tracing::debug!("Executable build {version} with {}", compiler.trim());

    let artifacts_by_target = build_target_artifacts(
        &project_dir,
        &source_root,
        &cache_dir,
        &mut manifest,
        &version,
        runtime_adapter,
        &manifest_main,
        &tako_config,
        &env,
        &build_groups,
        &server_workflow_targets,
        &resolved_stages,
        &exclude_patterns,
        &asset_roots,
        deploy_pm.as_deref(),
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
        deploy_secrets,
        deploy_runtime_credentials,
        deploy_storages,
        deploy_ssl,
        deploy_backup,
        use_unified_target_process: false,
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

#[cfg(test)]
pub(super) fn build_artifact_include_patterns(config: &TakoToml) -> Vec<String> {
    // Stage `include` patterns are additive — they specify build outputs to
    // keep alongside the app's own files, not an exclusive filter.  The workdir
    // is already gitignore-filtered, so we include everything.
    if !config.build_stages.is_empty() {
        return vec!["**/*".to_string()];
    }
    if !config.build.include.is_empty() {
        return config.build.include.clone();
    }
    vec!["**/*".to_string()]
}

#[cfg(test)]
pub(super) fn should_report_artifact_include_patterns(include_patterns: &[String]) -> bool {
    if include_patterns.is_empty() {
        return false;
    }
    !(include_patterns.len() == 1 && include_patterns[0] == "**/*")
}

pub(super) fn build_artifact_exclude_patterns(
    _preset: &BuildPreset,
    config: &TakoToml,
) -> Vec<String> {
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
