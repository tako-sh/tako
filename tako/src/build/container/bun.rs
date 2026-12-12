use super::{BUN_APP, BuildAdapter, Dockerfile, ImageRecipe, TakoToml, validate_executable};
use std::path::Path;

fn package(app: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(app.join("package.json")).ok()?;
    jsonc_parser::parse_to_serde_value(&raw, &Default::default())
        .ok()
        .flatten()
}

/// Source-free installation is safe for a standalone package without
/// workspace, local file, patch, or lifecycle script dependencies.
pub(super) fn dependency_layer(file: &mut Dockerfile, context: &Path) -> bool {
    let Some(package) = package(context) else {
        return false;
    };
    if !context.join("bun.lock").is_file()
        || context.join("bunfig.toml").exists()
        || context.join("binding.gyp").is_file()
        || package.get("workspaces").is_some()
        || package.get("patchedDependencies").is_some()
        || package.to_string().contains("file:")
        || package.to_string().contains("link:")
        || [
            "prepare",
            "preinstall",
            "install",
            "postinstall",
            "prepublish",
            "postprepare",
            "preprepare",
        ]
        .iter()
        .any(|key| package["scripts"].get(key).is_some())
    {
        return false;
    }
    file.line("COPY package.json bun.lock ./");
    true
}

pub(super) fn install(file: &mut Dockerfile, context: &Path, app: &Path) -> Result<(), String> {
    let dir = app
        .ancestors()
        .take_while(|dir| dir.starts_with(context))
        .find(|dir| dir.join("bun.lock").is_file() || dir.join("bun.lockb").is_file())
        .ok_or("Commit a Bun lockfile or configure build.install for a reproducible image")?;
    let root = super::workdir(dir.strip_prefix(context).unwrap(), None)?;
    file.stage(BuildAdapter::Bun, &root, "bun install --frozen-lockfile");
    Ok(())
}

// Buildx runs the compiler inside the target-platform stage. --target=bun
// uses that Bun executable and ABI. ESM preserves top-level await in hooks.
fn compile(file: &mut Dockerfile, entry: &str, executable: &str) {
    file.run(&[
        "bun",
        "build",
        "--compile",
        "--bytecode",
        "--format=esm",
        "--target=bun",
        "--no-install",
        "--no-compile-autoload-dotenv",
        "--no-compile-autoload-bunfig",
        &format!("--outfile=/tako-bin/{executable}"),
        entry,
    ]);
}

impl ImageRecipe {
    pub(crate) fn requires_js_runtime(program: &str) -> bool {
        matches!(
            Path::new(program)
                .file_name()
                .and_then(|name| name.to_str()),
            Some("bun" | "bunx" | "node" | "npm" | "npx" | "pnpm" | "yarn")
        )
    }
}

fn direct_script(command: &[String]) -> Result<Option<(String, usize)>, String> {
    let Some(program) = command.first() else {
        return Ok(None);
    };
    if program != "bun" {
        if ImageRecipe::requires_js_runtime(program) {
            return Err(format!(
                "The compiled Bun image does not include {program}. Use a Dockerfile for this start command."
            ));
        }
        return Ok(None);
    }
    let index = if command.get(1).is_some_and(|arg| arg == "run") {
        2
    } else {
        1
    };
    let path = command.get(index).map(String::as_str).unwrap_or_default();
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.starts_with('-')
        || !matches!(
            Path::new(path).extension().and_then(|ext| ext.to_str()),
            Some("js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts")
        )
    {
        return Err("Bun start must name a script file. Use a Dockerfile for package scripts or runtime flags.".into());
    }
    validate_executable(path)?;
    Ok(Some((path.into(), index + 1)))
}

pub(super) fn finish(
    file: &mut Dockerfile,
    recipe: &ImageRecipe,
    app: &Path,
    default_build: bool,
    command: &mut Vec<String>,
    config: &TakoToml,
) -> Result<(), String> {
    if default_build && package(app).is_some_and(|json| json["scripts"]["build"].is_string()) {
        file.run(&["bun", "run", "build"]);
    }
    file.run(&["mkdir", "-p", "/tako-bin"]);
    let sdk_http = command.is_empty() && config.container_options.sdk;
    let sdk = sdk_http
        || recipe.bun_hook.is_some()
        || app.join(config.js_app_root()).join("workflows").is_dir();
    let direct = if command.is_empty() && !sdk_http {
        Some((recipe.main.clone(), 0))
    } else {
        direct_script(command)?
    };
    if sdk {
        let entry = "./.tako-release.generated.mjs";
        let settings = serde_json::json!({
            "entry": entry,
            "root": config.js_app_root(),
            "main": sdk_http.then_some(&recipe.main),
            "workerOnly": config.main.is_none() && config.preset.is_none(),
            "hook": recipe.bun_hook,
        });
        file.run(&[
            "bun",
            "-e",
            include_str!("bun-entry.mjs"),
            &settings.to_string(),
        ]);
        compile(file, entry, "tako-app");
        file.run(&["rm", "--", entry]);
    }
    if sdk_http {
        command.push(BUN_APP.into());
    } else if let Some((script, consumed)) = direct {
        // A user-supplied HTTP script is its own main module. Keep the SDK
        // dispatcher available for hooks or workers when both are needed.
        let binary = if sdk { "tako-http" } else { "tako-app" };
        compile(file, &format!("./{script}"), binary);
        command.splice(..consumed, [format!("/usr/local/bin/{binary}")]);
    }
    for program in recipe.programs.iter().chain(command.first()) {
        if program.starts_with('/') || !program.contains('/') {
            continue;
        }
        let path = program.strip_prefix("./").unwrap_or(program);
        validate_executable(path)?;
        file.run(&["cp", "--parents", "--", path, "/out/"]);
        file.run(&["test", "-x", &format!("/out/{path}")]);
    }
    Ok(())
}
