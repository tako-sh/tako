//! Worker process supervisor.
//!
//! One `WorkerSupervisor` per deployed app. Lifecycle:
//!
//! - `workers >= 1` (always-on): spawn N workers on `start`, respawn any that
//!   exit unexpectedly.
//! - `workers == 0` (scale-to-zero): the dispatcher starts one worker to register
//!   the release's schedules, then wakes worker groups for runnable work.
//!   Workers exit after their idle window.
//!
//! `shutdown(timeout)` SIGTERMs all workers, waits, and SIGKILLs anything
//! still alive after the timeout. Used by the drain path.

use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

/// After a worker crashes (non-zero exit before claiming any runs), refuse
/// to respawn or accept enqueues until this window elapses. Gives the user
/// a clear error at the next enqueue instead of a silent crash loop.
const UNHEALTHY_COOLDOWN: Duration = Duration::from_secs(5);

/// Callback invoked once per line of worker stdout/stderr when
/// [`WorkerSpec::log_sink`] is set. `is_stderr` is `true` for stderr.
pub type WorkerLogSink = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// One named worker group. Empty `WorkerSpec.lanes` means a single
/// `"default"` lane that uses `workers` / `concurrency`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerLane {
    pub name: String,
    pub workers: u32,
    pub concurrency: u32,
    pub command: Option<Vec<OsString>>,
}

/// Keep the returned directory alive until Podman has finished with the
/// container. A failed spawn or a cancelled operation drops it immediately.
#[must_use = "the bootstrap mount must outlive container startup"]
pub fn configure_podman(
    cmd: &mut Command,
    args: &[impl AsRef<std::ffi::OsStr>],
    env: &HashMap<String, String>,
) -> std::io::Result<Option<tempfile::TempDir>> {
    #[cfg(target_os = "linux")]
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/shm"));
    #[cfg(not(target_os = "linux"))]
    let root = std::env::temp_dir();
    configure_podman_in(cmd, args, env, &root)
}

/// Podman reads --env-file /dev/stdin from an unlinked file. A large
/// envelope travels in a per-launch read-only mount, keeping it out of
/// both the host and container execve environments.
fn configure_podman_in(
    cmd: &mut Command,
    args: &[impl AsRef<std::ffi::OsStr>],
    env: &HashMap<String, String>,
    root: &Path,
) -> std::io::Result<Option<tempfile::TempDir>> {
    use std::io::{Seek, Write};
    use std::os::unix::fs::PermissionsExt;
    use tako_core::bootstrap::{
        CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, CONTAINER_BOOTSTRAP_PATH,
        TAKO_BOOTSTRAP_DATA_ENV,
    };
    let mut file = tempfile::tempfile()?;
    let mut bootstrap = None;
    for (name, value) in env {
        if name.is_empty()
            || !name.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric())
            || value.contains('\0')
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid Podman environment name or value",
            ));
        }
        if name == TAKO_BOOTSTRAP_DATA_ENV && value.len() > CONTAINER_BOOTSTRAP_INLINE_LIMIT {
            // The host directory is private to the server. Only the file
            // itself is mounted, readable by any image UID.
            let directory = tempfile::Builder::new()
                .prefix("tako-bootstrap-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(root)?;
            let path = directory.path().join("bootstrap.json");
            std::fs::write(&path, value)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
            let source = path
                .to_str()
                .filter(|s| path.is_absolute() && !s.contains([',', '\n', '\r']))
                .ok_or_else(|| std::io::Error::other("Invalid bootstrap mount path"))?;
            let run = args
                .iter()
                .position(|arg| arg.as_ref() == "run")
                .ok_or_else(|| std::io::Error::other("Missing Podman run command"))?;
            cmd.args(&args[..=run])
                .arg(format!(
                    "--mount=type=bind,src={source},dst={CONTAINER_BOOTSTRAP_PATH},ro"
                ))
                .args(&args[run + 1..]);
            writeln!(file, "{name}={CONTAINER_BOOTSTRAP_MARKER}")?;
            bootstrap = Some(directory);
        } else if name.len() + value.len() + 2 > 128 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Variable '{name}' exceeds the Linux environment limit. Use an SDK secret instead."
                ),
            ));
        } else if value.contains(['\n', '\r']) || name.len() + value.len() + 2 >= 65536 {
            // Inherit only credential names that cannot fit one scanner
            // line. Never let app loader settings reach the host process.
            let suffix = name.rsplit('_').next().unwrap_or_default();
            if !matches!(
                suffix,
                "KEY"
                    | "PEM"
                    | "CERT"
                    | "CERTIFICATE"
                    | "CREDENTIALS"
                    | "SECRET"
                    | "PASSWORD"
                    | "TOKEN"
            ) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "Podman cannot safely forward multiline or oversized variable '{name}'. Use an SDK secret instead."
                    ),
                ));
            }
            cmd.env(name, value);
            writeln!(file, "{name}")?;
        } else {
            writeln!(file, "{name}={value}")?;
        }
    }
    if bootstrap.is_none() {
        cmd.args(args);
    }
    file.rewind()?;
    cmd.stdin(file);
    Ok(bootstrap)
}

