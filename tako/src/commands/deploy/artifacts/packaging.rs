use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use tako_core::native_release::{NativeRelease, NativeTarget};

use crate::build::BuildAdapter;
use crate::config::{BuildStage, TakoToml};
use crate::output;

use super::super::cache::{
    ArtifactCachePaths, artifact_cache_paths, artifact_cache_paths_for_manifest,
    artifact_cache_temp_path, load_valid_cached_artifact, persist_cached_artifact,
    remove_cached_artifact_files,
};
use super::super::format::{
    format_artifact_ready_message, format_path_relative_to, format_prepare_artifact_message,
    format_size,
};
use super::super::manifest::{DeployArchiveManifest, detect_release_sdk};
use super::super::task_tree::{ArtifactBuildGroup, DeployTaskTreeController};
use super::native::{executable_paths, generate_js, install_js_dependencies, release_roles};
use super::{copy_dir_contents, run_local_build};

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_target_artifacts(
    project_dir: &Path,
    source_root: &Path,
    cache_dir: &Path,
    manifest: &mut DeployArchiveManifest,
    version: &str,
    runtime: BuildAdapter,
    main: &str,
    config: &TakoToml,
    env: &str,
    target_groups: &[ArtifactBuildGroup],
    server_workflow_targets: &BTreeSet<(String, Option<&str>)>,
    secret_names: &[String],
    stages: &[BuildStage],
    excludes: &[String],
    assets: &[String],
    package_manager: Option<&str>,
    task_tree: Option<DeployTaskTreeController>,
) -> Result<HashMap<String, PathBuf>, String> {
    let inputs = serde_json::to_vec(manifest).map_err(|error| error.to_string())?;
    let mut artifacts = HashMap::new();
    for group in target_groups {
        let label = &group.build_target_label;
        let target = [
            NativeTarget::LinuxX86_64Glibc,
            NativeTarget::LinuxAarch64Glibc,
        ]
        .into_iter()
        .find(|target| target.label() == label)
        .ok_or_else(|| format!("Unsupported executable target '{label}'"))?;
        let cache_paths =
            artifact_cache_paths_for_manifest(cache_dir, version, Some(label), &inputs);

        let cached = match load_valid_cached_artifact(&cache_paths) {
            Ok(cached) => cached,
            Err(error) => {
                tracing::warn!("Invalid artifact cache for {label}: {error}");
                remove_cached_artifact_files(&cache_paths);
                None
            }
        };
        if let Some(cached) = cached {
            tracing::debug!(
                "Executable build cache hit for {label}: {} ({})",
                cached.path.display(),
                format_size(cached.size_bytes)
            );
            if let Some(tree) = &task_tree {
                tree.skip_build_step(label, "build-artifact", "Cached");
                tree.skip_build_step(label, "package-artifact", "Cached");
                tree.append_cached_artifact_step(label, Some(format_size(cached.size_bytes)));
                tree.succeed_build_target(label, Some(format_size(cached.size_bytes)));
            }
        } else {
            if let Some(tree) = &task_tree {
                tree.mark_build_step_running(label, "build-artifact");
            } else {
                output::bullet(&format!("Building executable release for {label}"));
            }
            let result = (|| {
                let _timer = output::timed(&format!("Native executable build ({label})"));
                let directory = tempfile::Builder::new()
                    .prefix("native-build-")
                    .tempdir_in(cache_dir.parent().ok_or("Invalid artifact cache path")?)
                    .map_err(|error| error.to_string())?;
                let workspace = directory.path().join("workspace");
                crate::build::create_workdir(source_root, &workspace)
                    .map_err(|error| error.to_string())?;
                let app = workspace.join(&manifest.app_dir);
                if runtime == BuildAdapter::Bun {
                    install_js_dependencies(&workspace, &app, package_manager)?;
                    manifest.sdk = detect_release_sdk(runtime.id(), &app, &workspace);
                    generate_js(&app, config, env, secret_names)?;
                }
                let go_env = match (runtime, target) {
                    (BuildAdapter::Go, NativeTarget::LinuxX86_64Glibc) => &[
                        ("GOOS", "linux"),
                        ("GOARCH", "amd64"),
                        ("GOAMD64", "v1"),
                        ("CGO_ENABLED", "0"),
                    ][..],
                    (BuildAdapter::Go, NativeTarget::LinuxAarch64Glibc) => &[
                        ("GOOS", "linux"),
                        ("GOARCH", "arm64"),
                        ("GOARM64", "v8.0"),
                        ("CGO_ENABLED", "0"),
                    ][..],
                    _ => &[],
                };
                let mut envs = vec![("TAKO_BUILD_TARGET", label.as_str())];
                envs.extend_from_slice(go_env);
                let go_flags = super::native::go_build_flags();
                if runtime == BuildAdapter::Go {
                    envs.push(("GOFLAGS", go_flags.as_str()));
                }
                run_local_build(&workspace, source_root, project_dir, stages, &envs)?;
                let worker_configurations = server_workflow_targets
                    .iter()
                    .filter_map(|(worker_target, name)| (worker_target == label).then_some(*name))
                    .collect::<Vec<_>>();
                let native = release_roles(
                    &workspace,
                    &app,
                    &manifest.app_dir,
                    config,
                    env,
                    runtime,
                    main,
                    target,
                    &worker_configurations,
                )?;
                manifest.native = Some(native);
                if let Some(tree) = &task_tree {
                    tree.succeed_build_step(label, "build-artifact", None);
                    tree.mark_build_step_running(label, "package-artifact");
                }
                stage_native_release(
                    &workspace,
                    &directory.path().join("release"),
                    manifest,
                    &config.build.include,
                    excludes,
                    assets,
                    &cache_paths,
                )
            })();
            match result {
                Ok(size) => {
                    tracing::debug!("Executable artifact for {label}: {}", format_size(size));
                    if let Some(tree) = &task_tree {
                        tree.succeed_build_step(label, "package-artifact", Some(format_size(size)));
                        tree.succeed_build_target(label, Some(format_size(size)));
                    }
                }
                Err(error) => {
                    if let Some(tree) = &task_tree {
                        tree.fail_build_target(label, &error);
                        tree.cancel_pending_build_children(label);
                    }
                    return Err(format!("Build executable for {label}: {error}"));
                }
            }
        }
        for host_target in &group.target_labels {
            artifacts.insert(host_target.clone(), cache_paths.artifact_path.clone());
        }
    }
    Ok(artifacts)
}

