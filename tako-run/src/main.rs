//! Tako's rootless container runtime. Linux only, always single threaded.
//! Never clone from the supervisor's Tokio workers.
mod init;
mod lifecycle;
mod managed;
mod mounts;
mod plan;
mod service;
mod volumes;
use plan::Plan;

use linux_raw_sys::general::{CLONE_INTO_CGROUP, clone_args};
use rustix::{
    event::{self, PollFd, PollFlags},
    process,
};
use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
};

fn mapped(text: &str) -> bool {
    // unshare --map-root-user --map-auto, including subordinate IDs.
    let mut rows = text.lines().map(|line| {
        line.split_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
    });
    matches!(rows.next(), Some(Ok(row)) if matches!(row.as_slice(), [0, 1..=u32::MAX, 1]))
        && matches!(rows.next(), Some(Ok(row)) if matches!(row.as_slice(), [1, 1..=u32::MAX, 65535..=u32::MAX]))
        && rows.next().is_none()
}

fn check_anchor() -> io::Result<()> {
    if !process::geteuid().is_root()
        || !process::getegid().is_root()
        || !mapped(&fs::read_to_string("/proc/self/uid_map")?)
        || !mapped(&fs::read_to_string("/proc/self/gid_map")?)
    {
        return Err(io::Error::other(
            "a rootless Tako namespace anchor is required",
        ));
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    name.strip_prefix("task-")
        .is_some_and(|suffix| suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn delegated_parent(pid: &str) -> io::Result<PathBuf> {
    let current = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let parent = current
        .trim_end()
        .strip_prefix("0::/")
        .and_then(|p| p.strip_suffix("/driver"))
        .ok_or_else(|| io::Error::other("missing delegated cgroup"))?;
    if parent.is_empty() || parent.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(io::Error::other("invalid cgroup parent"));
    }
    Ok(Path::new("/sys/fs/cgroup").join(parent))
}

const COMPACT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/filter.bpf"));
const ORIGINAL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/original.bpf"));

struct Anchor {
    filter: &'static [u8],
    work: File,
    parent: PathBuf,
    last_cap: u32,
    spawned: std::cell::Cell<i32>,
}

impl Anchor {
    fn open(filter: &'static [u8]) -> io::Result<Self> {
        Self::with_parent(filter, delegated_parent("self")?)
    }

    fn with_parent(filter: &'static [u8], parent: PathBuf) -> io::Result<Self> {
        let width = size_of::<libc::sock_filter>();
        assert!(filter.len().is_multiple_of(width) && (1..=4096).contains(&(filter.len() / width)));
        check_anchor()?;
        let last_cap = fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
            .trim()
            .parse()
            .map_err(io::Error::other)?;
        if last_cap >= 64 {
            return Err(io::Error::other("unsupported capability set"));
        }
        Ok(Self {
            filter,
            work: File::open(".")?,
            parent,
            spawned: std::cell::Cell::new(0),
            last_cap,
        })
    }

    fn enter(&self, name: &str) -> io::Result<PathBuf> {
        if !valid_name(name) {
            return Err(io::Error::other("invalid task name"));
        }
        self.chdir(name)?;
        Ok(self.parent.join(name))
    }

    fn chdir(&self, name: &str) -> io::Result<()> {
        let dir = rustix::fs::openat(
            &self.work,
            name,
            rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?;
        let dir = File::from(dir);
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("expected a private task bundle"));
        }
        process::fchdir(dir)?;
        if Path::new("config.json").try_exists()? {
            return Err(io::Error::other("OCI configs are unsupported"));
        }
        Ok(())
    }

    fn launch(&self, name: &str, detached: bool) -> io::Result<i32> {
        let group = self.enter(name)?;
        let plan = Plan::read(false)?;
        let net = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open("net")?;
        if net.metadata()?.ino() == fs::metadata("/proc/self/ns/net")?.ino() {
            return Err(io::Error::other("missing private network"));
        }
        let setup = init::Setup {
            net,
            input: File::open("/dev/null")?,
            output: pipe("stdout.pipe")?,
            errors: pipe("stderr.pipe")?,
            owner: None,
        };
        if detached {
            if Path::new("job.claim").try_exists()? {
                return Err(io::Error::other("cannot replay a foreground hook"));
            }
        } else {
            lifecycle::claim_job()?;
        }
        fs::create_dir(&group)?;
        // The caller owns the leaf and all cleanup from this point, even
        // if the launcher crashes between clone and handoff.
        let leaf = configure(&group, &plan)?;
        let (pid, pidfd) = self.start(&leaf, &plan, init::Context::Init(&setup), detached)?;
        if !detached {
            let status = lifecycle::wait(&pidfd)?;
            lifecycle::record_job(status)?;
            std::process::exit(status);
        }
        lifecycle::publish(pid)?;
        Ok(pid)
    }

    fn exec(&self, name: &str, pid: i32) -> io::Result<()> {
        let group = self.enter(name)?;
        let plan = Plan::read(true)?;
        let leaf = File::open(&group)?;
        let init = lifecycle::join(&group, pid, Path::new("net"))?;
        let owner = process::pidfd_open(process::getpid(), process::PidfdFlags::empty())?;
        let (_, pidfd) = self.start(&leaf, &plan, init::Context::Exec(&init, &owner), false)?;
        std::process::exit(lifecycle::wait(&pidfd)?)
    }

    fn start(
        &self,
        group: &File,
        plan: &Plan,
        setup: init::Context<'_>,
        detached: bool,
    ) -> io::Result<(i32, OwnedFd)> {
        let (mut receiver, mut sender) = UnixStream::pair()?;
        let mut pidfd = -1i32;
        let mut flags = libc::CLONE_PIDFD;
        if matches!(setup, init::Context::Init(_)) {
            flags |=
                libc::CLONE_NEWNS | libc::CLONE_NEWIPC | libc::CLONE_NEWPID | libc::CLONE_NEWUTS;
        }
        // The supervisor directly reaps detached tasks, including when
        // this launcher is reused. Foreground hooks and exec stay waitable.
        if detached {
            flags |= libc::CLONE_PARENT;
        }
        let args = clone_args {
            flags: CLONE_INTO_CGROUP | flags as u64,
            exit_signal: if detached { 0 } else { libc::SIGCHLD as u64 },
            cgroup: group.as_raw_fd() as u64,
            pidfd: (&raw mut pidfd) as u64,
            // SAFETY: the remaining optional clone arguments are zero-valued integers.
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: fork semantics (no shared VM, stack, or fd table). The sole
        // child path ends in execve or _exit. Both kernel pointers stay live.
        let pid = unsafe { libc::syscall(libc::SYS_clone3, &args, size_of::<clone_args>()) };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            drop(receiver);
            let error = init::exec(
                self.last_cap,
                plan,
                setup,
                sender.as_raw_fd() as u32,
                self.filter,
            )
            .unwrap_err();
            let _ = sender.write_all(&error.raw_os_error().to_ne_bytes());
            // SAFETY: no parent destructors or stdio flushes in the child.
            unsafe { libc::_exit(127) }
        }
        self.spawned.set(pid as i32);
        // SAFETY: successful CLONE_PIDFD transferred a fresh descriptor to us.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
        drop(sender);
        // The child's stream closes at exec. A signal can also close it, so
        // check liveness before publishing the PID to the subreaper.
        let mut errno = [0; 4];
        receiver.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
        let result = match receiver.read(&mut errno) {
            Ok(0) => {
                if detached
                    && plan.service.is_none()
                    && event::poll(
                        &mut [PollFd::new(&pidfd, PollFlags::IN)],
                        Some(&event::Timespec::default()),
                    )? != 0
                {
                    return Err(io::Error::other("init exited before handoff"));
                }
                Ok(pid as i32)
            }
            Ok(4) => Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno))),
            Ok(_) => Err(io::Error::other("short init error")),
            Err(error) => Err(error),
        };
        if result.is_err() {
            let _ = process::pidfd_send_signal(&pidfd, process::Signal::KILL);
        }
        result.map(|pid| (pid, pidfd))
    }
}

