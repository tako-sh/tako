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

fn task_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn network(id: &str) -> PathBuf {
    Path::new("../../networks").join(id).join("netns")
}

fn anchor() -> Result<Anchor> {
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
    if owner <= 1 {
        return Err(Error::other("invalid namespace anchor"));
    }
    for ns in ["user", "mnt", "net"] {
        if fs::metadata(format!("/proc/{owner}/ns/{ns}"))?.ino()
            != fs::metadata(format!("/proc/self/ns/{ns}"))?.ino()
        {
            return Err(Error::other("wrong namespace anchor"));
        }
    }
    let parent = delegated_parent(&owner.to_string())?;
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

fn enter(anchor: &Anchor, id: &str) -> Result<(File, PathBuf)> {
    if !task_id(id) {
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
    let plan = service::read(id, None)?;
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
    let plan = service::read(id, Some(dir))?;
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
            let anchor = anchor()?;
            if !anchor.parent.join("cgroup.kill").try_exists()? {
                return Err(Error::other("cgroup v2 subtree kill is unavailable"));
            }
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
