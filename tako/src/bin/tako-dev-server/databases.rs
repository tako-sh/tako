//! Local databases for apps registered with the dev daemon.
//!
//! The daemon serves each project's SQL databases over the same protocol as
//! `tako-server`, on one loopback port shared by every registered app. Each
//! registration (keyed by its config path) gets its own tokens, which stay
//! stable across re-registration while a binding names the same database, so
//! running workflow workers keep working after a reload.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use tako_core::DatabaseConnection;
use tako_db::{Binding, DatabaseHost, DatabaseId, Home, HostConfig};
use tokio::sync::{Mutex, OnceCell};

struct Server {
    host: DatabaseHost,
    url: String,
    registrations: Mutex<Registrations>,
}

#[derive(Default)]
struct Registrations {
    /// Served database directories and their IDs.
    databases: HashMap<PathBuf, DatabaseId>,
    /// Config path → binding → (path, token).
    scopes: HashMap<String, BTreeMap<String, (PathBuf, String)>>,
}

static SERVER: OnceCell<Server> = OnceCell::const_new();

/// Storage for a project's workflow or channel database.
pub(crate) fn runtime_database_path(project_dir: &str, name: &str) -> PathBuf {
    tako_db::local_database_path(&Path::new(project_dir).join(".tako/data/tako"), name)
}

async fn server() -> Result<&'static Server, String> {
    SERVER
        .get_or_try_init(|| async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| format!("bind local database port: {e}"))?;
            let url = format!(
                "http://{}",
                listener.local_addr().map_err(|e| e.to_string())?
            );
            let host = DatabaseHost::new(HostConfig::default());
            let serve_host = host.clone();
            tokio::spawn(async move {
                tako_db::http::serve(serve_host, listener, tako_db::http::Access::Apps).await;
            });
            let _reaper = host.spawn_reaper();
            tracing::info!(url = %url, "Serving local databases");
            Ok(Server {
                host,
                url,
                registrations: Mutex::new(Registrations::default()),
            })
        })
        .await
}

/// Serves `bindings` (binding name → database directory) for the app registered at
/// `config_path`, replacing its previous bindings, and returns the
/// connections its processes receive.
pub(crate) async fn connect(
    config_path: &str,
    bindings: &HashMap<String, String>,
) -> Result<HashMap<String, DatabaseConnection>, String> {
    if bindings.is_empty() {
        release(config_path).await;
        return Ok(HashMap::new());
    }
    for (binding, directory) in bindings {
        if !Path::new(directory).is_absolute() {
            return Err(format!(
                "database binding {binding} must name an absolute path, got {directory}"
            ));
        }
    }
    let server = server().await?;
    let mut registrations = server.registrations.lock().await;
    let previous = registrations
        .scopes
        .get(config_path)
        .cloned()
        .unwrap_or_default();

    let mut scope = BTreeMap::new();
    let mut host_bindings = Vec::new();
    for (binding, directory) in bindings {
        let path = PathBuf::from(directory);
        let id = match registrations.databases.get(&path) {
            Some(id) => id.clone(),
            None => {
                let host = server.host.clone();
                let register_path = path.clone();
                // Opening the database blocks.
                let opened =
                    tokio::task::spawn_blocking(move || host.register_local(register_path))
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|result| result.map_err(|error| error.to_string()));
                let id = match opened {
                    Ok(id) => id,
                    Err(error) => {
                        // Earlier bindings in this registration might have
                        // opened databases without publishing any credentials.
                        close_unused(server, &mut registrations).await;
                        return Err(format!("open {}: {error}", path.display()));
                    }
                };
                registrations.databases.insert(path.clone(), id.clone());
                id
            }
        };
        let token = match previous.get(binding) {
            Some((previous_path, token)) if *previous_path == path => token.clone(),
            _ => tako_db::generate_token(),
        };
        host_bindings.push(Binding {
            token_hash: tako_db::hash_token(&token),
            database: id,
            home: Home::Local,
        });
        scope.insert(binding.clone(), (path, token));
    }
    server.host.set_bindings(config_path, host_bindings);
    let connections = scope
        .iter()
        .map(|(binding, (_, token))| {
            (
                binding.clone(),
                DatabaseConnection {
                    url: server.url.clone(),
                    auth_token: token.clone(),
                },
            )
        })
        .collect();
    registrations.scopes.insert(config_path.to_owned(), scope);
    close_unused(server, &mut registrations).await;
    Ok(connections)
}