fn stage_native_release(
    workspace: &Path,
    staging: &Path,
    manifest: &DeployArchiveManifest,
    includes: &[String],
    excludes: &[String],
    assets: &[String],
    cache_paths: &ArtifactCachePaths,
) -> Result<u64, String> {
    let app = workspace.join(&manifest.app_dir);
    let destination = staging.join(&manifest.app_dir);
    std::fs::create_dir_all(&destination).map_err(|error| error.to_string())?;
    let matcher = crate::build::compile_patterns(&destination, excludes, "exclude")
        .map_err(|error| error.to_string())?;
    let should_exclude = |path: &Path| {
        matcher
            .as_ref()
            .is_some_and(|matcher| matcher.matched_path_or_any_parents(path, false).is_ignore())
    };
    if !includes.is_empty() {
        crate::build::copy_build_files(&app, &destination, includes, should_exclude)
            .map_err(|error| error.to_string())?;
    }
    for asset in std::iter::once("public").chain(
        assets
            .iter()
            .map(String::as_str)
            .filter(|path| *path != "public"),
    ) {
        if asset == "public"
            && !app.join(asset).is_dir()
            && !assets.iter().any(|path| path == "public")
        {
            continue;
        }
        if crate::build::should_workdir_force_exclude(
            Path::new(&manifest.app_dir).join(asset).as_path(),
        ) {
            return Err(format!(
                "Asset directory '{asset}' is excluded from release archives"
            ));
        }
        let source = tako_core::native_release::resolve_release_path(&app, asset)?;
        if !source.is_dir() {
            return Err(format!(
                "Configured asset directory '{asset}' is missing after build"
            ));
        }
        let target = destination.join(asset);
        crate::build::copy_build_files(&source, &target, &[], should_exclude)
            .map_err(|error| error.to_string())?;
        if asset != "public" {
            crate::build::copy_build_files(
                &source,
                &destination.join("public"),
                &[],
                should_exclude,
            )
            .map_err(|error| error.to_string())?;
        }
    }

    let native: &NativeRelease = manifest
        .native
        .as_ref()
        .ok_or("Missing native executable contract")?;
    for relative in executable_paths(native) {
        if crate::build::should_workdir_force_exclude(&relative) {
            return Err(format!(
                "Executable '{}' is excluded from release archives",
                relative.display()
            ));
        }
        let source = tako_core::native_release::resolve_release_path(
            workspace,
            relative.to_str().ok_or("Executable path must be UTF-8")?,
        )?;
        let file = staging.join(relative);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::copy(source, file).map_err(|error| error.to_string())?;
    }
    native.validate(staging)?;
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    std::fs::write(staging.join("app.json"), bytes).map_err(|error| error.to_string())?;
    package_target_artifact(
        staging,
        &destination,
        &[],
        &[],
        &[],
        cache_paths,
        native.target.label(),
    )
}

