//! A numeric PID is never authorization to signal an application. Pin the
//! process first, then check the exact systemd scope that owns the task.

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, pidfd_open, pidfd_send_signal, waitid,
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
            // A pidfd becoming readable can race with the task becoming
            // waitable. Give the kernel a brief bounded retry.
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

pub(crate) fn stop_signal(value: &str) -> Result<Signal> {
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
}
