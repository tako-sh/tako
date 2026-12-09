use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use sha2::{Digest, Sha256};

use super::super::cache::{artifact_cache_paths, load_valid_cached_artifact};
use super::super::format::{
    format_artifact_ready_message, format_build_plan_target_label, format_path_relative_to,
    format_prepare_artifact_message, format_size,
};
use super::super::manifest::DeployArchiveManifest;
use super::super::task_tree::{ArtifactBuildGroup, DeployTaskTreeController};
use super::native::build_tempdir;
use super::packaging::{package_target_artifact, write_archive_manifest};
use crate::build::{BuildExecutor, copy_build_files, fingerprint_artifact_files};
use crate::config::TakoToml;
use crate::output;

pub(super) async fn build_container_target_artifacts(
    project: &Path,
    source_root: &Path,
    cache_dir: &Path,
    manifest: DeployArchiveManifest,
    config: &TakoToml,
    groups: &[ArtifactBuildGroup],
    tree: Option<&DeployTaskTreeController>,
) -> Result<(String, HashMap<String, PathBuf>), String> {
    let inputs = build_tempdir(project, "tako-container-inputs-")?;
    let selected = inputs.path().join("app");
    std::fs::create_dir(&selected).map_err(|e| e.to_string())?;
    if !config.build.include.is_empty() {
        copy_build_files(project, &selected, &config.build.include, |_| false)
            .map_err(|e| format!("Package build.include files: {e}"))?;
    }

    // Every architecture builds the same Dockerfile context. Docker applies its
    // own ignore file within the existing Tako workspace exclusions.
    let context = inputs.path().join("context");
    if config.container.is_some() {
        crate::build::create_workdir(project, &context)
            .map_err(|e| format!("Prepare local Dockerfile context: {e}"))?;
    }

    let mut staged = Vec::new();
    let mut identities = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        let label = format_build_plan_target_label(group);
        if let Some(tree) = tree {
            tree.mark_build_target_running(&label);
            tree.mark_build_step_running(&label, "build-artifact");
        } else {
            output::bullet(&format_prepare_artifact_message(
                group.display_target_label.as_deref(),
            ));
        }
        let result = async {
            let platform = match group.build_target_label.as_str() {
                "linux-x86_64-glibc" => "linux/amd64",
                "linux-aarch64-glibc" => "linux/arm64",
                other => return Err(format!("Unsupported container build target '{other}'")),
            };
            let stage = build_tempdir(project, "tako-container-release-")?;
            let mut target = manifest.clone();
            let app = stage.path().join("app");
            if index + 1 == groups.len() {
                std::fs::rename(&selected, &app).map_err(|e| e.to_string())?;
            } else {
                std::fs::create_dir(&app).map_err(|e| e.to_string())?;
                copy_build_files(&selected, &app, &[], |_| false).map_err(|e| e.to_string())?;
            }
            if let Some(compose) = &target.compose {
                tako_compose::package_compose_images(
                    project,
                    source_root,
                    compose,
                    platform,
                    &target.env_vars,
                    stage.path(),
                )
                .await?;
            } else if let Some(file) = &config.container {
                target.container_image_id =
                    Some(build_dockerfile(&context, file, platform, stage.path()).await?);
            }
            // Archives carry regular files. A standalone image with no runtime
            // files runs at the existing release root.
            if std::fs::read_dir(&app)
                .map_err(|e| e.to_string())?
                .next()
                .is_none()
            {
                target.app_dir.clear();
            }
            let files = fingerprint_artifact_files(&app).map_err(|e| e.to_string())?;
            let mut identity = serde_json::to_value((&target, files)).map_err(|e| e.to_string())?;
            identity.sort_all_objects();
            identities.insert(&group.cache_target_label, identity);
            Ok((stage, target))
        }
        .await;
        let (stage, target) = result.inspect_err(|e| {
            if let Some(tree) = tree {
                tree.fail_build_step(&label, "build-artifact", e.clone());
                tree.fail_build_target(&label, e.clone());
                tree.cancel_pending_build_children(&label);
            }
        })?;
        if let Some(tree) = tree {
            tree.succeed_build_step(&label, "build-artifact", None);
        }
        staged.push((group, stage, target));
    }

    let identity = serde_json::to_vec(&identities).map_err(|e| e.to_string())?;
    let digest = hex::encode(Sha256::digest(identity));
    let base = BuildExecutor::new(project)
        .generate_version(Some(&digest))
        .map_err(|e| e.to_string())?;
    let version = format!("{base}-image-{}", &digest[..16]);
    let mut artifacts = HashMap::new();
    for (group, stage, mut target) in staged {
        let label = format_build_plan_target_label(group);
        target.version.clone_from(&version);
        target.env_vars.insert("TAKO_BUILD".into(), version.clone());
        let cache = artifact_cache_paths(cache_dir, &version, Some(&group.cache_target_label));
        if let Some(tree) = tree {
            tree.mark_build_step_running(&label, "package-artifact");
        }
        let result = (|| {
            if let Some(cached) = load_valid_cached_artifact(&cache).unwrap_or_else(|e| {
                tracing::warn!("Rebuilding invalid container archive cache: {e}");
                None
            }) {
                return Ok(cached.size_bytes);
            }
            write_archive_manifest(stage.path(), &target)?;
            package_target_artifact(stage.path(), &cache, &label)
        })();
        let size = result.inspect_err(|e| {
            if let Some(tree) = tree {
                tree.fail_build_step(&label, "package-artifact", e.clone());
                tree.fail_build_target(&label, e.clone());
                tree.cancel_pending_build_children(&label);
            }
        })?;
        if size > tako_core::MAX_RELEASE_ARTIFACT_BYTES {
            return Err(format!(
                "Container release is {}. The upload limit is {}. Publish large images to a registry and reference them by digest.",
                format_size(size),
                format_size(tako_core::MAX_RELEASE_ARTIFACT_BYTES)
            ));
        }
        for target in &group.target_labels {
            artifacts.insert(target.clone(), cache.artifact_path.clone());
        }
        if let Some(tree) = tree {
            tree.succeed_build_step(&label, "package-artifact", Some(format_size(size)));
            tree.succeed_build_target(&label, Some(format_size(size)));
        }
        tracing::debug!(
            "{}",
            format_artifact_ready_message(
                group.display_target_label.as_deref(),
                &format_path_relative_to(project, &cache.artifact_path),
                &format_size(size)
            )
        );
    }
    Ok((version, artifacts))
}

