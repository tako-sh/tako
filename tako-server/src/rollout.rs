//! The agent votes on readiness and reports the local updater's outcome.
//! Only the updater owns installed files and chooses a signed candidate.
//! No release URL, path or command crosses this interface.
use crate::ServerState;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream as Client},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tako_broker::rollout::{Action, Attempt, HEALTH_CHECK_TIMEOUT, Outcome, Rollouts, Turn, View};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

const SOCKET: &str = "/var/lib/tako-rollout/agent.sock";
pub const ROOT: &str = "/var/lib/tako-updater";
const REQUEST_TIMEOUT: Duration = HEALTH_CHECK_TIMEOUT.saturating_add(Duration::from_secs(3));
const CLIENT_TIMEOUT: Duration = REQUEST_TIMEOUT.saturating_add(Duration::from_secs(5));

#[derive(Serialize, Deserialize)]
pub enum Query {
    Manual,
    Request(Attempt),
    Verify(Attempt),
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Reply {
    Wait,
    Granted,
    Retry,
    Blocked,
    Healthy,
}

fn uid(name: &str) -> io::Result<u32> {
    crate::unix::lookup_user_ids(name)?
        .map(|pair| pair.0)
        .ok_or_else(|| io::Error::other(format!("missing {name} account")))
}

/// Only the oneshot calls this blocking client. Reconnect after each request
/// since the update itself may replace the agent.
pub fn consult(query: Query) -> io::Result<Reply> {
    consult_at(Path::new(SOCKET), uid("tako")?, query)
}

fn consult_at(path: &Path, _agent: u32, query: Query) -> io::Result<Reply> {
    let mut socket = Client::connect(path)?;
    #[cfg(target_os = "linux")]
    if rustix::net::sockopt::socket_peercred(&socket)?.uid.as_raw() != _agent {
        return Err(io::Error::other("unexpected rollout agent"));
    }
    let deadline = Some(CLIENT_TIMEOUT);
    socket.set_read_timeout(deadline)?;
    socket.set_write_timeout(deadline)?;
    socket.write_all(&serde_json::to_vec(&query)?)?;
    socket.shutdown(std::net::Shutdown::Write)?;
    let mut response = Vec::new();
    socket.take(64).read_to_end(&mut response)?;
    Ok(serde_json::from_slice(&response)?)
}

/// The updater holds an exclusive flock from before requesting a turn until
/// activation or rollback finishes. Neither a disconnected socket, a lost
/// leader nor the age of a request is proof that a writer has stopped.
fn outcome(root: &Path, turn: Turn) -> io::Result<Option<Outcome>> {
    let mut lock = File::open(root.join("lock"))?;
    match lock.try_lock_shared() {
        Ok(()) => (),
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    if root.join("pending.json").try_exists()? {
        return Ok(None);
    }
    let mut marker = Vec::new();
    (&mut lock).take(17).read_to_end(&mut marker)?;
    if !turn.granted || marker != turn.attempt.nonce {
        return Ok(Some(Outcome::Cancelled));
    }
    let installed = fs::read_link(root.join("current"))?;
    Ok(Some(
        if installed == Path::new(&hex::encode(turn.attempt.archive)) {
            Outcome::Installed
        } else {
            Outcome::Failed
        },
    ))
}

fn available(task: &serde_json::Value) -> bool {
    task["running"] == true && !matches!(task["health"].as_str(), Some("unhealthy" | "starting"))
}

fn replicas_ready(state: tako_core::ProjectState, minimum: u32, healthy: usize) -> bool {
    use tako_core::ProjectState::*;
    match state {
        Running => healthy >= minimum.max(1) as usize,
        Idle => minimum == 0,
        _ => false,
    }
}

async fn workloads(state: &ServerState, tasks: &[serde_json::Value]) -> Option<()> {
    use futures_util::{StreamExt, TryStreamExt};
    use tako_core::ProjectState;
    let mut probes = Vec::new();
    for saved in state.state_store.load_apps().ok()? {
        let config = saved.config;
        if config.stopped {
            continue;
        }
        let id = config.deployment_id();
        let app = state.project_manager.get_project(&id)?;
        {
            let live = app.config.read();
            if live.version != config.version
                || live.http_generation != config.http_generation
                || live.stopped
            {
                return None;
            }
        }
        let healthy = app.healthy_instances();
        if let Some(group) = &config.compose {
            if !matches!(app.state(), ProjectState::Running | ProjectState::Idle) {
                return None;
            }
            let data =
                crate::release::app_runtime_data_paths(&state.runtime_config().data_dir, &id);
            let project = tako_compose::production_project(&data.app);
            for name in group.services.keys() {
                if config.compose_stopped.contains(name) {
                    continue;
                }
                let desired = app
                    .compose_desired_replicas(name)
                    .or_else(|| config.compose_replicas.get(name).copied())
                    .unwrap_or(1);
                let current = tasks
                    .iter()
                    .filter(|t| {
                        available(t)
                            && t["labels"]["sh.tako.compose.project"] == project
                            && t["labels"]["sh.tako.compose.service"] == *name
                    })
                    .count();
                if current < desired as usize {
                    return None;
                }
            }
        } else if !replicas_ready(app.state(), config.min_instances, healthy.len()) {
            return None;
        }
        for instance in healthy {
            probes.push((
                instance,
                config.health_check_host.clone(),
                config.health_check_path.clone(),
            ));
        }
    }
    futures_util::stream::iter(probes.into_iter().map(|(instance, host, path)| async move {
        crate::instances::probe_instance_health(&instance, &host, &path, Duration::from_secs(2))
            .await
    }))
    .buffer_unordered(16)
    .try_collect::<Vec<_>>()
    .await
    .ok()?;
    Some(())
}

async fn database_probes(state: &ServerState) -> Option<()> {
    use futures_util::{StreamExt, TryStreamExt};
    use tako_core::DatabaseEngine;

    let mut databases = vec![];
    for db in state.state_store.list_databases().ok()? {
        // A moved source stays on disk for explicit removal. Its writer
        // is deliberately disabled. Unreadable state still blocks a vote.
        if crate::databases::backups::fenced(&state.databases, &db.name).ok()? {
            continue;
        }
        if !state.databases.is_registered(&db.name, db.engine) {
            return None;
        }
        databases.push(db);
    }
    futures_util::stream::iter(databases.into_iter().map(|db| async move {
        match db.engine {
            DatabaseEngine::Sql => {
                tako_db::postgres::probe_writer(state.databases.database_path(&db.name))
                    .await
                    .map_err(|_| ())
            }
            DatabaseEngine::Kv => {
                let kv = state.databases.kv.clone();
                let id = tako_kv::StoreId::parse(&db.name).map_err(|_| ())?;
                tokio::task::spawn_blocking(move || kv.size_bytes(&id))
                    .await
                    .ok()
                    .flatten()
                    .map(|_| ())
                    .ok_or(())
            }
        }
    }))
    .buffer_unordered(8)
    .try_collect::<Vec<_>>()
    .await
    .ok()?;
    Some(())
}

async fn check_health(state: &ServerState, manual: bool) -> Result<(), &'static str> {
    if state.is_draining()
        || (!manual && *state.server_mode.read().await != tako_core::UpgradeMode::Normal)
    {
        return Err("server is draining or in maintenance mode");
    }
    let status = tokio::process::Command::new("/usr/bin/systemctl")
        .args([
            "is-active",
            "tako-agent.service",
            "tako-proxy.service",
            "tako-network-agent.service",
        ])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|_| "cannot check the agent, proxy and network agent services")?;
    if !status.status.success() || status.stdout != b"active\nactive\nactive\n" {
        return Err("the agent, proxy or network agent service is inactive");
    }
    state
        .proxy_progress
        .wait_for_proxy()
        .await
        .map_err(|_| "the proxy has not acknowledged a fresh routing snapshot")?;
    roka_oci::client::check_runtime()
        .await
        .map_err(|_| "the OCI runtime is unavailable")?;
    let tasks = roka_oci::client::list(&["sh.tako.managed=true".into()])
        .await
        .map_err(|_| "cannot list managed OCI workloads")?;
    if tasks.iter().any(|t| {
        t["labels"]["sh.tako.kind"] == "system"
            && t["labels"]["sh.tako.service"] != "images"
            && !available(t)
    }) {
        return Err("a system workload is unavailable");
    }
    if Path::new("/etc/tako/postgres-ha/node.json").is_file() {
        for service in ["postgres", "postgres_router", "etcd"] {
            if !tasks.iter().any(|t| {
                t["labels"]["sh.tako.kind"] == "system"
                    && t["labels"]["sh.tako.service"] == service
                    && available(t)
            }) {
                return Err("a PostgreSQL HA service is unavailable");
            }
        }
    }
    if !state.databases.ready() {
        return Err("database recovery is still in progress");
    }
    tokio::try_join!(
        async {
            workloads(state, &tasks)
                .await
                .ok_or("an application is unhealthy")
        },
        async {
            database_probes(state)
                .await
                .ok_or("a database writer is unavailable")
        },
        async {
            state
                .databases
                .brokers
                .primary()
                .ready_for_rollout()
                .await
                .then_some(())
                .ok_or("broker streams are not ready for a planned interruption")
        },
    )?;
    Ok(())
}

