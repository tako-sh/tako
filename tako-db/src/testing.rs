//! An in-process database host for tests of the code that uses it.
//!
//! [`TestServer`] serves a fresh host on a loopback port from its own
//! runtime, so blocking and async tests can both call it through the same
//! HTTP path production uses.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use limebase::{Row, params::IntoParams};
use parking_lot::Mutex;

use crate::engine::block_on;
use crate::http::{Access, serve};
use crate::{Binding, DatabaseHost, DatabaseId, Home, HostConfig, generate_token, hash_token};

pub struct TestServer {
    /// The endpoint, `http://127.0.0.1:<port>`.
    pub url: String,
    pub host: DatabaseHost,
    dir: tempfile::TempDir,
    bindings: Mutex<HashMap<String, Vec<Binding>>>,
    runtime: Option<tokio::runtime::Runtime>,
}

/// A database registered with a [`TestServer`], and the token of its
/// binding.
pub struct TestDatabase {
    pub id: DatabaseId,
    pub path: PathBuf,
    pub token: String,
}

impl TestServer {
    /// Serves an empty host with app access.
    pub fn start() -> Self {
        Self::start_with(HostConfig::default())
    }

    pub fn start_with(config: HostConfig) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test database runtime");
        let host = DatabaseHost::new(config);
        // Bound here rather than in the runtime, so a test that is itself
        // async does not block its own runtime waiting for the port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test database");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let served = host.clone();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            serve(served, listener, Access::Apps).await;
        });
        Self {
            url,
            host,
            dir: tempfile::tempdir().expect("test database directory"),
            bindings: Mutex::default(),
            runtime: Some(runtime),
        }
    }

    /// Creates a database and binds a new token to it in `scope`.
    pub fn database(&self, scope: &str) -> TestDatabase {
        let id = DatabaseId::generate();
        let path = crate::local_database_path(self.dir.path(), id.as_str());
        DatabaseHost::create_file(&path).expect("create test database");
        self.host
            .register(id.clone(), path.clone())
            .expect("register test database");
        let token = self.bind(scope, &id);
        TestDatabase { id, path, token }
    }

    /// Adds a binding with a new token for `database` in `scope`.
    pub fn bind(&self, scope: &str, database: &DatabaseId) -> String {
        let token = generate_token();
        let mut bindings = self.bindings.lock();
        let scoped = bindings.entry(scope.to_string()).or_default();
        scoped.push(Binding {
            token_hash: hash_token(&token),
            database: database.clone(),
            home: Home::Local,
        });
        self.host.set_bindings(scope, scoped.clone());
        token
    }

    /// Removes every binding of `scope`.
    pub fn revoke(&self, scope: &str) {
        self.bindings.lock().remove(scope);
        self.host.set_bindings(scope, Vec::new());
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Direct access to a host's native Limebase primary for fixture setup and
/// assertions. The handle pins the primary, so drop it before replacing the DB.
pub struct TestSql(Arc<limebase::Database>);

impl TestSql {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        crate::native_database(path.as_ref()).map(Self)
    }

    /// Hold a write transaction to test contention with the hosted endpoint.
    pub fn begin(&self) -> anyhow::Result<limebase::Transaction> {
        Ok(block_on(self.0.begin())?)
    }

    pub fn query_row(&self, sql: &str, args: impl IntoParams) -> anyhow::Result<Row> {
        block_on(async {
            let mut rows = self.0.query(sql, args).await?;
            rows.next()
                .await?
                .ok_or_else(|| anyhow::anyhow!("test query returned no rows"))
        })
    }

    pub fn query(&self, sql: &str, args: impl IntoParams) -> anyhow::Result<Vec<Row>> {
        block_on(async {
            let mut rows = self.0.query(sql, args).await?;
            let mut result = Vec::new();
            while let Some(row) = rows.next().await? {
                result.push(row);
            }
            Ok(result)
        })
    }

    pub fn execute(&self, sql: &str, args: impl IntoParams) -> anyhow::Result<()> {
        block_on(self.0.execute(sql, args))?;
        Ok(())
    }

    pub fn execute_batch(&self, sql: &str) -> anyhow::Result<()> {
        block_on(async {
            let tx = self.0.begin().await?;
            let mut parser = turso_parser::parser::Parser::new(sql.as_bytes());
            let mut start = 0;
            while parser.next_cmd()?.is_some() {
                let end = parser.offset();
                tx.execute(&sql[start..end], ()).await?;
                start = end;
            }
            tx.commit().await?;
            Ok(())
        })
    }
}
