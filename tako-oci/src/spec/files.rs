use super::{Image, Mount, NetworkState, Spec, limits, parse::identifier};
use crate::images::directory_in_root;
use rustix::{
    fs::{self as sys, Mode, OFlags, ResolveFlags},
    mount::{self, MountFlags, UnmountFlags},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{self as unix, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

fn error(e: impl std::fmt::Display) -> String {
    format!("OCI filesystem: {e}")
}

pub(super) fn directory(path: &Path) -> Result<File, String> {
    let fd = sys::openat2(
        sys::CWD,
        path,
        OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(error)?;
    Ok(fd.into())
}

pub(super) fn private_dir(path: &Path) -> Result<File, String> {
    let file = directory(path)?;
    let metadata = file.metadata().map_err(error)?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
        return Err("Runtime directory must be private and service-owned".into());
    }
    Ok(file)
}

pub(super) fn check_bundle(bundle: &Path, id: &str) -> Result<(), String> {
    if !crate::valid_id(id) || bundle != crate::run_dir().join("tasks").join(id) {
        return Err("Invalid runtime task path".into());
    }
    private_dir(bundle)?;
    Ok(())
}

pub(super) fn overlay(
    root: &Path,
    bundle: &Path,
    id: &str,
    lower: &Path,
    prepared: Option<&Path>,
) -> Result<(), String> {
    let writable = root.join("writable");
    private_dir(&writable)?;
    let layer = writable.join(id);
    let target = bundle.join("rootfs");
    for path in [&layer, &layer.join("upper"), &layer.join("work"), &target] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(error)?;
    }
    // OverlayFS takes the mode of the merged / from upper. Non-root apps
    // and entrypoints dropping privileges must be able to traverse it. The
    // enclosing task directory, workdir and unmounted target stay private.
    fs::set_permissions(layer.join("upper"), fs::Permissions::from_mode(0o755)).map_err(error)?;
    let text = |path: &Path| {
        path.to_str()
            .filter(|s| s.starts_with('/') && !s.contains([':', ',', '\\', '\n']))
            .map(str::to_owned)
            .ok_or("Unsafe overlay path")
    };
    let lower = match prepared {
        Some(installed) => format!("{}:{}", text(installed)?, text(lower)?),
        None => text(lower)?,
    };
    let layer = text(&layer)?;
    let opts = format!("lowerdir={lower},upperdir={layer}/upper,workdir={layer}/work,userxattr");
    mount::mount(
        "overlay",
        &target,
        "overlay",
        MountFlags::NODEV | MountFlags::NOSUID,
        std::ffi::CString::new(opts).map_err(error)?.as_c_str(),
    )
    .map_err(error)
}

pub(super) fn unmount(bundle: &Path) -> Result<PathBuf, String> {
    let id = bundle
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid task ID")?;
    check_bundle(bundle, id)?;
    let target = bundle.join("rootfs");
    // Never recurse through the merged mount. Wait for all consumers to
    // release it before deleting any part of the writable layer.
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => match mount::unmount(&target, UnmountFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::INVAL) => (),
            Err(e) => return Err(error(e)),
        },
        Ok(_) => return Err("Unexpected task rootfs".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(error(e)),
    }
    let writable = crate::data_dir().join("writable");
    private_dir(&writable)?;
    Ok(writable.join(id))
}

pub(super) fn cleanup(bundle: &Path) -> Result<(), String> {
    match fs::remove_dir_all(unmount(bundle)?) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(error(e)),
    }
}

pub(super) fn write(
    bundle: &Path,
    name: &str,
    bytes: &[u8],
    uid: u32,
    gid: u32,
    mode: u32,
) -> Result<PathBuf, String> {
    let path = bundle.join(name);
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(error)?;
    file.write_all(bytes).map_err(error)?;
    unix::fchown(&file, Some(uid), Some(gid)).map_err(error)?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(error)?;
    Ok(path)
}

// Source is a pinned directory in an immutable image, destination is a
// private staging tree never visible to a running task. Never recurse into
// symlinks, special files or a populated persistent volume.
fn copy_tree(from: &Path, to: &Path, depth: usize) -> io::Result<()> {
    if depth >= 128 {
        return Err(io::Error::other("Volume initializer too deep"));
    }
    let meta = fs::metadata(from)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dest = to.join(entry.file_name());
        let stat = fs::symlink_metadata(&src)?;
        if stat.is_dir() {
            fs::create_dir(&dest)?;
            copy_tree(&src, &dest, depth + 1)?;
        } else if stat.is_symlink() {
            unix::symlink(fs::read_link(&src)?, &dest)?;
            unix::lchown(dest, Some(stat.uid()), Some(stat.gid()))?;
        } else if stat.is_file() {
            fs::copy(src, &dest)?;
            unix::chown(&dest, Some(stat.uid()), Some(stat.gid()))?;
            fs::set_permissions(dest, fs::Permissions::from_mode(stat.mode() & 0o777))?;
        } else {
            return Err(io::Error::other("Unsupported image volume entry"));
        }
    }
    unix::chown(to, Some(meta.uid()), Some(meta.gid()))?;
    fs::set_permissions(to, fs::Permissions::from_mode(meta.mode() & 0o1777))
}

