//! Hosted database management on one server: create, query, snapshot,
//! restore, import, export, grants, and delete.

use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use object_store::ObjectStoreExt as _;
use serde_json::json;
use sha2::{Digest, Sha256};
use tako_core::{DatabaseRestoreTarget, SnapshotReason, StorageBinding, StorageProvider};

const ID: &str = "shop";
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

fn backup(bucket: &str) -> StorageBinding {
    StorageBinding {
        provider: StorageProvider::S3,
        resource: None,
        bucket: Some(bucket.into()),
        endpoint: Some("https://s3.example.test".into()),
        region: Some("auto".into()),
        access_key_id: Some("key".into()),
        secret_access_key: Some("secret".into()),
        force_path_style: true,
        public_base_url: None,
        path: None,
        signing_key: None,
    }
}

fn key() -> String {
    BASE64.encode([7u8; 32])
}

async fn ok(state: &ServerState, command: Command) -> Value {
    match state.handle_command(command).await {
        Response::Ok { data } => data,
        // Responses can carry secrets, so failures name the outcome only.
        Response::Error { .. } => panic!("expected an ok response, got an error"),
    }
}

async fn error(state: &ServerState, command: Command) -> String {
    match state.handle_command(command).await {
        Response::Error { message, .. } => message,
        _ => panic!("expected an error response"),
    }
}

async fn query(state: &ServerState, id: &str, sql: &str) -> Value {
    ok(
        state,
        Command::QueryDatabase {
            name: id.into(),
            sql: sql.into(),
        },
    )
    .await
}

async fn count(state: &ServerState, id: &str) -> i64 {
    query(state, id, "SELECT count(*) FROM items").await["rows"][0][0]
        .as_i64()
        .unwrap()
}

async fn create(state: &ServerState, id: &str, bucket: Option<&str>) {
    create_sql(state, id, bucket, false).await;
}

async fn create_recovery_target(state: &ServerState, bucket: &str) {
    create_sql(state, ID, Some(bucket), true).await;
}

async fn create_sql(state: &ServerState, id: &str, bucket: Option<&str>, recovery: bool) {
    ok(
        state,
        Command::CreateDatabase {
            name: id.into(),
            engine: tako_core::DatabaseEngine::Sql,
            generation: GENERATION.into(),
            backup_key_base64: key(),
            backup: bucket.map(backup),
            recovery,
        },
    )
    .await;
}

#[tokio::test]
async fn restore_recovers_the_latest_uploaded_state() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("restore-bucket")).await;
    let root = state.databases.database_path(ID);
    assert!(root.join(".key").is_file());
    assert!(root.join("data/main.db").is_file());

    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('kept')").await;
    let first = ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    let first_id = first["snapshot"]["id"].as_str().unwrap().to_owned();

    query(&state, ID, "INSERT INTO items VALUES ('lost')").await;
    assert_eq!(count(&state, ID).await, 2);

    let restored = ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(
        restored["restored"]["transaction"]
            .as_u64()
            .unwrap()
            .to_string(),
        first_id
    );
    assert_eq!(count(&state, ID).await, 1);
    let previous = state.databases.database_dir(ID).join("previous");
    let db = tokio::task::spawn_blocking(move || tako_db::open(&previous))
        .await
        .unwrap()
        .unwrap();
    let mut rows = db
        .query("SELECT name FROM items ORDER BY name", ())
        .await
        .unwrap();
    assert_eq!(
        rows.next()
            .await
            .unwrap()
            .unwrap()
            .get::<String>(0)
            .unwrap(),
        "kept"
    );
    assert_eq!(
        rows.next()
            .await
            .unwrap()
            .unwrap()
            .get::<String>(0)
            .unwrap(),
        "lost"
    );
    assert!(rows.next().await.unwrap().is_none());

    // A fresh checkpoint can have a different size. It still describes
    // the original confirmation.
    let latest = latest_snapshot(&state).await;
    for field in ["id", "reason", "created_at_unix_secs"] {
        assert_eq!(latest[field], first["snapshot"][field]);
    }
    assert!(latest["stored_bytes"].as_u64().unwrap() > 0);

    let status = ok(
        &state,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    let database = &status["databases"][0];
    assert_eq!(database["name"], "shop");
    assert_eq!(database["backup"]["bucket"], "restore-bucket");
    assert!(database["backup"]["last_snapshot"]["id"].is_string());
}

#[tokio::test]
async fn in_place_restore_survives_a_late_confirmation_from_the_same_server() {
    const BUCKET: &str = "in-place-restore";
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    state.open_databases(Some("server-a".into())).await.unwrap();
    create(&state, ID, Some(BUCKET)).await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    let restore = || Command::RestoreDatabase {
        name: ID.into(),
        target: DatabaseRestoreTarget::Latest,
        backup_key_base64: None,
    };
    query(&state, ID, "CREATE TABLE items (id INTEGER PRIMARY KEY)").await;
    let first = ok(&state, snapshot()).await;
    // The first restore makes server-a the holder. The second restore
    // must isolate the archive even though the holder stays the same.
    ok(&state, restore()).await;
    let store = crate::databases::backups::test_store(BUCKET).unwrap();
    let root = format!("_tako/databases/{ID}/{GENERATION}");
    let holder = object_store::path::Path::from(format!("{root}/holder"));
    let holder: Value =
        serde_json::from_slice(&store.get(&holder).await.unwrap().bytes().await.unwrap()).unwrap();
    let suffix = holder["suffix"].as_str().unwrap();
    let stale = limebase::Database::new(
        store,
        object_store::path::Path::from(format!("{root}/moves/{suffix}/native")),
        [7; 32],
    );
    assert!(stale.backup_info().await.unwrap().is_some());
    query(&state, ID, "INSERT INTO items VALUES (1)").await;
    ok(&state, restore()).await;

    // Finish publishing the displaced history after the local swap.
    let previous = state.databases.database_dir(ID).join("previous");
    let displaced = tokio::task::spawn_blocking(move || tako_db::open(&previous))
        .await
        .unwrap()
        .unwrap();
    displaced.backup(&stale).await.unwrap();
    drop(displaced);
    assert_eq!(latest_snapshot(&state).await["id"], first["snapshot"]["id"]);

    query(&state, ID, "INSERT INTO items VALUES (2)").await;
    ok(&state, snapshot()).await;
    ok(&state, restore()).await;
    assert_eq!(
        query(&state, ID, "SELECT id FROM items").await["rows"],
        json!([[2]])
    );
}

#[tokio::test]
async fn repeated_restores_create_new_replay_timelines() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("replay-epochs")).await;
    query(
        &state,
        ID,
        "CREATE TABLE tako_replay_apps(app TEXT PRIMARY KEY, epoch TEXT NOT NULL)",
    )
    .await;
    query(&state, ID, "INSERT INTO tako_replay_apps VALUES ('a', lower(hex(randomblob(16)))), ('b', lower(hex(randomblob(16))))").await;
    let epochs = "SELECT epoch FROM tako_replay_apps ORDER BY app";
    let mut seen = std::collections::BTreeSet::new();
    let mut check = |rows: Value| {
        assert_eq!(rows.as_array().unwrap().len(), 2);
        for row in rows.as_array().unwrap() {
            let epoch = row[0].as_str().unwrap();
            assert!(tako_core::validate_database_generation(epoch).is_ok());
            assert!(seen.insert(epoch.to_owned()), "an epoch was reused");
        }
    };
    check(query(&state, ID, epochs).await["rows"].clone());
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    for _ in 0..2 {
        ok(
            &state,
            Command::RestoreDatabase {
                name: ID.into(),
                target: DatabaseRestoreTarget::Latest,
                backup_key_base64: None,
            },
        )
        .await;
        check(query(&state, ID, epochs).await["rows"].clone());
    }
}