/// Revokes the bindings of the app registered at `config_path` and closes
/// databases no other app uses.
pub(crate) async fn release(config_path: &str) {
    let Some(server) = SERVER.get() else {
        return;
    };
    let mut registrations = server.registrations.lock().await;
    if registrations.scopes.remove(config_path).is_none() {
        return;
    }
    server.host.set_bindings(config_path, Vec::new());
    close_unused(server, &mut registrations).await;
}

async fn close_unused(server: &Server, registrations: &mut Registrations) {
    let used: std::collections::HashSet<&PathBuf> = registrations
        .scopes
        .values()
        .flat_map(|scope| scope.values().map(|(path, _)| path))
        .collect();
    let unused: Vec<(PathBuf, DatabaseId)> = registrations
        .databases
        .iter()
        .filter(|(path, _)| !used.contains(path))
        .map(|(path, id)| (path.clone(), id.clone()))
        .collect();
    for (path, id) in unused {
        match server.host.unregister(&id).await {
            Ok(()) => {
                registrations.databases.remove(&path);
            }
            // Still registered: keep the mapping, so binding the database again
            // reuses it and a later release retries the close.
            Err(error) => {
                tracing::warn!(path = %path.display(), "Failed to close local database: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn query(connection: &DatabaseConnection, sql: &str) -> reqwest::Response {
        let body = serde_json::json!({"baton": null, "requests": [
            {"type": "execute", "stmt": {"sql": sql}},
            {"type": "close"}
        ]});
        reqwest::Client::new()
            .post(format!("{}/v2/pipeline", connection.url))
            .bearer_auth(&connection.auth_token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn registrations_share_databases_and_keep_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let database = tako_db::local_database_path(dir.path(), "shop");
        let bindings = HashMap::from([("db".to_string(), database.display().to_string())]);

        let first = connect("/a/tako.toml", &bindings).await.unwrap();
        assert!(database.is_dir());
        let other = connect("/b/tako.toml", &bindings).await.unwrap();
        assert_ne!(first["db"].auth_token, other["db"].auth_token);
        let response = query(&first["db"], "CREATE TABLE t (x)").await;
        assert!(response.status().is_success());

        let again = connect("/a/tako.toml", &bindings).await.unwrap();
        assert_eq!(again["db"].auth_token, first["db"].auth_token);

        let invalid = tako_db::local_database_path(dir.path(), "invalid");
        std::fs::write(&invalid, b"not a directory").unwrap();
        let failed = HashMap::from([
            (
                "new".to_owned(),
                tako_db::local_database_path(dir.path(), "new")
                    .display()
                    .to_string(),
            ),
            ("invalid".to_owned(), invalid.display().to_string()),
        ]);
        assert!(connect("/a/tako.toml", &failed).await.is_err());
        assert_eq!(
            SERVER
                .get()
                .unwrap()
                .registrations
                .lock()
                .await
                .databases
                .len(),
            1
        );
        assert_eq!(query(&first["db"], "SELECT 1").await.status(), 200);

        release("/a/tako.toml").await;
        assert_eq!(query(&first["db"], "SELECT 1").await.status(), 401);
        let response = query(&other["db"], "SELECT count(*) FROM t").await;
        assert!(
            response.status().is_success(),
            "the database stays open for /b"
        );

        release("/b/tako.toml").await;
        assert!(
            SERVER
                .get()
                .unwrap()
                .registrations
                .lock()
                .await
                .databases
                .is_empty()
        );
    }

    #[tokio::test]
    async fn relative_paths_are_rejected() {
        let bindings = HashMap::from([("db".to_string(), "shop.limebase".to_string())]);
        assert!(connect("/c/tako.toml", &bindings).await.is_err());
    }
}
