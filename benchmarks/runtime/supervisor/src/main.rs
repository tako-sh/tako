//! Linux experiment. One known, read-only scratch bundle and one fixed HTTP
//! route. No untrusted config, multi-tenant IPC, or production entry point.
mod prepare;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Error, Result},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, unix::AsyncFd},
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    process::Command,
    sync::{Mutex, Semaphore},
    time::{sleep, timeout},
};

const DEADLINE: Duration = Duration::from_secs(15);

fn runtime() -> Command {
    let mut cmd = Command::new("crun");
    cmd.args(["--root", "states", "--systemd-cgroup"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

struct Task {
    pid: i32,
    fd: AsyncFd<OwnedFd>,
}

impl Task {
    fn open(pid: i32) -> Result<Self> {
        if pid <= 1 {
            return Err(Error::other("invalid pid"));
        }
        // SAFETY: no pointers. On success this process owns the new pidfd.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if raw < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: OwnedFd retains the same unique pidfd until the registration is dropped.
        let fd = unsafe { AsyncFd::register(OwnedFd::from_raw_fd(raw as i32)) }?;
        let task = Self { pid, fd };
        let expected = fs::metadata("rootfs/go-http")?;
        let actual = fs::metadata(format!("/proc/{pid}/exe"))?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) || !task.running()? {
            return Err(Error::other("unexpected process identity"));
        }
        Ok(task)
    }

    fn running(&self) -> Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll points to one initialized entry for the duration of this call.
        match unsafe { libc::poll(&mut poll, 1, 0) } {
            -1 => Err(Error::last_os_error()),
            0 => Ok(true),
            _ => Ok(false),
        }
    }

    async fn stop(&self) -> Result<()> {
        if self.running()? {
            // SAFETY: a null siginfo requests the normal kill(2) semantics.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.fd.as_raw_fd(),
                    libc::SIGTERM,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if rc < 0 && self.running()? {
                return Err(Error::last_os_error());
            }
            timeout(Duration::from_secs(5), self.fd.readable())
                .await??
                .retain_ready();
        }
        Ok(())
    }
}

struct Supervisor {
    id: String,
    task: Option<Task>,
}

impl Supervisor {
    fn pid(&self) -> Result<Option<i32>> {
        match &self.task {
            Some(t) if t.running()? => Ok(Some(t.pid)),
            _ => Ok(None),
        }
    }

    // A daemon restart loses parenthood, so only adopt a task that the OCI
    // runtime itself identifies as running in this exact prepared bundle.
    async fn reconcile(&mut self) -> Result<()> {
        if !Path::new("states").join(&self.id).try_exists()? {
            self.task = None;
            return Ok(());
        }
        let out = runtime().args(["state", &self.id]).output().await?;
        if !out.status.success() {
            return Err(Error::other("cannot inspect existing task"));
        }
        let state: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        let here = std::env::current_dir()?;
        if state["id"] != self.id || state["bundle"].as_str().map(Path::new) != Some(&here) {
            return Err(Error::other("unexpected runtime identity"));
        }
        match state["status"].as_str() {
            Some("running") => {
                let pid: i32 = serde_json::from_value(state["pid"].clone())?;
                self.task = Some(Task::open(pid)?);
                Ok(())
            }
            Some("stopped") => self.remove().await,
            _ => Err(Error::other("incomplete task, manual inspection required")),
        }
    }

    async fn remove(&mut self) -> Result<()> {
        if let Some(t) = &self.task {
            t.stop().await?;
        }
        if Path::new("states").join(&self.id).try_exists()?
            && !runtime()
                .args(["delete", &self.id])
                .status()
                .await?
                .success()
        {
            return Err(Error::other("crun delete failed"));
        }
        self.task = None;
        for path in ["endpoint/http.sock", "pid"] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => (),
            }
        }
        Ok(())
    }

    async fn activate(&mut self) -> Result<UnixStream> {
        if self.pid()?.is_none() {
            self.reconcile().await?;
        }
        if self.pid()?.is_none() {
            self.remove().await?;
            let log = OpenOptions::new()
                .create(true)
                .append(true)
                .open("app.log")?;
            let status = timeout(
                DEADLINE,
                runtime()
                    .args(["run", "-d", "--pid-file", "pid", "-b", ".", &self.id])
                    .stdout(log)
                    .status(),
            )
            .await??;
            if !status.success() {
                return Err(Error::other("crun run failed"));
            }
            let pid = fs::read_to_string("pid")?
                .trim()
                .parse()
                .map_err(Error::other)?;
            self.task = Some(Task::open(pid)?);
        }
        let task = self.task.as_ref().unwrap();
        // A socket is only a readiness hint. The actual HTTP response is
        // required for success. Wait for exit and retry connection in parallel.
        timeout(DEADLINE, async {
            let mut delay = 1;
            loop {
                match UnixStream::connect("endpoint/http.sock").await {
                    Ok(s) if s.peer_cred()?.pid() == Some(task.pid) => return Ok(s),
                    Ok(_) => return Err(Error::other("wrong Unix peer")),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        ()
                    }
                    Err(e) => return Err(e),
                }
                tokio::select! {
                    exited = task.fd.readable() => {
                        exited?.retain_ready();
                        return Err(Error::other("task exited before readiness"));
                    }
                    _ = sleep(Duration::from_millis(delay)) => delay = (delay * 2).min(32)
                }
            }
        })
        .await?
    }
}

