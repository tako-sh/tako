//! Run a production image on the local Docker client without a deployment.
mod cache;
mod compose;
mod install;

use std::path::Path;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use tako_builder::Platform;
use tako_compose::{BuilderChoice, docker_command};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{BuildAdapter, TakoToml, build_manifest_env_vars, output};
use crate::commands::project_context;
use crate::context::Ctx;

#[derive(Debug, clap::Args)]
pub(crate) struct PreviewOptions {
    /// Port on 127.0.0.1. The container still listens on its configured port.
    #[arg(short, long, default_value_t = 3000, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,

    /// HTTP service to publish when the Compose group has several
    #[arg(long)]
    service: Option<String>,

    /// Select non-secret variables and build settings for this environment
    #[arg(long, default_value = "production")]
    env: String,
}

struct PreviewSession<'a> {
    ui: crate::context::Ui,
    name: &'a str,
    stop: &'a Notify,
}

impl PreviewOptions {
    pub(crate) const BUILD_HELPER: &str = "__tako-preview-build";

    // A native RUN may block in a namespace helper. Let the same process
    // group cancellation as Buildx cover the complete build and export.
    pub(crate) fn build_archive() -> tako_builder::Result<()> {
        let mut args = std::env::args_os().skip(2);
        let mut options = tako_builder::BuildOptions::new(args.next().ok_or("Missing context")?);
        options.dockerfile = Some(args.next().ok_or("Missing Dockerfile")?.into());
        options.platform = Platform::parse(
            &args
                .next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or("Missing preview platform")?,
        )?;
        options.capture_output = true;
        let archive = args.next().ok_or("Missing preview archive")?;
        let tag = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("Missing preview tag")?;
        let image = tokio::runtime::Runtime::new()?.block_on(tako_builder::build(options))?;
        tako_builder::export_docker_archive(&image, Path::new(&archive), &[tag])
            .map_err(|e| e.context("Package preview image"))
    }

