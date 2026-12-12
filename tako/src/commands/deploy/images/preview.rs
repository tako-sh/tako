//! Run a production image on the local Docker client without a deployment.
mod compose;

use std::path::Path;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use tako_compose::docker_command;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{BuildAdapter, PresetGroup, TakoToml, build_manifest_env_vars, output};
use crate::commands::project_context;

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

impl PreviewOptions {
    pub(crate) fn run(self, path: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
        let project = project_context::resolve_existing(path)?;
        let config = TakoToml::load_from_file(&project.config_path)?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let cancelled = Arc::new(AtomicBool::new(false));
            let stop = Notify::new();
            let preview = tako_compose::with_command_cancellation(
                cancelled.clone(),
                self.start(&project.project_dir, &config, &stop),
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
                tracing::debug!("Preview interrupted: {error}");
            }
            Err(output::operation_cancelled_error().into())
        })
    }

    async fn start(&self, project: &Path, config: &TakoToml, stop: &Notify) -> Result<(), String> {
        let nonce = getrandom::u64().map_err(|e| e.to_string())?;
        let name = format!("tako-preview-{nonce:016x}");
        if let Some(compose) = &config.compose {
            let source = super::super::project::source_bundle_root(project, "container");
            let vars = build_manifest_env_vars(
                config.get_merged_vars(&self.env),
                Default::default(),
                &self.env,
                "container",
            );
            return compose::run(project, &source, compose, &vars, self, &name, stop).await;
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
            tako_compose::buildx(
                &staged.context,
                &[
                    "build",
                    "--load",
                    "--tag",
                    &tag,
                    "--file",
                    &staged.file,
                    ".",
                ],
            )
            .await?;
            (tag.as_str(), staged.runtime)
        };
        let mut defaults = std::collections::HashMap::new();
        if runtime.preset_group() == PresetGroup::Js {
            defaults.insert("TAKO_APP_ROOT".into(), config.js_app_root().into());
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

        let mut up = docker_command();
        up.args([
            "run",
            "--name",
            &name,
            "--publish",
            &format!("127.0.0.1:{}:{}", self.port, options.port),
        ])
        .args(["--mount", &format!("type=volume,dst={}", options.data_dir)]);
        if config.image.is_none() {
            up.arg("--pull=never");
        }
        for (key, value) in vars {
            up.arg("--env").arg(format!("{key}={value}"));
        }
        if let Some(user) = &options.user {
            up.arg("--user").arg(format!("{}:{}", user.uid, user.gid));
        }
        if let Some(entrypoint) = &options.entrypoint {
            up.arg("--entrypoint").arg(entrypoint);
        }
        up.arg(image).args(&options.command);
        let mut down = docker_command();
        down.args(["rm", "--force", "--volumes", &name]);
        let result = run_preview(up, down, self.port, stop).await;
        if config.image.is_none() {
            let mut remove = docker_command();
            remove.args(["image", "rm", &tag]);
            let removed = cleanup(remove).await;
            result.and(removed)
        } else {
            result
        }
    }
}

async fn cleanup(mut command: Command) -> Result<(), String> {
    let status = timeout(
        Duration::from_secs(60),
        command.stdout(Stdio::null()).status(),
    )
    .await
    .map_err(|_| "Docker preview cleanup timed out")?
    .map_err(|e| format!("Clean up Docker preview: {e}"))?;
    if !status.success() {
        return Err(format!("Docker preview cleanup failed ({status})"));
    }
    Ok(())
}

async fn run_preview(
    mut up: Command,
    down: Command,
    port: u16,
    stop: &Notify,
) -> Result<(), String> {
    let url = format!("http://127.0.0.1:{port}");
    if output::is_json() {
        // Keep arbitrary container output off the structured stream.
        up.stdout(Stdio::from(std::io::stderr()));
        output::json_result(serde_json::json!({"event": "starting", "url": url}))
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
    let cleaned = cleanup(down).await;
    result.and(cleaned)
}