type Shared = Arc<Mutex<Supervisor>>;

async fn serve(mut client: TcpStream, state: Shared) -> Result<()> {
    let mut buf = [0; 8192];
    let mut count = 0;
    while !buf[..count].windows(4).any(|b| b == b"\r\n\r\n") {
        let n = client.read(&mut buf[count..]).await?;
        if n == 0 {
            return Err(Error::other("incomplete benchmark request"));
        }
        count += n;
    }
    if !buf.starts_with(b"GET / HTTP/1.") {
        return Err(Error::other("only GET / supported"));
    }
    let mut upstream = state.lock().await.activate().await?;
    upstream
        .write_all(b"GET / HTTP/1.0\r\nHost: bench.localhost\r\n\r\n")
        .await?;
    tokio::io::copy(&mut upstream, &mut client).await?;
    client.shutdown().await
}

async fn control(mut stream: UnixStream, state: Shared) -> Result<()> {
    if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(Error::other("wrong uid"));
    }
    let op = timeout(Duration::from_secs(1), stream.read_u8()).await??;
    let mut supervisor = state.lock().await;
    match op {
        b'S' => supervisor.remove().await?,
        b'?' => (),
        _ => return Err(Error::other("unknown command")),
    }
    let pid = supervisor.pid()?.unwrap_or(0);
    stream.write_all(format!("{pid}\n").as_bytes()).await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let here = File::open(".")?;
    let meta = here.metadata()?;
    if meta.uid() == 0 || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
        return Err(Error::other(
            "use a private 0700 directory as an unprivileged user",
        ));
    }
    here.try_lock()?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, layout, digest] if command == "prepare" => {
            return prepare::prepare(Path::new(layout), &std::env::current_dir()?, digest);
        }
        [] => {}
        _ => {
            return Err(Error::other(
                "expected prepare LAYOUT SHA256 or no arguments",
            ));
        }
    }
    let id = fs::read_to_string("name")?;
    if id.len() != 12 || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Error::other("invalid task name"));
    }
    let mut supervisor = Supervisor { id, task: None };
    supervisor.reconcile().await?;
    if Path::new("control").try_exists()? {
        fs::remove_file("control")?;
    }
    let control_socket = UnixListener::bind("control")?;
    fs::set_permissions("control", fs::Permissions::from_mode(0o600))?;
    let port = std::env::var("TAKO_BENCH_BACKEND_PORT")
        .map_err(Error::other)?
        .parse::<u16>()
        .map_err(Error::other)?;
    let http = TcpListener::bind(("127.0.0.1", port)).await?;
    let state = Arc::new(Mutex::new(supervisor));
    let slots = Arc::new(Semaphore::new(64));
    loop {
        let permit = slots.clone().acquire_owned().await.unwrap();
        let shared = state.clone();
        tokio::select! {
            c = control_socket.accept() => {
                let (stream, _) = c?;
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = control(stream,shared).await {eprintln!("control: {e}");}
                });
            }
            c = http.accept() => {
                let (stream, _) = c?;
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Ok(Err(e)) = timeout(Duration::from_secs(35), serve(stream,shared)).await {
                        eprintln!("request: {e}");
                    }
                });
            }
        }
    }
}
