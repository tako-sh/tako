#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{BuildError, Result};

#[derive(Clone, Debug)]
pub(crate) struct RunUser {
    pub uid: u32,
    pub gid: u32,
    pub supplementary_gids: Vec<u32>,
    pub home: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MountSpec {
    pub source: Option<PathBuf>,
    pub target: String,
    pub read_only: bool,
    pub tmpfs: bool,
    /// Bind a single regular file (e.g. a build secret) instead of a directory.
    pub file: bool,
}

impl MountSpec {
    pub fn bind(source: PathBuf, target: String, read_only: bool) -> Self {
        Self {
            source: Some(source),
            target,
            read_only,
            tmpfs: false,
            file: false,
        }
    }

    pub fn bind_file(source: PathBuf, target: String, read_only: bool) -> Self {
        Self {
            source: Some(source),
            target,
            read_only,
            tmpfs: false,
            file: true,
        }
    }

    pub fn tmpfs(target: String) -> Self {
        Self {
            source: None,
            target,
            read_only: false,
            tmpfs: true,
            file: false,
        }
    }
}

pub struct PreparedRoot {
    pub created: Vec<PathBuf>,
    mounts: Vec<PreparedMount>,
}

struct PreparedMount {
    source: Option<PathBuf>,
    target_path: PathBuf,
    tmpfs: bool,
    read_only: bool,
    recursive: bool,
}

pub fn prepare_root_fs(root: &Path, mounts: &[MountSpec], offline: bool) -> Result<PreparedRoot> {
    let mut created = Vec::new();
    for name in ["proc", "dev", "etc"] {
        let path = root.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(BuildError::new(format!(
                        "invalid image mount point: /{name}"
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&path)?;
                created.push(path);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let hosts = root.join("etc/hosts");
    if !exists_no_follow(&hosts)? {
        std::fs::write(&hosts, b"127.0.0.1 localhost\n::1 localhost\n")?;
        created.push(hosts);
    }
    let resolv = root.join("etc/resolv.conf");
    if !offline && !exists_no_follow(&resolv)? {
        if let Ok(bytes) = std::fs::read("/etc/resolv.conf") {
            std::fs::write(&resolv, bytes)?;
            created.push(resolv);
        }
    }
    let mut prepared_mounts = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let normalized = normalize_image_path(&mount.target)?;
        let relative = normalized.strip_prefix('/').unwrap_or(&normalized);
        let target_path = root.join(relative);
        if mount.file {
            if relative.is_empty() {
                return Err(BuildError::new("file mount requires a target path"));
            }
            let (parent, leaf) = match relative.rsplit_once('/') {
                Some((parent, leaf)) => (parent, leaf),
                None => ("", relative),
            };
            if leaf.is_empty() || leaf == "." || leaf == ".." {
                return Err(BuildError::new(format!(
                    "invalid file mount target /{relative}"
                )));
            }
            create_mount_target(root, parent, &mut created)?;
            match std::fs::symlink_metadata(&target_path) {
                Ok(meta) => {
                    if meta.is_dir() || meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(BuildError::new(format!(
                            "file mount target /{relative} is not a regular file"
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target_path)?;
                    created.push(target_path.clone());
                }
                Err(e) => return Err(e.into()),
            }
            let meta =
                std::fs::symlink_metadata(mount.source.as_ref().expect("source")).map_err(|e| {
                    BuildError::new(format!(
                        "mount source {} for {}: {e}",
                        mount.source.as_ref().unwrap().display(),
                        mount.target
                    ))
                })?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(BuildError::new(format!(
                    "file mount source {} for {} is not a regular file",
                    mount.source.as_ref().unwrap().display(),
                    mount.target
                )));
            }
        } else {
            create_mount_target(root, relative, &mut created)?;
            if let Some(source) = &mount.source {
                let meta = std::fs::symlink_metadata(source).map_err(|e| {
                    BuildError::new(format!(
                        "mount source {} for {}: {e}",
                        source.display(),
                        mount.target
                    ))
                })?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(BuildError::new(format!(
                        "mount source {} for {} is not a directory",
                        source.display(),
                        mount.target
                    )));
                }
            }
        }
        prepared_mounts.push(PreparedMount {
            source: mount.source.clone(),
            target_path,
            tmpfs: mount.tmpfs,
            read_only: mount.read_only,
            recursive: !mount.file,
        });
    }
    Ok(PreparedRoot {
        created,
        mounts: prepared_mounts,
    })
}

pub fn cleanup_prepared_root(prepared: PreparedRoot) {
    // Remove only paths this preparation created, deepest last-created first.
    for path in prepared.created.into_iter().rev() {
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.is_dir() {
                let _ = std::fs::remove_dir(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn exists_no_follow(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(BuildError::new(format!(
                    "invalid image file at {}",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn create_mount_target(root: &Path, relative: &str, created: &mut Vec<PathBuf>) -> Result<()> {
    if relative.is_empty() {
        return Ok(());
    }
    let mut current = root.to_path_buf();
    let mut created_here = Vec::new();
    for part in relative.split('/') {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(BuildError::new(format!(
                        "mount target /{relative} traverses non-directory /{}",
                        current.strip_prefix(root).unwrap_or(&current).display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)?;
                created_here.push(current.clone());
            }
            Err(e) => return Err(e.into()),
        }
    }
    created.extend(created_here);
    Ok(())
}

pub fn normalize_image_path(path: &str) -> Result<String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(BuildError::new(format!(
            "image path must be absolute: '{path}'"
        )));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

pub fn join_image_path(base: &str, extra: &str) -> Result<String> {
    let base = normalize_image_path(base)?;
    let joined = if extra.starts_with('/') {
        extra.to_string()
    } else if base == "/" {
        format!("/{extra}")
    } else {
        format!("{base}/{extra}")
    };
    normalize_image_path(&joined)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_op_in_unsafe_fn)]
mod imp {
    use std::ffi::{CStr, CString};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{MountSpec, PreparedRoot, prepare_root_fs};
    use crate::{BuildError, Result};

    pub fn id_capacity() -> (u64, u64) {
        (
            mapped_ids("/proc/self/uid_map"),
            mapped_ids("/proc/self/gid_map"),
        )
    }

    fn mapped_ids(path: &str) -> u64 {
        let Ok(text) = std::fs::read_to_string(path) else {
            return 1;
        };
        let mut count = 0u64;
        for row in text.lines() {
            let cols: Vec<&str> = row.split_whitespace().collect();
            if cols.len() != 3 {
                break;
            }
            let (Ok(start), Ok(len)) = (cols[0].parse::<u64>(), cols[2].parse::<u64>()) else {
                break;
            };
            if start != count {
                break;
            }
            count = count.saturating_add(len);
            if count >= 65536 {
                return 65536;
            }
        }
        if count == 0 { 1 } else { count }
    }

    pub(super) struct RunCgroup {
        pub(super) path: std::path::PathBuf,
    }

    impl Drop for RunCgroup {
        fn drop(&mut self) {
            let _ = std::fs::write(self.path.join("cgroup.kill"), "1");
            let _ = std::fs::remove_dir(&self.path);
        }
    }

    fn host_memory_limit() -> u64 {
        let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
            return 0;
        };
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("MemTotal:") else {
                continue;
            };
            let kb = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let bytes = kb.saturating_mul(1024);
            return bytes.saturating_mul(3) / 4;
        }
        0
    }

    fn create_run_cgroup() -> Option<RunCgroup> {
        create_run_cgroup_with(host_memory_limit(), 4096, None)
    }

    pub(super) fn create_run_cgroup_with(
        memory: u64,
        pids: u64,
        cpus: Option<f64>,
    ) -> Option<RunCgroup> {
        if memory == 0 && pids == 0 && cpus.is_none() {
            return None;
        }
        let mut bases = vec![std::path::PathBuf::from("/sys/fs/cgroup")];
        if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup") {
            for line in groups.lines() {
                if let Some(relative) = line.strip_prefix("0::") {
                    let relative = relative.trim().trim_start_matches('/');
                    if !relative.is_empty() {
                        let path = std::path::PathBuf::from("/sys/fs/cgroup").join(relative);
                        if path.is_dir() && !bases.contains(&path) {
                            bases.push(path);
                        }
                    }
                }
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let name = format!("tako-builder-{}-{nonce}", std::process::id());
        for base in bases {
            let path = base.join(&name);
            if std::fs::create_dir(&path).is_err() {
                continue;
            }
            let mut applied = false;
            let mut ok = true;
            if memory > 0 {
                let target = path.join("memory.max");
                if target.exists() {
                    match std::fs::write(&target, memory.to_string()) {
                        Ok(()) => applied = true,
                        Err(_) => ok = false,
                    }
                }
            }
            if ok && pids > 0 {
                let target = path.join("pids.max");
                if target.exists() {
                    match std::fs::write(&target, pids.to_string()) {
                        Ok(()) => applied = true,
                        Err(_) => ok = false,
                    }
                }
            }
            if ok && let Some(cpus) = cpus {
                let target = path.join("cpu.max");
                if target.exists() {
                    let quota = (cpus * 100_000.0).round().clamp(1.0, 1_000_000_000.0) as u64;
                    match std::fs::write(&target, format!("{quota} 100000")) {
                        Ok(()) => applied = true,
                        Err(_) => ok = false,
                    }
                }
            }
            if ok && applied {
                let _ = std::fs::write(path.join("memory.oom.group"), "1");
                return Some(RunCgroup { path });
            }
            let _ = std::fs::remove_dir(&path);
        }
        None
    }

    fn attach_run_cgroup(cgroup: &Option<RunCgroup>, pid: i32) {
        if let Some(cgroup) = cgroup {
            let _ = std::fs::write(cgroup.path.join("cgroup.procs"), pid.to_string());
        }
    }

    struct ExecMount {
        source: Option<CString>,
        target: CString,
        tmpfs: bool,
        read_only: bool,
        recursive: bool,
    }

    pub(crate) fn run_isolated_as(
        root: &Path,
        cwd: &str,
        argv: &[String],
        env: &[String],
        offline: bool,
        mounts: &[MountSpec],
        user: Option<super::RunUser>,
        capture_path: Option<&Path>,
        timeout: Option<Duration>,
    ) -> Result<()> {
        if argv.is_empty() || argv[0].is_empty() {
            return Err(BuildError::new("RUN has no command"));
        }
        if argv.iter().any(|a| a.contains('\0')) || env.iter().any(|e| e.contains('\0')) {
            return Err(BuildError::new("RUN argument contains a NUL byte"));
        }
        let prepared = prepare_root_fs(root, mounts, offline)?;
        let capture = match capture_path {
            Some(path) => Some(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(path)?,
            ),
            None => None,
        };
        let capture_fd = capture.as_ref().map(|file| file.as_raw_fd()).unwrap_or(-1);
        let result = run_inner(
            root, cwd, argv, env, offline, user, capture_fd, timeout, &prepared,
        );
        super::cleanup_prepared_root(prepared);
        result
    }

    fn run_inner(
        root: &Path,
        cwd: &str,
        argv: &[String],
        env: &[String],
        offline: bool,
        user: Option<super::RunUser>,
        capture_fd: i32,
        timeout: Option<Duration>,
        prepared: &PreparedRoot,
    ) -> Result<()> {
        let started = Instant::now();
        let root = std::fs::canonicalize(root)?;
        let root_c = CString::new(root.as_os_str().as_bytes())
            .map_err(|_| BuildError::new("stage root contains NUL"))?;
        let cwd_c =
            CString::new(cwd).map_err(|_| BuildError::new("working directory contains NUL"))?;
        let argv_c: Vec<CString> = argv
            .iter()
            .map(|a| CString::new(a.as_str()).map_err(|_| BuildError::new("argv contains NUL")))
            .collect::<Result<_>>()?;
        let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let env_c: Vec<CString> = env
            .iter()
            .map(|e| CString::new(e.as_str()).map_err(|_| BuildError::new("env contains NUL")))
            .collect::<Result<_>>()?;
        let mut env_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());

        // Resolve the executable candidates inside the image using PATH from
        // the build environment. execve is called directly in the child.
        let path_env = env
            .iter()
            .find_map(|e| e.strip_prefix("PATH="))
            .unwrap_or("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        let mut executable_candidates: Vec<CString> = Vec::new();
        if argv[0].contains('/') {
            executable_candidates.push(
                CString::new(argv[0].as_str()).map_err(|_| BuildError::new("argv contains NUL"))?,
            );
        } else {
            for dir in path_env.split(':') {
                let dir = if dir.is_empty() { "." } else { dir };
                let candidate = if dir.ends_with('/') {
                    format!("{dir}{}", argv[0])
                } else {
                    format!("{dir}/{}", argv[0])
                };
                if let Ok(c) = CString::new(candidate) {
                    executable_candidates.push(c);
                }
            }
        }
        let executable_ptrs: Vec<*const libc::c_char> =
            executable_candidates.iter().map(|s| s.as_ptr()).collect();

        let mut mount_specs: Vec<ExecMount> = Vec::with_capacity(prepared.mounts.len());
        for mount in &prepared.mounts {
            let source = match &mount.source {
                Some(path) => Some(
                    CString::new(path.as_os_str().as_bytes())
                        .map_err(|_| BuildError::new("mount source contains NUL"))?,
                ),
                None => None,
            };
            let target = CString::new(mount.target_path.as_os_str().as_bytes())
                .map_err(|_| BuildError::new("mount target contains NUL"))?;
            mount_specs.push(ExecMount {
                source,
                target,
                tmpfs: mount.tmpfs,
                read_only: mount.read_only,
                recursive: mount.recursive,
            });
        }

        let user_ids = user.as_ref().map(|user| (user.uid, user.gid));
        let supplementary: Vec<libc::gid_t> = user
            .as_ref()
            .map(|user| {
                user.supplementary_gids
                    .iter()
                    .map(|&gid| gid as libc::gid_t)
                    .collect()
            })
            .unwrap_or_default();
        let supplementary_ptr = supplementary.as_ptr();
        let supplementary_len = supplementary.len();

        let dev_names: Vec<CString> = ["null", "zero", "random", "urandom", "full"]
            .iter()
            .map(|name| CString::new(format!("/dev/{name}")).expect("static device path"))
            .collect();

        // Two full-duplex socketpairs: a sync channel for user namespace
        // mapping, and a status pipe that carries setup errno codes before
        // exec closes it.
        let mut sync_fds = [0i32; 2];
        let mut status_fds = [0i32; 2];
        let sync_ok = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sync_fds.as_mut_ptr(),
            )
        } == 0;
        if !sync_ok {
            return Err(BuildError::new(format!(
                "create RUN sync socket: {}",
                std::io::Error::last_os_error()
            )));
        }
        if unsafe { libc::pipe2(status_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(sync_fds[0]);
                libc::close(sync_fds[1]);
            }
            return Err(BuildError::new(format!("create RUN status pipe: {err}")));
        }

        let root_ptr = root_c.as_ptr();
        let cwd_ptr = cwd_c.as_ptr();
        let argv_ptr = argv_ptrs.as_ptr();
        let env_ptr = env_ptrs.as_ptr();
        let exec_ptrs = executable_ptrs.as_ptr();
        let exec_len = executable_ptrs.len();
        let mounts_ptr = mount_specs.as_ptr();
        let mounts_len = mount_specs.len();
        let devices_ptr = dev_names.as_ptr();
        let devices_len = dev_names.len();

        let cgroup = create_run_cgroup();
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(sync_fds[0]);
                libc::close(sync_fds[1]);
                libc::close(status_fds[0]);
                libc::close(status_fds[1]);
            }
            return Err(BuildError::new(format!("fork RUN: {err}")));
        }

        if pid == 0 {
            // Child: only raw syscalls and preallocated C pointers are used.
            unsafe {
                libc::close(sync_fds[0]);
                libc::close(status_fds[0]);
                let code = child_stage1(
                    sync_fds[1],
                    status_fds[1],
                    root_ptr,
                    cwd_ptr,
                    argv_ptr,
                    env_ptr,
                    exec_ptrs,
                    exec_len,
                    mounts_ptr,
                    mounts_len,
                    devices_ptr,
                    devices_len,
                    offline,
                    user_ids,
                    supplementary_ptr,
                    supplementary_len,
                    capture_fd,
                );
                libc::_exit(code);
            }
        }
        unsafe {
            libc::close(sync_fds[1]);
            libc::close(status_fds[1]);
        }
        attach_run_cgroup(&cgroup, pid);
        let parent_uid = unsafe { libc::getuid() };
        let parent_gid = unsafe { libc::getgid() };
        let (uids, gids) = id_capacity();
        let map_result =
            configure_user_namespace(pid, sync_fds[0], parent_uid, parent_gid, uids, gids);
        unsafe {
            libc::close(sync_fds[0]);
        }
        if let Err(error) = map_result {
            // Closing the sync pipe tells the child to abort. Reap it below.
            let mut status = 0i32;
            loop {
                let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
                if waited >= 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    break;
                }
            }
            return Err(error);
        }
        let mut status_bytes = [0u8; 16];
        let mut length = 0usize;
        loop {
            let n = unsafe {
                libc::read(
                    status_fds[0],
                    status_bytes[length..].as_mut_ptr().cast(),
                    status_bytes.len() - length,
                )
            };
            if n > 0 {
                length += n as usize;
                if length == status_bytes.len() {
                    break;
                }
            } else if n == 0 {
                break;
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            } else {
                break;
            }
        }
        unsafe {
            libc::close(status_fds[0]);
        }
        let mut status = 0i32;
        let mut wait_failed = false;
        let min_free_bytes = crate::store::min_free_bytes();
        let mut last_disk_check = Instant::now();
        loop {
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if waited == pid {
                break;
            }
            if waited < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                wait_failed = true;
                break;
            }
            if let Some(limit) = timeout
                && started.elapsed() >= limit
            {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                loop {
                    let reaped = unsafe { libc::waitpid(pid, &mut status, 0) };
                    if reaped >= 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
                return Err(BuildError::new(format!(
                    "RUN timed out after {}s",
                    limit.as_secs()
                )));
            }
            if min_free_bytes > 0 && last_disk_check.elapsed() >= Duration::from_millis(250) {
                last_disk_check = Instant::now();
                if let Some(free) = crate::store::free_disk_bytes(&root)
                    && free < min_free_bytes
                {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    loop {
                        let reaped = unsafe { libc::waitpid(pid, &mut status, 0) };
                        if reaped >= 0
                            || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                        {
                            break;
                        }
                    }
                    return Err(BuildError::new(format!(
                        "RUN stopped: disk free space is {free} bytes, below required {min_free_bytes} bytes"
                    )));
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if wait_failed {
            return Err(BuildError::new("RUN wait failed"));
        }
        if length >= 5 {
            let stage = status_bytes[0];
            let errno = i32::from_ne_bytes([
                status_bytes[4],
                status_bytes[5],
                status_bytes[6],
                status_bytes[7],
            ]);
            let label = match stage {
                1 => "user namespace",
                2 => "namespace",
                3 => "fork",
                4 => "mount root filesystem",
                5 => "execute command",
                6 => "switch RUN user",
                7 => "install seccomp filter",
                _ => "setup",
            };
            return Err(BuildError::new(format!(
                "RUN {label} failed: {} (errno {errno})",
                std::io::Error::from_raw_os_error(errno)
            )));
        }
        if libc::WIFEXITED(status) {
            let code = libc::WEXITSTATUS(status);
            if code != 0 {
                return Err(BuildError::new(format!("RUN exited with status {code}")));
            }
            return Ok(());
        }
        if libc::WIFSIGNALED(status) {
            let signal = libc::WTERMSIG(status);
            return Err(BuildError::new(format!(
                "RUN was killed by signal {signal}"
            )));
        }
        Err(BuildError::new("RUN ended without an exit status"))
    }

    fn configure_user_namespace(
        pid: i32,
        sync_read: i32,
        uid: u32,
        gid: u32,
        uids: u64,
        gids: u64,
    ) -> Result<()> {
        // Wait for the child to create its user namespace.
        let mut byte = [0u8; 1];
        let n = unsafe { libc::read(sync_read, byte.as_mut_ptr().cast(), 1) };
        if n != 1 {
            return Err(BuildError::new(
                "RUN user namespace setup failed: child exited early",
            ));
        }
        let uid_map = if uids > 1 {
            format!("0 {uid} 1\n1 1 {}\n", uids - 1)
        } else {
            format!("0 {uid} 1\n")
        };
        std::fs::write(format!("/proc/{pid}/uid_map"), uid_map)
            .map_err(|e| BuildError::new(format!("write uid_map: {e}")))?;
        let gid_map = if gids > 1 {
            format!("0 {gid} 1\n1 1 {}\n", gids - 1)
        } else {
            format!("0 {gid} 1\n")
        };
        // With CAP_SETGID in the parent namespace we can keep setgroups
        // enabled, which package managers such as apt need when dropping
        // privileges. Unprivileged callers must deny setgroups before the
        // kernel accepts their gid_map.
        if let Err(first) = std::fs::write(format!("/proc/{pid}/gid_map"), &gid_map) {
            std::fs::write(format!("/proc/{pid}/setgroups"), "deny\n")
                .map_err(|e| BuildError::new(format!("write setgroups: {e}")))?;
            std::fs::write(format!("/proc/{pid}/gid_map"), gid_map).map_err(|e| {
                BuildError::new(format!("write gid_map: {e} (initial attempt: {first})"))
            })?;
        }
        let n = unsafe { libc::write(sync_read, b"g".as_ptr().cast(), 1) };
        if n != 1 {
            return Err(BuildError::new("RUN user namespace synchronization failed"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn child_stage1(
        sync_write: i32,
        status_write: i32,
        root: *const libc::c_char,
        cwd: *const libc::c_char,
        argv: *const *const libc::c_char,
        env: *const *const libc::c_char,
        executables: *const *const libc::c_char,
        executables_len: usize,
        mounts: *const ExecMount,
        mounts_len: usize,
        devices: *const CString,
        devices_len: usize,
        offline: bool,
        user: Option<(u32, u32)>,
        supplementary_gids: *const libc::gid_t,
        supplementary_len: usize,
        capture_fd: i32,
    ) -> i32 {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::unshare(libc::CLONE_NEWUSER) != 0 {
            return child_fail(status_write, 1, errno());
        }
        if write_byte(sync_write, b'r') != 0 {
            return 126;
        }
        if read_byte(sync_write) != 0 {
            return 126;
        }
        libc::close(sync_write);

        let mut flags =
            libc::CLONE_NEWNS | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS | libc::CLONE_NEWPID;
        if offline {
            flags |= libc::CLONE_NEWNET;
        }
        if libc::unshare(flags) != 0 {
            return child_fail(status_write, 2, errno());
        }
        let pid = libc::fork();
        if pid < 0 {
            return child_fail(status_write, 3, errno());
        }
        if pid > 0 {
            libc::close(status_write);
            let mut status = 0i32;
            loop {
                let waited = libc::waitpid(pid, &mut status, 0);
                if waited >= 0 {
                    break;
                }
                if errno() != libc::EINTR {
                    libc::_exit(125);
                }
            }
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                125
            };
            libc::_exit(code);
        }
        // Grandchild is PID 1 in the new PID namespace. Close the status
        // writer here is not possible because the grandchild reports failures.
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if let Err(errno) = enter_root(root, cwd, mounts, mounts_len, devices, devices_len, offline)
        {
            return child_fail(status_write, errno.0, errno.1);
        }
        if capture_fd >= 0 {
            libc::dup2(capture_fd, 1);
            libc::dup2(capture_fd, 2);
            if capture_fd > 2 {
                libc::close(capture_fd);
            }
        }
        if let Some((uid, gid)) = user {
            let groups = if supplementary_len == 0 {
                std::ptr::null()
            } else {
                supplementary_gids
            };
            if libc::setgroups(supplementary_len, groups) != 0 {
                return child_fail(status_write, 6, errno());
            }
            if libc::setgid(gid) != 0 {
                return child_fail(status_write, 6, errno());
            }
            if uid != 0 && libc::setuid(uid) != 0 {
                return child_fail(status_write, 6, errno());
            }
        }
        let seccomp = install_seccomp();
        if seccomp != 0 {
            return child_fail(status_write, 7, seccomp);
        }
        for i in 0..executables_len {
            let candidate = *executables.add(i);
            libc::execve(candidate, argv, env);
        }
        let last = errno();
        child_fail(status_write, 5, if last == 0 { libc::ENOENT } else { last })
    }

    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;

    // Build steps inside a user namespace still share the host kernel. Block
    // privileged/global syscalls that no normal build needs; failures are EPERM
    // rather than terminating the command.
    const BLOCKED_SYSCALLS: &[u32] = &[
        libc::SYS_bpf as u32,
        libc::SYS_keyctl as u32,
        libc::SYS_add_key as u32,
        libc::SYS_request_key as u32,
        libc::SYS_perf_event_open as u32,
        libc::SYS_kexec_load as u32,
        libc::SYS_reboot as u32,
        libc::SYS_swapon as u32,
        libc::SYS_swapoff as u32,
        libc::SYS_acct as u32,
        libc::SYS_settimeofday as u32,
        libc::SYS_clock_settime as u32,
        libc::SYS_adjtimex as u32,
        libc::SYS_init_module as u32,
        libc::SYS_finit_module as u32,
        libc::SYS_delete_module as u32,
        libc::SYS_userfaultfd as u32,
        libc::SYS_ptrace as u32,
        libc::SYS_process_vm_readv as u32,
        libc::SYS_process_vm_writev as u32,
        libc::SYS_open_by_handle_at as u32,
        libc::SYS_name_to_handle_at as u32,
    ];

    pub(super) unsafe fn install_seccomp() -> i32 {
        #[cfg(target_arch = "x86_64")]
        const NATIVE_ARCH: u32 = 0xC000_003E;
        #[cfg(target_arch = "aarch64")]
        const NATIVE_ARCH: u32 = 0xC000_00B7;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return 0;

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            use std::mem::size_of;
            let insn = |code: u16, jt: u8, jf: u8, k: u32| libc::sock_filter { code, jt, jf, k };
            let x32 = cfg!(target_arch = "x86_64");
            let compare_start = 4 + usize::from(x32);
            let blocked_count = BLOCKED_SYSCALLS.len();
            let allow_index = compare_start + blocked_count;
            let errno_index = allow_index + 1;
            let total = errno_index + 1;
            let mut filter = [libc::sock_filter {
                code: 0,
                jt: 0,
                jf: 0,
                k: 0,
            }; 64];
            if total > filter.len() {
                return libc::E2BIG;
            }
            let mut at = 0usize;
            filter[at] = insn((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0, 4);
            at += 1;
            filter[at] = insn(
                (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                1,
                0,
                NATIVE_ARCH,
            );
            at += 1;
            filter[at] = insn(
                (libc::BPF_RET | libc::BPF_K) as u16,
                0,
                0,
                SECCOMP_RET_ERRNO | (libc::EPERM as u32),
            );
            at += 1;
            filter[at] = insn((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0, 0);
            at += 1;
            if x32 {
                let jump = (errno_index - at - 1) as u8;
                filter[at] = insn(
                    (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16,
                    jump,
                    0,
                    X32_SYSCALL_BIT,
                );
                at += 1;
            }
            for &nr in BLOCKED_SYSCALLS {
                let jump = (errno_index - at - 1) as u8;
                filter[at] = insn(
                    (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                    jump,
                    0,
                    nr,
                );
                at += 1;
            }
            if at != allow_index {
                return libc::EINVAL;
            }
            filter[at] = insn(
                (libc::BPF_RET | libc::BPF_K) as u16,
                0,
                0,
                SECCOMP_RET_ALLOW,
            );
            at += 1;
            filter[at] = insn(
                (libc::BPF_RET | libc::BPF_K) as u16,
                0,
                0,
                SECCOMP_RET_ERRNO | (libc::EPERM as u32),
            );
            at += 1;
            if at != total {
                return libc::EINVAL;
            }
            let program = libc::sock_fprog {
                len: total as u16,
                filter: filter.as_mut_ptr(),
            };
            let _ = size_of::<libc::sock_fprog>();
            if libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &program as *const libc::sock_fprog,
            ) != 0
            {
                return errno();
            }
            0
        }
    }
    struct ChildError(u8, i32);

    #[allow(clippy::too_many_arguments)]
    unsafe fn enter_root(
        root: *const libc::c_char,
        cwd: *const libc::c_char,
        mounts: *const ExecMount,
        mounts_len: usize,
        devices: *const CString,
        devices_len: usize,
        offline: bool,
    ) -> std::result::Result<(), ChildError> {
        let empty = b"\0".as_ptr().cast::<libc::c_char>();
        let null_data = std::ptr::null::<libc::c_void>();
        if libc::mount(
            empty,
            c"/".as_ptr(),
            empty,
            libc::MS_REC | libc::MS_PRIVATE,
            null_data,
        ) != 0
        {
            return Err(ChildError(4, errno()));
        }
        if offline {
            bring_up_loopback()?;
        }
        let hostname = b"localhost\0";
        if libc::sethostname(hostname.as_ptr().cast(), 9) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::mount(root, root, empty, libc::MS_BIND, null_data) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::chdir(root) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::mount(
            c"proc".as_ptr(),
            c"proc".as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            null_data,
        ) != 0
        {
            return Err(ChildError(4, errno()));
        }
        if libc::mount(
            c"tmpfs".as_ptr(),
            c"dev".as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID,
            c"mode=755,size=16m".as_ptr().cast(),
        ) != 0
        {
            return Err(ChildError(4, errno()));
        }
        if libc::mkdir(c"dev/shm".as_ptr(), 0o1777) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::chmod(c"dev/shm".as_ptr(), 0o1777) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::mount(
            c"tmpfs".as_ptr(),
            c"dev/shm".as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            c"mode=1777,size=64m".as_ptr().cast(),
        ) != 0
        {
            return Err(ChildError(4, errno()));
        }
        for i in 0..devices_len {
            let source = (*devices.add(i)).as_ptr();
            let name = source.add(5); // skip "/dev/"
            let name_bytes = CStr::from_ptr(name).to_bytes();
            let mut target = [0u8; 64];
            target[0] = b'd';
            target[1] = b'e';
            target[2] = b'v';
            target[3] = b'/';
            let mut k = 0usize;
            while k < name_bytes.len() && k + 4 < target.len() {
                target[4 + k] = name_bytes[k];
                k += 1;
            }
            target[4 + k] = 0;
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
            let fd = libc::openat(libc::AT_FDCWD, target.as_ptr().cast(), flags, 0o600);
            if fd < 0 {
                return Err(ChildError(4, errno()));
            }
            libc::close(fd);
            if libc::mount(
                source,
                target.as_ptr().cast(),
                empty,
                libc::MS_BIND,
                null_data,
            ) != 0
            {
                return Err(ChildError(4, errno()));
            }
        }
        libc::symlink(c"/proc/self/fd".as_ptr(), c"dev/fd".as_ptr());
        libc::symlink(c"/proc/self/fd/0".as_ptr(), c"dev/stdin".as_ptr());
        libc::symlink(c"/proc/self/fd/1".as_ptr(), c"dev/stdout".as_ptr());
        libc::symlink(c"/proc/self/fd/2".as_ptr(), c"dev/stderr".as_ptr());

        for i in 0..mounts_len {
            let mount = &*mounts.add(i);
            if mount.tmpfs {
                if libc::mount(
                    c"tmpfs".as_ptr(),
                    mount.target.as_ptr(),
                    c"tmpfs".as_ptr(),
                    libc::MS_NOSUID | libc::MS_NODEV,
                    null_data,
                ) != 0
                {
                    return Err(ChildError(4, errno()));
                }
            } else if let Some(source) = &mount.source {
                let mut bind_flags = libc::MS_BIND;
                if mount.recursive {
                    bind_flags |= libc::MS_REC;
                }
                if libc::mount(
                    source.as_ptr(),
                    mount.target.as_ptr(),
                    empty,
                    bind_flags,
                    null_data,
                ) != 0
                {
                    return Err(ChildError(4, errno()));
                }
                if mount.read_only {
                    if libc::mount(
                        empty,
                        mount.target.as_ptr(),
                        empty,
                        libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                        null_data,
                    ) != 0
                    {
                        return Err(ChildError(4, errno()));
                    }
                }
            }
        }
        let dot = c".".as_ptr();
        if libc::syscall(libc::SYS_pivot_root, dot, dot) != 0 {
            return Err(ChildError(4, errno()));
        }
        libc::umount2(dot, libc::MNT_DETACH);
        if libc::chdir(c"/".as_ptr()) != 0 {
            return Err(ChildError(4, errno()));
        }
        if libc::chdir(cwd) != 0 {
            return Err(ChildError(4, errno()));
        }
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null >= 0 {
            libc::dup2(null, 0);
            if null != 0 {
                libc::close(null);
            }
        }
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        Ok(())
    }

    unsafe fn bring_up_loopback() -> std::result::Result<(), ChildError> {
        #[repr(C)]
        struct IfReq {
            name: [u8; 16],
            flags: u16,
            pad: [u8; 22],
        }
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(ChildError(4, errno()));
        }
        let mut req = IfReq {
            name: [0; 16],
            flags: 0,
            pad: [0; 22],
        };
        req.name[0] = b'l';
        req.name[1] = b'o';
        let result = (|| {
            if libc::ioctl(fd, 0x8913, &mut req) != 0 {
                return Err(ChildError(4, errno()));
            }
            req.flags |= 1;
            if libc::ioctl(fd, 0x8914, &req) != 0 {
                return Err(ChildError(4, errno()));
            }
            Ok(())
        })();
        libc::close(fd);
        result
    }

    unsafe fn errno() -> i32 {
        *libc::__errno_location()
    }

    unsafe fn write_byte(fd: i32, byte: u8) -> i32 {
        if libc::write(fd, (&byte as *const u8).cast(), 1) == 1 {
            0
        } else {
            -1
        }
    }

    unsafe fn read_byte(fd: i32) -> i32 {
        let mut byte = [0u8; 1];
        loop {
            let n = libc::read(fd, byte.as_mut_ptr().cast(), 1);
            if n == 1 {
                return 0;
            }
            if n < 0 && errno() == libc::EINTR {
                continue;
            }
            return -1;
        }
    }

    unsafe fn child_fail(status_write: i32, stage: u8, errno: i32) -> i32 {
        let mut buf = [0u8; 8];
        buf[0] = stage;
        let bytes = errno.to_ne_bytes();
        buf[4] = bytes[0];
        buf[5] = bytes[1];
        buf[6] = bytes[2];
        buf[7] = bytes[3];
        libc::write(status_write, buf.as_ptr().cast(), buf.len());
        126
    }
}

#[cfg(target_os = "linux")]
pub(crate) use imp::run_isolated_as;

#[allow(dead_code)]
pub fn run_isolated(
    root: &Path,
    cwd: &str,
    argv: &[String],
    env: &[String],
    offline: bool,
    mounts: &[MountSpec],
    user: Option<(u32, u32)>,
    capture_path: Option<&Path>,
    timeout: Option<Duration>,
) -> Result<()> {
    run_isolated_as(
        root,
        cwd,
        argv,
        env,
        offline,
        mounts,
        user.map(|(uid, gid)| RunUser {
            uid,
            gid,
            supplementary_gids: Vec::new(),
            home: None,
        }),
        capture_path,
        timeout,
    )
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn run_isolated_as(
    _root: &Path,
    _cwd: &str,
    _argv: &[String],
    _env: &[String],
    _offline: bool,
    _mounts: &[MountSpec],
    _user: Option<RunUser>,
    _capture_path: Option<&Path>,
    _timeout: Option<Duration>,
) -> Result<()> {
    Err(BuildError::new(
        "RUN steps require a Linux host with user namespaces; this platform cannot execute Linux binaries natively",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_joins_image_paths() {
        assert_eq!(normalize_image_path("/a//b/../c").unwrap(), "/a/c");
        assert_eq!(join_image_path("/app", "src").unwrap(), "/app/src");
        assert_eq!(join_image_path("/app", "/abs").unwrap(), "/abs");
        assert_eq!(join_image_path("/", "x").unwrap(), "/x");
        assert!(normalize_image_path("relative").is_err());
    }

    #[test]
    fn prepares_and_cleans_runtime_mount_points() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/hosts"), b"keep").unwrap();
        let cache = dir.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let prepared = prepare_root_fs(
            &root,
            &[MountSpec::bind(
                cache,
                "/root/.cache/go-build".into(),
                false,
            )],
            false,
        )
        .unwrap();
        assert!(root.join("proc").is_dir());
        assert!(root.join("dev").is_dir());
        assert!(root.join("root/.cache/go-build").is_dir());
        assert_eq!(std::fs::read(root.join("etc/hosts")).unwrap(), b"keep");
        cleanup_prepared_root(prepared);
        assert!(!root.exists() || !root.join("proc").exists());
        assert!(!root.join("root/.cache/go-build").exists());
        assert!(root.join("etc/hosts").is_file());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn seccomp_filter_installs_and_keeps_normal_syscalls_working() {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    libc::_exit(10);
                }
                if imp::install_seccomp() != 0 {
                    libc::_exit(11);
                }
                if libc::syscall(libc::SYS_getpid) <= 0 {
                    libc::_exit(12);
                }
                let result = libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0);
                let err = *libc::__errno_location();
                libc::_exit(if result == -1 && err == libc::EPERM {
                    0
                } else {
                    13
                });
            }
        }
        let mut status = 0i32;
        loop {
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited >= 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                panic!("waitpid failed: {}", std::io::Error::last_os_error());
            }
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "seccomp check exited with status {}",
            if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                -1
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn applies_cgroup_v2_limits_when_the_host_cgroup_is_writable() {
        let Ok(subtree) = std::fs::read_to_string("/sys/fs/cgroup/cgroup.subtree_control") else {
            return;
        };
        if !subtree.contains("memory") || !subtree.contains("pids") {
            return;
        }
        if std::fs::OpenOptions::new()
            .write(true)
            .open("/sys/fs/cgroup/cgroup.subtree_control")
            .is_err()
        {
            return;
        }
        let cgroup = imp::create_run_cgroup_with(64 * 1024 * 1024, 123, Some(1.5))
            .expect("root cgroup subtree is writable but creating a builder cgroup failed");
        assert_eq!(
            std::fs::read_to_string(cgroup.path.join("memory.max"))
                .unwrap()
                .trim(),
            "67108864"
        );
        assert_eq!(
            std::fs::read_to_string(cgroup.path.join("pids.max"))
                .unwrap()
                .trim(),
            "123"
        );
        assert_eq!(
            std::fs::read_to_string(cgroup.path.join("cpu.max"))
                .unwrap()
                .trim(),
            "150000 100000"
        );
        let path = cgroup.path.clone();
        drop(cgroup);
        assert!(!path.exists());
    }
}