#[tokio::test]
async fn resetting_a_workflow_database_keeps_its_workflow_tables() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    // A workflow runtime created the tables when it opened the store, and
    // the running release registered its schedules.
    for sql in tako_workflows::enqueue::schema_statements() {
        query(&state, ID, &sql).await;
    }
    query(
        &state,
        ID,
        "UPDATE tako_workflow_meta SET value = 7 WHERE name = 'schedule_revision'",
    )
    .await;
    query(
        &state,
        ID,
        "INSERT INTO tako_workflow_schedule_releases VALUES ('shop', 'b7', 7)",
    )
    .await;
    query(
        &state,
        ID,
        "INSERT INTO tako_workflow_schedules VALUES ('shop', 'nightly', '0 3 * * *', 1, NULL)",
    )
    .await;
    query(
        &state,
        ID,
        "INSERT INTO tako_workflow_runs VALUES
             ('shop', 'r1', 'charge', '{}', 'pending', 0, 3, 0, NULL, NULL, NULL, 0, NULL, NULL)",
    )
    .await;
    ok(
        &state,
        Command::ResetDatabase {
            name: ID.into(),
            owner: None,
            migrations: Vec::new(),
        },
    )
    .await;
    // Runtimes keep their store open, so the reset copy has the tables
    // already, and its schema version.
    let version = query(
        &state,
        ID,
        "SELECT value FROM tako_workflow_meta WHERE name = 'schema_version'",
    )
    .await;
    assert_eq!(version["rows"].as_array().unwrap().len(), 1, "{version}");
    let runs = query(&state, ID, "SELECT count(*) FROM tako_workflow_runs").await;
    assert_eq!(runs["rows"][0][0], 0, "{runs}");
    // The running release registers its schedules only when it starts, so
    // they and the revision counter carry over.
    let schedules = query(
        &state,
        ID,
        "SELECT s.name, r.build, m.value FROM tako_workflow_schedules s
         JOIN tako_workflow_schedule_releases r USING (app)
         JOIN tako_workflow_meta m ON m.name = 'schedule_revision'",
    )
    .await;
    assert_eq!(
        schedules["rows"],
        serde_json::json!([["nightly", "b7", 7]]),
        "{schedules}"
    );

    // A database that never held workflows stays empty.
    let plain = "plain-reset";
    create(&state, plain, None).await;
    ok(
        &state,
        Command::ResetDatabase {
            name: plain.into(),
            owner: None,
            migrations: Vec::new(),
        },
    )
    .await;
    let tables = query(
        &state,
        plain,
        "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'tako_workflow_%'",
    )
    .await;
    assert_eq!(tables["rows"][0][0], 0, "{tables}");
}

#[tokio::test]
async fn restoring_releases_running_workflows_within_their_attempt_limits() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("workflow-leases")).await;
    query(
        &state,
        ID,
        "CREATE TABLE tako_workflow_runs(id TEXT PRIMARY KEY, status TEXT NOT NULL,
             worker_id TEXT, lease_until INTEGER, attempts INTEGER NOT NULL,
             max_attempts INTEGER NOT NULL)",
    )
    .await;
    query(
        &state,
        ID,
        "INSERT INTO tako_workflow_runs VALUES
             ('retry', 'running', 'old-claim', 9999999999999, 1, 3),
             ('spent', 'running', 'old-claim', 9999999999999, 3, 3),
             ('done', 'succeeded', NULL, NULL, 1, 3)",
    )
    .await;
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    let rows = query(
        &state,
        ID,
        "SELECT id, status, worker_id, lease_until FROM tako_workflow_runs ORDER BY id",
    )
    .await["rows"]
        .clone();
    // A run with attempts left is claimable again; one without keeps an
    // expired, ownerless lease for the reclaim to end; no old claim survives.
    assert_eq!(
        rows,
        json!([
            ["done", "succeeded", null, null],
            ["retry", "pending", null, null],
            ["spent", "running", null, 0],
        ])
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn committed_replay_bindings_survive_restart_without_authorizing_application_sql() {
    use hyper::StatusCode;
    use tako_core::{CHANNEL_REPLAY_BINDING, DatabaseBinding, channel_replay_grant_scope};
    use tako_db::http::{self, Access};

    const APP: &str = "web/production";
    let temp = TempDir::new().unwrap();
    let original = state(&temp);
    create(&original, ID, None).await;
    let scope = channel_replay_grant_scope(APP);
    let grant = |scope: &str| Command::GrantDatabases {
        app: scope.into(),
        databases: vec![ID.into()],
        keep_existing: false,
    };
    for malformed in [
        "web#channels",
        "web/production#release",
        "web/production#other#channels",
    ] {
        assert!(!error(&original, grant(malformed)).await.is_empty());
    }
    let key = ok(&original, grant(&scope)).await["peer_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut config = ProjectConfig {
        name: "web".into(),
        environment: "production".into(),
        version: "v1".into(),
        stopped: true,
        ..Default::default()
    };
    let release = crate::release::release_app_path(temp.path(), &config);
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(&release, "container", "", &["/bin/true"], None, 300);
    let requested = HashMap::from([(
        CHANNEL_REPLAY_BINDING.into(),
        DatabaseBinding {
            name: ID.into(),
            server: "edge".into(),
            peer_key: Some(key.clone()),
            engine: tako_core::DatabaseEngine::Sql,
        },
    )]);
    config.databases = original
        .databases
        .prepare_bindings(&HashMap::new(), requested.clone(), &config)
        .unwrap();
    original
        .state_store
        .commit_deployment(&config, &[], None, None)
        .unwrap();
    let connection = original.channel_replay_database(APP).unwrap().unwrap();
    assert!(
        original
            .databases
            .begin_release(APP, &config, requested)
            .is_err()
    );
    assert!(original.databases.connections(&config.databases).is_empty());
    let debug = format!("{config:?}");
    assert!(!debug.contains(&key) && !debug.contains(&connection.auth_token));
    drop(original);

    let restored = state(&temp);
    let database = &restored.databases.host;
    restored.start_databases(None).await.unwrap();
    // Status/delete must account for bindings even before the app has been restored.
    let status = ok(
        &restored,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    assert_eq!(status["databases"][0]["bindings"], json!([scope]));
    assert_eq!(status["databases"][0]["remote_grants"], json!([scope]));
    let delete = || Command::DeleteDatabase {
        name: ID.into(),
        generation: None,
        keep_snapshots: false,
    };
    assert!(error(&restored, delete()).await.contains(&scope));
    restored.resume_apps_from_state_store().await.unwrap();
    assert_eq!(
        restored.channel_replay_database(APP).unwrap().unwrap(),
        connection
    );
    let sql = || hyper::Request::post("/v3/pipeline");
    let body = || {
        http_body_util::Full::new(bytes::Bytes::from_static(
            br#"{"requests":[{"type":"execute","stmt":{"sql":"SELECT 1"}}]}"#,
        ))
    };
    let peer = "127.0.0.1:12345".parse().unwrap();
    let probe = || {
        sql()
            .header("authorization", format!("Bearer {}", connection.auth_token))
            .body(body())
            .unwrap()
    };
    assert_eq!(
        http::handle(database, &Access::Apps, peer, probe())
            .await
            .status(),
        StatusCode::OK
    );
    let access = Access::Peers {
        allow: Arc::new(|ip| ip.is_loopback()),
    };
    for (name, expected) in [(&*scope, StatusCode::OK), (APP, StatusCode::FORBIDDEN)] {
        let request = sql()
            .header(http::SCOPE_HEADER, name)
            .header(http::DATABASE_HEADER, ID)
            .header(http::KEY_HEADER, &key)
            .body(body())
            .unwrap();
        assert_eq!(
            http::handle(database, &access, peer, request)
                .await
                .status(),
            expected
        );
    }
    for app in [APP, scope.as_str()] {
        assert!(matches!(
            migrate(&restored, vec![], false, Some(app)).await,
            Response::Error { .. }
        ));
        assert!(
            error(
                &restored,
                Command::SnapshotDatabase {
                    name: ID.into(),
                    reason: SnapshotReason::Release,
                    app: Some(app.into()),
                }
            )
            .await
            .contains("does not use")
        );
    }
    assert_eq!(query(&restored, ID, "SELECT 1").await["rows"], json!([[1]]));
    ok(&restored, Command::Delete { app: APP.into() }).await;
    assert!(restored.channel_replay_database(APP).unwrap().is_none());
    restored.refresh_database_routes();
    assert_eq!(
        http::handle(database, &Access::Apps, peer, probe())
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // A grant may be all that remains on a remote home. Delete revokes it too.
    ok(&restored, delete()).await;
    assert!(
        restored
            .state_store
            .all_database_grants()
            .unwrap()
            .is_empty()
    );
    restored.stop_databases().await;
}

#[tokio::test]
async fn listings_return_only_the_latest_confirmation() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("same-second-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    // Confirmations can share a timestamp. Their revision still advances.
    for round in 0..5 {
        query(
            &state,
            ID,
            &format!("INSERT INTO items VALUES ('first {round}')"),
        )
        .await;
        ok(&state, snapshot()).await;
        query(
            &state,
            ID,
            &format!("INSERT INTO items VALUES ('second {round}')"),
        )
        .await;
        let newest = ok(&state, snapshot()).await;
        let listed = ok(&state, Command::ListDatabaseSnapshots { name: ID.into() }).await;
        assert_eq!(listed["snapshots"], json!([newest["snapshot"]]));
        assert_eq!(newest["snapshot"]["full"], true);
        assert!(newest["snapshot"]["stored_bytes"].as_u64().unwrap() > 0);
    }
    ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(count(&state, ID).await, 10);
}

#[tokio::test]
async fn snapshots_are_encrypted_with_the_database_key() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("encrypted-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('plaintext-marker')").await;
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;

    let store = crate::databases::backups::test_store("encrypted-bucket").unwrap();
    let objects: Vec<_> = {
        use futures_util::TryStreamExt;
        store.list(None).try_collect().await.unwrap()
    };
    let prefix = format!("_tako/databases/{ID}/{GENERATION}");
    assert!(
        objects
            .iter()
            .any(|meta| meta.location.as_ref() == format!("{prefix}/latest.json"))
    );
    let native = format!("{prefix}/native/");
    let mut encrypted_bytes = 0;
    for data in objects
        .iter()
        .filter(|meta| meta.location.as_ref().starts_with(&native))
    {
        let bytes = store
            .get(&data.location)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert!(!bytes.windows(16).any(|w| w == b"plaintext-marker"));
        encrypted_bytes += bytes.len();
    }
    assert!(
        encrypted_bytes > 0,
        "the encrypted native archive must exist"
    );

    let wrong = error(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(BASE64.encode([9u8; 32])),
        },
    )
    .await;
    assert!(!wrong.is_empty());
    assert_eq!(
        count(&state, ID).await,
        1,
        "a failed restore changes nothing"
    );
}

#[tokio::test]
async fn release_points_name_the_state_before_each_release() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("release-bucket")).await;
    let granted = ok(
        &state,
        Command::GrantDatabases {
            app: "web/production".into(),
            databases: vec![ID.into()],
            keep_existing: false,
        },
    )
    .await;
    assert!(granted["peer_key"].is_string(), "a grant issues a peer key");
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;

    let foreign = error(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Release,
            app: Some("other/production".into()),
        },
    )
    .await;
    assert!(foreign.contains("does not use"));

    let release = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Release,
        app: Some("web/production".into()),
    };
    let first = ok(&state, release()).await;
    assert_eq!(first["snapshot"]["reason"], "release");
    query(
        &state,
        ID,
        "INSERT INTO items VALUES ('after the first release')",
    )
    .await;
    let second = ok(&state, release()).await;
    let (first, second) = (
        first["snapshot"]["id"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        second["snapshot"]["id"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap(),
    );
    assert!(
        second > first,
        "each point names the state it was recorded at"
    );
    assert_eq!(latest_snapshot(&state).await["id"], second.to_string());
    let restored = ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(restored["restored"]["transaction"], second);
    assert_eq!(count(&state, ID).await, 1);
    // Deployers can confirm backups only on behalf of a release.
    for reason in [
        SnapshotReason::Manual,
        SnapshotReason::Migration,
        SnapshotReason::Restore,
    ] {
        let refused = error(
            &state,
            Command::SnapshotDatabase {
                name: ID.into(),
                reason,
                app: Some("web/production".into()),
            },
        )
        .await;
        // Command responses are not printed: CodeQL treats them as secret-bearing (rust/cleartext-logging).
        assert!(
            refused.contains("request a backup only before a release"),
            "a deployer's {reason:?} backup is refused"
        );
    }
}

#[tokio::test]
async fn a_release_point_for_a_database_without_backups_is_skipped() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let skipped = ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Release,
            app: None,
        },
    )
    .await;
    assert!(skipped["skipped"].is_string());
}

