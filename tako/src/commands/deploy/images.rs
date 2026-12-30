mod buildkit;
mod container;
mod preview;
mod publish;
mod roles;
pub(crate) use preview::PreviewOptions;
pub(crate) use publish::BuildOptions;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::build::{BuildAdapter, BuildExecutor, BuildPreset, ImageRecipe, PresetGroup};
use crate::config::{Install, TakoToml};
use crate::output;

use super::BuildPhaseResult;
use super::manifest::{
    build_image_manifest, build_manifest_env_vars, detect_release_sdk, normalize_main_path,
    resolve_deploy_main, resolve_git_commit,
};
use super::task_tree::{DeployTaskTreeController, ImageBuildGroup};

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

// Both publication and promotion need the same asset roots. Promotion can
// resolve these without locating an entrypoint or creating a build context.
async fn generated_preset(
    tako_config: &TakoToml,
    eff_app_dir: &Path,
    preset_ref: &str,
    runtime_adapter: BuildAdapter,
) -> Result<BuildPreset, String> {
    if runtime_adapter == BuildAdapter::Unknown {
        return Err("Could not determine the production image runtime. Set runtime to bun, node, go or rust, or set container to a Dockerfile that builds and starts your app.".into());
    }
    let mut preset = if tako_config.preset.is_some() {
        crate::build::load_build_preset(preset_ref)
            .await
            .map_err(|e| e.to_string())?
            .0
    } else {
        BuildPreset::default()
    };
    crate::build::apply_adapter_base_runtime_defaults(&mut preset, runtime_adapter)
        .map_err(|e| e.to_string())?;
    preset.assets = build_asset_roots(&preset, tako_config)?;
    if eff_app_dir.join("public").is_dir() && !preset.assets.iter().any(|root| root == "public") {
        preset.assets.insert(0, "public".into());
    }
    Ok(preset)
}

/// Namespace mutable downloads by checkout family and app. Git worktrees
/// share a common dir and a repository-relative prefix. Staging paths vary
/// on every invocation and must never participate in this key.
fn package_cache_scope(project: &Path) -> String {
    use sha2::{Digest, Sha256};
    let identity = std::process::Command::new("git")
        .current_dir(project)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-prefix",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .ok()
        .filter(|out| out.status.success() && !out.stdout.is_empty())
        .map(|out| out.stdout)
        .unwrap_or_else(|| project.as_os_str().as_encoded_bytes().to_vec());
    hex::encode(Sha256::digest(identity))
}

async fn generated_recipe(
    tako_config: &TakoToml,
    eff_app_dir: &Path,
    preset_ref: &str,
    runtime_adapter: BuildAdapter,
    roles: &roles::Roles,
) -> Result<ImageRecipe, String> {
    let preset = generated_preset(tako_config, eff_app_dir, preset_ref, runtime_adapter).await?;
    let main = match runtime_adapter {
        BuildAdapter::Rust => tako_config.main.clone().unwrap_or_default(),
        BuildAdapter::Go => {
            normalize_main_path(tako_config.main.as_deref().unwrap_or("app"), "tako.toml")?
        }
        // Next.js still needs the adapter path to find its standalone output.
        _ if !tako_config.start.is_empty() && !crate::build::is_nextjs_preset(preset_ref) => {
            String::new()
        }
        _ if tako_config.preset.is_some()
            && tako_config.main.is_none()
            && preset.main.is_some() =>
        {
            normalize_main_path(preset.main.as_deref().unwrap(), "build preset")?
        }
        _ => resolve_deploy_main(
            eff_app_dir,
            runtime_adapter,
            tako_config,
            preset.main.as_deref(),
        )?,
    };
    Ok(ImageRecipe {
        cache_scope: package_cache_scope(eff_app_dir),
        runtime: runtime_adapter,
        main,
        assets: preset.assets,
        programs: roles.programs(),
        bun_hook: roles.bun_hook.clone(),
    })
}

struct StagedImage {
    workspace: tempfile::TempDir,
    context: PathBuf,
    file: String,
    runtime: BuildAdapter,
}

// Generated builds carry the resolved command (including workspace cwd) in
// the image. Promotion by digest must keep that exact command.
fn install_override(config: &TakoToml, runtime: BuildAdapter) -> Option<Vec<String>> {
    if runtime != BuildAdapter::Unknown {
        return None;
    }
    config.install.as_ref().map(|install| match install {
        Install::Disabled => Vec::new(),
        Install::Command(argv) => argv.clone(),
    })
}

/// Keep preview and publication on the same filtered production inputs.
async fn stage_image(project: &Path, config: &TakoToml, env: &str) -> Result<StagedImage, String> {
    let (plan, runtime) = if let Some(file) = &config.container {
        (container::Plan::Dockerfile(file), BuildAdapter::Unknown)
    } else {
        let preset = super::config::resolve_build_preset_ref(project, config)?;
        let runtime = super::config::resolve_effective_build_adapter(project, config, &preset)?;
        let roles = roles::resolve(config, project, env, runtime)?;
        let recipe = generated_recipe(config, project, &preset, runtime, &roles).await?;
        (container::Plan::Generated(recipe), runtime)
    };
    stage_plan(project, config, runtime, &plan)
}

