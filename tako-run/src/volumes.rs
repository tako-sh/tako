//! Mounts approved by tako-oci. Pin sources without traversing symlinks.
//! Use the overlay and our own tmpfs mounts as the only staging areas.
//! Nothing in a persistent volume can redirect a later mount.
use crate::mounts::restrict;
use linux_raw_sys::general::{
    MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC, MOUNT_ATTR_NOSUID, MOUNT_ATTR_RDONLY,
};
use rustix::{
    fs::{self, CWD, Mode, OFlags, ResolveFlags},
    io::{Errno, Result},
    mount::{self, MountFlags as M, MoveMountFlags as Move, OpenTreeFlags as Tree},
    process::fchdir,
};
use serde::Deserialize;
use std::{
    env,
    ffi::CString,
    io::Error,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    destination: String,
    source: PathBuf,
    #[serde(rename = "type")]
    kind: String,
    options: Vec<String>,
}

fn path_ok(value: &str) -> bool {
    value.starts_with('/')
        && !value.contains('\0')
        && value[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn approved(source: &Path, dest: &str, ro: bool, cache_owner: Option<(u32, u32)>) -> bool {
    if !source.to_str().is_some_and(path_ok) {
        return false;
    }
    let Ok(bundle) = env::current_dir() else {
        return false;
    };
    if let Ok(name) = source.strip_prefix(bundle) {
        let name = name.to_str().unwrap_or_default();
        return ro
            && match name {
                "resolv.conf" | "hosts" | "hostname" => dest == format!("/etc/{name}"),
                _ => name
                    .strip_prefix("secret-")
                    .is_some_and(|s| s.parse::<usize>().is_ok()),
            };
    }
    let Some(home) = env::var_os("HOME") else {
        return false;
    };
    let private = Path::new(&home).join(".local/share/tako-runtime");
    if let Ok(suffix) = source.strip_prefix(private.join("install-cache")) {
        // Only the per-identity leaf is writable. Keep the scope directory,
        // other users' downloads and the prepared overlays out of the job.
        let Some((uid, gid)) = cache_owner else {
            return false;
        };
        let mut parts = suffix.iter().filter_map(|part| part.to_str());
        return dest == "/tako/cache"
            && !ro
            && parts.next().is_some_and(crate::managed::valid_id)
            && parts
                .next()
                .is_some_and(|owner| owner == format!("{uid}-{gid}"))
            && parts.next().is_none();
    }
    if let Ok(suffix) = source.strip_prefix(private.join("volumes")) {
        return suffix.iter().count() == 2 && suffix.ends_with("_data");
    }
    let root = env::var_os("TAKO_DATA_DIR").unwrap_or_else(|| "/opt/tako".into());
    let Ok(relative) = source.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<_> = relative.iter().map(|s| s.to_str().unwrap_or("")).collect();
    match parts.as_slice() {
        ["apps", _, _, "data", "app"] => true,
        ["shared", "data", "app"] => dest == "/tako/shared-data",
        ["runtime", "compose", _] => dest == "/run/tako" && ro,
        _ => false,
    }
}

pub fn validate(mounts: &[Volume], job_owner: Option<(u32, u32)>) -> std::io::Result<()> {
    let invalid = || Error::other("invalid service mount");
    if mounts.len() < 3 || mounts.len() > 1024 {
        return Err(invalid());
    }
    for (i, m) in mounts.iter().enumerate() {
        let path = Path::new(&m.destination);
        if !path_ok(&m.destination)
            || ["/proc", "/sys", "/dev"]
                .iter()
                .any(|s| path.starts_with(s))
            || mounts[..i].iter().any(|p| {
                path == Path::new(&p.destination)
                    || Path::new(&p.destination).starts_with(path)
                    || (path.starts_with(&p.destination) && p.kind != "tmpfs")
            })
        {
            return Err(invalid());
        }
        if i < 3
            && (m.destination != ["/etc/resolv.conf", "/etc/hosts", "/etc/hostname"][i]
                || m.kind != "bind"
                || m.source.file_name() != path.file_name())
        {
            return Err(invalid());
        }
        // The first three mounts are fixed system files. Installation
        // jobs have exactly one additional mount and no other app data.
        let cache_owner = job_owner.filter(|_| i == 3 && mounts.len() == 4);
        let has = |s: &str| m.options.iter().any(|key| key == s);
        if !has("nodev") || !has("nosuid") {
            return Err(invalid());
        }
        match m.kind.as_str() {
            "bind"
                if has("bind")
                    && has("ro") != has("rw")
                    && m.options.iter().all(|o| {
                        matches!(
                            o.as_str(),
                            "bind" | "ro" | "rw" | "nosuid" | "nodev" | "noexec"
                        )
                    })
                    && approved(&m.source, &m.destination, has("ro"), cache_owner) => {}
            "tmpfs"
                if m.source == Path::new("tmpfs")
                    && m.options.iter().all(|o| {
                        matches!(o.as_str(), "ro" | "nosuid" | "nodev" | "noexec")
                            || o.split_once('=').is_some_and(|(k, v)| {
                                matches!(k, "size" | "uid" | "gid" | "mode")
                                    && !v.is_empty()
                                    && v.bytes().all(|b| b.is_ascii_digit())
                            })
                    }) => {}
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

// Each lookup is exactly one component under a pinned directory. The
// controller ensures no other task can write this private upper layer.
pub fn target(root: &OwnedFd, path: &str, file: bool) -> Result<OwnedFd> {
    let mut dir = rustix::io::dup(root)?;
    let mut parts = path[1..].split('/').peekable();
    while let Some(part) = parts.next() {
        if matches!(part, "" | "." | "..") {
            return Err(Errno::INVAL);
        }
        let regular = file && parts.peek().is_none();
        let open = || {
            fs::openat2(
                &dir,
                part,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )
        };
        let fd = match open() {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                if regular {
                    fs::openat(
                        &dir,
                        part,
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::CLOEXEC
                            | OFlags::NOFOLLOW,
                        Mode::RUSR,
                    )?;
                } else {
                    fs::mkdirat(&dir, part, Mode::from_bits_retain(0o755))?;
                }
                open()?
            }
            Err(e) => return Err(e),
        };
        let kind = fs::FileType::from_raw_mode(fs::fstat(&fd)?.st_mode);
        if if regular {
            !kind.is_file()
        } else {
            !kind.is_dir()
        } {
            return Err(Errno::INVAL);
        }
        dir = fd;
    }
    Ok(dir)
}

pub fn install(root: &OwnedFd, mounts: &[Volume]) -> Result<()> {
    let mut freeze = Vec::new();
    for m in mounts {
        let has = |s: &str| m.options.iter().any(|o| o == s);
        let path = &m.destination;
        if m.kind == "tmpfs" {
            let dest = target(root, path, false)?;
            let options = m
                .options
                .iter()
                .filter(|s| s.contains('='))
                .cloned()
                .collect::<Vec<_>>()
                .join(",");
            let data = CString::new(options).map_err(|_| Errno::INVAL)?;
            let mut flags = M::NOSUID | M::NODEV;
            if has("noexec") {
                flags |= M::NOEXEC
            }
            fchdir(dest)?;
            mount::mount(c"tmpfs", c".", c"tmpfs", flags, data.as_c_str())?;
            if has("ro") {
                freeze.push(target(root, path, false)?)
            }
        } else {
            let source = fs::openat2(
                CWD,
                &m.source,
                OFlags::CLOEXEC | OFlags::PATH,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )?;
            let kind = fs::FileType::from_raw_mode(fs::fstat(&source)?.st_mode);
            if !kind.is_dir() && !kind.is_file() {
                return Err(Errno::INVAL);
            }
            let tree = mount::open_tree(
                source,
                c"",
                Tree::OPEN_TREE_CLONE | Tree::OPEN_TREE_CLOEXEC | Tree::AT_EMPTY_PATH,
            )?;
            let dest = target(root, path, kind.is_file())?;
            let mut flags = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;
            if has("noexec") || kind.is_file() {
                flags |= MOUNT_ATTR_NOEXEC
            }
            if has("ro") {
                flags |= MOUNT_ATTR_RDONLY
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
    }
    for fd in freeze.into_iter().rev() {
        restrict(&fd, MOUNT_ATTR_RDONLY)?
    }
    fchdir(root.as_fd())
}
