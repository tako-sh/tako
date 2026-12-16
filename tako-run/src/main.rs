//! Tako's rootless container runtime. Linux only, always single threaded.
//! Never clone from the supervisor's Tokio workers.
#[cfg(feature = "fixtures")]
mod fixtures;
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
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
};

// The kernel exports immutable, non-overlapping namespace mappings.
// util-linux may use only the first of several subordinate allocations.
struct IdMap(Vec<std::ops::Range<u32>>);

impl IdMap {
    fn parse(text: &str) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid rootless ID map");
        let mut ranges = Vec::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace().map(str::parse::<u32>);
            let (Some(Ok(inner)), Some(Ok(outer)), Some(Ok(count)), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(invalid());
            };
            if outer == 0
                || count == 0
                || outer.checked_add(count).is_none()
                || (inner == 0) != ranges.is_empty()
                || inner == 0 && count != 1
            {
                return Err(invalid());
            }
            ranges.push(inner..inner.checked_add(count).ok_or_else(invalid)?);
        }
        if ranges.len() < 2 {
            return Err(invalid());
        }
        Ok(Self(ranges))
    }

    fn contains(&self, id: u32) -> bool {
        self.0.iter().any(|range| range.contains(&id))
    }
}

#[cfg(any(test, feature = "fixtures"))]
fn valid_name(name: &str) -> bool {
    name.strip_prefix("task-")
        .is_some_and(|suffix| suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn cgroup(pid: &str) -> io::Result<PathBuf> {
    let current = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let relative = current
        .trim_end()
        .strip_prefix("0::/")
        .ok_or_else(|| io::Error::other("missing unified cgroup"))?;
    if relative.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(io::Error::other("invalid cgroup parent"));
    }
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

fn delegated_parent(pid: &str) -> io::Result<PathBuf> {
    let mut path = cgroup(pid)?;
    if !path.ends_with("driver") || !path.pop() || path == Path::new("/sys/fs/cgroup") {
        return Err(io::Error::other("missing delegated cgroup"));
    }
    Ok(path)
}

const COMPACT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/filter.bpf"));
#[cfg(feature = "fixtures")]
const ORIGINAL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/original.bpf"));

// SAFETY: call only in a single-threaded process. The child must exec or
// _exit without unwinding into the parent's Rust frames.
unsafe fn clone_into(
    group: &File,
    detached: bool,
    isolate: bool,
    pidfd: &mut i32,
) -> io::Result<i32> {
    let mut flags = libc::CLONE_PIDFD;
    if isolate {
        flags |= libc::CLONE_NEWNS | libc::CLONE_NEWIPC | libc::CLONE_NEWPID | libc::CLONE_NEWUTS;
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
        pidfd: pidfd as *mut i32 as u64,
        // SAFETY: the remaining optional clone arguments are zero-valued integers.
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: fork semantics (no shared VM, stack, or fd table). The
    // caller guarantees the child contract. Both kernel pointers stay live.
    let pid = unsafe { libc::syscall(libc::SYS_clone3, &args, size_of::<clone_args>()) };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid as i32)
}

struct Anchor {
    filter: &'static [u8],
    work: File,
    parent: PathBuf,
    last_cap: u32,
    uids: IdMap,
    gids: IdMap,
    spawned: std::cell::Cell<i32>,
}

impl Anchor {
    fn with_parent(filter: &'static [u8], parent: PathBuf) -> io::Result<Self> {
        let width = size_of::<libc::sock_filter>();
        assert!(filter.len().is_multiple_of(width) && (1..=4096).contains(&(filter.len() / width)));
        if !process::geteuid().is_root() || !process::getegid().is_root() {
            return Err(io::Error::other(
                "a rootless Tako namespace anchor is required",
            ));
        }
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
            uids: IdMap::parse(&fs::read_to_string("/proc/self/uid_map")?)?,
            gids: IdMap::parse(&fs::read_to_string("/proc/self/gid_map")?)?,
            parent,
            spawned: std::cell::Cell::new(0),
            last_cap,
        })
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

    fn start(
        &self,
        group: &File,
        plan: &Plan,
        setup: init::Context<'_>,
        detached: bool,
    ) -> io::Result<(i32, OwnedFd)> {
        // devpts uses the renderer's fixed tty group. Inherited service
        // groups are deliberately preserved separately from explicit GIDs.
        if !self.uids.contains(plan.uid)
            || !self.gids.contains(plan.gid)
            || plan.service.as_ref().is_some_and(|s| {
                !self.gids.contains(5)
                    || s.groups.iter().any(|gid| !self.gids.contains(gid.as_raw()))
            })
        {
            return Err(io::Error::other(
                "task UID or GID outside the anchor mapping",
            ));
        }
        let (mut receiver, mut sender) = UnixStream::pair()?;
        let managed_init = plan.service.is_some() && matches!(setup, init::Context::Init(_));
        receiver.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
        let mut pidfd = -1i32;
        // SAFETY: the single-threaded child's only exits are execve and _exit.
        let pid = unsafe {
            clone_into(
                group,
                detached,
                matches!(setup, init::Context::Init(_)),
                &mut pidfd,
            )?
        };
        if pid == 0 {
            drop(receiver);
            // The child cannot start application code before its recovery
            // record exists. EOF also covers a broker crash just after clone.
            if managed_init {
                let mut grant = [0];
                if sender.read_exact(&mut grant).is_err() || grant != [1] {
                    // SAFETY: no parent destructors or stdio flushes in the child.
                    unsafe { libc::_exit(127) }
                }
            }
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
        self.spawned.set(pid);
        // SAFETY: successful CLONE_PIDFD transferred a fresh descriptor to us.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
        drop(sender);
        if managed_init
            && let Err(error) = lifecycle::publish(pid).and_then(|()| receiver.write_all(&[1]))
        {
            let _ = process::pidfd_send_signal(&pidfd, process::Signal::KILL);
            return Err(error);
        }
        // The child's stream closes at exec. Managed jobs may already have
        // exited by then. Their observer collects the exact exit status.
        let mut errno = [0; 4];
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
                Ok(pid)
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
    #[cfg(feature = "fixtures")]
    return fixtures::dispatch();
    #[cfg(not(feature = "fixtures"))]
    managed::dispatch()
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
        let full = IdMap::parse("  0 1001  1\n  1 100000 65535\n").unwrap();
        assert!(full.contains(65535) && !full.contains(65536));
        let short = IdMap::parse("0 1001 1\n1 100000 8191").unwrap();
        assert!(short.contains(8191) && !short.contains(8192));
        let split = IdMap::parse("0 1001 1\n1 100000 12\n1000 110000 100").unwrap();
        assert!(split.contains(5) && !split.contains(13) && split.contains(1000));
        for invalid in [
            "0 0 4294967295",
            "0 1000 1",
            "0 0 1\n1 100000 65536",
            "0 1000 1\n1 0 65536",
            "0 1000 1\n1 5 0",
            "0 1000 1\n1 4294967295 1",
            "0 1000 1\n1 5 1 extra",
        ] {
            assert!(IdMap::parse(invalid).is_err());
        }
    }
}