    pub(crate) fn run(self, ctx: &Ctx) -> Result<(), Box<dyn std::error::Error>> {
        let project = project_context::resolve_existing(ctx.config())?;
        let config = TakoToml::load_from_file(&project.config_path)?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let cancelled = Arc::new(AtomicBool::new(false));
            let stop = Notify::new();
            let preview = tako_compose::with_command_cancellation(
                cancelled.clone(),
                self.start(ctx.ui, &project.project_dir, &config, &stop),
            );
            tokio::pin!(preview);
            tokio::select! {
                result = &mut preview => return result.map_err(Into::into),
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
            }
            // Let the build helper reap its process group or the attached
            // preview tear down its containers before the CLI exits.
            cancelled.store(true, Ordering::Release);
            stop.notify_one();
            if let Err(error) = preview.await {
                output::error_stderr(&error);
            }
            Err(output::operation_cancelled_error().into())
        })
    }

    async fn start(
        &self,
        ui: crate::context::Ui,
        project: &Path,
        config: &TakoToml,
        stop: &Notify,
    ) -> Result<(), String> {
        let nonce = getrandom::u64().map_err(|e| e.to_string())?;
        let name = format!("tako-preview-{nonce:016x}");
        let session = PreviewSession {
            ui,
            name: &name,
            stop,
        };
        if let Some(compose) = &config.compose {
            let source = super::super::project::source_bundle_root(project, "container");
            let vars = build_manifest_env_vars(
                config.get_merged_vars(&self.env),
                Default::default(),
                &self.env,
                "container",
            );
            return compose::run(&session, project, &source, compose, &vars, self).await;
        }
        if self.service.is_some() {
            return Err("--service requires a Compose project".into());
        }
        let options = &config.container_options;
        options.validate()?;
        if !options.secret_env.is_empty() {
            return Err("Preview cannot supply container_options.secret_env. Use a preview config with non-secret variables.".into());
        }
        let tag = format!("{name}:local");
        let (image, runtime) = if let Some(reference) = &config.image {
            (
                tako_core::container::validate_registry_image(reference)?,
                BuildAdapter::Unknown,
            )
        } else {
            output::hint("Building production image locally…");
            let staged = super::stage_image(project, config, &self.env).await?;
            let built = build_preview(&staged, &tag, config).await;
            if let Err(error) = built {
                // Docker may already have loaded the tag when its client exits.
                // Check this attempt's exact tag before removing anything.
                return Err(failed_build_error(&tag, error).await);
            }
            (tag.as_str(), staged.runtime)
        };
        let result = self
            .run_image(&session, project, config, runtime, image)
            .await;
        if config.image.is_none() {
            remove_image(&tag, result).await
        } else {
            result
        }
    }

    async fn run_image(
        &self,
        session: &PreviewSession<'_>,
        project: &Path,
        config: &TakoToml,
        runtime: BuildAdapter,
        image: &str,
    ) -> Result<(), String> {
        let name = session.name;
        let options = &config.container_options;
        let mut up = docker_command();
        up.args([
            "run",
            "--name",
            name,
            "--publish",
            &format!("127.0.0.1:{}:{}", self.port, options.port),
            "--pull=never",
        ]);
        let image = install::prepare(project, config, runtime, image, name, &mut up).await?;
        let mut defaults = std::collections::HashMap::new();
        if runtime.preset_group() == super::PresetGroup::Js {
            defaults.insert("TAKO_APP_ROOT".into(), config.js_app_root().into());
            defaults.insert(
                tako_core::container::TAKO_RELEASE_ROLE.into(),
                "http".into(),
            );
        }
        let mut vars = build_manifest_env_vars(
            config.get_merged_vars(&self.env),
            defaults,
            &self.env,
            runtime.id(),
        );
        vars.insert("HOST".into(), "0.0.0.0".into());
        vars.insert("PORT".into(), options.port.to_string());
        vars.insert("TAKO_BUILD".into(), "preview".into());
        vars.insert("TAKO_DATA_DIR".into(), options.data_dir.clone());
        vars.entry("NODE_ENV".into())
            .or_insert_with(|| "production".into());

        for (key, value) in vars {
            up.arg("--env").arg(format!("{key}={value}"));
        }
        if let Some(user) = &options.user {
            // An anonymous Docker volume defaults to root ownership. A local
            // tmpfs lets the configured container identity write preview data.
            up.arg("--user").arg(format!("{}:{}", user.uid, user.gid));
            up.arg("--tmpfs").arg(format!(
                "{}:rw,uid={},gid={},mode=0700",
                options.data_dir, user.uid, user.gid
            ));
        } else {
            up.args(["--mount", &format!("type=volume,dst={}", options.data_dir)]);
        }
        if let Some(entrypoint) = &options.entrypoint {
            up.arg("--entrypoint").arg(entrypoint);
        }
        up.arg(&image.reference).args(&image.command);
        let mut down = docker_command();
        down.args(["rm", "--force", "--volumes", name]);
        let result = run_preview(session, up, down, self.port).await;
        if image.temporary {
            remove_image(&image.reference, result).await
        } else {
            result
        }
    }
}

async fn native_preview(config: &TakoToml) -> Result<Option<(BuilderChoice, Platform)>, String> {
    let builder = BuilderChoice::select([])?;
    if builder == BuilderChoice::Docker
        || (builder == BuilderChoice::AutoNative && super::buildkit::prefers_docker(config).await)
    {
        return Ok(None);
    }

    // The selected daemon runs the installer and the preview. It may be on
    // another machine, with no support for binaries built for this host.
    let mut version = docker_command();
    version.args(["version", "--format", "{{.Server.Os}}/{{.Server.Arch}}"]);
    let target = tako_compose::engine_output(version, Duration::from_secs(15))
        .await
        .and_then(|bytes| {
            Platform::parse(String::from_utf8_lossy(&bytes).trim()).map_err(|e| e.to_string())
        });
    if builder == BuilderChoice::AutoNative {
        return Ok(target
            .ok()
            .filter(|p| *p == Platform::host())
            .map(|p| (builder, p)));
    }
    let platform = target.map_err(|e| format!("Determine Docker preview platform: {e}"))?;
    // Explicit native builds must have binfmt support for a foreign target.
    BuilderChoice::select([platform.to_string().as_str()])?;
    Ok(Some((builder, platform)))
}

