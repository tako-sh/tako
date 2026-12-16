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
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::thread::{
        self, Gid, LinkNameSpaceType, Uid, UnshareFlags, move_into_link_name_space,
    };
    use std::{
        ffi::{CStr, CString},
        fs::{self, File},
        io,
        os::{
            fd::{AsFd, OwnedFd},
            unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
        },
        path::Path,
        process::Command,
    };

    /// Namespace descriptors opened before a fork, in entry order.
    pub struct NamespaceSet {
        entries: Vec<(OwnedFd, LinkNameSpaceType)>,
        user: bool,
    }

    /// What `nsenter` did with credentials after entering a user namespace.
    #[derive(Clone, Copy)]
    enum Credentials {
        /// `--preserve-credentials`: keep the caller's ids and groups.
        Preserve,
        /// The `nsenter` default: root ids and no supplementary groups.
        Root,
    }

    impl NamespaceSet {
        /// A relay uses the private network and the host filesystem.
        pub fn relay(pid: u32) -> io::Result<Self> {
            Self::process(&File::open(format!("/proc/{pid}"))?, false, true)
        }

        pub(crate) fn resolver(pid: u32) -> io::Result<Self> {
            Self::process(&File::open(format!("/proc/{pid}"))?, true, false)
        }

        // Open all descriptors through one proc directory so PID reuse cannot
        // mix namespaces from different processes.
        fn process(proc: &File, mount: bool, net: bool) -> io::Result<Self> {
            let open =
                |name: &str| openat(proc, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty());
            // Join the user namespace first to gain capabilities in the others.
            let mut entries = vec![(open("ns/user")?, LinkNameSpaceType::User)];
            if net {
                entries.push((open("ns/net")?, LinkNameSpaceType::Network));
            }
            if mount {
                entries.push((open("ns/mnt")?, LinkNameSpaceType::Mount));
            }
            Ok(Self {
                entries,
                user: true,
            })
        }

        /// Open a bind-mounted network namespace file, as `nsenter --net=FILE`.
        pub(crate) fn net_path(path: &Path) -> io::Result<Self> {
            Ok(Self {
                entries: vec![(File::open(path)?.into(), LinkNameSpaceType::Network)],
                user: false,
            })
        }

        /// Enter every namespace and apply the requested credentials. Safe to
        /// call after a fork: it opens no files and allocates nothing.
        fn enter(&self, credentials: Credentials) -> io::Result<()> {
            for (fd, kind) in &self.entries {
                move_into_link_name_space(fd.as_fd(), Some(*kind)).map_err(io::Error::from)?;
            }
            if matches!(credentials, Credentials::Root) && self.user {
                root_credentials()?;
            }
            Ok(())
        }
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

    /// Pin a fresh task network, then return the child to the owner network
    /// before exec. Netavark needs both ends of the new link. This keeps
    /// namespace creation off the Tokio threads without an extra process.
    pub(crate) fn attach_new_net(command: &mut Command, namespace_file: &Path) -> io::Result<()> {
        let target = CString::new(namespace_file.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let owner = File::open("/proc/self/ns/net")?;
        // SAFETY: the child uses only namespace, mount and stat syscalls
        // with pre-opened descriptors and pre-built strings. No allocation.
        unsafe {
            command.pre_exec(move || {
                thread::unshare_unsafe(UnshareFlags::NEWNET)?;
                let current = c"/proc/self/ns/net";
                rustix::mount::mount_bind(current, target.as_c_str())?;
                let fresh = rustix::fs::stat(current)?;
                let pinned = rustix::fs::stat(target.as_c_str())?;
                if (fresh.st_dev, fresh.st_ino) != (pinned.st_dev, pinned.st_ino) {
                    return Err(rustix::io::Errno::IO.into());
                }
                move_into_link_name_space(owner.as_fd(), Some(LinkNameSpaceType::Network))?;
                Ok(())
            });
        }
        Ok(())
    }

    /// Compare after setns: an absolute symlink under /proc/<pid>/root
    /// would restart path lookup at the broker's root, hiding an existing bind.
    pub(crate) fn attach_bind_mount(
        command: &mut Command,
        namespaces: NamespaceSet,
        source: &Path,
        target: &'static CStr,
    ) -> io::Result<()> {
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: namespace and credential syscalls, stat and mount operate
        // on pre-built descriptors and C strings without allocating.
        unsafe {
            command.pre_exec(move || {
                namespaces.enter(Credentials::Root)?;
                bind_if_needed(source.as_c_str(), target)
            });
        }
        Ok(())
    }

    fn bind_if_needed(source: &CStr, target: &CStr) -> io::Result<()> {
        let from = rustix::fs::stat(source)?;
        let to = rustix::fs::stat(target)?;
        if (from.st_dev, from.st_ino) != (to.st_dev, to.st_ino) {
            rustix::mount::mount_bind(source, target)?;
        }
        Ok(())
    }

    /// Validate the runtime directory and enter the network owner's namespaces.
    pub fn enter_runtime() -> Result<(), String> {
        let euid = rustix::process::geteuid().as_raw();
        if euid == 0 {
            return Err("Tako runtime must run as the unprivileged service account".into());
        }
        let root = crate::run_dir();
        let meta = fs::symlink_metadata(&root)
            .map_err(|e| format!("Cannot read Tako runtime directory: {e}"))?;
        if !meta.is_dir() || meta.uid() != euid {
            return Err("Invalid Tako runtime directory".into());
        }
        if Path::new("/usr/local/libexec/tako/install-settings").is_file() {
            let group = group_id("tako-app").ok_or("Unknown tako-app group")?;
            let groups = rustix::process::getgroups()
                .map_err(|e| format!("Cannot read supplementary groups: {e}"))?;
            if !groups.iter().any(|gid| gid.as_raw() == group) {
                return Err(
                    "The service account user manager must include the tako-app group".into(),
                );
            }
        }
        enter_owner(owner_pid(&root)?)
    }

    fn enter_owner(pid: u32) -> Result<(), String> {
        let proc = File::open(format!("/proc/{pid}"))
            .map_err(|e| format!("Cannot open namespace owner: {e}"))?;
        let meta = proc
            .metadata()
            .map_err(|e| format!("Cannot inspect namespace owner: {e}"))?;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err("Invalid Tako namespace owner".into());
        }
        let namespaces = NamespaceSet::process(&proc, true, true)
            .map_err(|e| format!("Cannot open runtime namespaces: {e}"))?;
        for ((fd, _), kind) in namespaces.entries.iter().zip(["user", "net", "mnt"]) {
            let owner = rustix::fs::fstat(fd)
                .map_err(|e| format!("Cannot inspect owner {kind} namespace: {e}"))?;
            let current = rustix::fs::stat(format!("/proc/self/ns/{kind}"))
                .map_err(|e| format!("Cannot inspect current {kind} namespace: {e}"))?;
            if (owner.st_dev, owner.st_ino) == (current.st_dev, current.st_ino) {
                return Err(format!("Namespace owner lacks a private {kind} namespace"));
            }
        }
        namespaces
            .enter(Credentials::Preserve)
            .map_err(|e| format!("Cannot enter the runtime namespaces: {e}"))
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
        enter_owner(pid)?;
        let error = Command::new(&command[0]).args(&command[1..]).exec();
        Err(format!("Cannot execute runtime command: {error}"))
    }

    /// Clear supplementary groups and become root in the entered user
    /// namespace, matching `nsenter` without `--preserve-credentials`.
    fn root_credentials() -> io::Result<()> {
        thread::set_thread_groups(&[])?;
        thread::set_thread_gid(Gid::ROOT)?;
        thread::set_thread_uid(Uid::ROOT)?;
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn opens_the_current_process_namespaces() {
            let proc = File::open("/proc/self").unwrap();
            let set = NamespaceSet::process(&proc, true, true).unwrap();
            assert_eq!(set.entries.len(), 3);
            assert_eq!(set.entries[0].1, LinkNameSpaceType::User);
            assert_eq!(set.entries[1].1, LinkNameSpaceType::Network);
            assert_eq!(set.entries[2].1, LinkNameSpaceType::Mount);
            NamespaceSet::net_path(Path::new("/proc/self/ns/net")).unwrap();
            assert_eq!(
                enter_owner(std::process::id()).unwrap_err(),
                "Namespace owner lacks a private user namespace"
            );
        }

        #[test]
        fn resolver_follows_absolute_symlinks_and_propagates_lookup_errors() {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("private");
            let link = dir.path().join("resolv.conf");
            fs::write(&source, "private").unwrap();
            std::os::unix::fs::symlink(&source, &link).unwrap();
            let source = CString::new(source.as_os_str().as_bytes()).unwrap();
            let target = CString::new(link.as_os_str().as_bytes()).unwrap();
            bind_if_needed(&source, &target).unwrap();
            fs::remove_file(link).unwrap();
            assert_eq!(
                bind_if_needed(&source, &target).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }

        #[test]
        #[ignore = "run under unshare --user --map-root-user --mount --propagation private"]
        fn resolver_restart_leaves_a_single_bind_mount() {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("private");
            let host = dir.path().join("host");
            let link = dir.path().join("resolv.conf");
            fs::write(&source, "private").unwrap();
            fs::write(&host, "host").unwrap();
            std::os::unix::fs::symlink(&host, &link).unwrap();
            let source = CString::new(source.as_os_str().as_bytes()).unwrap();
            let target = CString::new(link.as_os_str().as_bytes()).unwrap();
            for _ in 0..2 {
                bind_if_needed(&source, &target).unwrap();
                assert_eq!(fs::read_to_string(&link).unwrap(), "private");
            }
            rustix::mount::unmount(&host, rustix::mount::UnmountFlags::empty()).unwrap();
            assert_eq!(fs::read_to_string(&link).unwrap(), "host");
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
    use std::{io, process::Command};

    pub struct NamespaceSet;

    impl NamespaceSet {
        pub fn relay(_pid: u32) -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    pub fn attach(_command: &mut Command, _namespaces: NamespaceSet) {}
}

pub use imp::*;