async fn healthy(state: &ServerState, manual: bool) -> bool {
    let result = timeout(HEALTH_CHECK_TIMEOUT, check_health(state, manual))
        .await
        .unwrap_or(Err("the health checks did not finish within the deadline"));
    if let Err(reason) = result {
        tracing::debug!(reason, "Server update readiness check did not pass");
    }
    result.is_ok()
}

// The durable turn never expires. The right to *start* an activation
// does. Measure from the first local vote, so polling a stale reservation
// throughout a partition cannot make a delayed grant usable.
const START_WINDOW: Duration = HEALTH_CHECK_TIMEOUT
    .saturating_mul(2)
    .saturating_add(Duration::from_secs(6));

#[derive(Clone, Copy)]
struct Preflight {
    reservation: View,
    started: Instant,
}

fn decision(view: &View, query: &Query, preflight: Option<Preflight>) -> Reply {
    let attempt = match query {
        Query::Manual => {
            return if view.stable && view.turn().is_none() {
                Reply::Healthy
            } else {
                Reply::Wait
            };
        }
        Query::Request(a) | Query::Verify(a) => a,
    };
    if !view.permits(attempt.release) {
        return Reply::Blocked;
    }
    let Some(turn) = view.turn() else {
        return Reply::Wait;
    };
    if turn.owner != view.local || turn.attempt != *attempt {
        return Reply::Wait;
    }
    match query {
        Query::Request(_) => {
            let vote = preflight.filter(|p| p.reservation.same_reservation(view));
            if vote.is_some_and(|p| p.started.elapsed() >= START_WINDOW) {
                Reply::Retry
            } else if !turn.granted {
                Reply::Wait
            } else if vote.is_some() && view.matches_membership(turn) {
                Reply::Granted
            } else {
                Reply::Retry
            }
        }
        Query::Verify(_) if turn.granted && view.stable => Reply::Healthy,
        Query::Manual | Query::Verify(_) => Reply::Wait,
    }
}

