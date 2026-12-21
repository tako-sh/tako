//! Render generated Dockerfiles on the deploy client. Record the production
//! install command in the image for deployment, promotion and rollback.
use std::path::{Component, Path, PathBuf};

use super::BuildAdapter;
use crate::config::{Install, TakoToml};

mod bun;
mod javascript;
mod runtime;
mod rust;
mod toolchain;

const SLIM: &str =
    "debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e";

const JS_ENTRY: &str = ".tako-release.generated.mjs";
pub(crate) const BUN_APP: &str = "/usr/local/bin/tako-app";

pub(crate) struct ImageRecipe {
    pub cache_scope: String,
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

#[derive(Default)]
struct Dockerfile {
    cache_scope: String,
    helper_stages: std::collections::BTreeMap<&'static str, String>,
    body: String,
}

impl Dockerfile {
    fn line(&mut self, instruction: &str) {
        self.body.push_str(instruction);
        self.body.push('\n');
    }

    fn exec(&mut self, instruction: &str, argv: &[&str]) {
        let json = serde_json::to_string(argv).expect("strings are JSON-safe");
        let instruction = instruction.replace("${TAKO_PACKAGE_CACHE}", &self.cache_scope);
        self.line(&format!("{instruction} {json}"));
    }

    fn run(&mut self, argv: &[&str]) {
        self.exec("RUN", argv);
    }

