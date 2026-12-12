//! A worker owns a Podman replica slot, while the server owns only its observer.
//! Closing the observer channel is a handoff. Only an explicit drain sends a signal.
use super::{
    ChildEntry, Process, State, SupervisorError, WorkerLane, WorkerLogSink, WorkerSpec,
    WorkerSupervisor,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tako_compose::detached::{self, Container};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{oneshot, watch};

type Labels = HashMap<String, String>;
const SERVER: &str = "sh.tako.worker.server";
pub(crate) const APP: &str = "sh.tako.worker.app";
pub(crate) const BUILD: &str = "sh.tako.worker.build";
const REVISION: &str = "sh.tako.worker.revision";
const FINGERPRINT: &str = "sh.tako.worker.fingerprint";
const LANE: &str = "sh.tako.worker.lane";
const REPLICA: &str = "sh.tako.worker.replica";

pub(crate) fn scope(directory: &Path) -> Labels {
    HashMap::from([
        ("sh.tako.kind".into(), "worker".into()),
        (
            SERVER.into(),
            hex::encode(Sha256::digest(directory.as_os_str().as_encoded_bytes())),
        ),
    ])
}

pub(super) struct Generation {
    labels: Labels,
    fingerprints: HashMap<String, String>,
}

impl Generation {
    fn new(spec: &WorkerSpec, directory: &Path, revision: Option<i64>) -> Self {
        let mut labels = scope(directory);
        labels.insert(APP.into(), spec.app.clone());
        labels.insert(
            BUILD.into(),
            spec.env.get("TAKO_BUILD").cloned().unwrap_or_default(),
        );
        labels.insert(
            REVISION.into(),
            revision.map(|n| n.to_string()).unwrap_or_default(),
        );
        let fingerprints = spec
            .resolved_lanes()
            .into_iter()
            .map(|lane| {
                let command = lane.command.as_ref().unwrap_or(&spec.command);
                let mut env = spec.effective_env(&lane);
                // The launch token is deliberately fresh at every preparation. The
                // bindings, including rotated credentials, must still match exactly.
                if let Some(raw) = env.get_mut(tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV)
                    && let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw)
                    && let Some(envelope) = value.as_object_mut()
                {
                    envelope.remove("token");
                    value.sort_all_objects();
                    *raw = value.to_string();
                }
                let env = env.into_iter().collect::<BTreeMap<_, _>>();
                let mut digest = Sha256::new();
                for arg in command {
                    let bytes = arg.as_encoded_bytes();
                    digest.update((bytes.len() as u64).to_be_bytes());
                    digest.update(bytes);
                }
                digest.update(serde_json::to_vec(&env).expect("string map"));
                (lane.name, hex::encode(digest.finalize()))
            })
            .collect();
        Self {
            labels,
            fingerprints,
        }
    }

    fn labels(&self, lane: &str, replica: u32) -> Labels {
        let mut labels = self.labels.clone();
        labels.insert(LANE.into(), lane.to_owned());
        labels.insert(REPLICA.into(), replica.to_string());
        labels.insert(FINGERPRINT.into(), self.fingerprints[lane].clone());
        labels
    }
}

fn name(labels: &Labels) -> String {
    let ordered = labels.iter().collect::<BTreeMap<_, _>>();
    let digest = Sha256::digest(serde_json::to_vec(&ordered).expect("string map"));
    format!("tako-worker-{}", hex::encode(digest))
}

impl WorkerSupervisor {
    pub(crate) fn managed(spec: WorkerSpec, directory: &Path, revision: Option<i64>) -> Self {
        let generation = spec
            .container
            .then(|| Generation::new(&spec, directory, revision));
        let mut supervisor = Self::new(spec);
        supervisor.generation = generation;
        supervisor
    }

    pub(crate) fn detach(&self) {
        if self.spec.container {
            let mut state = self.state.lock();
            state.shutting_down = true;
            state.children.clear();
        }
    }

