//! Application databases are PostgreSQL databases with a private, unprivileged
//! login each. Directories contain service metadata, never a second SQL copy.
mod cluster;
pub mod ha;
mod system;
pub(crate) mod wire;

use crate::{AdminQuery, Migration, MigrationReport, Value, engine::block_on, migrate::order};
use anyhow::{Context, Result, ensure};
use cluster::{Cluster, write_private};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};
use tokio_postgres::{Client, SimpleQueryMessage, types::Type};

pub use cluster::{IMAGE, reconcile};
const INFO: &str = "postgres.json";

/// Only the loopback endpoint is needed to relay application sessions.
pub fn external_writer() -> Result<Option<std::net::SocketAddr>> {
    if std::env::var_os("TAKO_POSTGRES_URL").is_none() {
        return Ok(None);
    }
    Ok(Some(Cluster::load(Path::new(""), false)?.address))
}

pub fn local_path(directory: &Path, name: &str) -> PathBuf {
    directory.join(format!("{name}.pg"))
}
pub fn is_postgres(path: &Path) -> bool {
    path.extension().is_some_and(|s| s == "pg")
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server in TAKO_POSTGRES_URL"]
async fn truncated_returning_observes_commit_errors() -> Result<()> {
    ensure!(external_writer()?.is_some(), "requires TAKO_POSTGRES_URL");
    let db = Database::provision(Arc::new(Cluster::load(Path::new(""), false)?)).await?;
    db.client()
        .await?
        .batch_execute("CREATE TABLE items (i int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
        .await?;
    let good = db
        .query(
            "INSERT INTO items SELECT generate_series(1,1001) RETURNING i",
            1000,
            1 << 20,
        )
        .await?;
    let late = db
        .query(
            "INSERT INTO items SELECT generate_series(1002,2002) UNION ALL SELECT 1002 RETURNING i",
            1000,
            1 << 20,
        )
        .await;
    let count: i64 = db
        .client()
        .await?
        .query_one("SELECT count(*) FROM items", &[])
        .await?
        .get(0);
    db.remove().await?;
    assert!(good.truncated);
    assert_eq!(good.rows.len(), 1000);
    assert_eq!(count, 1001);
    assert!(late.is_err());
    Ok(())
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Identity {
    id: String,
    password: String,
}
impl Identity {
    fn name(&self) -> String {
        format!("tako_{}", self.id)
    }
    fn read(path: &Path) -> Result<Self> {
        let id: Self = serde_json::from_slice(
            &fs::read(path.join(INFO)).context("missing PostgreSQL identity")?,
        )?;
        ensure!(
            id.id.len() == 32
                && id.id.bytes().all(|b| b.is_ascii_hexdigit())
                && id.password.len() == 64
                && id.password.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid PostgreSQL identity"
        );
        Ok(id)
    }
}

pub(crate) struct Database {
    cluster: Arc<Cluster>,
    identity: Identity,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let identity = Identity::read(path)?;
        let cluster = Arc::new(Cluster::load(&Cluster::root(path)?, false)?);
        Ok(Self { identity, cluster })
    }
    async fn client(&self) -> Result<Client> {
        let name = self.identity.name();
        self.cluster
            .connect(&name, &self.identity.password, &name)
            .await
    }

    async fn provision(cluster: Arc<Cluster>) -> Result<Self> {
        let identity = Identity {
            id: crate::generate_token()[..32].into(),
            password: crate::generate_token(),
        };
        let name = identity.name();
        let admin = cluster.admin().await?;
        // Both interpolated fields are fresh hex from the OS, never user input.
        admin.batch_execute(&format!(
            "CREATE ROLE {name} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD '{}'",
            identity.password
        )).await?;
        if let Err(e) = admin
            .batch_execute(&format!(
                "CREATE DATABASE {name} OWNER {name} TEMPLATE template0 ENCODING 'UTF8'"
            ))
            .await
        {
            let _ = admin.batch_execute(&format!("DROP ROLE {name}")).await;
            return Err(e.into());
        }
        let result = async {
            admin
                .batch_execute(&format!(
                    "REVOKE ALL ON DATABASE {name} FROM PUBLIC;
                 GRANT CONNECT, TEMPORARY ON DATABASE {name} TO {name}"
                ))
                .await?;
            let owner = cluster
                .connect(&cluster.user, &cluster.password, &name)
                .await?;
            owner
                .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
                .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let db = Self { identity, cluster };
        if let Err(e) = result {
            let _ = db.remove().await;
            return Err(e);
        }
        Ok(db)
    }

    async fn remove(&self) -> Result<()> {
        let name = self.identity.name();
        let admin = self.cluster.admin().await?;
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .await?;
        admin
            .batch_execute(&format!("DROP ROLE IF EXISTS {name}"))
            .await?;
        Ok(())
    }

    pub async fn size(&self) -> Result<u64> {
        let bytes: i64 = self
            .client()
            .await?
            .query_one("SELECT pg_database_size(current_database())", &[])
            .await?
            .get(0);
        Ok(bytes as u64)
    }

    pub async fn query(&self, sql: &str, max: usize, limit: usize) -> Result<AdminQuery> {
        let client = self.client().await?;
        client
            .batch_execute("SET statement_timeout='30s'; SET lock_timeout='5s'")
            .await?;
        // Extended Parse enforces a single statement and provides result types.
        let prepared = client.prepare(sql).await?;
        ensure!(
            prepared.params().is_empty(),
            "bind parameters are not supported by tako db query"
        );
        let columns: Vec<String> = prepared
            .columns()
            .iter()
            .map(|c| c.name().to_owned())
            .collect();
        let mut remaining = limit
            .checked_sub(serde_json::to_vec(&columns)?.len())
            .context("query exceeds the response limit")?;
        let mut result = AdminQuery {
            columns,
            rows: vec![],
            affected_row_count: 0,
            truncated: false,
        };
        let stream = client.simple_query_raw(sql).await?;
        tokio::pin!(stream);
        while let Some(event) = stream.try_next().await? {
            match event {
                SimpleQueryMessage::Row(row) => {
                    if result.rows.len() >= max {
                        // PostgreSQL can still reject the transaction after RETURNING.
                        result.truncated = true;
                        continue;
                    }
                    remaining = remaining
                        .checked_sub(result.columns.len().saturating_mul(8) + 2)
                        .context("query exceeds the response limit")?;
                    let mut values = Vec::new();
                    for (i, col) in prepared.columns().iter().enumerate() {
                        let Some(text) = row.get(i) else {
                            values.push(Value::Null);
                            continue;
                        };
                        remaining = remaining
                            .checked_sub(text.len().saturating_mul(6))
                            .context("query exceeds the response limit")?;
                        values.push(match *col.type_() {
                            Type::INT2 | Type::INT4 | Type::INT8 => Value::Integer(text.parse()?),
                            Type::FLOAT4 | Type::FLOAT8
                                if text.parse::<f64>().is_ok_and(f64::is_finite) =>
                            {
                                Value::Float(text.parse()?)
                            }
                            Type::BYTEA if text.starts_with("\\x") => {
                                Value::Blob(hex::decode(&text[2..])?)
                            }
                            _ => Value::Text(text.to_owned()),
                        });
                    }
                    result.rows.push(values);
                }
                SimpleQueryMessage::CommandComplete(count) if result.columns.is_empty() => {
                    result.affected_row_count = count
                }
                _ => {}
            }
        }
        Ok(result)
    }

    pub async fn migrate(
        &self,
        app: &str,
        files: &[Migration],
        dry: bool,
    ) -> Result<MigrationReport> {
        ensure!(
            !app.is_empty() && app.len() <= 128,
            "migrations must name the project"
        );
        let files = order(files).map_err(anyhow::Error::msg)?;
        let mut client = self.client().await?;
        client
            .batch_execute(
                "SET lock_timeout='15s'; SET statement_timeout='5min'; SET search_path=public",
            )
            .await?;
        // Session lock serializes different releases even across multiple hosts.
        client
            .query_one("SELECT pg_advisory_lock(1952541551)", &[])
            .await?;
        let mut report = MigrationReport::default();
        let mut applied = std::collections::BTreeMap::<String, String>::new();
        if client
            .query_one(
                "SELECT to_regclass('public._tako_migrations') IS NOT NULL",
                &[],
            )
            .await?
            .get::<_, bool>(0)
        {
            for row in client
                .query(
                    "SELECT name, sha256 FROM public._tako_migrations WHERE app=$1",
                    &[&app],
                )
                .await?
            {
                applied.insert(row.try_get(0)?, row.try_get(1)?);
            }
        }
        for (name, sum) in &applied {
            match files.iter().find(|(_, file)| file.name == *name) {
                Some((_, file)) => ensure!(
                    digest(&file.sql) == *sum,
                    "Migration `{name}` changed after it was applied. Create a new migration."
                ),
                None => report.warnings.push(format!(
                    "Migration `{name}` was applied to this database but no longer exists."
                )),
            }
        }
        // SPI executes a file atomically. Embedded COMMIT/ROLLBACK cannot
        // detach application DDL from the migration ledger.
        if !dry && !files.is_empty() {
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS public._tako_migrations (
                    app text NOT NULL,
                    name text NOT NULL,
                    sha256 text NOT NULL,
                    applied_at timestamptz NOT NULL DEFAULT now(),
                    PRIMARY KEY (app, name)
                );
                CREATE FUNCTION pg_temp.apply_file(body text) RETURNS void
                LANGUAGE plpgsql AS $$ BEGIN EXECUTE body; END $$",
                )
                .await?;
        }
        let latest = applied
            .keys()
            .filter_map(|n| crate::migrate::migration_number(n))
            .max();
        for (number, file) in files {
            if applied.contains_key(&file.name) {
                continue;
            }
            if latest.is_some_and(|n| number < n) {
                report.warnings.push(format!(
                    "Migration `{}` is numbered before migrations already applied.",
                    file.name
                ));
            }
            if dry {
                report.pending.push(file.name.clone());
                continue;
            }
            let tx = client.transaction().await?;
            tx.query_one("SELECT pg_temp.apply_file($1)", &[&file.sql])
                .await
                .with_context(|| format!("Migration {}", file.name))?;
            tx.execute(
                "INSERT INTO public._tako_migrations(app,name,sha256) VALUES ($1,$2,$3)",
                &[&app, &file.name, &digest(&file.sql)],
            )
            .await?;
            tx.commit().await?;
            report.applied.push(file.name.clone());
        }
        Ok(report)
    }

    fn transfer(&self, restore: bool, file: fs::File) -> Result<()> {
        let (tool, flags) = if restore {
            (
                "pg_restore",
                [
                    "--exit-on-error",
                    "--single-transaction",
                    "--no-owner",
                    "--no-privileges",
                ],
            )
        } else {
            (
                "pg_dump",
                [
                    "--format=custom",
                    "--no-owner",
                    "--no-privileges",
                    "--exclude-extension=pg_stat_statements",
                ],
            )
        };
        if let Some((runtime, instance)) = &self.cluster.container
            && runtime == "tako-oci"
        {
            return block_on(system::transfer(
                instance,
                &self.identity,
                restore,
                file,
                &flags,
            ));
        }
        let mut cmd = if let Some((runtime, container)) = &self.cluster.container {
            let mut cmd = Command::new(runtime);
            cmd.args([
                "exec",
                "-i",
                "-e",
                "PGPASSWORD",
                container,
                tool,
                "-h",
                "127.0.0.1",
            ]);
            cmd
        } else {
            let mut cmd = Command::new(tool);
            // libpq reads a number of PG* variables, including PGHOSTADDR
            // which overrides the explicit host. The local endpoint is fixed.
            for (key, _) in std::env::vars_os() {
                if key.as_encoded_bytes().starts_with(b"PG") {
                    cmd.env_remove(key);
                }
            }
            cmd.arg("-h")
                .arg(self.cluster.address.ip().to_string())
                .arg("-p")
                .arg(self.cluster.address.port().to_string());
            cmd
        };
        let name = self.identity.name();
        cmd.env("PGPASSWORD", &self.identity.password)
            .args(["-w", "-U", &name, "-d", &name]);
        cmd.args(flags);
        if restore {
            cmd.stdin(file).stdout(Stdio::null());
        } else {
            cmd.stdin(Stdio::null()).stdout(file);
        }
        ensure!(cmd.status()?.success(), "{tool} failed");
        Ok(())
    }
    pub fn export(&self, dest: &Path) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)?;
        self.transfer(false, file.try_clone()?)?;
        file.sync_all()?;
        Ok(())
    }
    fn import(&self, path: &Path) -> Result<()> {
        self.transfer(true, fs::File::open(path)?)
            .context("expected a PostgreSQL custom format dump")
    }
}

