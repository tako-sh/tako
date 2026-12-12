//! Rootless Linux supervisor for trusted, locally prepared benchmark bundles.
//! No untrusted host config, multi-tenant IPC or production entry point.
mod jobs;
mod layers;
mod prepare;

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::inotify::{self, CreateFlags, WatchFlags},
    process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, geteuid, pidfd_open, pidfd_send_signal,
        waitid,
    },
};

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Error, Result},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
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

fn runtime(bundle: &Path) -> Command {
    let mut cmd = Command::new("crun");
    cmd.current_dir(bundle)
        .arg("--root")
        .arg(bundle.join("states"))
        .arg("--systemd-cgroup")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

struct Task {
    pid: i32,
    fd: AsyncFd<OwnedFd>,
}

impl Task {
    fn pin(pid: i32, id: &str) -> Result<Self> {
        if pid <= 1 {
            return Err(Error::other("invalid pid"));
        }
        let fd = pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty())?;
        // SAFETY: the registration owns this unique pidfd until it is dropped.
        let fd = unsafe { AsyncFd::register(fd) }?;
        let task = Self { pid, fd };
        // The executable is shared by all replicas. Confirm the generation
        // *after* opening the pidfd so a recycled PID or another replica
        // cannot be adopted or signaled based on the executable alone.
        let scope = format!("takobench-{id}.scope");
        let groups = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        if !groups.lines().any(|line| {
            line.strip_prefix("0::/")
                .is_some_and(|path| path.split('/').any(|part| part == scope))
        }) {
            return Err(Error::other("unexpected task cgroup"));
        }
        Ok(task)
    }

    fn matches(&self, expected: &fs::Metadata) -> Result<bool> {
        let actual = fs::metadata(format!("/proc/{}/exe", self.pid))?;
        if !self.running()? {
            return Err(Error::other("task exited during identity check"));
        }
        Ok((actual.dev(), actual.ino()) == (expected.dev(), expected.ino()))
    }

    // A detached launch may publish the PID before execve completes. Wait
    // only on that pinned task, inside the measured activation interval.
    async fn wait_for_exec(&self, expected: &fs::Metadata) -> Result<()> {
        timeout(Duration::from_secs(1), async {
            while !self.matches(expected)? {
                tokio::select! {
                    exited = self.fd.readable() => {
                        exited?.retain_ready();
                        return Err(Error::other("task exited before exec"));
                    }
                    _ = sleep(Duration::from_millis(1)) => {}
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::other("launched task did not exec the prepared binary"))?
    }

    fn running(&self) -> Result<bool> {
        let mut pollset = [PollFd::new(self.fd.get_ref(), PollFlags::IN)];
        Ok(poll(&mut pollset, Some(&Timespec::default()))? == 0)
    }

    // Probe without consuming status. A pidfd still wakes on death even
    // when waitid reports ECHILD after the supervisor restarts.
    fn wait_errno(&self) -> i32 {
        waitid(
            WaitId::PidFd(self.fd.get_ref().as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .err()
        .map_or(0, |err| err.raw_os_error())
    }

    async fn stop(&self) -> Result<()> {
        if self.running()? {
            if let Err(err) = pidfd_send_signal(self.fd.get_ref(), Signal::TERM)
                && self.running()?
            {
                return Err(err.into());
            }
            timeout(Duration::from_secs(5), self.fd.readable())
                .await??
                .retain_ready();
        }
        Ok(())
    }
}

struct Supervisor {
    bundle: PathBuf,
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
        if !self.bundle.join("states").join(&self.id).try_exists()? {
            self.task = None;
            return Ok(());
        }
        let out = runtime(&self.bundle)
            .args(["state", &self.id])
            .output()
            .await?;
        if !out.status.success() {
            return Err(Error::other("cannot inspect existing task"));
        }
        let state: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        if state["id"] != self.id
            || state["bundle"].as_str().map(Path::new) != Some(self.bundle.as_path())
        {
            return Err(Error::other("unexpected runtime identity"));
        }
        match state["status"].as_str() {
            Some("running") => {
                let pid: i32 = serde_json::from_value(state["pid"].clone())?;
                let task = Task::pin(pid, &self.id)?;
                if !task.matches(&fs::metadata("rootfs/go-http")?)? {
                    return Err(Error::other("unexpected process identity during adoption"));
                }
                self.task = Some(task);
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
        if self.bundle.join("states").join(&self.id).try_exists()?
            && !runtime(&self.bundle)
                .args(["delete", &self.id])
                .status()
                .await?
                .success()
        {
            return Err(Error::other("crun delete failed"));
        }
        self.task = None;
        for path in ["endpoint/http.sock", "pid"] {
            match fs::remove_file(self.bundle.join(path)) {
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
                .open(self.bundle.join("app.log"))?;
            let status = timeout(
                DEADLINE,
                runtime(&self.bundle)
                    .args(["run", "-d", "--pid-file", "pid", "-b", ".", &self.id])
                    .stdout(log)
                    .status(),
            )
            .await??;
            if !status.success() {
                return Err(Error::other("crun run failed"));
            }
            let pid = fs::read_to_string(self.bundle.join("pid"))?
                .trim()
                .parse()
                .map_err(Error::other)?;
            let task = Task::pin(pid, &self.id)?;
            task.wait_for_exec(&fs::metadata("rootfs/go-http")?).await?;
            self.task = Some(task);
        }
        let task = self.task.as_ref().unwrap();
        // Subscribe once on the first missing socket and recheck after
        // installing the watch. Do not keep an inotify fd per running app.
        let mut subscribed = false;
        let mut watch = None;
        // A socket is only a readiness hint. The actual HTTP response is
        // required for success. Wait for exit and retry connection in parallel.
        timeout(DEADLINE, async {
            let mut delay = 1;
            loop {
                match UnixStream::connect(self.bundle.join("endpoint/http.sock")).await {
                    Ok(s) if s.peer_cred()?.pid() == Some(task.pid) => return Ok(s),
                    Ok(_) => return Err(Error::other("wrong Unix peer")),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                    }
                    Err(e) => return Err(e),
                }
                if !subscribed {
                    subscribed = true;
                    watch = watch_socket(&self.bundle.join("endpoint")).ok();
                    continue;
                }
                tokio::select! {
                    ready = async { watch.as_ref().unwrap().readable().await }, if watch.is_some() => {
                        drop(ready?);
                        // A file creation can precede listen(), or be unrelated.
                        // Consume one hint, then rely on the bounded retry.
                        watch = None;
                    }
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

fn watch_socket(directory: &Path) -> Result<AsyncFd<OwnedFd>> {
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&fd, directory, WatchFlags::CREATE | WatchFlags::MOVED_TO)?;
    // SAFETY: the registration exclusively owns this nonblocking inotify fd.
    Ok(unsafe { AsyncFd::register(fd) }?)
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

// All generations share one listener. The client can only select a previously
// admitted generation. It cannot supply a host path, mount or OCI arguments.
enum Registry {
    One(Shared),
    Fleet(HashMap<String, Shared>),
}

async fn register(bundle: PathBuf, fleet: bool) -> Result<(String, Shared)> {
    let meta = bundle.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return Err(Error::other("expected private generation directory"));
    }
    let id = fs::read_to_string(bundle.join("name"))?;
    if id.len() != 12
        || !id.bytes().all(|c| c.is_ascii_alphanumeric())
        || (fleet && bundle.file_name().and_then(|s| s.to_str()) != Some(&id))
    {
        return Err(Error::other("invalid task name"));
    }
    let mut supervisor = Supervisor {
        id: id.clone(),
        bundle,
        task: None,
    };
    supervisor.reconcile().await?;
    Ok((id, Arc::new(Mutex::new(supervisor))))
}

async fn control(mut stream: UnixStream, registry: Arc<Registry>) -> Result<()> {
    if stream.peer_cred()?.uid() != geteuid().as_raw() {
        return Err(Error::other("wrong uid"));
    }
    let op = timeout(Duration::from_secs(1), stream.read_u8()).await??;
    let state = match registry.as_ref() {
        Registry::One(state) => state,
        Registry::Fleet(states) => {
            let mut id = [0; 12];
            timeout(Duration::from_secs(1), stream.read_exact(&mut id)).await??;
            states
                .get(std::str::from_utf8(&id).map_err(Error::other)?)
                .ok_or(Error::other("unknown generation"))?
        }
    };
    let mut supervisor = state.lock().await;
    match op {
        b'S' => supervisor.remove().await?,
        b'?' => (),
        b'A' => {
            // Ensure the tracked task owns the listener. Pingora sends the
            // real HTTP request over its own connection, outside this lock.
            drop(supervisor.activate().await?);
            return stream.write_all(b"+").await;
        }
        b'W' => {
            let task = supervisor.task.as_ref().ok_or(Error::other("no task"))?;
            return stream
                .write_all(format!("{}\n", task.wait_errno()).as_bytes())
                .await;
        }
        _ => return Err(Error::other("unknown command")),
    }
    let pid = supervisor.pid()?.unwrap_or(0);
    stream.write_all(format!("{pid}\n").as_bytes()).await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [command, rest @ ..] = args.as_slice()
        && command == "layers"
    {
        return layers::run(rest);
    }
    let here = File::open(".")?;
    let meta = here.metadata()?;
    if meta.uid() == 0 || meta.uid() != geteuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return Err(Error::other(
            "use a private 0700 directory as an unprivileged user",
        ));
    }
    if let [command, id] = args.as_slice()
        && command == "record-exit"
    {
        return jobs::record_exit(id);
    }
    here.try_lock()?;
    match args.as_slice() {
        [command] if command == "job" => return jobs::run().await,
        [command, layout, digest] if command == "prepare" => {
            return prepare::prepare(Path::new(layout), &std::env::current_dir()?, digest);
        }
        [] => {}
        [mode] if mode == "fleet" => {}
        _ => {
            return Err(Error::other(
                "expected prepare LAYOUT SHA256 or no arguments",
            ));
        }
    }
    let base = std::env::current_dir()?;
    let (registry, port) = if args.is_empty() {
        let (_, state) = register(base, false).await?;
        let port = std::env::var("TAKO_BENCH_BACKEND_PORT")
            .map_err(Error::other)?
            .parse::<u16>()
            .map_err(Error::other)?;
        (Registry::One(state), port)
    } else {
        let apps = base.join("apps");
        if !apps.symlink_metadata()?.is_dir() {
            return Err(Error::other("expected local apps directory"));
        }
        let mut states = HashMap::new();
        for entry in fs::read_dir(apps)? {
            let (id, state) = register(entry?.path(), true).await?;
            states.insert(id, state);
        }
        (Registry::Fleet(states), 0)
    };
    if Path::new("control").try_exists()? {
        fs::remove_file("control")?;
    }
    let control_socket = UnixListener::bind("control")?;
    fs::set_permissions("control", fs::Permissions::from_mode(0o600))?;
    // Standalone measurements use loopback. Through Tako the supervisor
    // only exposes its private control socket and never forwards HTTP.
    let http = if port == 0 {
        None
    } else {
        Some(TcpListener::bind(("127.0.0.1", port)).await?)
    };
    let state = Arc::new(registry);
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
            c = async { http.as_ref().unwrap().accept().await }, if http.is_some() => {
                let (stream, _) = c?;
                tokio::spawn(async move {
                    let _permit = permit;
                    let Registry::One(state) = shared.as_ref() else { return; };
                    if let Ok(Err(e)) = timeout(Duration::from_secs(35), serve(stream,state.clone())).await {
                        eprintln!("request: {e}");
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn launch_checks_the_same_pinned_process_across_exec() -> Result<()> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line && exec /bin/sleep 10"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().unwrap() as i32;
        let fd = pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty())?;
        // SAFETY: the registration owns the pidfd for the child.
        let task = Task {
            pid,
            fd: unsafe { AsyncFd::register(fd) }?,
        };
        let expected = fs::metadata("/bin/sleep")?;
        assert!(!task.matches(&expected)?);
        let release = async {
            sleep(Duration::from_millis(5)).await;
            child.stdin.take().unwrap().write_all(b"start\n").await
        };
        tokio::try_join!(task.wait_for_exec(&expected), release)?;
        assert!(task.matches(&expected)?);
        child.kill().await?;
        assert!(task.wait_for_exec(&expected).await.is_err());
        Ok(())
    }
}
