use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tako_core::native_release::{NativeCommand, NativeRelease, NativeTarget, NativeWorker};

use crate::build::BuildAdapter;
use crate::build::js::{self, NATIVE_BUN_VERSION};
use crate::config::TakoToml;

use super::super::manifest::normalize_main_path;

const BUN_FLAGS: &[&str] = &[
    "--compile",
    "--no-compile-autoload-dotenv",
    "--no-compile-autoload-bunfig",
];
const BUN_EXECUTABLE: &str = "bin/app";
const DEFAULT_WORKER: &str = "default";

pub(super) fn go_build_flags() -> String {
    // The build tree excludes .git. Release identity comes from the manifest.
    format!(
        "{} -buildvcs=false",
        std::env::var("GOFLAGS").unwrap_or_default()
    )
}

pub(super) fn compiler_identity(
    runtime: BuildAdapter,
    pinned: Option<&str>,
    workspace: &Path,
) -> Result<String, String> {
    match runtime {
        BuildAdapter::Bun => {
            if let Some(pinned) = pinned
                && pinned != NATIVE_BUN_VERSION
            {
                return Err(format!(
                    "Native compilation requires Bun {NATIVE_BUN_VERSION}. Set runtime = \"bun@{NATIVE_BUN_VERSION}\", or deploy with Docker to use Bun {pinned}."
                ));
            }
            let mut cmd = Command::new("bun");
            cmd.arg("--version").current_dir(workspace);
            let output = run(&mut cmd, &format!("Check builder Bun {NATIVE_BUN_VERSION}"))?;
            if output.trim() != NATIVE_BUN_VERSION {
                return Err(format!(
                    "Native compilation requires Bun {NATIVE_BUN_VERSION} on the builder, found {}. Install Bun {NATIVE_BUN_VERSION} or deploy with Docker.",
                    output.trim()
                ));
            }
            Ok(format!("Bun {NATIVE_BUN_VERSION} {}", BUN_FLAGS.join(" ")))
        }
        BuildAdapter::Go => {
            let mut cmd = Command::new("go");
            cmd.arg("version").current_dir(workspace);
            run(&mut cmd, "Check builder Go")
                .map(|version| format!("{} {}", version.trim(), go_build_flags().trim()))
        }
        _ => Ok("packaged native executable".into()),
    }
}

fn manager_name(package_manager: Option<&str>) -> &str {
    package_manager
        .map(|name| name.split('@').next().unwrap_or(name))
        .unwrap_or("bun")
}

pub(super) fn package_manager_identity(
    app: &Path,
    package_manager: Option<&str>,
) -> Result<String, String> {
    let manager = manager_name(package_manager);
    let mut version = Command::new(manager);
    version.arg("--version").current_dir(app);
    let actual = run(&mut version, &format!("Check builder {manager}"))?;
    if let Some((_, pinned)) = package_manager.and_then(|manager| manager.split_once('@'))
        && !pinned.is_empty()
        && actual.trim() != pinned.split('+').next().unwrap_or(pinned)
    {
        return Err(format!(
            "The package_manager setting requires {manager} {pinned} on the builder, found {}",
            actual.trim()
        ));
    }
    Ok(actual.trim().to_owned())
}

