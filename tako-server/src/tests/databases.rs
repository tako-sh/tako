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

fn move_command(activate: bool) -> Command {
    let generation = GENERATION.into();
    let source = "server-a".into();
    Command::RestoreDatabase {
        name: ID.into(),
        target: if activate {
            DatabaseRestoreTarget::ActivateMove { source, generation }
        } else {
            DatabaseRestoreTarget::PrepareMove { source, generation }
        },
        backup_key_base64: Some(key()),
    }
}

async fn handoff(state: &ServerState) {
    ok(
        state,
        Command::FenceDatabase {
            name: ID.into(),
            generation: GENERATION.into(),
            target: "server-b".into(),
        },
    )
    .await;
}

async fn reject_old_write(state: &ServerState) {
    error(
        state,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "INSERT INTO items VALUES ('stale')".into(),
        },
    )
    .await;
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
    assert!(root.join("postgres.json").is_file());
    assert!(!root.join("data/main.db").exists());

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
    assert_eq!(restored["restored"]["id"], first_id);
    assert_eq!(count(&state, ID).await, 1);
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
    let stale = store.get(&holder).await.unwrap();
    let version = object_store::UpdateVersion {
        e_tag: stale.meta.e_tag.clone(),
        version: stale.meta.version.clone(),
    };
    let payload = stale.bytes().await.unwrap();
    query(&state, ID, "INSERT INTO items VALUES (1)").await;
    ok(&state, restore()).await;
    // An upload dispatched before restore cannot publish its previous holder.
    assert!(
        store
            .put_opts(
                &holder,
                payload.into(),
                object_store::PutOptions {
                    mode: object_store::PutMode::Update(version),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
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
async fn replay_cannot_grant_or_use_application_sql() {
    let temp = TempDir::new().unwrap();
    let server = state(&temp);
    create(&server, ID, None).await;
    for app in [
        "web#channels",
        "web/production#channels",
        "web/production#release",
        "web/production#other#channels",
    ] {
        let grant = Command::GrantDatabases {
            app: app.into(),
            databases: vec![ID.into()],
            keep_existing: false,
        };
        assert!(!error(&server, grant).await.is_empty());
    }
    let config = ProjectConfig::default();
    let requested = HashMap::from([(
        "@channels".into(),
        tako_core::DatabaseBinding {
            name: ID.into(),
            server: "edge".into(),
            sql_gateways: vec![],
            peer_key: None,
            engine: tako_core::DatabaseEngine::Sql,
        },
    )]);
    assert!(
        server
            .databases
            .prepare_bindings(&HashMap::new(), requested.clone(), &config)
            .is_err()
    );
    assert!(
        server
            .databases
            .begin_release("web/production", &config, requested)
            .is_err()
    );
    assert!(server.state_store.all_database_grants().unwrap().is_empty());
    assert_eq!(query(&server, ID, "SELECT 1").await["rows"], json!([[1]]));
    ok(
        &server,
        Command::DeleteDatabase {
            name: ID.into(),
            generation: None,
            keep_snapshots: false,
        },
    )
    .await;
    server.stop_databases().await;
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
            .any(|meta| meta.location.as_ref() == format!("{prefix}/holder"))
    );
    let native = format!("{prefix}/moves/");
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
    let second = &second["snapshot"]["id"];
    assert_ne!(first["snapshot"]["id"], *second);
    assert_eq!(latest_snapshot(&state).await["id"], *second);
    let restored = ok(
        &state,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        },
    )
    .await;
    assert_eq!(restored["restored"]["id"], *second);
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
            .map(|snapshot| snapshot.id.clone())
    };
    let mut jobs = BackupJobs::new(4);
    schedule(&state, &mut jobs, true);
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
            schedule(&state, &mut jobs, true);
            if confirmed_revision().is_some_and(|revision| revision != before) {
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
    std::fs::create_dir(&staged).unwrap();
    std::fs::copy(path.join("postgres.json"), staged.join("postgres.json")).unwrap();
    std::fs::rename(&path, state.databases.database_dir(ID).join("previous")).unwrap();
    std::fs::rename(&staged, &path).unwrap();
    crate::databases::backups::back_up(&state, ID).await;
    assert!(latest_snapshot(&state).await["id"].is_string());
    assert!(
        !state.databases.database_dir(ID).join("unrestored").exists(),
        "the stale marker is cleared"
    );
}

#[tokio::test]
async fn a_reset_waits_for_its_safety_backup() {
    const BUCKET: &str = "outage-bucket";
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, Some(BUCKET)).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('before the reset')").await;
    crate::databases::backups::back_up(&state, ID).await;
    crate::databases::backups::set_down(BUCKET, true);
    let reset = || Command::ResetDatabase {
        generation: GENERATION.into(),
        force: false,
        name: ID.into(),
        owner: None,
        migrations: vec![],
    };
    assert!(error(&state, reset()).await.contains("back up"));
    assert_eq!(count(&state, ID).await, 1);
    crate::databases::backups::set_down(BUCKET, false);
    ok(&state, reset()).await;
    assert_eq!(latest_snapshot(&state).await["reason"], "restore");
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

    assert!(exported.starts_with(b"PGDMP"));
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
    assert_eq!(
        state.hosted_database(ID).unwrap().secrets.backup_key_base64,
        key()
    );

    // The replacement advances the same backup timeline.
    let before = latest_snapshot(&state).await;
    assert_eq!(before["reason"], "restore");
    crate::databases::backups::back_up(&state, ID).await;
    let after = latest_snapshot(&state).await;
    assert_eq!(after["reason"], "scheduled");
    assert_ne!(after["id"], before["id"]);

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
    assert!(refused.contains("pg_restore"));
    assert_eq!(latest_snapshot(&state).await["reason"], "restore");
    assert_eq!(query(&state, ID, names).await["rows"], expected);
}