async fn build_preview(
    staged: &super::StagedImage,
    tag: &str,
    config: &TakoToml,
) -> Result<(), String> {
    if let Some((builder, platform)) = native_preview(config).await? {
        let archive = staged.workspace.path().join("preview.tar");
        let mut build = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        build
            .arg(PreviewOptions::BUILD_HELPER)
            .arg(&staged.context)
            .arg(&staged.file)
            .arg(platform.to_string())
            .arg(&archive)
            .arg(tag)
            .process_group(0)
            .kill_on_drop(true);
        // Keep typed build errors separate from process errors and command output.
        let response = tako_compose::engine_output(build, Duration::from_secs(1800)).await?;
        match serde_json::from_slice::<tako_builder::Result<()>>(&response)
            .map_err(|e| format!("Read preview build result: {e}"))?
        {
            Ok(()) => {
                let mut load = docker_command();
                load.args(["image", "load", "--input"]).arg(archive);
                tako_compose::engine_output(load, Duration::from_secs(600)).await?;
                return Ok(());
            }
            Err(error) if builder.can_fallback(&error) => {
                output::warning(&format!("Falling back to Docker for this preview: {error}"));
            }
            Err(error) => return Err(format!("Build preview image: {error}")),
        }
    }
    tako_compose::buildx(
        &staged.context,
        super::buildkit::select(config).await.as_deref(),
        &["build", "--load", "--tag", tag, "--file", &staged.file, "."],
    )
    .await
}

async fn failed_build_error(tag: &str, error: String) -> String {
    let mut list = docker_command();
    list.args([
        "image",
        "ls",
        "--quiet",
        "--filter",
        &format!("reference={tag}"),
    ]);
    match timeout(Duration::from_secs(10), list.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            if output.stdout.is_empty() {
                return error;
            }
        }
        _ => {
            return format!("{error}\nCould not check for leftover preview image {tag}");
        }
    }
    match remove_image(tag, Ok(())).await {
        Ok(()) => error,
        Err(cleanup) => format!("{error}\n{cleanup}"),
    }
}

async fn remove_image(tag: &str, result: Result<(), String>) -> Result<(), String> {
    let mut remove = docker_command();
    remove.args(["image", "rm", tag]);
    cleanup(remove, tag, result).await
}

async fn cleanup(
    mut command: Command,
    name: &str,
    result: Result<(), String>,
) -> Result<(), String> {
    let reason = match timeout(
        Duration::from_secs(60),
        command.stdout(Stdio::null()).status(),
    )
    .await
    {
        Ok(Ok(status)) if status.success() => return result,
        Ok(Ok(status)) => status.to_string(),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "timed out".into(),
    };
    let failure = format!("Docker preview cleanup failed for {name} ({reason})");
    Err(match result {
        Ok(()) => failure,
        Err(error) => format!("{error}\n{failure}"),
    })
}

async fn run_preview(
    session: &PreviewSession<'_>,
    mut up: Command,
    down: Command,
    port: u16,
) -> Result<(), String> {
    let PreviewSession { ui, name, stop } = *session;
    let url = format!("http://127.0.0.1:{port}");
    if ui.mode.json {
        // Keep arbitrary container output off the structured stream.
        up.stdout(Stdio::from(std::io::stderr()));
        ui.json_result(serde_json::json!({"event": "starting", "url": url}))
            .map_err(|e| e.to_string())?;
    } else {
        output::hint(&format!("Starting preview at {url} (Ctrl+C to stop)"));
    }
    let mut child = up
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("Start Docker preview: {e}"))?;
    let result = tokio::select! {
        status = child.wait() => match status {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("Docker preview exited with {status}")),
            Err(e) => Err(format!("Wait for Docker preview: {e}")),
        },
        _ = stop.notified() => {
            // docker_command creates a private process group, including any
            // Compose plugin. Give Docker time to stop the app gracefully.
            if let Some(pid) = child.id() {
                unsafe { libc::kill(-(pid as i32), libc::SIGINT); }
            }
            if timeout(Duration::from_secs(10), child.wait()).await.is_err() {
                if let Some(pid) = child.id() {
                    unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
                }
                let _ = child.wait().await;
            }
            Ok(())
        }
    };
    cleanup(down, name, result).await
}
