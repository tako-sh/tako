//! Namespace entry for the rootless runtime.
//!
//! The runtime used to shell out to util-linux `nsenter` and `mount`. Doing the
//! syscalls here keeps namespace entry inside the audited binary and removes
//! the `nsenter` and `mount` command lines from the runtime path. The anchor
//! still uses `unshare --map-auto` to create the user namespace and map
//! subordinate IDs. Non-Linux targets get inert stubs so the workspace still
//! builds for local tooling; the runtime only exists on Linux.

#[cfg(target_os = "linux")]
mod imp {
    use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
    use std::{
        ffi::CString,
        fs::{self, File},
        io,
        os::{
            fd::{AsFd, OwnedFd},
            unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
        },
        path::{Path, PathBuf},
        process::Command,
    };

    /// Namespace descriptors opened before a fork, in entry order.
    pub struct NamespaceSet {
        entries: Vec<(OwnedFd, LinkNameSpaceType)>,
        user: bool,
    }

    /// What `nsenter` did with credentials after entering a user namespace.
    #[derive(Clone, Copy)]
    pub enum Credentials {
        /// `--preserve-credentials`: keep the caller's ids and groups.
        Preserve,
        /// The `nsenter` default: root ids and no supplementary groups.
        Root,
    }

    impl NamespaceSet {
        /// Open the requested namespaces of `pid`.
        ///
        /// `enter` joins the user namespace first so the process holds
        /// capabilities in the namespaces that follow. Network precedes mount,
        /// matching util-linux `nsenter`'s fixed order.
        pub fn process(pid: u32, user: bool, mount: bool, net: bool) -> io::Result<Self> {
            let mut entries = Vec::new();
            if user {
                entries.push((
                    open(&format!("/proc/{pid}/ns/user"))?,
                    LinkNameSpaceType::User,
                ));
            }
            if net {
                entries.push((
                    open(&format!("/proc/{pid}/ns/net"))?,
                    LinkNameSpaceType::Network,
                ));
            }
            if mount {
                entries.push((
                    open(&format!("/proc/{pid}/ns/mnt"))?,
                    LinkNameSpaceType::Mount,
                ));
            }
            Ok(Self { entries, user })
        }

        /// Open a bind-mounted network namespace file, as `nsenter --net=FILE`.
        pub fn net_path(path: &Path) -> io::Result<Self> {
            Ok(Self {
                entries: vec![(open_path(path)?, LinkNameSpaceType::Network)],
                user: false,
            })
        }

        /// Enter every namespace and apply the requested credentials. Safe to
        /// call after a fork: it opens no files and allocates nothing.
        pub fn enter(&self, credentials: Credentials) -> io::Result<()> {
            for (fd, kind) in &self.entries {
                move_into_link_name_space(fd.as_fd(), Some(*kind)).map_err(io::Error::from)?;
            }
            if matches!(credentials, Credentials::Root) && self.user {
                root_credentials()?;
            }
            Ok(())
        }
    }

    fn open(path: &str) -> io::Result<OwnedFd> {
        File::open(path).map(Into::into)
    }

    fn open_path(path: &Path) -> io::Result<OwnedFd> {
        File::open(path).map(Into::into)
    }

    /// Enter `namespaces` in the child before executing the command.
    pub fn attach(command: &mut Command, namespaces: NamespaceSet) {
        // SAFETY: the closure performs only setns(2) and credential syscalls on
        // descriptors opened before the fork, and reports errors without
        // allocating.
        unsafe {
            command.pre_exec(move || namespaces.enter(Credentials::Root));
        }
    }

