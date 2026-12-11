use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tako_core::native_release::{NativeCommand, NativeRelease, NativeTarget, NativeWorker};

use crate::build::BuildAdapter;
use crate::build::js;
use crate::config::TakoToml;

use super::super::manifest::normalize_main_path;

const BUN_FLAGS: &[&str] = &[
    "--compile",
    "--no-install",
    "--no-compile-autoload-dotenv",
    "--no-compile-autoload-bunfig",
];
const BUN_EXECUTABLE: &str = "bin/app";
const BUN_HELPER_EXECUTABLE: &str = "bin/tako-bun";
const DEFAULT_WORKER: &str = "default";

pub(super) fn build_tempdir(source_root: &Path, prefix: &str) -> Result<tempfile::TempDir, String> {
    let directory = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|error| error.to_string())?;
    let absolute = |path: &Path| path.canonicalize().map_err(|error| error.to_string());
    if absolute(directory.path())?.starts_with(absolute(source_root)?) {
        return Err(
            "Set TMPDIR to a directory outside the source workspace before building.".into(),
        );
    }
    Ok(directory)
}

pub(super) fn go_build_flags() -> String {
    // The build tree excludes .git. Release identity comes from the manifest.
    format!(
        "{} -buildvcs=false",
        std::env::var("GOFLAGS").unwrap_or_default()
    )
}

pub(super) struct CompilerIdentity {
    pub fingerprint: String,
    pub bun_version: Option<String>,
}

pub(super) fn compiler_identity(
    runtime: BuildAdapter,
    app: &Path,
) -> Result<CompilerIdentity, String> {
    let mut bun_version = None;
    let fingerprint = match runtime {
        BuildAdapter::Bun => {
            let version = bun_compiler_version(app)?;
            let fingerprint = format!(
                "Bun {version} {} (HTTP {BUN_EXECUTABLE}, helper {BUN_HELPER_EXECUTABLE})",
                BUN_FLAGS.join(" ")
            );
            bun_version = Some(version);
            fingerprint
        }
        BuildAdapter::Go => {
            let mut cmd = Command::new("go");
            cmd.arg("version").current_dir(app);
            let version = run(&mut cmd, "Check builder Go")?;
            format!("{} {}", version.trim(), go_build_flags().trim())
        }
        _ => "packaged native executable".into(),
    };
    Ok(CompilerIdentity {
        fingerprint,
        bun_version,
    })
}

fn bun_compiler_version(app: &Path) -> Result<String, String> {
    let mut cmd = Command::new("bun");
    cmd.arg("--version").current_dir(app);
    let output = run(&mut cmd, "Check builder Bun")?;
    let version = output.trim();
    if version.is_empty() {
        return Err("Builder Bun did not report a version".to_string());
    }
    Ok(version.to_owned())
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

fn is_bun_hook_path(path: &Path) -> bool {
    is_js_path(path)
        || matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("cjs" | "cts" | "jsx")
        )
}

pub(super) fn generate_js(
    app: &Path,
    config: &TakoToml,
    env: &str,
    secret_names: &[String],
) -> Result<(), String> {
    js::write_release_declarations(app, config, env, secret_names).map_err(|error| {
        format!(
            "Generate Tako declarations in the build workspace: {error}\nPrepare the project dependencies before deploying."
        )
    })?;
    Ok(())
}

