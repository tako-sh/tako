//! Render generated Dockerfiles on the deploy client. Record the production
//! install command in the image for deployment, promotion and rollback.
use std::path::{Component, Path, PathBuf};

use super::BuildAdapter;
use crate::config::{Install, TakoToml};

mod bun;
mod javascript;
mod runtime;
mod rust;

// Multi-platform indexes shared with the documented SDK Dockerfiles and CI.
const GO: &str =
    "golang:1.27-bookworm@sha256:ce59b41415e2524ae99926fe1f37ce48ba8c194dcbd2a56a65436cdcefa2bd34";
const RUST: &str =
    "rust:1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85";
const SLIM: &str =
    "debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e";
const NODE: &str =
    "node:24-bookworm-slim@sha256:115c0283a4266dd3efe6c0cd3841738842d8fd66fb8b4fd2eebbaee2ff7d27b8";
const BUN: &str =
    "oven/bun:1@sha256:3aa040e5445efa09d75bb428a64ba50db13e2b3ac9b6b0c7f145615f62b2ee18";

const JS_ENTRY: &str = ".tako-release.generated.mjs";
pub(crate) const BUN_APP: &str = "/usr/local/bin/tako-app";

pub(crate) struct ImageRecipe {
    pub bun_hook: Option<String>,
    pub runtime: BuildAdapter,
    pub main: String,
    pub assets: Vec<String>,
    pub programs: std::collections::BTreeSet<String>,
}

// Match files after the build, including generated files. The builder images
// provide Git. Use an empty worktree so only build.include supplies rules,
// independent of any project .gitignore files or user-level excludes.
const COLLECT_INCLUDES: &str = r#"out=$1
shift
rules=$(mktemp -d)
trap 'rm -rf -- "$rules"' EXIT
git init -q --template= "$rules"
printf '%s\n' "$@" > "$rules/.gitignore"
find . -name node_modules -prune -o -type f -print0 > "$rules/files"
git -C "$rules" -c core.excludesFile=/dev/null check-ignore --no-index --stdin -z < "$rules/files" > "$rules/matches" || test "$?" = 1
xargs -0 -r cp --parents -t "$out" -- < "$rules/matches""#;

// Staging checks a file before checking its parent directories. Git usually
// stops at a matched directory, hiding later exceptions such as !private.sql.
// Keep traversing directories and treat parent matches as fallback rules.
fn include_rules(patterns: &[String]) -> Result<Vec<String>, String> {
    let mut rules = Vec::new();
    let mut files = Vec::new();
    for pattern in patterns {
        let pattern = pattern.trim();
        if pattern.contains(['\n', '\r']) {
            return Err("Each build.include entry must be a single glob line".into());
        }
        if pattern.starts_with('#') {
            continue;
        }
        let (prefix, path) = pattern
            .strip_prefix('!')
            .map_or(("", pattern), |path| ("!", path));
        let path = path.strip_suffix('/').unwrap_or(path);
        let anywhere = if path.contains('/') { "" } else { "**/" };
        rules.push(format!("{prefix}{anywhere}{path}/**"));
        if !pattern.ends_with('/') {
            files.push(pattern.to_owned());
        }
    }
    rules.extend(files);
    rules.push("!*/".into());
    Ok(rules)
}

struct Dockerfile(String);

impl Dockerfile {
    fn line(&mut self, instruction: &str) {
        self.0.push_str(instruction);
        self.0.push('\n');
    }

    fn exec(&mut self, instruction: &str, argv: &[&str]) {
        let json = serde_json::to_string(argv).expect("strings are JSON-safe");
        self.line(&format!("{instruction} {json}"));
    }

    fn run(&mut self, argv: &[&str]) {
        self.exec("RUN", argv);
    }

    fn stage(&mut self, runtime: BuildAdapter, directory: &str, command: &str) {
        // The script is deliberately a shell program, but is always passed as
        // one argument. Newlines cannot inject another Dockerfile instruction.
        let run = match runtime {
            BuildAdapter::Rust => rust::CARGO_RUN,
            BuildAdapter::Bun | BuildAdapter::Node => javascript::CACHE_RUN,
            _ => "RUN",
        };
        self.exec(
            run,
            &[
                "sh",
                "-ec",
                r#"cd "$1" && exec sh -ec "$2""#,
                "stage",
                directory,
                command,
            ],
        );
    }
}

fn workdir(relative: &Path, cwd: Option<&str>) -> Result<String, String> {
    let mut path = PathBuf::new();
    for part in relative.join(cwd.unwrap_or_default()).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => (),
            Component::ParentDir if path.pop() => (),
            _ => return Err("Build working directory must stay inside the workspace".into()),
        }
    }
    let path = path.to_str().ok_or("Image workspace paths must be UTF-8")?;
    if path.contains(['\n', '\r', '$', '\\', '*', '?', '[']) || path.trim() != path {
        return Err("Image workspace path contains unsupported Dockerfile characters".into());
    }
    Ok(format!("/app/{path}").trim_end_matches('/').into())
}

