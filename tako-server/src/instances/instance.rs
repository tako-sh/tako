use crate::socket::{InstanceState, InstanceStatus};
use parking_lot::RwLock;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Child;

use super::logger::{StartupOutput, log_pipe_with_startup};
use super::{AppLogHandle, LogStream, PreparedInstanceNetwork};

pub(super) fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Generate a short random instance ID
pub(super) fn generate_instance_id() -> String {
    nanoid::nanoid!(8)
}

pub(super) fn generate_internal_token() -> String {
    nanoid::nanoid!(32)
}

// One atomic holds both in-flight counts so a drain reads a consistent pair:
// the total in the high half, the long-lived (protocol-upgraded) subset in
// the low half. Concurrent requests are bounded far below 2^32.
const IN_FLIGHT_ONE: u64 = 1 << 32;
const LONG_LIVED_ONE: u64 = 1;
const LONG_LIVED_MASK: u64 = IN_FLIGHT_ONE - 1;

pub(super) fn encode_instance_state(state: InstanceState) -> u8 {
    match state {
        InstanceState::Starting => 0,
        InstanceState::Ready => 1,
        InstanceState::Healthy => 2,
        InstanceState::Unhealthy => 3,
        InstanceState::Draining => 4,
        InstanceState::Stopped => 5,
    }
}

pub(super) fn decode_instance_state(encoded: u8) -> InstanceState {
    match encoded {
        0 => InstanceState::Starting,
        1 => InstanceState::Ready,
        2 => InstanceState::Healthy,
        3 => InstanceState::Unhealthy,
        4 => InstanceState::Draining,
        5 => InstanceState::Stopped,
        _ => InstanceState::Unhealthy,
    }
}

struct StandaloneContainer {
    id: String,
    owned: bool,
    wait: tokio::task::JoinHandle<()>,
}

impl Drop for StandaloneContainer {
    fn drop(&mut self) {
        self.wait.abort();
    }
}

/// A running instance of an app
pub struct Instance {
    /// Unique instance ID
    pub id: String,
    /// Build version this instance was launched from
    build_version: String,
    /// Shared secret for internal status and secret-delivery requests.
    internal_token: String,
    sdk_health: AtomicBool,
    health_probe: RwLock<Option<(String, String)>>,
    /// Upstream endpoint and runtime cleanup metadata.
    upstream: RwLock<Option<PreparedInstanceNetwork>>,
    /// Process handle
    process: RwLock<Option<Child>>,
    follower: RwLock<Option<tako_compose::LogFollower>>,
    container: RwLock<Option<StandaloneContainer>>,
    compose: RwLock<Option<ComposeInstance>>,
    stop_lock: tokio::sync::Mutex<()>,
    terminate_at: RwLock<Option<tokio::time::Instant>>,
    /// Process ID
    pid: AtomicU32,
    /// Current state
    state: AtomicU8,
    lifecycle: tokio::sync::Notify,
    stopping: AtomicBool,
    /// Set once the instance has been healthy; tells a crash from a failed start.
    was_healthy: AtomicBool,
    /// Exit status and wall-clock time of the process, where its exit was observed.
    observed_exit: RwLock<Option<(std::process::ExitStatus, u64)>>,
    /// When the instance started
    started_at: RwLock<Option<Instant>>,
    /// Total requests handled
    requests_total: AtomicU64,
    projected_service: std::sync::OnceLock<String>,
    proxy_in_flight: AtomicU64,

    /// In-flight requests (best-effort; used to avoid killing while serving),
    /// packed with the long-lived subset; see `IN_FLIGHT_ONE`.
    in_flight: AtomicU64,
    /// Last request completion time as millis since UNIX_EPOCH (for idle timeout)
    pub(super) last_request_ms: AtomicU64,
    /// Last health-check heartbeat time as millis since UNIX_EPOCH
    last_heartbeat_ms: AtomicU64,

    /// Log handle for forwarding stdout/stderr to the app log writer.
    log_handle: AppLogHandle,
    /// Output kept while a native process starts, for its startup error.
    startup_output: RwLock<Option<Arc<StartupOutput>>>,
}

#[derive(Clone)]
struct ComposeInstance {
    runtime: crate::compose_runtime::ComposeRuntime,
    container_id: String,
    service: String,
    owned: bool,
}

#[derive(Clone)]
pub(crate) struct HealthyInstance {
    pub(crate) instance: Arc<Instance>,
    pub(crate) endpoint: Option<SocketAddr>,
    pub(crate) service: Option<String>,
}

