//! A numeric PID is never authorization to signal an application. Pin the
//! process first, then check the exact systemd scope that owns the task.

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, pidfd_open, pidfd_send_signal,
        set_child_subreaper, waitid,
    },
};
use std::{
    fs,
    io::{Error, Result},
    os::fd::{AsFd, OwnedFd},
    path::Path,
};
use tokio::io::unix::AsyncFd;

pub(super) struct Process {
    pub(super) pid: u32,
    fd: AsyncFd<OwnedFd>,
}

pub(super) fn become_subreaper() -> Result<()> {
    // Detached crun tasks become the daemon's children. Never waitpid(-1):
    // that would steal statuses from Tokio's short-lived command clients.
    static REAPER: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut active = REAPER.lock().unwrap();
    if *active {
        return Ok(());
    }
    let mut signals = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    set_child_subreaper(Some(Pid::INIT))?;
    // crun -d double-forks. The intermediate session process is itself
    // reparented to us, in addition to the PID namespace's init. Collect only
    // these launcher zombies. Tokio owns the original CLI process.
    tokio::spawn(async move {
        while signals.recv().await.is_some() {
            // A Tokio client or an application observer may own the first
            // pending status. Let that waiter run first, then check again.
            for delay in [1, 4, 16, 64, 256, 1024] {
                match collect_launchers() {
                    Ok(false) => break,
                    Ok(true) => tokio::time::sleep(std::time::Duration::from_millis(delay)).await,
                    Err(error) => {
                        tracing::warn!(%error, "Cannot collect detached crun launchers");
                        break;
                    }
                }
            }
        }
    });
    *active = true;
    Ok(())
}

// Peek at the next zombie without consuming it. /proc/*/children is optional
// on Linux, and enumerating every host process per SIGCHLD is prohibitive.
fn collect_launchers() -> Result<bool> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: waitid writes a siginfo_t into its dedicated storage.
        // WNOWAIT preserves the child's status for its actual waiter.
        let rc = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc < 0 {
            let error = Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => return Ok(false),
                _ => return Err(error),
            }
        }
        // SAFETY: the buffer starts zeroed and waitid succeeded. Linux stores
        // a positive child PID for a pending exit and zero otherwise.
        let candidate = unsafe { info.assume_init().si_pid() };
        let Some(pid) = Pid::from_raw(candidate) else {
            return Ok(false);
        };
        let fd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(Errno::SRCH) => continue,
            Err(err) => return Err(err.into()),
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{candidate}/stat")) else {
            return Ok(true);
        };
        // Direct crun clients lead their own process groups. The extra
        // detached launcher inherits its dead session leader's group.
        let Some(fields) = stat.strip_prefix(&format!("{candidate} (crun) Z ")) else {
            return Ok(true);
        };
        let mut fields = fields.split_whitespace();
        let (Some(parent), Some(group), Some(session)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Ok(true);
        };
        if parent != std::process::id().to_string()
            || group == candidate.to_string()
            || session != group
        {
            return Ok(true);
        }
        // Even a container calling itself crun has a nested PID. Its own
        // pidfd observer must remain the only consumer of its status.
        let status = fs::read_to_string(format!("/proc/{candidate}/status"))?;
        if !status.lines().any(|line| {
            line.strip_prefix("NSpid:")
                .is_some_and(|p| p.trim() == candidate.to_string())
        }) {
            return Ok(true);
        }
        waitid(
            WaitId::PidFd(fd.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
        )?;
    }
}

fn in_scope(groups: &str, id: &str) -> bool {
    let scope = format!("tako-{id}.scope");
    groups
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .is_some_and(|path| path.split('/').any(|part| part == scope))
}

impl Process {
    pub(super) fn from_file(file: &Path, id: &str) -> Result<Self> {
        let pid = fs::read_to_string(file)?
            .trim()
            .parse()
            .map_err(Error::other)?;
        Self::open(pid, id)
    }

    fn pin(pid: u32) -> Result<Self> {
        let Some(raw) = i32::try_from(pid)
            .ok()
            .filter(|p| *p > 1)
            .and_then(Pid::from_raw)
        else {
            return Err(Error::other("invalid OCI init PID"));
        };
        let fd = pidfd_open(raw, PidfdFlags::empty())?;
        // SAFETY: AsyncFd exclusively owns this descriptor until deregistration.
        let fd = unsafe { AsyncFd::register(fd) }?;
        Ok(Self { pid, fd })
    }

    pub(super) fn open(pid: u32, id: &str) -> Result<Self> {
        let process = Self::pin(pid)?;
        let groups = fs::read_to_string(format!("/proc/{pid}/cgroup"));
        // A fast exit may already have dropped cgroup membership. An exited
        // pidfd can only be reaped and can never refer to a reused number.
        if process.running()? && !in_scope(&groups?, id) {
            return Err(Error::other(
                "OCI process is outside the expected task scope",
            ));
        }
        Ok(process)
    }