fn digest(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.as_bytes()))
}
fn message(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// Verify the actual application login and writer. A running router with
/// a valid configuration can still have no writable backend.
pub async fn probe_writer(path: PathBuf) -> Result<()> {
    let db = tokio::task::spawn_blocking(move || Database::open(&path)).await??;
    let client = db.client().await?;
    let row = client
        .query_one(
            "SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only') = 'off'",
            &[],
        )
        .await?;
    ensure!(row.try_get::<_, bool>(0)?, "PostgreSQL writer unavailable");
    if db.cluster.container.is_none() {
        let admin = db.cluster.admin().await?;
        let row = admin.query_one("SELECT current_setting('synchronous_standby_names') = '' OR EXISTS (SELECT 1 FROM pg_stat_replication WHERE state = 'streaming' AND sync_state IN ('sync','quorum'))", &[]).await?;
        ensure!(row.try_get::<_, bool>(0)?, "no synchronous standby");
    }
    Ok(())
}

pub fn create(path: &Path) -> Result<(), String> {
    (|| -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let root = Cluster::root(path)?;
        let cluster = Arc::new(Cluster::load(&root, true)?);
        fs::DirBuilder::new().mode(0o700).create(path)?;
        let result = block_on(async {
            let db = Database::provision(cluster).await?;
            if let Err(e) = write_private(&path.join(INFO), &db.identity) {
                let _ = db.remove().await;
                return Err(e);
            }
            Ok(())
        });
        if result.is_err() {
            let _ = fs::remove_dir(path);
        }
        result
    })()
    .map_err(message)
}

