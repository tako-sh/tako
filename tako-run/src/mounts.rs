#[cfg(feature = "fixtures")]
use crate::plan::Mount;
use crate::plan::Plan;
use linux_raw_sys::general::{MOUNT_ATTR_NODEV, MOUNT_ATTR_NOSUID, MOUNT_ATTR_RDONLY, mount_attr};
use rustix::{
    fs::{self, CWD, Mode, OFlags, ResolveFlags},
    io::{Errno, Result},
    mount::{
        self, MountFlags as M, MountPropagationFlags as P, MoveMountFlags as Move,
        OpenTreeFlags as Tree, UnmountFlags,
    },
    process::{chdir, fchdir, pivot_root},
};
use std::{
    ffi::CStr,
    os::fd::{AsRawFd, OwnedFd},
};

#[path = "../../tako-oci/src/spec/procfs.rs"]
mod procfs;

const LOCKED: M = M::NOSUID.union(M::NODEV).union(M::NOEXEC);

// No recursive host binds. Lock detached trees before they become
// visible, preserving any stronger restrictions already on the source.
pub(crate) fn restrict(tree: &OwnedFd, flags: u32) -> Result<()> {
    let attr = mount_attr {
        attr_set: flags.into(),
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: the borrowed tree and attribute structure live through the call.
    if unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            &attr,
            size_of::<mount_attr>(),
        )
    } == -1
    {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap());
    }
    Ok(())
}

fn pin(path: &CStr) -> Result<OwnedFd> {
    mount::open_tree(
        CWD,
        path,
        Tree::OPEN_TREE_CLONE | Tree::OPEN_TREE_CLOEXEC | Tree::AT_SYMLINK_NOFOLLOW,
    )
}

// Exercise the kernel mount API on a detached tree. No visible mount
// or change to the anchor's /dev/null survives this check.
pub(crate) fn preflight() -> Result<()> {
    restrict(&pin(c"/dev/null")?, MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID)
}

fn attach(tree: OwnedFd, path: &CStr) -> Result<()> {
    mount::move_mount(tree, c"", CWD, path, Move::MOVE_MOUNT_F_EMPTY_PATH)
}

// After pivot_root, these are kernel paths in the new PID namespace.
// A blanket read-only procfs would also block writes to the process's
// own comm and oom_score_adj.
fn protect_proc() -> Result<()> {
    for &path in procfs::READ_ONLY {
        let path = std::ffi::CString::new(path).map_err(|_| Errno::INVAL)?;
        let tree = match pin(&path) {
            Ok(tree) => tree,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error),
        };
        restrict(
            &tree,
            MOUNT_ATTR_RDONLY
                | MOUNT_ATTR_NODEV
                | MOUNT_ATTR_NOSUID
                | linux_raw_sys::general::MOUNT_ATTR_NOEXEC,
        )?;
        attach(tree, &path)?;
    }
    Ok(())
}

fn mask_proc() -> Result<()> {
    for path in include_str!("../masked.txt").lines() {
        match fs::stat(path) {
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error),
            Ok(stat) if fs::FileType::from_raw_mode(stat.st_mode).is_dir() => {
                mount::mount(
                    c"tmpfs",
                    path,
                    c"tmpfs",
                    LOCKED | M::RDONLY,
                    c"size=4096,mode=000",
                )?;
            }
            Ok(_) => mount::mount_bind(c"/dev/null", path)?,
        }
    }
    Ok(())
}

#[cfg(feature = "fixtures")]
impl Mount {
    fn paths(self) -> (&'static CStr, &'static CStr) {
        match self {
            Self::Endpoint => (c"endpoint", c"run/bench"),
            Self::Sdk => (c"sdk", c"run/tako"),
            Self::Secret => (c"secret", c"run/tako-bootstrap.json"),
            Self::Data => (c"data", c"data"),
        }
    }
}

fn target(path: &CStr, file: bool) -> Result<OwnedFd> {
    let fd = fs::openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let kind = fs::FileType::from_raw_mode(fs::fstat(&fd)?.st_mode);
    if (file && !kind.is_file()) || (!file && !kind.is_dir()) {
        return Err(Errno::INVAL);
    }
    Ok(fd)
}