#[tokio::test]
async fn a_failed_upload_keeps_the_database_due_for_a_snapshot() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("unreachable")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    let failed = error(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    assert!(failed.contains("unreachable"));
    let id = tako_db::DatabaseId::parse(ID).unwrap();
    assert!(
        state.databases.host.has_changes(&id),
        "the scheduler captures the changes later"
    );
    let status = ok(
        &state,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    assert!(status["databases"][0]["backup"]["last_error"].is_string());
}

#[tokio::test]
async fn a_stalled_upload_does_not_delay_other_databases_backups() {
    use crate::databases::backups::{BackupJobs, schedule};
    const STALLED: &str = "archive";
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    // Listed first, so a scheduler backing up one database at a time would
    // wait on its upload before reaching the other.
    create(&state, STALLED, Some("stalled")).await;
    create(&state, ID, Some("scheduled-bucket")).await;
    for id in [STALLED, ID] {
        query(&state, id, "CREATE TABLE items (name TEXT)").await;
    }
    let replicated = |id: &str| {
        state
            .databases
            .backups
            .lock()
            .get(id)
            .and_then(|backup| backup.replicated_at_unix_secs)
    };
    let confirmed_revision = || {
        state
            .databases
            .backups
            .lock()
            .get(ID)
            .and_then(|backup| backup.last_snapshot.as_ref())
            .and_then(|snapshot| snapshot.id.parse::<u64>().ok())
    };
    let mut jobs = BackupJobs::new(4);
    schedule(&state, &mut jobs);
    tokio::time::timeout(Duration::from_secs(10), async {
        while replicated(ID).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the healthy database is backed up while the other upload stalls");
    assert!(
        jobs.is_pending(STALLED),
        "the stalled upload is in progress"
    );
    assert!(replicated(STALLED).is_none());
    let before = confirmed_revision().unwrap();

    // The healthy database's next change is not held up behind it.
    query(&state, ID, "INSERT INTO items VALUES ('a')").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            schedule(&state, &mut jobs);
            if confirmed_revision().is_some_and(|revision| revision > before) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the healthy database keeps uploading its changes");
    assert!(jobs.is_pending(STALLED));
    // Stopping the scheduler abandons the stalled upload.
    drop(jobs);
}

#[tokio::test]
async fn moving_the_backup_destination_resets_snapshot_status() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("first-bucket")).await;
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    let status = ok(
        &state,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    assert!(status["databases"][0]["backup"]["last_snapshot"].is_object());

    let moved = ok(
        &state,
        Command::ConfigureDatabaseBackup {
            name: ID.into(),
            backup: Some(backup("second-bucket")),
            recovery_generation: None,
        },
    )
    .await;
    assert_eq!(moved["backup"]["bucket"], "second-bucket");
    assert!(
        moved["backup"]["last_snapshot"].is_null(),
        "the first bucket's snapshot is not in the second"
    );
}

#[tokio::test]
async fn a_restore_point_uses_the_backups_configured_when_it_runs() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("stale-config-bucket")).await;
    // Read before backups were turned off, as by a command that then waited
    // for the database.
    let read_before = state.hosted_database(ID).unwrap();
    ok(
        &state,
        Command::ConfigureDatabaseBackup {
            name: ID.into(),
            backup: None,
            recovery_generation: None,
        },
    )
    .await;
    for reason in [SnapshotReason::Release, SnapshotReason::Manual] {
        let refused = crate::databases::backups::mark(&state, &read_before, reason)
            .await
            .unwrap_err();
        assert!(refused.contains("not configured"), "{refused}");
    }
    let store = crate::databases::backups::test_store("stale-config-bucket").unwrap();
    let prefix = object_store::path::Path::from(format!("_tako/databases/{ID}/{GENERATION}"));
    let uploaded: Vec<_> =
        futures_util::TryStreamExt::try_collect::<Vec<_>>(store.list(Some(&prefix)))
            .await
            .unwrap();
    assert!(uploaded.is_empty(), "nothing went to the old bucket");
}

#[tokio::test]
async fn a_restore_that_stopped_before_clearing_its_marker_backs_up() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    state.open_databases(Some("server-a".into())).await.unwrap();
    create_recovery_target(&state, "swap-crash-bucket").await;
    assert!(state.databases.database_dir(ID).join("unrestored").exists());
    // A restore swapped the native directory, then the server stopped
    // before it removed the marker.
    let path = state.databases.database_path(ID);
    let staged = path.with_extension("staged");
    tako_db::create_with_key(&staged, [7; 32]).unwrap();
    std::fs::rename(&path, state.databases.database_dir(ID).join("previous")).unwrap();
    std::fs::rename(&staged, &path).unwrap();
    crate::databases::backups::back_up(&state, ID).await;
    assert_eq!(latest_snapshot(&state).await["id"], "0");
    assert!(
        !state.databases.database_dir(ID).join("unrestored").exists(),
        "the stale marker is cleared"
    );
}

