use super::{STATE_SCHEMA_VERSION, SqliteStateStore, StateStoreError};

impl SqliteStateStore {
    pub fn init(&self) -> Result<(), StateStoreError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StateStoreError::Sqlite(format!("create db parent: {e}")))?;
        }

        let mut conn = self.lock_conn()?;
        let version: i32 =
            conn.query_row("PRAGMA user_version;", [], |row| row.get::<_, i64>(0))? as i32;

        if version != STATE_SCHEMA_VERSION {
            return Err(StateStoreError::UnsupportedSchemaVersion { found: version });
        }

        initialize_schema(&mut conn)
    }
}

fn initialize_schema(conn: &mut rusqlite::Connection) -> Result<(), StateStoreError> {
    let tx = conn.unchecked_transaction()?;
    ensure_schema_objects(&tx)?;
    ensure_default_rows(&tx)?;
    tx.execute_batch(&format!("PRAGMA user_version = {STATE_SCHEMA_VERSION};"))?;
    tx.commit()?;
    Ok(())
}

fn ensure_schema_objects(conn: &rusqlite::Connection) -> Result<(), StateStoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS apps (
            name TEXT NOT NULL,
            environment TEXT NOT NULL,
            version TEXT NOT NULL,
            min_instances INTEGER NOT NULL,
            max_instances INTEGER NOT NULL,
            source_ip TEXT NOT NULL DEFAULT 'auto',
            PRIMARY KEY (name, environment)
        );

        CREATE TABLE IF NOT EXISTS app_routes (
            name TEXT NOT NULL,
            environment TEXT NOT NULL,
            route TEXT NOT NULL,
            PRIMARY KEY (name, environment, route),
            FOREIGN KEY(name, environment) REFERENCES apps(name, environment) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS server_state (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            server_mode TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS upgrade_lock (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            owner TEXT NOT NULL,
            acquired_at_unix_secs INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS server_drain (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            requested INTEGER NOT NULL CHECK(requested IN (0, 1)),
            deadline_unix_ms INTEGER NOT NULL DEFAULT 0 CHECK(deadline_unix_ms >= 0)
        );

        CREATE TABLE IF NOT EXISTS app_secrets (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_compose_tokens (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_schedule_revisions (
            app TEXT PRIMARY KEY,
            revision INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_storages (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_ssl (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_release_routing (
            app TEXT NOT NULL,
            version TEXT NOT NULL,
            routing TEXT NOT NULL,
            PRIMARY KEY (app, version)
        );

        CREATE TABLE IF NOT EXISTS app_compose_scales (
            app TEXT NOT NULL,
            service TEXT NOT NULL,
            replicas INTEGER NOT NULL CHECK (replicas BETWEEN 0 AND 128),
            PRIMARY KEY (app, service)
        );

        CREATE TABLE IF NOT EXISTS app_lifecycle (
            app TEXT NOT NULL PRIMARY KEY,
            stopped INTEGER NOT NULL CHECK (stopped IN (0, 1)),
            compose_stopped TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_compose_pending (
            app TEXT NOT NULL PRIMARY KEY,
            project TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS databases (
            name TEXT NOT NULL PRIMARY KEY,
            generation TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            encrypted_data BLOB NOT NULL,
            engine TEXT NOT NULL DEFAULT 'sqlite'
        );

        CREATE TABLE IF NOT EXISTS app_databases (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS database_grants (
            app TEXT NOT NULL PRIMARY KEY,
            encrypted_data BLOB NOT NULL
        );",
    )?;
    Ok(())
}

fn ensure_default_rows(conn: &rusqlite::Connection) -> Result<(), StateStoreError> {
    conn.execute(
        "INSERT INTO server_drain (id, requested) VALUES (1, 0)
         ON CONFLICT(id) DO NOTHING;",
        [],
    )?;
    conn.execute(
        "INSERT INTO server_state (id, server_mode)
         VALUES (1, 'normal')
         ON CONFLICT(id) DO NOTHING;",
        [],
    )?;

    Ok(())
}
