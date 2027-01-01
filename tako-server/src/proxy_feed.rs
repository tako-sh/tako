//! The proxy keeps its last complete view in memory. Warm requests never
//! call the agent. Only healthy, admitted replicas enter the view, with no
//! deployment environment, launch plan, database URLs or cloud credentials.
use crate::{
    ServerState,
    instances::{Instance, ProjectConfig, ProjectManager},
    lb::LoadBalancer,
    proxy::{self, BackendResolution},
    routing::RouteTable,
    socket::{InstanceState, ProjectState},
    tls::ChallengeTokens,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{self, Error},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

const TICK: Duration = Duration::from_millis(200);
const DEADLINE: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 32 * 1024 * 1024;
const SOCKET: &str = "proxy.sock";

/// A refresh on the same connection acknowledges the previous snapshot.
/// Only the agent's monotonic clock is involved, including after a restart.
type Readers = HashMap<i32, Reader>;

#[derive(Default)]
struct Reader {
    connection: u64,
    session: Session,
    captured: Option<Instant>,
    active: usize,
    busy: HashSet<Key>,
}

#[derive(Clone)]
pub(crate) struct Progress(tokio::sync::watch::Sender<Option<Readers>>);

impl Default for Progress {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(None).0)
    }
}

impl Progress {
    #[cfg(test)]
    pub(crate) fn refresh(&self, pid: i32, captured: Option<Instant>, active: usize) {
        self.report(pid, captured, active, HashSet::new());
    }

    #[cfg(test)]
    fn report(&self, pid: i32, captured: Option<Instant>, active: usize, busy: HashSet<Key>) {
        self.update(pid, 1, |reader| {
            reader.captured = captured;
            reader.active = active;
            reader.busy = busy;
            Ok(())
        })
        .unwrap();
    }

    fn update(
        &self,
        pid: i32,
        connection: u64,
        update: impl FnOnce(&mut Reader) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut result = Ok(());
        self.0.send_modify(|state| {
            let readers = state.get_or_insert_with(HashMap::new);
            // A disconnected proxy keeps serving. Its request counts and
            // routes belong to the process until a fresh report or exit.
            readers.retain(|&other, _| {
                if other == pid {
                    return true;
                }
                // SAFETY: signal zero checks process existence without signalling.
                unsafe {
                    libc::kill(other, 0) == 0
                        || Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                }
            });
            let reader = readers.entry(pid).or_default();
            if connection < reader.connection {
                result = Err(Error::other("superseded proxy connection"));
                return;
            }
            result = update(reader);
            if result.is_ok() {
                reader.connection = connection;
            } else if reader.connection == 0 {
                // A rejected first report never establishes a reader.
                readers.remove(&pid);
            }
        });
        result
    }

    async fn acknowledged(&self, after: Instant) -> io::Result<()> {
        self.wait_until(after, |_| true).await
    }

    pub(crate) async fn detached_idle(&self, key: &Key) -> io::Result<()> {
        self.wait_until(Instant::now(), |reader| !reader.busy.contains(key))
            .await
    }

    pub(crate) async fn detached_project_idle(
        &self,
        name: &str,
        project: &crate::instances::Project,
    ) -> io::Result<()> {
        if self.0.borrow().is_none() {
            return Ok(());
        }
        // A Compose observer from before the restart has a different logical
        // ID. After cutover only requests already admitted can still use it.
        self.wait_until(Instant::now(), |reader| {
            !reader
                .busy
                .iter()
                .any(|(app, id)| app == name && project.get_instance(id).is_none())
        })
        .await
    }

    pub(crate) fn active_requests(&self) -> usize {
        self.0.borrow().as_ref().map_or(0, |readers| {
            readers
                .values()
                .fold(0usize, |n, reader| n.saturating_add(reader.active))
        })
    }

    pub(crate) async fn drained(&self) -> io::Result<()> {
        if self.0.borrow().is_none() {
            return Ok(());
        }
        self.wait_until(Instant::now(), |reader| reader.active == 0)
            .await
    }

    async fn wait_until(&self, after: Instant, ready: impl Fn(&Reader) -> bool) -> io::Result<()> {
        let mut progress = self.0.subscribe();
        progress
            .wait_for(|state| {
                state.as_ref().is_some_and(|readers| {
                    !readers.is_empty()
                        && readers.values().all(|reader| {
                            reader.captured.is_some_and(|t| t > after) && ready(reader)
                        })
                })
            })
            .await
            .map(|_| ())
            .map_err(|_| Error::other("proxy feed stopped"))
    }

    pub(crate) async fn wait_for_bindings(&self) -> io::Result<()> {
        if self.0.borrow().is_none() {
            return Ok(());
        }
        self.wait_for_proxy().await
    }

