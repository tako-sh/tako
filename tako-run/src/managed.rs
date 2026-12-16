//! Service entry points. No public endpoint. The controller owns the task
//! directory and an inherited request pipe. Jobs keep their systemd recorder.
use crate::{Anchor, COMPACT, configure, delegated_parent, init, lifecycle, pipe, service};
use rustix::process;
use std::{
    env,
    fs::{self, File},
    io::{self, BufRead, Error, Read, Result, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn network(id: &str) -> PathBuf {
    Path::new("../../networks").join(id).join("netns")
}

// daemon-reload preserves the running namespace owner. A pre-existing
// anchor may still be at the unit root, where cgroup v2 cannot enable
// controllers. Move only the verified, sole owner, without restarting the
// anchor, its network or any pre-existing systemd scopes.
fn prepare_parent(owner: &str, owner_fd: &std::os::fd::OwnedFd) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let unit = crate::cgroup(owner)?;
    if !unit.ends_with("tako-runtime-anchor.service") {
        return Ok(());
    }
    if fs::read_to_string(unit.join("cgroup.procs"))?.trim() != owner
        || fs::metadata(&unit)?.uid() != 0
    {
        return Err(Error::other(
            "expected a dedicated delegated namespace anchor",
        ));
    }
    let driver = unit.join("driver");
    match fs::create_dir(&driver) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    if poll(
        &mut [PollFd::new(owner_fd, PollFlags::IN)],
        Some(&Timespec::default()),
    )? != 0
    {
        return Err(Error::other("namespace anchor exited during upgrade"));
    }
    fs::write(driver.join("cgroup.procs"), owner)
}

fn anchor() -> Result<Anchor> {
    open_anchor(false)
}

fn open_anchor(preflight: bool) -> Result<Anchor> {
    let path = env::current_dir()?;
    if !path.ends_with("tako-oci/tasks") {
        return Err(Error::other("not the private task store"));
    }
    for dir in [".", ".."] {
        let meta = fs::metadata(dir)?;
        if meta.uid() != 0 || meta.mode() & 0o077 != 0 {
            return Err(Error::other("untrusted runtime directory"));
        }
    }
    let owner = fs::read_to_string("../owner.pid")?
        .trim()
        .parse::<u32>()
        .map_err(Error::other)?;
    if owner <= 1 || owner > i32::MAX as u32 {
        return Err(Error::other("invalid namespace anchor"));
    }
    let owner_fd = if preflight {
        let pid = process::Pid::from_raw(owner as i32).ok_or(Error::other("invalid owner"))?;
        Some(process::pidfd_open(pid, process::PidfdFlags::empty())?)
    } else {
        None
    };
    for ns in ["user", "mnt", "net"] {
        if fs::metadata(format!("/proc/{owner}/ns/{ns}"))?.ino()
            != fs::metadata(format!("/proc/self/ns/{ns}"))?.ino()
        {
            return Err(Error::other("wrong namespace anchor"));
        }
    }
    let owner = owner.to_string();
    if let Some(fd) = owner_fd {
        // Reject a host-root invocation before touching delegation.
        crate::IdMap::parse(&fs::read_to_string("/proc/self/uid_map")?)?;
        crate::IdMap::parse(&fs::read_to_string("/proc/self/gid_map")?)?;
        prepare_parent(&owner, &fd)?;
    }
    let parent = delegated_parent(&owner)?;
    let anchor = Anchor::with_parent(COMPACT, parent)?;
    let controllers = fs::read_to_string(anchor.parent.join("cgroup.controllers"))?;
    let cpuset = controllers.split_whitespace().any(|c| c == "cpuset");
    let enable = if cpuset {
        "+cpu +memory +pids +cpuset"
    } else {
        "+cpu +memory +pids"
    };
    File::options()
        .write(true)
        .open(anchor.parent.join("cgroup.subtree_control"))?
        .write_all(enable.as_bytes())?;
    Ok(anchor)
}

// Run before the control socket is published. This catches hosts whose
// cgroup files look usable but whose kernel or outer sandbox rejects
// clone3 into a leaf. No image, command, network or task state is needed.
fn check_launch(anchor: &Anchor) -> Result<()> {
    use rustix::thread::{UnshareFlags, unshare_unsafe};
    use std::os::fd::{FromRawFd, OwnedFd};

    if !anchor.gids.contains(5) {
        return Err(Error::other("devpts GID 5 is outside the anchor mapping"));
    }
    crate::mounts::preflight()?;
    let check = anchor.parent.join("launch-check");
    // The supervisor holds its exclusive service lock during preflight.
    // A previous interrupted check can only have left an empty leaf.
    remove_empty(&check)?;
    fs::create_dir(&check)?;
    let result = (|| {
        if !check.join("cgroup.kill").try_exists()? {
            return Err(Error::other("cgroup v2 subtree kill is unavailable"));
        }
        let group = File::open(&check)?;
        let mut pidfd = -1;
        // SAFETY: single-threaded helper, and the child exits immediately.
        if unsafe { crate::clone_into(&group, false, true, &mut pidfd)? } == 0 {
            // SAFETY: only the disposable child changes cgroup namespace.
            unsafe {
                let ok = unshare_unsafe(UnshareFlags::NEWCGROUP).is_ok();
                libc::_exit(if ok { 0 } else { 1 });
            }
        }
        // SAFETY: successful CLONE_PIDFD returned a fresh descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(pidfd) };
        if lifecycle::wait(&fd)? != 0 {
            return Err(Error::other("cannot isolate the task cgroup namespace"));
        }
        Ok(())
    })();
    remove_empty(&check)?;
    result
}

fn enter(anchor: &Anchor, id: &str) -> Result<(File, PathBuf)> {
    if !valid_id(id) {
        return Err(Error::other("invalid task ID"));
    }
    anchor.chdir(id)?;
    // Synchronize with a previous supervisor's interrupted handoff. Never
    // delete while an old launcher can still create a child in the leaf.
    let guard = File::open(".")?;
    // A previous broker or its pre-exec child may still own the lock
    // during a supervisor restart. Give that handoff time to settle
    // instead of quarantining a healthy task on transient contention.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match guard.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => return Err(Error::other(error)),
        }
    }
    if !Path::new("run.json").is_file() {
        return Err(Error::other("missing task plan"));
    }
    Ok((guard, anchor.parent.join(format!("tako-{id}.scope"))))
}