fn stage_plan(
    project: &Path,
    config: &TakoToml,
    runtime: BuildAdapter,
    plan: &container::Plan<'_>,
) -> Result<StagedImage, String> {
    let source = super::project::source_bundle_root(project, runtime.id());
    let workspace = container::staging_workspace(&source)?;
    let context = workspace.path().join("context");
    let file = container::prepare_context(project, &source, &context, config, plan)?
        .ok_or("Expected a Dockerfile or generated image")?;
    Ok(StagedImage {
        workspace,
        context,
        file,
        runtime,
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
    deployment_images: super::overrides::DeployImages,
    build_groups: Vec<ImageBuildGroup>,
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
    let git = resolve_git_commit(&source_root);

    let mut manifest = build_image_manifest(
        &app_name,
        &env,
        "",
        tako_config.get_idle_timeout(&env),
        git.as_ref().and_then(|(_, message)| message.clone()),
        executor.is_git_dirty().ok(),
        description.as_deref(),
        tako_config.get_merged_vars(&env),
        tako_config.images.clone(),
        String::new(),
        tako_config.workflows.retention_ms,
    );
    manifest.git_commit = git.map(|(commit, _)| commit);
    manifest.container_options = tako_config.container_options.clone();
    manifest.sdk = container_release_sdk(&tako_config, &eff_app_dir, &source_root);
    let roles = roles::resolve(&tako_config, &eff_app_dir, &env, runtime_adapter)?;
    let mut manifest_main = "container".to_string();
    if runtime_adapter != BuildAdapter::Unknown {
        let mut vars = HashMap::new();
        if runtime_adapter.preset_group() == PresetGroup::Js {
            vars.insert("TAKO_APP_ROOT".into(), tako_config.js_app_root().into());
        }
        manifest.env_vars = build_manifest_env_vars(
            tako_config.get_merged_vars(&env),
            vars,
            &env,
            runtime_adapter.id(),
        );
    }
    let mut plan = if let Some(compose) = &tako_config.compose {
        manifest.release_kind = super::manifest::DeployReleaseKind::Compose;
        manifest.app_dir = "app".into();
        manifest.compose = Some(compose.clone());
        container::Plan::Compose(
            compose,
            deployment_images.services,
            deployment_images.require_published,
        )
    } else if let Some(image) = &tako_config.image {
        // The adapter was resolved before --image replaced the build.
        // An explicit registry image or Dockerfile has no generated asset contract.
        if runtime_adapter != BuildAdapter::Unknown {
            let preset =
                generated_preset(&tako_config, &eff_app_dir, &preset_ref, runtime_adapter).await?;
            if !preset.assets.is_empty() {
                manifest.public_dir = Some("/tako-public".into());
            }
        }
        manifest.container_image = Some(image.clone());
        container::Plan::Registry
    } else if let Some(file) = &tako_config.container {
        container::Plan::Dockerfile(file)
    } else {
        let recipe = generated_recipe(
            &tako_config,
            &eff_app_dir,
            &preset_ref,
            runtime_adapter,
            &roles,
        )
        .await?;
        if !recipe.assets.is_empty() {
            manifest.public_dir = Some("/tako-public".into());
        }
        manifest_main = tako_config
            .start
            .first()
            .cloned()
            .unwrap_or_else(|| recipe.main.clone());
        if manifest_main.is_empty() {
            manifest_main = runtime_adapter.id().to_owned();
        }
        container::Plan::Generated(recipe)
    };
    manifest.install = install_override(&tako_config, runtime_adapter);
    manifest.hook = roles.hook;
    manifest.workers = roles.workers;
    manifest.server_workers = roles.server_workers;
    let DeploymentBindings {
        storages: deploy_storages,
        ssl: deploy_ssl,
    } = deployment_bindings(&tako_config, &env)?;
    let mut published = std::collections::BTreeMap::new();
    if let Some(repository) = &deployment_images.registry {
        let publisher = BuildOptions::for_deploy(repository, &env, &build_groups)?;
        if let container::Plan::Compose(compose, services, _) = &mut plan {
            published = publisher
                .publish_compose(&project_dir, &tako_config, compose, true)
                .await?;
            services.clone_from(&published);
        } else {
            let staged = stage_plan(&project_dir, &tako_config, runtime_adapter, &plan)?;
            let image = publisher.publish_image(&tako_config, staged).await?;
            published.insert("app".to_owned(), image.clone());
            manifest.container_image = Some(image);
            plan = container::Plan::Registry;
        }
    }
    let built = container::build_images(
        &project_dir,
        &source_root,
        manifest,
        &tako_config,
        &build_groups,
        task_tree.as_ref(),
        plan,
    )
    .await?;
    drop(build_phase_timer);
    if let Some(phase) = phase {
        phase.finish("Built");
    }
    Ok(BuildPhaseResult {
        published,
        version: built.version,
        manifest_main,
        deploy_storages,
        deploy_ssl,
        images_by_platform: built.paths,
        _staging: built.staging,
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
    if config.image.is_some() || config.compose.is_some() || !config.container_options.sdk {
        return None;
    }
    detect_release_sdk("container", app_dir, source_root)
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

    let normalized = trimmed.replace('\\', "/");
    let path = Path::new(&normalized);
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

    Ok(normalized)
}
#[cfg(test)]
mod tests;
