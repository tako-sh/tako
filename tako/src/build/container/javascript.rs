//! Frozen installs and the files shared by JavaScript release roles.
use std::path::Path;

use super::{BuildAdapter, Dockerfile, ImageRecipe, Install, JS_ENTRY, TakoToml, workdir};

pub(super) const CACHE_RUN: &str = "RUN --mount=type=cache,target=/tako/cache,id=tako-js-${TAKO_PACKAGE_CACHE}-${TARGETARCH},sharing=locked";

#[derive(Clone, Copy, PartialEq)]
enum Manager {
    Bun,
    Npm,
    Pnpm,
}

impl Manager {
    fn detect(root: &Path) -> Vec<Self> {
        [
            (Self::Bun, ["bun.lock", "bun.lockb"].as_slice()),
            (Self::Pnpm, &["pnpm-lock.yaml"]),
            (Self::Npm, &["package-lock.json", "npm-shrinkwrap.json"]),
        ]
        .into_iter()
        .filter_map(|(manager, locks)| {
            locks
                .iter()
                .any(|lock| root.join(lock).is_file())
                .then_some(manager)
        })
        .collect()
    }

    fn program(self) -> &'static str {
        match self {
            Self::Bun => "bun",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
        }
    }

    fn install(self, production: bool) -> &'static str {
        match (self, production) {
            (Self::Bun, false) => "bun install --frozen-lockfile",
            (Self::Bun, true) => "bun install --production --frozen-lockfile",
            // npm can walk past the nearest lockfile into an enclosing
            // workspace. Use the root we selected, including its own members.
            (Self::Npm, false) => "npm ci --include=dev --no-audit --no-fund --prefix .",
            (Self::Npm, true) => {
                "npm ci --omit=dev --no-audit --no-fund --prefer-offline --prefix ."
            }
            (Self::Pnpm, false) => "pnpm install --frozen-lockfile",
            (Self::Pnpm, true) => "pnpm install --prod --frozen-lockfile",
        }
    }
}

impl ImageRecipe {
    pub(crate) fn js_dispatcher(runtime: BuildAdapter) -> Vec<String> {
        Self::js_command(runtime, JS_ENTRY)
    }

    fn js_command(runtime: BuildAdapter, script: &str) -> Vec<String> {
        // A missing dependency must fail startup even when install=false.
        if runtime == BuildAdapter::Bun {
            vec!["bun".into(), "--no-install".into(), script.into()]
        } else {
            vec!["node".into(), script.into()]
        }
    }
}

pub(super) enum Stage {
    Builder,
    Runtime { installing: bool },
}

pub(super) struct Plan {
    // The package manager and the source tree share a root. The service
    // still starts in the project directory, which may be several levels down.
    root: String,
    patches: Vec<String>,
    manager: Option<Manager>,
    pnpm: Option<String>,
    auto_install: bool,
    default_build: bool,
    pub next: bool,
    builds: bool,
}

impl Plan {
    pub fn resolve(context: &Path, app: &Path, config: &TakoToml) -> Result<Self, String> {
        let (root, managers) = app
            .ancestors()
            .take_while(|p| p.starts_with(context))
            .map(|dir| (dir, Manager::detect(dir)))
            .find(|(_, managers)| !managers.is_empty())
            .unwrap_or((app, vec![]));
        let metadata = package(root);
        let pin = metadata
            .as_ref()
            .and_then(|pkg| pkg["packageManager"].as_str());
        let manager = match managers.as_slice() {
            [] => None,
            [only] => Some(*only),
            choices => {
                let name = pin.and_then(|id| id.split_once('@')).map(|(name, _)| name);
                Some(*choices.iter().find(|m| Some(m.program()) == name).ok_or(
                    "Multiple JavaScript lockfiles found. Set packageManager in package.json or remove the unused lockfiles."
                )?)
            }
        };
        let pnpm = pin
            .and_then(|id| id.strip_prefix("pnpm@"))
            .map(|version| version.split('+').next().unwrap().to_owned());
        if let Some(version) = &pnpm
            && (version.split('.').count() != 3
                || !version.split('.').all(|n| n.parse::<u32>().is_ok()))
        {
            return Err("Pin packageManager to an exact pnpm version such as pnpm@10.34.10".into());
        }
        let next = config
            .preset
            .as_deref()
            .is_some_and(crate::build::is_nextjs_preset);
        let default_build = config.build_stages.is_empty()
            && config.build.run.is_none()
            && package(app).is_some_and(|p| p["scripts"]["build"].is_string());
        let builds = config.compile
            || next
            || default_build
            || config.build.run.is_some()
            || !config.build_stages.is_empty()
            || matches!(config.build.install, Some(Install::Command(_)));
        let auto_install = config.build.install.is_none()
            && config
                .build_stages
                .iter()
                .all(|stage| stage.install.is_none())
            && builds;
        let auto_production = !config.compile && !next && config.install.is_none();
        if auto_install || auto_production {
            if manager.is_none() {
                return Err(
                    "Commit a Bun, npm or pnpm lockfile or override the install step in tako.toml"
                        .into(),
                );
            }
            if manager == Some(Manager::Pnpm) && pnpm.is_none() {
                return Err(
                    "Pin packageManager to pnpm@X.Y.Z in the package.json beside pnpm-lock.yaml"
                        .into(),
                );
            }
        }
        let patches = if app != root && !config.compile && !next {
            workspace_patches(root, metadata.as_ref(), manager)?
        } else {
            vec![]
        };
        Ok(Self {
            root: workdir(root.strip_prefix(context).unwrap(), None)?,
            patches,
            manager,
            pnpm,
            auto_install,
            default_build,
            next,
            builds,
        })
    }

