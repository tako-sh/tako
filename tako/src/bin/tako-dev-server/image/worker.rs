//! Docker Desktop cannot share a host Unix listener with a Linux container.
//! Use the worker's identical framed protocol over attached stdin and stdout.
use std::{fs, io, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
use tako_images::{
    ImageError,
    worker::{IMAGE, Worker, read_worker_frame_async, write_worker_frame_async},
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

pub(super) struct Container {
    runtime: &'static str,
    name: String,
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

async fn runtime() -> io::Result<&'static str> {
    for runtime in ["docker", "podman"] {
        if Command::new(runtime)
            .arg("info")
            .kill_on_drop(true)
            .output()
            .await
            .is_ok_and(|o| o.status.success())
        {
            return Ok(runtime);
        }
    }
    Err(io::Error::other(
        "start Docker or Podman for local image transforms",
    ))
}

fn executable() -> io::Result<tempfile::NamedTempFile> {
    let worker = tempfile::NamedTempFile::new()?;
    #[cfg(bundled_image_worker)]
    fs::write(worker.path(), include_bytes!(env!("TAKO_BUNDLED_WORKER")))?;
    #[cfg(not(bundled_image_worker))]
    {
        // Source builds keep the worker next to the binaries. Tests run from
        // Cargo's private build directory, so use the target profile there.
        #[cfg(not(test))]
        let path = std::env::current_exe()?.with_file_name("tako-image-worker");
        #[cfg(test)]
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/debug/tako-image-worker");
        fs::copy(&path, worker.path()).map_err(|e| {
            io::Error::other(format!(
                "copy Linux image worker from {}: {e}. Build tako-image-worker or set TAKO_LINUX_IMAGE_WORKER when compiling the daemon",
                path.display()
            ))
        })?;
    }
    fs::set_permissions(worker.path(), fs::Permissions::from_mode(0o555))?;
    Ok(worker)
}

impl Container {
    async fn start() -> io::Result<Self> {
        let runtime = runtime().await?;
        // Close the writable file before exec. Only this executable is
        // mounted. App files, credentials and source URLs stay on the host.
        let path = tokio::task::spawn_blocking(executable)
            .await??
            .into_temp_path();
        let mut id = [0; 10];
        getrandom::fill(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
        let name = format!("tako-images-{}", hex::encode(id));
        let mut child = Command::new(runtime)
            .args([
                "run",
                "--rm",
                "-i",
                "--name",
                &name,
                "--label",
                "sh.tako.service=images",
                "--label",
                &format!("sh.tako.dev.pid={}", std::process::id()),
                "--network",
                "none",
                "--read-only",
                "--log-driver",
                "none",
                "--user",
                "65534:65534",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--memory",
                "1g",
                "--cpus",
                "1",
                "--pids-limit",
                "64",
                "--ulimit",
                "nofile=128:128",
                "--stop-timeout",
                "2",
                "-e",
                "RAYON_NUM_THREADS=2",
                "-v",
                &format!("{}:/worker:ro,Z", path.display()),
                "--entrypoint",
                "/worker",
                IMAGE,
                "--stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        if output.read_u8().await? != b'R' {
            return Err(io::Error::other("invalid image worker handshake"));
        }
        Ok(Self {
            runtime,
            name,
            child,
            input,
            output,
        })
    }
}

impl Worker for Container {
    async fn spawn(app: &str) -> Result<Self, ImageError> {
        timeout(Duration::from_secs(90), Self::start())
            .await
            .map_err(io::Error::other)
            .and_then(|started| started)
            .map_err(|error| {
                tracing::warn!(%app,%error,"Local image worker startup failed");
                ImageError::TransformFailed
            })
    }
    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
    async fn request(&mut self, _app: &str, input: &[u8]) -> Result<Vec<u8>, ImageError> {
        write_worker_frame_async(&mut self.input, input).await?;
        read_worker_frame_async(&mut self.output).await
    }
    async fn stop(mut self) {
        drop(self.input);
        if !matches!(
            timeout(Duration::from_secs(3), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            let _ = timeout(
                Duration::from_secs(5),
                Command::new(self.runtime)
                    .args(["rm", "-f", &self.name])
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
        }
    }
}

#[cfg(test)]
pub(super) async fn active_containers() -> Vec<String> {
    let output = Command::new(runtime().await.unwrap())
        .args([
            "ps",
            "--filter",
            &format!("label=sh.tako.dev.pid={}", std::process::id()),
            "-q",
        ])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}
