//! Dockerfiles are rendered on the deploy client. All project commands execute
//! in the target-platform build stage, including dependency installation.
use std::path::{Component, Path, PathBuf};

use super::BuildAdapter;
use crate::config::TakoToml;

mod javascript;
mod rust;

// Multi-platform indexes shared with the documented SDK Dockerfiles and CI.
const GO: &str =
    "golang:1.27-bookworm@sha256:ce59b41415e2524ae99926fe1f37ce48ba8c194dcbd2a56a65436cdcefa2bd34";
const RUST: &str =
    "rust:1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85";
const SLIM: &str =
    "debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e";
const NODE: &str =
    "node:24-bookworm-slim@sha256:f3690d9da7fcdea20facb2f14f08cbd0f6e442164d8b4bae44f11e850597b48f";
const BUN: &str =
    "oven/bun:1@sha256:3aa040e5445efa09d75bb428a64ba50db13e2b3ac9b6b0c7f145615f62b2ee18";

pub(crate) struct ImageRecipe {
    pub runtime: BuildAdapter,
    pub main: String,
    pub assets: Vec<String>,
    pub programs: std::collections::BTreeSet<String>,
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

    fn stage(&mut self, directory: &str, command: &str) {
        // The script is deliberately a shell program, but is always passed as
        // one argument. Newlines cannot inject another Dockerfile instruction.
        self.run(&[
            "sh",
            "-ec",
            r#"cd "$1" && exec sh -ec "$2""#,
            "stage",
            directory,
            command,
        ]);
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

impl ImageRecipe {
    pub(crate) fn render(
        &self,
        context: &Path,
        relative: &Path,
        config: &TakoToml,
    ) -> Result<String, String> {
        let app = context.join(relative);
        let directory = workdir(relative, None)?;
        let (base, runtime) = match self.runtime {
            BuildAdapter::Go => (GO, SLIM),
            BuildAdapter::Rust => (RUST, SLIM),
            BuildAdapter::Bun => (BUN, BUN),
            BuildAdapter::Node => (NODE, NODE),
            BuildAdapter::Unknown => return Err("Use a Dockerfile for this runtime".into()),
        };
        let mut file = Dockerfile(format!("FROM {base} AS build\nWORKDIR /app\n"));
        if self.runtime == BuildAdapter::Node || self.runtime == BuildAdapter::Bun {
            file.line("RUN apt-get update && apt-get install -y --no-install-recommends python3 make g++ git ca-certificates");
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
        let js = matches!(self.runtime, BuildAdapter::Bun | BuildAdapter::Node);
        let custom_install = if config.build_stages.is_empty() {
            config.build.install.is_some()
        } else {
            config.build_stages.iter().any(|s| s.install.is_some())
        };
        let dependencies_first = js
            && relative.as_os_str().is_empty()
            && !custom_install
            && javascript::dependency_layer(&mut file, context, self.runtime);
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
        let manager = if js && !custom_install {
            Some(javascript::install(&mut file, context, &app, self.runtime)?)
        } else {
            None
        };
        if dependencies_first {
            file.line("COPY . .");
        }
        let production_root = manager
            .as_ref()
            .map_or_else(|| "/app".to_owned(), |m| m.root.clone());
        let mut excludes = Vec::new();
        if config.build_stages.is_empty() {
            let cwd = workdir(relative, config.build.cwd.as_deref())?;
            if let Some(command) = &config.build.install {
                file.stage(&cwd, command);
            }
            if let Some(command) = &config.build.run {
                file.stage(&cwd, command);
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
                if let Some(command) = &stage.install {
                    file.stage(&cwd, command);
                }
                file.stage(&cwd, &stage.run);
                excludes.extend(stage.exclude.iter().map(|glob| (cwd.clone(), glob)));
            }
        }
        let default_build = config.build_stages.is_empty() && config.build.run.is_none();
        let mut command = config.start.clone();
        file.run(&["mkdir", "-p", "/out", "/tako-public"]);
        if js {
            javascript::finish(
                &mut file,
                self,
                &app,
                manager,
                default_build,
                &mut command,
                config,
            )?;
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
        if !js {
            for pattern in &config.build.include {
                file.run(&["sh", "-ec", r#"find . -type f \( -path "./$1" -o -path "./$1/*" \) -exec cp --parents -t /out -- {} +"#, "include", pattern]);
            }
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
        let nested_js = js && production_root != "/app";
        if nested_js {
            javascript::stage_linked_packages(&mut file, self.runtime, &production_root);
        }
        file.line(&format!("FROM {runtime} AS runtime"));
        if js {
            // Preserve workspace symlinks while omitting unrelated sibling projects.
            let source = format!("{production_root}/");
            file.exec("COPY --from=build", &[&source, &source]);
            if nested_js {
                file.line("COPY --from=build /out/linked/ /app/");
            }
            file.line(&format!("WORKDIR {directory}"));
            file.line("ENV NODE_ENV=production");
        } else {
            file.line("RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*");
            file.line("WORKDIR /app");
            file.line("COPY --from=build /out/ /app/");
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
        let mut executable = command
            .first()
            .map(|value| value.strip_prefix("./").unwrap_or(value).to_string())
            .unwrap_or_else(|| self.main.clone());
        if self.runtime == BuildAdapter::Rust && default_build {
            if command.is_empty() {
                executable = "app".into();
            }
            validate_executable(&executable)?;
            let name = rust::binary(context, app, &self.main)?;
            file.run(&[
                "cargo",
                "build",
                "--release",
                "--locked",
                "--bin",
                &name,
                "--target-dir",
                "/cargo-output",
            ]);
            file.run(&[
                "install",
                "-D",
                &format!("/cargo-output/release/{name}"),
                &format!("/out/{executable}"),
            ]);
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
                let name = rust::binary(context, app, path)?;
                file.run(&[
                    "cargo",
                    "build",
                    "--release",
                    "--locked",
                    "--bin",
                    &name,
                    "--target-dir",
                    "/cargo-output",
                ]);
                file.run(&[
                    "install",
                    "-D",
                    &format!("/cargo-output/release/{name}"),
                    &format!("/out/{name}"),
                ]);
            } else if default_build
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
