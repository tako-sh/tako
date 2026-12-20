use super::{BUN_APP, Dockerfile, ImageRecipe, TakoToml, validate_executable};
use std::path::Path;

// At the image root the runtime COPY has no directory timestamps in its
// layer. Independent builders can produce the same layer for the same Bun.
pub(super) const PROGRAM_RUNTIME: &str = "/tako-bun";

fn compile(file: &mut Dockerfile, entry: &str, executable: &str, program_compiler: Option<&str>) {
    if let Some(compiler) = program_compiler {
        file.run(&[
            compiler,
            "compile",
            "--no-compile-runtime",
            "--no-compile-autoload-dotenv",
            "--no-compile-autoload-bunfig",
            &format!("--outfile=/tako-bin/{executable}.aot"),
            entry,
        ]);
        // Keep the command used by saved manifests, custom starts, and release
        // hooks. exec preserves PID 1, signals, inherited descriptors and argv.
        file.run(&[
            "sh",
            "-ec",
            r#"printf '#!/bin/sh\nexec %s --aot-program-file /usr/local/bin/%s.aot "$@"\n' "$1" "$2" > "/tako-bin/$2" && chmod 755 "/tako-bin/$2" && chmod 644 "/tako-bin/$2.aot""#,
            "launcher",
            PROGRAM_RUNTIME,
            executable,
        ]);
        return;
    }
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
    command: &mut Vec<String>,
    config: &TakoToml,
    tools: &super::toolchain::Toolchain,
) -> Result<Option<&'static str>, String> {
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
    let program_compiler = if sdk || direct.is_some() {
        tools.bun_program_compiler(config.build.builder_image.as_deref())
    } else {
        None
    };
    if sdk {
        super::javascript::entry(file, recipe, config, sdk_http);
        let entry = super::JS_ENTRY;
        compile(file, entry, "tako-app", program_compiler);
        file.run(&["rm", "--", entry]);
    }
    if sdk_http {
        command.push(BUN_APP.into());
    } else if let Some((script, consumed)) = direct {
        // A user-supplied HTTP script is its own main module. Keep the SDK
        // dispatcher available for hooks or workers when both are needed.
        let binary = if sdk { "tako-http" } else { "tako-app" };
        compile(file, &format!("./{script}"), binary, program_compiler);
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
    Ok(program_compiler)
}
