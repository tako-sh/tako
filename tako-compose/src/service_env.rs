//! Podman command policy and secret transport for production services.
//! Never expose application values on the command line or in diagnostics.

use std::collections::HashMap;
use std::io::{self, Seek, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tako_core::bootstrap::{
    CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, CONTAINER_BOOTSTRAP_PATH,
    TAKO_BOOTSTRAP_DATA_ENV,
};
use tokio::process::Command;

use crate::{digest, process_output};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Only inherit the server's allowed engine configuration and identity.
pub fn podman_command() -> Command {
    crate::engine_command(false)
}

/// An attached client may die before its container exits. Removal is idempotent
/// so a concurrent auto-remove or a retry after shutdown is safe.
pub async fn remove_container(name: &str, grace_seconds: u64) -> io::Result<()> {
    cleanup(
        &[
            "container",
            "rm",
            "--force",
            "--ignore",
            "--time",
            &grace_seconds.to_string(),
            "--",
            name,
        ],
        Duration::from_secs(grace_seconds.saturating_add(15)),
    )
    .await
}

async fn cleanup(args: &[&str], deadline: Duration) -> io::Result<()> {
    let mut command = podman_command();
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Cleanup must still run when the deployment drain flag is set.
    let output = tokio::time::timeout(deadline, command.output())
        .await
        .map_err(|_| io::Error::other("Timed out cleaning up Podman service"))??;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Podman {} cleanup failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

enum Delivery {
    Inline,
    EnvironmentSecret,
    BootstrapMount,
}

/// Validate before choosing the transport. The kernel limit includes the
/// name, '=' and NUL. A mounted bootstrap never enters execve.
fn delivery(key: &str, value: &str, sdk: bool) -> Result<Delivery, String> {
    if key.is_empty()
        || key.starts_with(|c: char| c.is_ascii_digit())
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || value.contains('\0')
    {
        return Err("Invalid Podman environment name or value".into());
    }
    if sdk && key == TAKO_BOOTSTRAP_DATA_ENV && value.len() > CONTAINER_BOOTSTRAP_INLINE_LIMIT {
        return Ok(Delivery::BootstrapMount);
    }
    let size = key.len() + value.len() + 2;
    if size > 128 * 1024 {
        return Err(format!(
            "Variable '{key}' exceeds the Linux environment limit. Use an SDK secret instead."
        ));
    }
    if value.contains(['\n', '\r']) || size >= 65536 {
        return Ok(Delivery::EnvironmentSecret);
    }
    Ok(Delivery::Inline)
}

/// Restartable containers retain their Podman secrets for their entire
/// generation. An attached process instead owns its temporary bootstrap.
#[derive(Default)]
pub(crate) struct ServiceEnv {
    pub(crate) environment: Vec<u8>,
    pub(crate) secrets: Vec<(String, String)>,
}

impl ServiceEnv {
    pub(crate) fn insert(
        &mut self,
        args: &mut Vec<String>,
        project: &str,
        name: &str,
        key: &str,
        value: &str,
        sdk: bool,
    ) -> Result<(), String> {
        let inline = match delivery(key, value, sdk)? {
            Delivery::Inline => value,
            Delivery::EnvironmentSecret => {
                return self.secret(
                    args,
                    project,
                    name,
                    value,
                    &format!("type=env,target={key}"),
                );
            }
            Delivery::BootstrapMount => {
                self.secret(
                    args,
                    project,
                    name,
                    value,
                    &format!("type=mount,target={CONTAINER_BOOTSTRAP_PATH},mode=0444"),
                )?;
                CONTAINER_BOOTSTRAP_MARKER
            }
        };
        writeln!(self.environment, "{key}={inline}").map_err(|e| e.to_string())
    }

    pub(crate) fn secret(
        &mut self,
        args: &mut Vec<String>,
        project: &str,
        name: &str,
        value: &str,
        flags: &str,
    ) -> Result<(), String> {
        // Podman's secrets manager uses a strict decimal byte limit.
        if !(1..512_000).contains(&value.len()) {
            return Err("Podman secrets must contain 1 to 511999 bytes".into());
        }
        let key = format!("{project}-{}-{}", digest(name), self.secrets.len());
        args.push(format!("--secret={key},{flags}"));
        self.secrets.push((key, value.to_owned()));
        Ok(())
    }

    pub(crate) async fn execute(self, args: &[String]) -> Result<String, String> {
        let mut created = vec![];
        let result = async {
            for (key, value) in &self.secrets {
                confidential(
                    &["secret", "create", "--replace", key, "-"],
                    value.as_bytes(),
                )
                .await?;
                created.push(key.as_str());
            }
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let stdout = confidential(&args, &self.environment).await?;
            let id = String::from_utf8(stdout)
                .map_err(|_| "Invalid Podman create output")?
                .trim()
                .to_owned();
            if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("Invalid Podman container ID".to_string());
            }
            Ok(id)
        }
        .await;
        // Podman resolves env secrets each time a stopped container starts.
        // Retain generation-scoped secrets until the container is removed.
        if result.is_err() && !created.is_empty() {
            let mut args = vec!["secret", "rm", "--ignore"];
            args.extend(created);
            cleanup(&args, TIMEOUT).await.map_err(|e| e.to_string())?;
        }
        result
    }
}

pub(crate) async fn remove_secrets(
    project: &str,
    container: &crate::ServiceContainer,
) -> Result<(), String> {
    if container.secret_count == 0 {
        return Ok(());
    }
    let hash = digest(&format!("{project}-{}", container.generation));
    let names = (0..container.secret_count)
        .map(|i| format!("{project}-{hash}-{i}"))
        .collect::<Vec<_>>();
    let mut args = vec!["secret", "rm", "--ignore"];
    args.extend(names.iter().map(String::as_str));
    cleanup(&args, TIMEOUT).await.map_err(|e| e.to_string())
}

async fn confidential(args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    process_output::check_cancellation().map_err(|e| e.to_string())?;
    let child = podman_command()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let child = process_output::write_stdin(child, input, TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let result = process_output::capture(
        child,
        Some(Duration::from_secs(120)),
        process_output::StdoutMode::Complete,
    )
    .await
    .map_err(|e| e.to_string())?;
    if !result.status.is_some_and(|s| s.success()) {
        return Err(format!(
            "Podman {} failed or timed out while preparing a Compose container",
            args[0]
        ));
    }
    Ok(result.stdout)
}

/// Build a sanitized `podman run` command for a process supervised by the
/// caller. Keep the returned guard alive for as long as the process runs.
/// Attached services never restart independently, so they can use a private
/// temporary mount without leaving persistent Podman secret objects.
#[must_use = "the bootstrap mount must outlive container startup"]
pub fn attached_command(
    args: &[impl AsRef<std::ffi::OsStr>],
    env: &HashMap<String, String>,
    replica_name: Option<&str>,
) -> io::Result<(Command, Option<tempfile::TempDir>)> {
    #[cfg(target_os = "linux")]
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/dev/shm"));
    #[cfg(not(target_os = "linux"))]
    let root = std::env::temp_dir();
    let mut cmd = podman_command();
    let guard = configure_attached(&mut cmd, args, env, replica_name, &root)?;
    Ok((cmd, guard))
}

fn configure_attached(
    cmd: &mut Command,
    args: &[impl AsRef<std::ffi::OsStr>],
    env: &HashMap<String, String>,
    replica_name: Option<&str>,
    root: &Path,
) -> io::Result<Option<tempfile::TempDir>> {
    let run = args
        .iter()
        .take_while(|arg| arg.as_ref() != "--")
        .position(|arg| arg.as_ref() == "run")
        .ok_or_else(|| io::Error::other("Missing Podman run command"))?;
    cmd.args(&args[..=run]);
    if let Some(name) = replica_name {
        cmd.arg(format!("--name={name}"));
    }
    let mut file = tempfile::tempfile()?;
    let mut bootstrap = None;
    for (key, value) in env {
        let delivery = delivery(key, value, true)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        match delivery {
            Delivery::Inline => writeln!(file, "{key}={value}")?,
            Delivery::EnvironmentSecret => {
                // A name-only env-file line inherits the value from Podman.
                // Never let an app replace host loader or engine settings.
                let suffix = key.rsplit('_').next().unwrap_or_default();
                if !matches!(
                    suffix,
                    "KEY"
                        | "PEM"
                        | "CERT"
                        | "CERTIFICATE"
                        | "CREDENTIALS"
                        | "SECRET"
                        | "PASSWORD"
                        | "TOKEN"
                ) || crate::reserved_client_variable(key)
                    || key.starts_with("CONTAINERS_")
                    || key.starts_with("PODMAN_")
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Podman cannot safely forward multiline or oversized variable '{key}'. Use an SDK secret instead."
                        ),
                    ));
                }
                cmd.env(key, value);
                writeln!(file, "{key}")?;
            }
            Delivery::BootstrapMount => {
                let directory = tempfile::Builder::new()
                    .prefix("tako-bootstrap-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(root)?;
                let path = directory.path().join("bootstrap.json");
                std::fs::write(&path, value)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
                let source = path
                    .to_str()
                    .filter(|s| path.is_absolute() && !s.contains([',', '\n', '\r']))
                    .ok_or_else(|| io::Error::other("Invalid bootstrap mount path"))?;
                cmd.arg(crate::service::bind_mount_arg(
                    source,
                    CONTAINER_BOOTSTRAP_PATH,
                    true,
                ));
                writeln!(file, "{key}={CONTAINER_BOOTSTRAP_MARKER}")?;
                bootstrap = Some(directory);
            }
        }
    }
    cmd.args(&args[run + 1..]);
    file.rewind()?;
    cmd.stdin(file);
    Ok(bootstrap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn managed_and_attached_services_reject_invalid_input() {
        for (key, value) in [
            ("", "private"),
            ("1_VAR", "private"),
            ("A=B", "private"),
            ("SECRET", "private\0value"),
            ("MULTILINE", "one\ntwo"),
        ] {
            let mut env = ServiceEnv::default();
            let mut args = Vec::new();
            let managed = env.insert(&mut args, "project", "name", key, value, false);
            if key == "MULTILINE" {
                managed.unwrap();
                assert_eq!(env.secrets[0].1, value);
                assert!(env.environment.is_empty());
                assert!(!args.join(" ").contains(value));
            } else {
                assert!(!managed.unwrap_err().contains(value));
                let attached =
                    attached_command(&["run"], &HashMap::from([(key.into(), value.into())]), None);
                assert!(attached.is_err());
            }
        }
    }

    #[test]
    fn worker_name_is_scoped_to_the_attached_replica() {
        let (command, _) = attached_command(
            &["--runtime=crun", "run", "--rm", "--", "image", "run"],
            &HashMap::new(),
            Some("worker-123"),
        )
        .unwrap();
        let argv: Vec<_> = command
            .as_std()
            .get_args()
            .map(|s| s.to_string_lossy())
            .collect();
        assert_eq!(
            argv,
            [
                "--runtime=crun",
                "run",
                "--name=worker-123",
                "--rm",
                "--",
                "image",
                "run"
            ]
        );
        assert!(
            attached_command(&["--", "image", "run"], &HashMap::new(), Some("worker-123")).is_err()
        );
    }

    #[tokio::test]
    async fn podman_env_preserves_credentials_without_exposing_engine_overrides() {
        let tmp = tempdir().unwrap();
        let env = HashMap::from([
            ("LD_PRELOAD".into(), "/app/lib.so".into()),
            ("APP_KEY".into(), "line 1\nline 2".into()),
            ("TAKO_BOOTSTRAP_DATA".into(), "inline".into()),
        ]);
        let mut cmd = Command::new("sh");
        let args = ["-c", "cat", "run"];
        assert!(
            configure_attached(&mut cmd, &args, &env, None, tmp.path())
                .unwrap()
                .is_none()
        );
        let inherited: HashMap<_, _> = cmd.as_std().get_envs().collect();
        assert!(!inherited.contains_key(std::ffi::OsStr::new("LD_PRELOAD")));
        assert_eq!(
            inherited[std::ffi::OsStr::new("APP_KEY")],
            Some(std::ffi::OsStr::new("line 1\nline 2"))
        );
        let contents = String::from_utf8(cmd.output().await.unwrap().stdout).unwrap();
        assert!(
            contents
                .lines()
                .any(|entry| entry == "LD_PRELOAD=/app/lib.so")
        );
        assert!(
            contents
                .lines()
                .any(|entry| entry == "TAKO_BOOTSTRAP_DATA=inline")
        );
        assert!(contents.lines().any(|entry| entry == "APP_KEY"));
        for key in [
            "LD_PRELOAD",
            "XDG_RUNTIME_DIR",
            "PATH",
            "CONTAINERS_CONF",
            "A=B",
            "KEY*",
            "CONTAINERS_TOKEN",
            "DOCKER_PASSWORD",
            "9_KEY",
        ] {
            assert!(
                configure_attached(
                    &mut cmd,
                    &args,
                    &HashMap::from([(key.into(), "foo\nbar".into())]),
                    None,
                    tmp.path()
                )
                .is_err()
            );
        }
        assert!(
            configure_attached(
                &mut cmd,
                &args,
                &HashMap::from([("APP_KEY".into(), "x".repeat(128 * 1024))]),
                None,
                tmp.path()
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn podman_mounts_large_bootstraps_privately_for_every_role() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let data =
            serde_json::json!({"token":"private-token","secrets":{"KEY":"界".repeat(65_536)}})
                .to_string();
        let env = HashMap::from([("TAKO_BOOTSTRAP_DATA".into(), data.clone())]);
        for role in ["http", "worker", "hook"] {
            let mut cmd = Command::new("sh");
            // Simulate Podman reading the env file. execve itself would fail
            // if the large payload reached this child as an environment entry.
            let args = [
                "-c",
                "cat",
                "--runtime=crun",
                "run",
                "--env-file=/dev/stdin",
                "image",
                role,
            ];
            let dir = configure_attached(&mut cmd, &args, &env, None, tmp.path())
                .unwrap()
                .unwrap();
            let source = dir.path().join("bootstrap.json");
            assert_eq!(std::fs::read_to_string(&source).unwrap(), data);
            assert_eq!(
                dir.path().metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                source.metadata().unwrap().permissions().mode() & 0o777,
                0o444
            );
            assert_eq!(cmd.as_std().get_envs().count(), 0);
            let argv: Vec<_> = cmd.as_std().get_args().collect();
            assert_eq!(
                argv[4],
                std::ffi::OsStr::new(&format!(
                    "--mount=type=bind,source={},target=/run/tako-bootstrap.json,ro",
                    source.display()
                ))
            );
            assert!(
                argv.iter()
                    .all(|arg| !arg.to_string_lossy().contains("private-token"))
            );
            let result = cmd.output().await.unwrap();
            assert!(result.status.success());
            assert_eq!(
                result.stdout,
                b"TAKO_BOOTSTRAP_DATA=file:/run/tako-bootstrap.json\n"
            );
            drop(dir);
            assert!(!source.exists());
        }
    }
}
