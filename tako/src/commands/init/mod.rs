mod generated;
mod non_interactive;
mod presets;
mod project;
mod scaffold;
mod ssl;
mod version;
mod wizard;

use std::fs;
use std::path::Path;

use crate::build::{BuildAdapter, PresetGroup, resolve_build_adapter};
use crate::config::TakoToml;
use crate::context::Ctx;
use crate::output;
use generated::write_init_generated_file;
use non_interactive::run_non_interactive;
use project::{display_config_path_for_prompt, ensure_project_gitignore_ignores_state};
use scaffold::{TemplateParams, generate_template, sanitize_route};
use ssl::prompt_init_ssl_token;
use wizard::{InteractiveInitSelection, prompt_interactive_config};

pub fn run(ctx: &Ctx) -> Result<(), Box<dyn std::error::Error>> {
    output::logo_header();
    let cwd = std::env::current_dir()?;
    let context = crate::commands::project_context::resolve(ctx.config())?;
    let project_dir = context.project_dir;
    let mut tako_toml_path = context.config_path;

    // Confirm on any existing file: one that does not parse is still the
    // user's configuration and must not be replaced silently.
    let file_exists = tako_toml_path.exists();
    let existing = if file_exists {
        TakoToml::load_from_file(&tako_toml_path).ok()
    } else {
        None
    };

    if file_exists {
        if !ctx.ui.mode.interactive {
            output::operation_cancelled();
            return Ok(());
        }
        if !output::confirm(
            &format!(
                "Tako project file {} already exists. Overwrite?",
                output::strong(&display_config_path_for_prompt(&tako_toml_path, &cwd))
            ),
            false,
        )? {
            let name = output::TextField::new("New project file name").prompt()?;
            let name = if name.ends_with(".toml") {
                name
            } else {
                format!("{name}.toml")
            };
            tako_toml_path = project_dir.join(&name);
        }
    }

    let detected_adapter = init_adapter(&project_dir, existing.as_ref())?;
    if !ctx.ui.mode.interactive {
        return run_non_interactive(
            &project_dir,
            &tako_toml_path,
            detected_adapter,
            existing.as_ref(),
        );
    }

    let Some(selection) = prompt_interactive_config(&project_dir, &existing, detected_adapter)?
    else {
        return Ok(());
    };

    let InteractiveInitSelection {
        adapter,
        selected_preset,
        main_entry,
        app_root,
        assets,
        excludes,
        app_name,
        production_route,
    } = selection;

    let selected_preset_for_toml = selected_preset
        .as_deref()
        .filter(|preset| *preset != adapter.default_preset())
        .map(str::to_string);

    let production_route = sanitize_route(&production_route);
    let init_ssl_token = prompt_init_ssl_token(&production_route)?;
    let app_root_for_toml = if adapter.preset_group() == PresetGroup::Js {
        Some(app_root.trim())
    } else {
        None
    };
    let template = generate_template(&TemplateParams {
        app_name: app_name.trim(),
        app_root: app_root_for_toml,
        main: main_entry.as_deref().map(str::trim),
        production_route: &production_route,
        runtime: version::runtime_spec(&project_dir, adapter, existing.as_ref()).as_deref(),
        preset_ref: selected_preset_for_toml.as_deref(),
        assets: &assets,
        excludes: &excludes,
    });

    let parsed_template = TakoToml::parse(&template)?;
    fs::write(&tako_toml_path, template)?;
    ensure_project_gitignore_ignores_state(&project_dir)?;
    let configured_init_ssl = init_ssl_token.is_some();
    if let Some((token, expires_on)) = init_ssl_token {
        crate::commands::credentials::set_ssl_cloudflare_credential(
            ctx.ui,
            &project_dir,
            "production",
            &token,
            expires_on,
        )?;
    }

    let project_file = tako_toml_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    if let Some(generated_file) =
        write_init_generated_file(&project_dir, adapter, parsed_template.js_app_root())?
    {
        if configured_init_ssl {
            output::success(&format!(
                "Created {project_file}, {generated_file}, and SSL credentials"
            ));
        } else {
            output::success(&format!("Created {project_file} and {generated_file}"));
        }
    } else if configured_init_ssl {
        output::success(&format!("Created {project_file} and SSL credentials"));
    } else {
        output::success(&format!("Created {project_file}"));
    }

    if output::confirm_with_description(
        "Set up coding agents?",
        Some(
            "Install project-local Tako skills and MCP configuration. Run tako agents anytime to refresh them.",
        ),
        true,
    )? && let Err(error) =
        crate::commands::agents::run_with_config(ctx, Vec::new(), true, Some(&tako_toml_path))
    {
        output::warning(&format!("Could not configure coding agents: {error}"));
        output::hint("Your project is initialized. Run tako agents to try agent setup again.");
    }

    output::heading("Next steps");
    output::info(&format!(
        "1. Set environment variables in the Tako project file ({})",
        output::strong(&project_file)
    ));
    output::info(&format!(
        "2. Run {} to add deployment servers",
        output::strong("tako network server add")
    ));
    output::info(&format!(
        "3. Run {} to add secrets",
        output::strong("tako secret set")
    ));
    output::info(&format!(
        "4. Run {} to deploy your app",
        output::strong("tako deploy")
    ));

    Ok(())
}

fn has_next_config(project_dir: &Path) -> bool {
    [
        "next.config.js",
        "next.config.mjs",
        "next.config.ts",
        "next.config.mts",
    ]
    .iter()
    .any(|name| project_dir.join(name).is_file())
}

/// Unknown selects the project's own Dockerfile and skips runtime generation.
fn init_adapter(project_dir: &Path, existing: Option<&TakoToml>) -> Result<BuildAdapter, String> {
    if let Some(runtime) = existing.and_then(|config| config.runtime.as_deref())
        && let Some(adapter) = BuildAdapter::from_id(runtime.trim())
    {
        return Ok(adapter);
    }
    let mut config = existing.cloned().unwrap_or_default();
    // Existing arbitrary commands and images do not change file detection.
    config.start.clear();
    config.container = None;
    config.image = None;
    let detected = resolve_build_adapter(project_dir, &config)?;
    if matches!(detected, BuildAdapter::Unknown | BuildAdapter::Node)
        && project_dir.join("Dockerfile").is_file()
    {
        return Ok(BuildAdapter::Unknown);
    }
    if detected.preset_group() == PresetGroup::Js && has_next_config(project_dir) {
        return Ok(BuildAdapter::Node);
    }
    Ok(if detected == BuildAdapter::Unknown {
        BuildAdapter::Bun
    } else {
        detected
    })
}

#[cfg(test)]
mod tests;