#[tokio::test]
async fn a_replacement_during_an_outage_is_backed_up_after_recovery() {
    const BUCKET: &str = "outage-bucket";
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some(BUCKET)).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('before the reset')").await;
    crate::databases::backups::back_up(&state, ID).await;
    // Storage goes down; the reset still replaces the database.
    crate::databases::backups::set_down(BUCKET, true);
    let reset = ok(
        &state,
        Command::ResetDatabase {
            name: ID.into(),
            owner: None,
            migrations: Vec::new(),
        },
    )
    .await;
    assert!(
        reset["warnings"].to_string().contains("could not back up"),
        "{reset}"
    );
    let id = tako_db::DatabaseId::parse(ID).unwrap();
    assert!(state.databases.host.has_changes(&id));
    crate::databases::backups::set_down(BUCKET, false);
    let previous = latest_snapshot(&state).await;
    crate::databases::backups::back_up(&state, ID).await;
    let current = latest_snapshot(&state).await;
    assert_eq!(current["reason"], "scheduled");
    assert_ne!(current["id"], previous["id"]);
    assert!(!state.databases.host.has_changes(&id));
}

#[tokio::test]
async fn a_plain_db_round_trips_between_databases_with_different_keys() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("import-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('before')").await;

    // Export a real hosted database that uses a different encryption key.
    const SOURCE: &str = "source";
    let source_key = [3u8; 32];
    ok(
        &state,
        Command::CreateDatabase {
            name: SOURCE.into(),
            engine: tako_core::DatabaseEngine::Sql,
            generation: GENERATION.into(),
            backup_key_base64: BASE64.encode(source_key),
            backup: None,
            recovery: false,
        },
    )
    .await;
    query(&state, SOURCE, "CREATE TABLE items (name TEXT)").await;
    // A portable export leaves the native backup schedule alone.
    let db_id = tako_db::DatabaseId::parse(SOURCE).unwrap();
    state.databases.host.clear_changed(&db_id);
    state
        .databases
        .host
        .export(&db_id, &temp.path().join("copy.db"))
        .await
        .unwrap();
    assert!(!state.databases.host.has_changes(&db_id));

    query(
        &state,
        SOURCE,
        "INSERT INTO items VALUES ('a'), ('b'), ('plain-transfer-row')",
    )
    .await;
    assert!(state.databases.host.has_changes(&db_id));
    let export = ok(
        &state,
        Command::BeginDatabaseExport {
            name: SOURCE.into(),
        },
    )
    .await;
    assert!(
        state.databases.host.has_changes(&db_id),
        "an export must not acknowledge writes as backed up"
    );
    let export_id = export["export_id"].as_str().unwrap().to_owned();
    let size = export["size_bytes"].as_u64().unwrap();
    let mut exported = Vec::new();
    while (exported.len() as u64) < size {
        let chunk = ok(
            &state,
            Command::DatabaseExportChunk {
                name: SOURCE.into(),
                export_id: export_id.clone(),
                offset: exported.len() as u64,
            },
        )
        .await;
        exported.extend(
            BASE64
                .decode(chunk["data_base64"].as_str().unwrap())
                .unwrap(),
        );
    }
    ok(
        &state,
        Command::FinishDatabaseExport {
            name: SOURCE.into(),
            export_id,
        },
    )
    .await;
    assert_eq!(hex::encode(Sha256::digest(&exported)), export["sha256"]);

    // Plain Turso pages contain the row, and no source encryption key.
    assert!(
        exported
            .windows(b"plain-transfer-row".len())
            .any(|w| w == b"plain-transfer-row")
    );
    assert!(!exported.windows(source_key.len()).any(|w| w == source_key));
    let upload = ok(
        &state,
        Command::BeginDatabaseImport {
            name: ID.into(),
            size_bytes: exported.len() as u64,
            sha256: export["sha256"].as_str().unwrap().to_owned(),
        },
    )
    .await;
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    let chunk = upload["chunk_bytes"].as_u64().unwrap() as usize;
    for (index, part) in exported.chunks(chunk).enumerate() {
        ok(
            &state,
            Command::DatabaseImportChunk {
                name: ID.into(),
                upload_id: upload_id.clone(),
                offset: (index * chunk) as u64,
                data_base64: BASE64.encode(part),
            },
        )
        .await;
    }
    ok(
        &state,
        Command::FinishDatabaseImport {
            name: ID.into(),
            upload_id,
        },
    )
    .await;
    let names = "SELECT name FROM items ORDER BY name";
    let expected = json!([["a"], ["b"], ["plain-transfer-row"]]);
    assert_eq!(query(&state, ID, names).await["rows"], expected);

    // Import only replaces the contents. The destination keeps its own key.
    let destination_key = std::fs::read(state.databases.database_path(ID).join(".key")).unwrap();
    assert!(destination_key == [7; 32]);

    // The replacement advances the same backup timeline.
    let before = latest_snapshot(&state).await;
    assert_eq!(before["reason"], "restore");
    crate::databases::backups::back_up(&state, ID).await;
    let after = latest_snapshot(&state).await;
    assert_eq!(after["reason"], "scheduled");
    let revision = |snapshot: &Value| snapshot["id"].as_str().unwrap().parse::<u64>().unwrap();
    assert!(revision(&after) > revision(&before));

    // An invalid database is rejected before anything changes.
    let garbage = b"not a database".repeat(100);
    let upload = ok(
        &state,
        Command::BeginDatabaseImport {
            name: ID.into(),
            size_bytes: garbage.len() as u64,
            sha256: hex::encode(Sha256::digest(&garbage)),
        },
    )
    .await;
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    ok(
        &state,
        Command::DatabaseImportChunk {
            name: ID.into(),
            upload_id: upload_id.clone(),
            offset: 0,
            data_base64: BASE64.encode(&garbage),
        },
    )
    .await;
    let refused = error(
        &state,
        Command::FinishDatabaseImport {
            name: ID.into(),
            upload_id,
        },
    )
    .await;
    assert!(refused.contains("not a usable Turso database"));
    assert_eq!(latest_snapshot(&state).await, after);
    assert_eq!(query(&state, ID, names).await["rows"], expected);
}

#[tokio::test]
async fn deleting_a_database_revokes_its_grants() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let duplicate = error(
        &state,
        Command::CreateDatabase {
            name: ID.into(),
            engine: tako_core::DatabaseEngine::Sql,
            generation: GENERATION.into(),
            backup_key_base64: key(),
            backup: None,
            recovery: false,
        },
    )
    .await;
    assert!(duplicate.contains("already exists"));

    const OTHER: &str = "orders";
    create(&state, OTHER, None).await;
    let granted = ok(
        &state,
        Command::GrantDatabases {
            app: "web/production".into(),
            databases: vec![ID.into(), OTHER.into()],
            keep_existing: false,
        },
    )
    .await;
    // Grants can outlive the deployments that used them: deleting revokes
    // this database from them and keeps the environment's other grants.
    ok(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    let grants = state.state_store.all_database_grants().unwrap();
    let grant = &grants["web/production"];
    assert_eq!(
        grant.databases,
        std::collections::BTreeSet::from([OTHER.to_owned()])
    );
    assert_eq!(Some(grant.key.as_str()), granted["peer_key"].as_str());
    assert!(!state.databases.database_dir(ID).exists());
    error(
        &state,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
}

#[tokio::test]
async fn queries_cannot_leave_a_transaction_open() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    let begin = error(
        &state,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "BEGIN".into(),
        },
    )
    .await;
    assert!(begin.contains("own"));
    query(&state, ID, "INSERT INTO items VALUES ('kept')").await;
    assert_eq!(count(&state, ID).await, 1, "later statements commit");
}

#[tokio::test]
async fn admin_queries_keep_the_engine_restrictions() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let attach = error(
        &state,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "ATTACH DATABASE '/etc/passwd' AS escape".into(),
        },
    )
    .await;
    assert!(!attach.is_empty());
    let pragma = query(&state, ID, "PRAGMA foreign_keys").await;
    assert_eq!(pragma["rows"][0][0], 1);
    let rows = query(
        &state,
        ID,
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5000) SELECT i FROM n",
    )
    .await;
    assert_eq!(rows["rows"].as_array().unwrap().len(), 1000);
    assert_eq!(rows["truncated"], true);
}

fn migration(name: &str, sql: &str) -> tako_core::DatabaseMigration {
    tako_core::DatabaseMigration {
        name: name.into(),
        sql: sql.into(),
    }
}

async fn migrate(
    state: &ServerState,
    migrations: Vec<tako_core::DatabaseMigration>,
    dry_run: bool,
    app: Option<&str>,
) -> Response {
    state
        .handle_command(Command::MigrateDatabase {
            name: ID.into(),
            owner: "web".into(),
            migrations,
            dry_run,
            app: app.map(str::to_owned),
        })
        .await
}

