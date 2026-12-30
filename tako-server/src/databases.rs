//! Databases hosted by this server, and the database bindings of its apps.
//!
//! Per-database identities live under `<data_dir>/databases/<id>/`. PostgreSQL
//! accepts app connections through a private socket and a scoped peer relay.
//! KV uses the internal socket.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::{Mutex, RwLock};
use tako_core::{
    DatabaseBinding, DatabaseConnection, DatabaseEngine, DatabaseInfo, DatabaseQueryResult,
    DatabaseRestoreTarget, KvConnection, Response, StorageBinding, StorageProvider,
    WORKFLOWS_BINDING,
};
use tako_db::{Binding, DatabaseHost, DatabaseId, Home, HostConfig};

use crate::ServerState;
use crate::instances::ProjectConfig;
use crate::state_store::{AppDatabase, DatabaseSecrets, StoredDatabase};

pub(crate) mod backups;
pub(crate) mod gateway;
mod objects;
mod snapshots;
mod transfer;
pub(crate) mod work;

/// Scope suffix of the temporary bindings a release command receives.
const RELEASE_SCOPE_SUFFIX: &str = "#release";

pub(crate) struct Databases {
    pub(crate) brokers: tako_broker::Brokers,
    pub(crate) host: DatabaseHost,
    /// KV stores, which share the databases' names, bindings and grants.
    pub(crate) kv: tako_kv::KvHost,
    root: PathBuf,
    /// This server's device ID on a native network.
    server_id: RwLock<Option<String>>,
    /// Resolves other servers' private addresses, once the network is up.
    proxy: RwLock<Option<Arc<crate::native_proxy::NativeProxy>>>,
    opened: std::sync::atomic::AtomicBool,
    started: std::sync::atomic::AtomicBool,
    /// Listener and scheduler tasks, stopped when this process hands over.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    app_sockets: Mutex<HashMap<String, PathBuf>>,
    external_writer: RwLock<Option<SocketAddr>>,
    ha: RwLock<Option<gateway::Group>>,
    publish_ha: Mutex<BTreeSet<String>>,
    ha_pending: std::sync::atomic::AtomicBool,
    pub(crate) backups: Mutex<HashMap<String, backups::BackupState>>,
    /// Disk space held for restores, resets, and transfers in progress.
    pub(crate) snapshot_space: work::SnapshotSpace,
    /// The binding sets last applied to each scope, so a periodic refresh
    /// re-resolves homes without dropping a rollout's second set.
    applied: Mutex<HashMap<String, Vec<HashMap<String, AppDatabase>>>>,
    transfers: Mutex<transfer::Transfers>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Databases deploys are binding, and databases being deleted, so one
    /// cannot delete a database another is about to bind.
    pins: Arc<Mutex<HashMap<String, Pin>>>,
    /// Held while grants are read and rewritten, so a grant and a delete's
    /// revocation do not overwrite each other's changes.
    grants: Mutex<()>,
    /// Databases release commands are using, by app, until each ends.
    release_pins: Mutex<HashMap<String, DatabasePins>>,
}

#[derive(Default)]
struct Pin {
    deploys: usize,
    deleting: bool,
}

/// Databases a deploy binds; they cannot be deleted until it is dropped.
pub(crate) struct DatabasePins {
    pins: Arc<Mutex<HashMap<String, Pin>>>,
    names: Vec<String>,
}

impl Drop for DatabasePins {
    fn drop(&mut self) {
        let mut pins = self.pins.lock();
        for name in &self.names {
            if let Some(pin) = pins.get_mut(name) {
                pin.deploys = pin.deploys.saturating_sub(1);
                if pin.deploys == 0 && !pin.deleting {
                    pins.remove(name);
                }
            }
        }
    }
}

/// Marks a database as being deleted until dropped.
pub(crate) struct Deleting {
    pins: Arc<Mutex<HashMap<String, Pin>>>,
    name: String,
}

impl Drop for Deleting {
    fn drop(&mut self) {
        let mut pins = self.pins.lock();
        if let Some(pin) = pins.get_mut(&self.name) {
            pin.deleting = false;
            if pin.deploys == 0 {
                pins.remove(&self.name);
            }
        }
    }
}

/// A release command's database and KV store connections, by binding.
pub(crate) type ReleaseConnections = (
    HashMap<String, DatabaseConnection>,
    HashMap<String, KvConnection>,
);