/// Static configuration for a single app's workers.
#[derive(Clone)]
pub struct WorkerSpec {
    /// Human-readable app identifier (for logs).
    pub app: String,
    /// Number of always-on workers. `0` = scale-to-zero.
    pub workers: u32,
    /// Per-worker concurrency (passed as env var).
    pub concurrency: u32,
    /// Idle-exit timeout for scale-to-zero workers (ms). `0` = never exit.
    pub idle_timeout_ms: u64,
    /// Default program and arguments for lanes without a command override.
    pub command: Vec<OsString>,
    /// Working directory for the worker process.
    pub cwd: PathBuf,
    /// Extra env vars (merged on top of `build_base_env`).
    pub env: HashMap<String, String>,
    /// Secrets to hand the worker via fd 3. Mirror of the HTTP
    /// instance's runtime ABI — the SDK reads JSON from fd 3 at startup
    /// and populates `tako.secrets` from `tako.sh`.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub secrets: HashMap<String, String>,
    /// Storage bindings to hand the worker via fd 3.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub storages: HashMap<String, tako_core::StorageBinding>,
    /// Database connections to hand the worker via fd 3.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub databases: HashMap<String, tako_core::DatabaseConnection>,
    /// KV store connections to hand the worker via fd 3.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub kv: HashMap<String, tako_core::KvConnection>,
    /// Optional per-line log sink. When `Some`, the supervisor pipes
    /// stdout/stderr and forwards each line. When `None`, inherits the
    /// parent's stdio (production default — lets journald/systemd capture
    /// it).
    pub log_sink: Option<WorkerLogSink>,
    /// Optional production process isolation for server-managed workers.
    pub isolation: Option<tako_spawn::ProcessIsolation>,
    /// Named worker groups. Empty uses a single default lane.
    pub lanes: Vec<WorkerLane>,
    /// Workers run outside Tako, such as always-on Compose services. The
    /// supervisor never spawns them; they claim work through the socket.
    pub external: bool,
    /// Podman receives app variables through an anonymous env file on stdin.
    pub container: bool,
}

impl WorkerSpec {
    /// A runtime whose workers Tako never spawns. `build` is the release the
    /// workers run, which alone may register schedules.
    pub fn external(app: &str, build: &str) -> Self {
        Self {
            app: app.to_string(),
            workers: 0,
            // Each worker sets its own concurrency (`TAKO_WORKER_CONCURRENCY`).
            concurrency: u32::MAX,
            idle_timeout_ms: 0,
            command: Vec::new(),
            cwd: PathBuf::new(),
            env: HashMap::from([("TAKO_BUILD".to_string(), build.to_string())]),
            secrets: HashMap::new(),
            storages: HashMap::new(),
            databases: HashMap::new(),
            kv: HashMap::new(),
            log_sink: None,
            isolation: None,
            lanes: Vec::new(),
            external: true,
            container: false,
        }
    }

    /// Env vars this supervisor always sets for workers, independent of
    /// the caller-supplied `env`. Caller's `env` is layered on top.
    fn resolved_lanes(&self) -> Vec<WorkerLane> {
        if self.lanes.is_empty() {
            vec![WorkerLane {
                name: "default".into(),
                workers: self.workers,
                concurrency: self.concurrency,
                command: None,
            }]
        } else {
            self.lanes.clone()
        }
    }