fn launch(anchor: &Anchor, id: &str, detached: bool, logs: bool) -> Result<i32> {
    let (guard, group) = enter(anchor, id)?;
    if Path::new("job.claim").try_exists()? == detached {
        return Err(Error::other("wrong foreground job claim"));
    }
    let state = Path::new("states").join(id);
    if detached {
        if !state.is_dir() {
            return Err(Error::other("missing pending start"));
        }
    } else {
        fs::create_dir(state)?;
    }
    let plan = service::read(id, None, !detached)?;
    let net = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(network(id))?;
    let inode = net.metadata()?.ino();
    if rustix::fs::fstatfs(&net)?.f_type != libc::NSFS_MAGIC
        || inode == fs::metadata("/proc/self/ns/net")?.ino()
        || fs::read_to_string(network(id).with_file_name("ready"))? != inode.to_string()
    {
        return Err(Error::other("expected a private network"));
    }
    let output = |path| {
        if logs {
            pipe(path)
        } else {
            File::options().write(true).open("/dev/null")
        }
    };
    let setup = init::Setup {
        net,
        input: File::open("/dev/null")?,
        output: output("stdout.pipe")?,
        errors: output("stderr.pipe")?,
        owner: if detached {
            None
        } else {
            Some(process::pidfd_open(
                process::getpid(),
                process::PidfdFlags::empty(),
            )?)
        },
    };
    fs::create_dir(&group)?;
    let leaf = configure(&group, &plan)?;
    let (pid, fd) = anchor.start(&leaf, &plan, init::Context::Init(&setup), detached)?;
    if detached {
        // The generation record is authoritative. Only the independent
        // job recorder needs a second receipt containing just the PID.
        return Ok(pid);
    }
    if let Err(error) = job_receipt(pid) {
        let _ = process::pidfd_send_signal(&fd, process::Signal::KILL);
        return Err(error);
    }
    drop(guard);
    std::process::exit(lifecycle::wait(&fd)?)
}

fn job_receipt(pid: i32) -> Result<()> {
    let mut file = File::create_new(".pid")?;
    writeln!(file, "{pid}")?;
    fs::rename(".pid", "pid")
}

fn serve(anchor: &Anchor) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut line = String::with_capacity(66);
    let mut output = io::stdout().lock();
    while input.by_ref().take(66).read_line(&mut line)? != 0 {
        let (logs, id) = match line.as_bytes() {
            [flag @ (b'+' | b'-'), id @ .., b'\n'] if id.len() == 64 => (
                *flag == b'+',
                std::str::from_utf8(id).map_err(Error::other)?,
            ),
            _ => return Err(Error::other("invalid launch message")),
        };
        anchor.spawned.set(0);
        let result = launch(anchor, id, true, logs);
        process::fchdir(&anchor.work)?;
        match result {
            Ok(pid) => writeln!(output, "{pid}")?,
            Err(e) => {
                eprintln!("tako-run launch failed: {e}");
                writeln!(output, "failed {}", anchor.spawned.get())?;
            }
        }
        output.flush()?;
        line.clear();
    }
    Ok(())
}