pub(super) async fn build_container_target_artifacts(
    project_dir: &Path,
    source_root: &Path,
    cache_dir: &Path,
    app_manifest_bytes: &[u8],
    version: &str,
    target_groups: &[ArtifactBuildGroup],
    task_tree: Option<DeployTaskTreeController>,
) -> Result<HashMap<String, PathBuf>, String> {
    let mut artifacts = HashMap::new();

    for target_group in target_groups.iter().cloned() {
        let tree_target_label = target_group
            .display_target_label
            .as_deref()
            .unwrap_or("shared target")
            .to_string();
        let build_dir = project_dir.join(".tako/build");
        crate::build::cleanup_workdir(&build_dir);

        if let Some(task_tree) = &task_tree {
            task_tree.mark_build_step_running(&tree_target_label, "package-artifact");
        } else {
            output::bullet(&format_prepare_artifact_message(
                target_group.display_target_label.as_deref(),
            ));
        }

        let result = (|| -> Result<u64, String> {
            crate::build::create_workdir(source_root, &build_dir)
                .map_err(|e| format!("Failed to create container build context: {e}"))?;
            std::fs::write(build_dir.join("app.json"), app_manifest_bytes)
                .map_err(|e| format!("Failed to write app.json: {e}"))?;

            let target_label_for_path =
                (target_groups.len() > 1).then_some(target_group.cache_target_label.as_str());
            let cache_paths = artifact_cache_paths(cache_dir, version, target_label_for_path);
            package_target_artifact(
                &build_dir,
                &build_dir,
                &[],
                &["**/*".to_string()],
                &[],
                &cache_paths,
                &target_group.build_target_label,
            )?;
            cache_paths
                .artifact_path
                .metadata()
                .map_err(|e| format!("Failed to read artifact metadata: {e}"))
                .map(|metadata| metadata.len())
        })();

        crate::build::cleanup_workdir(&build_dir);
        let artifact_size = match result {
            Ok(size) => size,
            Err(error) => {
                if let Some(task_tree) = &task_tree {
                    task_tree.fail_build_step(
                        &tree_target_label,
                        "package-artifact",
                        error.clone(),
                    );
                    task_tree.fail_build_target(&tree_target_label, error.clone());
                }
                return Err(error);
            }
        };

        let target_label_for_path =
            (target_groups.len() > 1).then_some(target_group.cache_target_label.as_str());
        let cache_paths = artifact_cache_paths(cache_dir, version, target_label_for_path);
        for target_label in &target_group.target_labels {
            artifacts.insert(target_label.clone(), cache_paths.artifact_path.clone());
        }
        if let Some(task_tree) = &task_tree {
            task_tree.succeed_build_step(
                &tree_target_label,
                "package-artifact",
                Some(format_size(artifact_size)),
            );
            task_tree.succeed_build_target(&tree_target_label, Some(format_size(artifact_size)));
        }
        tracing::debug!(
            "{}",
            format_artifact_ready_message(
                target_group.display_target_label.as_deref(),
                &format_path_relative_to(project_dir, &cache_paths.artifact_path),
                &format_size(artifact_size),
            )
        );
    }

    Ok(artifacts)
}

pub(super) fn merge_assets_locally(
    workspace_root: &Path,
    asset_roots: &[String],
) -> Result<(), String> {
    if asset_roots.is_empty() {
        return Ok(());
    }

    if !workspace_root.is_dir() {
        return Err(format!(
            "App directory '{}' does not exist inside build workspace",
            workspace_root.display()
        ));
    }

    let public_dir = workspace_root.join("public");
    std::fs::create_dir_all(&public_dir)
        .map_err(|e| format!("Failed to create {}: {e}", public_dir.display()))?;

    for asset_root in asset_roots {
        if asset_root == "public" {
            continue;
        }
        let src = workspace_root.join(asset_root);
        if !src.is_dir() {
            return Err(format!(
                "Configured asset directory '{}' not found after build.",
                asset_root
            ));
        }
        copy_dir_contents(&src, &public_dir)?;
    }

    Ok(())
}

pub(super) fn package_target_artifact(
    workspace: &Path,
    app_dir: &Path,
    asset_roots: &[String],
    include_patterns: &[String],
    exclude_patterns: &[String],
    cache_paths: &ArtifactCachePaths,
    target_label: &str,
) -> Result<u64, String> {
    merge_assets_locally(app_dir, asset_roots)?;

    let artifact_temp_path = artifact_cache_temp_path(&cache_paths.artifact_path)?;
    let artifact_size = crate::build::create_workdir_archive(
        workspace,
        &artifact_temp_path,
        include_patterns,
        exclude_patterns,
    )
    .map_err(|e| format!("Failed to create artifact for {}: {}", target_label, e))?;
    tracing::debug!(
        "Artifact size for {}: {}",
        target_label,
        format_size(artifact_size)
    );

    if let Err(error) = persist_cached_artifact(&artifact_temp_path, cache_paths, artifact_size) {
        let _ = std::fs::remove_file(&artifact_temp_path);
        let _ = std::fs::remove_file(&cache_paths.metadata_path);
        return Err(format!(
            "Failed to persist cached artifact for {}: {}",
            target_label, error
        ));
    }

    Ok(artifact_size)
}