    fn effective_env(&self, lane: &WorkerLane) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = self.env.clone();
        env.insert(
            "TAKO_WORKER_CONCURRENCY".into(),
            lane.concurrency.to_string(),
        );
        let idle_timeout_ms = if lane.workers == 0 {
            self.idle_timeout_ms
        } else {
            0
        };
        env.insert(
            "TAKO_WORKER_IDLE_TIMEOUT_MS".into(),
            idle_timeout_ms.to_string(),
        );
        env.insert("TAKO_WORKFLOW_WORKER".into(), lane.name.clone());
        env
    }
}

#[derive(thiserror::Error, Debug)]
pub enum SupervisorError {
    #[error("worker spec has empty command")]
    EmptyCommand,
    #[error("spawn failed: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("worker unhealthy: {0}")]
    Unhealthy(String),
}

pub struct WorkerSupervisor {
    spec: WorkerSpec,
    state: Arc<Mutex<State>>,
}

struct ChildEntry {
    child: Child,
    container: Option<String>,
    _bootstrap: Option<tempfile::TempDir>,
    lane: String,
    spawned_at: Instant,
    /// Value of `health.runs_claimed_total` at spawn time. If the child
    /// exits and this counter hasn't advanced, the worker never managed
    /// to claim a single run — a strong signal its bootstrap is broken.
    claimed_snapshot: u64,
}

