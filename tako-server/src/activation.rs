//! systemd owns the listening sockets. Pingora adopts them through its
//! upgrade FD table. A reload child inherits only those sockets and a
//! one-shot readiness pipe. Until it responds the old process keeps serving.
use std::{
    collections::BTreeSet,
    env,
    io::{self, Error, Write},
    net::TcpListener,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::net::UnixStream,
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    signal::unix::{SignalKind, signal},
};

const READY_FD: &str = "TAKO_PROXY_READY_FD";
static LISTENERS: OnceLock<Vec<i32>> = OnceLock::new();

fn cloexec(fd: i32, flags: i32) -> io::Result<()> {
    // SAFETY: fcntl only sets descriptor flags on this inherited descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn verify_activation(count: i32) -> io::Result<()> {
    if env::var("LISTEN_PID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        != Some(std::process::id())
        || env::var("LISTEN_FDS")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            != Some(count)
    {
        return Err(Error::other("invalid activation PID or socket count"));
    }
    for fd in 3..3 + count {
        cloexec(fd, libc::FD_CLOEXEC)?;
    }
    Ok(())
}

pub(crate) fn install(
    server: &pingora_core::server::Server,
    config: &crate::proxy::ProxyConfig,
    private: Option<&str>,
) -> io::Result<()> {
    let Some(count) = env::var_os("LISTEN_FDS") else {
        return Ok(());
    };
    if env::var_os(READY_FD).is_none()
        && env::var("LISTEN_PID").as_deref() != Ok(&std::process::id().to_string())
    {
        return Err(Error::other("activation PID mismatch"));
    }
    let mut expected = BTreeSet::new();
    for port in [config.http_port, config.https_port] {
        expected.insert(format!("0.0.0.0:{port}"));
        expected.insert(format!("[::]:{port}"));
    }
    if let Some(addr) = private {
        expected.insert(addr.to_owned());
    }
    if let Some(port) = config.metrics_port {
        expected.insert(format!("127.0.0.1:{port}"));
    }
    if count.to_str().and_then(|s| s.parse::<usize>().ok()) != Some(expected.len()) {
        return Err(Error::other("missing activated listener"));
    }
    let descriptors: Vec<_> = (3..3 + expected.len() as i32).collect();
    for &fd in &descriptors {
        cloexec(fd, libc::FD_CLOEXEC)?;
        let mut accepting: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&accepting) as libc::socklen_t;
        // SAFETY: both pointers refer to writable values with the supplied size.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                (&mut accepting as *mut libc::c_int).cast(),
                &mut size,
            )
        } != 0
            || accepting != 1
        {
            return Err(Error::other("activation descriptor is not listening"));
        }
        // SAFETY: validated systemd descriptor. Ownership passes to Pingora,
        // which consumes it when binding this exact listening address.
        let listener = std::mem::ManuallyDrop::new(unsafe { TcpListener::from_raw_fd(fd) });
        let addr = listener.local_addr()?.to_string();
        if !expected.remove(&addr) {
            return Err(Error::other("unexpected or duplicate activated listener"));
        }
        listener.set_nonblocking(true)?;
        server.listen_fds().lock().add(addr, fd);
    }
    LISTENERS
        .set(descriptors)
        .map_err(|_| Error::other("activation repeated"))
}

pub(crate) fn ready() {
    if let Ok(value) = env::var(READY_FD) {
        let fd = value.parse::<i32>().expect("readiness descriptor");
        // SAFETY: only the replacement inherits the child half of the pair.
        let mut stream = unsafe { UnixStream::from_raw_fd(fd) };
        stream.write_all(b"R").expect("notify retiring proxy");
    } else if let Err(error) = crate::supervision::notify("READY=1") {
        tracing::error!(%error, "Could not notify systemd");
    }
}

async fn replace() -> io::Result<()> {
    let descriptors = LISTENERS
        .get()
        .ok_or_else(|| Error::other("reload requires systemd sockets"))?;
    let (receiver, sender) = UnixStream::pair()?;
    receiver.set_nonblocking(true)?;
    let mut receiver = tokio::net::UnixStream::from_std(receiver)?;
    let fd = sender.as_raw_fd();
    let mut command = Command::new(
        env::args_os()
            .next()
            .ok_or_else(|| Error::other("missing proxy path"))?,
    );
    command
        .args(env::args_os().skip(1))
        .env(READY_FD, fd.to_string())
        .env_remove("WATCHDOG_PID");
    // SAFETY: only async-signal-safe fcntl calls after fork.
    unsafe {
        command.pre_exec(move || {
            for &listener in descriptors {
                cloexec(listener, 0)?;
            }
            cloexec(fd, 0)
        });
    }
    let mut child = command.spawn()?;
    drop(sender);
    let result: io::Result<()> = async {
        let ready = tokio::time::timeout(Duration::from_secs(30), receiver.read_u8()).await??;
        if ready != b'R' || child.try_wait()?.is_some() {
            return Err(Error::other("replacement did not become ready"));
        }
        let pid = child
            .id()
            .ok_or_else(|| Error::other("replacement exited"))?;
        crate::supervision::notify(&format!("MAINPID={pid}\nREADY=1"))?;
        // The replacement is now the supervised main process. The old runtime
        // will exit after Pingora drains, so it must not own the child anymore.
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

pub(crate) fn reload_handler(
    sql: std::sync::Arc<crate::databases::gateway::Gateway>,
) -> io::Result<()> {
    let mut events = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        while events.recv().await.is_some() {
            match replace().await {
                Ok(()) => {
                    // SAFETY: signal only this retiring Pingora process.
                    unsafe { libc::raise(libc::SIGTERM) };
                    break;
                }
                Err(error) => {
                    sql.reclaim();
                    tracing::error!(%error, "Proxy replacement failed, continuing to serve")
                }
            }
        }
    });
    Ok(())
}
