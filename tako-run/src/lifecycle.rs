//! Supervised foreground hooks and exec. The calling supervisor owns the
//! private task directory and serializes operations with stop and deletion.
use rustix::{
    process::{self, Pid, PidfdFlags, WaitId, WaitIdOptions},
    thread::{self, ThreadNameSpaceType as Ns},
};
use std::{
    fs, io,
    os::fd::{AsFd, OwnedFd},
    os::unix::fs::MetadataExt,
    path::Path,
};

fn start_tick(pid: i32) -> io::Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    stat.rsplit_once(") ")
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process stat"))
}

// Private, boot-local generation record. The controller never reuses a
// directory or removes an occupied leaf after a failed handoff.
pub fn publish(pid: i32) -> io::Result<()> {
    use io::Write;
    let mut file = fs::File::create_new(".init")?;
    writeln!(file, "{pid} {}", start_tick(pid)?)?;
    fs::rename(".init", "init")
}

pub fn identify(group: &Path, net: &Path) -> io::Result<(i32, OwnedFd)> {
    let record = fs::read_to_string("init")?;
    let (pid, tick) = record
        .trim()
        .split_once(' ')
        .ok_or_else(|| io::Error::other("invalid task record"))?;
    let pid: i32 = pid.parse().map_err(io::Error::other)?;
    let tick: u64 = tick.parse().map_err(io::Error::other)?;
    let id = Pid::from_raw(pid)
        .filter(|_| pid > 1)
        .ok_or_else(|| io::Error::other("invalid init"))?;
    let task = process::pidfd_open(id, PidfdFlags::empty())?;
    // Pin the exact process before inspecting membership. A replacement PID
    // can't change which process setns references. Only PID 1 can authorize exec.
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let init = status
        .lines()
        .find_map(|s| s.strip_prefix("NSpid:"))
        .is_some_and(|s| s.split_whitespace().last() == Some("1"));
    let expected = pid.to_string();
    if !init
        || start_tick(pid)? != tick
        || fs::metadata(format!("/proc/{pid}/ns/net"))?.ino() != fs::metadata(net)?.ino()
        || !fs::read_to_string(group.join("cgroup.procs"))?
            .lines()
            .any(|p| p == expected)
    {
        return Err(io::Error::other("wrong task identity"));
    }
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    if poll(
        &mut [PollFd::new(&task, PollFlags::IN)],
        Some(&Timespec::default()),
    )? != 0
    {
        return Err(io::Error::other("task exited"));
    }
    Ok((pid, task))
}

pub fn join(group: &Path, pid: i32, net: &Path) -> io::Result<OwnedFd> {
    let (expected, task) = identify(group, net)?;
    if expected != pid {
        return Err(io::Error::other("unexpected task PID"));
    }
    thread::move_into_thread_name_spaces(task.as_fd(), Ns::PROCESS_ID)?;
    Ok(task)
}

pub fn wait(pidfd: &OwnedFd) -> io::Result<i32> {
    let status = process::waitid(WaitId::PidFd(pidfd.as_fd()), WaitIdOptions::EXITED)?
        .ok_or_else(|| io::Error::other("lost foreground task"))?;
    status
        .exit_status()
        .or_else(|| status.terminating_signal().map(|sig| 128 + sig))
        .ok_or_else(|| io::Error::other("unknown task result"))
}

// A foreground launch is single-use even after leaf cleanup. If the
// recorder dies, a claim without a result means unknown, never safe to retry.
#[cfg(feature = "fixtures")]
pub fn claim_job() -> io::Result<()> {
    fs::File::create_new("job.claim")?.sync_all()?;
    fs::File::open(".")?.sync_all()
}

#[cfg(feature = "fixtures")]
pub fn record_job(status: i32) -> io::Result<()> {
    use io::Write;
    let mut file = fs::File::create_new(".job.result")?;
    writeln!(file, "{status}")?;
    file.sync_all()?;
    fs::rename(".job.result", "job.result")?;
    fs::File::open(".")?.sync_all()
}