    pub(super) fn running(&self) -> Result<bool> {
        let mut fds = [PollFd::new(self.fd.get_ref(), PollFlags::IN)];
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Err(Errno::INTR) => continue,
                result => return Ok(result? == 0),
            }
        }
    }

    pub(super) fn signal(&self, signal: Signal) -> Result<()> {
        match pidfd_send_signal(self.fd.get_ref(), signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub(super) async fn wait(&self, launched: bool) -> Result<i32> {
        let mut ready = self.fd.readable().await?;
        while self.running()? {
            ready.clear_ready();
            ready = self.fd.readable().await?;
        }
        let mut code = self.reap()?;
        if launched {
            // PID 1 may exit just before its detached launcher releases
            // parenthood. Give reparenting a bounded opportunity to finish.
            for ms in [1, 2, 4, 8, 16, 32, 64] {
                if code != -1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                code = self.reap()?;
            }
        }
        Ok(code)
    }

    pub(super) fn reap(&self) -> Result<i32> {
        loop {
            match waitid(
                WaitId::PidFd(self.fd.get_ref().as_fd()),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
            ) {
                Ok(Some(status)) => {
                    return Ok(status
                        .exit_status()
                        .or_else(|| status.terminating_signal().map(|sig| 128 + sig))
                        .unwrap_or(-1));
                }
                Err(Errno::INTR) => continue,
                // Adopted tasks are not waitable by the new supervisor.
                // Never report a fabricated success after losing parenthood.
                Err(Errno::CHILD) => return Ok(-1),
                Ok(None) => return Err(Error::other("OCI process is still alive")),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

pub(super) fn stop_signal(value: &str) -> Result<Signal> {
    let name = value.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    match name {
        "" | "TERM" | "15" => Ok(Signal::TERM),
        "HUP" | "1" => Ok(Signal::HUP),
        "INT" | "2" => Ok(Signal::INT),
        "QUIT" | "3" => Ok(Signal::QUIT),
        "KILL" | "9" => Ok(Signal::KILL),
        "USR1" | "10" => Ok(Signal::USR1),
        "USR2" | "12" => Ok(Signal::USR2),
        "WINCH" | "28" => Ok(Signal::WINCH),
        "ABRT" => Ok(Signal::ABORT),
        "ALRM" => Ok(Signal::ALARM),
        "PIPE" => Ok(Signal::PIPE),
        "CONT" => Ok(Signal::CONT),
        "STOP" => Ok(Signal::STOP),
        _ => name
            .parse::<i32>()
            .ok()
            .and_then(Signal::from_named_raw)
            .ok_or(Error::other("unsupported OCI stop signal")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_scope_components_authorize_a_process() {
        let id = "a".repeat(64);
        let scope = format!("tako-{id}.scope");
        assert!(in_scope(
            &format!("0::/user.slice/{scope}/container\n"),
            &id
        ));
        assert!(!in_scope(&format!("0::/stale-{scope}"), &id));
        assert!(!in_scope(&format!("0::/{scope}.old/container"), &id));
        assert!(!in_scope(
            &format!("2:memory:/{scope}\n0::/user.slice"),
            &id
        ));
    }

    #[tokio::test]
    async fn invalid_and_unrelated_pids_are_rejected() {
        for pid in [0, 1, u32::MAX, std::process::id()] {
            assert!(Process::open(pid, &"a".repeat(64)).is_err());
        }
    }

    #[tokio::test]
    async fn reports_child_exit_once_and_never_guesses_after_reaping() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 42"])
            .spawn()
            .unwrap();
        let proc = Process::pin(child.id()).unwrap();
        assert_eq!(proc.wait(true).await.unwrap(), 42);
        assert_eq!(proc.reap().unwrap(), -1);
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    }

    #[tokio::test]
    async fn detached_launcher_cleanup_does_not_reap_direct_clients() {
        const CHILD: &str = "TAKO_TEST_REAPER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // The subreaper attribute belongs to the process. Keep unrelated
            // test runners outside it.
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        become_subreaper().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let crun = dir.path().join("crun");
        // Keep the script's comm as "crun" for the zombie identity check.
        // Multicall coreutils rejects a sleep executable invoked as crun.
        use std::os::unix::fs::PermissionsExt;
        fs::write(&crun, "#!/bin/sh\nsleep \"$1\"\nexit $?\n").unwrap();
        fs::set_permissions(&crun, fs::Permissions::from_mode(0o700)).unwrap();
        let mut client = tokio::process::Command::new(&crun)
            .arg("0.01")
            .process_group(0)
            .spawn()
            .unwrap();
        // Simulate crun detaching a launcher in a separate session, then
        // exiting without waiting for it.
        let output = tokio::process::Command::new("setsid")
            .args([
                "sh",
                "-c",
                r#""$1" 0.02 </dev/null >/dev/null 2>&1 & echo $!"#,
                "sh",
            ])
            .arg(&crun)
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let pid = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        // Leave the direct client pending briefly, then consume its own status.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(client.wait().await.unwrap().success());
        let path = format!("/proc/{pid}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while Path::new(&path).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detached launcher's zombie was not collected");
    }
}