fn exec(anchor: &Anchor, id: &str, pid: &str, dir: &str) -> Result<()> {
    if !dir
        .strip_prefix(".exec-")
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(Error::other("invalid exec directory"));
    }
    let (_guard, group) = enter(anchor, id)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return Err(Error::other("unsafe exec directory"));
    }
    let plan = service::read(id, Some(dir), false)?;
    let init = lifecycle::join(&group, pid.parse().map_err(Error::other)?, &network(id))?;
    let owner = process::pidfd_open(process::getpid(), process::PidfdFlags::empty())?;
    // The bundle lock serializes exec with recovery. Keep the whole
    // command tree under the task limits, separately killable from PID 1.
    let subtree = group.join("exec");
    cleanup_exec(&subtree)?;
    fs::create_dir(&subtree)?;
    let result = (|| {
        let (child, fd) = anchor.start(
            &File::open(&subtree)?,
            &plan,
            init::Context::Exec(&init, &owner),
            false,
        )?;
        writeln!(File::create_new(Path::new(dir).join("pid"))?, "{child}")?;
        lifecycle::wait(&fd)
    })();
    cleanup_exec(&subtree)?;
    std::process::exit(result?)
}

fn populated(group: &Path) -> Result<bool> {
    match fs::read_to_string(group.join("cgroup.events")) {
        Ok(events) if events.lines().any(|row| row == "populated 0") => Ok(false),
        Ok(events) if events.lines().any(|row| row == "populated 1") => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !group.try_exists()? => Ok(false),
        Err(e) => Err(e),
        _ => Err(Error::other("unknown task occupancy")),
    }
}

// Only invoked with the exclusive bundle lock. An existing subtree at
// adoption or before exec belongs to an interrupted helper.
fn cleanup_exec(subtree: &Path) -> Result<()> {
    if !subtree.try_exists()? {
        return Ok(());
    }
    if populated(subtree)? {
        fs::write(subtree.join("cgroup.kill"), "1")?;
    }
    remove_empty(subtree)
}

fn remove_empty(group: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match fs::remove_dir(group) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn kill_exec(id: &str) -> Result<()> {
    if !valid_id(id) {
        return Err(Error::other("invalid task ID"));
    }
    let anchor = anchor()?;
    let subtree = anchor.parent.join(format!("tako-{id}.scope")).join("exec");
    if !subtree.try_exists()? {
        return Ok(());
    }
    if populated(&subtree)? {
        fs::write(subtree.join("cgroup.kill"), "1")?;
    }
    Ok(())
}

fn delete(id: &str) -> Result<()> {
    let (_guard, group) = enter(&anchor()?, id)?;
    cleanup_exec(&group.join("exec"))?;
    if populated(&group)? {
        return Err(Error::other("refusing to remove an occupied task"));
    }
    remove_empty(&group)?;
    for file in ["init", ".init", "pid", ".pid"] {
        if let Err(e) = fs::remove_file(file)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    fs::remove_dir(Path::new("states").join(id))
}

pub fn dispatch() -> Result<()> {
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [cmd] if cmd == "task-check" => {
            let anchor = open_anchor(true)?;
            check_launch(&anchor)?;
            println!(
                "{}",
                include_str!(concat!(env!("OUT_DIR"), "/seccomp.json"))
            );
            Ok(())
        }
        [cmd] if cmd == "serve-tasks" => serve(&anchor()?),
        [cmd, id] if cmd == "task-state" => {
            let (_guard, group) = enter(&anchor()?, id)?;
            cleanup_exec(&group.join("exec"))?;
            if populated(&group)? {
                let (pid, _fd) = lifecycle::identify(&group, &network(id))?;
                println!("{pid}");
            } else {
                println!("stopped")
            }
            Ok(())
        }
        [cmd, id] if cmd == "task-delete" => delete(id),
        [cmd, id, pid, dir] if cmd == "task-exec" => exec(&anchor()?, id, pid, dir),
        [cmd, id] if cmd == "task-exec-kill" => kill_exec(id),
        [cmd, path, mode] if cmd == "task-job" && matches!(mode.as_str(), "logs" | "quiet") => {
            let bundle = Path::new(path);
            let id = bundle
                .file_name()
                .and_then(|p| p.to_str())
                .ok_or(Error::other("missing job id"))?;
            env::set_current_dir(
                bundle
                    .parent()
                    .ok_or(Error::other("missing job directory"))?,
            )?;
            launch(&anchor()?, id, false, mode == "logs")?;
            Ok(())
        }
        _ => Err(Error::other("invalid supervisor request")),
    }
}