pub fn delete(path: &Path) -> Result<(), String> {
    let db = Database::open(path).map_err(message)?;
    block_on(db.remove()).map_err(message)
}

pub fn replace(
    path: &Path,
    import: Option<&Path>,
    app: Option<&str>,
    files: &[Migration],
) -> Result<MigrationReport, String> {
    (|| -> Result<_> {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join("replace.lock"))?;
        lock.try_lock()
            .context("another database replacement is in progress")?;
        let current = Database::open(path)?;
        let staged = block_on(Database::provision(current.cluster.clone()))?;
        let install = (|| -> Result<_> {
            if let Some(source) = import {
                staged.import(source)?;
            }
            let report = if let Some(app) = app {
                block_on(staged.migrate(app, files, false))?
            } else {
                MigrationReport::default()
            };
            let mut file = tempfile::NamedTempFile::new_in(path)?;
            serde_json::to_writer(&mut file, &staged.identity)?;
            file.as_file().sync_all()?;
            file.persist(path.join(INFO))?;
            Ok(report)
        })();
        if install.is_err() {
            let _ = block_on(staged.remove());
            return install;
        }
        fs::File::open(path)?.sync_all()?;
        if let Err(e) = block_on(current.remove()) {
            tracing::warn!(error = %e, "failed to retire old PostgreSQL database");
        }
        install
    })()
    .map_err(message)
}