async fn build_dockerfile(
    context: &Path,
    file: &str,
    platform: &str,
    staging: &Path,
) -> Result<String, String> {
    let archive = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut log = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut command = tokio::process::Command::new("docker");
    command
        .current_dir(context)
        .args([
            "buildx",
            "build",
            "--platform",
            platform,
            "--provenance=false",
            "--output",
            "type=docker,dest=-",
            "--file",
            file,
            ".",
        ])
        .stdin(Stdio::null())
        .stdout(archive.reopen().map_err(|e| e.to_string())?)
        .stderr(log.try_clone().map_err(|e| e.to_string())?)
        .kill_on_drop(true);
    let status = command
        .status()
        .await
        .map_err(|e| format!("Run Docker Buildx on the deploy machine: {e}"))?;
    if !status.success() {
        let size = log.metadata().map_err(|e| e.to_string())?.len();
        log.seek(SeekFrom::Start(size.saturating_sub(8192)))
            .map_err(|e| e.to_string())?;
        let mut tail = Vec::new();
        log.read_to_end(&mut tail).map_err(|e| e.to_string())?;
        return Err(format!(
            "Docker build failed for {platform} ({status}): {}",
            String::from_utf8_lossy(&tail).trim()
        ));
    }
    let platform = platform.to_owned();
    let staging = staging.to_path_buf();
    tokio::task::spawn_blocking(move || {
        tako_compose::image_bundle::stage_archive(archive.path(), &platform, &staging)
    })
    .await
    .map_err(|e| e.to_string())?
}
