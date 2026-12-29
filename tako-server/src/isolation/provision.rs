//! Root-only provisioning. The caller selects an app and optional release, never a path or uid.
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

const CONFIG: &str = "/etc/tako/isolation.conf";
#[cfg(target_os = "linux")]
const SOCKET: &str = "/run/tako-provision.sock";

fn component(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        return Err("invalid provisioning name".into());
    }
    Ok(())
}

fn app_components(app: &str) -> Result<(&str, &str), String> {
    let (name, environment) = app.split_once('/').ok_or("expected app/environment")?;
    component(name)?;
    component(environment)?;
    Ok((name, environment))
}

fn config() -> Result<(String, String), String> {
    let file =
        open_absolute(Path::new(CONFIG)).map_err(|e| format!("open isolation config: {e}"))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(
            "isolation config must be root-owned and not writable by group or others".into(),
        );
    }
    let text = std::io::read_to_string(file).map_err(|e| e.to_string())?;
    let mut lines = text.lines();
    let root = lines.next().ok_or("missing isolation data directory")?;
    let user = lines.next().ok_or("missing isolation service user")?;
    if lines.next().is_some() || !Path::new(root).is_absolute() || root == "/" {
        return Err("invalid isolation configuration".into());
    }
    component(user)?;
    Ok((root.into(), user.into()))
}

#[cfg(target_os = "linux")]
pub(super) fn validate_service_context(data_dir: &Path) -> Result<(), String> {
    let (root, user) = config()?;
    let (service_uid, _) = crate::unix::lookup_user_ids(&user)
        .map_err(|e| e.to_string())?
        .ok_or("unknown isolation service user")?;
    check_service_context(data_dir, Path::new(&root), service_uid, unsafe {
        libc::geteuid()
    })
}