impl Instance {
    #[cfg(test)]
    pub fn new(id: String, build_version: String, log_handle: AppLogHandle) -> Self {
        Self::new_inner(id, build_version, log_handle)
    }

    pub(super) fn new_inner(id: String, build_version: String, log_handle: AppLogHandle) -> Self {
        Self::new_inner_with_token(id, build_version, log_handle, None)
    }

    /// `token` replaces the random internal token, for processes that already
    /// hold a shared one, such as Compose SDK containers.
    pub(super) fn new_inner_with_token(
        id: String,
        build_version: String,
        log_handle: AppLogHandle,
        token: Option<String>,
    ) -> Self {
        Self {
            id,
            build_version,
            internal_token: token.unwrap_or_else(generate_internal_token),
            sdk_health: AtomicBool::new(true),
            health_probe: RwLock::new(None),
            upstream: RwLock::new(None),
            process: RwLock::new(None),
            follower: RwLock::new(None),
            container: RwLock::new(None),
            compose: RwLock::new(None),
            stop_lock: tokio::sync::Mutex::new(()),
            terminate_at: RwLock::new(None),
            pid: AtomicU32::new(0),
            state: AtomicU8::new(encode_instance_state(InstanceState::Starting)),
            lifecycle: tokio::sync::Notify::new(),
            stopping: AtomicBool::new(false),
            was_healthy: AtomicBool::new(false),
            observed_exit: RwLock::new(None),
            started_at: RwLock::new(None),
            requests_total: AtomicU64::new(0),
            projected_service: Default::default(),
            proxy_in_flight: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            last_request_ms: AtomicU64::new(now_unix_millis()),
            last_heartbeat_ms: AtomicU64::new(now_unix_millis()),
            log_handle,
            startup_output: RwLock::new(None),
        }
    }

    pub fn state(&self) -> InstanceState {
        decode_instance_state(self.state.load(Ordering::Acquire))
    }

    /// Set raw lifecycle state. Use `Project::set_instance_state` for transitions
    /// that can add or remove the instance from request routing.
    pub fn set_state(&self, state: InstanceState) -> InstanceState {
        if state == InstanceState::Healthy {
            self.was_healthy.store(true, Ordering::Release);
        }
        let encoded = encode_instance_state(state);
        let previous = self.state.swap(encoded, Ordering::AcqRel);
        if encoded != previous {
            self.lifecycle.notify_waiters();
        }
        decode_instance_state(previous)
    }

    /// Register before reading state so even a transition before the first
    /// poll wakes the waiter. A notification never authorizes routing.
    pub(super) fn lifecycle_changed(&self) -> impl Future<Output = ()> {
        self.lifecycle.notified()
    }

    pub(super) fn cancel_startup(&self) {
        self.stopping.store(true, Ordering::Release);
        self.lifecycle.notify_waiters();
    }

