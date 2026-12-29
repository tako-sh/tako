//! Dev KV bindings. Each registration has independent, revocable tokens.
//! A project's namespace identities are shared with one-off CLI processes.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tako_cli::local::{KvBindings, scope};
use tako_core::{KvConnection, KvRequest, Response};
use tako_kv::{HostConfig, KvHost};

static HOST: LazyLock<KvHost> = LazyLock::new(|| KvHost::new(HostConfig::default()));
static SCOPES: LazyLock<Mutex<HashMap<String, KvBindings>>> = LazyLock::new(Mutex::default);

pub(crate) fn call(config_path: &str, token: &str, request: KvRequest) -> Response {
    match HOST.call(&scope(config_path), token, request) {
        Ok(value) => Response::ok(value),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn prepare(
    config_path: &str,
    bindings: HashMap<String, String>,
) -> Result<Option<KvBindings>, String> {
    if bindings.is_empty() {
        return Ok(None);
    }
    HOST.attach_broker(tako_cli::local::broker()?, "development".into());
    let previous = SCOPES
        .lock()
        .unwrap()
        .get(config_path)
        .cloned()
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        previous
            .prepare(
                &HOST,
                bindings.into_iter().map(|(name, path)| (name, path.into())),
            )
            .map(Some)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Called under the registration lock, after all fallible preparation.
pub(crate) fn install(
    config_path: &str,
    prepared: Option<KvBindings>,
) -> HashMap<String, KvConnection> {
    let mut scopes = SCOPES.lock().unwrap();
    let Some(bindings) = prepared else {
        if scopes.remove(config_path).is_some() {
            HOST.set_bindings(&scope(config_path), vec![]);
        }
        return HashMap::new();
    };
    let connections = bindings.install(&HOST, &scope(config_path));
    scopes.insert(config_path.to_owned(), bindings);
    connections
}

pub(crate) fn release(config_path: &str) {
    install(config_path, None);
}

#[cfg(test)]
async fn connect(
    config_path: &str,
    paths: &HashMap<String, String>,
) -> Result<HashMap<String, KvConnection>, String> {
    Ok(install(
        config_path,
        prepare(config_path, paths.clone()).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `request` as the app registered at `config_path`.
    async fn send(config_path: &str, connection: &KvConnection, request: KvRequest) -> Response {
        let (config_path, token) = (config_path.to_owned(), connection.token.clone());
        tokio::task::spawn_blocking(move || call(&config_path, &token, request))
            .await
            .unwrap()
    }

    fn put(key: &str) -> KvRequest {
        KvRequest::Put {
            key: key.into(),
            json: r#""v""#.into(),
            ttl_ms: None,
        }
    }

    fn get(key: &str) -> KvRequest {
        KvRequest::Get { key: key.into() }
    }

    #[tokio::test]
    async fn registrations_share_namespaces_and_keep_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kv").join("sessions").display().to_string();
        let bindings = HashMap::from([("auth".to_string(), file.clone())]);

        let first = connect("/a/tako.toml", &bindings).await.unwrap();
        let other = connect("/b/tako.toml", &bindings).await.unwrap();
        assert_ne!(first["auth"].token, other["auth"].token);
        assert!(matches!(
            send("/a/tako.toml", &first["auth"], put("k")).await,
            Response::Ok { .. }
        ));
        // A registration cannot use another's token.
        assert!(
            send("/b/tako.toml", &first["auth"], get("k"))
                .await
                .error_message()
                .is_some()
        );

        let again = connect("/a/tako.toml", &bindings).await.unwrap();
        assert_eq!(again["auth"].token, first["auth"].token);

        release("/a/tako.toml");
        assert!(
            send("/a/tako.toml", &first["auth"], get("k"))
                .await
                .error_message()
                .is_some()
        );
        assert!(
            matches!(
                send("/b/tako.toml", &other["auth"], get("k")).await,
                Response::Ok { data } if data == r#""v""#
            ),
            "the namespace stays bound for /b"
        );
        release("/b/tako.toml");
    }

    #[tokio::test]
    async fn failed_registrations_preserve_the_running_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let (kept, opened) = (path("kept"), path("opened"));
        // A file's directory cannot be created under a regular file.
        std::fs::write(dir.path().join("plain"), "").unwrap();
        let broken = path("plain/broken");
        let before = HashMap::from([("a".to_string(), kept.clone())]);
        let first = connect("/d/tako.toml", &before).await.unwrap();

        let after = HashMap::from([
            ("a".to_string(), kept.clone()),
            ("b".to_string(), opened.clone()),
            ("c".to_string(), broken),
        ]);
        assert!(connect("/d/tako.toml", &after).await.is_err());
        assert!(
            matches!(
                send("/d/tako.toml", &first["a"], put("k")).await,
                Response::Ok { .. }
            ),
            "the previous binding still works"
        );
        release("/d/tako.toml");
    }

    #[tokio::test]
    async fn config_paths_with_a_hash_reach_their_stores() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hash").display().to_string();
        let bindings = HashMap::from([("auth".to_string(), file.clone())]);
        let config = "/c#-tools/tako.toml";
        let connected = connect(config, &bindings).await.unwrap();
        assert!(matches!(
            send(config, &connected["auth"], put("k")).await,
            Response::Ok { .. }
        ));
        release(config);
    }

    #[tokio::test]
    async fn prepare_only_rotates_tokens_on_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let (old, new) = (path("old"), path("new"));
        let config = "/r/tako.toml";
        let before = connect(config, &HashMap::from([("auth".to_string(), old.clone())]))
            .await
            .unwrap();
        // Preparation is side-effect free for the running app. A later SQL
        // failure can discard it without re-opening the old namespaces.
        let pending = prepare(config, HashMap::from([("auth".to_string(), new.clone())]))
            .await
            .unwrap();
        assert!(matches!(
            send(config, &before["auth"], put("k")).await,
            Response::Ok { .. }
        ));
        let after = install(config, pending);
        assert_ne!(after["auth"].token, before["auth"].token);
        assert!(
            send(config, &before["auth"], get("k"))
                .await
                .error_message()
                .is_some()
        );
        assert!(
            matches!(send(config,&after["auth"],get("k")).await,Response::Ok{data} if data.is_null())
        );
        release(config);
    }

    #[tokio::test]
    async fn relative_paths_are_rejected() {
        let bindings = HashMap::from([("auth".to_string(), "sessions".to_string())]);
        assert!(connect("/c/tako.toml", &bindings).await.is_err());
    }
}