// Recreate the service directory in the final COPY tree.
fn stage_path(directory: &str) -> String {
    format!(
        "/out{}",
        directory.strip_prefix("/app").expect("image workdir")
    )
}

impl ImageRecipe {
    pub(crate) fn render(
        &self,
        context: &Path,
        relative: &Path,
        config: &TakoToml,
    ) -> Result<String, String> {
        let app = context.join(relative);
        let directory = workdir(relative, None)?;
        let base = match self.runtime {
            BuildAdapter::Go => GO,
            BuildAdapter::Rust => RUST,
            BuildAdapter::Bun => BUN,
            BuildAdapter::Node => NODE,
            BuildAdapter::Unknown => return Err("Use a Dockerfile for this runtime".into()),
        };
        let js = matches!(self.runtime, BuildAdapter::Bun | BuildAdapter::Node)
            .then(|| javascript::Plan::resolve(context, &app, config))
            .transpose()?;
        let source = js.as_ref().filter(|_| !config.compiled);
        let builder = config.build.builder_image.as_deref().unwrap_or(base);
        let mut file = Dockerfile(format!("FROM {builder} AS build\nWORKDIR /app\n"));
        if let Some(js) = &js {
            js.setup(&mut file, self.runtime, config, javascript::Stage::Builder);
        }
        if let Some(setup) = &config.build.builder_setup {
            file.stage(self.runtime, "/app", setup);
        }
        if self.runtime == BuildAdapter::Go
            && relative.as_os_str().is_empty()
            && context.join("go.sum").is_file()
            // A replace directive may refer to another module in the source
            // tree. Let go build resolve it after COPY instead of prefetching.
            && std::fs::read_to_string(context.join("go.mod")).is_ok_and(|module| {
                !module.lines().any(|line| line.trim_start().starts_with("replace"))
            })
            && !context.join("go.work").is_file()
            && !context.join("vendor").exists()
            && config.build_stages.is_empty()
            && config.build.install.is_none()
        {
            file.line("COPY go.mod go.sum ./");
            file.run(&["go", "mod", "download"]);
        }
        let dependencies_first = relative.as_os_str().is_empty()
            && js
                .as_ref()
                .is_some_and(|js| js.dependency_layer(&mut file, context));
        if !dependencies_first {
            file.line("COPY . .");
        }
        file.line("ARG TARGETPLATFORM");
        file.line("ENV TAKO_BUILD_TARGET=$TARGETPLATFORM");
        file.line(&format!("WORKDIR {directory}"));
        file.line(&format!(
            "ENV TAKO_APP_DIR={}",
            serde_json::to_string(&directory).unwrap()
        ));
        if let Some(js) = &js {
            js.install(&mut file, self.runtime);
        }
        if dependencies_first {
            file.line("COPY . .");
        }
        let mut excludes = Vec::new();
        if config.build_stages.is_empty() {
            let cwd = workdir(relative, config.build.cwd.as_deref())?;
            if let Some(Install::Command(command)) = &config.build.install {
                file.stage(self.runtime, &cwd, command);
            }
            if let Some(command) = &config.build.run {
                file.stage(self.runtime, &cwd, command);
            }
            excludes.extend(
                config
                    .build
                    .exclude
                    .iter()
                    .map(|glob| (directory.clone(), glob)),
            );
        } else {
            for stage in &config.build_stages {
                let cwd = workdir(relative, stage.cwd.as_deref())?;
                if let Some(Install::Command(command)) = &stage.install {
                    file.stage(self.runtime, &cwd, command);
                }
                file.stage(self.runtime, &cwd, &stage.run);
                excludes.extend(stage.exclude.iter().map(|glob| (cwd.clone(), glob)));
            }
        }
        let default_build = config.build_stages.is_empty() && config.build.run.is_none();
        let mut command = config.start.clone();
        file.run(&["mkdir", "-p", "/out", "/tako-public"]);
        if let Some(js) = &js {
            js.build(&mut file, self.runtime);
            if config.compiled {
                bun::finish(&mut file, self, &app, &mut command, config)?;
            }
        } else {
            self.compiled(&mut file, &app, context, default_build, &mut command)?;
        }
        for (cwd, pattern) in excludes {
            file.run(&[
                "sh",
                "-ec",
                r#"cd "$1" && find . -mindepth 1 -path "./$2" -prune -exec rm -rf -- {} +"#,
                "exclude",
                &cwd,
                pattern,
            ]);
        }
        if !config.build.include.is_empty() && source.is_none_or(|js| js.next) {
            let rules = include_rules(&config.build.include)?;
            let out = if source.is_some() {
                stage_path(&directory)
            } else {
                "/out".into()
            };
            file.run(&["mkdir", "-p", &out]);
            let mut args = vec!["sh", "-ec", COLLECT_INCLUDES, "include", &out];
            args.extend(rules.iter().map(String::as_str));
            file.run(&args);
        }
        for root in &self.assets {
            file.run(&[
                "sh",
                "-ec",
                r#"if [ -d "$1" ]; then cp -a -- "$1/." /tako-public/; fi"#,
                "assets",
                root,
            ]);
        }
        if js.is_some() && !self.assets.is_empty() {
            file.run(&[
                "find",
                "/tako-public",
                "-name",
                "node_modules",
                "-prune",
                "-exec",
                "rm",
                "-rf",
                "--",
                "{}",
                "+",
            ]);
        }
        let activation = if let Some(js) = source {
            js.finish(&mut file, self, config, &mut command);
            js.activation(config, &directory)
        } else if let Some(Install::Command(args)) = &config.install {
            args.clone()
        } else {
            vec![]
        };

        if let Some(runtime) = config
            .build
            .runtime_image
            .as_deref()
            .or(source.map(|_| base))
        {
            file.line(&format!("FROM {runtime} AS runtime"));
        } else {
            runtime::finish(&mut file, self.runtime);
        }
        // Single-quoted Dockerfile labels suppress variable expansion; JSON
        // escapes apostrophes and line breaks without shell interpretation.
        let label = serde_json::to_string(&activation)
            .unwrap()
            .replace('\'', r"\u0027");
        file.line(&format!("LABEL sh.tako.install='{label}'"));
        file.line("WORKDIR /app");
        if let Some(js) = source {
            js.setup(
                &mut file,
                self.runtime,
                config,
                javascript::Stage::Runtime {
                    installing: !activation.is_empty(),
                },
            );
        }
        if let Some(setup) = &config.build.runtime_setup {
            file.run(&["sh", "-ec", setup]);
        }
        if let Some(js) = source {
            js.copy_source(&mut file, config, &directory, !activation.is_empty());
        } else {
            file.line("COPY --from=build /out/ /app/");
            if config.compiled {
                file.line("COPY --from=build /tako-bin/ /usr/local/bin/");
            }
        }
        if js.is_some() {
            file.line("ENV NODE_ENV=production TAKO_RELEASE_ROLE=http");
        }
        if !self.assets.is_empty() {
            file.line("COPY --from=build /tako-public/ /tako-public/");
        }
        let port = config.container_options.port;
        file.line(&format!("ENV HOST=0.0.0.0 PORT={port}\nEXPOSE {port}"));
        file.exec(
            "CMD",
            &command.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        Ok(file.0)
    }

    fn compiled(
        &self,
        file: &mut Dockerfile,
        app: &Path,
        context: &Path,
        default_build: bool,
        command: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut cargo_bins = Vec::new();
        let mut executable = command
            .first()
            .map(|value| value.strip_prefix("./").unwrap_or(value).to_string())
            .unwrap_or_else(|| self.main.clone());
        if self.runtime == BuildAdapter::Rust && default_build {
            if command.is_empty() {
                executable = "app".into();
            }
            validate_executable(&executable)?;
            cargo_bins.push(rust::binary(context, app, &self.main)?);
        } else {
            validate_executable(&executable)?;
            if default_build {
                file.run(&[
                    "go",
                    "build",
                    "-trimpath",
                    "-buildvcs=false",
                    "-o",
                    &format!("/out/{executable}"),
                    ".",
                ]);
            } else {
                file.run(&["cp", "--parents", "--", &executable, "/out/"]);
            }
        }
        if self.runtime == BuildAdapter::Go && app.join("cmd/worker/main.go").is_file() {
            if default_build {
                file.run(&[
                    "go",
                    "build",
                    "-trimpath",
                    "-buildvcs=false",
                    "-o",
                    "/out/worker",
                    "./cmd/worker",
                ]);
            } else {
                file.run(&["cp", "worker", "/out/worker"]);
            }
        }
        for program in &self.programs {
            let path = program.strip_prefix("./").unwrap_or(program);
            if path == executable
                || (path == "worker"
                    && self.runtime == BuildAdapter::Go
                    && app.join("cmd/worker/main.go").is_file())
            {
                continue;
            }
            validate_executable(path)?;
            if default_build
                && self.runtime == BuildAdapter::Rust
                && !path.contains('/')
                && !app.join(path).exists()
            {
                cargo_bins.push(rust::binary(context, app, path)?);
                continue;
            }
            if default_build
                && self.runtime == BuildAdapter::Go
                && app.join("cmd").join(path).join("main.go").is_file()
            {
                file.run(&[
                    "go",
                    "build",
                    "-trimpath",
                    "-buildvcs=false",
                    "-o",
                    &format!("/out/{path}"),
                    &format!("./cmd/{path}"),
                ]);
            } else {
                file.run(&["cp", "--parents", "--", path, "/out/"]);
            }
            file.run(&["test", "-x", &format!("/out/{path}")]);
        }
        if !cargo_bins.is_empty() {
            rust::compile(file, &cargo_bins, &executable);
        }
        file.run(&["test", "-x", &format!("/out/{executable}")]);
        if command.is_empty() {
            command.push(format!("./{executable}"));
        } else if !command[0].contains('/') {
            command[0] = format!("./{executable}");
        }
        Ok(())
    }
}

fn validate_executable(executable: &str) -> Result<(), String> {
    if executable.is_empty()
        || Path::new(executable)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("Configure a project-relative executable path with main or start".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