pub fn prepare(plan: &Plan) -> Result<()> {
    mount::mount_change(c"/", P::PRIVATE | P::REC)?;
    #[cfg(feature = "fixtures")]
    let mut slots = [const { None }; 4];
    #[cfg(feature = "fixtures")]
    for (slot, &kind) in slots.iter_mut().zip(&plan.mounts) {
        let tree = pin(kind.paths().0)?;
        let mode = fs::FileType::from_raw_mode(fs::fstat(&tree)?.st_mode);
        if (kind == Mount::Secret && !mode.is_file()) || (kind != Mount::Secret && !mode.is_dir()) {
            return Err(Errno::INVAL);
        }
        *slot = Some((kind, tree));
    }
    let devices = [
        c"/dev/null",
        c"/dev/zero",
        c"/dev/full",
        c"/dev/random",
        c"/dev/urandom",
        c"/dev/tty",
    ];
    let trees = devices.map(pin);

    // Nonrecursive clone strips any pre-existing submounts.
    let image = fs::open(
        c"rootfs",
        OFlags::NOFOLLOW | OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if fs::fstatfs(&image)?.f_type as i64 != libc::OVERLAYFS_SUPER_MAGIC {
        return Err(Errno::INVAL);
    }
    let root = mount::open_tree(
        &image,
        c"",
        Tree::OPEN_TREE_CLONE | Tree::OPEN_TREE_CLOEXEC | Tree::AT_EMPTY_PATH,
    )?;
    let mut flags = MOUNT_ATTR_NODEV | MOUNT_ATTR_NOSUID;
    if plan.readonly {
        flags |= MOUNT_ATTR_RDONLY;
    }
    if plan.service.is_none() {
        restrict(&root, flags)?;
    }
    mount::move_mount(
        &root,
        c"",
        image,
        c"",
        Move::MOVE_MOUNT_F_EMPTY_PATH | Move::MOVE_MOUNT_T_EMPTY_PATH,
    )?;
    fchdir(&root)?;
    if let Some(service) = &plan.service {
        for dir in ["/dev", "/proc", "/sys"] {
            crate::volumes::target(&root, dir, false)?;
        }
        crate::volumes::install(&root, &service.mounts)?;
        restrict(&root, flags)?;
    }
    // No other writer in the generation. Resolve every image destination
    // beneath the pinned root, without following image-controlled links.
    let dev = target(c"dev", false)?;
    let proc_dir = target(c"proc", false)?;
    #[cfg(feature = "fixtures")]
    for (kind, tree) in slots.into_iter().flatten() {
        let path = kind.paths().1;
        let dest = target(path, kind == Mount::Secret)?;
        let mut flags =
            MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | linux_raw_sys::general::MOUNT_ATTR_NOEXEC;
        if matches!(kind, Mount::Sdk | Mount::Secret) {
            flags |= MOUNT_ATTR_RDONLY;
        }
        restrict(&tree, flags)?;
        mount::move_mount(
            tree,
            c"",
            dest,
            c"",
            Move::MOVE_MOUNT_F_EMPTY_PATH | Move::MOVE_MOUNT_T_EMPTY_PATH,
        )?;
    }
    // Rootless procfs needs the anchor's procfs still visible.
    fchdir(proc_dir)?;
    let proc_flags = if plan.service.is_some() {
        LOCKED
    } else {
        LOCKED | M::RDONLY
    };
    mount::mount(c"proc", c".", c"proc", proc_flags, None)?;
    fchdir(dev)?;
    mount::mount(
        c"tmpfs",
        c".",
        c"tmpfs",
        M::NOSUID | M::NOEXEC,
        if plan.service.is_some() {
            c"mode=755,size=65536k"
        } else {
            c"mode=755,size=1048576"
        },
    )?;
    fchdir(root)?;
    if plan.service.is_some() {
        mount::mount(c"sysfs", c"sys", c"sysfs", LOCKED | M::RDONLY, None)?;
        mount::mount(
            c"cgroup2",
            c"sys/fs/cgroup",
            c"cgroup2",
            LOCKED | M::RDONLY,
            None,
        )?;
    }
    pivot_root(c".", c".")?;
    mount::unmount(c".", UnmountFlags::DETACH)?;
    chdir(c"/")?;
    if plan.service.is_some() {
        protect_proc()?;
    }
    for (path, tree) in devices.into_iter().zip(trees) {
        fs::open(
            path,
            OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        attach(tree?, path)?;
    }
    if let Some(service) = &plan.service {
        for name in ["pts", "shm", "mqueue"] {
            fs::mkdirat(CWD, format!("/dev/{name}"), Mode::from_bits_retain(0o755))?;
        }
        mount::mount(
            c"devpts",
            c"/dev/pts",
            c"devpts",
            M::NOSUID | M::NOEXEC,
            c"newinstance,ptmxmode=0666,mode=0620,gid=5",
        )?;
        mount::mount(
            c"tmpfs",
            c"/dev/shm",
            c"tmpfs",
            LOCKED,
            service.shm.as_c_str(),
        )?;
        mount::mount(c"mqueue", c"/dev/mqueue", c"mqueue", LOCKED, None)?;
        for (name, link) in [
            ("ptmx", "pts/ptmx"),
            ("fd", "/proc/self/fd"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
        ] {
            fs::symlinkat(link, CWD, format!("/dev/{name}"))?;
        }
        for path in ["/sys/firmware", "/sys/devices/virtual/powercap"] {
            match fs::stat(path) {
                Ok(_) => mount::mount(
                    c"tmpfs",
                    path,
                    c"tmpfs",
                    LOCKED | M::RDONLY,
                    c"size=4096,mode=000",
                )?,
                Err(Errno::NOENT) => (),
                Err(e) => return Err(e),
            }
        }
    }
    mask_proc()
}