async fn latest_snapshot(state: &ServerState) -> Value {
    let listed = ok(state, Command::ListDatabaseSnapshots { name: ID.into() }).await;
    let snapshots = listed["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 1);
    snapshots[0].clone()
}

#[tokio::test]
async fn migrations_apply_once_after_a_snapshot_of_what_they_change() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("migrate-bucket")).await;
    let migrations = vec![
        migration("0001_items.sql", "CREATE TABLE items (name TEXT);"),
        migration("0002_seed.sql", "INSERT INTO items VALUES ('first');"),
    ];
    let Response::Ok { data: preview } = migrate(&state, migrations.clone(), true, None).await
    else {
        panic!("a dry run succeeds");
    };
    assert_eq!(
        preview["pending"],
        json!(["0001_items.sql", "0002_seed.sql"])
    );
    assert!(
        error(
            &state,
            Command::QueryDatabase {
                name: ID.into(),
                sql: "SELECT * FROM items".into()
            }
        )
        .await
        .contains("no such table")
    );

    let Response::Ok { data: report } = migrate(&state, migrations.clone(), false, None).await
    else {
        panic!("migrations apply");
    };
    assert_eq!(
        report["applied"],
        json!(["0001_items.sql", "0002_seed.sql"])
    );
    assert_eq!(count(&state, ID).await, 1);
    let initial = latest_snapshot(&state).await;
    assert_eq!(initial["reason"], "migration");

    let mut more = migrations.clone();
    more.push(migration(
        "0003_more.sql",
        "INSERT INTO items VALUES ('second');",
    ));
    let Response::Ok { data: report } = migrate(&state, more.clone(), false, None).await else {
        panic!("the new migration applies");
    };
    assert_eq!(report["applied"], json!(["0003_more.sql"]));
    let next = latest_snapshot(&state).await;
    assert_eq!(next["reason"], "migration");
    assert_ne!(initial["id"], next["id"]);

    let Response::Ok { data: report } = migrate(&state, more, false, None).await else {
        panic!("nothing is pending");
    };
    assert_eq!(report["applied"], json!([]));
    assert_eq!(
        latest_snapshot(&state).await,
        next,
        "no new confirmation without pending migrations"
    );
}

#[tokio::test]
async fn deployers_migrate_only_their_own_apps_databases() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let migrations = vec![migration(
        "0001_items.sql",
        "CREATE TABLE items (name TEXT);",
    )];
    let Response::Error { message, .. } =
        migrate(&state, migrations.clone(), false, Some("web/production")).await
    else {
        panic!("an app that does not use the database is refused");
    };
    // Command responses are not printed: CodeQL treats them as secret-bearing (rust/cleartext-logging).
    assert!(
        message.contains("does not use database"),
        "the refusal names the missing grant"
    );

    ok(
        &state,
        Command::GrantDatabases {
            app: "web/production".into(),
            databases: vec![ID.into()],
            keep_existing: false,
        },
    )
    .await;
    let Response::Ok { .. } =
        migrate(&state, migrations.clone(), false, Some("web/production")).await
    else {
        panic!("the app's own migrations apply");
    };
    let Response::Error { message, .. } = state
        .handle_command(Command::MigrateDatabase {
            name: ID.into(),
            owner: "other".into(),
            migrations,
            dry_run: false,
            app: Some("web/production".into()),
        })
        .await
    else {
        panic!("another app's migrations are refused");
    };
    assert!(
        message.contains("cannot apply migrations of other"),
        "the refusal names the other app"
    );
}

#[tokio::test]
async fn reset_empties_a_database_after_a_safety_copy() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("reset-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('gone')").await;
    ok(
        &state,
        Command::ResetDatabase {
            name: ID.into(),
            owner: None,
            migrations: Vec::new(),
        },
    )
    .await;
    let missing = error(
        &state,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "SELECT * FROM items".into(),
        },
    )
    .await;
    assert!(
        missing.contains("no such table"),
        "the reset dropped the table"
    );
    assert_eq!(latest_snapshot(&state).await["reason"], "restore");
    ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    let saved = query(&state, ID, "SELECT name FROM items").await;
    assert_eq!(saved["rows"], json!([["gone"]]));
}

#[tokio::test]
async fn resets_apply_migrations_before_the_new_file_is_served() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('old')").await;
    let migration = |name: &str, sql: &str| tako_core::DatabaseMigration {
        name: name.into(),
        sql: sql.into(),
    };
    // A failing migration leaves the database as it was.
    let failed = error(
        &state,
        Command::ResetDatabase {
            name: ID.into(),
            owner: Some("shop".into()),
            migrations: vec![migration("0001_bad.sql", "CREATE TABLE")],
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(failed.contains("was not reset"), "{failed}");
    assert_eq!(count(&state, ID).await, 1);
    // Otherwise the database is replaced with one that already has its
    // schema.
    let reset = ok(
        &state,
        Command::ResetDatabase {
            name: ID.into(),
            owner: Some("shop".into()),
            migrations: vec![migration(
                "0001_items.sql",
                "CREATE TABLE items (name TEXT);",
            )],
        },
    )
    .await;
    assert_eq!(reset["applied"], json!(["0001_items.sql"]));
    assert_eq!(count(&state, ID).await, 0);
}

#[tokio::test]
async fn deleting_a_database_deletes_its_snapshots() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("delete-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    let store = crate::databases::backups::test_store("delete-bucket").unwrap();
    let objects = || async {
        use futures_util::TryStreamExt;
        store
            .list(None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len()
    };
    assert!(objects().await >= 2, "metadata and native archive objects");
    let deleted = ok(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    assert_eq!(deleted["warnings"], json!([]));
    // Only the fence that stops copies left elsewhere from publishing.
    assert_eq!(objects().await, 1);
}

#[tokio::test]
async fn deleting_a_copy_can_keep_the_snapshots_it_shares() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some("keep-bucket")).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    ok(
        &state,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    // A copy left behind by a move shares its snapshots with the copy that
    // replaced it, so deleting it must leave them.
    ok(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: true,
        },
    )
    .await;
    let store = crate::databases::backups::test_store("keep-bucket").unwrap();
    use futures_util::TryStreamExt;
    let objects: Vec<_> = store.list(None).try_collect().await.unwrap();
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
}

#[tokio::test]
async fn a_copy_left_by_a_move_stops_publishing_snapshots() {
    let (old_dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let old = state(&old_dir);
    old.open_databases(Some("server-a".into())).await.unwrap();
    create(&old, ID, Some("fence-bucket")).await;
    query(&old, ID, "CREATE TABLE items (name TEXT)").await;
    query(&old, ID, "INSERT INTO items VALUES ('moved')").await;
    let snapshot = |reason| Command::SnapshotDatabase {
        name: ID.into(),
        reason,
        app: None,
    };
    ok(&old, snapshot(SnapshotReason::Manual)).await;

    // The database moves while its old server is unreachable, so nobody
    // tells the old copy to stop.
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "fence-bucket").await;
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(key()),
        },
    )
    .await;
    assert_eq!(count(&new, ID).await, 1);

    // Back online, the old copy diverges but publishes nothing.
    query(&old, ID, "INSERT INTO items VALUES ('stale')").await;
    let refused = error(&old, snapshot(SnapshotReason::Manual)).await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(refused.contains("was moved to another server"), "{refused}");
    let listed = ok(&new, Command::ListDatabaseSnapshots { name: ID.into() }).await;
    let manual = listed["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|snapshot| snapshot["reason"] == "manual")
        .count();
    assert_eq!(manual, 1, "only the snapshot taken before the move");
    // The new copy still snapshots.
    query(&new, ID, "INSERT INTO items VALUES ('new')").await;
    ok(&new, snapshot(SnapshotReason::Manual)).await;
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    let names = query(&new, ID, "SELECT name FROM items ORDER BY rowid").await;
    assert_eq!(names["rows"], json!([["moved"], ["new"]]));
}

#[tokio::test]
async fn resuming_a_move_cannot_publish_the_former_homes_stale_data() {
    let temp = TempDir::new().unwrap();
    let target = state(&temp);
    target
        .open_databases(Some("server-a".into()))
        .await
        .unwrap();
    create(&target, ID, Some("former-home")).await;
    query(&target, ID, "CREATE TABLE stale (id INTEGER PRIMARY KEY)").await;
    ok(
        &target,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    assert!(
        !target
            .databases
            .database_dir(ID)
            .join("unrestored")
            .exists()
    );
    ok(
        &target,
        Command::ConfigureDatabaseBackup {
            name: ID.into(),
            backup: None,
            recovery_generation: None,
        },
    )
    .await;

    let resume = |generation: &str| Command::ConfigureDatabaseBackup {
        name: ID.into(),
        backup: Some(backup("resumed-move")),
        recovery_generation: Some(generation.into()),
    };
    let mismatch = error(&target, resume("00000000000000000000000000000000")).await;
    assert!(mismatch.contains("generation"));
    assert!(target.hosted_database(ID).unwrap().secrets.backup.is_none());

    ok(&target, resume(GENERATION)).await;
    crate::databases::backups::back_up(&target, ID).await;
    let failed = error(
        &target,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(key()),
        },
    )
    .await;
    assert!(failed.contains("No confirmed backup"), "{failed}");
}