fn pipe(path: &str) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_fifo()
        || meta.nlink() != 1
        || meta.uid() != 0
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe task log pipe"));
    }
    Ok(file)
}

fn configure(group: &Path, plan: &Plan) -> io::Result<File> {
    for (key, value) in &plan.limits {
        File::options()
            .write(true)
            .open(group.join(key))?
            .write_all(value.as_bytes())?;
    }
    File::open(group)
}

fn main() -> io::Result<()> {
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [cmd, ..] if cmd == "serve-tasks" || cmd.starts_with("task-") => managed::dispatch(),
        [cmd] if cmd == "profile" => {
            println!(
                "{}",
                include_str!(concat!(env!("OUT_DIR"), "/seccomp.json"))
            );
            Ok(())
        }
        [cmd, name] if cmd == "run" || cmd == "job" => {
            let pid = Anchor::open(COMPACT)?.launch(name, cmd == "run")?;
            writeln!(io::stdout().lock(), "{pid}")
        }
        [cmd, name] if cmd == "state" => {
            let group = Anchor::open(COMPACT)?.enter(name)?;
            let (pid, _handle) = lifecycle::identify(&group, Path::new("net"))?;
            writeln!(io::stdout().lock(), "{pid}")
        }
        [cmd, name, pid] if cmd == "exec" => {
            Anchor::open(COMPACT)?.exec(name, pid.parse().map_err(io::Error::other)?)
        }
        [cmd] if cmd == "serve" || cmd == "serve-original" => {
            let anchor = Anchor::open(if cmd == "serve" { COMPACT } else { ORIGINAL })?;
            // Private inherited pipes. One trusted controller, no listener,
            // no path arguments or workload-provided launch options.
            let mut input = io::stdin().lock();
            let mut line = String::with_capacity(38);
            while input.by_ref().take(38).read_line(&mut line)? != 0 {
                let name = line
                    .strip_suffix('\n')
                    .ok_or_else(|| io::Error::other("invalid launch request"))?;
                let result = anchor.launch(name, true);
                process::fchdir(&anchor.work)?;
                match result {
                    Ok(pid) => writeln!(io::stdout().lock(), "{pid}")?,
                    Err(_) => writeln!(io::stdout().lock(), "error")?,
                }
                line.clear();
            }
            Ok(())
        }
        _ => Err(io::Error::other(
            "usage: tako-run run TASK|job TASK|exec TASK PID|serve|serve-original|state TASK|profile",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_one_task_component() {
        assert!(valid_name("task-0123456789abcdef0123456789abcdef"));
        for name in [
            "task-",
            "../task-0123456789abcdef0123456789abcdef",
            "task-0123456789/.",
            "task-abcdefgh1234",
        ] {
            assert!(!valid_name(name));
        }
    }

    #[test]
    fn require_unprivileged_root_and_subordinate_range() {
        assert!(mapped("  0 1001  1\n  1 100000 65535\n"));
        assert!(!mapped("0 0 4294967295"));
        assert!(!mapped("0 1000 1"));
        assert!(!mapped("0 0 1\n1 100000 65536"));
        assert!(!mapped("0 1000 1\n1 0 65536"));
    }
}
