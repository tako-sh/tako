//! PostgreSQL listeners and sessions belong to the proxy. The agent can
//! disappear without closing a connection or releasing the identity lock.
use super::*;
use std::io;
use tokio::task::AbortHandle;

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct Routes {
    pub(super) sockets: HashMap<String, PathBuf>,
    pub(super) sql: tako_db::SqlRoutes,
}

#[cfg(test)]
impl From<tako_db::SqlRoutes> for Routes {
    fn from(sql: tako_db::SqlRoutes) -> Self {
        Self {
            sql,
            sockets: Default::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct Sockets(Mutex<HashMap<String, AbortHandle>>);
impl Sockets {
    /// Replace the entry atomically on takeover. Containers mount the
    /// directory, so a new connection follows the new listener automatically.
    pub(super) fn listen(
        &self,
        host: &DatabaseHost,
        app: &str,
        directory: &Path,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mut sockets = self.0.lock();
        if sockets.get(app).is_some_and(|task| !task.is_finished()) {
            return Ok(());
        }
        let temp = directory.join(format!("db-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&temp);
        let listener = tokio::net::UnixListener::bind(&temp)?;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o666))?;
        std::fs::rename(temp, directory.join("db.sock"))?;
        let task = tokio::spawn(tako_db::http::serve_app(host.clone(), listener, app.into()));
        sockets.insert(app.into(), task.abort_handle());
        Ok(())
    }
}

impl Drop for Sockets {
    fn drop(&mut self) {
        for (_, task) in self.0.get_mut().drain() {
            task.abort();
        }
    }
}

pub(crate) struct Gateway {
    root: PathBuf,
    host: DatabaseHost,
    sockets: Sockets,
    listeners: Mutex<Vec<AbortHandle>>,
}

impl Gateway {
    pub(crate) fn new(data: &Path) -> Self {
        Self {
            root: data.to_owned(),
            host: DatabaseHost::new(HostConfig::default()),
            sockets: Default::default(),
            listeners: Default::default(),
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
        self.host
            .apply_sql_routes(&self.root.join("databases"), routes.sql)?;
        self.sockets.0.lock().retain(|app, task| {
            if routes.sockets.contains_key(app) {
                return true;
            }
            task.abort();
            false
        });
        for (app, dir) in routes.sockets {
            self.sockets.listen(&self.host, &app, &dir)?;
        }
        Ok(())
    }

    pub(crate) fn activity(&self) -> io::Result<Vec<DatabaseId>> {
        if self.listeners.lock().iter().any(AbortHandle::is_finished)
            || self.sockets.0.lock().values().any(AbortHandle::is_finished)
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
