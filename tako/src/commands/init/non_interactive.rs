use std::fs;
use std::path::Path;

use crate::app::resolve_app_name;
use crate::build::{BuildAdapter, PresetGroup};
use crate::config::TakoToml;
use crate::output;

use super::generated::write_init_generated_file;
use super::project::ensure_project_gitignore_ignores_state;
use super::scaffold::{
    TemplateParams, detect_js_app_root, generate_template, infer_default_main_entrypoint,
    preset_default_main, sanitize_route,
};

pub(super) fn run_non_interactive(
    project_dir: &Path,
    tako_toml_path: &Path,
    adapter: BuildAdapter,
    existing: Option<&TakoToml>,
) -> Result<(), Box<dyn std::error::Error>> {
    let project_file = tako_toml_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let nextjs = adapter == BuildAdapter::Node && super::has_next_config(project_dir);
    let preset_dm = preset_default_main(adapter.default_preset(), adapter, &[]);
    let default_config = TakoToml::default();
    let inference_config = existing.unwrap_or(&default_config);

    let inferred_main = adapter.infer_main_entrypoint_for(project_dir, inference_config);
    let main = if adapter == BuildAdapter::Unknown || nextjs {
        None
    } else if adapter == BuildAdapter::Rust {
        if let Some(main) = existing
            .and_then(|c| c.main.clone())
            .filter(|main| !main.trim().is_empty())
        {
            Some(main)
        } else if let Some(inferred) = inferred_main {
            Some(inferred)
        } else {
            return Err(format!(
                "Cannot infer a single Cargo binary target. Set main = \"<cargo-binary>\" in the Tako project file ({project_file}) or add default-run to Cargo.toml."
            )
            .into());
        }
    } else if let Some(inferred) = inferred_main {
        if preset_dm.as_deref() == Some(inferred.as_str()) {
            None
        } else {
            Some(inferred)
        }
    } else if preset_dm.is_some() {
        None
    } else {
        Some(
            existing
                .and_then(|c| c.main.clone())
                .unwrap_or_else(|| infer_default_main_entrypoint(project_dir, adapter)),
        )
    };

    let app_name = existing
        .and_then(|c| c.name.clone())
        .unwrap_or_else(|| resolve_app_name(project_dir).unwrap_or_else(|_| "my-app".to_string()));

    let production_route = existing
        .and_then(|c| c.envs.get("production").and_then(|e| e.route.clone()))
        .unwrap_or_else(|| format!("{}.example.com", app_name.trim()));

    let app_root = if adapter.preset_group() == PresetGroup::Js {
        Some(
            existing
                .and_then(|c| c.app_root.as_ref().map(|root| root.trim().to_string()))
                .unwrap_or_else(|| detect_js_app_root(project_dir)),
        )
    } else {
        None
    };

    let template = generate_template(&TemplateParams {
        app_name: app_name.trim(),
        app_root: app_root.as_deref(),
        main: main.as_deref().map(str::trim),
        production_route: &sanitize_route(&production_route),
        runtime: super::version::runtime_spec(project_dir, adapter, existing).as_deref(),
        preset_ref: nextjs.then_some("nextjs"),
        assets: &[],
        excludes: &[],
    });

    let parsed_template = TakoToml::parse(&template)?;
    fs::write(tako_toml_path, template)?;
    ensure_project_gitignore_ignores_state(project_dir)?;

    if let Some(generated_file) =
        write_init_generated_file(project_dir, adapter, parsed_template.js_app_root())?
    {
        output::success(&format!("Created {project_file} and {generated_file}"));
    } else {
        output::success(&format!("Created {project_file}"));
    }

    Ok(())
}