#[tokio::test]
async fn a_recovery_target_cannot_seed_an_empty_archive() {
    for (engine, bucket) in [
        (tako_core::DatabaseEngine::Sql, "empty-sql-recovery"),
        (tako_core::DatabaseEngine::Kv, "empty-kv-recovery"),
    ] {
        let temp = TempDir::new().unwrap();
        let target = state(&temp);
        target
            .open_databases(Some("server-b".into()))
            .await
            .unwrap();
        ok(
            &target,
            Command::CreateDatabase {
                name: ID.into(),
                engine,
                generation: GENERATION.into(),
                backup_key_base64: key(),
                backup: Some(backup(bucket)),
                recovery: true,
            },
        )
        .await;

        // The first tick runs before the CLI requests a restore. It must
        // never create a revision-zero backup for the restore to select.
        crate::databases::backups::back_up(&target, ID).await;
        let failed = error(
            &target,
            Command::RestoreDatabase {
                name: ID.into(),
                target: DatabaseRestoreTarget::Latest,
                backup_key_base64: Some(key()),
            },
        )
        .await;
        assert!(failed.contains("No confirmed backup"));
        // A failed restore leaves the guard in place for retries.
        let refused = error(
            &target,
            Command::SnapshotDatabase {
                name: ID.into(),
                reason: SnapshotReason::Manual,
                app: None,
            },
        )
        .await;
        assert!(refused.contains("until it is restored"));
        let listed = ok(&target, Command::ListDatabaseSnapshots { name: ID.into() }).await;
        assert_eq!(listed["snapshots"], json!([]));
    }
}

#[tokio::test]
async fn a_new_copy_backs_up_nothing_until_it_is_restored() {
    let (old_dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let old = state(&old_dir);
    old.open_databases(Some("server-a".into())).await.unwrap();
    create(&old, ID, Some("move-target-bucket")).await;
    query(&old, ID, "CREATE TABLE items (name TEXT)").await;
    query(&old, ID, "INSERT INTO items VALUES ('moved')").await;
    ok(
        &old,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    // A move creates the copy, and the scheduler can reach it before the
    // restore lists the backups.
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "move-target-bucket").await;
    crate::databases::backups::back_up(&new, ID).await;
    let status = ok(
        &new,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a status string;
    // it carries no secrets.
    assert!(
        status["databases"][0]["backup"]["last_error"]
            .as_str()
            .is_some_and(|error| error.contains("until it is restored")),
        "{status}"
    );
    // Its empty database was not uploaded, so the archive still has the old copy.
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(key()),
        },
    )
    .await;
    assert_eq!(count(&new, ID).await, 1);
    // Restored, it backs up.
    query(&new, ID, "INSERT INTO items VALUES ('new')").await;
    ok(
        &new,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
}

#[tokio::test]
async fn a_copy_that_lost_the_database_cannot_change_the_confirmed_archive() {
    let (old_dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let old = state(&old_dir);
    old.open_databases(Some("server-a".into())).await.unwrap();
    create(&old, ID, Some("lost-bucket")).await;
    query(&old, ID, "CREATE TABLE items (name TEXT)").await;
    ok(
        &old,
        Command::SnapshotDatabase {
            name: ID.into(),
            reason: SnapshotReason::Manual,
            app: None,
        },
    )
    .await;
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "lost-bucket").await;
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(key()),
        },
    )
    .await;
    // The old copy, unreachable during the move, keeps taking writes.
    query(&old, ID, "INSERT INTO items VALUES ('stale')").await;
    crate::databases::backups::back_up(&old, ID).await;
    let status = ok(
        &old,
        Command::DatabaseStatus {
            name: Some(ID.into()),
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a status string;
    // it carries no secrets.
    assert!(
        status["databases"][0]["backup"]["last_error"]
            .as_str()
            .is_some_and(|error| error.contains("moved to another server")),
        "{status}"
    );
    // Neither the confirmation nor the encrypted archive may change.
    let store = crate::databases::backups::test_store("lost-bucket").unwrap();
    let contents = || async {
        use futures_util::TryStreamExt;
        store
            .list(None)
            .map_ok(|meta| (meta.location, meta.e_tag))
            .try_collect::<std::collections::BTreeMap<_, _>>()
            .await
            .unwrap()
    };
    let held = contents().await;
    for round in 0..3 {
        query(
            &old,
            ID,
            &format!("INSERT INTO items VALUES ('stale {round}')"),
        )
        .await;
        crate::databases::backups::back_up(&old, ID).await;
    }
    assert_eq!(contents().await, held);
    drop(old);
    let restarted = state(&old_dir);
    restarted
        .open_databases(Some("server-a".into()))
        .await
        .unwrap();
    crate::databases::backups::back_up(&restarted, ID).await;
    assert_eq!(contents().await, held);
}

#[tokio::test]
async fn a_failed_move_leaves_the_old_copy_snapshotting() {
    let (old_dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let old = state(&old_dir);
    old.open_databases(Some("server-a".into())).await.unwrap();
    create(&old, ID, Some("unfenced-bucket")).await;
    query(&old, ID, "CREATE TABLE items (name TEXT)").await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    ok(&old, snapshot()).await;
    // The new server claims the database, then fails to decrypt the
    // snapshot with the wrong key.
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "unfenced-bucket").await;
    error(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(BASE64.encode([9u8; 32])),
        },
    )
    .await;
    // The claim was given back: the holder names no server, so the old copy
    // still snapshots.
    let store = crate::databases::backups::test_store("unfenced-bucket").unwrap();
    let holder =
        object_store::path::Path::from(format!("_tako/databases/{ID}/{GENERATION}/holder"));
    let holder: serde_json::Value =
        serde_json::from_slice(&store.get(&holder).await.unwrap().bytes().await.unwrap()).unwrap();
    assert_eq!(holder["server"], "(none)");
    query(&old, ID, "INSERT INTO items VALUES ('later')").await;
    ok(&old, snapshot()).await;
}

