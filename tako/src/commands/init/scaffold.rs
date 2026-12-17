use std::path::Path;

use crate::build::{BuildAdapter, PresetDefinition};
use crate::config::{DEFAULT_JS_APP_ROOT, TAKO_TOML_SCHEMA_DIRECTIVE};

pub(super) fn parse_csv_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn sanitize_route(route: &str) -> String {
    let s = route.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    s.trim_end_matches('/').to_string()
}

pub(super) fn infer_default_main_entrypoint(project_dir: &Path, adapter: BuildAdapter) -> String {
    if let Some(main) = adapter.infer_main_entrypoint(project_dir) {
        return main;
    }

    const CANDIDATES: &[&str] = &[
        "index.ts",
        "index.tsx",
        "index.js",
        "index.jsx",
        "src/index.ts",
        "src/index.tsx",
        "src/index.js",
        "src/index.jsx",
        "server/index.mjs",
        "server/index.ts",
        "server/index.js",
        "main.py",
        "main.rb",
        "main.go",
    ];

    for candidate in CANDIDATES {
        if project_dir.join(candidate).is_file() {
            return (*candidate).to_string();
        }
    }

    "index.ts".to_string()
}

pub(super) fn detect_js_app_root(project_dir: &Path) -> String {
    for candidate in [DEFAULT_JS_APP_ROOT, "app", "."] {
        let dir = if candidate == "." {
            project_dir.to_path_buf()
        } else {
            project_dir.join(candidate)
        };
        if dir.join("tako.d.ts").is_file()
            || dir.join("channels").is_dir()
            || dir.join("presence").is_dir()
            || dir.join("stores").is_dir()
            || dir.join("workflows").is_dir()
        {
            return candidate.to_string();
        }
    }
    DEFAULT_JS_APP_ROOT.to_string()
}

pub(super) fn preset_default_main(
    preset_ref: &str,
    adapter: BuildAdapter,
    group_presets: &[PresetDefinition],
) -> Option<String> {
    if preset_ref == adapter.default_preset() {
        if adapter == BuildAdapter::Rust {
            return None;
        }
        return adapter.runtime_def().and_then(|def| def.preset.main);
    }
    group_presets
        .iter()
        .find(|preset| preset.name == preset_ref)
        .and_then(|preset| preset.main.clone())
}

pub(super) struct TemplateParams<'a> {
    pub(super) app_name: &'a str,
    pub(super) app_root: Option<&'a str>,
    pub(super) main: Option<&'a str>,
    pub(super) production_route: &'a str,
    pub(super) runtime: Option<&'a str>,
    pub(super) preset_ref: Option<&'a str>,
    pub(super) assets: &'a [String],
    pub(super) excludes: &'a [String],
}

