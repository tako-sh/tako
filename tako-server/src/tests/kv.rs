//! KV stores hosted on one server: created and deleted like databases,
//! bound alongside them, served to apps through the internal socket, and to
//! other servers' apps through the peer port.

use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use tako_core::{DatabaseBinding, DatabaseEngine, DatabaseRestoreTarget, KvRequest};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const GENERATION: &str = "0123456789abcdef0123456789abcdef";

fn state(temp: &TempDir) -> Arc<ServerState> {
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    Arc::new(
        ServerState::new(
            temp.path().to_path_buf(),
            cert_manager,
            None,
            empty_challenge_tokens(),
        )
        .unwrap(),
    )
}

async fn ok(state: &ServerState, command: Command) -> Value {
    match state.handle_command(command).await {
        Response::Ok { data } => data,
        Response::Error { message, .. } => panic!("expected an ok response, got: {message}"),
    }
}

async fn error(state: &ServerState, command: Command) -> String {
    match state.handle_command(command).await {
        Response::Error { message, .. } => message,
        _ => panic!("expected an error response"),
    }
}

async fn create(state: &ServerState, name: &str, engine: DatabaseEngine) {
    ok(
        state,
        Command::CreateDatabase {
            name: name.into(),
            engine,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode([7u8; 32]),
            backup: None,
            recovery: false,
        },
    )
    .await;
}

async fn query(state: &ServerState, name: &str, request: KvRequest) -> Response {
    state
        .handle_command(Command::QueryKv {
            name: name.into(),
            request,
        })
        .await
}

async fn get(state: &ServerState, name: &str, key: &str) -> Value {
    match query(state, name, KvRequest::Get { key: key.into() }).await {
        Response::Ok { data } => data,
        Response::Error { message, .. } => panic!("expected a value, got: {message}"),
    }
}

async fn put(state: &ServerState, name: &str, key: &str, json: &str, ttl_ms: Option<u64>) {
    let request = KvRequest::Put {
        key: key.into(),
        json: json.into(),
        ttl_ms,
    };
    match query(state, name, request).await {
        Response::Ok { .. } => {}
        Response::Error { message, .. } => panic!("expected the put to succeed, got: {message}"),
    }
}

fn binding(name: &str, engine: DatabaseEngine) -> DatabaseBinding {
    DatabaseBinding {
        name: name.into(),
        server: String::new(),
        peer_key: None,
        engine,
    }
}

/// Serves the state's KV host to loopback peers on a port of the test's own.
async fn listen_peers(state: &ServerState) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(tako_kv::serve_peers(
        state.databases.kv.clone(),
        listener,
        Arc::new(|ip: std::net::IpAddr| ip.is_loopback()),
    ));
    address
}

/// Sends one forwarded request as another server would and returns the
/// reply line as sent.
async fn forward(address: std::net::SocketAddr, request: Value) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut line = serde_json::to_vec(&request).unwrap();
    line.push(b'\n');
    stream.write_all(&line).await.unwrap();
    let mut reply = String::new();
    tokio::io::BufReader::new(stream)
        .read_line(&mut reply)
        .await
        .unwrap();
    reply.trim_end().to_owned()
}

/// An app's call through the internal socket.
async fn call(
    state: &ServerState,
    app: &str,
    token: &str,
    request: KvRequest,
) -> Result<Value, tako_kv::KvError> {
    let kv = state.databases.kv.clone();
    let (app, token) = (app.to_owned(), token.to_owned());
    tokio::task::spawn_blocking(move || kv.call(&app, &token, request))
        .await
        .unwrap()
}

