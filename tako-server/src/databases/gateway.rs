//! PostgreSQL listeners and sessions belong to the proxy. The agent can
//! disappear without closing a connection or releasing the identity lock.
use super::*;
use std::io;
use tokio::task::AbortHandle;

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct Routes {
    pub(super) sockets: HashMap<String, PathBuf>,
    pub(super) sql: tako_db::SqlRoutes,
    pub(super) gateway: Option<tako_db::postgres::ha::Gateway>,
}

#[cfg(test)]
impl From<tako_db::SqlRoutes> for Routes {
    fn from(sql: tako_db::SqlRoutes) -> Self {
        Self {
            sql,
            gateway: None,
            sockets: Default::default(),
        }
    }
}

struct Socket {
    directory: PathBuf,
    task: AbortHandle,
}

impl Socket {
    /// Replace the directory entry atomically. Existing client streams
    /// continue independently of the listener task.
    fn bind(host: &DatabaseHost, app: &str, directory: &Path) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let temp = directory.join(format!("db-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        let listener = tokio::net::UnixListener::bind(&temp)?;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o666))?;
        std::fs::rename(temp, directory.join("db.sock"))?;
        let task = tokio::spawn(tako_db::http::serve_app(host.clone(), listener, app.into()));
        Ok(Self {
            directory: directory.into(),
            task: task.abort_handle(),
        })
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct Gateway {
    root: PathBuf,
    host: DatabaseHost,
    sockets: Mutex<HashMap<String, Socket>>,
    listeners: Mutex<Vec<AbortHandle>>,
    retiring: std::sync::atomic::AtomicBool,
}

impl Gateway {
    pub(crate) fn new(data: &Path) -> Self {
        Self {
            root: data.to_owned(),
            host: DatabaseHost::new(HostConfig::default()),
            sockets: Default::default(),
            listeners: Default::default(),
            retiring: Default::default(),
        }
    }

    pub(crate) fn listen(
        &self,
        native: Option<Arc<crate::native_proxy::NativeProxy>>,
    ) -> io::Result<()> {
        use tako_db::http::{Access, serve};
        let mut sockets = vec![(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), app_port()),
            Access::Apps,
        )];
        if let Some(proxy) = native {
            sockets.push((
                SocketAddr::new(IpAddr::V6(proxy.address), tako_core::DATABASE_PEER_PORT),
                Access::Peers {
                    allow: Arc::new(move |ip| proxy.is_server_address(ip)),
                },
            ));
        }
        for (address, access) in sockets {
            let listener = bind_reuseport(address)?;
            let task = tokio::spawn(serve(self.host.clone(), listener, access));
            self.listeners.lock().push(task.abort_handle());
        }
        Ok(())
    }

    pub(crate) fn publish(&self, routes: Routes) -> io::Result<()> {
        for (app, dir) in &routes.sockets {
            let data = crate::release::app_runtime_data_paths(&self.root, app);
            let project = tako_compose::production_project(&data.app);
            if dir != &crate::compose_runtime::socket_root(&self.root).join(project) {
                return Err(io::Error::other("unexpected SQL socket directory"));
            }
        }
        self.host.set_gateway(routes.gateway)?;
        self.host
            .apply_sql_routes(&self.root.join("databases"), routes.sql)?;
        let mut sockets = self.sockets.lock();
        // Continue refreshing grants for connected clients without
        // replacing the new proxy's Unix listeners during handoff.
        if self.retiring.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        sockets.retain(|app, _| routes.sockets.contains_key(app));
        for (app, dir) in routes.sockets {
            if sockets.get(&app).is_some_and(|s| {
                !s.task.is_finished() && s.directory == dir && dir.join("db.sock").exists()
            }) {
                continue;
            }
            let listener = Socket::bind(&self.host, &app, &dir)?;
            sockets.insert(app, listener);
        }
        Ok(())
    }

    /// The candidate may have published its Unix listeners before failing
    /// HTTP readiness. Its exit does not restore the old directory entries.
    pub(crate) fn reclaim(&self) {
        for (app, socket) in self.sockets.lock().iter_mut() {
            match Socket::bind(&self.host, app, &socket.directory) {
                Ok(listener) => *socket = listener,
                Err(error) => tracing::error!(%app,%error,"Failed to reclaim SQL listener"),
            }
        }
    }

    pub(crate) fn drain(&self) -> bool {
        if !self
            .retiring
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.sockets.lock().clear();
            for listener in self.listeners.lock().drain(..) {
                listener.abort();
            }
        }
        self.host.active_connections() == 0
    }