impl ChildEntry {
    fn force_stop(&mut self) -> std::io::Result<()> {
        // SIGKILL cannot be forwarded by the Podman client. Explicitly
        // terminate this worker, never every replica in the same lane.
        let result = self.child.start_kill();
        if let Some(name) = self.container.take() {
            let mut cleanup = Command::new("podman")
                .args(["rm", "--force", "--ignore", "--time", "0", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            tokio::spawn(async move {
                if !matches!(tokio::time::timeout(Duration::from_secs(15), cleanup.wait()).await, Ok(Ok(status)) if status.success())
                {
                    tracing::warn!(%name, "Could not remove worker container");
                }
            });
        }
        result
    }
}

#[derive(Default)]
struct WorkerHealth {
    /// Monotonically-increasing count of `notify_claimed()` calls — bumped
    /// by the enqueue-socket handler whenever a worker successfully claims
    /// a run.
    runs_claimed_total: u64,
    /// When `Some(t)` and `now < t`, the supervisor refuses to spawn new
    /// workers and the enqueue RPC returns an error. Cleared on the next
    /// successful claim.
    unhealthy_until: Option<Instant>,
    last_error: Option<String>,
}

struct State {
    children: Vec<ChildEntry>,
    shutting_down: bool,
    health: WorkerHealth,
}

impl WorkerSupervisor {
    pub(crate) fn working_directory(&self) -> &Path {
        &self.spec.cwd
    }

    pub(crate) fn begin_drain(&self) {
        let mut state = self.state.lock();
        if state.shutting_down {
            return;
        }
        state.shutting_down = true;
        for entry in &state.children {
            #[cfg(unix)]
            unsafe {
                if let Some(pid) = entry.child.id() {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
        }
    }

    pub(crate) fn remaining_children(&self) -> usize {
        let mut state = self.state.lock();
        state
            .children
            .retain_mut(|entry| !matches!(entry.child.try_wait(), Ok(Some(_))));
        state.children.len()
    }

    pub(crate) fn force_stop(&self) -> (usize, usize) {
        let mut state = self.state.lock();
        state.shutting_down = true;
        let mut signalled = 0;
        let mut errors = 0;
        for entry in &mut state.children {
            match entry.force_stop() {
                Ok(()) => signalled += 1,
                Err(_) => errors += 1,
            }
        }
        (signalled, errors)
    }

    pub fn new(spec: WorkerSpec) -> Self {
        let state = Arc::new(Mutex::new(State {
            children: Vec::new(),
            shutting_down: false,
            health: WorkerHealth::default(),
        }));
        Self::spawn_reaper(Arc::downgrade(&state), spec.log_sink.clone());
        Self { spec, state }
    }

    /// Launch all always-on workers. No-op when `workers == 0`
    /// (scale-to-zero: `wake()` spawns on demand).
    pub async fn start(&self) -> Result<(), SupervisorError> {
        if self.spec.external {
            return Ok(());
        }
        let mut state = self.state.lock();
        for lane in self.spec.resolved_lanes() {
            for _ in 0..lane.workers {
                self.spawn_one_locked(&mut state, &lane)?;
            }
        }
        Ok(())
    }

    /// Called by the dispatcher after enqueue/signal/cron/reclaim make
    /// runnable work visible. For scale-to-zero (`workers == 0`), spawns a
    /// worker if none is running. For always-on, respawns any that died. Holds
    /// the state lock across the spawn calls so concurrent wakes can't both
    /// see an empty slot and over-spawn.
    ///
    /// Returns `Unhealthy` during the cooldown window after a crash-loop
    /// detection — caller should surface this to the user instead of
    /// silently respawning.
    pub fn wake(&self) -> Result<(), SupervisorError> {
        self.wake_lanes(&self.spec.resolved_lanes())
    }

    /// One worker can register the complete schedule set before any job exists.
    pub(crate) fn bootstrap_schedules(&self) -> Result<(), SupervisorError> {
        let lanes = self.spec.resolved_lanes();
        self.wake_lanes(&lanes[..1])
    }

    fn wake_lanes(&self, lanes: &[WorkerLane]) -> Result<(), SupervisorError> {
        if self.spec.external {
            // External workers poll for work and register their schedules.
            return Ok(());
        }
        let mut state = self.state.lock();
        if state.shutting_down {
            return Ok(());
        }
        Self::process_exits(&mut state, self.spec.log_sink.as_ref());
        if let Some(reason) = Self::unhealthy_reason(&state) {
            return Err(SupervisorError::Unhealthy(reason));
        }
        for lane in lanes {
            let live = state
                .children
                .iter()
                .filter(|child| child.lane == lane.name)
                .count();
            let target = if lane.workers == 0 {
                usize::from(live == 0)
            } else {
                (lane.workers as usize).saturating_sub(live)
            };
            for _ in 0..target {
                if let Err(e) = self.spawn_one_locked(&mut state, lane) {
                    let msg = format!("worker spawn failed: {e}");
                    state.health.unhealthy_until = Some(Instant::now() + UNHEALTHY_COOLDOWN);
                    state.health.last_error = Some(msg.clone());
                    Self::emit_health_error(self.spec.log_sink.as_ref(), &msg);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Returns true while at least one child is running.
    pub fn is_running(&self) -> bool {
        let mut state = self.state.lock();
        Self::process_exits(&mut state, self.spec.log_sink.as_ref());
        !state.children.is_empty()
    }

    /// Pre-enqueue probe. Returns `Err` with a user-facing message if the
    /// worker is in the post-crash cooldown window. Called by the internal
    /// socket's `EnqueueRun` handler before writing to the DB — lets the
    /// SDK workflow `.enqueue()` call reject loudly when the worker can't
    /// possibly process the job.
    pub fn check_startup_health(&self) -> Result<(), String> {
        let mut state = self.state.lock();
        if self.spec.external {
            // The queue is durable: accept work while external workers start.
            return if state.shutting_down {
                Err("workflow runtime is draining".into())
            } else {
                Ok(())
            };
        }
        Self::process_exits(&mut state, self.spec.log_sink.as_ref());
        match Self::unhealthy_reason(&state) {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    /// Record that a worker successfully claimed a run. Resets any
    /// crash-loop cooldown — a worker that claims work is by definition
    /// healthy enough to process the queue.
    pub fn notify_claimed(&self) {
        let mut state = self.state.lock();
        state.health.runs_claimed_total = state.health.runs_claimed_total.saturating_add(1);
        state.health.unhealthy_until = None;
        state.health.last_error = None;
    }

    /// Drain exited children and update health accordingly. Must be called
    /// with the state lock held. A child that exits non-zero without
    /// claiming any runs flips the supervisor into the unhealthy cooldown
    /// state; a clean exit (code 0) or an exit after at least one claim
    /// is treated as normal idle-out.
    fn process_exits(state: &mut State, log_sink: Option<&WorkerLogSink>) {
        let entries: Vec<ChildEntry> = std::mem::take(&mut state.children);
        let mut still_live = Vec::with_capacity(entries.len());
        let mut cold_crashes: Vec<(Option<i32>, Duration)> = Vec::new();
        for mut entry in entries {
            match entry.child.try_wait() {
                Ok(None) => still_live.push(entry),
                Ok(Some(status)) => {
                    let code = status.code();
                    let crashed = code != Some(0);
                    let claimed = state
                        .health
                        .runs_claimed_total
                        .saturating_sub(entry.claimed_snapshot)
                        > 0;
                    if crashed && !claimed && !state.shutting_down {
                        cold_crashes.push((code, entry.spawned_at.elapsed()));
                    }
                }
                Err(_) => still_live.push(entry),
            }
        }
        state.children = still_live;
        for (code, ran_for) in cold_crashes {
            let code_str = code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            let msg = format!(
                "worker exited with status {code_str} after {}ms without claiming any runs",
                ran_for.as_millis()
            );
            state.health.unhealthy_until = Some(Instant::now() + UNHEALTHY_COOLDOWN);
            state.health.last_error = Some(msg.clone());
            Self::emit_health_error(log_sink, &msg);
        }
    }

    fn unhealthy_reason(state: &State) -> Option<String> {
        let until = state.health.unhealthy_until?;
        if Instant::now() < until {
            Some(
                state
                    .health
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "worker unhealthy".to_string()),
            )
        } else {
            None
        }
    }

    fn emit_health_error(log_sink: Option<&WorkerLogSink>, msg: &str) {
        if let Some(sink) = log_sink {
            let payload = serde_json::json!({
                "ts": unix_millis_now(),
                "level": "error",
                "scope": "tako",
                "msg": msg,
            });
            (sink)(&payload.to_string(), true);
        }
        tracing::warn!("{msg}");
    }

    /// SIGTERM all children, wait for exit, SIGKILL after `drain_timeout`.
    pub async fn shutdown(&self, drain_timeout: Duration) {
        let mut children: Vec<ChildEntry> = {
            let mut state = self.state.lock();
            state.shutting_down = true;
            std::mem::take(&mut state.children)
        };

        for entry in &children {
            #[cfg(unix)]
            unsafe {
                if let Some(pid) = entry.child.id() {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
            #[cfg(not(unix))]
            let _ = entry;
        }

        let deadline = tokio::time::Instant::now() + drain_timeout;
        loop {
            children.retain_mut(|entry| matches!(entry.child.try_wait(), Ok(None)));
            if children.is_empty() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        if !children.is_empty() {
            for entry in &mut children {
                let _ = entry.force_stop();
            }
            for entry in &mut children {
                let _ = entry.child.wait().await;
            }
        }
    }

    /// Ask children to drain and wait for natural exit without SIGKILL.
    ///
    /// Worker entrypoints handle SIGTERM by stopping claims and awaiting
    /// in-flight runs. Used when a deploy replaces/removes workflow code:
    /// running work should finish where it started, while new claims move to
    /// the replacement runtime or stop entirely.
    pub async fn shutdown_gracefully(&self) {
        self.begin_drain();
        while self.remaining_children() > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn spawn_reaper(state: Weak<Mutex<State>>, log_sink: Option<WorkerLogSink>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(state) = state.upgrade() else {
                    break;
                };
                let mut state = state.lock();
                Self::process_exits(&mut state, log_sink.as_ref());
                if state.shutting_down && state.children.is_empty() {
                    break;
                }
            }
        });
    }

    /// Caller must hold `self.state` so the spawn + push is atomic with
    /// the slot-availability check.
    fn spawn_one_locked(
        &self,
        state: &mut State,
        lane: &WorkerLane,
    ) -> Result<(), SupervisorError> {
        let mut iter = lane.command.as_ref().unwrap_or(&self.spec.command).iter();
        let program = iter.next().ok_or(SupervisorError::EmptyCommand)?;
        let mut args: Vec<&OsString> = iter.collect();
        let container = self
            .spec
            .container
            .then(|| format!("tako-worker-{}", nanoid::nanoid!(16)));
        let name_flag;
        if let Some(name) = &container {
            let run = args
                .iter()
                .position(|arg| *arg == "run")
                .ok_or(SupervisorError::EmptyCommand)?;
            name_flag = OsString::from(format!("--name={name}"));
            args.insert(run + 1, &name_flag);
        }

        let mut cmd = Command::new(program);
        let piped = self.spec.log_sink.is_some();
        cmd.current_dir(&self.spec.cwd)
            .stdout(if piped {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stderr(if piped {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stdin(Stdio::null())
            .env_clear();
        // Preserve PATH and HOME for application code and development workers.
        for key in ["PATH", "HOME"] {
            if let Ok(v) = std::env::var(key) {
                cmd.env(key, v);
            }
        }
        let env = self.spec.effective_env(lane);
        let bootstrap = if self.spec.container {
            for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            configure_podman(&mut cmd, &args, &env).map_err(SupervisorError::Spawn)?
        } else {
            cmd.args(args).envs(env);
            None
        };

        let mut child = if self.spec.container {
            cmd.spawn().map_err(SupervisorError::Spawn)?
        } else {
            // Bootstrap ABI: the SDK reads a JSON `{token, secrets, storages}` envelope
            // from fd 3 at startup. The pipe is always created — workers don't
            // currently serve inbound HTTP, but the envelope shape is pinned by
            // `tako_core::bootstrap` and the SDK's fd-3 parser rejects anything
            // else. A unique per-spawn token is cheap and keeps the contract
            // identical to the HTTP instance spawner. The read end must stay
            // alive through `spawn()` so the fork copies a valid fd; the writer
            // thread drains on its own so the parent doesn't deadlock on the
            // pipe buffer.
            #[cfg(unix)]
            let bootstrap_token = nanoid::nanoid!(32);
            #[cfg(unix)]
            let (bootstrap_read_end, bootstrap_writer) = create_bootstrap_pipe(
                &bootstrap_token,
                tako_core::bootstrap::Bindings {
                    secrets: &self.spec.secrets,
                    storages: &self.spec.storages,
                    databases: &self.spec.databases,
                    kv: &self.spec.kv,
                },
            )
            .map_err(SupervisorError::Spawn)?;
            #[cfg(unix)]
            let bootstrap_fd: RawFd = bootstrap_read_end.as_raw_fd();
            #[cfg(unix)]
            let isolation = self.spec.isolation.clone();

            #[cfg(unix)]
            unsafe {
                cmd.pre_exec(move || {
                    tako_spawn::inherit_fd(bootstrap_fd, 3)?;
                    if let Some(isolation) = &isolation {
                        tako_spawn::install_process_isolation(isolation)?;
                    }
                    Ok(())
                });
            }

            tracing::info!(
                app = %self.spec.app,
                workers = self.spec.workers,
                "Spawning worker process"
            );

            let spawn_result = cmd.spawn();
            // Parent-owned read end drops here after spawn, keeping the child's
            // fd 3 alive but releasing our end. The writer thread owns the write
            // end; we join it to surface write errors (or reap it on spawn
            // failure once the read end is dropped and the writer sees EPIPE).
            #[cfg(unix)]
            let child = match spawn_result {
                Ok(child) => {
                    drop(bootstrap_read_end);
                    join_secrets_writer_after_spawn(bootstrap_writer)?;
                    child
                }
                Err(error) => {
                    // Dropping the read end gives the writer thread EPIPE so it
                    // exits instead of wedging on a full pipe buffer. Detaching
                    // the JoinHandle is fine — the thread will exit on its own.
                    drop(bootstrap_read_end);
                    let _ = bootstrap_writer.join();
                    return Err(SupervisorError::Spawn(error));
                }
            };
            #[cfg(not(unix))]
            let child = spawn_result?;

            child
        };

        if let Some(sink) = &self.spec.log_sink {
            if let Some(stdout) = child.stdout.take() {
                let sink = sink.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        (sink)(&line, false);
                    }
                });
            }
            if let Some(stderr) = child.stderr.take() {
                let sink = sink.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        (sink)(&line, true);
                    }
                });
            }
        }

        state.children.push(ChildEntry {
            child,
            container,
            _bootstrap: bootstrap,
            lane: lane.name.clone(),
            spawned_at: Instant::now(),
            claimed_snapshot: state.health.runs_claimed_total,
        });
        Ok(())
    }
}

fn unix_millis_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn join_secrets_writer_after_spawn(
    handle: std::thread::JoinHandle<std::io::Result<()>>,
) -> Result<(), SupervisorError> {
    match handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Ok(Err(error)) => Err(SupervisorError::Spawn(error)),
        Err(_) => Err(SupervisorError::Spawn(std::io::Error::other(
            "secrets writer thread panicked",
        ))),
    }
}

/// Create the fd-3 bootstrap pipe for a worker process: the child reads a
/// JSON `{"token": ..., "secrets": {...}, "storages": {...}}` envelope and closes the fd. The
/// envelope shape is owned by `tako_core::bootstrap` — sharing it with the
/// app spawner prevents drift between the two spawner paths.
#[cfg(unix)]
fn create_bootstrap_pipe(
    token: &str,
    bindings: tako_core::bootstrap::Bindings<'_>,
) -> std::io::Result<(
    std::os::fd::OwnedFd,
    std::thread::JoinHandle<std::io::Result<()>>,
)> {
    let bytes = tako_core::bootstrap::envelope_bytes(token, bindings);
    tako_spawn::create_payload_pipe(bytes)
}

/// Scale-to-zero lanes for every worker group declared under `workflows_dir`,
/// plus the default group. Used by tako-server and `tako dev`.
pub fn workflow_lanes_from_dir(
    workflows_dir: &std::path::Path,
    workers: u32,
    concurrency: u32,
) -> Vec<WorkerLane> {
    let mut names = std::collections::BTreeSet::from(["default".to_string()]);
    collect_worker_group_names(workflows_dir, &mut names);
    names
        .into_iter()
        .map(|name| WorkerLane {
            name,
            workers,
            concurrency,
            command: None,
        })
        .collect()
}

fn collect_worker_group_names(
    workflows_dir: &std::path::Path,
    names: &mut std::collections::BTreeSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(workflows_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_workflow_source(&path) {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        collect_worker_names_from_source(&source, names);
    }
}

/// Whether `path` is a JS definition file the SDK discovers: a source file
/// that is not hidden, a `_`-prefixed helper or a type declaration. The
/// deploy client and the server share it to agree on when a release runs
/// workflows.
pub fn is_js_definition_source(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name.starts_with('.')
        || name.starts_with('_')
        || [".d.ts", ".d.mts", ".d.cts"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || !path.is_file()
    {
        return false;
    }
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("ts" | "tsx" | "js" | "mjs" | "mts")
    )
}

/// Whether a JS release's `workflows/` directory defines any workflow.
pub fn has_js_workflow_sources(workflows_dir: &std::path::Path) -> bool {
    std::fs::read_dir(workflows_dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| is_js_definition_source(&entry.path()))
    })
}

fn is_workflow_source(path: &std::path::Path) -> bool {
    is_js_definition_source(path)
}

fn collect_worker_names_from_source(source: &str, names: &mut std::collections::BTreeSet<String>) {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => i = skip_js_string(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = i.saturating_add(2);
            }
            b'w' if bytes[i..].starts_with(b"worker") => {
                let after = i + "worker".len();
                if let Some(name) = worker_name_after_key(bytes, after) {
                    names.insert(name);
                }
                i = after;
            }
            _ => i += 1,
        }
    }
}

fn worker_name_after_key(bytes: &[u8], mut i: usize) -> Option<String> {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let quote = *bytes.get(i)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    i += 1;
    let start = i;
    while i < bytes.len() && bytes[i] != quote {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let name = std::str::from_utf8(&bytes[start..i]).ok()?.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(name.to_string())
}

fn skip_js_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = i.saturating_add(2);
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests;
