use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::super::format::{
    format_build_plan_target_label, format_prepare_image_message, format_size,
};
use super::super::manifest::ImageReleaseManifest;
use super::super::task_tree::{DeployTaskTreeController, ImageBuildGroup};
use crate::build::{BuildExecutor, ImageRecipe, copy_build_files, create_workdir};
use crate::config::TakoToml;
use crate::output;

pub(super) enum Plan<'a> {
    Generated(ImageRecipe),
    Dockerfile(&'a str),
    Registry,
    Compose(&'a tako_core::compose::ComposeConfig),
}

pub(super) struct BuiltImages {
    pub version: String,
    pub paths: HashMap<String, PathBuf>,
    pub staging: Vec<TempDir>,
}

fn stage() -> Result<TempDir, String> {
    tempfile::Builder::new()
        .prefix("tako-image-")
        .tempdir()
        .map_err(|e| e.to_string())
}

fn cache_platform(config: &TakoToml, env: &str, platform: &str, staging: &Path) -> Option<String> {
    // Explicit placement must stay restricted, even when the selectors happen
    // to include every server today. Configured pulls have no staged images.
    (config.envs.get(env)?.servers.is_empty()
        && matches!(platform, "linux/amd64" | "linux/arm64")
        && staging.join("images").is_dir())
    .then(|| platform.to_owned())
}

async fn build_native_image(
    context: &Path,
    file: &str,
    platform: &str,
    staging: &Path,
) -> tako_builder::Result<String> {
    let mut options = tako_builder::BuildOptions::new(context);
    options.dockerfile = Some(PathBuf::from(file));
    options.capture_output = true;
    options.platform = tako_builder::Platform::parse(platform)
        .map_err(|e| e.context(format!("Build image for {platform}")))?;
    let image = tako_builder::build(options)
        .await
        .map_err(|e| e.context(format!("Build image for {platform}")))?;
    let id = image.config_id.clone();
    tako_builder::export_tako_bundle(&image, staging)
        .map_err(|e| format!("Stage image for {platform}: {e}"))?;
    Ok(id)
}

async fn build_dockerfile_image(
    config: &TakoToml,
    context: &Path,
    file: &str,
    platform: &str,
    staging: &Path,
) -> Result<String, String> {
    tako_compose::image_bundle::check_export_support().await?;
    let builder = super::buildkit::select(config).await;
    tako_compose::image_bundle::build_dockerfile(
        context,
        builder.as_deref(),
        file,
        platform,
        staging,
    )
    .await
}

pub(super) fn prepare_context(
    project: &Path,
    source_root: &Path,
    context: &Path,
    config: &TakoToml,
    plan: &Plan<'_>,
) -> Result<Option<String>, String> {
    let (root, file) = match plan {
        Plan::Generated(_) => (source_root, "Tako.generated.Dockerfile"),
        Plan::Dockerfile(file) => (project, *file),
        Plan::Registry | Plan::Compose(..) => return Ok(None),
    };
    create_workdir(root, context).map_err(|e| format!("Prepare local Dockerfile context: {e}"))?;
    if let Plan::Generated(recipe) = plan {
        let relative = project
            .strip_prefix(source_root)
            .map_err(|_| "Project is outside workspace")?;
        let app = context.join(relative);
        if !config.build.include.is_empty() {
            copy_build_files(project, &app, &config.build.include)
                .map_err(|e| format!("Stage build.include files: {e}"))?;
        }
        let dockerfile = recipe.render(context, relative, config)?;
        use std::io::Write;
        std::fs::File::create_new(context.join(file))
            .and_then(|mut f| f.write_all(dockerfile.as_bytes()))
            .map_err(|e| format!("Write generated Dockerfile: {e}"))?;
    }
    Ok(Some(file.to_owned()))
}

pub(super) async fn build_images(
    project: &Path,
    source_root: &Path,
    manifest: ImageReleaseManifest,
    config: &TakoToml,
    groups: &[ImageBuildGroup],
    tree: Option<&DeployTaskTreeController>,
    plan: Plan<'_>,
) -> Result<BuiltImages, String> {
    let inputs = staging_workspace(source_root)?;
    let context = inputs.path().join("context");
    let file = prepare_context(project, source_root, &context, config, &plan)?;
    let mut staged = Vec::new();
    let mut identities = BTreeMap::new();
    for group in groups {
        let label = format_build_plan_target_label(group);
        if let Some(tree) = tree {
            tree.mark_build_target_running(&label);
            tree.mark_build_step_running(&label, "build-image");
        } else {
            output::bullet(&format_prepare_image_message(
                group.display_target_label.as_deref(),
            ));
        }
        let result = async {
            let platform = group.build_target_label.as_str();
            let stage = stage()?;
            let mut target = manifest.clone();
            let mut compose_digest = None;
            if let Plan::Compose(compose) = &plan {
                tako_compose::package_compose_images(
                    project,
                    source_root,
                    compose,
                    platform,
                    &target.env_vars,
                    stage.path(),
                )
                .await?;
                let runtime = std::fs::read(stage.path().join("app").join(&compose.file))
                    .map_err(|e| e.to_string())?;
                compose_digest = Some(hex::encode(Sha256::digest(runtime)));
            } else if let Some(file) = &file {
                let builder = tako_compose::BuilderChoice::select([platform])?;
                let image = if builder.uses_native() {
                    match build_native_image(&context, file, platform, stage.path()).await {
                        Ok(id) => Ok(id),
                        Err(error) if builder.can_fallback(&error) => {
                            output::warning(&format!(
                                "Native image builder does not support this Dockerfile; falling back to Docker: {error}"
                            ));
                            build_dockerfile_image(config, &context, file, platform, stage.path())
                                .await
                                .map_err(|docker_error| {
                                    format!(
                                        "{error}; Docker fallback failed: {docker_error}"
                                    )
                                })
                        }
                        Err(error) => Err(error.to_string()),
                    }
                } else {
                    build_dockerfile_image(config, &context, file, platform, stage.path()).await
                };
                target.container_image_id = Some(image?);
            }
            target.cache_platform = cache_platform(config, &target.environment, platform, stage.path());
            // Hash image identities and effective launch configuration, never tar metadata.
            let mut identity =
                serde_json::to_value((&target, compose_digest)).map_err(|e| e.to_string())?;
            identity.sort_all_objects();
            identities.insert(platform, identity);
            Ok((stage, target))
        }
        .await;
        let (stage, target) = result.inspect_err(|e: &String| {
            if let Some(tree) = tree {
                tree.fail_build_step(&label, "build-image", e.clone());
                tree.fail_build_target(&label, e.clone());
                tree.cancel_pending_build_children(&label);
            }
        })?;
        if let Some(tree) = tree {
            tree.succeed_build_step(&label, "build-image", None);
        }
        staged.push((group, stage, target));
    }
    let identity = serde_json::to_vec(&identities).map_err(|e| e.to_string())?;
    let digest = hex::encode(Sha256::digest(identity));
    let base = BuildExecutor::new(project)
        .generate_version(Some(&digest))
        .map_err(|e| e.to_string())?;
    let version = format!("{base}-image-{}", &digest[..16]);
    let mut paths = HashMap::new();
    let mut staging = Vec::new();
    for (group, stage, mut target) in staged {
        let label = format_build_plan_target_label(group);
        target.version.clone_from(&version);
        target.env_vars.insert("TAKO_BUILD".into(), version.clone());
        if let Some(tree) = tree {
            tree.mark_build_step_running(&label, "package-image");
        }
        let result = (|| -> Result<u64, String> {
            let bytes = serde_json::to_vec_pretty(&target).map_err(|e| e.to_string())?;
            std::fs::write(stage.path().join("app.json"), &bytes).map_err(|e| e.to_string())?;
            let app = tako_core::project_deployment_id(&target.app_name, &target.environment);
            Ok(
                tako_compose::image_bundle::transfer::prepare(stage.path(), &app, &target.version)?
                    .size,
            )
        })();
        let size = result.inspect_err(|e| {
            if let Some(tree) = tree {
                tree.fail_build_step(&label, "package-image", e.clone());
                tree.fail_build_target(&label, e.clone());
                tree.cancel_pending_build_children(&label);
            }
        })?;
        for target in &group.target_labels {
            paths.insert(target.clone(), stage.path().to_owned());
        }
        staging.push(stage);
        if let Some(tree) = tree {
            tree.succeed_build_step(&label, "package-image", Some(format_size(size)));
            tree.succeed_build_target(&label, Some(format_size(size)));
        }
    }
    Ok(BuiltImages {
        version,
        paths,
        staging,
    })
}

pub(super) fn staging_workspace(source_root: &Path) -> Result<TempDir, String> {
    let inputs = stage()?;
    if inputs
        .path()
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(source_root.canonicalize().map_err(|e| e.to_string())?)
    {
        return Err("Set TMPDIR outside the source workspace before building images".into());
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildAdapter;

    #[test]
    fn network_cache_requires_unrestricted_placement_and_staged_images() {
        let mut config = TakoToml::default();
        config.envs.entry("production".into()).or_default();
        config
            .envs
            .entry("staging".into())
            .or_default()
            .servers
            .push("west".into());
        let stage = tempfile::tempdir().unwrap();
        let eligible =
            |env: &str, platform: &str| cache_platform(&config, env, platform, stage.path());
        // A configured registry pull stages metadata only.
        assert_eq!(eligible("production", "linux/amd64"), None);
        std::fs::create_dir(stage.path().join("images")).unwrap();
        for platform in ["linux/amd64", "linux/arm64"] {
            assert_eq!(eligible("production", platform).as_deref(), Some(platform));
            assert_eq!(eligible("staging", platform), None);
            assert_eq!(eligible("unknown", platform), None);
        }
        assert_eq!(eligible("production", "linux/386"), None);
    }

    #[test]
    fn generated_context_preserves_selected_ignored_input_but_never_credentials() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let app = root.join("service");
        std::fs::create_dir_all(app.join(".ssh")).unwrap();
        std::fs::write(app.join(".gitignore"), "private.txt\n").unwrap();
        std::fs::write(
            app.join(".yarnrc.yml"),
            "nodeLinker: node-modules\nnpmAuthToken: secret\n",
        )
        .unwrap();
        for name in ["private.txt", ".env.production", ".ssh/config", ".npmrc"] {
            std::fs::write(app.join(name), name).unwrap();
        }
        let inputs = tempfile::tempdir().unwrap();
        let context = inputs.path().join("context");
        let config = TakoToml::parse("runtime='go'\n[build]\ninclude=['**']").unwrap();
        let plan = Plan::Generated(ImageRecipe {
            cache_scope: "example".into(),
            runtime: BuildAdapter::Go,
            main: "app".into(),
            assets: vec![],
            programs: Default::default(),
            bun_hook: None,
        });
        let file = prepare_context(&app, root, &context, &config, &plan)
            .unwrap()
            .unwrap();
        assert!(context.join(&file).is_file());
        assert!(!root.join(file).exists());
        assert!(context.join("service/private.txt").is_file());
        // A broad build.include must not overwrite the filtered Yarn settings.
        let yarn = std::fs::read_to_string(context.join("service/.yarnrc.yml")).unwrap();
        assert!(yarn.contains("node-modules"));
        assert!(!yarn.contains("secret"));
        for forbidden in [".env.production", ".ssh/config", ".npmrc"] {
            assert!(!context.join("service").join(forbidden).exists());
        }
    }
}