impl Databases {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            brokers: Default::default(),
            host: DatabaseHost::new(HostConfig::default()),
            kv: tako_kv::KvHost::new(tako_kv::HostConfig::default()),
            root: data_dir.join("databases"),
            server_id: RwLock::new(None),
            proxy: RwLock::new(None),
            opened: std::sync::atomic::AtomicBool::new(false),
            started: std::sync::atomic::AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            app_sockets: Default::default(),
            external_writer: Default::default(),
            ha: Default::default(),
            publish_ha: Default::default(),
            ha_pending: Default::default(),
            backups: Mutex::new(HashMap::new()),
            snapshot_space: work::SnapshotSpace::default(),
            applied: Mutex::new(HashMap::new()),
            transfers: Mutex::new(transfer::Transfers::default()),
            locks: Mutex::new(HashMap::new()),
            pins: Arc::new(Mutex::new(HashMap::new())),
            grants: Mutex::new(()),
            release_pins: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::Acquire)
            && !self.ha_pending.load(std::sync::atomic::Ordering::Acquire)
            && self.tasks.lock().iter().all(|t| !t.is_finished())
    }

    /// Pins the databases a deploy binds until the returned guard drops.
    /// Fails for a database being deleted.
    pub(crate) fn pin<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<DatabasePins, String> {
        let mut names: Vec<String> = names.into_iter().map(str::to_owned).collect();
        names.sort();
        names.dedup();
        let mut pins = self.pins.lock();
        if let Some(name) = names
            .iter()
            .find(|name| pins.get(*name).is_some_and(|pin| pin.deleting))
        {
            return Err(format!("Database {name} is being deleted."));
        }
        for name in &names {
            pins.entry(name.clone()).or_default().deploys += 1;
        }
        Ok(DatabasePins {
            pins: self.pins.clone(),
            names,
        })
    }

    /// Marks a database as being deleted, unless a deploy is binding it.
    pub(crate) fn start_deleting(&self, name: &str) -> Result<Deleting, String> {
        let mut pins = self.pins.lock();
        let pin = pins.entry(name.to_owned()).or_default();
        if pin.deploys > 0 {
            return Err(format!(
                "A deploy that binds database {name} is in progress; delete it once that deploy finishes."
            ));
        }
        pin.deleting = true;
        Ok(Deleting {
            pins: self.pins.clone(),
            name: name.to_owned(),
        })
    }

    pub(crate) fn database_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    pub(crate) fn database_path(&self, id: &str) -> PathBuf {
        self.database_dir(id).join("database.pg")
    }

    pub(crate) fn kv_path(&self, id: &str) -> PathBuf {
        self.database_dir(id).join("store")
    }

    /// Opens a stored database's file and serves it. Blocks.
    fn register(&self, name: &str, engine: DatabaseEngine) -> Result<(), String> {
        match engine {
            DatabaseEngine::Sql => {
                let id = DatabaseId::parse(name)?;
                self.host
                    .register(id, self.database_path(name))
                    .map_err(|e| e.to_string())
            }
            DatabaseEngine::Kv => {
                let id = tako_kv::StoreId::parse(name)?;
                self.kv
                    .register(id, self.kv_path(name))
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub(crate) fn is_registered(&self, name: &str, engine: DatabaseEngine) -> bool {
        match engine {
            DatabaseEngine::Sql => {
                DatabaseId::parse(name).is_ok_and(|id| self.host.is_registered(&id))
            }
            DatabaseEngine::Kv => {
                tako_kv::StoreId::parse(name).is_ok_and(|id| self.kv.is_registered(&id))
            }
        }
    }

    /// Replaces an app environment's grants on both hosts; each serves only
    /// the names of its own engine.
    fn set_remote_grants(&self, scope: &str, names: &BTreeSet<String>, key: &str) {
        self.host.set_remote_grants(
            scope,
            names
                .iter()
                .filter_map(|id| DatabaseId::parse(id).ok())
                .collect(),
            key,
        );
        self.kv.set_remote_grants(
            scope,
            names
                .iter()
                .filter_map(|id| tako_kv::StoreId::parse(id).ok())
                .collect(),
            key,
        );
    }

    pub(crate) fn work_dir(&self, id: &str) -> PathBuf {
        self.database_dir(id).join("work")
    }

    /// Serializes administrative operations (snapshot, restore, import,
    /// export) on one database.
    pub(crate) fn lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn server_id(&self) -> Option<String> {
        self.server_id.read().clone()
    }

    /// Whether `binding` reaches this server's copy of database `name`. A
    /// binding to the same name on another server (where a move took the
    /// database) does not: that copy is someone else's.
    pub(crate) fn binds_here(&self, binding: &DatabaseBinding, name: &str) -> bool {
        binding.name == name && self.server_id().is_none_or(|own| own == binding.server)
    }

    /// The connections app processes receive for their bindings.
    pub(crate) fn connections(
        &self,
        bindings: &HashMap<String, AppDatabase>,
    ) -> HashMap<String, DatabaseConnection> {
        connections(bindings)
    }

    fn home(&self, binding: &DatabaseBinding) -> Home {
        let Some(own) = self.server_id() else {
            return Home::Local;
        };
        if own == binding.server {
            return Home::Local;
        }
        let proxy = self.proxy.read();
        Self::remote_home(binding, &own, |id| proxy.as_ref()?.server_address(id))
    }

    fn remote_home(
        binding: &DatabaseBinding,
        own: &str,
        resolve: impl Fn(&str) -> Option<IpAddr>,
    ) -> Home {
        let Some(key) = &binding.peer_key else {
            return Home::Unavailable {
                reason: format!(
                    "the {}'s server has not granted this app access; deploy it again from a full client",
                    binding.engine.noun()
                ),
            };
        };
        // Membership is independent of reachability. Only current members
        // can authorize failover through alternate gateways.
        let Some(address) = resolve(&binding.server) else {
            return Home::Unavailable {
                reason: format!(
                    "the server hosting this {} is not reachable right now",
                    binding.engine.noun()
                ),
            };
        };
        let port = match binding.engine {
            DatabaseEngine::Sql => tako_core::DATABASE_PEER_PORT,
            DatabaseEngine::Kv => tako_core::KV_PEER_PORT,
        };
        let alternates = binding
            .sql_gateways
            .iter()
            .filter(|id| {
                binding.engine == DatabaseEngine::Sql
                    && id.as_str() != own
                    && **id != binding.server
            })
            .take(2)
            .filter_map(|id| resolve(id))
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        Home::Remote {
            upstream: SocketAddr::new(address, port),
            alternates,
            key: key.clone(),
        }
    }

    /// Points the tokens of an app environment at their databases. Several
    /// binding sets can be active at once during a rolling update.
    pub(crate) fn apply_bindings(&self, scope: &str, sets: &[&HashMap<String, AppDatabase>]) {
        let owned: Vec<HashMap<String, AppDatabase>> =
            sets.iter().map(|set| (*set).clone()).collect();
        // Held while resolving, so a concurrent refresh cannot restore
        // older sets.
        let mut applied = self.applied.lock();
        self.resolve_bindings(scope, &owned);
        if owned.iter().all(HashMap::is_empty) {
            applied.remove(scope);
        } else {
            applied.insert(scope.to_owned(), owned);
        }
    }

    /// Re-resolves where the databases of every applied binding live.
    pub(crate) fn refresh_homes(&self) {
        let applied = self.applied.lock();
        for (scope, sets) in applied.iter() {
            self.resolve_bindings(scope, sets);
        }
    }

    fn resolve_bindings(&self, scope: &str, sets: &[HashMap<String, AppDatabase>]) {
        let mut seen = BTreeSet::new();
        let mut bindings = Vec::new();
        let mut workflows = Vec::new();
        let mut kv = Vec::new();
        for set in sets {
            for (alias, binding) in set {
                if !seen.insert(binding.token.clone()) {
                    continue;
                }
                let home = self.home(&binding.binding);
                match binding.binding.engine {
                    DatabaseEngine::Sql => {
                        let Ok(database) = DatabaseId::parse(&binding.binding.name) else {
                            continue;
                        };
                        let target = match alias.as_str() {
                            WORKFLOWS_BINDING => &mut workflows,
                            _ => &mut bindings,
                        };
                        target.push(Binding {
                            token_hash: tako_db::hash_token(&binding.token),
                            database,
                            home,
                        });
                    }
                    DatabaseEngine::Kv => {
                        let Ok(store) = tako_kv::StoreId::parse(&binding.binding.name) else {
                            continue;
                        };
                        kv.push(tako_kv::Binding {
                            token_hash: tako_kv::hash_token(&binding.token),
                            store,
                            home: match home {
                                _ if self.kv.uses_broker()
                                    && self.server_id().as_ref()
                                        != Some(&binding.binding.server) =>
                                {
                                    match &binding.binding.peer_key {
                                        Some(key) => tako_kv::Home::Broker {
                                            authority: binding.binding.server.clone(),
                                            key: key.clone(),
                                        },
                                        None => tako_kv::Home::Unavailable {
                                            reason: "Missing KV grant".into(),
                                        },
                                    }
                                }
                                Home::Local => tako_kv::Home::Local,
                                Home::Remote { upstream, key, .. } => {
                                    tako_kv::Home::Remote { upstream, key }
                                }
                                Home::Unavailable { reason } => {
                                    tako_kv::Home::Unavailable { reason }
                                }
                            },
                        });
                    }
                }
            }
        }
        self.host.set_bindings(scope, bindings);
        self.kv.set_bindings(scope, kv);
        if !scope.ends_with(RELEASE_SCOPE_SUFFIX) {
            self.host
                .set_bindings(&tako_core::workflows_grant_scope(scope), workflows);
        }
    }

    pub(crate) fn remove_bindings(&self, scope: &str) {
        let mut applied = self.applied.lock();
        applied.remove(scope);
        self.resolve_bindings(scope, &[]);
    }

    pub(crate) fn start_app_socket(&self, app: &str, directory: &Path) -> std::io::Result<()> {
        self.app_sockets
            .lock()
            .insert(app.to_owned(), directory.to_owned());
        Ok(())
    }

    pub(crate) fn stop_app_socket(&self, app: &str) {
        self.app_sockets.lock().remove(app);
    }

    pub(crate) fn sql_routes(&self) -> gateway::Routes {
        gateway::Routes {
            sockets: self.app_sockets.lock().clone(),
            sql: self.host.sql_routes(*self.external_writer.read()),
            gateway: self.ha.read().as_ref().map(|ha| ha.gateway.clone()),
        }
    }

    /// Validates requested bindings and assigns tokens. A binding keeps its
    /// token while it names the same database.
    pub(crate) fn prepare_bindings(
        &self,
        previous: &HashMap<String, AppDatabase>,
        requested: HashMap<String, DatabaseBinding>,
        config: &ProjectConfig,
    ) -> Result<HashMap<String, AppDatabase>, String> {
        if requested.is_empty() {
            return Ok(HashMap::new());
        }
        let own = self.server_id();
        let sdk = config
            .compose
            .as_ref()
            .map_or(config.container_options.sdk, |c| c.has_sdk_services());
        let mut prepared = HashMap::new();
        for (name, binding) in requested {
            if self.kv.uses_broker() && name == WORKFLOWS_BINDING {
                return Err(
                    "Network workflows use the broker and cannot bind a SQL database.".into(),
                );
            }
            if tako_core::is_runtime_binding(&name) {
                if binding.engine != DatabaseEngine::Sql {
                    return Err(format!(
                        "Workflow storage needs a SQL database; {} is a KV store.",
                        binding.name
                    ));
                }
            } else {
                tako_core::validate_database_name(&name)?;
                if !sdk {
                    return Err(
                        "Database and KV store bindings require an SDK-enabled release.".into(),
                    );
                }
            }
            tako_core::validate_database_name(&binding.name)?;
            let local = match &own {
                Some(own) => own == &binding.server,
                None => true,
            };
            if local
                && (!self.is_registered(&binding.name, binding.engine)
                    || backups::unavailable(self, &binding.name)?)
            {
                return Err(format!(
                    "Database binding `{name}` names {} {} that is not hosted on this server.",
                    binding.engine.noun(),
                    binding.name
                ));
            }
            // A binding keeps its token only while it reaches the same copy:
            // after a database moves to another server, old and new
            // instances must route to their own homes during the rollout.
            let existing = previous
                .get(&name)
                .filter(|existing| existing.binding.same_target(&binding));
            let token = existing
                .map(|existing| existing.token.clone())
                .unwrap_or_else(tako_db::generate_token);
            let mut binding = binding;
            if binding.peer_key.is_none() {
                if let Some(current) = existing {
                    binding.peer_key = current.binding.peer_key.clone();
                    binding.sql_gateways = current.binding.sql_gateways.clone();
                }
            }
            if tako_core::is_runtime_binding(&name)
                && !local
                && binding.peer_key.as_deref().is_none_or(str::is_empty)
            {
                return Err(
                    "Remote workflow storage requires a database grant from a full client.".into(),
                );
            }
            prepared.insert(name, AppDatabase { binding, token });
        }
        Ok(prepared)
    }

    /// Registers temporary bindings for a release command and returns their
    /// connections. They are removed with [`Self::end_release`].
    pub(crate) fn begin_release(
        &self,
        app: &str,
        config: &ProjectConfig,
        requested: HashMap<String, DatabaseBinding>,
    ) -> Result<ReleaseConnections, String> {
        // Release commands get their own tokens, and the environment's peer
        // keys, which deployers without administration do not send.
        let mut requested = requested;
        if requested.contains_key(WORKFLOWS_BINDING) {
            return Err("Release commands cannot use the workflow storage binding.".into());
        }
        for (name, binding) in &mut requested {
            if binding.peer_key.is_none()
                && let Some(current) = config
                    .databases
                    .get(name)
                    .filter(|current| current.binding.same_target(binding))
            {
                binding.peer_key = current.binding.peer_key.clone();
                binding.sql_gateways = current.binding.sql_gateways.clone();
            }
        }
        // The app's committed configuration may not bind these yet (a first
        // deploy runs its release command before the bindings are stored),
        // so the command pins them itself until it ends.
        let pins = self.pin(requested.values().map(|binding| binding.name.as_str()))?;
        let bindings = self.prepare_bindings(&HashMap::new(), requested, config)?;
        self.apply_bindings(&format!("{app}{RELEASE_SCOPE_SUFFIX}"), &[&bindings]);
        self.release_pins.lock().insert(app.to_owned(), pins);
        Ok((self.connections(&bindings), kv_connections(&bindings)))
    }

    pub(crate) fn end_release(&self, app: &str) {
        self.remove_bindings(&format!("{app}{RELEASE_SCOPE_SUFFIX}"));
        self.release_pins.lock().remove(app);
    }

    pub(crate) fn transfers(&self) -> parking_lot::MutexGuard<'_, transfer::Transfers> {
        self.transfers.lock()
    }
}

fn report(report: tako_db::MigrationReport) -> tako_core::DatabaseMigrationReport {
    tako_core::DatabaseMigrationReport {
        applied: report.applied,
        pending: report.pending,
        warnings: report.warnings,
    }
}

/// The loopback port used by server-side SQL clients.
pub(crate) fn app_port() -> u16 {
    static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *PORT.get_or_init(|| {
        std::env::var("TAKO_DATABASE_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(tako_core::DATABASE_APP_PORT)
    })
}

/// The connections app processes receive for their SQL bindings.
pub(crate) fn connections(
    bindings: &HashMap<String, AppDatabase>,
) -> HashMap<String, DatabaseConnection> {
    bindings
        .iter()
        .filter(|(name, binding)| {
            !tako_core::is_runtime_binding(name) && binding.binding.engine == DatabaseEngine::Sql
        })
        .map(|(name, binding)| (name.clone(), connection(binding)))
        .collect()
}

/// Container SDKs adapt this private Unix socket to an ephemeral
/// loopback URL for PostgreSQL drivers. No host ports are exposed.
pub(crate) fn for_container(
    mut bindings: HashMap<String, DatabaseConnection>,
) -> HashMap<String, DatabaseConnection> {
    for connection in bindings.values_mut() {
        connection.url = "unix:///run/tako/db.sock".into();
    }
    bindings
}

pub(crate) fn container_connections(
    bindings: &HashMap<String, AppDatabase>,
) -> HashMap<String, DatabaseConnection> {
    for_container(connections(bindings))
}

/// The hosted store of an app's workflow runs, from its `@workflows`
/// binding. tako-server is its only client.
pub(crate) fn workflow_store(
    app: &str,
    bindings: &HashMap<String, AppDatabase>,
) -> Option<tako_workflows::WorkflowStoreConfig> {
    bindings.get(WORKFLOWS_BINDING).map(|binding| {
        tako_workflows::WorkflowStoreConfig::hosted(
            connection(binding).url,
            binding.token.clone(),
            app,
        )
    })
}

pub(crate) fn connection(binding: &AppDatabase) -> DatabaseConnection {
    DatabaseConnection {
        url: format!("http://127.0.0.1:{}", app_port()),
        auth_token: binding.token.clone(),
    }
}

/// The connections app processes receive for their KV store bindings.
pub(crate) fn kv_connections(
    bindings: &HashMap<String, AppDatabase>,
) -> HashMap<String, KvConnection> {
    bindings
        .iter()
        .filter(|(_, binding)| binding.binding.engine == DatabaseEngine::Kv)
        .map(|(name, binding)| (name.clone(), KvConnection::new(&binding.token)))
        .collect()
}

impl ServerState {
    /// Opens the hosted databases and serves them to this server's apps.
    /// Runs before apps are restored, so they reach their databases at boot;
    /// their bindings are applied as each app is restored.
    pub(crate) async fn open_databases(
        self: &Arc<Self>,
        server_id: Option<String>,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let databases = &self.databases;
        if databases.opened.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some(server_id) = server_id {
            if self.runtime.data_dir.join("native-network.json").is_file() {
                databases
                    .kv
                    .attach_broker(databases.brokers.primary().bus.clone(), server_id.clone());
            }
            *databases.server_id.write() = Some(server_id);
        }
        let prepared = create_private_dir(&databases.root).and_then(|()| {
            self.state_store
                .list_databases()
                .map_err(|e| format!("read databases: {e}"))
        });
        let stored = match prepared {
            Ok(stored) => stored,
            Err(error) => {
                // Nothing was opened, so a later call (such as
                // `start_databases`) tries again.
                databases.opened.store(false, Ordering::Release);
                return Err(error);
            }
        };
        let data = self.runtime.data_dir.clone();
        match tokio::task::spawn_blocking(move || tako_db::postgres::reconcile(&data)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "PostgreSQL service reconciliation failed"),
            Err(error) => tracing::error!(%error, "PostgreSQL service task failed"),
        }
        for database in stored {
            let state = self.clone();
            let registered = tokio::task::spawn_blocking(move || {
                state
                    .databases
                    .register(&database.name, database.engine)
                    .map_err(|error| (database.name, error))
            })
            .await;
            match registered {
                Ok(Ok(())) => {}
                Ok(Err((name, error))) => {
                    tracing::error!(database = %name, %error, "Failed to open database");
                }
                Err(error) => tracing::error!(%error, "Failed to open database"),
            }
        }
        if databases.kv.uses_broker() {
            self.spawn_replay_listener()
                .inspect_err(|_| databases.opened.store(false, Ordering::Release))?;
        }
        *databases.external_writer.write() =
            tako_db::postgres::external_writer().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Registers a stored database that is not being served, as after a
    /// failed registration. Holds the database's lock, so it cannot race a
    /// delete, which unregisters it under that lock before forgetting it.
    pub(crate) async fn retry_database_registration(&self, name: &str) {
        let databases = &self.databases;
        if !databases.opened.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let Ok(Some(stored)) = self.state_store.get_database(name) else {
            return;
        };
        if databases.is_registered(name, stored.engine) {
            return;
        }
        let lock = databases.lock(name);
        let _guard = lock.lock().await;
        let Ok(Some(stored)) = self.state_store.get_database(name) else {
            return;
        };
        if databases.is_registered(name, stored.engine) {
            return;
        }
        let state = self.databases.clone();
        let owned = name.to_owned();
        let registered =
            tokio::task::spawn_blocking(move || state.register(&owned, stored.engine)).await;
        match registered {
            Ok(Ok(())) => {
                tracing::info!(database = %name, "Opened database after an earlier failure");
                self.refresh_database_routes();
            }
            Ok(Err(error)) => {
                tracing::warn!(database = %name, %error, "Database still cannot be opened")
            }
            Err(error) => {
                tracing::warn!(database = %name, %error, "Database still cannot be opened")
            }
        }
    }

    /// Start database grants, peer listeners and snapshots after network discovery.
    pub(crate) async fn start_databases(
        self: &Arc<Self>,
        native: Option<(String, Arc<crate::native_proxy::NativeProxy>)>,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        let server_id = native.as_ref().map(|(id, _)| id.clone());
        self.open_databases(server_id).await?;
        let databases = &self.databases;
        if databases.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some((_, proxy)) = native {
            *databases.proxy.write() = Some(proxy);
        }
        *databases.ha.write() = gateway::Group::load()?;
        self.refresh_database_routes();
        if databases.ha.read().is_some() {
            // Losing writer quorum must not block unrelated HTTP recovery.
            // Retry an interrupted grant change even if no client retries it.
            databases.ha_pending.store(true, Ordering::Release);
            let state = self.clone();
            let retry = tokio::spawn(async move {
                loop {
                    if state.databases.ha_pending.load(Ordering::Acquire)
                        && let Err(error) = state.sync_sql_grants().await
                    {
                        tracing::warn!(%error,"PostgreSQL grant reconciliation will retry");
                    }
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            });
            databases.tasks.lock().push(retry.abort_handle());
        }
        match self.state_store.all_database_grants() {
            Ok(grants) => {
                for (scope, grant) in grants {
                    databases.set_remote_grants(&scope, &grant.databases, &grant.key);
                }
            }
            Err(error) => return Err(format!("Failed to read database grants: {error}")),
        }
        let reaper = databases.host.spawn_reaper();
        databases.tasks.lock().push(reaper.abort_handle());
        self.spawn_database_peer_listener();
        let scheduler = backups::spawn_scheduler(self.clone());
        databases.tasks.lock().push(scheduler.abort_handle());
        Ok(())
    }

    /// Stop local management tasks and close client handles. The OCI
    /// runtime keeps the broker and PostgreSQL processes running.
    pub(crate) async fn stop_databases(&self) {
        self.databases
            .started
            .store(false, std::sync::atomic::Ordering::Release);
        for task in self.databases.tasks.lock().drain(..) {
            task.abort();
        }
        backups::stop_all(self).await;
        self.databases.brokers.stop();
        self.databases.host.close_all().await;
        let kv = self.databases.kv.clone();
        let _ = tokio::task::spawn_blocking(move || kv.close_all()).await;
    }

    /// Re-resolves where each applied binding's database lives, since other
    /// servers' addresses come from network state. Keeps a rollout's old and
    /// new binding sets.
    pub(crate) fn refresh_database_routes(&self) {
        self.databases.refresh_homes();
    }

    fn spawn_replay_listener(&self) -> Result<(), String> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let path = self.state_store.replay_socket();
        #[cfg(target_os = "linux")]
        let inherited = tako_socket::activation::take(&path);
        #[cfg(not(target_os = "linux"))]
        let inherited = None;
        let listener = if let Some(listener) = inherited {
            listener
        } else {
            // Only a primary reaches this point. Never unlink a file or a
            // symlink in place of a stale listener from an earlier primary.
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if !meta.file_type().is_socket() {
                    return Err("invalid channel socket path".into());
                }
                std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            }
            let listener =
                std::os::unix::net::UnixListener::bind(&path).map_err(|e| e.to_string())?;
            #[cfg(target_os = "linux")]
            tako_socket::activation::retain(&path, &listener).map_err(|e| e.to_string())?;
            listener
        };
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let listener = tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        let databases = self.databases.clone();
        let bus = databases.brokers.primary().bus.clone();
        let task = tokio::spawn(async move {
            #[cfg(target_os = "linux")]
            tako_socket::activation::wait_ready().await;
            if let Err(error) = tako_channels::broker::serve(listener, bus, move || {
                databases.brokers.primary().request()
            })
            .await
            {
                tracing::error!(%error,"Channel replay listener stopped");
            }
        });
        self.databases.tasks.lock().push(task.abort_handle());
        Ok(())
    }

    fn spawn_database_peer_listener(self: &Arc<Self>) {
        let Some(proxy) = self.databases.proxy.read().clone() else {
            return;
        };
        let kv = self.databases.kv.clone();
        let kv_proxy = proxy;
        let task = tokio::spawn(async move {
            let address = SocketAddr::new(IpAddr::V6(kv_proxy.address), tako_core::KV_PEER_PORT);
            loop {
                match bind_reuseport(address) {
                    Ok(listener) => {
                        tracing::info!(%address, "Serving KV stores to network servers");
                        let proxy = kv_proxy.clone();
                        tako_kv::serve_peers(
                            kv.clone(),
                            listener,
                            Arc::new(move |peer| proxy.is_server_address(peer)),
                        )
                        .await;
                    }
                    Err(error) => {
                        // The WireGuard interface may not be up yet.
                        tracing::debug!(%address, %error, "KV peer listener unavailable; retrying");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });
        self.databases.tasks.lock().push(task.abort_handle());
    }

    pub(crate) async fn handle_database_command(&self, command: tako_core::Command) -> Response {
        use tako_core::Command;
        // Only SQL databases support queries and migrations; backups and file transfers work
        // on both engines.
        let sql_only = match &command {
            Command::QueryDatabase { name, .. }
            | Command::MigrateDatabase { name, .. }
            | Command::ResetDatabase { name, .. } => Some(name.as_str()),
            _ => None,
        };
        if let Some(name) = sql_only
            && let Ok(Some(stored)) = self.state_store.get_database(name)
            && stored.engine == DatabaseEngine::Kv
        {
            return Response::error(format!(
                "{name} is a KV store; this works only on SQL databases."
            ));
        }
        if let Command::QueryDatabase { name, .. }
        | Command::QueryKv { name, .. }
        | Command::MigrateDatabase { name, .. }
        | Command::ResetDatabase { name, .. }
        | Command::BeginDatabaseImport { name, .. }
        | Command::FinishDatabaseImport { name, .. } = &command
            && (tako_core::validate_database_name(name).is_err()
                || backups::unavailable(&self.databases, name).unwrap_or(true))
        {
            return Response::error(format!("Database {name} is unavailable during a move."));
        }
        let result = match command {
            Command::ReserveDatabase {
                name,
                generation,
                vacant_revision,
                engine,
            } => self
                .databases
                .brokers
                .reserve_database(name, vacant_revision, generation, engine)
                .await
                .map(serde_json::Value::String)
                .map_err(|error| error.to_string()),
            Command::CreateDatabase {
                name,
                engine,
                generation,
                backup_key_base64,
                backup,
                recovery,
            } => {
                self.create_database(
                    name,
                    engine,
                    generation,
                    backup_key_base64,
                    backup,
                    recovery,
                )
                .await
            }
            Command::DeleteDatabase {
                name,
                generation,
                keep_snapshots,
            } => {
                self.delete_database(&name, generation.as_deref(), keep_snapshots)
                    .await
            }
            Command::DatabaseStatus { name } => self.database_status(name.as_deref()),
            Command::DeleteOrphanedKv {
                name,
                generation,
                home,
            } => self.delete_orphaned_kv(name, generation, home).await,
            Command::FenceDatabase {
                name,
                generation,
                target,
            } => backups::fence_for_move(self, &name, &generation, &target)
                .await
                .map(|()| serde_json::json!({"fenced":true})),
            Command::ConfigureDatabaseBackup {
                name,
                backup,
                recovery_generation,
            } => {
                self.configure_database_backup(&name, backup, recovery_generation.as_deref())
                    .await
            }
            Command::GrantDatabases {
                app,
                databases,
                keep_existing,
            } => match self.grant_databases(&app, databases, keep_existing) {
                Ok(data) => self.sync_sql_grants().await.map(|()| data),
                Err(e) => Err(e),
            },
            Command::SnapshotDatabase { name, reason, app } => {
                self.snapshot_database_command(&name, reason, app.as_deref())
                    .await
            }
            Command::ListDatabaseSnapshots { name } => backups::list_command(self, &name).await,
            Command::RestoreDatabase {
                name,
                target: DatabaseRestoreTarget::Latest,
                backup_key_base64,
            } => backups::restore(self, &name, backup_key_base64).await,
            Command::RestoreDatabase {
                name,
                target: DatabaseRestoreTarget::PrepareMove { source, generation },
                backup_key_base64,
            } => {
                backups::move_copy(
                    self,
                    &name,
                    &generation,
                    &source,
                    backup_key_base64.as_deref(),
                    false,
                )
                .await
            }
            Command::RestoreDatabase {
                name,
                target: DatabaseRestoreTarget::ActivateMove { source, generation },
                backup_key_base64,
            } => {
                backups::move_copy(
                    self,
                    &name,
                    &generation,
                    &source,
                    backup_key_base64.as_deref(),
                    true,
                )
                .await
            }
            Command::QueryDatabase { name, sql } => self.query_database(&name, sql).await,
            // KV errors keep their codes (a full store, an invalid request).
            Command::QueryKv { name, request } => return self.query_kv(&name, request).await,
            Command::MigrateDatabase {
                name,
                owner,
                migrations,
                dry_run,
                app,
            } => {
                self.migrate_database(&name, owner, migrations, dry_run, app.as_deref())
                    .await
            }
            Command::ResetDatabase {
                name,
                generation,
                force,
                owner,
                migrations,
            } => {
                self.reset_database(&name, &generation, force, owner, migrations)
                    .await
            }
            Command::BeginDatabaseImport {
                name,
                size_bytes,
                sha256,
            } => transfer::begin_import(self, &name, size_bytes, &sha256).await,
            Command::DatabaseImportChunk {
                name,
                upload_id,
                offset,
                data_base64,
            } => transfer::import_chunk(self, &name, &upload_id, offset, &data_base64).await,
            Command::FinishDatabaseImport { name, upload_id } => {
                transfer::finish_import(self, &name, &upload_id).await
            }
            Command::BeginDatabaseExport { name } => transfer::begin_export(self, &name).await,
            Command::DatabaseExportChunk {
                name,
                export_id,
                offset,
            } => transfer::export_chunk(self, &name, &export_id, offset).await,
            Command::FinishDatabaseExport { name, export_id } => {
                transfer::finish_export(self, &name, &export_id)
            }
            _ => Err("not a database command".to_string()),
        };
        match result {
            Ok(data) => Response::Ok { data },
            Err(message) => Response::error(message),
        }
    }

    pub(crate) fn hosted_database(&self, id: &str) -> Result<StoredDatabase, String> {
        tako_core::validate_database_name(id)?;
        self.state_store
            .get_database(id)
            .map_err(|e| format!("read database: {e}"))?
            .ok_or_else(|| format!("Database {id} is not hosted on this server."))
    }

    async fn delete_orphaned_kv(
        &self,
        name: String,
        generation: String,
        home: String,
    ) -> Result<serde_json::Value, String> {
        let id = tako_kv::StoreId::parse(&name)?;
        tako_core::validate_database_generation(&generation)?;
        if !backups::source_revoked(self, &home) {
            return Err("The previous KV server has not been revoked.".into());
        }
        let kv = self.databases.kv.clone();
        tokio::task::spawn_blocking(move || kv.delete_orphaned_namespace(&home, &id, &generation))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({"deleted": name}))
    }

    // Recording the database and publishing its broker namespace cannot be
    // atomic. Complete publication on retry without replacing a live bucket.
    async fn resume_kv_namespace(&self, stored: &StoredDatabase) -> Result<(), String> {
        let kv = self.databases.kv.clone();
        if stored.engine != DatabaseEngine::Kv || !kv.uses_broker() {
            return Ok(());
        }
        let store = tako_kv::StoreId::parse(&stored.name)?;
        let generation = stored.generation.clone();
        tokio::task::spawn_blocking(move || kv.create_namespace(&store, &generation))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    async fn create_database(
        &self,
        id: String,
        engine: DatabaseEngine,
        generation: String,
        backup_key_base64: String,
        backup: Option<StorageBinding>,
        recovery: bool,
    ) -> Result<serde_json::Value, String> {
        tako_core::validate_database_name(&id)?;
        tako_core::validate_database_generation(&generation)?;
        let key = decode_backup_key(&backup_key_base64)?;
        if let Some(backup) = &backup {
            validate_backup_storage(backup)?;
        }
        if engine == DatabaseEngine::Kv && self.databases.kv.uses_broker() {
            self.databases
                .brokers
                .primary()
                .ensure()
                .await
                .map_err(|e| e.to_string())?;
        }
        // Held until the database is recorded and registered, so a concurrent
        // create of the same name waits and then finds it, rather than
        // sharing (and on failure removing) its directory.
        let lock = self.databases.lock(&id);
        let _guard = lock.lock().await;
        if !recovery
            && self.databases.kv.uses_broker()
            && !self
                .databases
                .brokers
                .take_reservation(&id, &generation, engine)
        {
            return Err(format!(
                "Database {id} needs a committed reservation on this server."
            ));
        }
        if let Some(existing) = self
            .state_store
            .get_database(&id)
            .map_err(|e| e.to_string())?
        {
            if !recovery
                && existing.generation == generation
                && existing.engine == engine
                && existing.secrets.backup_key_base64 == backup_key_base64
                && !backups::fenced(&self.databases, &id)?
            {
                self.resume_kv_namespace(&existing).await?;
                if !self.databases.is_registered(&id, engine) {
                    return Err(format!("Database {id} is not open on this server."));
                }
                return Ok(
                    serde_json::to_value(self.database_info(&existing)?).expect("info serializes")
                );
            }
            return Err(format!("Database {id} already exists on this server."));
        }
        create_private_dir(&self.databases.root)?;
        create_private_dir(&self.databases.database_dir(&id))?;
        // A create that fails part way leaves nothing behind, so it can be
        // retried under the same name.
        let undo = |recorded: bool| {
            let path = self.databases.database_path(&id);
            if engine == DatabaseEngine::Sql
                && path.join("postgres.json").is_file()
                && let Err(error) = tako_db::postgres::delete(&path)
            {
                tracing::error!(database=%id,%error,"failed to retire PostgreSQL database after create failure");
                return;
            }
            if recorded && let Err(error) = self.state_store.delete_database(&id) {
                tracing::warn!(database = %id, %error, "Could not remove the record of a failed create");
            }
            let _ = std::fs::remove_dir_all(self.databases.database_dir(&id));
        };
        let create_path = match engine {
            DatabaseEngine::Sql => self.databases.database_path(&id),
            DatabaseEngine::Kv => self.databases.kv_path(&id),
        };
        let created = tokio::task::spawn_blocking(move || match engine {
            DatabaseEngine::Sql => tako_db::postgres::create(&create_path),
            DatabaseEngine::Kv => {
                tako_kv::KvHost::create_with_key(&create_path, key).map_err(|e| e.to_string())
            }
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|created| created.map_err(|e| format!("create database: {e}")));
        if let Err(error) = created {
            undo(false);
            return Err(error);
        }
        let stored = StoredDatabase {
            name: id.clone(),
            engine,
            generation,
            created_at_unix_secs: now_unix_secs(),
            secrets: DatabaseSecrets {
                backup_key_base64,
                backup,
            },
        };
        // Persist the publication guard before the database becomes visible.
        // After a crash the scheduler may run before the move resumes.
        if let Err(error) = backups::mark_unrestored(self, &stored, recovery, true).await {
            undo(false);
            return Err(error);
        }
        if let Err(error) = self.state_store.create_database(&stored) {
            undo(false);
            return Err(format!("record database: {error}"));
        }
        let databases = self.databases.clone();
        let register_id = id.clone();
        let namespace_generation = stored.generation.clone();
        let registered = tokio::task::spawn_blocking(move || {
            if engine == DatabaseEngine::Kv {
                databases
                    .kv
                    .create_namespace(
                        &tako_kv::StoreId::parse(&register_id)?,
                        &namespace_generation,
                    )
                    .map_err(|e| e.to_string())?;
            }
            databases.register(&register_id, engine)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|registered| registered);
        if let Err(error) = registered {
            undo(true);
            return Err(format!("open database: {error}"));
        }
        match engine {
            DatabaseEngine::Sql => {
                // Nothing to capture until something is written.
                if let Ok(database) = DatabaseId::parse(&id) {
                    self.databases.host.clear_changed(&database);
                }
            }
            DatabaseEngine::Kv => {
                // Nothing to snapshot until something is written.
                if let Ok(store) = tako_kv::StoreId::parse(&id) {
                    self.databases.kv.mark_new(&store);
                }
            }
        }
        tracing::info!(database = %id, engine = ?engine, "Created database");
        Ok(serde_json::to_value(self.database_info(&stored)?).expect("info serializes"))
    }

    async fn delete_database(
        &self,
        id: &str,
        generation: Option<&str>,
        keep_snapshots: bool,
    ) -> Result<serde_json::Value, String> {
        let requested = self.hosted_database(id)?;
        let lock = self.databases.lock(id);
        let _guard = lock.lock().await;
        // Another delete and create of the same name may have run while this
        // waited for the lock, or before the caller sent it: act only on the
        // database that was asked for.
        let stored = self.hosted_database(id)?;
        if stored.generation != generation.unwrap_or(&requested.generation) {
            return Err(format!(
                "Database {id} on this server is not the one asked for: a database of the same name was created again meanwhile. Nothing was deleted."
            ));
        }
        // From here, deploys cannot start binding the database; one already
        // binding it makes the delete wait for it to finish.
        let _deleting = self.databases.start_deleting(id)?;
        // An activation can commit before the directory update. Never
        // infer that a copy is stale from the client's directory alone.
        if keep_snapshots && !backups::unavailable(&self.databases, id)? {
            return Err(
                "Cannot remove an active database as an old copy. Finish the move first.".into(),
            );
        }
        if backups::unavailable(&self.databases, id)?
            && !backups::fenced(&self.databases, id)?
            && self
                .databases
                .database_dir(id)
                .join("prepared-move")
                .try_exists()
                .map_err(|e| e.to_string())?
        {
            return Err("Finish the prepared move before deleting its destination.".into());
        }
        let info = self.database_info(&stored)?;
        // Bindings of apps on this server are known to be current. Grants for
        // other servers can outlive the deployments that used them (deleting
        // an app does not reach this server), so they are revoked instead;
        // the CLI names them before asking to delete.
        if !info.bindings.is_empty() {
            return Err(format!(
                "Database {} is still bound by {} on this server. Remove the bindings and deploy those apps first.",
                stored.name,
                info.bindings.join(", ")
            ));
        }
        // Unregistering can time out on a request in flight; the database is
        // then still hosted, so its grants stay until this succeeds.
        match stored.engine {
            DatabaseEngine::Sql => {
                let database = DatabaseId::parse(id)?;
                if self.databases.host.is_registered(&database) {
                    self.databases
                        .host
                        .unregister(&database)
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            DatabaseEngine::Kv => {
                let store = tako_kv::StoreId::parse(id)?;
                if self.databases.kv.uses_broker() {
                    let kv = self.databases.kv.clone();
                    let namespace = store.clone();
                    tokio::task::spawn_blocking(move || kv.delete_namespace(&namespace))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| e.to_string())?;
                }
                if self.databases.kv.is_registered(&store) {
                    let kv = self.databases.kv.clone();
                    tokio::task::spawn_blocking(move || kv.unregister(&store))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        let grants = self.databases.grants.lock();
        for (scope, grant) in self
            .state_store
            .all_database_grants()
            .map_err(|e| format!("read grants: {e}"))?
        {
            if !grant.databases.contains(id) {
                continue;
            }
            let remaining: BTreeSet<String> = grant
                .databases
                .iter()
                .filter(|other| other.as_str() != id)
                .cloned()
                .collect();
            let key = self
                .state_store
                .set_database_grants(&scope, &remaining)
                .map_err(|e| format!("revoke grants: {e}"))?;
            self.databases.set_remote_grants(
                &scope,
                &remaining,
                key.as_deref().unwrap_or_default(),
            );
        }
        drop(grants);
        self.sync_sql_grants().await?;
        // An open import file would otherwise keep its disk space, and take
        // more chunks, after its directory is removed.
        transfer::cancel(self, id);
        // The files go before the record, so a delete that fails here can be
        // run again: it still finds the database, and its snapshots.
        let dir = self.databases.database_dir(id);
        let kv_path = self.databases.kv_path(id);
        let pg_path = self.databases.database_path(id);
        tokio::task::spawn_blocking(move || match stored.engine {
            DatabaseEngine::Kv => tako_kv::remove_hosted_directory(&dir, &kv_path),
            DatabaseEngine::Sql => {
                if pg_path.join("postgres.json").try_exists()? {
                    tako_db::postgres::delete(&pg_path).map_err(std::io::Error::other)?;
                }
                std::fs::remove_dir_all(dir)
            },
        })
            .await
            .map_err(|e| e.to_string())?
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(format!(
                        "remove database files: {e}. The database is no longer served; run the delete again to finish it."
                    ))
                }
            })?;
        self.state_store
            .delete_database(id)
            .map_err(|e| format!("forget database: {e}"))?;
        self.databases.backups.lock().remove(id);
        tracing::info!(database = %stored.name, "Deleted database");
        // Without the database's records its snapshots cannot be decrypted;
        // they go with it, unless another copy lives on and shares them.
        if keep_snapshots {
            return Ok(serde_json::json!({"deleted": id, "warnings": []}));
        }
        let mut warnings = Vec::new();
        // Deleting the snapshots deletes them for every copy of this
        // generation, also one that a move left holding them, and fences the
        // prefix so none publishes again; removing only a copy keeps them.
        let deleted = backups::delete_all(&stored).await;
        match deleted {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!(database = %stored.name, objects = count, "Deleted database snapshots");
            }
            Err(error) => warnings.push(format!(
                "Could not delete every snapshot of {}: {error}. Remove `_tako/databases/{}/{}/` from the backup storage.",
                stored.name, stored.name, stored.generation
            )),
        }
        Ok(serde_json::json!({"deleted": id, "warnings": warnings}))
    }

    fn database_status(&self, id: Option<&str>) -> Result<serde_json::Value, String> {
        let stored = match id {
            Some(id) => vec![self.hosted_database(id)?],
            None => self
                .state_store
                .list_databases()
                .map_err(|e| format!("read databases: {e}"))?,
        };
        let infos = stored
            .iter()
            .map(|db| self.database_info(db))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(serde_json::json!({ "databases": infos }))
    }

    fn database_info(&self, stored: &StoredDatabase) -> Result<DatabaseInfo, String> {
        let mut bindings = BTreeSet::new();
        let mut record = |scope: &str, set: &HashMap<String, AppDatabase>| {
            for (alias, binding) in set {
                if self.databases.binds_here(&binding.binding, &stored.name) {
                    bindings.insert(
                        tako_core::runtime_grant_scope(alias, scope)
                            .unwrap_or_else(|| scope.to_owned()),
                    );
                }
            }
        };
        for (scope, set) in self
            .state_store
            .all_app_databases()
            .map_err(|e| format!("read database bindings: {e}"))?
        {
            record(&scope, &set);
        }
        // The binding sets in use, also the previous one a rollout keeps
        // until old instances drain, and a release command's.
        for (scope, sets) in self.databases.applied.lock().iter() {
            for set in sets {
                record(scope, set);
            }
        }
        let remote_grants = self
            .state_store
            .all_database_grants()
            .map_err(|e| format!("read database grants: {e}"))?
            .into_iter()
            .filter(|(_, grant)| grant.databases.contains(&stored.name))
            .map(|(scope, _)| scope)
            .collect();
        let size_bytes = match stored.engine {
            DatabaseEngine::Sql => DatabaseId::parse(&stored.name)
                .ok()
                .and_then(|id| self.databases.host.size_bytes(&id)),
            DatabaseEngine::Kv => tako_kv::StoreId::parse(&stored.name)
                .ok()
                .and_then(|id| self.databases.kv.size_bytes(&id)),
        }
        .unwrap_or(0);
        Ok(DatabaseInfo {
            name: stored.name.clone(),
            engine: stored.engine,
            generation: stored.generation.clone(),
            created_at_unix_secs: stored.created_at_unix_secs,
            size_bytes,
            bindings: bindings.into_iter().collect(),
            remote_grants,
            backup: backups::status(self, stored),
        })
    }

    async fn configure_database_backup(
        &self,
        id: &str,
        backup: Option<StorageBinding>,
        recovery_generation: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        self.hosted_database(id)?;
        if let Some(backup) = &backup {
            validate_backup_storage(backup)?;
        }
        // Waits for a restore or a transfer in progress.
        let lock = self.databases.lock(id);
        let _guard = lock.lock().await;
        let stored = self.hosted_database(id)?;
        if let Some(generation) = recovery_generation {
            if stored.generation != generation {
                return Err(format!(
                    "Database {id} has a different generation on this server."
                ));
            }
            // A former home can still hold stale data. Re-establish the guard
            // before the scheduler sees the new destination, even on a retry.
            let _exclusive = self.databases.start_deleting(id)?;
            let info = self.database_info(&stored)?;
            if !info.bindings.is_empty() || !info.remote_grants.is_empty() {
                return Err("Cannot stage a move over a bound database.".into());
            }
            if backups::awaiting_namespace(&self.databases, id)? {
                self.resume_kv_namespace(&stored).await?;
            }
            backups::mark_unrestored(self, &stored, true, false).await?;
        }
        let moved = match (&stored.secrets.backup, &backup) {
            (Some(old), Some(new)) => !tako_core::same_backup_destination(old, new),
            (None, None) => false,
            _ => true,
        };
        let secrets = DatabaseSecrets {
            backup_key_base64: stored.secrets.backup_key_base64.clone(),
            backup,
        };
        self.state_store
            .set_database_secrets(id, &secrets)
            .map_err(|e| format!("store backup configuration: {e}"))?;
        if moved {
            self.databases.backups.lock().remove(id);
            if secrets.backup.is_some() {
                snapshots::mark_changed(self, &stored);
            }
        }
        let updated = self.hosted_database(id)?;
        Ok(serde_json::to_value(self.database_info(&updated)?).expect("info serializes"))
    }

    fn grant_databases(
        &self,
        app: &str,
        ids: Vec<String>,
        keep_existing: bool,
    ) -> Result<serde_json::Value, String> {
        app.parse::<tako_network::ProjectEnv>()
            .map_err(|_| "Grants name an app environment as `<app>/<env>`.".to_owned())?;
        crate::release::validate_app_name(app)?;
        // Pinned while the grant is stored, so a delete cannot pass its
        // revocation in between: one already under way makes this fail, and
        // one that starts meanwhile is refused. Grants kept from before are
        // covered by the grants lock, which a delete's revocation takes.
        let _pins = self.databases.pin(ids.iter().map(String::as_str))?;
        let _grants = self.databases.grants.lock();
        let mut granted = BTreeSet::new();
        for id in ids {
            self.hosted_database(&id)?;
            if backups::unavailable(&self.databases, &id)? {
                return Err(format!("Database {id} is being moved."));
            }
            granted.insert(id);
        }
        if keep_existing
            && let Some(existing) = self
                .state_store
                .all_database_grants()
                .map_err(|e| format!("read grants: {e}"))?
                .remove(app)
        {
            granted.extend(existing.databases);
        }
        let kv_only = |names: &BTreeSet<String>| {
            names
                .iter()
                .filter(|name| {
                    self.hosted_database(name)
                        .is_ok_and(|db| db.engine == DatabaseEngine::Kv)
                })
                .cloned()
                .collect::<BTreeSet<_>>()
        };
        let kv_names = kv_only(&granted);
        let gateways = if granted.len() > kv_names.len()
            && let Some(ha) = self.databases.ha.read().as_ref()
        {
            self.databases
                .proxy
                .read()
                .as_ref()
                .ok_or("missing network membership")?
                .sql_gateways(&ha.hosts)?
        } else {
            Vec::new()
        };
        let revokes_kv = self.databases.kv.uses_broker()
            && self
                .state_store
                .all_database_grants()
                .map_err(|e| e.to_string())?
                .get(app)
                .is_some_and(|prior| !kv_only(&prior.databases).is_subset(&kv_names));
        if revokes_kv {
            self.databases
                .kv
                .publish_grants(app, &BTreeSet::new(), "")
                .map_err(|e| e.to_string())?;
        }
        let key = self
            .state_store
            .set_database_grants(app, &granted)
            .map_err(|e| format!("store grants: {e}"))?;
        self.databases
            .set_remote_grants(app, &granted, key.as_deref().unwrap_or_default());
        if !kv_names.is_empty() {
            self.databases
                .kv
                .publish_grants(app, &kv_names, key.as_deref().unwrap_or_default())
                .map_err(|e| e.to_string())?;
        }
        // The deploying administrator hands the key to the app's servers.
        Ok(
            serde_json::json!({"app": app, "databases": granted, "peer_key": key,"sql_gateways":gateways}),
        )
    }

    /// Only application SQL bindings and grants authorize deploy-time SQL.
    fn app_uses_database(&self, app: &str, id: &str) -> bool {
        if app.parse::<tako_network::ProjectEnv>().is_err() {
            return false;
        }
        let bound = self
            .state_store
            .get_app_databases(app)
            .is_ok_and(|bindings| {
                bindings.iter().any(|(name, binding)| {
                    !tako_core::is_runtime_binding(name)
                        && self.databases.binds_here(&binding.binding, id)
                })
            });
        bound
            || self
                .state_store
                .all_database_grants()
                .unwrap_or_default()
                .get(app)
                .is_some_and(|grant| grant.databases.contains(id))
    }

    async fn snapshot_database_command(
        &self,
        id: &str,
        reason: tako_core::SnapshotReason,
        app: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        use tako_core::SnapshotReason;
        let stored = self.hosted_database(id)?;
        // App deployers may request backups only for databases their
        // app already uses; administrators send no app.
        if let Some(app) = app {
            if !self.app_uses_database(app, id) {
                return Err(format!("{app} does not use database {}.", stored.name));
            }
            // Deploys record only the point before a release command; full
            // images need administration.
            if reason != SnapshotReason::Release {
                return Err(
                    "App deployers may request a backup only before a release command.".into(),
                );
            }
        }
        // A database without backups is not an error before a release.
        if reason == SnapshotReason::Release && stored.secrets.backup.is_none() {
            return Ok(serde_json::json!({"skipped": "backups are not configured"}));
        }
        if stored.engine == DatabaseEngine::Kv
            && reason == SnapshotReason::Release
            && !backups::has_changes(self, &stored).await
        {
            return Ok(serde_json::json!({"skipped": "no changes since the last snapshot"}));
        }
        let snapshot = backups::mark(self, &stored, reason).await?;
        Ok(serde_json::json!({ "snapshot": snapshot }))
    }

    async fn migrate_database(
        &self,
        id: &str,
        owner: String,
        migrations: Vec<tako_core::DatabaseMigration>,
        dry_run: bool,
        app: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let stored = self.hosted_database(id)?;
        // A deployer applies only its own app's migrations, and only to a
        // database its app environment uses.
        if let Some(app) = app {
            if !self.app_uses_database(app, id) {
                return Err(format!("{app} does not use database {}.", stored.name));
            }
            if app.split('/').next() != Some(owner.as_str()) {
                return Err(format!("{app} cannot apply migrations of {owner}."));
            }
        }
        let database = DatabaseId::parse(id)?;
        let migrations: Vec<tako_db::Migration> = migrations
            .into_iter()
            .map(|m| tako_db::Migration {
                name: m.name,
                sql: m.sql,
            })
            .collect();
        let plan = self
            .databases
            .host
            .migrate(&database, owner.clone(), migrations.clone(), true)
            .await
            .map_err(|e| e.to_string())?;
        if dry_run || plan.pending.is_empty() {
            return Ok(serde_json::to_value(report(plan)).expect("report serializes"));
        }
        // Names what the migrations change, when backups are configured.
        if stored.secrets.backup.is_some() {
            backups::mark(self, &stored, tako_core::SnapshotReason::Migration)
                .await
                .map_err(|e| format!("Back up {} before migrations: {e}", stored.name))?;
        }
        let lock = self.databases.lock(id);
        let _guard = lock.lock().await;
        // The database was read before the lock; a delete and create of the
        // same name meanwhile leaves one these migrations were not planned
        // and snapshotted for.
        if self.hosted_database(id)?.generation != stored.generation {
            return Err(format!(
                "Database {id} was replaced by a new database of the same name meanwhile; no migrations were applied."
            ));
        }
        let applied = self
            .databases
            .host
            .migrate(&database, owner, migrations, false)
            .await
            .map_err(|e| e.to_string())?;
        if !applied.applied.is_empty() {
            tracing::info!(database = %id, migrations = ?applied.applied, "Applied migrations");
        }
        Ok(serde_json::to_value(report(applied)).expect("report serializes"))
    }

    async fn reset_database(
        &self,
        id: &str,
        generation: &str,
        force: bool,
        owner: Option<String>,
        migrations: Vec<tako_core::DatabaseMigration>,
    ) -> Result<serde_json::Value, String> {
        let lock = self.databases.lock(id);
        let _operation = lock.lock().await;
        let stored = self.hosted_database(id)?;
        if stored.generation != generation {
            return Err(format!(
                "Database {id} was replaced. Refresh the network before resetting it."
            ));
        }
        // Block new deployments and remote grants through the replacement.
        // The caller's project file can't see other projects sharing this DB.
        let _exclusive = self.databases.start_deleting(id)?;
        if !force {
            let info = self.database_info(&stored)?;
            if info
                .bindings
                .iter()
                .chain(&info.remote_grants)
                .any(|scope| {
                    scope
                        .split('#')
                        .next()
                        .is_some_and(|app| app.ends_with("/production"))
                })
            {
                return Err(format!(
                    "{id} is used by a production environment. Pass --force to reset it anyway."
                ));
            }
        }
        if !migrations.is_empty() && owner.as_deref().is_none_or(str::is_empty) {
            return Err("A reset with migrations must name the app they belong to.".into());
        }
        if stored.engine != DatabaseEngine::Sql {
            return Err("Only PostgreSQL databases can be reset.".into());
        }
        let migrations: Vec<tako_db::Migration> = migrations
            .into_iter()
            .map(|m| tako_db::Migration {
                name: m.name,
                sql: m.sql,
            })
            .collect();
        let (result, mut warnings) = backups::replace_postgres(
            self,
            &stored,
            None,
            owner,
            migrations,
            "database is being reset",
        )
        .await?;
        warnings.extend(result.warnings);
        let applied = result.applied;
        tracing::info!(database = %id, ?applied, "Reset database");
        Ok(serde_json::json!({"database": id, "warnings": warnings, "applied": applied}))
    }

    async fn query_database(&self, id: &str, sql: String) -> Result<serde_json::Value, String> {
        self.hosted_database(id)?;
        let database = DatabaseId::parse(id)?;
        let result = self
            .databases
            .host
            .admin_query(&database, sql, tako_core::DATABASE_QUERY_MAX_ROWS)
            .await
            .map_err(|e| e.to_string())?;
        let rows = result
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(json_value).collect())
            .collect();
        Ok(serde_json::to_value(DatabaseQueryResult {
            columns: result.columns,
            rows,
            affected_row_count: result.affected_row_count,
            truncated: result.truncated,
        })
        .expect("query result serializes"))
    }

    async fn query_kv(&self, id: &str, request: tako_core::KvRequest) -> Response {
        let stored = match self.hosted_database(id) {
            Ok(stored) => stored,
            Err(message) => return Response::error(message),
        };
        if stored.engine != DatabaseEngine::Kv {
            return Response::error(format!("{id} is a SQL database; use `tako db query`."));
        }
        let store = match tako_kv::StoreId::parse(id) {
            Ok(store) => store,
            Err(message) => return Response::error(message),
        };
        let kv = self.databases.kv.clone();
        match tokio::task::spawn_blocking(move || kv.admin(&store, request)).await {
            Ok(Ok(value)) => Response::ok(value),
            Ok(Err(error)) => error.into_response(),
            Err(error) => Response::error(error.to_string()),
        }
    }
}

pub(crate) fn json_value(value: tako_db::Value) -> serde_json::Value {
    match value {
        tako_db::Value::Null => serde_json::Value::Null,
        tako_db::Value::Integer(value) => value.into(),
        tako_db::Value::Float(value) => serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        tako_db::Value::Text(value) => value.into(),
        tako_db::Value::Blob(value) => serde_json::json!({"base64": BASE64.encode(value)}),
    }
}

pub(crate) fn decode_backup_key(value: &str) -> Result<[u8; 32], String> {
    let bytes = BASE64
        .decode(value)
        .map_err(|_| "database backup key is not valid base64".to_string())?;
    bytes
        .try_into()
        .map_err(|_| "database backup key must be 32 bytes".to_string())
}

pub(crate) fn validate_backup_storage(storage: &StorageBinding) -> Result<(), String> {
    if storage.provider != StorageProvider::S3 {
        return Err("Database backup storage must be S3-compatible.".into());
    }
    if storage.public_base_url.is_some() {
        return Err("Database backup storage must be private (no public_base_url).".into());
    }
    for (value, field) in [
        (&storage.bucket, "bucket"),
        (&storage.endpoint, "endpoint"),
        (&storage.region, "region"),
        (&storage.access_key_id, "access_key_id"),
        (&storage.secret_access_key, "secret_access_key"),
    ] {
        if value.as_deref().is_none_or(str::is_empty) {
            return Err(format!("Database backup storage is missing `{field}`."));
        }
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("secure {}: {e}", path.display()))
}

fn bind_reuseport(address: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = match address {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    // A reloading server's old and new processes serve the port together.
    socket.set_reuseport(true)?;
    socket.bind(address)?;
    socket.listen(1024)
}

pub(crate) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(server: &str, key: Option<&str>) -> DatabaseBinding {
        DatabaseBinding {
            name: "shop".into(),
            server: server.into(),
            sql_gateways: vec![],
            peer_key: key.map(str::to_owned),
            engine: tako_core::DatabaseEngine::Sql,
        }
    }

    #[test]
    fn remote_bindings_need_their_grant_key() {
        let dir = tempfile::tempdir().unwrap();
        let databases = Databases::new(dir.path());
        *databases.server_id.write() = Some("this".into());
        assert_eq!(databases.home(&binding("this", None)), Home::Local);
        let Home::Unavailable { reason } = databases.home(&binding("other", None)) else {
            panic!("a remote binding without a key is unavailable");
        };
        assert!(reason.contains("full client"));
        // Without the network, other servers' addresses are unknown.
        let Home::Unavailable { reason } = databases.home(&binding("other", Some("key"))) else {
            panic!("an unknown address is unavailable");
        };
        assert!(reason.contains("not reachable"));
    }

    #[test]
    fn sql_failover_requires_a_current_authority() {
        let mut grant = binding("home", Some("issued"));
        grant.sql_gateways = vec!["here".into(), "other".into()];
        let owner = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let other = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let directory = |id: &str| match id {
            "home" => Some(owner),
            "other" => Some(other),
            _ => panic!("unexpected gateway"),
        };
        let Home::Remote {
            upstream,
            alternates,
            ..
        } = Databases::remote_home(&grant, "here", directory)
        else {
            panic!("missing gateway")
        };
        assert_eq!(
            upstream,
            SocketAddr::new(owner, tako_core::DATABASE_PEER_PORT)
        );
        assert_eq!(
            alternates,
            [SocketAddr::new(other, tako_core::DATABASE_PEER_PORT)]
        );
        grant.engine = DatabaseEngine::Kv;
        assert!(matches!(Databases::remote_home(&grant, "here", directory),
            Home::Remote { alternates, .. } if alternates.is_empty()));
        grant.engine = DatabaseEngine::Sql;
        let revoked = Databases::remote_home(&grant, "here", |id| (id == "other").then_some(other));
        assert!(matches!(revoked, Home::Unavailable { .. }));
    }

    #[test]
    fn release_bindings_take_the_environment_peer_key() {
        let dir = tempfile::tempdir().unwrap();
        let databases = Databases::new(dir.path());
        *databases.server_id.write() = Some("this".into());
        let mut config = ProjectConfig::default();
        config.databases.insert(
            "main".into(),
            AppDatabase {
                binding: binding("other", Some("issued")),
                token: "app-token".into(),
            },
        );
        let requested = HashMap::from([("main".to_owned(), binding("other", None))]);
        let (connections, _) = databases
            .begin_release("demo/production", &config, requested)
            .unwrap();
        assert_ne!(
            connections["main"].auth_token, "app-token",
            "release commands get their own token"
        );
        {
            let applied = databases.applied.lock();
            let release = &applied["demo/production#release"][0]["main"];
            assert_eq!(release.binding.peer_key.as_deref(), Some("issued"));
        }
        // The database cannot be deleted while the release command runs.
        assert!(databases.start_deleting("shop").is_err());
        databases.end_release("demo/production");
        assert!(databases.start_deleting("shop").is_ok());
    }

    #[test]
    fn only_sdk_releases_can_bind_app_sql_and_none_can_bind_replay() {
        use crate::instances::ProjectLaunch;
        let dir = tempfile::tempdir().unwrap();
        let databases = Databases::new(dir.path());
        *databases.server_id.write() = Some("edge".into());
        let prepare = |alias: &str, config: &ProjectConfig| {
            databases.prepare_bindings(
                &HashMap::new(),
                HashMap::from([(alias.to_owned(), binding("other", Some("issued")))]),
                config,
            )
        };
        let mut config = ProjectConfig::default();
        assert!(prepare("@channels", &config).is_err());
        assert!(prepare("main", &config).is_ok());
        config.launch = ProjectLaunch::Container {
            image: "app".into(),
            port: 3000,
        };
        assert!(prepare("@channels", &config).is_err());
        assert!(prepare("main", &config).is_ok());
        config.container_options.sdk = false;
        assert!(prepare("main", &config).is_err());
        assert!(prepare("@channels", &config).is_err());
        config.launch = ProjectLaunch::Compose;
        config.compose = Some(Default::default());
        assert!(prepare("@channels", &config).is_err());
        config.compose.as_mut().unwrap().services.insert(
            "worker".into(),
            tako_core::compose::ComposeServiceConfig {
                sdk: true,
                ..Default::default()
            },
        );
        assert!(prepare("@channels", &config).is_err());
        assert!(prepare("main", &config).is_ok());
    }
}
