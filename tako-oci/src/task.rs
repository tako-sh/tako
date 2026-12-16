//! Rootless container task lifecycle. One private bundle, immutable container ID,
//! and serial mutation gate per task. Dropping an observer never stops a task.
mod exec;
mod jobs;
mod logs;
mod process;
mod runtime;
#[cfg(test)]
pub(crate) use runtime::interrupt_publication;
pub(crate) use runtime::{preflight, use_tako_run};

use process::Process;
pub(crate) use process::stop_signal;
use rustix::process::Signal;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Error, ErrorKind, Result, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, watch},
    time::{sleep, timeout},
};

const DEADLINE: Duration = Duration::from_secs(30);
const STATUS: &str = "task-status.json";
type Response<T> = std::result::Result<T, String>;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Status {
    pub pid: u32,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub started_at: i64,
}

#[derive(Clone)]
pub struct Task {
    inner: Arc<Inner>,
    stop_signal: Signal,
    logs: bool,
}

struct Inner {
    bundle: PathBuf,
    id: String,
    job: bool,
    operations: AsyncMutex<()>,
    state: Mutex<State>,
    output: logs::Output,
}

struct State {
    status: Status,
    live: Option<Live>,
}

#[derive(Clone)]
struct Live {
    process: Arc<Process>,
    result: watch::Receiver<Option<Response<i32>>>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn message(e: Error) -> String {
    e.to_string()
}

pub fn record(args: &[String]) -> Response<()> {
    jobs::record(args).map_err(message)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

impl Task {
    pub fn new(bundle: PathBuf, id: String, job: bool, log_opt: Option<&str>) -> Response<Self> {
        if !valid_id(&id) || !bundle.is_absolute() {
            return Err("invalid task identity".into());
        }
        let status = match fs::read(bundle.join(STATUS)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "invalid task state")?,
            Err(e) if e.kind() == ErrorKind::NotFound => Status::default(),
            Err(e) => return Err(message(e)),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                output: logs::Output::open(
                    &crate::data_dir().join("logs").join(&id),
                    &bundle,
                    log_opt,
                )
                .map_err(message)?,
                bundle,
                id,
                job,
                operations: AsyncMutex::new(()),
                state: Mutex::new(State { status, live: None }),
            }),
            stop_signal: Signal::TERM,
            logs: true,
        })
    }

    pub fn with_stop_signal(mut self, signal: &str) -> Response<Self> {
        self.stop_signal = stop_signal(signal).map_err(message)?;
        Ok(self)
    }

    pub fn with_disabled_logs(mut self) -> Self {
        self.logs = false;
        self
    }

    pub(crate) fn backend(&self) -> Option<&'static str> {
        runtime::native(&self.inner.bundle)
            .ok()
            .map(|native| if native { "tako-run" } else { "crun" })
    }

    pub fn inspect(&self) -> Status {
        self.inner.state.lock().unwrap().status.clone()
    }

    pub async fn start(&self) -> Response<Status> {
        let _guard = self.inner.operations.lock().await;
        self.inner.start(self.logs).await.map_err(message)
    }

    pub async fn adopt(&self) -> Response<Status> {
        let _guard = self.inner.operations.lock().await;
        self.inner.adopt().await.map_err(message)
    }

    pub async fn wait(&self) -> Response<i32> {
        let live = {
            let state = self.inner.state.lock().unwrap();
            match &state.live {
                Some(live) => live.clone(),
                None => {
                    return state
                        .status
                        .exit_code
                        .ok_or_else(|| "task has not started".into());
                }
            }
        };
        live.wait().await
    }

    pub fn terminate(&self) -> Response<()> {
        if let Some(live) = self.inner.live() {
            live.process.signal(self.stop_signal).map_err(message)?;
        }
        Ok(())
    }

    pub async fn stop(&self, grace: Duration) -> Response<()> {
        let _guard = self.inner.operations.lock().await;
        self.stop_locked(grace).await.map_err(message)
    }

    async fn stop_locked(&self, grace: Duration) -> Result<()> {
        if self.inner.live().is_none() {
            let status = self.inspect();
            // Recover even if a launch was interrupted before its PID was
            // recorded. A pending job may outlive the submitting client.
            if status.running
                || (status.exit_code.is_none()
                    && (self.inner.exists()?
                        || self.inner.job
                            && jobs::claimed(&self.inner.bundle, &self.inner.id)?.is_some()))
            {
                self.inner.adopt().await?;
            }
        }
        if let Some(live) = self.inner.live() {
            if !grace.is_zero() {
                live.process.signal(self.stop_signal)?;
                if let Ok(result) = timeout(grace, live.clone().wait()).await {
                    result.map_err(Error::other)?;
                    return Ok(());
                }
            }
            live.process.signal(Signal::KILL)?;
            timeout(DEADLINE, live.wait())
                .await?
                .map_err(Error::other)?;
        }
        Ok(())
    }

    pub async fn remove(&self) -> Response<()> {
        let _guard = self.inner.operations.lock().await;
        self.stop_locked(Duration::ZERO).await.map_err(message)?;
        self.inner.delete_stopped().await.map_err(message)
    }
}