    pub(crate) fn activity(&self) -> io::Result<Vec<DatabaseId>> {
        if self.listeners.lock().iter().any(AbortHandle::is_finished)
            || self.sockets.lock().values().any(|s| s.task.is_finished())
        {
            return Err(io::Error::other("SQL listener stopped"));
        }
        Ok(self.host.sql_activity())
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        for task in self.listeners.get_mut().drain(..) {
            task.abort();
        }
    }
}

pub(super) struct Group {
    pub(super) gateway: tako_db::postgres::ha::Gateway,
    pub(super) hosts: [IpAddr; 3],
}

impl Group {
    pub(super) fn load() -> Result<Option<Self>, String> {
        #[derive(serde::Deserialize)]
        struct Node {
            hosts: [IpAddr; 3],
        }
        let path = Path::new("/etc/tako/postgres-ha/node.json");
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(None);
        }
        let node: Node = serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let gateway = tako_db::postgres::ha::Gateway::configured()
            .map_err(|e| e.to_string())?
            .ok_or("HA profile requires the SQL gateway credentials in server.env")?;
        Ok(Some(Self {
            gateway,
            hosts: node.hosts,
        }))
    }
}

/// Never publish a paused database, including from a concurrent grant retry.
/// Dropping the fence on cancellation schedules reconciliation of the live identity.
pub(super) struct SqlFence(Arc<Databases>, String);

impl Drop for SqlFence {
    fn drop(&mut self) {
        self.0.publish_ha.lock().remove(&self.1);
        self.0
            .ha_pending
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl ServerState {
    pub(super) async fn fence_sql(&self, name: &str) -> Result<Option<SqlFence>, String> {
        if self.databases.ha.read().is_none() {
            return Ok(None);
        }
        let db = self.databases.clone();
        let name = name.to_owned();
        let guard = tokio::task::spawn_blocking(move || {
            if !db.publish_ha.lock().insert(name.clone()) {
                return Err("database replacement already in progress".to_string());
            }
            Ok(SqlFence(db, name))
        })
        .await
        .map_err(|e| e.to_string())??;
        self.sync_sql_grants().await?;
        let path = self.databases.database_path(&guard.1);
        tako_db::postgres::ha::disconnect(path)
            .await
            .map_err(|e| format!("drain remote PostgreSQL sessions: {e:#}"))?;
        Ok(Some(guard))
    }

    /// Re-read the authoritative set under a single publication lock. Parallel
    /// grant changes cannot publish an older view after a newer one.
    pub(super) async fn sync_sql_grants(&self) -> Result<(), String> {
        let Some(gateway) = self.databases.ha.read().as_ref().map(|g| g.gateway.clone()) else {
            return Ok(());
        };
        let store = self.state_store.clone();
        let db = self.databases.clone();
        tokio::task::spawn_blocking(move || {
            let paused = db.publish_ha.lock();
            db.ha_pending
                .store(true, std::sync::atomic::Ordering::Release);
            let owner = db.server_id().ok_or("missing HA node ID")?;
            let mut rows = vec![];
            for (scope, grant) in store.all_database_grants().map_err(|e| e.to_string())? {
                for name in grant.databases {
                    let stored = store
                        .get_database(&name)
                        .map_err(|e| e.to_string())?
                        .ok_or("grant names a missing database")?;
                    if stored.engine != DatabaseEngine::Sql
                        || paused.contains(&name)
                        || super::backups::fenced(&db, &name)?
                    {
                        continue;
                    }
                    rows.push(tako_db::postgres::ha::Grant {
                        scope: scope.clone(),
                        database: DatabaseId::parse(&name)?,
                        path: db.database_path(&name),
                        key: grant.key.clone(),
                    });
                }
            }
            gateway
                .publish(&owner, rows)
                .map_err(|e| format!("synchronize HA grants: {e:#}"))?;
            db.ha_pending
                .store(false, std::sync::atomic::Ordering::Release);
            Ok::<_, String>(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[cfg(test)]
#[tokio::test]
async fn retiring_listeners_keep_accepted_connections_until_clients_exit() {
    use tokio::net::{TcpListener, TcpStream};
    let gateway = Gateway::new(Path::new("."));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(tako_db::http::serve(
        gateway.host.clone(),
        listener,
        tako_db::http::Access::Apps,
    ));
    gateway.listeners.lock().push(task.abort_handle());
    let client = TcpStream::connect(addr).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while gateway.host.active_connections() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!gateway.drain());
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(TcpStream::connect(addr).await.is_err());
    assert!(!gateway.drain());
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !gateway.drain() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