pub(crate) fn migrate(
    path: &Path,
    owner: &str,
    files: &[Migration],
    dry: bool,
) -> Result<MigrationReport, String> {
    let db = Database::open(path).map_err(message)?;
    block_on(db.migrate(owner, files, dry)).map_err(message)
}

/// Snapshot while the caller holds the management lock, including during
/// a safety backup with new application connections paused.
pub fn dump(path: &Path, dest: &Path) -> Result<(), String> {
    Database::open(path)
        .and_then(|db| db.export(dest))
        .map_err(message)
}

/// Install both the restored login and optional runtime state with a single
/// directory exchange. The server holds the exclusive database pause.
pub fn restore(path: &Path, source: &Path, stage: &Path) -> Result<(), String> {
    (|| -> Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let current = Database::open(path)?;
        let staged = block_on(Database::provision(current.cluster.clone()))?;
        let install = (|| -> Result<()> {
            staged.import(source)?;
            write_private(&stage.join(INFO), &staged.identity)?;
            renameat_with(CWD, stage, CWD, path, RenameFlags::EXCHANGE)?;
            Ok(())
        })();
        if let Err(error) = install {
            let _ = block_on(staged.remove());
            return Err(error);
        }
        fs::File::open(path.parent().context("database parent")?)?.sync_all()?;
        fs::File::open(stage.parent().context("restore parent")?)?.sync_all()?;
        if let Err(error) = block_on(current.remove()) {
            tracing::warn!(%error, "could not retire displaced database");
        }
        Ok(())
    })()
    .map_err(message)
}