    pub(crate) async fn wait_for_proxy(&self) -> io::Result<()> {
        timeout(DEADLINE, self.acknowledged(Instant::now())).await?
    }

    /// A committed rollout cannot safely roll back or reap predecessors
    /// during disconnection. Resume cleanup on the first confirmed refresh.
    pub(crate) async fn before_retirement(&self) {
        if self.0.borrow().is_none() {
            return;
        } // no external proxy in this process
        let after = Instant::now();
        let ack = self.acknowledged(after);
        tokio::pin!(ack);
        if timeout(DEADLINE, &mut ack).await.is_err() {
            tracing::warn!("Keeping previous replicas until all proxies confirm cutover");
            crate::management_rpc::wait_for_cutover(ack).await;
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Endpoint {
    port: u16,
    service: Option<String>,
    token: String,
    version: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Deployment {
    name: String,
    environment: String,
    version: String,
    path: PathBuf,
    state: ProjectState,
    routes: Vec<String>,
    source_ip: tako_core::SourceIpMode,
    compose: Option<tako_core::compose::ComposeConfig>,
    tcp_port: Option<u16>,
    on_demand: bool,
    images: tako_images::ImagesConfig,
    endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Snapshot {
    recovering: bool,
    restoring_projects: BTreeSet<String>,
    sql: crate::databases::gateway::Routes,
    apps: BTreeMap<String, Deployment>,
    challenges: BTreeMap<String, String>,
    draining: bool,
    generation: u64,
}

impl Snapshot {
    fn capture(state: &ServerState) -> Self {
        let recovering = state.recovering_routes.load(Ordering::Acquire);
        let mut restoring_projects = state.routes_awaiting_preparation();
        let manager = state.project_manager();
        let spawner = manager.spawner();
        let mut apps = BTreeMap::new();
        for id in manager.list_projects() {
            let Some(app) = manager.get_project(&id) else {
                continue;
            };
            if !app.config.read().stopped
                && (spawner.restoring(&id) || app.startup_retry.lock().is_some())
            {
                restoring_projects.insert(id);
                continue;
            }
            app.routing_view(|config, instances| {
                let endpoints = instances
                    .into_iter()
                    .filter_map(|instance| {
                        Some((
                            instance.id.clone(),
                            Endpoint {
                                port: instance.port()?,
                                service: instance.compose_service(),
                                token: instance.internal_token().to_owned(),
                                version: instance.build_version().to_owned(),
                            },
                        ))
                    })
                    .collect();
                apps.insert(
                    id.clone(),
                    Deployment {
                        name: config.name.clone(),
                        environment: config.environment.clone(),
                        version: config.version.clone(),
                        path: config.path.clone(),
                        state: app.state(),
                        routes: state.routes.read().routes_for_app(&id),
                        source_ip: config.source_ip,
                        compose: config.compose.clone(),
                        tcp_port: config.container_options.tcp_port,
                        on_demand: config.min_instances == 0,
                        images: config.images.clone(),
                        endpoints,
                    },
                );
            });
        }
        Self {
            recovering,
            restoring_projects,
            sql: state.databases.sql_routes(),
            apps,
            draining: state.is_draining(),
            challenges: state.challenge_tokens.read().clone().into_iter().collect(),
            generation: state.channel_credentials_generation.load(Ordering::Acquire),
        }
    }
}

#[derive(Clone)]
pub(crate) struct View {
    pub sql: Arc<crate::databases::gateway::Gateway>,
    routes_ready: Arc<tokio::sync::Notify>,
    pending: Arc<parking_lot::Mutex<BTreeSet<tako_db::DatabaseId>>>,
    pub lb: Arc<LoadBalancer>,
    pub routes: Arc<RwLock<RouteTable>>,
    pub challenges: ChallengeTokens,
    pub draining: Arc<AtomicBool>,
    pub requests: Arc<crate::request_drain::RequestDrain>,
    pub generation: Arc<AtomicU64>,
}

type Key = (String, String);
type Observers = HashMap<Key, Weak<Instance>>;

impl View {
    pub(crate) fn new(data_dir: &Path) -> Self {
        let mut manager = ProjectManager::new(data_dir.to_owned());
        manager.agent = Some(data_dir.join(SOCKET));
        Self {
            sql: Arc::new(crate::databases::gateway::Gateway::new(data_dir)),
            routes_ready: Default::default(),
            pending: Default::default(),
            lb: Arc::new(LoadBalancer::new(Arc::new(manager))),
            routes: Default::default(),
            challenges: Default::default(),
            draining: Default::default(),
            requests: crate::request_drain::RequestDrain::default(),
            generation: Default::default(),
        }
    }

    fn publish(&self, snapshot: Snapshot, observers: &mut Observers) -> io::Result<()> {
        // Validate an entire revision before publishing any of its projects.
        for (id, app) in &snapshot.apps {
            let deployment = if app.environment.is_empty() {
                app.name.clone()
            } else {
                tako_core::project_deployment_id(&app.name, &app.environment)
            };
            if id != &deployment || id.is_empty() || app.endpoints.values().any(|e| e.port == 0) {
                return Err(Error::other("invalid proxy deployment"));
            }
        }
        self.sql.publish(snapshot.sql)?;
        if snapshot.recovering {
            return Ok(());
        }
        let manager = self.lb.project_manager();
        let mut routes = RouteTable::default();
        let mut prepared = Vec::new();
        {
            let active = self.routes.read();
            for id in &snapshot.restoring_projects {
                if let Some(project) = manager.get_project(id) {
                    routes.set_config_routes(&project.config.read(), active.routes_for_app(id));
                }
            }
        }
        for (id, app) in snapshot.apps {
            let mut config = ProjectConfig {
                name: app.name,
                environment: app.environment,
                version: app.version,
                path: app.path,
                source_ip: app.source_ip,
                images: app.images,
                compose: app.compose,
                storages: Default::default(),
                min_instances: u32::from(!app.on_demand),
                observe_http: true,
                ..Default::default()
            };
            config.container_options.tcp_port = app.tcp_port;
            routes.set_config_routes(&config, app.routes);
            let project = manager.prepare_project(config);
            project.set_state(app.state);
            for (key, endpoint) in app.endpoints {
                let identity = (id.clone(), key.clone());
                let previous = observers
                    .get(&identity)
                    .and_then(Weak::upgrade)
                    .filter(|i| {
                        i.port() == Some(endpoint.port)
                            && i.internal_token() == endpoint.token
                            && i.compose_service() == endpoint.service
                            && i.build_version() == endpoint.version
                    });
                let instance =
                    project.observe_replica(key, endpoint.version, endpoint.token, previous);
                instance.set_port(endpoint.port);
                if let Some(service) = endpoint.service {
                    instance.set_projected_service(service);
                }
                instance.set_state(InstanceState::Healthy);
                project.add_healthy_instance(&instance);
                observers.insert(identity, Arc::downgrade(&instance));
            }
            prepared.push(project);
        }
        let mut previous = manager.list_projects();
        let mut active = self.routes.write();
        for project in prepared {
            previous.retain(|id| id != &project.name());
            manager.publish_project(&project);
            self.lb.register_project(project);
        }
        for id in previous {
            if snapshot.restoring_projects.contains(&id) {
                continue;
            }
            self.lb.unregister_app(&id);
            manager.remove_project(&id);
        }
        *active = routes;
        *self.challenges.write() = snapshot.challenges.into_iter().collect();
        self.generation
            .store(snapshot.generation, Ordering::Release);
        self.draining.store(snapshot.draining, Ordering::Release);
        self.routes_ready.notify_one();
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Activity {
    key: Key,
    active: u64,
    requests: u64,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Probe,
    Refresh(Vec<Activity>, Vec<tako_db::DatabaseId>, usize),
    Wake(String),
}

#[derive(Default)]
struct Session(HashMap<Key, (Weak<Instance>, u64, u64)>);

impl Session {
    fn account(&mut self, manager: &ProjectManager, activity: Vec<Activity>) -> io::Result<()> {
        // Each frame replaces this proxy's complete contribution. Validate
        // before applying it so a malformed report cannot partially drain it.
        let mut seen = HashSet::with_capacity(activity.len());
        for item in &activity {
            let active = item.active;
            if active >> 32 > 65536 || active as u32 as u64 > active >> 32 {
                return Err(Error::other("invalid active request count"));
            }
            if !seen.insert(&item.key) {
                return Err(Error::other("duplicate proxy activity"));
            }
        }
        self.0.retain(|key, (instance, active, _)| {
            let Some(instance) = instance.upgrade() else {
                return false;
            };
            if seen.contains(key) {
                return true;
            }
            instance.proxy_activity(*active, 0, 0);
            false
        });
        for Activity {
            key,
            active,
            requests,
        } in activity
        {
            let Some(instance) = manager
                .get_project(&key.0)
                .and_then(|app| app.get_instance(&key.1))
            else {
                continue;
            };
            let slot = self
                .0
                .entry(key)
                .or_insert_with(|| (Arc::downgrade(&instance), 0, 0));
            if !slot.0.ptr_eq(&Arc::downgrade(&instance)) {
                if let Some(old) = slot.0.upgrade() {
                    old.proxy_activity(slot.1, 0, 0);
                }
                *slot = (Arc::downgrade(&instance), 0, 0);
            }
            instance.proxy_activity(slot.1, active, requests.saturating_sub(slot.2));
            slot.1 = active;
            slot.2 = requests;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for (instance, active, _) in self.0.values() {
            if let Some(instance) = instance.upgrade() {
                instance.proxy_activity(*active, 0, 0);
            }
        }
    }
}

async fn read(socket: &mut UnixStream) -> io::Result<Vec<u8>> {
    let size = socket.read_u32().await? as usize;
    if size > MAX_FRAME {
        return Err(Error::other("oversized proxy frame"));
    }
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn send(socket: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(Error::other("oversized proxy frame"));
    }
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(bytes).await
}

fn check_peer(socket: &UnixStream) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(Error::other("unexpected proxy peer"));
    }
    Ok(())
}

async fn handle(
    mut socket: UnixStream,
    state: Arc<ServerState>,
    connection: u64,
) -> io::Result<()> {
    check_peer(&socket)?;
    let pid = socket
        .peer_cred()?
        .pid()
        .unwrap_or_else(|| std::process::id() as i32);
    let mut previous = None;
    let mut sent_at = None;
    loop {
        match serde_json::from_slice(&timeout(DEADLINE, read(&mut socket)).await??)? {
            Request::Probe => {
                // Exercise the same project, endpoint and routing locks as a
                // real refresh without registering a new proxy reader.
                let _ = Snapshot::capture(&state);
                return socket.write_u8(1).await;
            }
            Request::Refresh(activity, dirty, active) => {
                for id in dirty {
                    state.databases.host.mark_changed(&id);
                }
                // A predecessor from before an agent restart is absent from
                // the new manager. Its proxy may still have active streams.
                let busy = activity
                    .iter()
                    .filter(|a| a.active != 0)
                    .map(|a| a.key.clone())
                    .collect();
                state.proxy_progress.update(pid, connection, |reader| {
                    reader.session.account(&state.project_manager(), activity)?;
                    reader.captured = sent_at;
                    reader.active = active;
                    reader.busy = busy;
                    Ok(())
                })?;
                sent_at = Some(Instant::now());
                let next = Snapshot::capture(&state);
                // The departing agent detaches replicas and closes its
                // registrations. Never publish that teardown to a live proxy.
                if state.retiring() {
                    return Ok(());
                }
                if previous.as_ref() == Some(&next) {
                    timeout(DEADLINE, send(&mut socket, &[])).await??;
                } else {
                    timeout(DEADLINE, send(&mut socket, &serde_json::to_vec(&next)?)).await??;
                    previous = Some(next);
                }
            }
            Request::Wake(id) => {
                let result = proxy::resolve_app_backend(
                    &state.load_balancer,
                    &state.cold_start,
                    &state.drain_flag(),
                    &state.spawn_gate,
                    &id,
                )
                .await;
                let ready = matches!(result, BackendResolution::Ready { .. });
                return socket.write_u8(u8::from(ready)).await;
            }
        }
    }
}

pub(crate) async fn probe(dir: &Path) -> io::Result<bool> {
    let mut socket = UnixStream::connect(dir.join(SOCKET)).await?;
    check_peer(&socket)?;
    send(&mut socket, &serde_json::to_vec(&Request::Probe)?).await?;
    Ok(socket.read_u8().await? == 1)
}

pub(crate) async fn listen(state: Arc<ServerState>) -> io::Result<()> {
    let path = state.runtime_config().data_dir.join(SOCKET);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        // SAFETY: geteuid has no preconditions.
        if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(Error::other("unexpected proxy socket path"));
        }
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    state.proxy_progress.0.send_replace(Some(HashMap::new()));
    let permits = Arc::new(tokio::sync::Semaphore::new(256));
    tokio::spawn(async move {
        // Assign the order at accept time. The previous socket can still
        // have an unread report when its replacement starts refreshing.
        let mut connection = 0;
        loop {
            match listener.accept().await {
                Ok((socket, _)) => {
                    let Ok(permit) = permits.clone().try_acquire_owned() else {
                        continue;
                    };
                    let state = state.clone();
                    connection += 1;
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(error) = handle(socket, state, connection).await {
                            tracing::debug!(%error, "proxy session ended");
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to accept proxy session");
                    sleep(TICK).await;
                }
            }
        }
    });
    Ok(())
}

async fn refresh(
    view: &View,
    socket: &mut UnixStream,
    observers: &mut Observers,
) -> io::Result<()> {
    let mut items = Vec::new();
    observers.retain(|key, weak| {
        let Some(instance) = weak.upgrade() else {
            return false;
        };
        let (active, requests) = instance.local_activity();
        items.push(Activity {
            key: key.clone(),
            active,
            requests,
        });
        true
    });
    let dirty = {
        let mut pending = view.pending.lock();
        pending.extend(view.sql.activity()?);
        pending.iter().cloned().collect()
    };
    send(
        socket,
        &serde_json::to_vec(&Request::Refresh(
            items,
            dirty,
            view.requests.active_count(),
        ))?,
    )
    .await?;
    let bytes = read(socket).await?;
    view.pending.lock().clear();
    if !bytes.is_empty() {
        view.publish(serde_json::from_slice(&bytes)?, observers)?;
    }
    Ok(())
}

impl View {
    /// A cold proxy must start SQL before waiting for app readiness, but
    /// must not accept HTTP or replace a working proxy on a partial snapshot.
    pub(crate) async fn wait_for_routes(&self) {
        self.routes_ready.notified().await;
    }

    pub(crate) async fn subscribe(&self) -> io::Result<()> {
        let path = self.lb.project_manager().agent.clone().unwrap();
        let mut observers = Observers::default();
        let mut socket = timeout(Duration::from_secs(165), connect_loop(&path)).await??;
        timeout(DEADLINE, refresh(self, &mut socket, &mut observers)).await??;
        let view = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(TICK).await;
                if matches!(
                    timeout(DEADLINE, refresh(&view, &mut socket, &mut observers)).await,
                    Ok(Ok(()))
                ) {
                    continue;
                }
                tracing::warn!("Agent disconnected, retaining current routes");
                loop {
                    sleep(TICK).await;
                    if let Ok(next) = UnixStream::connect(&path).await
                        && check_peer(&next).is_ok()
                    {
                        socket = next;
                        break;
                    }
                }
            }
        });
        Ok(())
    }
}

// An agent upgrade briefly removes the socket. Retry only connection
// establishment. Replaying a partly sent wake could start an extra replica.
async fn connect_agent(path: &Path) -> io::Result<UnixStream> {
    timeout(DEADLINE, connect_loop(path)).await?
}

async fn connect_loop(path: &Path) -> io::Result<UnixStream> {
    loop {
        match UnixStream::connect(path).await {
            Ok(socket) => {
                check_peer(&socket)?;
                return Ok(socket);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                sleep(TICK).await
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) async fn wake(path: &Path, id: &str, lb: &LoadBalancer) -> io::Result<()> {
    timeout(Duration::from_secs(30), async {
        let mut socket = connect_agent(path).await?;
        send(
            &mut socket,
            &serde_json::to_vec(&Request::Wake(id.to_owned()))?,
        )
        .await?;
        if socket.read_u8().await? != 1 {
            return Err(Error::other("agent rejected wake"));
        }
        while lb.get_backend(id).is_none() {
            sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::{CertManager, CertManagerConfig};

    fn fixture(path: &Path) -> Arc<ServerState> {
        let certificates = Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: path.join("certs"),
            ..Default::default()
        }));
        let state = Arc::new(
            ServerState::new(path.into(), certificates, None, Default::default()).unwrap(),
        );
        let config = ProjectConfig {
            name: "web".into(),
            environment: "production".into(),
            version: "v1".into(),
            secrets: HashMap::from([("CREDENTIAL".into(), "do-not-forward".into())]),
            ..Default::default()
        };
        let id = config.deployment_id();
        let project = state.project_manager().register_project(config);
        project.set_state(ProjectState::Running);
        let instance = project.allocate_instance();
        instance.set_port(4040);
        project.set_instance_state(&instance, InstanceState::Healthy);
        state
            .routes
            .write()
            .set_app_routes(id, vec!["web.localhost".into()]);
        state.load_balancer.register_project(project);
        state
    }

    #[tokio::test]
    async fn revisions_preserve_traffic_and_reject_invalid_or_unadmitted_backends() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let view = View::new(dir.path());
        let mut observers = Observers::default();
        let next = Snapshot::capture(&state);
        let id = next.apps.keys().next().unwrap().clone();
        assert!(
            !serde_json::to_string(&next)
                .unwrap()
                .contains("do-not-forward")
        );
        view.publish(next, &mut observers).unwrap();
        assert_eq!(
            view.routes.read().select("web.localhost", "/"),
            Some(id.clone())
        );
        let backend = view.lb.get_backend(&id).unwrap();
        backend.request_started();
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert_eq!(view.lb.get_backend(&id).unwrap().instance().in_flight(), 1);
        let mut invalid = Snapshot::capture(&state);
        invalid
            .apps
            .get_mut(&id)
            .unwrap()
            .endpoints
            .values_mut()
            .next()
            .unwrap()
            .port = 0;
        assert!(view.publish(invalid, &mut observers).is_err());
        assert_eq!(
            view.lb.get_backend(&id).unwrap().endpoint().unwrap().port(),
            4040
        );
        state
            .project_manager()
            .get_project(&id)
            .unwrap()
            .suppress_instance_routing(backend.instance_id());
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert!(view.lb.get_backend(&id).is_none());
        backend.request_finished();
    }

    #[tokio::test]
    async fn a_pending_restore_keeps_its_old_proxy_routes_and_publishes_ready_peers() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let view = View::new(dir.path());
        let cold = View::new(dir.path());
        let mut observers = Observers::default();
        let pending = "web/production";
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        let project = state.project_manager().get_project(pending).unwrap();
        let spawner = state.project_manager.spawner();
        spawner.begin_recovery([pending.into()]);
        let peer = state.project_manager().register_project(ProjectConfig {
            name: "peer".into(),
            environment: "production".into(),
            ..Default::default()
        });
        peer.set_state(ProjectState::Running);
        let instance = peer.allocate_instance();
        instance.set_port(5050);
        peer.set_instance_state(&instance, InstanceState::Healthy);
        state
            .routes
            .write()
            .set_app_routes(peer.name(), vec!["peer.localhost".into()]);

        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        cold.publish(Snapshot::capture(&state), &mut Observers::default())
            .unwrap();
        assert_eq!(
            view.routes.read().select("web.localhost", "/").as_deref(),
            Some(pending)
        );
        assert!(view.lb.get_backend(pending).is_some());
        assert!(cold.lb.get_backend(pending).is_none());
        assert!(cold.lb.get_backend(&peer.name()).is_some());
        timeout(TICK, cold.wait_for_routes()).await.unwrap();

        *project.startup_retry.lock() = Some(true);
        let lock = state.get_deploy_lock(pending).await;
        spawner.finish_project_recovery(&project, &lock, &state.proxy_progress);
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert!(view.lb.get_backend(pending).is_some());
        state.project_manager().remove_project(pending);
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert!(view.routes.read().select("web.localhost", "/").is_none());
        assert!(view.lb.get_backend(pending).is_none());
    }

    #[tokio::test]
    async fn compose_cutover_switches_service_routes_and_replicas_in_one_snapshot() {
        use tako_core::compose::ComposeConfig;
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let view = View::new(dir.path());
        let mut observers = Observers::default();
        let name = "web/production";
        let project = state.project_manager().get_project(name).unwrap();
        let compose = |service: &str| ComposeConfig {
            file: "compose.yaml".into(),
            services: serde_json::from_value(serde_json::json!({
                (service): {"envs": {"production": {"route": "web.localhost"}}}
            }))
            .unwrap(),
        };
        project.config.write().compose = Some(compose("old"));
        let old = project.get_instances().pop().unwrap();
        old.set_projected_service("old".into());
        project.set_instance_state(&old, InstanceState::Healthy);
        let candidate =
            project.observe_replica("candidate".into(), "v2".into(), "token".into(), None);
        candidate.set_port(5050);
        candidate.set_projected_service("new".into());
        project.suppress_instance_routing(&candidate.id);
        project.set_instance_state(&candidate, InstanceState::Healthy);
        let routes = vec!["web.localhost".into()];
        state
            .routes
            .write()
            .set_config_routes(&project.config.read(), routes.clone());

        let check = |service: &str, port| {
            let routes = view.routes.read();
            let selected = routes.select_with_route("web.localhost", "/").unwrap();
            assert_eq!(selected.service.as_deref(), Some(service));
            assert_eq!(
                view.lb
                    .get_service_backend(name, service)
                    .unwrap()
                    .endpoint()
                    .unwrap()
                    .port(),
                port
            );
        };
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        check("old", 4040);
        let mut config = project.config.read().clone();
        config.compose = Some(compose("new"));
        config.version = "v2".into();
        project
            .enable_rollout_routing(&[candidate], &[old], || {
                project.update_config(config.clone());
                state.routes.write().set_config_routes(&config, routes);
                Ok(())
            })
            .unwrap();
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        check("new", 5050);
        assert!(view.lb.get_service_backend(name, "old").is_none());
    }

    #[tokio::test]
    async fn a_dead_proxy_releases_only_its_own_request_counts() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let manager = state.project_manager();
        let id = manager.list_projects().pop().unwrap();
        let app = manager.get_project(&id).unwrap();
        let instance = app.get_instances().pop().unwrap();
        let report = |count: u64| {
            vec![Activity {
                key: (id.clone(), instance.id.clone()),
                active: (count << 32) + 1,
                requests: count,
            }]
        };
        let mut first = Session::default();
        first.account(&manager, report(3)).unwrap();
        first.account(&manager, report(3)).unwrap();
        // Use a PID outside the host's process range to simulate exit.
        state
            .proxy_progress
            .update(i32::MAX, 1, |reader| {
                reader.session.account(&manager, report(2))
            })
            .unwrap();
        assert_eq!(instance.requests_total(), 5);
        assert_eq!(instance.short_in_flight(), 3);
        assert_eq!(instance.long_lived_in_flight(), 2);
        let mut duplicate = report(7);
        duplicate.extend(report(7));
        assert!(first.account(&manager, duplicate).is_err());
        assert_eq!(instance.requests_total(), 5);
        first.account(&manager, Vec::new()).unwrap();
        assert_eq!(instance.in_flight(), 2);
        drop(first);
        assert_eq!(instance.in_flight(), 2);
        state
            .proxy_progress
            .refresh(std::process::id() as i32, Some(Instant::now()), 0);
        assert_eq!(instance.in_flight(), 0);
    }

    #[tokio::test]
    async fn rolling_drain_keeps_acknowledged_requests_across_a_proxy_reconnect() {
        use crate::instances::wait_for_short_requests;

        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let manager = state.project_manager();
        let id = manager.list_projects().pop().unwrap();
        let instance = manager
            .get_project(&id)
            .unwrap()
            .get_instances()
            .pop()
            .unwrap();
        let report = |active: usize| {
            let activity = Activity {
                key: (id.clone(), instance.id.clone()),
                active: (active as u64) << 32,
                requests: 2,
            };
            serde_json::to_vec(&Request::Refresh(vec![activity], vec![], active)).unwrap()
        };
        let busy = report(2);
        let before = Instant::now();
        let (mut proxy, agent) = UnixStream::pair().unwrap();
        let server = tokio::spawn(handle(agent, state.clone(), 1));
        for _ in 0..2 {
            send(&mut proxy, &busy).await.unwrap();
            read(&mut proxy).await.unwrap();
        }
        drop(proxy);
        let _ = server.await;
        timeout(TICK, state.proxy_progress.acknowledged(before))
            .await
            .unwrap()
            .unwrap();
        assert!(!wait_for_short_requests(&instance, Duration::ZERO).await);

        let (mut proxy, agent) = UnixStream::pair().unwrap();
        let server = tokio::spawn(handle(agent, state.clone(), 2));
        send(&mut proxy, &busy).await.unwrap();
        read(&mut proxy).await.unwrap();
        assert_eq!(instance.requests_total(), 2);
        assert_eq!(instance.short_in_flight(), 2);
        let stale = state
            .proxy_progress
            .update(std::process::id() as i32, 1, |reader| {
                reader.session.account(&manager, vec![])
            });
        assert!(stale.is_err());
        assert!(!wait_for_short_requests(&instance, Duration::ZERO).await);
        send(&mut proxy, &report(0)).await.unwrap();
        read(&mut proxy).await.unwrap();
        assert!(wait_for_short_requests(&instance, Duration::ZERO).await);
        drop(proxy);
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_detached_predecessor_waits_for_new_routes_and_its_last_request() {
        let progress = Progress::default();
        let pid = std::process::id() as i32;
        let old = ("shop/production".to_string(), "previous".to_string());
        progress.refresh(pid, Some(Instant::now()), 0);
        let wait = progress.detached_idle(&old);
        tokio::pin!(wait);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.report(pid, Some(Instant::now()), 1, [old.clone()].into());
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.report(
            pid,
            Some(Instant::now()),
            1,
            [(old.0.clone(), "current".into())].into(),
        );
        timeout(TICK, wait).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn compose_retirement_waits_for_old_proxy_observers_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let name = "web/production";
        let app = state.project_manager().get_project(name).unwrap();
        let instance = app.get_instances().pop().unwrap();
        let progress = &state.proxy_progress;
        let pid = std::process::id() as i32;
        progress.refresh(pid, Some(Instant::now()), 0);
        let wait = progress.detached_project_idle(name, &app);
        tokio::pin!(wait);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.report(
            pid,
            Some(Instant::now()),
            1,
            [(name.into(), "old-observer".into())].into(),
        );
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.report(
            pid,
            Some(Instant::now()),
            1,
            [(name.into(), instance.id.clone())].into(),
        );
        timeout(TICK, wait).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn drain_requires_a_fresh_idle_proxy_report() {
        let progress = Progress::default();
        let pid = std::process::id() as i32;
        progress.refresh(pid, Some(Instant::now()), 0);
        let wait = progress.drained();
        tokio::pin!(wait);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.refresh(pid, Some(Instant::now()), 1);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.refresh(pid, Some(Instant::now()), 0);
        timeout(TICK, wait).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn retirement_requires_every_live_reader_even_after_disconnect() {
        let progress = Progress::default();
        let pid = std::process::id() as i32;
        // SAFETY: getppid has no preconditions.
        let other = unsafe { libc::getppid() };
        progress.refresh(pid, Some(Instant::now()), 0);
        progress.refresh(other, None, 0);
        let wait = progress.before_retirement();
        tokio::pin!(wait);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.refresh(pid, Some(Instant::now()), 0);
        assert!(timeout(TICK / 10, &mut wait).await.is_err());
        progress.refresh(other, Some(Instant::now()), 0);
        timeout(TICK, wait).await.unwrap();
    }

    #[tokio::test]
    async fn only_a_refresh_after_applying_a_new_snapshot_confirms_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let (mut proxy, agent) = UnixStream::pair().unwrap();
        let server = tokio::spawn(handle(agent, state.clone(), 1));
        let refresh = serde_json::to_vec(&Request::Refresh(vec![], vec![], 0)).unwrap();
        send(&mut proxy, &refresh).await.unwrap();
        assert!(!read(&mut proxy).await.unwrap().is_empty());
        let wait = state.proxy_progress.wait_for_proxy();
        tokio::pin!(wait);
        assert!(timeout(TICK / 4, &mut wait).await.is_err());
        // Acknowledging the frame captured before the check is insufficient.
        send(&mut proxy, &refresh).await.unwrap();
        assert!(read(&mut proxy).await.unwrap().is_empty());
        assert!(timeout(TICK / 4, &mut wait).await.is_err());
        send(&mut proxy, &refresh).await.unwrap();
        timeout(DEADLINE, &mut wait).await.unwrap().unwrap();
        drop(proxy);
        let _ = server.await;
    }

    #[tokio::test]
    async fn cold_request_can_connect_across_an_agent_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SOCKET);
        let client = tokio::spawn({
            let path = path.clone();
            async move { connect_agent(&path).await }
        });
        sleep(TICK / 2).await;
        assert!(!client.is_finished());
        let listener = UnixListener::bind(&path).unwrap();
        timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
        client.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn sql_bootstrap_does_not_publish_an_incomplete_http_table() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let view = View::new(dir.path());
        let mut observers = Observers::default();
        let id = state.project_manager().list_projects().pop().unwrap();
        let cold = View::new(dir.path());
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        state.recovering_routes.store(true, Ordering::Release);
        state.project_manager().remove_project(&id);
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert!(view.lb.get_backend(&id).is_some());
        cold.publish(Snapshot::capture(&state), &mut Observers::default())
            .unwrap();
        assert!(timeout(TICK / 10, cold.wait_for_routes()).await.is_err());
        state.recovering_routes.store(false, Ordering::Release);
        cold.publish(Snapshot::capture(&state), &mut Observers::default())
            .unwrap();
        timeout(TICK, cold.wait_for_routes()).await.unwrap();
        view.publish(Snapshot::capture(&state), &mut observers)
            .unwrap();
        assert!(view.lb.get_backend(&id).is_none());
    }

    #[tokio::test]
    async fn proxy_keeps_last_routes_when_agent_exits_and_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture(dir.path());
        let path = dir.path().join(SOCKET);
        let listener = UnixListener::bind(&path).unwrap();
        let view = View::new(dir.path());
        let id = state.project_manager().list_projects().pop().unwrap();
        let serving =
            tokio::spawn(async move { handle(listener.accept().await.unwrap().0, state, 1).await });
        view.subscribe().await.unwrap();
        serving.abort();
        let _ = serving.await;
        sleep(TICK * 3).await;
        assert_eq!(
            view.lb.get_backend(&id).unwrap().endpoint().unwrap().port(),
            4040
        );
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read(&mut socket).await.unwrap();
            send(
                &mut socket,
                &serde_json::to_vec(&Snapshot {
                    restoring_projects: BTreeSet::new(),
                    recovering: false,
                    sql: tako_db::DatabaseHost::new(Default::default())
                        .sql_routes(None)
                        .into(),
                    apps: Default::default(),
                    challenges: Default::default(),
                    generation: 2,
                    draining: false,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        });
        timeout(DEADLINE, async {
            while view.lb.get_backend(&id).is_some() {
                sleep(TICK).await;
            }
        })
        .await
        .unwrap();
        task.await.unwrap();
    }
}