struct Coordinator {
    rolls: Rollouts,
    management: Arc<crate::management_rpc::ManagementGate>,
    updater: u32,
}

impl Coordinator {
    async fn answer(
        &self,
        mut socket: UnixStream,
        guarded: bool,
        preflight: &mut Option<Preflight>,
        healthy: &impl AsyncFn(bool) -> bool,
    ) -> io::Result<()> {
        let mut data = Vec::new();
        (&mut socket).take(2049).read_to_end(&mut data).await?;
        if data.len() > 2048 {
            return Err(io::Error::other("oversized rollout request"));
        }
        let query: Query = serde_json::from_slice(&data)?;
        let rolls = &self.rolls;
        let view = *rolls.subscribe().borrow();
        let mut reply = Reply::Wait;
        if let Some(view) = view {
            reply = decision(&view, &query, *preflight);
            if let Query::Request(attempt) = query
                && reply == Reply::Wait
                && view.stable
            {
                if let Some(turn) = view.turn() {
                    if !turn.granted
                        && turn.owner == view.local
                        && turn.attempt == attempt
                        && view.matches_membership(turn)
                        && healthy(false).await
                    {
                        if preflight.is_none_or(|p| !p.reservation.same_reservation(&view)) {
                            *preflight = Some(Preflight {
                                reservation: view,
                                started: Instant::now(),
                            });
                        }
                        rolls.report(&view, Action::Healthy);
                    }
                } else {
                    rolls.report(&view, Action::Request(attempt));
                }
            }
            if matches!(reply, Reply::Granted | Reply::Healthy) {
                reply = if (guarded || matches!(query, Query::Manual))
                    && healthy(matches!(query, Query::Manual)).await
                    && *rolls.subscribe().borrow() == Some(view)
                {
                    decision(&view, &query, *preflight)
                } else {
                    Reply::Wait
                };
            }
        }
        socket.write_all(&serde_json::to_vec(&reply)?).await
    }