pub(super) fn volume(root: &Path, rootfs: &Path, mount: &Mount) -> Result<PathBuf, String> {
    private_dir(root)?;
    if !identifier(&mount.source) {
        return Err("Invalid volume name".into());
    }
    let dir = root.join(&mount.source);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(error(e)),
    }
    let lock = private_dir(&dir)?;
    lock.lock().map_err(error)?;
    let data = dir.join("_data");
    match fs::symlink_metadata(&data) {
        Ok(meta) if meta.is_dir() => return Ok(data),
        Ok(_) => return Err("Unexpected volume data path".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(error(e)),
    }
    let stage = tempfile::tempdir_in(&dir).map_err(error)?;
    fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755)).map_err(error)?;
    if !mount.nocopy {
        match directory_in_root(rootfs, Path::new(&mount.target)) {
            Ok(source) => copy_tree(
                Path::new(&format!("/proc/self/fd/{}", source.as_raw_fd())),
                stage.path(),
                0,
            )
            .map_err(error)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(error(e)),
        }
    }
    sys::renameat_with(
        sys::CWD,
        stage.path(),
        sys::CWD,
        &data,
        sys::RenameFlags::NOREPLACE,
    )
    .map_err(error)?;
    Ok(data)
}

pub(super) fn managed(root: &Path, mount: &Mount) -> Result<PathBuf, String> {
    let source = Path::new(&mount.source);
    let relative = source
        .strip_prefix(root)
        .map_err(|_| "Bind source outside Tako data")?;
    let parts: Vec<_> = relative.iter().map(|s| s.to_str().unwrap_or("")).collect();
    match parts.as_slice() {
        ["apps", app, env, "data", "app"] if identifier(app) && identifier(env) => (),
        ["shared", "data", "app"] if mount.target == "/tako/shared-data" => (),
        ["runtime", "compose", project]
            if identifier(project) && mount.target == "/run/tako" && mount.read_only => {}
        _ => return Err("Unapproved host bind source".into()),
    }
    directory(source)?;
    Ok(source.to_owned())
}

fn bind(source: &Path, target: &str, read_only: bool, noexec: bool) -> Value {
    let mut options = vec![
        "bind",
        "nosuid",
        "nodev",
        if read_only { "ro" } else { "rw" },
    ];
    if noexec {
        options.push("noexec")
    }
    json!({"destination":target,"source":source,"type":"bind","options":options})
}

pub(super) fn mounts(
    spec: &Spec,
    bundle: &Path,
    image: &Image,
    network: &NetworkState,
    hostname: &str,
    user: &Value,
) -> Result<Vec<Value>, String> {
    let shm = spec
        .option("shm-size")
        .map(limits::bytes)
        .transpose()?
        .unwrap_or(64 * 1024 * 1024);
    let mut mounts = vec![
        json!({"destination":"/proc","source":"proc","type":"proc","options":["nosuid","nodev","noexec"]}),
        json!({"destination":"/dev","source":"tmpfs","type":"tmpfs","options":["nosuid","strictatime","mode=755","size=65536k"]}),
        json!({"destination":"/dev/pts","source":"devpts","type":"devpts","options":["nosuid","noexec","newinstance","ptmxmode=0666","mode=0620","gid=5"]}),
        json!({"destination":"/dev/shm","source":"shm","type":"tmpfs","options":["nosuid","nodev","noexec","mode=1777",format!("size={shm}")]}),
        json!({"destination":"/dev/mqueue","source":"mqueue","type":"mqueue","options":["nosuid","nodev","noexec"]}),
        json!({"destination":"/sys","source":"sysfs","type":"sysfs","options":["nosuid","nodev","noexec","ro"]}),
        json!({"destination":"/sys/fs/cgroup","source":"cgroup","type":"cgroup","options":["nosuid","nodev","noexec","ro"]}),
    ];
    for (name, contents) in [
        ("resolv.conf", network.resolv_conf.as_str()),
        ("hosts", &network.hosts),
        ("hostname", hostname),
    ] {
        let path = write(bundle, name, contents.as_bytes(), 0, 0, 0o444)?;
        mounts.push(bind(&path, &format!("/etc/{name}"), true, true))
    }
    if let Some(scope) = spec.option("tako-install-cache") {
        let path = super::install::cache(&crate::data_dir(), scope, user)?;
        mounts.push(bind(&path, "/tako/cache", false, false));
    }
    let root = std::env::var_os("TAKO_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/opt/tako".into());
    let mut custom: Vec<_> = spec.mounts.iter().collect();
    custom.sort_by_key(|m| m.target.len());
    for m in custom {
        let source = match m.kind.as_str() {
            "bind" => managed(&root, m)?,
            "volume" => volume(&crate::volume_root(), &image.rootfs, m)?,
            "tmpfs" => {
                let mut options = vec!["nosuid".to_owned(), "nodev".to_owned()];
                if m.read_only {
                    options.push("ro".into())
                }
                options.extend(m.tmpfs.iter().cloned());
                mounts.push(json!({"destination":m.target,"type":"tmpfs","source":"tmpfs","options":options}));
                continue;
            }
            _ => return Err("Invalid runtime mount".into()),
        };
        mounts.push(bind(&source, &m.target, m.read_only, false))
    }
    for (i, s) in spec.secrets.iter().enumerate() {
        let path = write(
            bundle,
            &format!("secret-{i}"),
            s.value.as_bytes(),
            s.uid,
            s.gid,
            s.mode,
        )?;
        mounts.push(bind(&path, &s.target, true, true))
    }
    Ok(mounts)
}
