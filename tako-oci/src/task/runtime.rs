//! The service account opts in for new bundles only. The private input
//! filename pins the backend for subsequent starts, adoption and cleanup.
//! Never replay a possibly successful launch with another runtime.
use super::{DEADLINE, process::Process};
use std::{
    env,
    io::{Error, Result},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

fn configured(
    runtime: std::result::Result<&str, &env::VarError>,
) -> std::result::Result<bool, String> {
    match runtime {
        Err(env::VarError::NotPresent) | Ok("tako-run") => Ok(true),
        Ok("crun") => Ok(false),
        _ => Err("Expected TAKO_OCI_RUNTIME=crun or tako-run".into()),
    }
}

// Only the root-owned installer can open this window. The previous
// release cannot adopt a run.json, so keep new bundles readable by it
// until the upgrade commits. Always preflight the destination runtime.
fn select(native: bool, legacy_upgrade: &Path) -> Result<bool> {
    Ok(native && !legacy_upgrade.try_exists()?)
}

pub(crate) fn use_tako_run() -> std::result::Result<bool, String> {
    let native = configured(env::var("TAKO_OCI_RUNTIME").as_deref())?;
    select(
        native,
        Path::new("/usr/local/libexec/tako/upgrade.prev.crun"),
    )
    .map_err(|e| format!("Checking runtime upgrade: {e}"))
}

pub(super) fn native(bundle: &Path) -> Result<bool> {
    match (
        bundle.join("run.json").try_exists()?,
        bundle.join("config.json").try_exists()?,
    ) {
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        _ => Err(Error::other("missing or ambiguous runtime bundle")),
    }
}

pub(super) fn binary() -> Result<PathBuf> {
    let server = match env::var_os("TAKO_RUNTIME_BINARY") {
        Some(value) => PathBuf::from(value),
        None => env::current_exe()?,
    };
    if !server.is_absolute() || server.file_name().is_none() {
        return Err(Error::other("invalid runtime installation path"));
    }
    Ok(server.with_file_name("tako-run"))
}

pub(super) fn command() -> Result<Command> {
    let mut cmd = Command::new(binary()?);
    cmd.current_dir(crate::run_dir().join("tasks"))
        .env_remove("NOTIFY_SOCKET")
        .process_group(0)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(cmd)
}

// Even after rolling back to crun the supervisor must be able to
// recover and remove bundles pinned to the previous runtime.
fn pinned(tasks: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(tasks)? {
        let task = entry?;
        if task.file_name().to_str().is_some_and(super::valid_id)
            && task.file_type()?.is_dir()
            && task.path().join("run.json").try_exists()?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn check(configured: bool) -> Result<()> {
    if !configured && !pinned(&crate::run_dir().join("tasks"))? {
        return Ok(());
    }
    let output = timeout(
        Duration::from_secs(5),
        command()?.arg("task-check").output(),
    )
    .await??;
    if !output.status.success() {
        return Err(Error::other(format!(
            "helper exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if serde_json::from_slice::<serde_json::Value>(&output.stdout)?
        != crate::spec::seccomp_profile()
    {
        return Err(Error::other("helper and service seccomp policies differ"));
    }
    Ok(())
}

pub(crate) async fn preflight() -> std::result::Result<(), String> {
    check(configured(env::var("TAKO_OCI_RUNTIME").as_deref())?)
        .await
        .map_err(|error| format!("tako-run preflight failed: {error}"))
}

struct Broker {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Broker {
    fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command
            .arg("serve-tasks")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self { child, output })
    }

    // CLONE_PARENT makes a child that dies before publication our zombie.
    // The broker has a dedicated process group. Init calls setsid before
    // any application code, so a previously handed-off task cannot be
    // collected here. Never signal the group or wait for unrelated children.
    async fn discard(mut self) -> Result<()> {
        use rustix::process::{Pid, WaitOptions, waitpgid};
        let Some(group) = self.child.id().and_then(|p| Pid::from_raw(p as i32)) else {
            return Ok(());
        };
        let _ = self.child.start_kill();
        self.child.wait().await?;
        loop {
            match waitpgid(group, WaitOptions::NOHANG) {
                Ok(Some(_)) | Err(rustix::io::Errno::CHILD) => return Ok(()),
                Err(rustix::io::Errno::INTR) => continue,
                Ok(None) => tokio::time::sleep(Duration::from_millis(1)).await,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn launch(&mut self, id: &str, logs: bool) -> Result<String> {
        let mode = if logs { '+' } else { '-' };
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{mode}{id}\n").as_bytes())
            .await?;
        let mut line = String::new();
        if (&mut self.output).take(64).read_line(&mut line).await? == 0 || !line.ends_with('\n') {
            return Err(Error::other("lost tako-run handoff"));
        }
        line.pop();
        Ok(line)
    }
}

// Each broker is single-threaded, with private inherited pipes and no
// application-visible listener. Serialize each request with its response.
// Taking it out of the slot ensures cancellation discards the entire
// connection, including late or partial responses, before the next request.
static BROKER: Mutex<Option<Broker>> = Mutex::const_new(None);

#[cfg(test)]
pub(crate) async fn interrupt_publication() -> Result<rustix::process::Pid> {
    // Only the test broker inherits this limit. Writing the regular .init
    // file triggers SIGXFSZ after clone and before the child is released.
    let mut cmd = command()?;
    // SAFETY: setrlimit is a single syscall with a stack-allocated argument.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        });
    }
    let broker = Broker::spawn(cmd)?;
    let group = rustix::process::Pid::from_raw(broker.child.id().unwrap() as i32).unwrap();
    *BROKER.lock().await = Some(broker);
    Ok(group)
}

pub(super) async fn launch(id: &str, logs: bool) -> Result<u32> {
    // Queueing must not consume the broker's 30 s setup timeout. Reserve
    // time to reap failures within the client's 60 s Start deadline.
    let mut slot = timeout(Duration::from_secs(20), BROKER.lock()).await?;
    let mut broker = if let Some(mut old) = slot.take()
        && old.child.try_wait()?.is_none()
    {
        old
    } else {
        Broker::spawn(command()?)?
    };
    let reply = timeout(DEADLINE + Duration::from_secs(5), broker.launch(id, logs))
        .await
        .map_err(Error::from)
        .and_then(|value| value);
    let reply = match reply {
        Ok(line) => line,
        Err(error) => {
            drop(slot);
            timeout(Duration::from_secs(2), broker.discard()).await??;
            return Err(error);
        }
    };
    if let Some(value) = reply.strip_prefix("failed ") {
        let pid = value.parse::<u32>().map_err(Error::other)?;
        *slot = Some(broker);
        drop(slot);
        if pid > 1 {
            let task = Process::open(pid, id)?;
            timeout(Duration::from_secs(2), task.wait(true)).await??;
        }
        return Err(Error::other("tako-run failed to start task"));
    }
    let pid = reply.parse::<u32>().map_err(Error::other)?;
    if !(2..=i32::MAX as u32).contains(&pid) {
        return Err(Error::other("invalid tako-run PID"));
    }
    *slot = Some(broker);
    Ok(pid)
}

pub(super) async fn state(bundle: &Path, id: &str) -> Result<Option<u32>> {
    let mut command = command()?;
    let raw = timeout(DEADLINE, command.arg("task-state").arg(id).output()).await??;
    if !raw.status.success() || bundle != crate::run_dir().join("tasks").join(id) {
        return Err(Error::other("cannot verify tako-run task identity"));
    }
    match raw.stdout.as_slice() {
        b"stopped\n" => Ok(None),
        value => Ok(Some(
            std::str::from_utf8(value)
                .map_err(Error::other)?
                .trim()
                .parse()
                .map_err(Error::other)?,
        )),
    }
}

pub(super) async fn delete(bundle: &Path, id: &str) -> Result<()> {
    if bundle != crate::run_dir().join("tasks").join(id)
        || !timeout(DEADLINE, command()?.arg("task-delete").arg(id).status())
            .await??
            .success()
    {
        return Err(Error::other("tako-run refused to delete task"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_tasks_switch_after_a_legacy_upgrade_commits() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("upgrade.prev.crun");
        let default = configured(Err(&env::VarError::NotPresent)).unwrap();
        assert!(default && configured(Ok("tako-run")).unwrap());
        assert!(!configured(Ok("crun")).unwrap());
        assert!(configured(Ok("")).is_err());
        assert!(configured(Ok("typo")).is_err());
        assert!(select(default, &marker).unwrap());
        std::fs::write(&marker, b"").unwrap();
        assert!(!select(default, &marker).unwrap());
        std::fs::remove_file(&marker).unwrap();
        assert!(select(default, &marker).unwrap());
        assert!(!select(false, &marker).unwrap());
    }

    #[test]
    fn rollback_requires_helper_only_for_native_tasks() {
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path();
        let bundle = tasks.join("a".repeat(64));
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(tasks.join("b".repeat(64)), b"").unwrap();
        std::fs::write(bundle.join("config.json"), b"{}").unwrap();
        assert!(!pinned(tasks).unwrap());
        std::fs::write(bundle.join("run.json"), b"{}").unwrap();
        assert!(pinned(tasks).unwrap());
    }

    #[test]
    fn backend_is_pinned_and_ambiguous_state_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path();
        assert!(native(bundle).is_err());
        std::fs::write(bundle.join("config.json"), "{}").unwrap();
        assert!(!native(bundle).unwrap());
        std::fs::write(bundle.join("run.json"), "{}").unwrap();
        assert!(native(bundle).is_err());
        std::fs::remove_file(bundle.join("config.json")).unwrap();
        assert!(native(bundle).unwrap());
    }
}