#[tokio::test]
async fn deleting_a_database_fences_its_snapshots_from_a_copy_that_holds_them() {
    let (home_dir, target_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let home = state(&home_dir);
    home.open_databases(Some("server-a".into())).await.unwrap();
    create(&home, ID, Some("held-elsewhere-bucket")).await;
    query(&home, ID, "CREATE TABLE items (name TEXT)").await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    ok(&home, snapshot()).await;
    // A move restored a copy elsewhere, which now holds the snapshots, but
    // the network still names the first server (the move did not finish).
    let target = state(&target_dir);
    target
        .open_databases(Some("server-b".into()))
        .await
        .unwrap();
    create_recovery_target(&target, "held-elsewhere-bucket").await;
    ok(
        &target,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    // Deleting the database deletes its snapshots all the same, and the
    // copy that held them, unreachable for the rest of the delete,
    // publishes nothing afterwards.
    let deleted = ok(
        &home,
        Command::DeleteDatabase {
            generation: Some(GENERATION.into()),
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertions on command results;
    // these commands carry no secrets.
    assert_eq!(deleted["warnings"], json!([]), "{deleted}");
    let listed = ok(&target, Command::ListDatabaseSnapshots { name: ID.into() }).await;
    assert_eq!(listed["snapshots"], json!([]), "{listed}");
    query(&target, ID, "INSERT INTO items VALUES ('later')").await;
    let refused = error(&target, snapshot()).await;
    assert!(refused.contains("was deleted"), "{refused}");
}

#[tokio::test]
async fn a_copy_the_delete_could_not_reach_publishes_nothing_afterwards() {
    let (home_dir, stale_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let home = state(&home_dir);
    home.open_databases(Some("server-a".into())).await.unwrap();
    create(&home, ID, Some("deleted-fence-bucket")).await;
    query(&home, ID, "CREATE TABLE items (name TEXT)").await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    ok(&home, snapshot()).await;
    // A copy of the same database, such as one an unfinished move left on
    // a server that is offline while the database is deleted.
    let stale = state(&stale_dir);
    stale.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&stale, "deleted-fence-bucket").await;
    ok(
        &home,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    // Back online, it publishes nothing into the deleted history.
    query(&stale, ID, "CREATE TABLE later (name TEXT)").await;
    let refused = error(&stale, snapshot()).await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(refused.contains("was deleted"), "{refused}");
    let store = crate::databases::backups::test_store("deleted-fence-bucket").unwrap();
    let prefix = object_store::path::Path::from(format!("_tako/databases/{ID}/{GENERATION}"));
    let left: Vec<String> =
        futures_util::TryStreamExt::try_collect::<Vec<_>>(store.list(Some(&prefix)))
            .await
            .unwrap()
            .into_iter()
            .map(|meta| meta.location.to_string())
            .collect();
    assert_eq!(left.len(), 1, "only the fence remains: {left:?}");
    assert!(left[0].ends_with("/holder"), "{left:?}");
}

#[tokio::test]
async fn moves_resume_and_abandoned_moves_give_the_snapshots_back() {
    let (old_dir, new_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let old = state(&old_dir);
    old.open_databases(Some("server-a".into())).await.unwrap();
    create(&old, ID, Some("abandon-bucket")).await;
    query(&old, ID, "CREATE TABLE items (name TEXT)").await;
    let snapshot = || Command::SnapshotDatabase {
        name: ID.into(),
        reason: SnapshotReason::Manual,
        app: None,
    };
    ok(&old, snapshot()).await;
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "abandon-bucket").await;
    let restore = || Command::RestoreDatabase {
        name: ID.into(),
        target: DatabaseRestoreTarget::Latest,
        backup_key_base64: Some(key()),
    };
    ok(&new, restore()).await;
    // The status names the generation, so a retried move finds this copy
    // and restores it again instead of creating it.
    let status = ok(&new, Command::DatabaseStatus { name: None }).await;
    assert_eq!(status["databases"][0]["generation"], GENERATION);
    ok(&new, restore()).await;
    // The move is abandoned: removing the new copy gives the snapshots back,
    // so the copy the network still names takes them again.
    assert!(
        error(&old, snapshot())
            .await
            .contains("was moved to another server")
    );
    ok(
        &new,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: true,
        },
    )
    .await;
    query(&old, ID, "INSERT INTO items VALUES ('kept')").await;
    ok(&old, snapshot()).await;
}

#[tokio::test]
async fn a_create_that_fails_to_open_leaves_nothing_behind() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    // Something else already holds the name in the database host, so the
    // new database cannot be registered.
    let other = temp.path().join("other-database");
    tako_db::DatabaseHost::create(&other).unwrap();
    let id = tako_db::DatabaseId::parse(ID).unwrap();
    state.databases.host.register(id.clone(), other).unwrap();
    let failed = error(
        &state,
        Command::CreateDatabase {
            name: ID.into(),
            engine: tako_core::DatabaseEngine::Sql,
            generation: GENERATION.into(),
            backup_key_base64: key(),
            backup: None,
            recovery: false,
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(failed.contains("open database"), "{failed}");
    assert!(state.state_store.get_database(ID).unwrap().is_none());
    assert!(!state.databases.database_dir(ID).exists());
    // Once the obstacle is gone, the same name can be created.
    state.databases.host.unregister(&id).await.unwrap();
    create(&state, ID, None).await;
}

#[tokio::test]
async fn opening_databases_again_after_a_failure_retries() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    // The databases directory cannot be created while a file is in its place.
    let root = temp.path().join("databases");
    std::fs::write(&root, "").unwrap();
    assert!(state.open_databases(None).await.is_err());
    std::fs::remove_file(&root).unwrap();
    state.open_databases(None).await.unwrap();
    assert!(root.is_dir(), "the second call opened the databases");
}

#[tokio::test]
async fn only_bindings_to_this_server_count_for_its_copy() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    state.open_databases(Some("server-a".into())).await.unwrap();
    create(&state, ID, None).await;
    let binding = |server: &str| tako_core::DatabaseBinding {
        name: ID.into(),
        server: server.into(),
        peer_key: None,
        engine: tako_core::DatabaseEngine::Sql,
    };
    assert!(state.databases.binds_here(&binding("server-a"), ID));
    // The database moved: a binding to it on server-b leaves the copy here
    // unbound, so it can be removed and an app's deployer cannot migrate it.
    assert!(!state.databases.binds_here(&binding("server-b"), ID));
    assert!(!state.databases.binds_here(&binding("server-a"), "other"));
}

#[tokio::test]
async fn bindings_keep_their_token_only_for_the_same_home() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let binding = |server: &str| tako_core::DatabaseBinding {
        name: ID.into(),
        server: server.into(),
        peer_key: None,
        engine: tako_core::DatabaseEngine::Sql,
    };
    let previous = HashMap::from([(
        "main".to_owned(),
        crate::state_store::AppDatabase {
            binding: tako_core::DatabaseBinding {
                peer_key: Some("old-key".into()),
                ..binding("edge-a")
            },
            token: "old-token".into(),
        },
    )]);
    let config = crate::instances::ProjectConfig::default();
    let prepare = |server: &str| {
        state
            .databases
            .prepare_bindings(
                &previous,
                HashMap::from([("main".to_owned(), binding(server))]),
                &config,
            )
            .unwrap()
            .remove("main")
            .unwrap()
    };
    let same = prepare("edge-a");
    assert_eq!(same.token, "old-token");
    assert_eq!(same.binding.peer_key.as_deref(), Some("old-key"));
    // After the database moved, old and new instances need different tokens
    // so each reaches its own home during the rollout.
    let moved = prepare("edge-b");
    assert_ne!(moved.token, "old-token");
    assert_eq!(
        moved.binding.peer_key, None,
        "the old home's key is not reused"
    );
}

#[tokio::test]
async fn deploys_widen_grants_before_a_rollout_and_narrow_them_after() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    create(&state, "orders", None).await;
    let grant = |databases: &[&str], keep_existing| Command::GrantDatabases {
        app: "web/production".into(),
        databases: databases.iter().map(|d| (*d).to_owned()).collect(),
        keep_existing,
    };
    let granted = |state: &ServerState| {
        state.state_store.all_database_grants().unwrap()["web/production"]
            .databases
            .clone()
    };
    ok(&state, grant(&[ID], false)).await;
    // The new release binds orders instead; the running one still uses shop.
    let widened = ok(&state, grant(&["orders"], true)).await;
    assert_eq!(
        granted(&state),
        std::collections::BTreeSet::from([ID.to_owned(), "orders".to_owned()])
    );
    // Once the rollout succeeds, only what the new release uses remains,
    // under the same peer key.
    let narrowed = ok(&state, grant(&["orders"], false)).await;
    assert_eq!(
        granted(&state),
        std::collections::BTreeSet::from(["orders".to_owned()])
    );
    assert_eq!(widened["peer_key"], narrowed["peer_key"]);
}

#[tokio::test]
async fn interrupted_work_directories_are_removed_once_stale() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let root = state.databases.work_dir(ID);
    let staged = root.join("restore-left-behind/restored/data");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("main.db"), "partial").unwrap();
    let now = std::time::SystemTime::now();
    // A directory an operation may still be using stays.
    assert_eq!(
        crate::databases::work::remove_stale_work_dirs(&root, now),
        0
    );
    assert!(root.join("restore-left-behind").exists());
    let tomorrow = now + std::time::Duration::from_secs(25 * 60 * 60);
    assert_eq!(
        crate::databases::work::remove_stale_work_dirs(&root, tomorrow),
        1
    );
    assert!(!root.join("restore-left-behind").exists());
}

#[tokio::test]
async fn finishing_a_transfer_under_another_name_leaves_it_in_place() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    create(&state, "other", None).await;
    let bytes = b"0123456789".repeat(10);
    let upload = ok(
        &state,
        Command::BeginDatabaseImport {
            name: ID.into(),
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
        },
    )
    .await;
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    error(
        &state,
        Command::FinishDatabaseImport {
            name: "other".into(),
            upload_id: upload_id.clone(),
        },
    )
    .await;
    // The upload goes on under its own name.
    ok(
        &state,
        Command::DatabaseImportChunk {
            name: ID.into(),
            upload_id: upload_id.clone(),
            offset: 0,
            data_base64: BASE64.encode(&bytes),
        },
    )
    .await;
    let export = ok(&state, Command::BeginDatabaseExport { name: ID.into() }).await;
    let export_id = export["export_id"].as_str().unwrap().to_owned();
    error(
        &state,
        Command::FinishDatabaseExport {
            name: "other".into(),
            export_id: export_id.clone(),
        },
    )
    .await;
    ok(
        &state,
        Command::DatabaseExportChunk {
            name: ID.into(),
            export_id,
            offset: 0,
        },
    )
    .await;
}