#[tokio::test]
async fn deleting_a_database_revokes_its_grants() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    // A lost create or directory reply can be retried on the same home
    // without replacing the original database or its contents.
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    query(&state, ID, "INSERT INTO items VALUES ('preserved')").await;
    create(&state, ID, None).await;
    assert_eq!(count(&state, ID).await, 1);
    let duplicate = error(
        &state,
        Command::CreateDatabase {
            name: ID.into(),
            engine: tako_core::DatabaseEngine::Sql,
            generation: "c".repeat(32),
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
    query(&state, ID, "BEGIN").await;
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
    assert!(
        !error(
            &state,
            Command::QueryDatabase {
                name: ID.into(),
                sql: "CREATE ROLE forbidden".into()
            }
        )
        .await
        .is_empty()
    );
    let rows = query(&state, ID, "SELECT generate_series(1,5000)").await;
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
        .contains("does not exist")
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
async fn reset_checks_all_production_grants_and_the_confirmed_generation() {
    let temp = TempDir::new().unwrap();
    let state = state(&temp);
    create(&state, ID, None).await;
    query(&state, ID, "CREATE TABLE items (name TEXT)").await;
    ok(
        &state,
        Command::GrantDatabases {
            app: "other/production".into(),
            databases: vec![ID.into()],
            keep_existing: false,
        },
    )
    .await;
    let reset = |generation: &str, force| Command::ResetDatabase {
        name: ID.into(),
        generation: generation.into(),
        force,
        owner: None,
        migrations: vec![],
    };
    assert!(
        error(&state, reset(GENERATION, false))
            .await
            .contains("--force")
    );
    assert!(
        error(&state, reset("previous", true))
            .await
            .contains("replaced")
    );
    assert_eq!(count(&state, ID).await, 0);
    ok(&state, reset(GENERATION, true)).await;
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
            generation: GENERATION.into(),
            force: false,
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
        missing.contains("does not exist"),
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
            generation: GENERATION.into(),
            force: false,
            name: ID.into(),
            owner: Some("shop".into()),
            migrations: vec![migration("0001_bad.sql", "CREATE TABLE")],
        },
    )
    .await;
    // CodeQL[rust/cleartext-logging]: test-only assertion on a command error
    // string; these commands carry no secrets.
    assert!(failed.contains("0001_bad.sql"), "{failed}");
    assert_eq!(count(&state, ID).await, 1);
    // Otherwise the database is replaced with one that already has its
    // schema.
    let reset = ok(
        &state,
        Command::ResetDatabase {
            generation: GENERATION.into(),
            force: false,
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
    state.open_databases(Some("server-a".into())).await.unwrap();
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
    let next_dir = TempDir::new().unwrap();
    let next = self::state(&next_dir);
    next.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&next, "keep-bucket").await;
    ok(&next, move_command(false)).await;
    handoff(&state).await;
    ok(&next, move_command(true)).await;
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
            .any(|meta| meta.location.as_ref().ends_with("/snapshot/manifest"))
    );
    assert!(
        objects
            .iter()
            .any(|meta| meta.location.as_ref().contains("/snapshot/"))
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

    // A destination cannot take over while the source is still writable.
    let new = state(&new_dir);
    new.open_databases(Some("server-b".into())).await.unwrap();
    create_recovery_target(&new, "fence-bucket").await;
    let denied = error(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::Latest,
            backup_key_base64: Some(key()),
        },
    )
    .await;
    assert!(denied.contains("Fence the current"));
    assert_eq!(ok(&new, move_command(false)).await["needs_fence"], true);
    handoff(&old).await;
    handoff(&old).await;
    reject_old_write(&old).await;
    assert_eq!(ok(&new, move_command(false)).await["needs_fence"], false);
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::ActivateMove {
                source: "server-a".into(),
                generation: GENERATION.into(),
            },
            backup_key_base64: Some(key()),
        },
    )
    .await;
    assert_eq!(count(&new, ID).await, 1);

    reject_old_write(&old).await;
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
    let names = query(&new, ID, "SELECT name FROM items ORDER BY name").await;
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
    ok(&new, move_command(false)).await;
    handoff(&old).await;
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
            .is_some_and(|error| error.contains("being moved")),
        "{status}"
    );
    // Its empty database was not uploaded, so the archive still has the old copy.
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::ActivateMove {
                source: "server-a".into(),
                generation: GENERATION.into(),
            },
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
    ok(&new, move_command(false)).await;
    handoff(&old).await;
    ok(
        &new,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::ActivateMove {
                source: "server-a".into(),
                generation: GENERATION.into(),
            },
            backup_key_base64: Some(key()),
        },
    )
    .await;
    reject_old_write(&old).await;
    old.databases
        .host
        .mark_changed(&tako_db::DatabaseId::parse(ID).unwrap());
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
    for _ in 0..3 {
        reject_old_write(&old).await;
        crate::databases::backups::back_up(&old, ID).await;
    }
    assert_eq!(contents().await, held);
    drop(old);
    let restarted = state(&old_dir);
    restarted
        .open_databases(Some("server-a".into()))
        .await
        .unwrap();
    reject_old_write(&restarted).await;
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
    // An unapproved target must leave the original writer active.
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
    // Ownership is established with the first backup.
    let store = crate::databases::backups::test_store("unfenced-bucket").unwrap();
    let holder =
        object_store::path::Path::from(format!("_tako/databases/{ID}/{GENERATION}/holder"));
    let holder: serde_json::Value =
        serde_json::from_slice(&store.get(&holder).await.unwrap().bytes().await.unwrap()).unwrap();
    assert_eq!(holder["server"], "server-a");
    // The manifest still exists when a data part is missing. Neither
    // prepare nor an out-of-order fence may take down the original.
    let part = object_store::path::Path::from(format!(
        "_tako/databases/{ID}/{GENERATION}/moves/{}/snapshot/0",
        holder["suffix"].as_str().unwrap()
    ));
    store.delete(&part).await.unwrap();
    error(&new, move_command(false)).await;
    let fence = || Command::FenceDatabase {
        name: ID.into(),
        generation: GENERATION.into(),
        target: "server-b".into(),
    };
    assert!(error(&old, fence()).await.contains("not restored"));
    query(&old, ID, "INSERT INTO items VALUES ('later')").await;
    ok(&old, snapshot()).await;
    ok(&new, move_command(false)).await;
    error(&new, move_command(true)).await;
    error(
        &new,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "SELECT 1".into(),
        },
    )
    .await;
    // A newer confirmed snapshot invalidates the earlier preparation.
    ok(&old, snapshot()).await;
    assert!(error(&old, fence()).await.contains("not restored"));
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
    ok(&target, move_command(false)).await;
    handoff(&home).await;
    ok(
        &target,
        Command::RestoreDatabase {
            name: ID.into(),
            target: DatabaseRestoreTarget::ActivateMove {
                source: "server-a".into(),
                generation: GENERATION.into(),
            },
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
    let write = error(
        &stale,
        Command::QueryDatabase {
            name: ID.into(),
            sql: "CREATE TABLE later (name TEXT)".into(),
        },
    )
    .await;
    assert!(write.contains("unavailable during a move"));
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
async fn stale_directory_cannot_delete_the_activated_writer_as_an_old_copy() {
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
    ok(&new, move_command(false)).await;
    handoff(&old).await;
    let restore = || Command::RestoreDatabase {
        name: ID.into(),
        target: DatabaseRestoreTarget::ActivateMove {
            source: "server-a".into(),
            generation: GENERATION.into(),
        },
        backup_key_base64: Some(key()),
    };
    ok(&new, restore()).await;
    // A lost activation reply must never cause another restore over writes
    // that already reached the replacement.
    query(&new, ID, "CREATE TABLE after_move (id INTEGER)").await;
    query(&new, ID, "INSERT INTO after_move VALUES (42)").await;
    let status = ok(&new, Command::DatabaseStatus { name: None }).await;
    assert_eq!(status["databases"][0]["generation"], GENERATION);
    ok(&new, move_command(false)).await;
    ok(&new, restore()).await;
    assert_eq!(
        query(&new, ID, "SELECT id FROM after_move").await["rows"],
        json!([[42]])
    );
    // Abandoning a move must never re-enable a stale copy.
    assert!(
        error(&old, snapshot())
            .await
            .contains("was moved to another server")
    );
    let refused = error(
        &new,
        Command::DeleteDatabase {
            generation: Some(GENERATION.into()),
            name: ID.into(),
            keep_snapshots: true,
        },
    )
    .await;
    assert!(refused.contains("active database"));
    assert_eq!(
        query(&new, ID, "SELECT id FROM after_move").await["rows"],
        json!([[42]])
    );
    ok(&new, snapshot()).await;
    reject_old_write(&old).await;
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
        sql_gateways: vec![],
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
        sql_gateways: vec![],
        peer_key: None,
        engine: tako_core::DatabaseEngine::Sql,
    };
    let previous = HashMap::from([(
        "main".to_owned(),
        crate::state_store::AppDatabase {
            binding: tako_core::DatabaseBinding {
                sql_gateways: vec![],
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
    // A PostgreSQL cluster can grow during pg_dump. The ledger now holds
    // the exact exported bytes alongside the import and its staging copy.
    let size = export["size_bytes"].as_u64().unwrap();
    assert!(size > 0);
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
                sql_gateways: vec![],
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
            sql: "SELECT repeat('x', 9 * 1024 * 1024)::bytea".into(),
        },
    )
    .await;
    assert!(refused.contains("response limit"), "refused as too large");
    query(&state, ID, "SELECT repeat('x',1024)::bytea").await;
}

pub(super) async fn postgres_query_succeeds(socket: &Path, token: &str) -> bool {
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let Ok((client, connection)) = tokio_postgres::Config::new()
        .user("tako")
        .dbname("tako")
        .password(token)
        .ssl_mode(tokio_postgres::config::SslMode::Disable)
        .connect_raw(stream, tokio_postgres::NoTls)
        .await
    else {
        return false;
    };
    tokio::spawn(connection);
    client.simple_query("SELECT 1").await.is_ok()
}

#[tokio::test]
async fn container_sql_socket_is_pinned_to_the_app_and_checks_each_grant() {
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
            sql_gateways: vec![],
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
    let gateway = crate::databases::gateway::Gateway::new(temp.path());
    let refresh = || gateway.publish(state.databases.sql_routes()).unwrap();
    refresh();
    assert!(postgres_query_succeeds(&socket, token).await);
    assert!(!postgres_query_succeeds(&foreign, token).await);
    let candidate = crate::databases::gateway::Gateway::new(temp.path());
    candidate.publish(state.databases.sql_routes()).unwrap();
    assert!(postgres_query_succeeds(&socket, token).await);
    drop(candidate);
    tokio::task::yield_now().await;
    gateway.reclaim();
    assert!(postgres_query_succeeds(&socket, token).await);
    let (release, _) = state
        .databases
        .begin_release(&app, &config, requested)
        .unwrap();
    let hook = &release["main"].auth_token;
    refresh();
    assert!(postgres_query_succeeds(&socket, hook).await);
    state.databases.end_release(&app);
    refresh();
    assert!(!postgres_query_succeeds(&socket, hook).await);
    assert!(postgres_query_succeeds(&socket, token).await);
    state.databases.remove_bindings(&app);
    refresh();
    assert!(!postgres_query_succeeds(&socket, token).await);
    state.retire_sdk_socket(&app).await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn agent_restart_preserves_sql_transaction_and_new_logins_until_revoked() {
    let temp = TempDir::new().unwrap();
    let first = state(&temp);
    first.open_databases(None).await.unwrap();
    create(&first, ID, None).await;
    let app = "editor/production";
    let token = tako_db::generate_token();
    let bindings = HashMap::from([(
        "main".into(),
        crate::state_store::AppDatabase {
            token: token.clone(),
            binding: tako_core::DatabaseBinding {
                name: ID.into(),
                server: "local".into(),
                sql_gateways: vec![],
                peer_key: None,
                engine: tako_core::DatabaseEngine::Sql,
            },
        },
    )]);
    let socket = first.prepare_sdk_socket(app).unwrap().join("db.sock");
    first.databases.apply_bindings(app, &[&bindings]);
    crate::proxy_feed::listen(first.clone()).await.unwrap();
    let view = crate::proxy_feed::View::new(temp.path());
    view.subscribe().await.unwrap();
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (client, connection) = tokio_postgres::Config::new()
        .user("tako")
        .dbname("tako")
        .password(&token)
        .ssl_mode(tokio_postgres::config::SslMode::Disable)
        .connect_raw(stream, tokio_postgres::NoTls)
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    client
        .batch_execute("BEGIN; CREATE TEMP TABLE counter(n int); INSERT INTO counter VALUES (41)")
        .await
        .unwrap();
    first.shutdown_runtime().await;
    tokio::time::sleep(std::time::Duration::from_millis(650)).await;
    assert!(postgres_query_succeeds(&socket, &token).await);
    client
        .batch_execute("UPDATE counter SET n = n + 1")
        .await
        .unwrap();
    let next = state(&temp);
    next.open_databases(None).await.unwrap();
    next.prepare_sdk_socket(app).unwrap();
    next.databases.apply_bindings(app, &[&bindings]);
    crate::proxy_feed::listen(next.clone()).await.unwrap();
    next.proxy_progress.wait_for_proxy().await.unwrap();
    let value: i32 = client
        .query_one("SELECT n FROM counter", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(value, 42);
    client.batch_execute("COMMIT").await.unwrap();
    next.databases.remove_bindings(app);
    next.proxy_progress.wait_for_proxy().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), connection)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(!postgres_query_succeeds(&socket, &token).await);
    // The proxy must release its lock before an identity can be replaced.
    let id = tako_db::DatabaseId::parse(ID).unwrap();
    let _guard = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        next.databases.host.pause(&id, "restore"),
    )
    .await
    .unwrap()
    .unwrap();
}
