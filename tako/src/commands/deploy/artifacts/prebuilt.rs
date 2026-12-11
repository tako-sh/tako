use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tako_core::native_release::NativeTarget;

use crate::build::{BuildAdapter, BuildExecutor, fingerprint_artifact_files};
use crate::config::TakoToml;
use crate::output;

use super::super::cache::{
    artifact_cache_paths_for_manifest, load_valid_cached_artifact, remove_cached_artifact_files,
};
use super::super::format::format_size;
use super::super::manifest::DeployArchiveManifest;
use super::super::task_tree::{ArtifactBuildGroup, DeployTaskTreeController};
use super::native::{build_tempdir, release_roles};
use super::packaging::{package_target_artifact, stage_native_payload, write_archive_manifest};

pub(super) fn is_prebuilt(runtime: BuildAdapter, config: &TakoToml) -> bool {
    runtime == BuildAdapter::Unknown
        && config.container.is_none()
        && config.image.is_none()
        && config.compose.is_none()
        && !config.start.is_empty()
        && config.build_stages.is_empty()
        && [&config.build.run, &config.build.install]
            .into_iter()
            .flatten()
            .all(|command| command.trim().is_empty())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn package_prebuilt(
    executor: &BuildExecutor,
    source_root: &Path,
    app: &Path,
    cache_dir: &Path,
    manifest: &mut DeployArchiveManifest,
    config: &TakoToml,
    env: &str,
    groups: &[ArtifactBuildGroup],
    server_workflow_targets: &BTreeSet<(String, Option<&str>)>,
    excludes: &[String],
    assets: &[String],
    task_tree: Option<&DeployTaskTreeController>,
) -> Result<(String, HashMap<String, PathBuf>), String> {
    let [group] = groups else {
        return Err(
            "A prebuilt native executable can serve one Linux target. Configure build commands to deploy to multiple architectures."
                .into(),
        );
    };
    let label = &group.build_target_label;
    let target = [
        NativeTarget::LinuxX86_64Glibc,
        NativeTarget::LinuxAarch64Glibc,
    ]
    .into_iter()
    .find(|target| target.label() == label)
    .ok_or_else(|| format!("Unsupported executable target '{label}'"))?;
    if let Some(tree) = task_tree {
        tree.skip_build_step(label, "build-artifact", "Prebuilt executable");
        tree.mark_build_step_running(label, "package-artifact");
    } else {
        output::bullet(&format!("Packaging prebuilt executable for {label}"));
    }
    let result: Result<_, String> = (|| {
        let selected_workers = server_workflow_targets
            .iter()
            .filter_map(|(worker_target, name)| (worker_target == label).then_some(*name))
            .collect::<Vec<_>>();
        let native = release_roles(
            source_root,
            app,
            &manifest.app_dir,
            config,
            env,
            BuildAdapter::Unknown,
            None,
            "",
            target,
            &selected_workers,
        )?;
        let staging = build_tempdir(source_root, "tako-prebuilt-")?;
        stage_native_payload(
            source_root,
            staging.path(),
            &manifest.app_dir,
            &native,
            &config.build.include,
            excludes,
            assets,
        )?;

        // Fingerprint the copy being archived, including explicitly selected and
        // gitignored files. No file can change between hashing and packaging.
        let payload = fingerprint_artifact_files(staging.path()).map_err(|e| e.to_string())?;
        manifest.native = Some(native);
        manifest.version.clear();
        manifest.env_vars.remove("TAKO_BUILD");
        let mut identity =
            serde_json::to_value((&*manifest, payload)).map_err(|e| e.to_string())?;
        identity.sort_all_objects();
        let hash = hex::encode(Sha256::digest(
            serde_json::to_vec(&identity).map_err(|e| e.to_string())?,
        ));
        let base_version = executor
            .generate_version(Some(&hash))
            .map_err(|e| e.to_string())?;
        let version = format!("{base_version}-native-{}", &hash[..12]);
        manifest.version.clone_from(&version);
        manifest
            .env_vars
            .insert("TAKO_BUILD".into(), version.clone());
        let manifest_bytes = serde_json::to_vec(manifest).map_err(|e| e.to_string())?;
        let cache_paths =
            artifact_cache_paths_for_manifest(cache_dir, &version, Some(label), &manifest_bytes);
        let cached = match load_valid_cached_artifact(&cache_paths) {
            Ok(cached) => cached,
            Err(error) => {
                tracing::warn!("Invalid artifact cache for {label}: {error}");
                remove_cached_artifact_files(&cache_paths);
                None
            }
        };
        let size = if let Some(cached) = cached {
            if let Some(tree) = task_tree {
                tree.skip_build_step(label, "package-artifact", "Cached");
                tree.append_cached_artifact_step(label, Some(format_size(cached.size_bytes)));
            }
            cached.size_bytes
        } else {
            write_archive_manifest(staging.path(), manifest)?;
            let size = package_target_artifact(staging.path(), &cache_paths, label)?;
            if let Some(tree) = task_tree {
                tree.succeed_build_step(label, "package-artifact", Some(format_size(size)));
            }
            size
        };
        if let Some(tree) = task_tree {
            tree.succeed_build_target(label, Some(format_size(size)));
        }
        let artifacts = group
            .target_labels
            .iter()
            .map(|host| (host.clone(), cache_paths.artifact_path.clone()))
            .collect();
        Ok((version, artifacts))
    })();
    if let Err(error) = &result
        && let Some(tree) = task_tree
    {
        tree.fail_build_target(label, error);
        tree.cancel_pending_build_children(label);
    }
    result
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;
    use crate::commands::deploy::manifest::build_deploy_archive_manifest;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn prebuilt_archives_track_selected_files_even_when_gitignored() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let binary = project.join("target/http");
        let assets = project.join("images");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::create_dir_all(project.join("private")).unwrap();
        fs::create_dir_all(project.join("public")).unwrap();
        fs::create_dir_all(&assets).unwrap();
        fs::copy("/bin/true", &binary).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(project.join(".gitignore"), "target/\nprivate/\n").unwrap();
        fs::write(project.join("README.md"), "unselected").unwrap();
        fs::write(project.join("app.json"), "replaced by the release manifest").unwrap();
        fs::write(project.join("private/fixture.txt"), "private runtime file").unwrap();
        fs::write(project.join("private/.env"), "omitted").unwrap();
        fs::write(project.join("public/index.txt"), "public file").unwrap();
        fs::write(assets.join("custom.txt"), "configured asset").unwrap();

        let config = TakoToml::parse(
            r#"
start = ["target/http", "--literal"]
[build]
include = ["private/**", "app.json"]
"#,
        )
        .unwrap();
        assert!(is_prebuilt(BuildAdapter::Unknown, &config));
        let target = NativeTarget::host().unwrap();
        let label = target.label().to_owned();
        let groups = [ArtifactBuildGroup {
            build_target_label: label.clone(),
            cache_target_label: label.clone(),
            target_labels: vec![label.clone()],
            display_target_label: None,
        }];
        let package = || {
            let mut manifest = build_deploy_archive_manifest(
                "app",
                "production",
                "",
                "unknown",
                None,
                300,
                None,
                None,
                None,
                HashMap::new(),
                HashMap::new(),
                Default::default(),
                String::new(),
            );
            package_prebuilt(
                &BuildExecutor::new(&project),
                &project,
                &project,
                &project.join(".tako/artifacts"),
                &mut manifest,
                &config,
                "production",
                &groups,
                &BTreeSet::from([(label.clone(), None)]),
                &[],
                &["images".into()],
                None,
            )
            .unwrap()
        };
        let (original, artifacts) = package();
        let archive = directory.path().join("unpacked");
        BuildExecutor::extract_archive(&artifacts[&label], &archive).unwrap();
        assert!(archive.join("target/http").is_file());
        assert!(archive.join("private/fixture.txt").is_file());
        assert!(archive.join("public/index.txt").is_file());
        assert!(archive.join("public/custom.txt").is_file());
        assert!(!archive.join("README.md").exists());
        assert!(!archive.join("private/.env").exists());
        let manifest: DeployArchiveManifest =
            serde_json::from_slice(&fs::read(archive.join("app.json")).unwrap()).unwrap();
        assert_eq!(manifest.version, original);
        assert_eq!(manifest.native.unwrap().http.args, ["--literal"]);

        fs::write(project.join("README.md"), "still unselected").unwrap();
        fs::write(project.join("app.json"), "still replaced").unwrap();
        assert_eq!(package().0, original);
        fs::OpenOptions::new()
            .append(true)
            .open(&binary)
            .unwrap()
            .write_all(b"updated binary contents")
            .unwrap();
        let new_bytes = package().0;
        assert_ne!(new_bytes, original);
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(package().0, new_bytes);
    }
}