    /// Create a network namespace and bind-mount it on `namespace_file`, as
    /// `unshare --net=FILE true` did for the child process only.
    pub fn attach_new_net(command: &mut Command, namespace_file: &Path) -> io::Result<()> {
        let target = CString::new(namespace_file.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: the closure calls unshare(2) and mount(2) with fixed
        // arguments, and reports errors without allocating.
        unsafe {
            command.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWNET) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::mount(
                    c"/proc/self/ns/net".as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }

    /// Enter `namespaces` and bind-mount `source` on `target` in the child.
    pub fn attach_bind_mount(
        command: &mut Command,
        namespaces: NamespaceSet,
        source: &Path,
        target: &str,
    ) -> io::Result<()> {
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let target =
            CString::new(target).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: the closure performs setns(2) and credential syscalls on
        // descriptors opened before the fork and one mount(2) with pre-built
        // arguments.
        unsafe {
            command.pre_exec(move || {
                namespaces.enter(Credentials::Root)?;
                if libc::mount(
                    source.as_ptr(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }

    /// Validate the runtime directory and namespace owner without entering.
    /// The installer's entry shim probes this before choosing the server mode.
    pub fn check_runtime() -> Result<(), String> {
        runtime_owner().map(|_| ())
    }

    /// Validate the runtime directory and enter the network owner's namespaces.
    pub fn enter_runtime() -> Result<(), String> {
        let pid = runtime_owner()?;
        NamespaceSet::process(pid, true, true, true)
            .and_then(|namespaces| namespaces.enter(Credentials::Preserve))
            .map_err(|e| format!("Cannot enter the runtime namespaces: {e}"))
    }

    fn runtime_owner() -> Result<u32, String> {
        let euid = rustix::process::geteuid().as_raw();
        if euid == 0 {
            return Err("Tako runtime must run as the unprivileged service account".into());
        }
        let root = crate::run_dir();
        let meta = fs::symlink_metadata(&root)
            .map_err(|e| format!("Cannot read Tako runtime directory: {e}"))?;
        if meta.file_type().is_symlink() || meta.uid() != euid {
            return Err("Invalid Tako runtime directory".into());
        }
        if Path::new("/usr/local/libexec/tako/install-settings").is_file() {
            let group = group_id("tako-app").ok_or("Unknown tako-app group")?;
            if !supplementary_groups()?.contains(&group) {
                return Err(
                    "The service account user manager must include the tako-app group".into(),
                );
            }
        }
        let pid = owner_pid(&root)?;
        let proc = fs::metadata(format!("/proc/{pid}"))
            .map_err(|e| format!("Cannot inspect namespace owner: {e}"))?;
        if proc.uid() != euid {
            return Err("Invalid Tako namespace owner".into());
        }
        for kind in ["user", "net", "mnt"] {
            if same_file(
                &PathBuf::from(format!("/proc/{pid}/ns/{kind}")),
                &PathBuf::from(format!("/proc/self/ns/{kind}")),
            )
            .map_err(|e| format!("Cannot inspect namespaces: {e}"))?
            {
                return Err(format!("Namespace owner lacks a private {kind} namespace"));
            }
        }
        Ok(pid)
    }

    /// Enter the owner's namespaces and execute a command, as the transient
    /// unit's `nsenter ... -- <command>` prefix did.
    pub fn exec_in_owner(args: &[String]) -> Result<(), String> {
        let (pid, command) = args
            .split_first()
            .ok_or("runtime-exec requires an owner PID and a command")?;
        let pid: u32 = pid
            .parse()
            .map_err(|_| "runtime-exec requires a numeric owner PID")?;
        if pid <= 1 {
            return Err("Invalid Tako namespace owner".into());
        }
        if command.is_empty() {
            return Err("runtime-exec requires a command".into());
        }
        let euid = rustix::process::geteuid().as_raw();
        let proc = fs::metadata(format!("/proc/{pid}"))
            .map_err(|e| format!("Cannot inspect namespace owner: {e}"))?;
        if proc.uid() != euid {
            return Err("Invalid Tako namespace owner".into());
        }
        NamespaceSet::process(pid, true, true, true)
            .and_then(|namespaces| namespaces.enter(Credentials::Preserve))
            .map_err(|e| format!("Cannot enter the runtime namespaces: {e}"))?;
        let error = Command::new(&command[0]).args(&command[1..]).exec();
        Err(format!("Cannot execute runtime command: {error}"))
    }

    /// Clear supplementary groups and become root in the entered user
    /// namespace, matching `nsenter` without `--preserve-credentials`.
    fn root_credentials() -> io::Result<()> {
        // SAFETY: these syscalls change only the calling process's credentials.
        if unsafe { libc::setgroups(0, std::ptr::null()) } != 0
            || unsafe { libc::setgid(0) } != 0
            || unsafe { libc::setuid(0) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn owner_pid(root: &Path) -> Result<u32, String> {
        let raw = fs::read_to_string(root.join("owner.pid"))
            .map_err(|e| format!("Cannot read network owner: {e}"))?;
        let pid: u32 = raw
            .trim()
            .parse()
            .map_err(|_| "Invalid Tako namespace owner".to_string())?;
        if pid <= 1 {
            return Err("Invalid Tako namespace owner".into());
        }
        Ok(pid)
    }

    fn same_file(left: &Path, right: &Path) -> io::Result<bool> {
        let left = fs::metadata(left)?;
        let right = fs::metadata(right)?;
        Ok(left.dev() == right.dev() && left.ino() == right.ino())
    }

    fn group_id(name: &str) -> Option<u32> {
        let name = CString::new(name).ok()?;
        // SAFETY: getgrnam is not thread-safe, and this runs before the runtime
        // starts. The returned pointer stays valid until the next group lookup.
        let group = unsafe { libc::getgrnam(name.as_ptr()) };
        if group.is_null() {
            None
        } else {
            // SAFETY: getgrnam returned a valid group entry.
            Some(unsafe { (*group).gr_gid })
        }
    }

    fn supplementary_groups() -> Result<Vec<u32>, String> {
        // SAFETY: a zero-sized query returns the number of groups.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count < 0 {
            return Err("Cannot read supplementary groups".into());
        }
        let mut groups = vec![0; count as usize];
        // SAFETY: the buffer holds `count` group IDs.
        let written = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if written < 0 {
            return Err("Cannot read supplementary groups".into());
        }
        groups.truncate(written as usize);
        Ok(groups)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn opens_the_current_process_namespaces() {
            let set = NamespaceSet::process(std::process::id(), true, true, true).unwrap();
            assert_eq!(set.entries.len(), 3);
            assert_eq!(set.entries[0].1, LinkNameSpaceType::User);
            assert_eq!(set.entries[1].1, LinkNameSpaceType::Network);
            assert_eq!(set.entries[2].1, LinkNameSpaceType::Mount);
            NamespaceSet::net_path(Path::new("/proc/self/ns/net")).unwrap();
        }

        #[test]
        fn runtime_exec_validates_its_arguments_before_entering() {
            assert!(exec_in_owner(&[]).is_err());
            assert!(exec_in_owner(&["not-a-pid".into(), "true".into()]).is_err());
            assert!(exec_in_owner(&["1".into(), "true".into()]).is_err());
            assert!(exec_in_owner(&["2".into()]).is_err());
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::{io, path::Path, process::Command};

    pub struct NamespaceSet;

    impl NamespaceSet {
        pub fn process(_pid: u32, _user: bool, _mount: bool, _net: bool) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }

        pub fn net_path(_path: &Path) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    pub fn attach(_command: &mut Command, _namespaces: NamespaceSet) {}

    pub fn attach_new_net(_command: &mut Command, _namespace_file: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub fn attach_bind_mount(
        _command: &mut Command,
        _namespaces: NamespaceSet,
        _source: &Path,
        _target: &str,
    ) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

pub use imp::*;