    pub fn setup(
        &self,
        file: &mut Dockerfile,
        runtime: BuildAdapter,
        config: &TakoToml,
        stage: Stage,
    ) -> Result<(), String> {
        if self.next {
            file.line("ENV NEXT_TELEMETRY_DISABLED=1");
        }
        match stage {
            Stage::Builder => {
                if self.builds && config.build.builder_image.is_none() {
                    file.line("RUN apt-get update && apt-get install -y --no-install-recommends python3 make g++ git ca-certificates");
                }
                for (name, value) in tako_core::container::INSTALL_CACHE_ENV {
                    file.line(&format!("ENV {name}={value}"));
                }
            }
            Stage::Runtime { installing } => {
                if installing && config.container_options.user.is_some() {
                    // Tool provisioning needs write access on a custom base.
                    // copy_source switches to the configured app identity.
                    file.line("USER 0:0");
                }
                if !installing && config.start.is_empty() && config.build.runtime_setup.is_none() {
                    return Ok(());
                }
            }
        }
        file.line("ARG TARGETARCH");
        file.line(&format!(
            "ARG TAKO_PACKAGE_CACHE={}",
            config.name.as_deref().unwrap_or("default")
        ));
        if matches!(stage, Stage::Builder) && !self.builds && config.build.builder_setup.is_none() {
            return Ok(());
        }
        // A Node.js app can use bun.lock and a Bun app can use an npm
        // workspace. Install the manager in the image that will execute it.
        if self.manager == Some(Manager::Bun) && runtime == BuildAdapter::Node {
            BuildAdapter::Bun.toolchain(None)?.install(file);
        }
        if runtime == BuildAdapter::Bun
            && (matches!(self.manager, Some(Manager::Npm | Manager::Pnpm)) || self.pnpm.is_some())
        {
            BuildAdapter::Node.toolchain(None)?.install(file);
        }
        if let Some(version) = &self.pnpm {
            file.exec(
                CACHE_RUN,
                &[
                    "npm",
                    "install",
                    "--cache=/tako/cache/npm",
                    "--global",
                    "--no-audit",
                    "--no-fund",
                    &format!("pnpm@{version}"),
                ],
            );
        }
        Ok(())
    }

    pub fn copy_source(
        &self,
        file: &mut Dockerfile,
        config: &TakoToml,
        directory: &str,
        installing: bool,
    ) {
        if let Some(user) = config
            .container_options
            .user
            .as_ref()
            .filter(|_| installing)
        {
            // COPY --chown applies to the contents, not the existing /app
            // directory where the workspace installer creates node_modules.
            let owner = format!("{}:{}", user.uid, user.gid);
            file.run(&["chown", &owner, "/app"]);
            file.line(&format!("COPY --from=build --chown={owner} /out/ /app/"));
            file.line(&format!("USER {owner}"));
        } else {
            file.line("COPY --from=build /out/ /app/");
            if installing && config.build.runtime_image.is_some() {
                file.run(&[
                    "sh", "-ec",
                    r#"if [ ! -w "$1" ] || [ ! -w "$2" ]; then echo 'Set container_options.user to the numeric uid and gid that should own the workspace for install.' >&2; exit 1; fi"#,
                    "permissions", if self.next {directory} else {&self.root}, directory
                ]);
            }
        }
        file.line(&format!("WORKDIR {directory}"));
        file.line(&format!(
            "ENV TAKO_APP_ROOT={}",
            serde_json::to_string(config.js_app_root())
                .unwrap()
                .replace('$', r"\$")
        ));
    }

    pub fn dependency_layer(&self, file: &mut Dockerfile, context: &Path) -> bool {
        self.auto_install && self.manager == Some(Manager::Bun) && dependency_layer(file, context)
    }

    pub fn install(&self, file: &mut Dockerfile, runtime: BuildAdapter) {
        if self.auto_install {
            file.stage(runtime, &self.root, self.manager.unwrap().install(false));
        }
    }