    pub(super) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Describe the loss of this instance for status reporting. Call before
    /// `kill`, which detaches Compose containers.
    pub(crate) fn exit_report(&self) -> tako_core::InstanceExit {
        let observed = *self.observed_exit.read();
        // Compose task status is reported by ProjectStatus.services. The log
        // subscription can be replaced independently of the running task.
        let status = observed
            .map(|(status, _)| status)
            .filter(|_| self.compose.read().is_none());
        let reason = if !self.was_healthy.load(Ordering::Acquire) {
            tako_core::InstanceExitReason::FailedToStart
        } else if observed.is_some() {
            tako_core::InstanceExitReason::Crashed
        } else {
            tako_core::InstanceExitReason::Unhealthy
        };
        #[cfg(unix)]
        let signal =
            status.and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status));
        #[cfg(not(unix))]
        let signal = None;
        tako_core::InstanceExit {
            reason,
            exit_code: status.and_then(|status| status.code()),
            signal,
            at_unix_secs: (observed.map_or_else(now_unix_millis, |(_, at)| at) / 1000) as i64,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        let pid = self.pid.load(Ordering::Relaxed);
        if pid > 0 { Some(pid) } else { None }
    }

    pub fn build_version(&self) -> &str {
        &self.build_version
    }

    pub fn port(&self) -> Option<u16> {
        self.endpoint().map(|endpoint| endpoint.port())
    }

    pub fn endpoint(&self) -> Option<SocketAddr> {
        self.upstream
            .read()
            .as_ref()
            .map(|upstream| upstream.endpoint().addr())
    }

    pub fn internal_token(&self) -> &str {
        &self.internal_token
    }

    pub fn set_pid(&self, pid: u32) {
        self.pid.store(pid, Ordering::Relaxed);
    }

    pub fn set_port(&self, port: u16) {
        *self.upstream.write() = Some(PreparedInstanceNetwork::host_loopback(port));
    }

    #[cfg(test)]
    pub fn set_process(&self, child: Child) {
        if let Some(pid) = child.id() {
            self.set_pid(pid);
        }
        *self.process.write() = Some(child);
        *self.started_at.write() = Some(Instant::now());
    }

    pub(super) fn container_exit(&self) -> Option<std::process::ExitStatus> {
        self.container.read().as_ref()?;
        self.observed_exit
            .read()
            .as_ref()
            .map(|(status, _)| *status)
    }

    pub fn take_process(&self) -> Option<Child> {
        self.process.write().take()
    }

    /// The log subscription is disposable. Only an actual container exit
    /// should mark the replica dead, including across a server handover.
    pub(super) fn attach_container(
        self: &Arc<Self>,
        container: &crate::container_runtime::DetachedContainer,
        owned: bool,
    ) {
        self.set_port(container.port);
        self.set_pid(container.pid);
        let now = Instant::now();
        *self.started_at.write() = Some(now.checked_sub(container.uptime).unwrap_or(now));
        let instance = Arc::downgrade(self);
        let id = container.id.clone();
        let wait = tokio::spawn(async move {
            match crate::container_runtime::wait(&id).await {
                Ok(code) =>
                {
                    #[cfg(unix)]
                    if let Some(instance) = instance.upgrade() {
                        use std::os::unix::process::ExitStatusExt;
                        instance.note_exit(std::process::ExitStatus::from_raw((code & 0xff) << 8));
                    }
                }
                Err(error) => {
                    tracing::warn!(%id, %error, "Container wait failed, continuing HTTP health probes")
                }
            }
        });
        *self.container.write() = Some(StandaloneContainer {
            id: container.id.clone(),
            owned,
            wait,
        });
    }

    pub(super) fn follow_container_logs(&self, mut child: tako_compose::LogFollower) {
        let startup = Arc::new(StartupOutput::default());
        for (pipe, stream) in [
            (child.stdout.take(), LogStream::Stdout),
            (child.stderr.take(), LogStream::Stderr),
        ] {
            if let Some(pipe) = pipe {
                startup.add_reader(tokio::spawn(log_pipe_with_startup(
                    pipe,
                    self.log_handle.clone(),
                    self.id.clone(),
                    stream,
                    Some(startup.clone()),
                )));
            }
        }
        *self.startup_output.write() = Some(startup);
        *self.follower.write() = Some(child);
    }

    pub(super) fn own_http_container(&self, owned: bool) {
        if let Some(container) = self.container.write().as_mut() {
            container.owned = owned;
        }
    }

    pub(super) fn observes_http_container(&self, id: &str) -> bool {
        self.container
            .read()
            .as_ref()
            .is_some_and(|container| container.id == id)
    }

    /// A server shutdown only closes this process's wait/log clients. Project
    /// stop, delete and drain retain the default destructive ownership.
    pub(crate) fn detach_containers(&self) {
        self.own_compose_container(false);
        self.own_http_container(false);
    }

    pub(crate) fn set_sdk_health(&self, enabled: bool) {
        self.sdk_health.store(enabled, Ordering::Release);
    }

    pub(crate) fn set_health_probe(&self, host: String, path: String) {
        *self.health_probe.write() = Some((host, path));
    }

    pub(crate) fn health_probe(&self) -> Option<(String, String)> {
        self.health_probe.read().clone()
    }

    pub(crate) fn set_compose(
        &self,
        runtime: crate::compose_runtime::ComposeRuntime,
        container_id: String,
        service: String,
    ) {
        // The pending rollout owns cleanup until its durable commit.
        *self.compose.write() = Some(ComposeInstance {
            runtime,
            container_id,
            service,
            owned: false,
        });
    }

    pub(crate) fn set_projected_service(&self, name: String) {
        let _ = self.projected_service.set(name);
    }

    pub(crate) fn compose_service(&self) -> Option<String> {
        if let Some(name) = self.projected_service.get() {
            return Some(name.clone());
        }
        self.compose.read().as_ref().map(|c| c.service.clone())
    }

    /// Compose owns its checks. A standalone TCP release has an empty HTTP
    /// path captured at spawn, even while the next release is deploying.
    pub(crate) async fn container_healthy(&self, timeout: Duration) -> Option<bool> {
        let compose = self.compose.read().clone();
        let Some(compose) = compose else {
            if !self
                .health_probe
                .read()
                .as_ref()
                .is_some_and(|(_, path)| path.is_empty())
            {
                return None;
            }
            let id = self.container.read().as_ref().map(|c| c.id.clone());
            let (Some(id), Some(port)) = (id, self.port()) else {
                return Some(false);
            };
            return Some(matches!(
                tokio::time::timeout(timeout, roka_oci::client::probe_tcp(&id, port)).await,
                Ok(Ok(true))
            ));
        };
        Some(
            compose
                .runtime
                .container_healthy(&compose.container_id)
                .await
                .unwrap_or(false),
        )
    }

    pub(crate) fn compose_container_id(&self) -> Option<String> {
        self.compose.read().as_ref().map(|c| c.container_id.clone())
    }

    pub(crate) fn own_compose_container(&self, owned: bool) {
        if let Some(compose) = self.compose.write().as_mut() {
            compose.owned = owned;
        }
    }

    pub(crate) fn health_token(&self) -> Option<&str> {
        self.sdk_health
            .load(Ordering::Acquire)
            .then_some(self.internal_token())
    }

    pub fn request_started(&self) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        self.in_flight.fetch_add(IN_FLIGHT_ONE, Ordering::Relaxed);
    }

    /// Reclassify one started request as an upgraded connection (the app
    /// answered `101 Switching Protocols`, for example a WebSocket).
    /// It stays in `in_flight` but no longer holds an instance drain.
    pub fn request_became_long_lived(&self) {
        self.in_flight.fetch_add(LONG_LIVED_ONE, Ordering::Relaxed);
    }

    pub fn request_finished(&self) {
        self.finish_request(IN_FLIGHT_ONE);
    }

    pub fn long_lived_request_finished(&self) {
        self.finish_request(IN_FLIGHT_ONE + LONG_LIVED_ONE);
    }

    fn finish_request(&self, delta: u64) {
        if self.in_flight.fetch_sub(delta, Ordering::Relaxed) >> 32 == 1 {
            self.last_request_ms
                .store(now_unix_millis(), Ordering::Relaxed);
        }
    }

    // Each live proxy owns a contribution across feed reconnects. Retire it
    // on process exit without touching other draining proxies.
    pub(crate) fn proxy_activity(&self, previous: u64, current: u64, started: u64) {
        self.proxy_in_flight
            .fetch_add(current.wrapping_sub(previous), Ordering::Relaxed);
        self.requests_total.fetch_add(started, Ordering::Relaxed);
        if started != 0 || current != previous {
            self.last_request_ms
                .store(now_unix_millis(), Ordering::Relaxed);
        }
    }

    pub(crate) fn local_activity(&self) -> (u64, u64) {
        (
            self.in_flight.load(Ordering::Relaxed),
            self.requests_total.load(Ordering::Relaxed),
        )
    }

    fn all_in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Relaxed) + self.proxy_in_flight.load(Ordering::Relaxed)
    }

    pub fn in_flight(&self) -> u64 {
        self.all_in_flight() >> 32
    }

    /// In-flight requests an instance drain waits for: all but long-lived ones.
    pub fn short_in_flight(&self) -> u64 {
        let packed = self.all_in_flight();
        (packed >> 32).saturating_sub(packed & LONG_LIVED_MASK)
    }

    pub fn long_lived_in_flight(&self) -> u64 {
        self.all_in_flight() & LONG_LIVED_MASK
    }

    pub fn requests_total(&self) -> u64 {
        self.requests_total.load(Ordering::Relaxed)
    }

    pub fn uptime(&self) -> Duration {
        self.started_at
            .read()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }

    pub fn idle_time(&self) -> Duration {
        let last_ms = self.last_request_ms.load(Ordering::Relaxed);
        let now_ms = now_unix_millis();
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    /// Record a heartbeat
    pub fn record_heartbeat(&self) {
        self.last_heartbeat_ms
            .store(now_unix_millis(), Ordering::Relaxed);
    }

    pub fn status(&self) -> InstanceStatus {
        InstanceStatus {
            id: self.id.clone(),
            state: self.state(),
            pid: self.pid(),
            uptime_secs: self.uptime().as_secs(),
            requests_total: self.requests_total(),
        }
    }

    /// Keep the first exit this server observed without having stopped the
    /// process itself.
    pub(super) fn note_exit(&self, status: std::process::ExitStatus) {
        self.observed_exit
            .write()
            .get_or_insert((status, now_unix_millis()));
        self.lifecycle.notify_waiters();
    }

    /// Check if process is still running
    pub async fn is_alive(&self) -> bool {
        let compose = self.compose.read().clone();
        if let Some(compose) = compose {
            // A runtime restart can interrupt inspection. Only a confirmed
            // stop or removal proves an exit. Readiness still requires a
            // successful inspection and HTTP probe before admitting traffic.
            return compose
                .runtime
                .container_running(&compose.container_id)
                .await
                .unwrap_or(true);
        }
        if self.container.read().is_some() {
            return self.observed_exit.read().is_none();
        }
        let mut process = self.process.write();
        if let Some(ref mut child) = *process {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.note_exit(status);
                    false
                }
                Ok(None) => true, // Still running
                Err(_) => false,  // Error checking
            }
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn drain_pipes_keeping_startup_output(&self) {
        let startup = Arc::new(StartupOutput::default());
        let mut process = self.process.write();
        let Some(child) = process.as_mut() else {
            return;
        };
        if let Some(stdout) = child.stdout.take() {
            startup.add_reader(tokio::spawn(log_pipe_with_startup(
                stdout,
                self.log_handle.clone(),
                self.id.clone(),
                LogStream::Stdout,
                Some(startup.clone()),
            )));
        }
        if let Some(stderr) = child.stderr.take() {
            startup.add_reader(tokio::spawn(log_pipe_with_startup(
                stderr,
                self.log_handle.clone(),
                self.id.clone(),
                LogStream::Stderr,
                Some(startup.clone()),
            )));
        }
        *self.startup_output.write() = Some(startup);
    }

    pub(crate) fn finish_startup_output(&self) {
        if let Some(startup) = self.startup_output.write().take() {
            startup.finish();
        }
    }

    /// Stdout and stderr kept from the start, waiting up to `wait` for the
    /// pipes to close. Empty when the output was not kept.
    pub(crate) async fn startup_output(&self, wait: Duration) -> (Vec<u8>, Vec<u8>) {
        let startup = self.startup_output.read().clone();
        match startup {
            Some(startup) => startup.collect(wait).await,
            None => (Vec::new(), Vec::new()),
        }
    }

    /// Kill the process
    pub async fn kill(&self) -> Result<(), std::io::Error> {
        self.kill_with_grace(Duration::from_secs(15)).await
    }

    pub(super) async fn kill_with_grace(&self, grace: Duration) -> Result<(), std::io::Error> {
        self.cancel_startup();
        let _guard = self.stop_lock.lock().await;
        let compose = self.compose.read().clone();
        if let Some(compose) = compose {
            if compose.owned {
                compose
                    .runtime
                    .stop_container(&compose.container_id)
                    .await
                    .map_err(std::io::Error::other)?;
            }
            *self.compose.write() = None;
            self.follower.write().take();
        }
        let container = self
            .container
            .read()
            .as_ref()
            .map(|c| (c.owned, c.id.clone()));
        if let Some((owned, id)) = container {
            if owned {
                crate::container_runtime::remove_container(&id).await?;
            }
            *self.container.write() = None;
            self.follower.write().take();
        }
        let deadline = {
            let mut process = self.process.write();
            let mut terminate_at = self.terminate_at.write();
            if terminate_at.is_none() {
                // A process that is already gone exited by itself; keep that status.
                if let Some(child) = process.as_mut()
                    && child
                        .try_wait()?
                        .map(|status| self.note_exit(status))
                        .is_none()
                {
                    #[cfg(unix)]
                    if let Some(pid) = child.id()
                        && unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0
                    {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                    #[cfg(not(unix))]
                    child.start_kill()?;
                }
                *terminate_at = Some(tokio::time::Instant::now() + grace);
            }
            terminate_at.unwrap()
        };
        loop {
            let stopped = {
                let mut process = self.process.write();
                if let Some(child) = process.as_mut() {
                    if child.try_wait()?.is_some() {
                        process.take();
                        true
                    } else {
                        if tokio::time::Instant::now() >= deadline {
                            child.start_kill()?;
                        }
                        false
                    }
                } else {
                    true
                }
            };
            if stopped {
                break;
            }
            if tokio::time::Instant::now() >= deadline + Duration::from_secs(5) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "process did not exit after SIGKILL",
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.cleanup_upstream();
        self.set_state(InstanceState::Stopped);
        Ok(())
    }

    pub fn cleanup_upstream(&self) {
        if let Some(upstream) = self.upstream.write().take() {
            upstream.cleanup();
        }
    }
}