pub(super) fn install_js_dependencies(
    workspace: &Path,
    app: &Path,
    package_manager: Option<&str>,
) -> Result<(), String> {
    let manager = manager_name(package_manager);
    let (locks, args): (&[&str], &[&str]) = match manager {
        "bun" => (
            &["bun.lock", "bun.lockb"],
            &["install", "--frozen-lockfile"],
        ),
        "npm" => (&["package-lock.json"], &["ci", "--include=dev"]),
        "pnpm" => (
            &["pnpm-lock.yaml"],
            &["install", "--frozen-lockfile", "--prod=false"],
        ),
        "yarn" => (&["yarn.lock"], &["install", "--immutable"]),
        _ => return Err(format!("Unsupported builder package_manager '{manager}'")),
    };
    let root = app.ancestors().take_while(|path| path.starts_with(workspace))
        .find(|path| locks.iter().any(|name| path.join(name).is_file()))
        .ok_or_else(|| format!(
            "Native Bun builds require a {manager} lockfile ({}). Generate and commit it in the project or workspace root.",
            locks.join(" or ")
        ))?;
    let actual = package_manager_identity(root, package_manager)?;

    let classic_yarn = ["install", "--frozen-lockfile", "--production=false"];
    let mut install = Command::new(manager);
    install
        .args(if manager == "yarn" && actual.starts_with("1.") {
            &classic_yarn
        } else {
            args
        })
        .current_dir(&root)
        .env_remove("NODE_ENV");
    run(
        &mut install,
        &format!("Install locked builder dependencies with {manager}"),
    )?;
    Ok(())
}

fn run(command: &mut Command, context: &str) -> Result<String, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{context}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "{context}: {}\n{}\n{}",
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn import_loader(path: &str) -> String {
    format!(
        "() => import({})",
        serde_json::to_string(&format!("../{path}")).unwrap()
    )
}

fn definition_loaders(app: &Path, root: &Path, kind: &str) -> Result<Vec<String>, String> {
    let dir = root.join(kind);
    let entries = match std::fs::read_dir(app.join(&dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Scan {kind}: {error}")),
    };
    let mut modules = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("Scan {kind}: {error}"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{kind} filename must be UTF-8"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("Read {kind}/{name}: {error}"))?;
        if file_type.is_dir() && !matches!(kind, "workflows" | "network-handlers") {
            return Err(format!("Nested {kind} directory '{name}' is not supported"));
        }
        if !file_type.is_file()
            || name.starts_with(['.', '_'])
            || name.ends_with(".d.ts")
            || name.ends_with(".d.mts")
            || !is_js_path(Path::new(&name))
        {
            continue;
        }
        let path = dir.join(&name).to_string_lossy().replace('\\', "/");
        let name = serde_json::to_string(&name).unwrap();
        modules.push(format!(
            "{{ file: {name}, load: {} }}",
            import_loader(&path)
        ));
    }
    modules.sort();
    Ok(modules)
}

fn is_js_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("ts" | "tsx" | "js" | "mjs" | "mts")
    )
}

pub(super) fn generate_js(
    app: &Path,
    config: &TakoToml,
    env: &str,
    secret_names: &[String],
) -> Result<(), String> {
    js::write_release_declarations(app, config, env, secret_names)
        .map_err(|error| format!("Generate Tako declarations in the build workspace: {error}"))?;
    Ok(())
}