#[tokio::test]
async fn transfers_still_receiving_chunks_keep_their_work_directory() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let bytes = b"0123456789".repeat(10);
    let upload = ok(
        &state,
        Command::BeginDatabaseImport {
            name: ID.into(),
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
        },
    )
    .await;
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    // The transfer started more than a day ago.
    let root = state.databases.work_dir(ID);
    let dirs: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
    assert_eq!(dirs.len(), 1);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60);
    std::fs::File::open(dirs[0].path())
        .unwrap()
        .set_modified(old)
        .unwrap();
    // A chunk arriving now marks it as in use.
    ok(
        &state,
        Command::DatabaseImportChunk {
            name: ID.into(),
            upload_id,
            offset: 0,
            data_base64: BASE64.encode(&bytes[..10]),
        },
    )
    .await;
    let now = std::time::SystemTime::now();
    assert_eq!(
        crate::databases::work::remove_stale_work_dirs(&root, now),
        0
    );
    assert!(dirs[0].path().exists());
}

#[tokio::test]
async fn a_database_a_deploy_is_binding_cannot_be_deleted() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let delete = || Command::DeleteDatabase {
        generation: None,
        name: ID.into(),
        keep_snapshots: false,
    };
    // A deploy has checked the database and is installing its binding.
    let pins = state.databases.pin([ID]).unwrap();
    let refused = error(&state, delete()).await;
    assert!(
        refused.contains("deploy that binds"),
        "the delete waits for the deploy"
    );
    assert!(
        state
            .databases
            .host
            .is_registered(&tako_db::DatabaseId::parse(ID).unwrap())
    );
    drop(pins);
    ok(&state, delete()).await;
    // A deploy that starts once the database is gone fails its own check.
    assert!(state.databases.pin([ID]).is_ok());
}

#[tokio::test]
async fn deleting_a_database_ends_its_transfers() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let bytes = b"0123456789".repeat(10);
    let upload = ok(
        &state,
        Command::BeginDatabaseImport {
            name: ID.into(),
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
        },
    )
    .await;
    let upload_id = upload["upload_id"].as_str().unwrap().to_owned();
    let export = ok(&state, Command::BeginDatabaseExport { name: ID.into() }).await;
    let export_id = export["export_id"].as_str().unwrap().to_owned();
    // Both hold disk space in the ledger snapshots and restores share.
    let size = state
        .databases
        .host
        .size_bytes(&tako_db::DatabaseId::parse(ID).unwrap())
        .unwrap();
    assert_eq!(
        state.databases.snapshot_space.reserved_bytes(),
        2 * bytes.len() as u64 + size
    );
    ok(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    assert_eq!(state.databases.snapshot_space.reserved_bytes(), 0);
    // A database of the same name created afterwards receives none of the
    // old transfers' chunks.
    create(&state, ID, None).await;
    let refused = error(
        &state,
        Command::DatabaseImportChunk {
            name: ID.into(),
            upload_id,
            offset: 0,
            data_base64: BASE64.encode(&bytes),
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertions on command error
    // strings; these commands carry no secrets.
    assert!(refused.contains("not found"), "{refused}");
    let refused = error(
        &state,
        Command::DatabaseExportChunk {
            name: ID.into(),
            export_id,
            offset: 0,
        },
    )
    .await;
    assert!(refused.contains("not found"), "{refused}");
}

#[tokio::test]
async fn a_database_being_deleted_cannot_be_granted() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let grant = || Command::GrantDatabases {
        app: "web/production".into(),
        databases: vec![ID.into()],
        keep_existing: false,
    };
    // A delete has checked the database and is revoking its grants.
    let deleting = state.databases.start_deleting(ID).unwrap();
    let refused = error(&state, grant()).await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(refused.contains("being deleted"), "{refused}");
    assert!(
        state
            .state_store
            .all_database_grants()
            .unwrap()
            .get("web/production")
            .is_none_or(|grant| grant.databases.is_empty())
    );
    drop(deleting);
    ok(&state, grant()).await;
}

#[tokio::test]
async fn a_delete_acts_only_on_the_generation_it_names() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    // The caller resolved an earlier database of this name.
    let refused = error(
        &state,
        Command::DeleteDatabase {
            generation: Some("an-earlier-generation".into()),
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(refused.contains("not the one asked for"), "{refused}");
    query(&state, ID, "SELECT 1").await;
    ok(
        &state,
        Command::DeleteDatabase {
            generation: Some(GENERATION.into()),
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
}

#[tokio::test]
async fn a_database_a_draining_release_still_binds_cannot_be_deleted() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    // A rollout from this database to another keeps the old set active
    // until old instances drain; the app's stored config has the new one.
    let old = std::collections::HashMap::from([(
        "main".to_owned(),
        crate::state_store::AppDatabase {
            binding: tako_core::DatabaseBinding {
                name: ID.into(),
                server: String::new(),
                peer_key: None,
                engine: tako_core::DatabaseEngine::Sql,
            },
            token: "old-instances".into(),
        },
    )]);
    let new = std::collections::HashMap::new();
    state
        .databases
        .apply_bindings("web/production", &[&old, &new]);
    let refused = error(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(refused.contains("web/production"), "{refused}");
    // Once the rollout commits, only the new set stays.
    state.databases.apply_bindings("web/production", &[&new]);
    ok(
        &state,
        Command::DeleteDatabase {
            generation: None,
            name: ID.into(),
            keep_snapshots: false,
        },
    )
    .await;
}

#[tokio::test]
async fn databases_that_failed_to_open_are_retried() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    state.open_databases(None).await.unwrap();
    create(&state, ID, None).await;
    let id = tako_db::DatabaseId::parse(ID).unwrap();
    // As if opening it had failed at startup.
    state.databases.host.unregister(&id).await.unwrap();
    assert!(!state.databases.host.is_registered(&id));
    state.retry_database_registration(ID).await;
    assert!(state.databases.host.is_registered(&id));
    query(&state, ID, "SELECT 1").await;
}

#[tokio::test]
async fn administrator_query_results_fit_through_the_management_relay() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    // About 12 MiB as JSON: under the app response limit, over what the
    // 16 MiB relay could return with its envelope.
    let refused = error(
        &state,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "SELECT randomblob(9 * 1024 * 1024)".into(),
        },
    )
    .await;
    assert!(
        refused.contains("larger than 8 MiB"),
        "refused as too large"
    );
    query(&state, ID, "SELECT randomblob(1024)").await;
}

#[tokio::test]
async fn container_sql_socket_is_pinned_to_the_app_and_checks_each_grant() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    async fn status(socket: &Path, token: &str) -> String {
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let body = r#"{"requests":[{"type":"execute","stmt":{"sql":"select 1"}}]}"#;
        let headers = format!(
            "POST /v3/pipeline HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(stream)
            .read_line(&mut line)
            .await
            .unwrap();
        line
    }

    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    let mut config = crate::instances::ProjectConfig {
        name: "web".into(),
        environment: "production".into(),
        ..Default::default()
    };
    let app = config.deployment_id();
    state.prepare_container_sdk(&mut config).unwrap();
    let socket = config.sdk_socket_dir.as_ref().unwrap().join("db.sock");
    let foreign = state
        .prepare_sdk_socket("other/production")
        .unwrap()
        .join("db.sock");
    let requested = HashMap::from([(
        "main".to_owned(),
        tako_core::DatabaseBinding {
            name: ID.into(),
            server: "local".into(),
            peer_key: None,
            engine: tako_core::DatabaseEngine::Sql,
        },
    )]);
    config.databases = state
        .databases
        .prepare_bindings(&HashMap::new(), requested.clone(), &config)
        .unwrap();
    state.databases.apply_bindings(&app, &[&config.databases]);
    let connections = crate::databases::container_connections(&config.databases);
    let connection = &connections["main"];
    assert_eq!(connection.url, "unix:///run/tako/db.sock");
    let token = &connection.auth_token;
    assert!(status(&socket, token).await.contains("200 OK"));
    assert!(status(&foreign, token).await.contains("401 Unauthorized"));
    let (release, _) = state
        .databases
        .begin_release(&app, &config, requested)
        .unwrap();
    let hook = &release["main"].auth_token;
    assert!(status(&socket, hook).await.contains("200 OK"));
    state.databases.end_release(&app);
    assert!(status(&socket, hook).await.contains("401 Unauthorized"));
    assert!(status(&socket, token).await.contains("200 OK"));
    state.databases.remove_bindings(&app);
    assert!(status(&socket, token).await.contains("401 Unauthorized"));
    state.retire_sdk_socket(&app).await;
    assert!(!socket.exists());
}