impl Live {
    async fn wait(mut self) -> Response<i32> {
        let status = self
            .result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "task observer disappeared")?;
        status.clone().unwrap()
    }
}

impl Inner {
    fn live(&self) -> Option<Live> {
        self.state.lock().unwrap().live.clone()
    }
    fn status(&self) -> Status {
        self.state.lock().unwrap().status.clone()
    }

    fn runtime(&self) -> Command {
        let mut cmd = Command::new("crun");
        cmd.current_dir(&self.bundle)
            .arg("--root")
            .arg(self.bundle.join("states"))
            .arg("--systemd-cgroup")
            .process_group(0)
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    fn exists(&self) -> Result<bool> {
        self.bundle.join("states").join(&self.id).try_exists()
    }

    fn save(&self, status: &Status) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.bundle)?;
        file.write_all(&serde_json::to_vec(status)?)?;
        file.persist(self.bundle.join(STATUS))
            .map_err(|e| e.error)?;
        Ok(())
    }

    async fn complete(&self, code: i32) -> Result<Status> {
        self.output.flush().await;
        let mut state = self.state.lock().unwrap();
        state.status.running = false;
        state.status.pid = 0;
        state.status.exit_code = Some(code);
        state.live = None;
        self.save(&state.status)?;
        Ok(state.status.clone())
    }

    fn observe(
        self: &Arc<Self>,
        process: Process,
        attempt: Option<String>,
        started_at: i64,
        launched: bool,
    ) -> Result<Status> {
        let (send, result) = watch::channel(None);
        let process = Arc::new(process);
        let status = Status {
            running: true,
            pid: process.pid,
            started_at,
            exit_code: None,
        };
        let mut state = self.state.lock().unwrap();
        state.live = Some(Live {
            process: process.clone(),
            result,
        });
        state.status = status.clone();
        let saved = self.save(&status);
        drop(state);
        let task = self.clone();
        tokio::spawn(async move {
            let exit = match process.wait(launched).await {
                Ok(_) if attempt.is_some() => {
                    jobs::wait(&task.bundle, attempt.as_ref().unwrap()).await
                }
                result => result,
            };
            let code = exit.as_ref().copied().unwrap_or(-1);
            let saved = task.complete(code).await;
            let result = exit.and_then(|code| saved.map(|_| code)).map_err(message);
            send.send_replace(Some(result));
        });
        saved?;
        Ok(status)
    }

    async fn delete_stopped(&self) -> Result<()> {
        if self.exists()? && runtime::native(&self.bundle)? {
            runtime::delete(&self.bundle, &self.id).await?;
        } else if self.exists()?
            && !timeout(DEADLINE, self.runtime().args(["delete", &self.id]).status())
                .await??
                .success()
        {
            return Err(Error::other("crun refused to delete task"));
        }
        match fs::remove_file(self.bundle.join("pid")) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    async fn start(self: &Arc<Self>, logs: bool) -> Result<Status> {
        if self.live().is_some() {
            return Ok(self.status());
        }
        if self.exists()? || self.job && jobs::claimed(&self.bundle, &self.id)?.is_some() {
            let existing = self.adopt().await?;
            if existing.running || self.job {
                return Ok(existing);
            }
        }
        self.delete_stopped().await?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.bundle.join("states"))?;
        let started_at = now();
        let native = runtime::native(&self.bundle)?;
        if self.job {
            let attempt = jobs::launch(&self.bundle, &self.id, logs, native).await?;
            return self.observe_job(attempt, started_at).await;
        }
        process::become_subreaper()?;
        if native {
            // A restarted task must never inherit a previous success when
            // the next handoff is interrupted. Invalidate that receipt first.
            if self.status().exit_code.is_some() {
                let pending = Status {
                    started_at,
                    ..Status::default()
                };
                self.save(&pending)?;
                self.state.lock().unwrap().status = pending;
            }
            // Persist the pending attempt before a launch message can reach
            // the broker. Recovery must consult the locked bundle even when
            // a supervisor dies before the broker publishes the PID.
            fs::DirBuilder::new()
                .mode(0o700)
                .create(self.bundle.join("states").join(&self.id))?;
            let pid = runtime::launch(&self.id, logs).await?;
            let process = Process::open(pid, &self.id)?;
            return self.observe(process, None, started_at, true);
        }
        let status = timeout(
            DEADLINE,
            self.runtime()
                .args(["run", "-d", "--pid-file", "pid", "-b", ".", &self.id])
                .stdout(logs::stdio(&self.bundle, "stdout", logs)?)
                .stderr(logs::stdio(&self.bundle, "stderr", logs)?)
                .status(),
        )
        .await??;
        if !status.success() {
            self.output.flush().await;
            return Err(Error::other("crun run failed; check task stderr"));
        }
        let process = Process::from_file(&self.bundle.join("pid"), &self.id)?;
        self.observe(process, None, started_at, true)
    }

    async fn observe_job(self: &Arc<Self>, attempt: String, started_at: i64) -> Result<Status> {
        // A foreground job may finish before the transient unit's start
        // response. Only its independent recorder can authorize success.
        let mut delay = Duration::from_millis(1);
        timeout(DEADLINE, async {
            loop {
                if let Some(code) = jobs::recorded(&self.bundle, &attempt)? {
                    return self.complete(code).await;
                }
                if let Ok(process) = Process::from_file(&self.bundle.join("pid"), &self.id) {
                    return self.observe(process, Some(attempt), started_at, false);
                }
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(100));
            }
        })
        .await
        .map_err(|_| Error::other("job start not confirmed; refusing to replay"))?
    }

    async fn adopt(self: &Arc<Self>) -> Result<Status> {
        if self.live().is_some() {
            return Ok(self.status());
        }
        let status = self.status();
        let started_at = if status.started_at > 0 {
            status.started_at
        } else {
            now()
        };
        if self.job {
            let Some(attempt) = jobs::claimed(&self.bundle, &self.id)? else {
                return Ok(status);
            };
            if jobs::recorded(&self.bundle, &attempt)?.is_none()
                && !jobs::live(&attempt).await?
                && jobs::recorded(&self.bundle, &attempt)?.is_none()
            {
                tracing::error!(task=%self.id, "Job outcome unknown, refusing to replay");
                return self.complete(-1).await;
            }
            return self.observe_job(attempt, started_at).await;
        }
        if !self.exists()? {
            return if status.running {
                self.complete(-1).await
            } else {
                Ok(status)
            };
        }
        if runtime::native(&self.bundle)? {
            return match runtime::state(&self.bundle, &self.id).await? {
                Some(pid) => self.observe(Process::open(pid, &self.id)?, None, started_at, false),
                None => self.complete(status.exit_code.unwrap_or(-1)).await,
            };
        }
        let raw = timeout(DEADLINE, self.runtime().args(["state", &self.id]).output()).await??;
        if !raw.status.success() {
            return Err(Error::other("cannot inspect crun task"));
        }
        let info: serde_json::Value = serde_json::from_slice(&raw.stdout)?;
        if info["id"] != self.id || info["bundle"].as_str().map(Path::new) != Some(&self.bundle) {
            return Err(Error::other("unexpected crun task identity"));
        }
        match info["status"].as_str() {
            Some("running") => {
                let pid: u32 = serde_json::from_value(info["pid"].clone())?;
                let process = Process::open(pid, &self.id)?;
                self.observe(process, None, started_at, false)
            }
            Some("stopped") => self.complete(status.exit_code.unwrap_or(-1)).await,
            _ => Err(Error::other("incomplete crun task")),
        }
    }
}