fn compile_bun(
    app: &Path,
    target: NativeTarget,
    main: Option<&str>,
    hook: Option<&str>,
    modules: &BunModules,
) -> Result<(), String> {
    let entry = ".tako/release.ts";
    if app.join(BUN_EXECUTABLE).exists() {
        return Err(format!(
            "{BUN_EXECUTABLE} is reserved for the compiled Tako executable"
        ));
    }
    let app_entry = main
        .map(|main| format!("app: {},", import_loader(main)))
        .unwrap_or_else(|| {
            "app: async () => ({ default: () => new Response(null, { status: 404 }) }),".into()
        });
    let hook_entry = hook
        .map(|hook| format!("hook: {},", import_loader(hook)))
        .unwrap_or_default();
    let entry_source = format!(
        "import {{ startBunRelease }} from 'tako.sh/bun-release';\nawait startBunRelease({{\n  {app_entry}\n  {hook_entry}\n  modules: {{ channels: [{}], presence: [{}], stores: [{}] }},\n  workflows: [{}],\n  networkHandlers: [{}],\n}});\n",
        modules.channels.join(", "),
        modules.presence.join(", "),
        modules.stores.join(", "),
        modules.workflows.join(", "),
        modules.network_handlers.join(", "),
    );
    // Keep the generated entry beside the app so literal imports resolve like
    // regular project modules. The entry is never included in the release.
    std::fs::create_dir_all(app.join(".tako")).map_err(|error| error.to_string())?;
    std::fs::create_dir_all(app.join("bin")).map_err(|error| error.to_string())?;
    std::fs::write(app.join(entry), entry_source).map_err(|error| error.to_string())?;

    let mut cmd = Command::new("bun");
    cmd.arg("build")
        .args(BUN_FLAGS)
        .arg(format!("--target={}", target.bun_target()))
        .arg("--metafile=.tako/release-metafile.json")
        .arg(format!("--outfile={BUN_EXECUTABLE}"))
        .arg(entry)
        .current_dir(app);
    run(
        &mut cmd,
        &format!(
            "Compile Tako executable for {}. For unsupported dependencies or framework output, deploy with Docker",
            target.label()
        ),
    )?;
    let metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(app.join(".tako/release-metafile.json"))
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("Read Bun compile metadata: {error}"))?;
    if metadata["inputs"]
        .as_object()
        .is_some_and(|inputs| inputs.keys().any(|path| path.ends_with(".node")))
    {
        return Err("Native Bun compilation found a native addon. Use Docker to build and package it for the target ABI.".into());
    }
    Ok(())
}

#[derive(Default)]
struct BunModules {
    channels: Vec<String>,
    presence: Vec<String>,
    stores: Vec<String>,
    workflows: Vec<String>,
    network_handlers: Vec<String>,
}

impl BunModules {
    fn discover(app: &Path, config: &TakoToml) -> Result<Self, String> {
        let root = Path::new(config.js_app_root());
        Ok(Self {
            channels: definition_loaders(app, root, "channels")?,
            presence: definition_loaders(app, root, "presence")?,
            stores: definition_loaders(app, root, "stores")?,
            workflows: definition_loaders(app, root, "workflows")?,
            network_handlers: definition_loaders(app, root, "network-handlers")?,
        })
    }
}

fn role_command(app_dir: &str, command: &[String], field: &str) -> Result<NativeCommand, String> {
    let Some((program, args)) = command.split_first() else {
        return Err(format!("{field} needs a packaged executable"));
    };
    let program = normalize_main_path(program, field)?;
    Ok(NativeCommand {
        executable: Path::new(app_dir)
            .join(program)
            .to_string_lossy()
            .replace('\\', "/"),
        args: args.to_vec(),
    })
}

