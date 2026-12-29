//! SQL data plane shared over the private agent-to-proxy feed. Local
//! identities stay on disk. No administrator credentials are projected.
use super::*;

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
pub struct SqlRoutes {
    local: BTreeSet<DatabaseId>,
    bindings: HashMap<String, Vec<Binding>>,
    grants: HashMap<String, Grant>,
    writer: Option<SocketAddr>,
}

impl DatabaseHost {
    pub fn set_gateway(&self, config: Option<crate::postgres::ha::Gateway>) -> std::io::Result<()> {
        let mut gateway = self.inner.gateway.write();
        if config.as_ref() != gateway.as_ref().map(|g| &g.config) {
            *gateway = config
                .map(crate::postgres::ha::Reader::new)
                .transpose()
                .map_err(std::io::Error::other)?
                .map(Arc::new);
        }
        Ok(())
    }

    pub fn sql_routes(&self, writer: Option<SocketAddr>) -> SqlRoutes {
        SqlRoutes {
            local: self
                .inner
                .databases
                .read()
                .iter()
                .filter(|(_, db)| crate::postgres::is_postgres(&db.path) && db.serving())
                .map(|(id, _)| id.clone())
                .collect(),
            bindings: self
                .inner
                .bindings
                .read()
                .iter()
                .filter(|(scope, _)| !runtime_scope(scope))
                .map(|(s, b)| (s.clone(), b.clone()))
                .collect(),
            grants: self.inner.remote_grants.read().clone(),
            writer,
        }
    }

    /// A pause removes the registration. Open sessions then fail their
    /// regular authorization check and release the shared file lock before
    /// the agent can replace the identity. A refresh never waits on a swap.
    pub fn apply_sql_routes(&self, root: &Path, routes: SqlRoutes) -> std::io::Result<()> {
        if routes
            .writer
            .is_some_and(|a| !a.ip().is_loopback() || a.port() == 0)
        {
            return Err(std::io::Error::other("invalid PostgreSQL endpoint"));
        }
        let mut tokens = HashMap::new();
        for (scope, bindings) in routes.bindings {
            for binding in bindings {
                if tokens
                    .insert(
                        binding.token_hash,
                        ScopedBinding {
                            scope: scope.clone(),
                            binding,
                        },
                    )
                    .is_some()
                {
                    return Err(std::io::Error::other("duplicate SQL binding"));
                }
            }
        }
        *self.inner.by_token.write() = tokens;
        *self.inner.remote_grants.write() = routes.grants;
        *self.inner.writer.write() = routes.writer;
        let mut databases = self.inner.databases.write();
        databases.retain(|id, db| {
            if routes.local.contains(id) {
                return true;
            }
            db.state.lock().closed = true;
            false
        });
        for id in routes.local {
            if databases.contains_key(&id) {
                continue;
            }
            let path = root.join(id.as_str()).join("database.pg");
            let lock = open_lock(&path)?;
            lock.try_lock_shared()?;
            databases.insert(id.clone(), self.open_registration(id, path, lock, 0));
        }
        Ok(())
    }

    /// Report open sessions as potentially dirty, including transactions
    /// which started before the most recent backup.
    pub fn sql_activity(&self) -> Vec<DatabaseId> {
        self.inner
            .databases
            .read()
            .iter()
            .filter(|(_, db)| {
                db.changed.swap(false, Ordering::AcqRel) || db.state.lock().active != 0
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}
