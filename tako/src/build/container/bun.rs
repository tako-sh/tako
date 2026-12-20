use super::{BUN_APP, Dockerfile, ImageRecipe, TakoToml, validate_executable};
use std::path::Path;

fn compile(file: &mut Dockerfile, entry: &str, executable: &str) {
    file.run(&[
        "bun",
        "compile",
        "--no-compile-runtime",
        "--no-compile-autoload-dotenv",
        "--no-compile-autoload-bunfig",
        &format!("--outfile=/tako-bin/{executable}.aot"),
        entry,
    ]);
    // HTTP, hooks and workers launch the same commands as the release manifest.
    // exec forwards arguments, signals and inherited file descriptors to Bun.
    file.run(&[
        "sh",
        "-ec",
        r#"printf '#!/bin/sh\nexec bun --aot-program-file /usr/local/bin/%s.aot "$@"\n' "$1" > "/tako-bin/$1" && chmod 755 "/tako-bin/$1" && chmod 644 "/tako-bin/$1.aot""#,
        "launcher",
        executable,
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
                "A compiled Bun start must name a script file or a packaged executable. Use a Dockerfile to start with {program}."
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
    command: &mut Vec<String>,
    config: &TakoToml,
) -> Result<(), String> {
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
        super::javascript::entry(file, recipe, config, sdk_http);
        let entry = super::JS_ENTRY;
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
