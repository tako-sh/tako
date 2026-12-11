//! Low-level spawn/fd helpers shared between tako-server and tako-workflows.
//!
//! Both crates fork+exec child processes with a JSON payload streamed to
//! them on a pipe — the server does it for app instances, workflows does
//! it for workers. The pipe plumbing is identical and subtle enough
//! (FD_CLOEXEC, background writer thread) that it lives here.

#![cfg(unix)]

use std::os::fd::{OwnedFd, RawFd};
use std::path::PathBuf;
use std::thread::JoinHandle;

/// App and SQLite capture processes must create shared sidecars group-writable.
/// SQLite restores WAL/SHM modes after open, but a restrictive umask leaves a
/// window where another app can open a new sidecar read-only. Per-app directory
/// groups still isolate private data; only shared data uses the common group.
pub const APP_DATA_UMASK: u32 = 0o007;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserIds {
    pub uid: u32,
    pub gid: u32,
    pub supplementary_gids: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    pub open_files: Option<u64>,
    pub processes: Option<u64>,
    pub address_space_bytes: Option<u64>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            open_files: Some(4096),
            processes: Some(512),
            address_space_bytes: Some(2 * 1024 * 1024 * 1024),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupAssignment {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIsolation {
    pub user: Option<UserIds>,
    pub cgroup: Option<CgroupAssignment>,
    pub resource_limits: ResourceLimits,
    pub parent_death_signal: Option<i32>,
    pub no_new_privs: bool,
    pub clear_ambient_capabilities: bool,
    pub umask: Option<u32>,
}

impl Default for ProcessIsolation {
    fn default() -> Self {
        Self {
            user: None,
            cgroup: None,
            resource_limits: ResourceLimits::default(),
            parent_death_signal: None,
            no_new_privs: true,
            clear_ambient_capabilities: true,
            umask: Some(0o027),
        }
    }
}

fn assign_pid_to_cgroup(cgroup: &CgroupAssignment, pid: u32) -> std::io::Result<()> {
    std::fs::write(cgroup.path.join("cgroup.procs"), format!("{pid}\n"))
}

/// Apply child-side process hardening from a `pre_exec` hook.
///
/// # Safety
///
/// Must be called only in the child process after `fork` and before `exec`.
/// The implementation only uses libc calls with plain integer arguments.
pub unsafe fn install_process_isolation(isolation: &ProcessIsolation) -> std::io::Result<()> {
    install_parent_death_signal(isolation.parent_death_signal)?;
    if isolation.clear_ambient_capabilities {
        clear_ambient_capabilities()?;
    }
    apply_resource_limits(isolation.resource_limits)?;
    if let Some(mask) = isolation.umask {
        unsafe { libc::umask(mask as libc::mode_t) };
    }
    if isolation.no_new_privs {
        set_no_new_privs()?;
    }
    if let Some(cgroup) = &isolation.cgroup {
        #[cfg(target_os = "linux")]
        if isolation.user.is_some() {
            // CAP_SETUID is already required to switch app identities. Cgroup v2
            // also checks the common ancestor when migrating between subtrees.
            // Use root only for this write; no untrusted code runs until the
            // mandatory identity/capability drop below has succeeded.
            if unsafe { libc::seteuid(0) } == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
        let pid = unsafe { libc::getpid() } as u32;
        let assignment = assign_pid_to_cgroup(cgroup, pid);
        if let Some(user) = &isolation.user {
            drop_to_user(user)?;
        }
        assignment?;
    } else if let Some(user) = &isolation.user {
        drop_to_user(user)?;
    }
    // Changing uid/gid clears PDEATHSIG on Linux, so arm it after dropping identity.
    install_parent_death_signal(isolation.parent_death_signal)?;
    if isolation.clear_ambient_capabilities {
        clear_process_capabilities()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn clear_process_capabilities() -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x2008_0522,
        pid: 0,
    };
    let data = [
        Data {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
        Data {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        },
    ];
    // SAFETY: capset v3 consumes a header and exactly two capability words.
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn clear_process_capabilities() -> std::io::Result<()> {
    Ok(())
}

fn apply_resource_limits(limits: ResourceLimits) -> std::io::Result<()> {
    if let Some(value) = limits.open_files {
        set_resource_limit(libc::RLIMIT_NOFILE as _, value)?;
    }
    if let Some(value) = limits.processes {
        set_resource_limit(libc::RLIMIT_NPROC as _, value)?;
    }
    if let Some(value) = limits.address_space_bytes {
        set_resource_limit(libc::RLIMIT_AS as _, value)?;
    }
    Ok(())
}

fn set_resource_limit(resource: u32, value: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value as libc::rlim_t,
        rlim_max: value as libc::rlim_t,
    };
    // SAFETY: `limit` points to initialized rlimit storage and `resource` is a
    // libc RLIMIT_* constant.
    if unsafe { libc::setrlimit(resource as _, &limit) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_no_new_privs() -> std::io::Result<()> {
    // SAFETY: prctl is called with PR_SET_NO_NEW_PRIVS and integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_no_new_privs() -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn clear_ambient_capabilities() -> std::io::Result<()> {
    // SAFETY: prctl is called with PR_CAP_AMBIENT_CLEAR_ALL and integer args.
    if unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL,
            0,
            0,
            0,
        )
    } == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn clear_ambient_capabilities() -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_parent_death_signal(signal: Option<i32>) -> std::io::Result<()> {
    let Some(signal) = signal else {
        return Ok(());
    };

    // SAFETY: prctl, getppid, and _exit are used with plain integer arguments
    // in the child after fork and before exec.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::getppid() } == 1 {
        unsafe { libc::_exit(1) };
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_parent_death_signal(_signal: Option<i32>) -> std::io::Result<()> {
    Ok(())
}

fn drop_to_user(user: &UserIds) -> std::io::Result<()> {
    // Runs between fork and exec, where only async-signal-safe calls are
    // allowed — no heap allocation. `gid_t` is `u32` on supported unixes,
    // so pass the stored ids directly.
    const _: () = assert!(size_of::<libc::gid_t>() == size_of::<u32>());
    let groups = user.supplementary_gids.as_slice();
    // SAFETY: setgroups, setgid, and setuid are called with OS-provided ids.
    if unsafe { libc::setgroups(groups.len() as _, groups.as_ptr().cast()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::setgid(user.gid as libc::gid_t) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::setuid(user.uid as libc::uid_t) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Make a descriptor survive exec at the given child descriptor number.
///
/// # Safety
/// Call only in a forked child before exec. The caller must own the source
/// descriptor and reserve the destination for this remapping.
pub unsafe fn inherit_fd(source: RawFd, destination: RawFd) -> std::io::Result<()> {
    if source == destination {
        if unsafe { libc::fcntl(source, libc::F_SETFD, 0) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
    } else {
        if unsafe { libc::dup2(source, destination) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { libc::close(source) };
    }
    Ok(())
}

/// Create a pipe, spawn a writer thread that streams `payload` into the
/// write end, and return the read end plus a join handle.
///
/// Intended for the "parent prepares bootstrap data, child reads it from
/// an inherited fd" pattern. The caller is responsible for arranging for
/// the child to inherit the returned read end (typically via stdio
/// redirection onto fd 3), keeping it alive through `spawn()`, and
/// joining the writer handle after spawn to surface write errors.
///
/// Properties:
///   - Both descriptors are close-on-exec. Only the intended child remaps
///     the reader with `inherit_fd`.
///   - The write happens off-thread, so payloads larger than the OS
///     pipe buffer (16 KiB on macOS, 64 KiB on Linux) don't deadlock
///     the caller — the child hasn't been spawned yet when this
///     returns.
pub fn create_payload_pipe(
    payload: Vec<u8>,
) -> std::io::Result<(OwnedFd, JoinHandle<std::io::Result<()>>)> {
    let (read_end, write_end) = std::io::pipe()?;

    let writer_handle = std::thread::spawn(move || -> std::io::Result<()> {
        use std::io::Write;
        let mut writer = write_end;
        writer.write_all(&payload)
        // write_end (now `writer`) drops here, closing the fd and giving the
        // child EOF once it has drained the payload.
    });

    Ok((read_end.into(), writer_handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[cfg(target_os = "linux")]
    #[test]
    fn isolated_child_exec_has_no_authority_and_enforces_limits() {
        let mut isolation = ProcessIsolation {
            resource_limits: ResourceLimits {
                open_files: Some(128),
                // A process-count limit is per real UID on Linux. The shared
                // CI runner may already have more than 64 processes for
                // `nobody`, which prevents the shell used by this test from
                // forking `cat` before it can verify the other limits.
                processes: None,
                address_space_bytes: Some(512 * 1024 * 1024),
            },
            ..Default::default()
        };
        let expected_uid = if unsafe { libc::geteuid() } == 0 {
            isolation.user = Some(UserIds {
                uid: 65534,
                gid: 65534,
                supplementary_gids: vec![],
            });
            65534
        } else {
            unsafe { libc::geteuid() }
        };
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "cat /proc/self/status; ulimit -n; ulimit -v"]);
        unsafe {
            command.pre_exec(move || install_process_isolation(&isolation));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status = String::from_utf8(output.stdout).unwrap();
        for field in [
            "CapInh:\t0000000000000000",
            "CapPrm:\t0000000000000000",
            "CapEff:\t0000000000000000",
            "CapAmb:\t0000000000000000",
            "NoNewPrivs:\t1",
        ] {
            assert!(status.contains(field), "missing {field}: {status}");
        }
        assert!(
            status.contains(&format!(
                "Uid:\t{expected_uid}\t{expected_uid}\t{expected_uid}\t{expected_uid}"
            )),
            "{status}"
        );
        assert!(status.ends_with("128\n524288\n"), "{status}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires root and TAKO_TEST_CGROUP in a private writable cgroup namespace"]
    fn service_child_joins_cgroup_before_dropping_all_authority() {
        let path = PathBuf::from(std::env::var("TAKO_TEST_CGROUP").expect("test cgroup"));
        let isolation = ProcessIsolation {
            user: Some(UserIds {
                uid: 65534,
                gid: 65534,
                supplementary_gids: vec![],
            }),
            cgroup: Some(CgroupAssignment { path: path.clone() }),
            ..Default::default()
        };
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "cat /proc/self/cgroup; cat /proc/self/status"]);
        unsafe {
            command.pre_exec(move || {
                // Reproduce the non-root service with only SETUID and SETGID.
                #[repr(C)]
                struct Header {
                    version: u32,
                    pid: i32,
                }
                #[repr(C)]
                struct Data {
                    effective: u32,
                    permitted: u32,
                    inheritable: u32,
                }
                if libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0
                    || libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setresgid(65533, 65533, 65533) != 0
                    || libc::setresuid(65533, 65533, 65533) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                let header = Header {
                    version: 0x2008_0522,
                    pid: 0,
                };
                let data = [
                    Data {
                        effective: 192,
                        permitted: 192,
                        inheritable: 0,
                    },
                    Data {
                        effective: 0,
                        permitted: 0,
                        inheritable: 0,
                    },
                ];
                if libc::syscall(libc::SYS_capset, &header, data.as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                install_process_isolation(&isolation)
            });
        }
        let output = command.output().expect("spawn isolated service child");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status = String::from_utf8(output.stdout).unwrap();
        assert!(
            status.contains(path.file_name().unwrap().to_str().unwrap()),
            "{status}"
        );
        for field in [
            "Uid:\t65534\t65534\t65534\t65534",
            "CapEff:\t0000000000000000",
            "CapPrm:\t0000000000000000",
            "CapAmb:\t0000000000000000",
            "NoNewPrivs:\t1",
        ] {
            assert!(status.contains(field), "missing {field}: {status}");
        }
    }

    #[test]
    fn payload_pipe_reader_is_close_on_exec() {
        let (read_end, writer) = create_payload_pipe(b"hello".to_vec()).expect("create pipe");
        let flags = unsafe { libc::fcntl(read_end.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);

        let mut file = std::fs::File::from(read_end);
        let mut buf = String::new();
        file.read_to_string(&mut buf).expect("read");
        assert_eq!(buf, "hello");

        writer.join().expect("writer thread").expect("write ok");
    }

    /// End-to-end regression: exec a child that reads the pipe's read
    /// end on fd 3 until EOF. If the write end leaked across exec
    /// (missing FD_CLOEXEC), the child would never see EOF because it
    /// would be holding the write end open itself. Use a payload
    /// larger than the OS pipe buffer so the writer is guaranteed to
    /// still be holding the write end at fork time — otherwise the
    /// writer might finish and drop the fd before fork, which is the
    /// safe path and wouldn't exercise CLOEXEC.
    #[test]
    fn payload_pipe_child_reads_to_eof() {
        let big = vec![b'x'; 256 * 1024];
        let (read_end, writer) = create_payload_pipe(big).expect("create pipe");
        let raw_read_fd = read_end.as_raw_fd();

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat <&3 > /dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: the child owns the inherited reader and reserves fd 3.
        unsafe {
            cmd.pre_exec(move || inherit_fd(raw_read_fd, 3));
        }

        let mut child = cmd.spawn().expect("spawn child");
        drop(read_end);

        let start = Instant::now();
        let status = loop {
            match child.try_wait().expect("wait") {
                Some(status) => break status,
                None if start.elapsed() > Duration::from_secs(5) => {
                    let _ = child.kill();
                    panic!("child hung reading fd 3 — write end leaked past exec");
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        assert!(status.success(), "child exited with {status:?}");
        writer.join().expect("writer thread").expect("write ok");
    }

    #[test]
    fn payload_pipe_does_not_deadlock_on_large_payload() {
        // Regression: a payload larger than the OS pipe buffer
        // (16 KiB on macOS, 64 KiB on Linux) used to deadlock the
        // parent because the write happened synchronously. The writer
        // thread now owns the write end so construction returns
        // immediately regardless of size.
        let big = vec![b'x'; 128 * 1024];

        let start = Instant::now();
        let (read_end, writer) =
            create_payload_pipe(big.clone()).expect("create pipe must not block");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "create_payload_pipe blocked on pipe write"
        );

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut file = std::fs::File::from(read_end);
            let mut buf = Vec::new();
            let result = file.read_to_end(&mut buf).map(|_| buf);
            let _ = tx.send(result);
        });

        let buf = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader did not complete — pipe write deadlocked")
            .expect("read pipe");
        writer.join().expect("writer thread").expect("write ok");

        assert_eq!(buf.len(), big.len());
        assert_eq!(buf, big);
    }

    #[test]
    fn process_isolation_joins_cgroup_before_exec() {
        let dir = std::env::temp_dir().join(format!(
            "tako-cgroup-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let procs = dir.join("cgroup.procs");
        std::fs::write(&procs, "").unwrap();
        let isolation = ProcessIsolation {
            resource_limits: ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            cgroup: Some(CgroupAssignment { path: dir.clone() }),
            umask: None,
            no_new_privs: false,
            clear_ambient_capabilities: false,
            ..Default::default()
        };

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat cgroup.procs; echo $$"])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || install_process_isolation(&isolation));
        }

        let output = cmd.output().expect("spawn child");
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.len(), 2, "stdout={stdout}");
        assert_eq!(lines[0].trim(), lines[1].trim());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_data_umask_preserves_group_write_at_creation() {
        use std::os::unix::fs::PermissionsExt;
        let isolation = ProcessIsolation {
            umask: Some(APP_DATA_UMASK),
            resource_limits: ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            ..Default::default()
        };
        let path = std::env::temp_dir().join(format!("tako-sidecar-mode-{}", std::process::id()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "set -eu; : > \"$1\"", "sh"]).arg(&path);
        unsafe {
            cmd.pre_exec(move || install_process_isolation(&isolation));
        }
        assert!(cmd.status().unwrap().success());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        std::fs::remove_file(path).unwrap();
        assert_eq!(mode, 0o660);
    }

    #[test]
    fn process_isolation_sets_child_umask() {
        let isolation = ProcessIsolation {
            resource_limits: ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            umask: Some(0o027),
            ..Default::default()
        };

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "umask"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || install_process_isolation(&isolation));
        }

        let output = cmd.output().expect("spawn child");
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0027");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn process_isolation_sets_no_new_privs() {
        let isolation = ProcessIsolation {
            resource_limits: ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            no_new_privs: true,
            umask: None,
            ..Default::default()
        };

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "awk '/^NoNewPrivs:/ { print $2 }' /proc/self/status"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || install_process_isolation(&isolation));
        }

        let output = cmd.output().expect("spawn child");
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
    }
}
