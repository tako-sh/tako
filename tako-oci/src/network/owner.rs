//! The network owner has an independent systemd lifetime. Runtime replacement
//! rejoins its user, mount and network namespaces without changing live links.
use super::ports;
use crate::namespaces;
use std::{
    fs::{self, File},
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
            net::{SocketAddr, UnixDatagram},
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

fn notify() -> io::Result<()> {
    let Some(address) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let addr = match address.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(address)?,
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    Ok(())
}

fn helper(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("NOTIFY_SOCKET")
        .kill_on_drop(true)
        .stdin(Stdio::null());
    command
}

pub(super) fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.permissions().mode() & 0o077 != 0
    {
        return Err(io::Error::other(format!(
            "Insecure network runtime directory {}",
            dir.display()
        )));
    }
    Ok(())
}

pub(super) fn owner_netns(dir: &Path) -> io::Result<PathBuf> {
    let pid = fs::read_to_string(dir.join("owner.pid"))?
        .trim()
        .parse::<u32>()
        .map_err(io::Error::other)?;
    fs::read_link(format!("/proc/{pid}/ns/net"))
}

pub async fn serve_owner(path: &Path) -> Result<(), String> {
    run(path)
        .await
        .map_err(|e| format!("Starting rootless network owner: {e}"))
}

async fn run(path: &Path) -> io::Result<()> {
    if rustix::process::geteuid().is_root() {
        return Err(io::Error::other(
            "Network owner requires a non-root service account",
        ));
    }
    private_dir(path)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("owner.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let socket = path.join(ports::SOCKET);
    let pidfile = path.join("owner.pid");
    for file in [&pidfile, &socket] {
        if let Err(e) = fs::remove_file(file)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    // The sleep process is an independent user unit. Neither replacing the
    // daemon nor restarting this broker should destroy namespace bind mounts.
    let unit = std::env::var("TAKO_NETWORK_ANCHOR").map_err(io::Error::other)?;
    if !unit.starts_with("tako-runtime-anchor")
        || !unit.ends_with(".service")
        || !unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    {
        return Err(io::Error::other("Invalid network anchor unit"));
    }
    let status = helper("systemctl")
        .args(["--user", "show", "--property=MainPID", "--value", &unit])
        .output()
        .await?;
    let raw = String::from_utf8_lossy(&status.stdout)
        .trim()
        .parse::<i32>()
        .map_err(io::Error::other)?;
    if !status.status.success() || raw <= 1 {
        return Err(io::Error::other("Missing rootless anchor"));
    }
    let pid = raw.to_string();
    let fd = rustix::process::pidfd_open(
        rustix::process::Pid::from_raw(raw)
            .ok_or_else(|| io::Error::other("Invalid anchor PID"))?,
        rustix::process::PidfdFlags::empty(),
    )?;
    // SAFETY: The new pidfd is owned exclusively until deregistration.
    let anchor = unsafe { tokio::io::unix::AsyncFd::register(fd) }?;
    // Type=exec only establishes that unshare itself executed. Wait for
    // the completed mappings and distinct namespaces before starting slirp.
    tokio::time::timeout(Duration::from_secs(15), async {
        while !anchor_ready(&pid) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .map_err(|_| io::Error::other("Rootless namespace anchor unavailable"))?;

    let mut uplink = start_uplink(helper("slirp4netns"), &pid).await?;
    let resolv = path.join("owner-resolv.conf");
    fs::write(&resolv, "nameserver 10.0.2.3\n")?;
    // Host resolver stubs on 127.0.0.53 are unreachable in a private netns.
    // Bind only inside the private mount namespace, including for skopeo.
    let namespaces = namespaces::NamespaceSet::resolver(raw as u32)?;
    let mut command = helper("/usr/bin/true");
    namespaces::attach_bind_mount(
        command.as_std_mut(),
        namespaces,
        &resolv,
        c"/etc/resolv.conf",
    )?;
    if !command.status().await?.success() {
        return Err(io::Error::other("Setting runtime DNS failed"));
    }
    let listener = tokio::net::UnixListener::bind(&socket)?;
    fs::write(path.join("owner.pid.tmp"), format!("{pid}\n"))?;
    fs::rename(path.join("owner.pid.tmp"), &pidfile)?;
    notify()?;
    let result = tokio::select! {
        _ = anchor.readable() => Err(io::Error::other("Network anchor exited")),
        status = uplink.wait() => Err(io::Error::other(format!("slirp4netns exited: {}", status?))),
        result = ports::broker(listener) => result,
    };
    let _ = fs::remove_file(pidfile);
    result
}

// slirp4netns writes its experimental IPv6 warning to stdout and diagnostics
// to stderr. It never reads stdin, so give fd 0 a dedicated write-only pipe.
async fn start_uplink(mut command: Command, pid: &str) -> io::Result<tokio::process::Child> {
    let (writer, mut ready) = tokio::net::unix::pipe::pipe()?;
    let uplink = command
        .args([
            "--configure",
            "--disable-host-loopback",
            "--enable-ipv6",
            "--ready-fd=0",
            "--netns-type=path",
        ])
        .arg(format!("--userns-path=/proc/{pid}/ns/user"))
        .arg(format!("/proc/{pid}/ns/net"))
        .arg("tap0")
        .stdin(Stdio::from(writer.into_blocking_fd()?))
        .spawn()?;
    drop(command);
    let byte = tokio::time::timeout(Duration::from_secs(15), ready.read_u8())
        .await
        .map_err(io::Error::other)??;
    if byte != b'1' {
        return Err(io::Error::other("slirp4netns failed to initialize"));
    }
    Ok(uplink)
}

fn anchor_ready(pid: &str) -> bool {
    let uid = rustix::process::geteuid().as_raw();
    let dir = PathBuf::from(format!("/proc/{pid}"));
    dir.metadata().is_ok_and(|m| m.uid() == uid)
        && fs::read_to_string(dir.join("comm")).is_ok_and(|comm| comm.trim() == "sleep")
        && fs::read_to_string(dir.join("uid_map")).is_ok_and(|map| {
            let mut fields = map.split_whitespace();
            fields.next() == Some("0")
                && fields.next() == Some(uid.to_string().as_str())
                && fields.next() == Some("1")
                && fields.next().is_some()
        })
        && ["user", "net", "mnt"].into_iter().all(|kind| {
            let path = format!("ns/{kind}");
            let target = fs::read_link(dir.join(&path));
            let current = fs::read_link(Path::new("/proc/self").join(path));
            matches!((target, current), (Ok(target), Ok(current)) if target != current)
        })
}

#[tokio::test]
async fn slirp_diagnostics_are_never_readiness_signals() {
    let mut helper_with_warning = helper("sh");
    helper_with_warning.args([
        "-ec",
        r#"test "$4" = --ready-fd=0; echo 'WARNING: IPv6'; printf 1 >&0"#,
        "slirp",
    ]);
    let mut child = start_uplink(helper_with_warning, "123").await.unwrap();
    assert!(child.wait().await.unwrap().success());

    let mut failed = helper("sh");
    failed.args(["-ec", "printf 1; exit 1", "slirp"]);
    assert_eq!(
        start_uplink(failed, "123").await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}