    async fn run(self, root: PathBuf, listener: UnixListener, healthy: impl AsyncFn(bool) -> bool) {
        let rolls = &self.rolls;
        let mut view = rolls.subscribe();
        let mut guard = None;
        let mut preflight = None;
        loop {
            let current = *view.borrow_and_update();
            let turn = current.and_then(|v| v.turn().map(|t| (v, t)));
            if let Some((v, t)) = turn
                && t.owner == v.local
            {
                match outcome(&root, t) {
                    Ok(Some(outcome)) => {
                        guard = None;
                        rolls.report(&v, Action::Finish(outcome));
                    }
                    Ok(None) => {
                        // Wait for in-flight management work to finish. Never
                        // block deploys just because another voter is offline.
                        if t.granted
                            && guard.is_none()
                            && let Ok(mut lock) = self.management.clone().try_lock_owned()
                            && lock.idle()
                        {
                            guard = Some(lock);
                        }
                    }
                    Err(error) => tracing::warn!(%error,"Cannot confirm local update outcome"),
                }
            } else {
                guard = None;
                if let Some((v, t)) = turn
                    && !t.granted
                    && v.matches_membership(t)
                    && healthy(false).await
                {
                    rolls.report(&v, Action::Healthy);
                }
            }
            tokio::select! {
                changed = view.changed() => if changed.is_err() { break },
                _ = tokio::time::sleep(Duration::from_secs(1)), if turn.is_some() => {},
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    if !socket.peer_cred().is_ok_and(|cred| cred.uid() == self.updater) {
                        continue;
                    }
                    let _ = timeout(REQUEST_TIMEOUT, self.answer(socket, guard.is_some(), &mut preflight, &healthy)).await;
                }
            }
        }
    }
}

pub(crate) fn start(state: Arc<ServerState>) -> io::Result<()> {
    let updater = uid("tako-updater")?;
    if let Err(error) = fs::remove_file(SOCKET)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let listener = UnixListener::bind(SOCKET)?;
    // The private management socket stays inaccessible to the updater.
    // Authenticate both endpoints by their kernel-supplied credentials.
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o666))?;
    let coordinator = Coordinator {
        rolls: state.databases.brokers.rollouts.clone(),
        management: state.management_lock.clone(),
        updater,
    };
    tokio::spawn(
        coordinator.run(PathBuf::from(ROOT), listener, async move |manual| {
            healthy(&state, manual).await
        }),
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