fn compile_bun(
    app: &Path,
    expected_version: &str,
    target: NativeTarget,
    executable: &str,
    main: Option<&str>,
    hook: Option<&str>,
    modules: &BunModules,
) -> Result<(), String> {
    // A version-manager shim can resolve a different executable in the build workspace.
    let actual_version = bun_compiler_version(app)?;
    if actual_version != expected_version {
        return Err(format!(
            "Builder Bun changed from {expected_version} to {actual_version} in the build workspace. Use the same Bun version in the project and build workspace."
        ));
    }
    let executable_path = app.join(executable);
    match std::fs::symlink_metadata(&executable_path) {
        Ok(_) => {
            return Err(format!(
                "{executable} is reserved for the compiled Tako executable"
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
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
    // The generated entry stays one directory below the app so literal imports resolve
    // like ordinary project modules. The temporary files stay out of the release.
    let temporary = tempfile::Builder::new()
        .prefix(".tako-compile-")
        .tempdir_in(app)
        .map_err(|error| error.to_string())?;
    let entry = temporary.path().join("release.ts");
    let metafile = temporary.path().join("release-metafile.json");
    let compiled = temporary.path().join("app");
    std::fs::write(&entry, entry_source).map_err(|error| error.to_string())?;

    let mut metafile_arg = OsString::from("--metafile=");
    metafile_arg.push(&metafile);
    let mut outfile_arg = OsString::from("--outfile=");
    outfile_arg.push(&compiled);
    let mut cmd = Command::new("bun");
    cmd.arg("build")
        .args(BUN_FLAGS)
        .arg(format!("--target={}", target.bun_target()))
        .arg(metafile_arg)
        .arg(outfile_arg)
        .arg(entry)
        .current_dir(app);
    run(
        &mut cmd,
        &format!(
            "Compile Tako executable for {}. Prepare the project dependencies before deploying. For unsupported dependencies or framework output, deploy with Docker",
            target.label()
        ),
    )?;
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(metafile).map_err(|error| error.to_string())?)
            .map_err(|error| format!("Read Bun compile metadata: {error}"))?;
    if metadata["inputs"]
        .as_object()
        .is_some_and(|inputs| inputs.keys().any(|path| path.ends_with(".node")))
    {
        return Err("Native Bun compilation found a native addon. Use Docker to build and package it for the target ABI.".into());
    }
    publish_bun_executable(&compiled, app, executable)
}

fn publish_bun_executable(compiled: &Path, app: &Path, executable: &str) -> Result<(), String> {
    let bin = app.join("bin");
    if let Err(error) = std::fs::create_dir(&bin)
        && (error.kind() != std::io::ErrorKind::AlreadyExists
            || !std::fs::symlink_metadata(&bin).is_ok_and(|metadata| metadata.is_dir()))
    {
        return Err(format!(
            "Create local executable directory '{}': {error}",
            bin.display()
        ));
    }
    // Hard-linking within the workspace publishes without replacing an existing file or link.
    std::fs::hard_link(compiled, app.join(executable))
        .map_err(|error| format!("Publish compiled Tako executable '{executable}': {error}"))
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
    bun_version: Option<&str>,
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
    let bun_executable = if compile_http {
        BUN_EXECUTABLE
    } else {
        BUN_HELPER_EXECUTABLE
    };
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
        && is_bun_hook_path(Path::new(program))
    {
        let path = normalize_main_path(program, "release")?;
        if !app.join(&path).is_file() {
            return Err(format!("Release hook module '{path}' missing after build"));
        }
        compiled_hook = Some(path);
        *program = bun_executable.to_owned();
    }
    let bun_version = if compile_http || compiled_hook.is_some() || !modules.workflows.is_empty() {
        let version = bun_version.ok_or("Missing builder Bun version")?;
        compile_bun(
            app,
            version,
            target,
            bun_executable,
            compiled_main,
            compiled_hook.as_deref(),
            &modules,
        )?;
        Some(version.to_owned())
    } else {
        None
    };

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
        Some(bun_executable)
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
        bun_version,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_bun_hooks_accept_more_extensions_than_discovered_modules() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path();
        std::fs::create_dir(app.join("workflows")).unwrap();
        for filename in ["hook.cjs", "hook.cts", "hook.jsx"] {
            std::fs::write(app.join("workflows").join(filename), "").unwrap();
            let config = TakoToml::parse(&format!(
                "start = [\"bin/app\"]\nrelease = \"{filename} argument\""
            ))
            .unwrap();
            let error = release_roles(
                app,
                app,
                "",
                &config,
                "production",
                BuildAdapter::Bun,
                None,
                "",
                NativeTarget::LinuxX86_64Glibc,
                &[],
            )
            .unwrap_err();
            assert_eq!(
                error,
                format!("Release hook module '{filename}' missing after build")
            );
        }
        assert!(
            definition_loaders(app, Path::new(""), "workflows")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn bun_helper_does_not_replace_user_executables() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path();
        let compiled = app.join("compiled");
        std::fs::write(&compiled, "compiled Bun helper").unwrap();

        std::fs::create_dir(app.join("bin")).unwrap();
        std::fs::write(app.join(BUN_EXECUTABLE), "custom HTTP executable").unwrap();
        publish_bun_executable(&compiled, app, BUN_HELPER_EXECUTABLE).unwrap();
        assert_eq!(
            std::fs::read_to_string(app.join(BUN_EXECUTABLE)).unwrap(),
            "custom HTTP executable"
        );
        assert_eq!(
            std::fs::read_to_string(app.join(BUN_HELPER_EXECUTABLE)).unwrap(),
            "compiled Bun helper"
        );

        let replacement = app.join("replacement");
        std::fs::write(&replacement, "different compiler output").unwrap();
        assert!(publish_bun_executable(&replacement, app, BUN_HELPER_EXECUTABLE).is_err());
        assert_eq!(
            std::fs::read_to_string(app.join(BUN_HELPER_EXECUTABLE)).unwrap(),
            "compiled Bun helper"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bun_helper_cannot_be_published_through_an_external_bin_link() {
        let app = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let compiled = app.path().join("compiled");
        std::fs::write(&compiled, "compiled Bun helper").unwrap();
        std::os::unix::fs::symlink(outside.path(), app.path().join("bin")).unwrap();

        assert!(publish_bun_executable(&compiled, app.path(), BUN_HELPER_EXECUTABLE).is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn native_build_directory_is_outside_the_project() {
        let source = tempfile::tempdir().unwrap();
        let build = build_tempdir(source.path(), "native-isolation-test-").unwrap();
        assert!(
            !build
                .path()
                .canonicalize()
                .unwrap()
                .starts_with(source.path().canonicalize().unwrap())
        );
    }
}
