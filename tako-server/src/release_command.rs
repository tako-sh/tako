//! One-shot release command runner.
//!
//! Used by the deploy flow to run migrations / cache prep / etc. against
//! the new release directory before any rolling update starts.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
use tokio::process::Command as TokioCommand;

/// Hard cap on a single release-command invocation. The deploy flow
/// fails when this fires.
pub const RELEASE_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct ReleaseCommandOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl ReleaseCommandOutcome {
    pub fn succeeded(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

pub async fn run(
    name: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<ReleaseCommandOutcome, String> {
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    let mut args = args.to_vec();
    if !cwd.is_dir() || !args.contains(&format!("--name={name}")) {
        return Err("Invalid release hook context".into());
    }
    let env = tako_compose::service_env::prepare(&mut args, env)?;
    run_job(&args, &env, None).await.map(|(outcome, _)| outcome)
}

/// Hooks discard their filesystem. An installer publishes its private layer
/// only after a successful exit, before removing the one-shot task.
pub(crate) async fn run_job(
    args: &[String],
    env: &[(String, String)],
    install_marker: Option<&Path>,
) -> Result<(ReleaseCommandOutcome, String), String> {
    use tako_oci::client;
    use tokio::io::AsyncReadExt;
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    let id = client::create(args, env, true).await?;
    let result = async {
        client::start(&id).await?;
        let exit = tokio::select!{
            result = tokio::time::timeout(RELEASE_COMMAND_TIMEOUT,client::wait(&id)) => result.ok().transpose()?,
            () = crate::process_output::cancelled() => return Err("Release preparation cancelled during drain".to_owned()),
        };
        if exit.is_none() {
            client::stop(&id, 10).await?;
        }
        async fn output(id: &str, stderr: bool) -> Result<String, String> {
            let mut log = client::log_stream(id,stderr,false).await?;
            let mut bytes = Vec::new();
            log.read_to_end(&mut bytes).await.map_err(|e| e.to_string())?;
            let start = bytes.len().saturating_sub(64 * 1024);
            Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
        }
        let mut outcome = ReleaseCommandOutcome {
            exit_code: exit,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: exit.is_none(),
        };
        if let Some(marker) = install_marker && outcome.succeeded() {
            crate::container_runtime::install::publish(marker, &id).await?;
        } else {
            outcome.stdout = output(&id, false).await?;
            outcome.stderr = output(&id, true).await?;
        }
        Ok(outcome)
    }.await;
    if result.is_err()
        && let Err(error) = client::stop(&id, 10).await
    {
        tracing::warn!(%id, %error, "Could not stop failed release task");
    }
    client::remove(&id).await?;
    result.map(|outcome| (outcome, id))
}

#[cfg(test)]
pub(crate) async fn run_fixture(
    hook: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<ReleaseCommandOutcome, String> {
    let mut cmd = TokioCommand::new(&hook[0]);
    cmd.args(&hook[1..]).current_dir(cwd).env_clear().envs(env);
    run_command(cmd, RELEASE_COMMAND_TIMEOUT).await
}

#[cfg(test)]
async fn run_command(
    mut cmd: TokioCommand,
    timeout_duration: Duration,
) -> Result<ReleaseCommandOutcome, String> {
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    cmd.process_group(0)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn release command: {e}"))?;
    let output = crate::process_output::capture(child, Some(timeout_duration))
        .await
        .map_err(|e| format!("Failed to collect release command output: {e}"))?;
    Ok(ReleaseCommandOutcome {
        exit_code: output.status.and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        timed_out: output.status.is_none(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    async fn run(
        script: &str,
        cwd: &Path,
        env: &HashMap<String, String>,
        timeout: Option<Duration>,
    ) -> Result<ReleaseCommandOutcome, String> {
        let mut cmd = TokioCommand::new("sh");
        cmd.args(["-c", script])
            .current_dir(cwd)
            .env_clear()
            .envs(env);
        run_command(cmd, timeout.unwrap_or(RELEASE_COMMAND_TIMEOUT)).await
    }

    #[tokio::test]
    async fn noisy_binary_output_keeps_bounded_tails_and_status() {
        let dir = TempDir::new().unwrap();
        let outcome = run("i=0; while [ $i -lt 20000 ]; do printf 'abcdefghij'; printf '0123456789' >&2; i=$((i+1)); done; printf '\\377stdout-tail'; printf '\\377stderr-tail' >&2; exit 7", dir.path(), &empty_env(), None).await.unwrap();
        assert_eq!(outcome.exit_code, Some(7));
        assert!(outcome.stdout.len() <= 65538);
        assert!(outcome.stderr.len() <= 65538);
        assert!(outcome.stdout.ends_with("stdout-tail"));
        assert!(outcome.stderr.ends_with("stderr-tail"));
    }

    fn empty_env() -> HashMap<String, String> {
        let mut env = HashMap::new();
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".to_string(), path);
        }
        env
    }

    #[tokio::test]
    async fn runs_successful_command() {
        let dir = TempDir::new().unwrap();
        let outcome = run("echo hello", dir.path(), &empty_env(), None)
            .await
            .unwrap();
        assert!(outcome.succeeded());
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.stdout.contains("hello"));
        assert!(!outcome.timed_out);
    }

    #[tokio::test]
    async fn captures_nonzero_exit() {
        let dir = TempDir::new().unwrap();
        let outcome = run("exit 7", dir.path(), &empty_env(), None).await.unwrap();
        assert!(!outcome.succeeded());
        assert_eq!(outcome.exit_code, Some(7));
    }

    #[tokio::test]
    async fn forwards_env_vars() {
        let dir = TempDir::new().unwrap();
        let mut env = empty_env();
        env.insert("FOO".to_string(), "bar-value".to_string());
        let outcome = run("printf %s \"$FOO\"", dir.path(), &env, None)
            .await
            .unwrap();
        assert!(outcome.succeeded());
        assert_eq!(outcome.stdout, "bar-value");
    }

    #[tokio::test]
    async fn runs_in_provided_cwd() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker.txt");
        std::fs::write(&marker, "hi").unwrap();
        let outcome = run("ls marker.txt", dir.path(), &empty_env(), None)
            .await
            .unwrap();
        assert!(outcome.succeeded());
        assert!(outcome.stdout.contains("marker.txt"));
    }

    #[tokio::test]
    async fn captures_stderr() {
        let dir = TempDir::new().unwrap();
        let outcome = run("echo oops 1>&2; exit 1", dir.path(), &empty_env(), None)
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, Some(1));
        assert!(outcome.stderr.contains("oops"));
    }

    #[tokio::test]
    async fn timeout_stops_release_command_process() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("marker.txt");
        let command = format!("sleep 0.2; touch {}", marker.display());
        let outcome = run(
            &command,
            dir.path(),
            &empty_env(),
            Some(Duration::from_millis(25)),
        )
        .await
        .unwrap();

        assert!(outcome.timed_out);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn does_not_inherit_parent_env() {
        unsafe { std::env::set_var("RELEASE_TEST_LEAK", "should-not-appear") };
        let dir = TempDir::new().unwrap();
        let outcome = run(
            "printf %s \"${RELEASE_TEST_LEAK:-EMPTY}\"",
            dir.path(),
            &empty_env(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome.stdout, "EMPTY");
    }
}