    /// Install observers before dispatch starts, including for running
    /// scale-to-zero replicas. An unoccupied idle slot stays empty.
    pub(crate) fn activate(self: &Arc<Self>, candidates: Vec<Container>, exclusive: bool) {
        let lanes = self.spec.resolved_lanes();
        let mut state = self.state.lock();
        for container in candidates {
            let slot = self.generation.as_ref().and_then(|generation| {
                let lane = lanes
                    .iter()
                    .find(|lane| Some(&lane.name) == container.labels.get(LANE))?;
                let replica = container.labels.get(REPLICA)?.parse::<u32>().ok()?;
                if replica >= lane.workers.max(1)
                    || state
                        .children
                        .iter()
                        .any(|child| child.lane == lane.name && child.replica == replica)
                    || !container.running
                    || !generation
                        .labels(&lane.name, replica)
                        .iter()
                        .all(|(key, value)| container.labels.get(key) == Some(value))
                {
                    return None;
                }
                Some((lane, replica))
            });
            if let Some((lane, replica)) = slot {
                if let Err(error) =
                    self.monitor_worker(&mut state, lane, replica, Some(container.id))
                {
                    tracing::warn!(%error, "Could not adopt workflow worker");
                }
            } else if exclusive {
                tokio::spawn(remove(container.id, 10));
            }
        }
        drop(state);
        if !self.spec.container {
            return;
        }
        let always_on: Vec<_> = lanes.into_iter().filter(|lane| lane.workers > 0).collect();
        if always_on.is_empty() {
            return;
        }
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(current) = supervisor.upgrade() {
                if current.state.lock().shutting_down {
                    break;
                }
                let _ = current.wake_lanes(&always_on);
                drop(current);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    pub(super) fn monitor_worker(
        &self,
        state: &mut State,
        lane: &WorkerLane,
        replica: u32,
        adopted: Option<String>,
    ) -> Result<(), SupervisorError> {
        let generation = self.generation.as_ref().ok_or_else(|| {
            SupervisorError::Spawn(std::io::Error::other(
                "Container workers require a server generation",
            ))
        })?;
        let command = lane.command.as_ref().unwrap_or(&self.spec.command);
        if command.is_empty() {
            return Err(SupervisorError::EmptyCommand);
        }
        let worker = Worker::observe(
            adopted,
            generation.labels(&lane.name, replica),
            command.clone(),
            self.spec.effective_env(lane),
            self.spec.log_sink.clone(),
        );
        state.children.push(ChildEntry {
            process: Process::Container(worker),
            lane: lane.name.clone(),
            replica,
            spawned_at: Instant::now(),
            claimed_snapshot: state.health.runs_claimed_total,
        });
        Ok(())
    }
}

pub(crate) async fn remove(id: String, grace: u64) {
    if let Err(error) = detached::remove(&id, grace).await {
        tracing::warn!(%id, %error, "Could not remove workflow worker");
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Observe,
    Terminate,
    Force,
}

pub(crate) struct Worker {
    signal: watch::Sender<Signal>,
    exit: oneshot::Receiver<i32>,
}

impl Worker {
    /// Drain a live worker found on takeover when its workflow store has
    /// not yet recovered. No replacement may be started by this observer.
    pub(crate) fn draining(id: String) -> Self {
        let worker = Self::observe(Some(id), Labels::new(), vec![], Labels::new(), None);
        worker.terminate();
        worker
    }

    fn observe(
        adopted: Option<String>,
        labels: Labels,
        command: Vec<OsString>,
        env: Labels,
        sink: Option<WorkerLogSink>,
    ) -> Self {
        let (signal, receiver) = watch::channel(Signal::Observe);
        let (exited, exit) = oneshot::channel();
        tokio::spawn(async move {
            if receiver.has_changed().is_err() {
                return;
            }
            let id = match adopted {
                Some(id) => id,
                None => match launch(&labels, command, env).await {
                    Ok(id) => id,
                    Err(error) => {
                        tracing::warn!(%error, "Could not start workflow worker");
                        let _ = exited.send(1);
                        return;
                    }
                },
            };
            if let Some(code) = monitor(id, receiver, sink).await {
                let _ = exited.send(code);
            }
        });
        Self { signal, exit }
    }

    pub(super) fn terminate(&self) {
        self.signal.send_replace(Signal::Terminate);
    }

    pub(crate) fn force_stop(&self) {
        self.signal.send_replace(Signal::Force);
    }

    pub(crate) fn try_wait(&mut self) -> Option<i32> {
        match self.exit.try_recv() {
            Ok(code) => Some(code),
            Err(oneshot::error::TryRecvError::Closed) => Some(1),
            Err(oneshot::error::TryRecvError::Empty) => None,
        }
    }

    pub(crate) async fn wait(&mut self) {
        let _ = (&mut self.exit).await;
    }
}

async fn launch(labels: &Labels, command: Vec<OsString>, env: Labels) -> Result<String, String> {
    // Service::single already declares sh.tako.kind=worker in its create arguments.
    let mut additional = labels.clone();
    additional.remove("sh.tako.kind");
    match detached::start(&command, &env, &name(labels), &additional).await {
        Ok(id) => Ok(id),
        Err(error) => {
            // A predecessor can finish creating the same slot after our scan.
            // Never remove by name or replace an unrelated container.
            for container in detached::list(labels).await? {
                if container.running {
                    return Ok(container.id);
                }
                remove(container.id, 0).await;
            }
            Err(error)
        }
    }
}

async fn monitor(
    id: String,
    mut signals: watch::Receiver<Signal>,
    sink: Option<WorkerLogSink>,
) -> Option<i32> {
    let logs = follow_logs(&id, sink);
    tokio::pin!(logs);
    let mut logging = true;
    loop {
        tokio::select! {
            biased;
            changed = signals.changed() => {
                changed.ok()?;
                let signal = *signals.borrow_and_update();
                match signal {
                    Signal::Observe => (),
                    Signal::Terminate => {
                        if let Err(error) = detached::terminate(&id).await {
                            tracing::warn!(%id, %error, "Could not signal workflow worker");
                        }
                    }
                    Signal::Force => {
                        remove(id.clone(), 0).await;
                    }
                }
            }
            () = &mut logs, if logging => logging = false,
            result = detached::wait(&id) => {
                match result {
                    Ok(code) => {
                        remove(id.clone(), 0).await;
                        return Some(code);
                    }
                    Err(error) => match detached::inspect(&id).await {
                        Ok(None) => return Some(1),
                        Ok(Some(container)) if !container.running => {
                            remove(id.clone(), 0).await;
                            return Some(container.exit_code);
                        }
                        _ => {
                            tracing::warn!(%id, %error, "Retrying workflow worker observation");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        }
    }
}

async fn follow_logs(id: &str, sink: Option<WorkerLogSink>) {
    let Some(sink) = sink else { return };
    let Ok(mut logs) = detached::logs(id).await else {
        return;
    };
    async fn forward(input: impl tokio::io::AsyncRead + Unpin, sink: WorkerLogSink, stderr: bool) {
        let mut lines = BufReader::new(input).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            sink(&line, stderr);
        }
    }
    if let (Some(stdout), Some(stderr)) = (logs.stdout.take(), logs.stderr.take()) {
        tokio::join!(
            forward(stdout, sink.clone(), false),
            forward(stderr, sink, true)
        );
    }
    let _ = logs.wait().await;
}

#[cfg(test)]
mod tests;