#[tokio::test]
async fn kv_stores_are_created_queried_and_deleted() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, "sessions", DatabaseEngine::Kv).await;
    assert!(
        state
            .databases
            .kv_path("sessions")
            .join("data/main.db")
            .is_file()
    );
    assert!(state.databases.kv_path("sessions").join("key").is_file());
    assert!(!state.databases.database_path("sessions").exists());

    put(&state, "sessions", "challenge:1", r#""abc""#, Some(60_000)).await;
    assert_eq!(
        get(&state, "sessions", "challenge:1").await,
        json!(r#""abc""#)
    );
    assert_eq!(get(&state, "sessions", "missing").await, Value::Null);
    let invalid = query(
        &state,
        "sessions",
        KvRequest::Put {
            key: "k".into(),
            json: "not json".into(),
            ttl_ms: None,
        },
    )
    .await;
    assert_eq!(
        invalid.error_code(),
        Some(tako_core::ErrorCode::InvalidRequest)
    );
    query(
        &state,
        "sessions",
        KvRequest::Delete {
            key: "challenge:1".into(),
        },
    )
    .await;
    assert_eq!(get(&state, "sessions", "challenge:1").await, Value::Null);

    let status = ok(
        &state,
        Command::DatabaseStatus {
            name: Some("sessions".into()),
        },
    )
    .await;
    let info = &status["databases"][0];
    assert_eq!(info["engine"], "kv");
    assert!(info["size_bytes"].as_u64().unwrap() > 0);
    assert!(info["backup"].is_null());

    // Only SQL databases support queries and migrations.
    assert!(
        error(
            &state,
            Command::QueryDatabase {
                name: "sessions".into(),
                sql: "SELECT 1".into(),
            },
        )
        .await
        .contains("is a KV store")
    );
    create(&state, "main", DatabaseEngine::Sql).await;
    assert!(
        query(&state, "main", KvRequest::Get { key: "k".into() })
            .await
            .error_message()
            .unwrap()
            .contains("SQL database")
    );
    // Names are unique across engines.
    let duplicate = error(
        &state,
        Command::CreateDatabase {
            name: "main".into(),
            engine: DatabaseEngine::Kv,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode([7u8; 32]),
            backup: None,
            recovery: false,
        },
    )
    .await;
    assert!(duplicate.contains("already exists"));

    ok(
        &state,
        Command::DeleteDatabase {
            name: "sessions".into(),
            generation: None,
            keep_snapshots: false,
        },
    )
    .await;
    assert!(!state.databases.database_dir("sessions").exists());
    assert!(
        !state
            .databases
            .kv
            .is_registered(&tako_kv::StoreId::parse("sessions").unwrap())
    );
    assert!(
        query(&state, "sessions", KvRequest::Get { key: "k".into() })
            .await
            .error_message()
            .is_some()
    );
}

fn backup(bucket: &str) -> tako_core::StorageBinding {
    tako_core::StorageBinding {
        provider: tako_core::StorageProvider::S3,
        resource: None,
        bucket: Some(bucket.into()),
        endpoint: Some("https://s3.example.test".into()),
        region: Some("auto".into()),
        access_key_id: Some("k".into()),
        secret_access_key: Some("s".into()),
        force_path_style: true,
        public_base_url: None,
        path: None,
        signing_key: None,
    }
}

#[tokio::test]
async fn kv_stores_are_snapshotted_restored_exported_and_imported() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    ok(
        &state,
        Command::CreateDatabase {
            name: "sessions".into(),
            engine: DatabaseEngine::Kv,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode([7u8; 32]),
            backup: Some(backup("kv-snapshots")),
            recovery: false,
        },
    )
    .await;
    let release = |reason| Command::SnapshotDatabase {
        name: "sessions".into(),
        reason,
        app: None,
    };
    // A new, empty store has nothing to snapshot before a release.
    let skipped = ok(&state, release(tako_core::SnapshotReason::Release)).await;
    assert!(skipped["skipped"].is_string(), "{skipped}");

    put(&state, "sessions", "kept", r#""first""#, None).await;
    put(&state, "sessions", "short", "1", Some(1)).await;
    let first = ok(&state, release(tako_core::SnapshotReason::Release)).await;
    let first = first["snapshot"]["id"].as_str().unwrap().to_owned();
    // Unchanged since, so the next release snapshot is skipped.
    let again = ok(&state, release(tako_core::SnapshotReason::Release)).await;
    assert!(again["skipped"].is_string(), "{again}");

    let store = crate::databases::backups::test_store("kv-snapshots").unwrap();
    let objects: Vec<_> = {
        use futures_util::TryStreamExt;
        store.list(None).try_collect().await.unwrap()
    };
    assert!(
        objects
            .iter()
            .any(|meta| meta.location.as_ref().ends_with("/latest.json"))
    );
    assert!(
        objects
            .iter()
            .any(|meta| meta.location.as_ref().contains("/native/"))
    );

    put(&state, "sessions", "kept", r#""second""#, None).await;
    put(&state, "sessions", "added", "2", None).await;
    let restored = ok(
        &state,
        Command::RestoreDatabase {
            name: "sessions".into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(restored["warnings"], json!([]), "{restored}");
    assert_eq!(get(&state, "sessions", "kept").await, json!(r#""first""#));
    assert_eq!(get(&state, "sessions", "added").await, Value::Null);
    assert_eq!(
        restored["restored"]["transaction"],
        first.parse::<u64>().unwrap()
    );
    // The previous contents stay on this server. The confirmed backup
    // remains the latest, even if the operator needs to restore it again.
    let listed = ok(
        &state,
        Command::ListDatabaseSnapshots {
            name: "sessions".into(),
        },
    )
    .await;
    let snapshots = listed["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["id"], first);
    assert_eq!(snapshots[0]["reason"], "release");
    let previous = state.databases.database_dir("sessions").join("previous");
    assert!(previous.join("key").is_file());
    assert!(previous.join("data/main.db").is_file());
    ok(
        &state,
        Command::RestoreDatabase {
            name: "sessions".into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(get(&state, "sessions", "added").await, Value::Null);

    // Export and import through the transfer commands.
    let export = ok(
        &state,
        Command::BeginDatabaseExport {
            name: "sessions".into(),
        },
    )
    .await;
    let export_id = export["export_id"].as_str().unwrap().to_owned();
    let size = export["size_bytes"].as_u64().unwrap();
    let mut file = Vec::new();
    while (file.len() as u64) < size {
        let chunk = ok(
            &state,
            Command::DatabaseExportChunk {
                name: "sessions".into(),
                export_id: export_id.clone(),
                offset: file.len() as u64,
            },
        )
        .await;
        file.extend(
            BASE64
                .decode(chunk["data_base64"].as_str().unwrap())
                .unwrap(),
        );
    }
    ok(
        &state,
        Command::FinishDatabaseExport {
            name: "sessions".into(),
            export_id,
        },
    )
    .await;
    let exported = temp.path().join("exported.redb");
    std::fs::write(&exported, &file).unwrap();
    let reader = tako_kv::export::Reader::open(&exported).unwrap();
    reader.check().unwrap();
    // `short` expired; only `kept` is exported.
    assert_eq!(reader.keys(), 1);
    drop(reader);

    put(&state, "sessions", "kept", r#""third""#, None).await;
    let import = |data: Vec<u8>| {
        let state = &state;
        async move {
            use sha2::Digest;
            let begin = ok(
                state,
                Command::BeginDatabaseImport {
                    name: "sessions".into(),
                    size_bytes: data.len() as u64,
                    sha256: hex::encode(sha2::Sha256::digest(&data)),
                },
            )
            .await;
            let upload_id = begin["upload_id"].as_str().unwrap().to_owned();
            ok(
                state,
                Command::DatabaseImportChunk {
                    name: "sessions".into(),
                    upload_id: upload_id.clone(),
                    offset: 0,
                    data_base64: BASE64.encode(&data),
                },
            )
            .await;
            state
                .handle_command(Command::FinishDatabaseImport {
                    name: "sessions".into(),
                    upload_id,
                })
                .await
        }
    };
    // A file that is not a KV export changes nothing.
    let refused = import(b"not a kv export".to_vec()).await;
    assert!(
        refused
            .error_message()
            .unwrap()
            .contains("not a usable KV store export"),
        "{refused:?}"
    );
    assert_eq!(get(&state, "sessions", "kept").await, json!(r#""third""#));
    assert!(matches!(import(file).await, Response::Ok { .. }));
    assert_eq!(get(&state, "sessions", "kept").await, json!(r#""first""#));

    // Deleting the store deletes its snapshots too.
    ok(
        &state,
        Command::DeleteDatabase {
            name: "sessions".into(),
            generation: None,
            keep_snapshots: false,
        },
    )
    .await;
    let left: Vec<_> = {
        use futures_util::TryStreamExt;
        store.list(None).try_collect().await.unwrap()
    };
    // Only the ownership fence remains.
    assert_eq!(left.len(), 1);
}

#[tokio::test]
async fn bindings_split_by_engine_and_serve_apps_through_their_tokens() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, "sessions", DatabaseEngine::Kv).await;
    create(&state, "main", DatabaseEngine::Sql).await;
    let config = ProjectConfig::default();
    let bindings = state
        .databases
        .prepare_bindings(
            &HashMap::new(),
            HashMap::from([
                ("auth".to_owned(), binding("sessions", DatabaseEngine::Kv)),
                ("main".to_owned(), binding("main", DatabaseEngine::Sql)),
            ]),
            &config,
        )
        .unwrap();
    // A binding of the wrong engine names nothing hosted here.
    let wrong = state
        .databases
        .prepare_bindings(
            &HashMap::new(),
            HashMap::from([("auth".to_owned(), binding("main", DatabaseEngine::Kv))]),
            &config,
        )
        .unwrap_err();
    assert!(
        wrong.contains("names KV store main that is not hosted"),
        "{wrong}"
    );

    let sql = state.databases.connections(&bindings);
    let stores = crate::databases::kv_connections(&bindings);
    assert_eq!(sql.keys().collect::<Vec<_>>(), vec!["main"]);
    assert_eq!(stores.keys().collect::<Vec<_>>(), vec!["auth"]);
    let token = bindings["auth"].token.clone();
    assert_eq!(stores["auth"].token, token);

    state
        .databases
        .apply_bindings("web/production", &[&bindings]);
    let request = KvRequest::Put {
        key: "k".into(),
        json: r#""v""#.into(),
        ttl_ms: None,
    };
    call(&state, "web/production", &token, request)
        .await
        .unwrap();
    assert_eq!(
        call(
            &state,
            "web/production",
            &token,
            KvRequest::Get { key: "k".into() }
        )
        .await
        .unwrap(),
        json!(r#""v""#)
    );
    // The token is the environment's: another app cannot use it, and the
    // SQL binding's token is not a KV credential.
    assert!(
        call(
            &state,
            "other/production",
            &token,
            KvRequest::Get { key: "k".into() }
        )
        .await
        .is_err()
    );
    let sql_token = bindings["main"].token.clone();
    assert!(
        call(
            &state,
            "web/production",
            &sql_token,
            KvRequest::Get { key: "k".into() }
        )
        .await
        .is_err()
    );

    // Removing the environment's bindings ends its access.
    state.databases.remove_bindings("web/production");
    let error = call(
        &state,
        "web/production",
        &token,
        KvRequest::Get { key: "k".into() },
    )
    .await
    .unwrap_err();
    assert!(
        error.message.contains("binding changed"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn grants_reach_the_kv_peer_listener() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, "sessions", DatabaseEngine::Kv).await;
    create(&state, "main", DatabaseEngine::Sql).await;
    let granted = ok(
        &state,
        Command::GrantDatabases {
            app: "web/production".into(),
            databases: vec!["sessions".into(), "main".into()],
            keep_existing: false,
        },
    )
    .await;
    let key = granted["peer_key"].as_str().unwrap().to_owned();
    let address = listen_peers(&state).await;
    let request = |store: &str, grant: &str| {
        json!({
            "scope": "web/production", "grant": grant, "store": store,
            "operation": "put", "key": "relayed", "json": "\"yes\"",
        })
    };
    assert_eq!(
        forward(address, request("sessions", &key)).await,
        r#"{"status":"ok","data":null}"#
    );
    assert_eq!(get(&state, "sessions", "relayed").await, json!("\"yes\""));
    let refused = forward(address, request("sessions", "wrong")).await;
    assert!(
        refused.contains("refused this app") && refused.contains(r#""code":"unavailable""#),
        "{refused}"
    );
    // The grant also names the SQL database, which no KV store serves.
    let unserved = forward(address, request("main", &key)).await;
    assert!(
        unserved.contains("not serving the KV store")
            && unserved.contains(r#""code":"unavailable""#),
        "{unserved}"
    );
    // Deleting the store revokes it from the grant.
    ok(
        &state,
        Command::DeleteDatabase {
            name: "sessions".into(),
            generation: None,
            keep_snapshots: false,
        },
    )
    .await;
    let revoked = forward(address, request("sessions", &key)).await;
    assert!(
        revoked.contains("refused this app") && revoked.contains(r#""code":"unavailable""#),
        "{revoked}"
    );
}

#[tokio::test]
async fn kv_stores_reopen_with_their_data_after_a_restart() {
    let temp = TempDir::new().unwrap();
    {
        let state = state(&temp);
        state.open_databases(None).await.unwrap();
        create(&state, "sessions", DatabaseEngine::Kv).await;
        put(&state, "sessions", "kept", "1", None).await;
        state.stop_databases().await;
    }
    let state = state(&temp);
    state.open_databases(None).await.unwrap();
    assert_eq!(get(&state, "sessions", "kept").await, json!("1"));
    let status = ok(&state, Command::DatabaseStatus { name: None }).await;
    assert_eq!(status["databases"][0]["engine"], "kv");
}

#[tokio::test]
async fn kv_snapshot_scheduler_stays_responsive_during_an_ownership_handoff() {
    use crate::databases::backups::{BackupJobs, schedule};
    use std::sync::mpsc;
    use std::time::Duration;

    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    ok(
        &state,
        Command::CreateDatabase {
            name: "idle".into(),
            engine: DatabaseEngine::Kv,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode([7u8; 32]),
            backup: Some(backup("kv-handoff")),
            recovery: false,
        },
    )
    .await;

    // Simulate another process holding the turn lock. The timeout lets the
    // test finish with a failure if the scheduler stalls the runtime thread.
    let turn = std::fs::File::open(state.databases.kv_path("idle").join("turn")).unwrap();
    turn.lock().unwrap();
    let (release, waiter) = mpsc::channel();
    let lock_holder = std::thread::spawn(move || {
        let responsive = waiter.recv_timeout(Duration::from_secs(5)).is_ok();
        drop(turn);
        responsive
    });
    let mut jobs = BackupJobs::new(1);
    schedule(&state, &mut jobs, true);
    tokio::task::yield_now().await;
    let _ = release.send(());
    assert!(
        lock_holder.join().unwrap(),
        "snapshot check blocked the runtime"
    );
}

#[tokio::test]
async fn kv_stores_snapshot_again_when_their_backup_destination_moves() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    ok(
        &state,
        Command::CreateDatabase {
            name: "moving".into(),
            engine: DatabaseEngine::Kv,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode([7u8; 32]),
            backup: Some(backup("kv-moving-old")),
            recovery: false,
        },
    )
    .await;
    put(&state, "moving", "k", "1", None).await;
    let release = || Command::SnapshotDatabase {
        name: "moving".into(),
        reason: tako_core::SnapshotReason::Release,
        app: None,
    };
    assert!(ok(&state, release()).await["snapshot"].is_object());
    assert!(ok(&state, release()).await["skipped"].is_string());
    // The new destination has no snapshot yet, though the store is idle.
    ok(
        &state,
        Command::ConfigureDatabaseBackup {
            name: "moving".into(),
            backup: Some(backup("kv-moving-new")),
            recovery_generation: None,
        },
    )
    .await;
    let moved = ok(&state, release()).await;
    assert!(moved["snapshot"].is_object(), "{moved}");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn release_commands_reach_their_kv_stores_through_the_internal_socket() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, "sessions", DatabaseEngine::Kv).await;
    let release_dir = temp
        .path()
        .join("apps")
        .join("web")
        .join("production")
        .join("releases")
        .join("abc1234");
    std::fs::create_dir_all(&release_dir).unwrap();
    super::write_release_manifest(&release_dir, "container", "", &["/bin/true"], None, 300);
    // Report the container SDK bootstrap and keep the temporary binding open.
    let command_line = r#"bootstrap=$TAKO_BOOTSTRAP_DATA
    printf '%s\n%s\n%s' "$TAKO_APP_NAME" "$TAKO_INTERNAL_SOCKET" "$bootstrap" > env.tmp && mv env.tmp env.txt
    i=0; while [ ! -f done ] && [ "$i" -lt 400 ]; do sleep 0.05; i=$((i+1)); done"#;
    super::mutate_release_manifest(&release_dir, |manifest| {
        manifest["hook"] = json!(["/bin/sh", "-c", command_line]);
    });
    let release = tokio::spawn({
        let state = state.clone();
        let path = release_dir.to_string_lossy().to_string();
        async move {
            state
                .handle_command(Command::RunRelease {
                    app: "web/production".into(),
                    version: "abc1234".into(),
                    path,
                    storages: None,
                    vars: HashMap::new(),
                    secrets_digest: None,
                    databases: HashMap::from([(
                        "auth".to_owned(),
                        binding("sessions", DatabaseEngine::Kv),
                    )]),
                })
                .await
        }
    });
    let reported = release_dir.join("env.txt");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !reported.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the release command did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reported = std::fs::read_to_string(reported).unwrap();
    let mut lines = reported.splitn(3, '\n');
    let (app, socket, bootstrap) = (
        lines.next().unwrap(),
        lines.next().unwrap(),
        lines.next().unwrap(),
    );
    assert_eq!(app, "web/production");
    assert_eq!(
        std::path::Path::new(socket),
        state.workflows.pinned_socket_path(app).unwrap().as_path()
    );
    let bootstrap: Value = serde_json::from_str(bootstrap).unwrap();
    let token = bootstrap["kv"]["auth"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let request = KvRequest::Put {
        key: "migrated".into(),
        json: "true".into(),
        ttl_ms: None,
    };
    socket_request(Path::new(socket), app, &token, request).await;
    std::fs::write(release_dir.join("done"), "").unwrap();

    match release.await.unwrap() {
        Response::Ok { .. } => {}
        Response::Error { message, .. } => panic!("expected the release to succeed: {message}"),
    }
    assert_eq!(get(&state, "sessions", "migrated").await, json!("true"));
    // The binding ends with the command.
    let error = call(&state, app, &token, KvRequest::Get { key: "k".into() })
        .await
        .unwrap_err();
    assert!(
        error.message.contains("binding changed"),
        "{}",
        error.message
    );
}

async fn socket_request(socket: &Path, app: &str, token: &str, request: KvRequest) -> Value {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let mut bytes = serde_json::to_vec(&Command::Kv {
        app: app.to_owned(),
        token: token.to_owned(),
        request,
    })
    .unwrap();
    bytes.push(b'\n');
    stream.write_all(&bytes).await.unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(stream)
        .read_line(&mut line)
        .await
        .unwrap();
    let response = serde_json::from_str::<Value>(&line).unwrap();
    assert_eq!(response["status"], "ok");
    response["data"].clone()
}

#[tokio::test]
async fn standby_borrows_primary_sdk_sockets_until_it_opens_the_stores() {
    use std::os::unix::fs::MetadataExt;

    let temp = TempDir::new().unwrap();
    let primary = state(&temp);
    create(&primary, "shop", DatabaseEngine::Sql).await;
    create(&primary, "sessions", DatabaseEngine::Kv).await;
    let app = "web/production";
    let release = crate::release::app_release_root(temp.path(), app, "v1");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(
        release.join("app.json"),
        json!({
            "protocol_version": tako_core::PROTOCOL_VERSION,
            "release_kind": "container",
            "container_image_id": format!("sha256:{}", "a".repeat(64)),
            "container_options": {"sdk":true}, "idle_timeout":300,
        })
        .to_string(),
    )
    .unwrap();
    retain_test_release(&release);
    let mut config = ProjectConfig {
        name: "web".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: release,
        stopped: true,
        ..Default::default()
    };
    config.databases = primary
        .databases
        .prepare_bindings(
            &HashMap::new(),
            HashMap::from([
                ("main".into(), binding("shop", DatabaseEngine::Sql)),
                ("auth".into(), binding("sessions", DatabaseEngine::Kv)),
            ]),
            &config,
        )
        .unwrap();
    primary.databases.apply_bindings(app, &[&config.databases]);
    primary.prepare_container_sdk(&mut config).unwrap();
    primary
        .state_store
        .commit_deployment(&config, &[], None, None)
        .unwrap();

    // A second app is transitioning to Compose. The primary still owns
    // that rollout while the standby starts.
    let pending_app = "api/production";
    let pending_path = crate::release::app_release_root(temp.path(), pending_app, "v1");
    std::fs::create_dir_all(&pending_path).unwrap();
    std::fs::copy(config.path.join("app.json"), pending_path.join("app.json")).unwrap();
    retain_test_release(&pending_path);
    let pending = ProjectConfig {
        name: "api".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: pending_path,
        stopped: true,
        ..Default::default()
    };
    primary.state_store.upsert_app(&pending, &[]).unwrap();
    let project = tako_compose::production_project(
        &crate::release::app_runtime_data_paths(temp.path(), pending_app).app,
    );
    primary
        .state_store
        .begin_compose_deployment(pending_app, &project)
        .unwrap();

    let mount = config.sdk_socket_dir.as_ref().unwrap();
    let shared = primary.workflows.socket_path();
    let internal = mount.join("internal.sock");
    let sql = mount.join("db.sock");
    let inodes = || [&shared, &internal, &sql].map(|p| p.metadata().unwrap().ino());
    let before = inodes();
    let standby = Arc::new(
        ServerState::new_with_runtime(
            temp.path().into(),
            primary.cert_manager.clone(),
            None,
            empty_challenge_tokens(),
            ServerRuntimeConfig {
                standby: true,
                ..ServerRuntimeConfig::for_defaults(temp.path().into())
            },
        )
        .unwrap(),
    );
    standby.ensure_internal_socket_started().unwrap();
    standby.restore_from_state_store().await.unwrap();
    assert!(standby.project_manager.get_project(pending_app).is_none());
    assert_eq!(
        standby.state_store.pending_compose_deployments().unwrap(),
        vec![(pending_app.to_owned(), project)]
    );
    primary
        .state_store
        .clear_compose_deployment(pending_app)
        .unwrap();
    let restored = standby.project_manager.get_project(app).unwrap();
    assert_eq!(restored.config.read().sdk_socket_dir.as_ref(), Some(mount));
    assert!(standby.workflows.pinned_socket_path(app).is_none());
    assert_eq!(inodes(), before);

    let query = || async {
        let status = reqwest::Client::builder()
            .no_proxy()
            .unix_socket(sql.clone())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .post("http://localhost/v3/pipeline")
            .bearer_auth(&config.databases["main"].token)
            .json(&json!({"requests":[{"type":"execute","stmt":{"sql":"select 1"}}]}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::OK);
    };
    let token = &config.databases["auth"].token;
    query().await;
    socket_request(
        &internal,
        app,
        token,
        KvRequest::Put {
            key: "ready".into(),
            json: "true".into(),
            ttl_ms: None,
        },
    )
    .await;
    assert_eq!(get(&primary, "sessions", "ready").await, json!("true"));

    primary.shutdown_runtime().await;
    standby.promote_standby_services().await.unwrap();
    assert!(standby.project_manager.get_project(pending_app).is_some());
    assert_eq!(
        standby.workflows.pinned_socket_path(app).as_ref(),
        Some(&internal)
    );
    query().await;
    assert_eq!(
        socket_request(
            &internal,
            app,
            token,
            KvRequest::Get {
                key: "ready".into()
            }
        )
        .await,
        json!("true")
    );
    let promoted = inodes();
    standby.promote_standby_services().await.unwrap();
    assert_eq!(inodes(), promoted);
    standby.shutdown_runtime().await;
}