    pub fn activation(&self, config: &TakoToml, directory: &str) -> Vec<String> {
        let args = match &config.install {
            Some(Install::Disabled) => return vec![],
            Some(Install::Command(args)) => args.clone(),
            None if self.next => return vec![],
            None => self
                .manager
                .unwrap()
                .install(true)
                .split_ascii_whitespace()
                .map(String::from)
                .collect(),
        };
        if self.root == directory || self.next {
            return args;
        }
        let mut command = vec![
            "sh".into(),
            "-ec".into(),
            r#"cd "$1" && shift && exec "$@""#.into(),
            "install".into(),
            self.root.clone(),
        ];
        command.extend(args);
        command
    }

    pub fn build(&self, file: &mut Dockerfile, runtime: BuildAdapter) {
        if self.default_build {
            let program = self.manager.map_or(
                if runtime == BuildAdapter::Bun {
                    "bun"
                } else {
                    "npm"
                },
                Manager::program,
            );
            file.exec(CACHE_RUN, &[program, "run", "build"]);
        }
    }

    pub fn finish(
        &self,
        file: &mut Dockerfile,
        recipe: &ImageRecipe,
        config: &TakoToml,
        command: &mut Vec<String>,
    ) {
        let sdk_http = command.is_empty() && config.container_options.sdk;
        if recipe.bun_hook.is_some() || config.container_options.sdk || self.next {
            entry(file, recipe, config, sdk_http);
        }
        if command.is_empty() {
            *command = ImageRecipe::js_command(
                recipe.runtime,
                if sdk_http { JS_ENTRY } else { &recipe.main },
            );
        }
        if self.next {
            file.run(&[
                "node",
                "--input-type=module",
                "-e",
                include_str!("nextjs.mjs"),
                JS_ENTRY,
                "/app",
                "/out",
                &recipe.main,
            ]);
        } else {
            let output = super::stage_path(&self.root);
            let mut args = vec![
                recipe.runtime.id(),
                "-e",
                include_str!("workspace.mjs"),
                &self.root,
                &output,
            ];
            args.extend(self.patches.iter().map(String::as_str));
            file.run(&args);
        }
    }
}

// Bun and older pnpm versions record patches in package.json. pnpm also
// supports a workspace YAML mapping, which Node cannot parse on its own.
fn workspace_patches(
    root: &Path,
    package: Option<&serde_json::Value>,
    manager: Option<Manager>,
) -> Result<Vec<String>, String> {
    let mut patches = Vec::new();
    if let Some(package) = package {
        for source in [package, &package["pnpm"]] {
            if let Some(entries) = source["patchedDependencies"].as_object() {
                patches.extend(
                    entries
                        .values()
                        .filter_map(|v| v.as_str().map(str::to_owned)),
                );
            }
        }
    }
    let path = root.join("pnpm-workspace.yaml");
    if manager == Some(Manager::Pnpm) && path.is_file() {
        let bytes = std::fs::read(path).map_err(|e| format!("Read pnpm-workspace.yaml: {e}"))?;
        let mut workspace: serde_yaml_ng::Value =
            serde_yaml_ng::from_slice(&bytes).map_err(|_| "Invalid pnpm-workspace.yaml")?;
        workspace
            .apply_merge()
            .map_err(|_| "Invalid pnpm-workspace.yaml merge")?;
        if let Some(entries) = workspace["patchedDependencies"].as_mapping() {
            patches.extend(
                entries
                    .values()
                    .filter_map(|v| v.as_str().map(str::to_owned)),
            );
        }
    }
    Ok(patches)
}

fn package(app: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(app.join("package.json")).ok()?;
    jsonc_parser::parse_to_serde_value(&raw, &Default::default())
        .ok()
        .flatten()
}

/// Source-free installation is safe for a standalone package without
/// workspace, local file, patch, or lifecycle script dependencies.
fn dependency_layer(file: &mut Dockerfile, context: &Path) -> bool {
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

pub(super) fn entry(
    file: &mut Dockerfile,
    recipe: &ImageRecipe,
    config: &TakoToml,
    sdk_http: bool,
) {
    let node = recipe.runtime == BuildAdapter::Node;
    let settings = serde_json::json!({
        "entry": JS_ENTRY,
        "root": config.js_app_root(),
        "main": sdk_http.then_some(&recipe.main),
        "workerOnly": config.main.is_none() && config.preset.is_none(),
        "hook": recipe.bun_hook,
        "node": node,
    });
    let mut args = vec![recipe.runtime.id()];
    if node {
        args.push("--input-type=module");
    }
    let settings = settings.to_string();
    args.extend(["-e", include_str!("entry.mjs"), &settings]);
    file.run(&args);
}