pub(super) fn generate_template(params: &TemplateParams<'_>) -> String {
    let TemplateParams {
        app_name,
        app_root,
        main,
        production_route,
        runtime,
        preset_ref,
        assets,
        excludes,
    } = params;
    let Some(runtime) = runtime else {
        return format!(
            r#"{TAKO_TOML_SCHEMA_DIRECTIVE}
name = "{app_name}"
container = "Dockerfile"

# Set a local command for `tako dev`. For a Node.js fetch handler:
# dev = ["node", "node_modules/tako.sh/dist/entrypoints/node-dev.mjs", "src/index.js"]

[envs.production]
route = "{production_route}"
"#
        );
    };
    let app_root = app_root
        .map(str::trim)
        .filter(|root| !root.is_empty() && *root != "src");
    let app_root_block = if let Some(app_root) = app_root {
        format!(
            r#"
# JavaScript app root, relative to this file.
# Tako discovers `channels/`, `presence/`, `stores/`, and `workflows/` inside it.
# Use "." if those files live next to `tako.toml`.
# `main`, `assets`, and build paths stay relative to this file.
app_root = "{}"
"#,
            app_root
        )
    } else {
        String::new()
    };
    let runtime_id = runtime.split_once('@').map_or(*runtime, |(id, _)| id);
    let supports_presets =
        BuildAdapter::from_id(runtime_id).is_some_and(BuildAdapter::supports_presets);
    let main_line = if let Some(main) = main {
        format!(
            "# Required: runtime entrypoint used by `tako dev` and `tako deploy` (relative to project root).\nmain = \"{}\"",
            main
        )
    } else if supports_presets {
        "# Entrypoint comes from the selected preset default `main`.\n# main = \"index.ts\""
            .to_string()
    } else {
        "# Entrypoint defaults to the runtime binary; set main to override it.\n# main = \"my-binary\""
            .to_string()
    };
    let runtime_line = format!("runtime = \"{runtime}\"");
    let preset_example = match runtime_id {
        "bun" => "tanstack-start",
        "node" => "nextjs",
        _ => "my-preset",
    };
    let preset_line = if !supports_presets {
        String::new()
    } else if *preset_ref == Some("nextjs") {
        "# Wrap your Next.js config with withTako() from tako.sh/nextjs.\npreset = \"nextjs\""
            .to_string()
    } else if let Some(preset_ref) = preset_ref {
        format!("preset = \"{}\"", preset_ref)
    } else {
        format!("# preset = \"{}\"", preset_example)
    };
    let preset_block = if supports_presets {
        format!("# App preset (provides main + assets defaults).\n{preset_line}\n")
    } else {
        String::new()
    };
    let assets_line = if assets.is_empty() {
        "# assets = [\"public\", \".output/public\"]".to_string()
    } else {
        let items: Vec<String> = assets
            .iter()
            .map(|asset| format!("\"{}\"", asset))
            .collect();
        format!("assets = [{}]", items.join(", "))
    };
    let exclude_line = if excludes.is_empty() {
        "# exclude = [\"**/*.map\"]".to_string()
    } else {
        let items: Vec<String> = excludes
            .iter()
            .map(|exclude| format!("\"{}\"", exclude))
            .collect();
        format!("exclude = [{}]", items.join(", "))
    };
    let build_header = if excludes.is_empty() {
        "# [build]"
    } else {
        "[build]"
    };
    format!(
        r#"{schema_directive}
# Tako configuration
# tako.toml reference: https://tako.sh/docs/tako-toml

# Stable app identifier used for deploy paths and local dev hostnames.
# Keep it unique per server. Renaming creates a new app path.
# If you rename it, delete the old deployment manually with `tako delete`.
name = "{app_name}"
{app_root_block}
{main_line}

# The version selects the toolchain in generated images. Local dev uses your installed runtime.
{runtime_line}

{preset_block}{assets_line}

# Build configuration.
{build_header}
# run = "./scripts/build"
# install = "./scripts/install-build-dependencies"
# include = ["dist/**", ".output/**"]
{exclude_line}

# Multi-stage build (mutually exclusive with [build].run).
# [[build_stages]]
# name = "frontend-assets"
# cwd = "frontend"
# install = "./scripts/install-build-dependencies"
# run = "./scripts/build"

# Global environment variables applied to every environment.
# [vars]
# API_BASE_URL = "https://api.example.com"

# Environment-specific variable overrides merged on top of [vars].
# [vars.production]
# API_BASE_URL = "https://api.example.com"

# [vars.staging]
# API_BASE_URL = "https://staging-api.example.com"

# Environment declarations. Deploy environments must define `route` or `routes`.
[envs.production]
route = "{production_route}"

# Development routes are optional; default is `{app_name}.test`.
# External dev routes are treated as additional host aliases.
# [envs.development]
# route = "{app_name}.test"

# Optional: use multiple routes instead of `route`.
# routes = ["{app_name}.example.com", "www.{app_name}.example.com"]

# Environment sections define routes, server membership, and idle scale-down.
# Set environment variables in [vars] and [vars.<environment>].

# [envs.staging]
# route = "staging.{app_name}.example.com"
# routes = ["staging.{app_name}.example.com", "www.staging.{app_name}.example.com"]
# servers = ["production"]
# idle_timeout = 300

# [envs.staging]
# route = "staging.{app_name}.example.com"
# servers = ["staging"]
# idle_timeout = 120
"#,
        schema_directive = TAKO_TOML_SCHEMA_DIRECTIVE,
        app_name = app_name,
        main_line = main_line,
        runtime_line = runtime_line,
        preset_block = preset_block,
        production_route = production_route
    )
}