pub(super) fn release_roles(
    workspace: &Path,
    app: &Path,
    app_dir: &str,
    config: &TakoToml,
    env: &str,
    runtime: BuildAdapter,
    main: &str,
    target: NativeTarget,
    worker_configurations: &[Option<&str>],
) -> Result<NativeRelease, String> {
    let mut hook = super::super::resolve_release_command(config, env)
        .map(|command| shlex::split(&command).ok_or("Invalid quoting in release command"))
        .transpose()?;
    let modules = if runtime == BuildAdapter::Bun {
        BunModules::discover(app, config)?
    } else {
        BunModules::default()
    };
    let mut compiled_main = None;
    let mut compiled_hook = None;
    let compile_http = runtime == BuildAdapter::Bun && config.start.is_empty();
    if compile_http && !main.is_empty() {
        if app.join(main).is_file() {
            compiled_main = Some(main);
        } else if config.main.is_some() || config.preset.is_some() || modules.workflows.is_empty() {
            return Err(format!(
                "Bun app entry '{main}' missing after build. Configure the generated server entry with main, or deploy with Docker."
            ));
        }
    }
    if runtime == BuildAdapter::Bun
        && let Some(hook) = hook.as_mut()
        && let Some(program) = hook.first_mut()
        && is_js_path(Path::new(program))
    {
        let path = normalize_main_path(program, "release")?;
        if !app.join(&path).is_file() {
            return Err(format!("Release hook module '{path}' missing after build"));
        }
        compiled_hook = Some(path);
        *program = BUN_EXECUTABLE.to_owned();
    }
    let uses_bun = compile_http || compiled_hook.is_some() || !modules.workflows.is_empty();
    if uses_bun {
        compile_bun(
            app,
            target,
            compiled_main,
            compiled_hook.as_deref(),
            &modules,
        )?;
    }

    let http = if !config.start.is_empty() {
        role_command(app_dir, &config.start, "start")?
    } else {
        role_command(
            app_dir,
            &[if compile_http { BUN_EXECUTABLE } else { main }.into()],
            "main",
        )?
    };
    let hook = hook
        .map(|command| role_command(app_dir, &command, "release"))
        .transpose()?;

    let mut groups = BTreeSet::new();
    let workflow_dir = js::js_app_root_dir(app, config.js_app_root()).join("workflows");
    let default_program = if !modules.workflows.is_empty() {
        groups.extend(
            tako_workflows::workflow_lanes_from_dir(&workflow_dir, 0, 10)
                .into_iter()
                .map(|lane| lane.name),
        );
        Some(BUN_EXECUTABLE)
    } else if runtime == BuildAdapter::Go && app.join("cmd/worker/main.go").is_file() {
        groups.insert(DEFAULT_WORKER.to_string());
        Some("worker")
    } else {
        None
    };

    let workers_for = |server_name: &str| {
        let server = config
            .servers
            .per_server
            .get(server_name)
            .and_then(|server| server.workflows.as_ref());
        let mut groups = groups.clone();
        if config.workflows.base.run.is_some()
            || server.is_some_and(|server| server.base.run.is_some())
        {
            groups.insert(DEFAULT_WORKER.into());
        }
        groups.extend(config.workflows.groups.keys().cloned());
        if let Some(server) = server {
            groups.extend(server.groups.keys().cloned());
        }
        groups.into_iter().map(|group| {
            let effective = config.workflows_for_server_worker(server_name, Some(&group));
            let program = server.and_then(|server| {
                server.groups.get(&group).and_then(|group| group.run.as_deref()).or(server.base.run.as_deref())
            }).or_else(|| config.workflows.groups.get(&group).and_then(|config| config.run.as_deref()))
                .or(config.workflows.base.run.as_deref());
            let fallback = default_program.map(|path| vec![path.into()]);
            let args = program.or(fallback.as_deref())
                .ok_or_else(|| format!("Workflow group '{group}' needs a packaged executable in workflows.{group}.run"))?;
            let command = role_command(app_dir, args, &format!("workflow group '{group}'"))?;
            Ok((group, NativeWorker { command, workers: effective.workers, concurrency: effective.concurrency }))
        }).collect::<Result<BTreeMap<_, _>, String>>()
    };
    let workers = if worker_configurations.contains(&None) {
        workers_for("")?
    } else {
        BTreeMap::new()
    };
    let server_workers = worker_configurations
        .iter()
        .flatten()
        .map(|&name| workers_for(name).map(|workers| (name.to_owned(), workers)))
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let release = NativeRelease {
        target,
        http,
        bun_version: uses_bun.then(|| NATIVE_BUN_VERSION.into()),
        workers,
        server_workers,
        hook,
    };
    release.validate(workspace)?;
    Ok(release)
}

pub(super) fn executable_paths(release: &NativeRelease) -> BTreeSet<PathBuf> {
    std::iter::once(&release.http)
        .chain(release.workers.values().map(|worker| &worker.command))
        .chain(
            release
                .server_workers
                .values()
                .flat_map(|workers| workers.values().map(|worker| &worker.command)),
        )
        .chain(release.hook.iter())
        .map(|command| PathBuf::from(&command.executable))
        .collect()
}