#[cfg(any(target_os = "linux", test))]
fn check_service_context(
    data_dir: &Path,
    configured_dir: &Path,
    service_uid: u32,
    caller_uid: u32,
) -> Result<(), String> {
    if data_dir != configured_dir {
        return Err("data directory differs from the installed isolation configuration".into());
    }
    if service_uid == 0 || (caller_uid != service_uid && caller_uid != 0) {
        return Err("app isolation requires the installed service identity".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn request(data_dir: &Path, app: &str, release: Option<&Path>) -> Result<(), String> {
    app_components(app)?;
    let version = release
        .map(|path| {
            let version = path
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or("invalid release path")?;
            component(version)?;
            if path
                != data_dir
                    .join("apps")
                    .join(app)
                    .join("releases")
                    .join(version)
            {
                return Err("release path is outside the app release directory".into());
            }
            Ok::<_, String>(version)
        })
        .transpose()?;
    #[cfg(test)]
    if super::fixture::contains(data_dir) {
        std::fs::create_dir_all(data_dir.join("apps").join(app)).map_err(|e| e.to_string())?;
        return prepare_filesystem(
            data_dir,
            app,
            version,
            unsafe { libc::geteuid() },
            &tako_spawn::UserIds {
                uid: unsafe { libc::geteuid() },
                gid: unsafe { libc::getegid() },
                supplementary_gids: Vec::new(),
            },
        );
    }
    validate_service_context(data_dir)?;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let exchange = || -> io::Result<()> {
        let mut socket = UnixStream::connect(SOCKET)?;
        socket.set_read_timeout(Some(std::time::Duration::from_secs(65)))?;
        let mut args = vec![app];
        if let Some(version) = version {
            args.push(version);
        }
        socket.write_all(&serde_json::to_vec(&args)?)?;
        socket.shutdown(std::net::Shutdown::Write)?;
        let mut ack = [0; 2];
        socket.read_exact(&mut ack)?;
        if ack != *b"OK" {
            return Err(io::Error::other("provisioning denied"));
        }
        Ok(())
    };
    exchange().map_err(|e| format!("provision app identity: {e}"))
}

/// One socket-activated request. The service unit fixes the executable, user,
/// environment and deadline. No caller-controlled locations or commands.
pub(crate) fn provision_stdio() -> io::Result<()> {
    use std::io::{Read, Write};
    let mut bytes = Vec::new();
    io::stdin().lock().take(1025).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 {
        return Err(io::Error::other("oversized provisioning request"));
    }
    let args: Vec<String> = serde_json::from_slice(&bytes)?;
    run_helper(&args).map_err(io::Error::other)?;
    io::stdout().lock().write_all(b"OK")
}

pub(crate) fn run_helper(args: &[String]) -> Result<(), String> {
    if !crate::unix::is_root() || !(1..=2).contains(&args.len()) {
        return Err(
            "provisioning requires root and an app/environment with optional release".into(),
        );
    }
    let lock = open_absolute(Path::new(CONFIG)).map_err(|e| e.to_string())?;
    // Serialize account creation and ownership changes across simultaneous spawns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    app_components(&args[0])?;
    if let Some(version) = args.get(1) {
        component(version)?;
    }
    let (root, user) = config()?;
    let (service_uid, _) = crate::unix::lookup_user_ids(&user)
        .map_err(|e| e.to_string())?
        .ok_or("unknown isolation service user")?;
    if service_uid == 0 {
        return Err("isolation service user must be unprivileged".into());
    }
    let identity = super::ensure_app_unix_identity(&args[0])?;
    if identity.ids.uid == 0 || identity.ids.uid == service_uid {
        return Err("app identity must differ from the service and root".into());
    }
    prepare_cgroup(&identity.user_name).map_err(|e| {
        format!(
            "prepare cgroup v2 limits (requires writable cpu, memory and pids controllers): {e}"
        )
    })?;
    prepare_filesystem(
        Path::new(&root),
        &args[0],
        args.get(1).map(String::as_str),
        service_uid,
        &identity.ids,
    )
}

fn prepare_filesystem(
    root: &Path,
    app: &str,
    version: Option<&str>,
    service_uid: u32,
    ids: &tako_spawn::UserIds,
) -> Result<(), String> {
    let (name, environment) = app_components(app)?;
    let root = open_absolute(root).map_err(|e| e.to_string())?;
    let shared_root = ensure_directory(&root, "shared").map_err(|e| e.to_string())?;
    let shared_data = ensure_directory(&shared_root, "data").map_err(|e| e.to_string())?;
    let shared = ensure_directory(&shared_data, "app").map_err(|e| e.to_string())?;
    let shared_gid = ids.supplementary_gids.first().copied().unwrap_or(ids.gid);
    set_owner_mode(&shared_root, service_uid, shared_gid, 0o750).map_err(|e| e.to_string())?;
    set_owner_mode(&shared_data, service_uid, shared_gid, 0o750).map_err(|e| e.to_string())?;
    secure_data_tree(&shared, service_uid, shared_gid, DataAccess::Group)
        .map_err(|e| e.to_string())?;
    let apps = open_child(&root, "apps", true).map_err(|e| e.to_string())?;
    let name = open_child(&apps, name, true).map_err(|e| e.to_string())?;
    let app = open_child(&name, environment, true).map_err(|e| e.to_string())?;
    set_owner_mode(&app, service_uid, ids.gid, 0o750).map_err(|e| e.to_string())?;
    for directory in ["releases", "shared", "data"] {
        let dir = ensure_directory(&app, directory).map_err(|e| e.to_string())?;
        set_owner_mode(&dir, service_uid, ids.gid, 0o750).map_err(|e| e.to_string())?;
    }
    let data = open_child(&app, "data", true).map_err(|e| e.to_string())?;
    let writable = ensure_directory(&data, "app").map_err(|e| e.to_string())?;
    // A rootless image USER retains the service's tako-app group through
    // the runtime's keep-groups. The app-specific parent still blocks traversal
    // by other deployments, which never receive this bind mount.
    secure_data_tree(
        &writable,
        service_uid,
        shared_gid,
        DataAccess::AppRoot { app_uid: ids.uid },
    )
    .map_err(|e| e.to_string())?;
    let private = ensure_directory(&data, "tako").map_err(|e| e.to_string())?;
    secure_data_tree(&private, service_uid, ids.gid, DataAccess::Private)
        .map_err(|e| e.to_string())?;
    let shared = open_child(&app, "shared", true).map_err(|e| e.to_string())?;
    let logs = ensure_directory(&shared, "logs").map_err(|e| e.to_string())?;
    secure_data_tree(&logs, service_uid, ids.gid, DataAccess::Group).map_err(|e| e.to_string())?;
    if let Some(version) = version {
        let releases = open_child(&app, "releases", true).map_err(|e| e.to_string())?;
        let release = open_child(&releases, version, true).map_err(|e| e.to_string())?;
        secure_release(&release, service_uid, ids.gid).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn ensure_directory(parent: &File, name: &str) -> io::Result<File> {
    let name_c = CString::new(name).map_err(io::Error::other)?;
    // SAFETY: names are fixed internal directory names; existing entries are
    // opened with O_NOFOLLOW below, never trusted based on mkdir's result.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0
        && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists
    {
        return Err(io::Error::last_os_error());
    }
    open_child(parent, name, true)
}

#[derive(Clone, Copy)]
enum DataAccess {
    Private,
    Group,
    AppRoot { app_uid: u32 },
    AppEntry { app_uid: u32, migrate_service: bool },
}

fn entry_kind(parent: &File, name: &str) -> io::Result<Option<libc::mode_t>> {
    let name = CString::new(name).map_err(io::Error::other)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: parent remains open and the output storage is uniquely owned.
    let rc = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: fstatat succeeded and initialized the structure.
    Ok(Some(unsafe { stat.assume_init().st_mode } & libc::S_IFMT))
}

fn secure_data_tree(file: &File, uid: u32, gid: u32, access: DataAccess) -> io::Result<()> {
    let private = matches!(access, DataAccess::Private);
    let metadata = file.metadata()?;
    if !metadata.is_dir() && !metadata.is_file() {
        // Sockets, FIFOs, devices and other special entries cannot carry
        // persistent data and may reject or block normal open/chmod paths.
        return Ok(());
    }
    let mode = if metadata.is_dir() {
        if private { 0o700 } else { 0o2770 }
    } else if private {
        0o600
    } else if metadata.mode() & 0o111 != 0 {
        0o770
    } else {
        0o660
    };
    if metadata.is_dir() {
        let child_access = match access {
            // Before the first provision the host service may own legacy
            // files. Later, container UID 0 maps to that same service UID.
            DataAccess::AppRoot { app_uid } => DataAccess::AppEntry {
                app_uid,
                migrate_service: metadata.uid() != uid || metadata.gid() != gid,
            },
            other => other,
        };
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd()))? {
            let name = entry?.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("non-UTF8 data name"))?;
            let Some(kind) = entry_kind(file, name)? else {
                continue;
            };
            match kind {
                libc::S_IFDIR | libc::S_IFREG => {
                    match open_child(file, name, kind == libc::S_IFDIR) {
                        Ok(child) => {
                            let metadata = child.metadata()?;
                            // A concurrent replacement may have changed the
                            // entry type between fstatat and openat.
                            if metadata.is_dir() || metadata.is_file() {
                                secure_data_tree(&child, uid, gid, child_access)?;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.raw_os_error(),
                                Some(libc::ELOOP)
                                    | Some(libc::ENOENT)
                                    | Some(libc::ENXIO)
                                    | Some(libc::ENODEV)
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
                // Skip symlinks and special files instead of opening them as
                // regular files. Provisioning never follows or changes them.
                libc::S_IFLNK | libc::S_IFIFO | libc::S_IFSOCK | libc::S_IFCHR | libc::S_IFBLK => {}
                _ => return Err(io::Error::other("unsupported provisioning entry")),
            }
        }
    }
    // The image chooses its own UID, GID and permissions, including in
    // nested directories. Only migrate files owned by host identities.
    if let DataAccess::AppEntry {
        app_uid,
        migrate_service,
    } = access
        && metadata.uid() != 0
        && metadata.uid() != app_uid
        && !(migrate_service && metadata.uid() == uid)
    {
        return Ok(());
    }
    // Mark the bind source provisioned only after migration succeeds.
    set_owner_mode(file, uid, gid, mode)
}

fn prepare_cgroup(user: &str) -> io::Result<()> {
    std::fs::write(
        "/sys/fs/cgroup/cgroup.subtree_control",
        "+cpu +memory +pids",
    )?;
    let root = Path::new("/sys/fs/cgroup/tako-apps");
    std::fs::create_dir_all(root)?;
    std::fs::write(root.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
    let app = root.join(user);
    std::fs::create_dir_all(&app)?;
    for (name, value) in [
        ("memory.max", "2147483648"),
        ("memory.swap.max", "0"),
        ("pids.max", "512"),
        ("cpu.max", "200000 100000"),
    ] {
        std::fs::write(app.join(name), value)?;
    }
    let file = open_absolute(&app.join("cgroup.procs"))?;
    // Migration runs as euid root before the permanent app identity drop. Keep
    // this file root-owned: the service deliberately has no CAP_DAC_OVERRIDE.
    if unsafe { libc::fchown(file.as_raw_fd(), 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_absolute(path: &Path) -> io::Result<File> {
    let mut file = File::open("/")?;
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other("expected absolute path"));
    }
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("invalid path component"));
        };
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 path"))?;
        file = open_child(&file, name, parts.peek().is_some())?;
    }
    Ok(file)
}

fn open_child(parent: &File, name: &str, directory: bool) -> io::Result<File> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::other("invalid path component"));
    }
    let name = CString::new(name).map_err(io::Error::other)?;
    let flags = libc::O_RDONLY
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent remains open, name is terminated, and returned fd is uniquely owned.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn set_owner_mode(file: &File, uid: u32, gid: u32, mode: u32) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_dir() && (!metadata.is_file() || metadata.nlink() != 1) {
        return Err(io::Error::other(
            "provisioning only accepts directories and singly linked regular files",
        ));
    }
    // SAFETY: operations target the opened inode, never a replaceable path.
    if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0
        || unsafe { libc::fchmod(file.as_raw_fd(), mode as _) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Only the service reads the release metadata. Application files live in
/// the image, and the proxy cache must keep the permissions set at extraction.
fn secure_release(directory: &File, uid: u32, gid: u32) -> io::Result<()> {
    set_owner_mode(directory, uid, gid, 0o750)?;
    let manifest = open_child(directory, "app.json", false)?;
    if !manifest.metadata()?.is_file() {
        return Err(io::Error::other("release app.json must be a regular file"));
    }
    set_owner_mode(&manifest, uid, gid, 0o640)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_provisioning_preserves_read_only_proxy_assets() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let directory = File::open(temp.path()).unwrap();
        let manifest = temp.path().join("app.json");
        std::fs::write(&manifest, b"{}").unwrap();
        let cache = temp
            .path()
            .join(format!(".static-{}/public", "a".repeat(64)));
        std::fs::create_dir_all(&cache).unwrap();
        let asset = cache.join("index.html");
        std::fs::write(&asset, b"content").unwrap();
        std::fs::set_permissions(&asset, std::fs::Permissions::from_mode(0o444)).unwrap();
        let metadata = directory.metadata().unwrap();
        secure_release(&directory, metadata.uid(), metadata.gid()).unwrap();
        assert_eq!(std::fs::metadata(&asset).unwrap().mode() & 0o777, 0o444);
        assert_eq!(directory.metadata().unwrap().mode() & 0o777, 0o750);
        assert_eq!(std::fs::metadata(&manifest).unwrap().mode() & 0o777, 0o640);
        std::fs::hard_link(&manifest, temp.path().join("alias")).unwrap();
        assert!(secure_release(&directory, metadata.uid(), metadata.gid()).is_err());
    }

    #[test]
    fn app_isolation_requires_the_installed_data_root_and_service_principal() {
        let root = Path::new("/opt/tako");
        assert!(check_service_context(root, root, 1000, 1000).is_ok());
        assert!(check_service_context(root, root, 1000, 0).is_ok());
        assert!(check_service_context(root, root, 1000, 1001).is_err());
        assert!(check_service_context(Path::new("/tmp/other"), root, 1000, 1000).is_err());
        assert!(check_service_context(root, root, 0, 0).is_err());
    }

    #[test]
    fn helper_rejects_paths_and_extra_operations() {
        for app in [
            "../production",
            "a/../../etc",
            "/etc",
            "a/b/c",
            "a/",
            "a\n/b",
        ] {
            assert!(app_components(app).is_err(), "{app}");
        }
        assert!(app_components("notes/production").is_ok());
        assert!(run_helper(&["notes/production".into(), "v1".into(), "sh".into()]).is_err());
    }

    #[test]
    fn descriptor_walk_rejects_symlink_components() {
        let temp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc", temp.path().join("escape")).unwrap();
        let parent = File::open(temp.path()).unwrap();
        assert!(open_child(&parent, "escape", true).is_err());
    }

    #[test]
    fn ownership_rejects_hard_linked_files() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"private").unwrap();
        std::fs::hard_link(temp.path().join("file"), temp.path().join("link")).unwrap();
        let file = File::open(temp.path().join("link")).unwrap();
        assert!(
            set_owner_mode(
                &file,
                unsafe { libc::getuid() },
                unsafe { libc::getgid() },
                0o640
            )
            .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn app_data_symlink_does_not_change_private_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("app");
        let private = temp.path().join("tako");
        std::fs::create_dir(&app).unwrap();
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink("../tako", app.join("escape")).unwrap();
        secure_data_tree(
            &File::open(&app).unwrap(),
            unsafe { libc::geteuid() },
            unsafe { libc::getegid() },
            DataAccess::AppRoot {
                app_uid: unsafe { libc::geteuid() },
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(private).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn provisioning_keeps_retained_layers_outside_app_mounts() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = root.join("image-store");
        let app = root.join("apps/web/production");
        let archive = app.join("archives/v1/images").join("a".repeat(64));
        let data = app.join("data/app");
        for dir in [&store, &archive, &data] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .unwrap();
        }
        let digest = "b".repeat(64);
        let layer = store.join(&digest);
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&layer)
            .unwrap();
        std::fs::hard_link(&layer, archive.join(&digest)).unwrap();
        let user = tako_spawn::UserIds {
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            supplementary_gids: vec![],
        };
        let provision = || prepare_filesystem(root, "web/production", None, user.uid, &user);
        symlink(&store, data.join("link")).unwrap();
        provision().unwrap();
        // A redirected bind source itself must fail before OCI runtime sees it.
        std::fs::rename(&data, app.join("data/old")).unwrap();
        symlink(&archive, &data).unwrap();
        assert!(provision().is_err());
        for dir in [&store, &archive] {
            assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
            let object = dir.join(&digest).metadata().unwrap();
            assert_eq!(object.mode() & 0o7777, 0o600);
            assert_eq!(object.nlink(), 2);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootless_image_data_mount_is_group_writable_behind_private_parent() {
        if !crate::unix::is_root() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("apps/web/production");
        std::fs::create_dir_all(&app).unwrap();
        let user = tako_spawn::UserIds {
            uid: 65534,
            gid: 65534,
            supplementary_gids: vec![65532],
        };
        prepare_filesystem(temp.path(), "web/production", None, 65533, &user).unwrap();
        let ownership = |path: &Path| {
            let meta = path.metadata().unwrap();
            (meta.uid(), meta.gid(), meta.mode() & 0o7777)
        };
        use std::os::unix::fs::{PermissionsExt, chown};
        let nested = app.join("data/app/uploads");
        std::fs::create_dir(&nested).unwrap();
        let marker = nested.join("file");
        std::fs::write(&marker, b"before").unwrap();
        // Image USER 1000:1000 mapped through separate subordinate ranges.
        for (path, mode) in [(&nested, 0o700), (&marker, 0o600)] {
            chown(path, Some(101000), Some(201000)).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let image_root = app.join("data/app/root-owned");
        std::fs::write(&image_root, b"private").unwrap();
        chown(&image_root, Some(65533), Some(65533)).unwrap();
        std::fs::set_permissions(&image_root, std::fs::Permissions::from_mode(0o600)).unwrap();
        let legacy = nested.join("legacy");
        std::fs::write(&legacy, b"legacy").unwrap();
        chown(&legacy, Some(user.uid), Some(user.gid)).unwrap();
        prepare_filesystem(temp.path(), "web/production", None, 65533, &user).unwrap();
        assert_eq!(ownership(&nested), (101000, 201000, 0o700));
        assert_eq!(ownership(&marker), (101000, 201000, 0o600));
        assert_eq!(ownership(&image_root), (65533, 65533, 0o600));
        assert_eq!(std::fs::read(marker).unwrap(), b"before");
        assert_eq!(ownership(&legacy), (65533, 65532, 0o660));
        assert_eq!(ownership(&app.join("data")), (65533, 65534, 0o750));
        assert_eq!(ownership(&app.join("data/app")), (65533, 65532, 0o2770));
        assert_eq!(ownership(&app.join("data/tako")), (65533, 65534, 0o700));
        assert_eq!(
            ownership(&temp.path().join("shared/data/app")),
            (65533, 65532, 0o2770)
        );
    }

    #[test]
    fn provisioning_skips_sockets_and_fifos_without_following_or_failing() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let temp = tempfile::tempdir().unwrap();
        let root = File::open(temp.path()).unwrap();
        let directory = temp.path().join("nested");
        std::fs::create_dir(&directory).unwrap();
        let regular = directory.join("value.txt");
        std::fs::write(&regular, b"value").unwrap();
        let fifo = directory.join("events.fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let socket = directory.join("app.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        secure_data_tree(&root, uid, gid, DataAccess::Group).unwrap();
        assert_eq!(
            std::fs::metadata(&regular).unwrap().permissions().mode() & 0o7777,
            0o660
        );
        assert!(std::fs::metadata(&fifo).unwrap().file_type().is_fifo());
        assert!(std::fs::metadata(&socket).unwrap().file_type().is_socket());
    }
}