    fn go_build(&mut self, executable: &str, package: &str) {
        // COPY invalidates the build step on every edit. Go can still
        // reuse unchanged packages across HTTP, worker and hook builds.
        self.exec(
            "RUN --mount=type=cache,target=/root/.cache/go-build,id=tako-go-${TAKO_PACKAGE_CACHE}",
            &[
                "go",
                "build",
                "-trimpath",
                "-buildvcs=false",
                "-o",
                &format!("/out/{executable}"),
                package,
            ],
        );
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
        let (cargo_app, cargo_cwd) = if self.runtime == BuildAdapter::Rust {
            let cwd = workdir(relative, config.build.cwd.as_deref())?;
            let rel = cwd
                .strip_prefix("/app")
                .unwrap_or("")
                .trim_start_matches('/');
            (context.join(rel), cwd)
        } else {
            (app.clone(), directory.clone())
        };
        let tools = self
            .runtime
            .toolchain(config.runtime_version_pin.as_deref())?;
        let js = matches!(self.runtime, BuildAdapter::Bun | BuildAdapter::Node)
            .then(|| javascript::Plan::resolve(context, &app, self.runtime, config))
            .transpose()?;
        let source = js.as_ref().filter(|_| !config.compile);
        let mut file = Dockerfile {
            cache_scope: self.cache_scope.clone(),
            ..Default::default()
        };
        tools.stage(
            &mut file,
            "build",
            config.build.builder_image.as_deref(),
            js.as_ref()
                .is_some_and(|js| js.uses_nub(javascript::Stage::Builder, config)),
        );
        file.line("WORKDIR /app");
        if let Some(js) = &js {
            js.setup(&mut file, self.runtime, config, javascript::Stage::Builder)?;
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
            file.line("# tako:dependencies");
            file.run(&["go", "mod", "download"]);
        }
        let dependencies_first = js.as_ref().is_some_and(|js| js.dependency_layer(&mut file));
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
            // WORKDIR now points at the service. Restore the workspace at
            // its original root so links created during install stay valid.
            file.line(if directory == "/app" {
                "COPY . ."
            } else {
                "COPY . /app/"
            });
        }
        let mut excludes = Vec::new();
        if config.build_stages.is_empty() {
            let cwd = workdir(relative, config.build.cwd.as_deref())?;
            if let Some(Install::Command(command)) = &config.build.install {
                file.line("# tako:dependencies");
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
                    file.line("# tako:dependencies");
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
            if config.compile {
                bun::finish(&mut file, self, &app, &mut command, config)?;
            }
        } else {
            self.compiled(
                &mut file,
                &app,
                &cargo_app,
                &cargo_cwd,
                &directory,
                context,
                default_build,
                &mut command,
            )?;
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

        let runtime_stage = javascript::Stage::Runtime {
            installing: !activation.is_empty(),
        };
        if let Some(js) = &js {
            tools.stage(
                &mut file,
                "runtime",
                config.build.runtime_image.as_deref(),
                js.uses_nub(runtime_stage, config),
            );
        } else if let Some(runtime) = &config.build.runtime_image {
            file.line(&format!("FROM {runtime} AS runtime"));
        } else {
            runtime::finish(&mut file);
        }
        // Single-quoted Dockerfile labels suppress variable expansion; JSON
        // escapes apostrophes and line breaks without shell interpretation.
        let label = serde_json::to_string(&activation)
            .unwrap()
            .replace('\'', r"\u0027");
        file.line(&format!("LABEL sh.tako.install='{label}'"));
        file.line("WORKDIR /app");
        if let Some(js) = source {
            js.setup(&mut file, self.runtime, config, runtime_stage)?;
        }
        if let Some(setup) = &config.build.runtime_setup {
            file.run(&["sh", "-ec", setup]);
        }
        // Keep unchanged public files independent of the application layer.
        if !self.assets.is_empty() {
            file.line("COPY --from=build /tako-public/ /tako-public/");
        }
        if js.is_some() && config.build.runtime_image.is_some() {
            // Fail the build if the base lacks libraries for this target.
            file.run(&[self.runtime.id(), "--version"]);
        }
        if let Some(js) = source {
            js.copy_source(&mut file, config, &directory, !activation.is_empty());
        } else {
            file.line("COPY --from=build /out/ /app/");
            if config.compile {
                file.line("COPY --from=build /tako-bin/ /usr/local/bin/");
            }
        }
        if js.is_some() {
            file.line("ENV NODE_ENV=production TAKO_RELEASE_ROLE=http");
        }
        let port = config.container_options.port;
        file.line(&format!("ENV HOST=0.0.0.0 PORT={port}\nEXPOSE {port}"));
        file.exec(
            "CMD",
            &command.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let mut rendered = String::new();
        for stage in file.helper_stages.into_values() {
            rendered.push_str(&stage);
        }
        rendered.push_str(&file.body);
        Ok(rendered)
    }

    #[allow(clippy::too_many_arguments)]
    fn compiled(
        &self,
        file: &mut Dockerfile,
        app: &Path,
        cargo_app: &Path,
        cargo_workdir: &str,
        image_workdir: &str,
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
            cargo_bins.push(super::cargo::binary(context, cargo_app, &self.main)?);
        } else {
            validate_executable(&executable)?;
            if default_build {
                file.go_build(&executable, ".");
            } else {
                file.run(&["cp", "--parents", "--", &executable, "/out/"]);
            }
        }
        if self.runtime == BuildAdapter::Go && app.join("cmd/worker/main.go").is_file() {
            if default_build {
                file.go_build("worker", "./cmd/worker");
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
                && !cargo_app.join(path).exists()
            {
                cargo_bins.push(super::cargo::binary(context, cargo_app, path)?);
                continue;
            }
            if default_build
                && self.runtime == BuildAdapter::Go
                && app.join("cmd").join(path).join("main.go").is_file()
            {
                file.go_build(path, &format!("./cmd/{path}"));
            } else {
                file.run(&["cp", "--parents", "--", path, "/out/"]);
            }
            file.run(&["test", "-x", &format!("/out/{path}")]);
        }
        if !cargo_bins.is_empty() {
            let moved = cargo_workdir != image_workdir;
            if moved {
                file.line(&format!("WORKDIR {cargo_workdir}"));
            }
            rust::compile(file, &cargo_bins, &executable);
            if moved {
                file.line(&format!("WORKDIR {image_workdir}"));
            }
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
