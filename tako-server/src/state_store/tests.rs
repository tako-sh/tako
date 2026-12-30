use super::*;
use crate::instances::ProjectConfig;
use std::collections::HashMap;
use tako_core::UpgradeMode;
use tempfile::TempDir;

const TEST_KEY: [u8; 32] = [0xAA; 32];

#[test]
fn drain_survives_reopen_and_upgrade_mode_changes() {
    let (temp, store) = temp_store();

    assert!(!store.drain_requested().unwrap());
    store.set_drain_requested(true).unwrap();
    store.set_server_mode(UpgradeMode::Upgrading).unwrap();
    store.set_server_mode(UpgradeMode::Normal).unwrap();
    drop(store);
    let store = StateStore::open(temp.path().join("state.redb"), TEST_KEY).unwrap();

    assert!(store.drain_requested().unwrap());
    store.set_drain_requested(false).unwrap();
    drop(store);
    let store = StateStore::open(temp.path().join("state.redb"), TEST_KEY).unwrap();

    assert!(!store.drain_requested().unwrap());
}

#[test]
fn repeated_initialization_preserves_existing_apps_and_upgrade_mode() {
    let (_temp, store) = temp_store();

    store
        .upsert_app(&sample_config(), &["demo.test".into()])
        .unwrap();
    store.set_server_mode(UpgradeMode::Upgrading).unwrap();

    let store = StateStore::open(store.path.clone(), TEST_KEY).unwrap();
    assert!(!store.drain_requested().unwrap());
    assert_eq!(store.load_apps().unwrap().len(), 1);
    assert_eq!(store.server_mode().unwrap(), UpgradeMode::Upgrading);
    store.set_drain_requested(true).unwrap();

    let store = StateStore::open(store.path.clone(), TEST_KEY).unwrap();
    assert!(store.drain_requested().unwrap());
}

fn temp_store() -> (TempDir, StateStore) {
    let temp = TempDir::new().unwrap();
    let store = StateStore::open(temp.path().join("state.redb"), TEST_KEY).unwrap();
    (temp, store)
}

#[test]
fn drain_write_times_out_while_another_store_holds_the_writer() {
    let (_dir, primary) = temp_store();
    let contender = StateStore::open(primary.path.clone(), TEST_KEY).unwrap();
    let held = primary.db.begin_write().unwrap();
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let contender = &contender;
        scope.spawn(move || {
            let start = Instant::now();
            let result = contender.request_drain_until(1234);
            send.send((result, start.elapsed())).unwrap();
        });
        let attempt = receive.recv_timeout(WRITE_LOCK_TIMEOUT + Duration::from_secs(10));
        drop(held);
        let (result, elapsed) = attempt.expect("drain must return while the writer is still held");
        assert!(
            matches!(result, Err(StateStoreError::Storage(message)) if message.contains("timed out"))
        );
        assert!(elapsed >= WRITE_LOCK_TIMEOUT);
    });
    assert!(!primary.drain_requested().unwrap());
    contender.request_drain_until(1234).unwrap();
    assert_eq!(primary.drain_deadline_unix_ms().unwrap(), 1234);
}

#[test]
fn state_database_is_private_to_service_user() {
    use std::os::unix::fs::PermissionsExt;
    let (_temp, store) = temp_store();

    assert_eq!(
        std::fs::metadata(store.path.as_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

fn sample_config() -> ProjectConfig {
    ProjectConfig {
        name: "my-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        min_instances: 2,
        max_instances: 4,
        ..Default::default()
    }
}

#[test]
fn init_creates_schema() {
    let (_temp, store) = temp_store();
    schema::validate(&store.db.begin_read().unwrap()).unwrap();
}

#[test]
fn upsert_and_load_round_trip() {
    let (_temp, store) = temp_store();

    let mut cfg = sample_config();
    cfg.source_ip = tako_core::SourceIpMode::TrustedProxy;
    let routes = vec![
        "api.example.com".to_string(),
        "example.com/api/*".to_string(),
    ];
    store.upsert_app(&cfg, &routes).unwrap();

    let apps = store.load_apps().unwrap();
    assert_eq!(apps.len(), 1);

    let app = &apps[0];
    assert_eq!(app.config.name, "my-app");
    assert_eq!(app.config.environment, "production");
    assert_eq!(app.config.version, "v1");
    // env_vars and secrets are loaded from files by the caller after restore
    assert!(app.config.env_vars.is_empty());
    assert!(app.config.secrets.is_empty());
    assert_eq!(app.config.min_instances, 2);
    assert_eq!(app.config.max_instances, 4);
    assert_eq!(app.config.source_ip, tako_core::SourceIpMode::TrustedProxy);
    assert_eq!(
        app.routes,
        vec![
            "api.example.com".to_string(),
            "example.com/api/*".to_string()
        ]
    );
}

#[test]
fn only_uncommitted_projects_can_abandon_history() {
    let (_temp, store) = temp_store();
    let cfg = sample_config();
    let app = cfg.deployment_id();
    assert!(store.history_unowned(&app).unwrap());
    store.upsert_app(&cfg, &[]).unwrap();
    assert!(!store.history_unowned(&app).unwrap());
    assert!(store.history_unowned("my-app/staging").unwrap());
    store.delete_app(&cfg.name, &cfg.environment).unwrap();
    assert!(!store.history_unowned(&app).unwrap());
    store.finish_delete(&app).unwrap();
    assert!(store.history_unowned(&app).unwrap());
}

#[test]
fn delete_app_removes_only_its_own_releases() {
    let (_temp, store) = temp_store();

    let cfg = sample_config();
    let routes = vec!["api.example.com".to_string()];
    store.upsert_app(&cfg, &routes).unwrap();
    let next_release = ProjectConfig {
        version: "v2".into(),
        ..cfg.clone()
    };
    let other_env = ProjectConfig {
        environment: "production-canary".into(),
        ..cfg.clone()
    };
    store.upsert_app(&next_release, &routes).unwrap();
    store.upsert_app(&other_env, &routes).unwrap();

    store.delete_app("my-app", "production").unwrap();
    assert!(store.deleting(&cfg.deployment_id()).unwrap());
    assert!(!store.deleting(&other_env.deployment_id()).unwrap());
    assert!(store.upsert_app(&cfg, &routes).is_err());
    store.delete_app("my-app", "production").unwrap();
    store.finish_delete(&cfg.deployment_id()).unwrap();
    assert!(!store.deleting(&cfg.deployment_id()).unwrap());

    let apps = store.load_apps().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].config.deployment_id(), other_env.deployment_id());
    for version in ["v1", "v2"] {
        assert!(
            store
                .release_routing(&cfg.deployment_id(), version)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        store
            .release_routing(&other_env.deployment_id(), "v1")
            .unwrap()
            .is_some()
    );
}

#[test]
fn server_mode_defaults_to_normal() {
    let (_temp, store) = temp_store();

    assert_eq!(store.server_mode().unwrap(), UpgradeMode::Normal);
}

#[test]
fn server_mode_round_trip_persists() {
    let (_temp, store) = temp_store();

    store.set_server_mode(UpgradeMode::Upgrading).unwrap();
    assert_eq!(store.server_mode().unwrap(), UpgradeMode::Upgrading);

    // Verify persistence across new connection/process.
    let reopened = StateStore::open(store.path.clone(), TEST_KEY).unwrap();

    assert_eq!(reopened.server_mode().unwrap(), UpgradeMode::Upgrading);

    reopened.set_server_mode(UpgradeMode::Normal).unwrap();
    assert_eq!(reopened.server_mode().unwrap(), UpgradeMode::Normal);
}

#[test]
fn upgrade_lock_is_single_owner() {
    let (_temp, store) = temp_store();

    assert!(store.try_acquire_upgrade_lock("controller-a").unwrap());
    assert!(!store.try_acquire_upgrade_lock("controller-b").unwrap());
    assert!(store.try_acquire_upgrade_lock("controller-a").unwrap());
}

#[test]
fn upgrade_lock_release_requires_owner() {
    let (_temp, store) = temp_store();

    assert!(store.try_acquire_upgrade_lock("controller-a").unwrap());

    assert!(!store.release_upgrade_lock("controller-b").unwrap());
    assert_eq!(store.server_mode().unwrap(), UpgradeMode::Upgrading);
    assert!(store.release_upgrade_lock("controller-a").unwrap());
    assert_eq!(store.server_mode().unwrap(), UpgradeMode::Normal);
    assert!(store.try_acquire_upgrade_lock("controller-b").unwrap());
}

#[test]
fn upgrade_lock_force_acquires_stale_lock() {
    let (_temp, store) = temp_store();

    assert!(store.try_acquire_upgrade_lock("controller-a").unwrap());

    // Backdate the lock to make it stale.
    let stale_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - StateStore::UPGRADE_LOCK_STALE_SECS
        - 1;
    store
        .write(|tx| {
            tx.open_table(schema::LOCK)?
                .insert((), ("controller-a", stale_time))?;
            Ok(())
        })
        .unwrap();

    // A different owner can now force-acquire the stale lock.
    assert!(store.try_acquire_upgrade_lock("controller-b").unwrap());
    assert_eq!(
        store.upgrade_lock_owner().unwrap().as_deref(),
        Some("controller-b")
    );
}

#[test]
fn upgrade_lock_owner_cleared_allows_new_owner() {
    let (_temp, store) = temp_store();

    // Simulate: owner-a acquires lock then crashes (no release).
    assert!(store.try_acquire_upgrade_lock("owner-a").unwrap());
    assert_eq!(
        store.upgrade_lock_owner().unwrap().as_deref(),
        Some("owner-a")
    );

    // Manual cleanup (as server startup would do): read owner, release.
    if let Some(owner) = store.upgrade_lock_owner().unwrap() {
        assert!(store.release_upgrade_lock(&owner).unwrap());
    }

    // New owner can acquire immediately without waiting for stale timeout.
    assert!(store.try_acquire_upgrade_lock("owner-b").unwrap());
    assert_eq!(
        store.upgrade_lock_owner().unwrap().as_deref(),
        Some("owner-b")
    );
}

#[test]
fn set_and_get_secrets_round_trip() {
    let (_temp, store) = temp_store();

    let secrets = HashMap::from([
        ("API_KEY".to_string(), "secret123".to_string()),
        ("DB_URL".to_string(), "postgresql://db".to_string()),
    ]);
    store.set_secrets("my-app", &secrets).unwrap();

    let loaded = store.get_secrets("my-app").unwrap();
    assert_eq!(loaded.get("API_KEY"), Some(&"secret123".to_string()));
    assert_eq!(loaded.get("DB_URL"), Some(&"postgresql://db".to_string()));
}

#[test]
fn get_secrets_returns_empty_when_not_set() {
    let (_temp, store) = temp_store();

    let loaded = store.get_secrets("nonexistent").unwrap();
    assert!(loaded.is_empty());
}

#[test]
fn set_secrets_overwrites_previous() {
    let (_temp, store) = temp_store();

    let secrets1 = HashMap::from([("KEY".to_string(), "value1".to_string())]);
    store.set_secrets("my-app", &secrets1).unwrap();

    let secrets2 = HashMap::from([("KEY".to_string(), "value2".to_string())]);
    store.set_secrets("my-app", &secrets2).unwrap();

    let loaded = store.get_secrets("my-app").unwrap();
    assert_eq!(loaded.get("KEY"), Some(&"value2".to_string()));
}

#[test]
fn delete_secrets_removes_app_secrets() {
    let (_temp, store) = temp_store();

    let secrets = HashMap::from([("KEY".to_string(), "value".to_string())]);
    store.set_secrets("my-app", &secrets).unwrap();

    store.delete_secrets("my-app").unwrap();

    let loaded = store.get_secrets("my-app").unwrap();
    assert!(loaded.is_empty());
}

#[test]
fn secrets_are_encrypted_at_rest() {
    let (_temp, store) = temp_store();

    let secrets = HashMap::from([("API_KEY".to_string(), "supersecret".to_string())]);
    store.set_secrets("my-app", &secrets).unwrap();

    let tx = store.db.begin_read().unwrap();
    let table = tx.open_table(schema::SECRETS).unwrap();
    let raw = table.get("my-app").unwrap().unwrap();
    let raw_str = String::from_utf8_lossy(raw.value());
    assert!(!raw_str.contains("supersecret"));
    assert!(!raw_str.contains("API_KEY"));
}

#[test]
fn secrets_encrypted_with_wrong_key_cannot_be_read() {
    let temp = TempDir::new().unwrap();
    let db_path = temp.path().join("state.redb");

    let store1 = StateStore::open(db_path.clone(), [0x11; 32]).unwrap();

    let secrets = HashMap::from([("KEY".to_string(), "value".to_string())]);
    store1.set_secrets("my-app", &secrets).unwrap();

    let store2 = StateStore::open(db_path, [0x22; 32]).unwrap();

    assert!(store2.get_secrets("my-app").is_err());
}

#[test]
fn incompatible_schema_is_rejected_without_modifying_its_data() {
    for version in [-1, 1, i32::MAX] {
        let (_temp, store) = temp_store();
        store
            .write(|tx| {
                tx.open_table(schema::FORMAT)?.insert((), version)?;
                tx.open_table(schema::PENDING)?.insert("app", "keep")?;
                Ok(())
            })
            .unwrap();
        let path = store.path.clone();
        drop(store);
        assert!(
            matches!(StateStore::open(path.clone(), TEST_KEY), Err(StateStoreError::UnsupportedSchemaVersion { found }) if found == version)
        );
        let tx = read_only(&path).unwrap().begin_read().unwrap();
        assert_eq!(
            tx.open_table(schema::FORMAT)
                .unwrap()
                .get(())
                .unwrap()
                .unwrap()
                .value(),
            version
        );
        assert_eq!(
            tx.open_table(schema::PENDING)
                .unwrap()
                .get("app")
                .unwrap()
                .unwrap()
                .value(),
            "keep"
        );
    }
}

#[test]
fn load_or_create_device_key_generates_and_persists() {
    let temp = TempDir::new().unwrap();
    let key_path = temp.path().join("secret.key");

    let key1 = load_or_create_device_key(&key_path).unwrap();
    let key2 = load_or_create_device_key(&key_path).unwrap();
    assert_eq!(key1, key2);

    let raw = std::fs::read(&key_path).unwrap();
    assert_eq!(raw.len(), 32);
}

#[test]
#[cfg(unix)]
fn load_or_create_device_key_sets_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let key_path = temp.path().join("secret.key");

    load_or_create_device_key(&key_path).unwrap();

    let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn drain_deadline_is_shared_by_reopened_store() {
    let (dir, store) = temp_store();

    store.set_drain_requested(true).unwrap();
    assert!(store.drain_requested().unwrap());
    assert_eq!(store.drain_deadline_unix_ms().unwrap(), 0);
    store.request_drain_until(1_800_000_123_456).unwrap();
    let other = StateStore::open(dir.path().join("state.redb"), TEST_KEY).unwrap();
    assert!(other.drain_requested().unwrap());
    assert_eq!(other.drain_deadline_unix_ms().unwrap(), 1_800_000_123_456);
    other.set_drain_requested(false).unwrap();
    assert!(!store.drain_requested().unwrap());
    assert_eq!(store.drain_deadline_unix_ms().unwrap(), 0);
}

#[test]
fn drain_activity_requires_every_independent_holder_to_release() {
    let (dir, store) = temp_store();

    let first = store.try_drain_activity(false).unwrap().unwrap();
    let path = dir.path().join("state.redb");
    let second = std::thread::spawn(move || {
        let store = StateStore::open(path, TEST_KEY).unwrap();
        store.try_drain_activity(false).unwrap().unwrap()
    })
    .join()
    .unwrap();
    assert!(store.try_drain_activity(true).unwrap().is_none());
    drop(first);
    assert!(store.try_drain_activity(true).unwrap().is_none());
    drop(second);
    let exclusive = store.try_drain_activity(true).unwrap().unwrap();
    assert!(store.try_drain_activity(false).unwrap().is_none());
    drop(exclusive);
    assert!(store.try_drain_activity(false).unwrap().is_some());
}

#[test]
fn drain_operation_serializes_without_blocking_activity_cleanup() {
    let (_dir, store) = temp_store();

    let operation = store.try_drain_operation().unwrap().unwrap();
    assert!(store.try_drain_operation().unwrap().is_none());
    let activity = store.try_drain_activity(false).unwrap().unwrap();
    drop(activity);
    assert!(store.try_drain_activity(true).unwrap().is_some());
    drop(operation);
    assert!(store.try_drain_operation().unwrap().is_some());
}

#[test]
fn drain_leases_reject_links_and_nonprivate_files() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (dir, store) = temp_store();

    let path = dir.path().join("drain-activity.lock");
    let target = dir.path().join("target");
    std::fs::write(&target, b"").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &path).unwrap();
    assert!(store.try_drain_activity(false).is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::hard_link(&target, &path).unwrap();
    assert!(store.try_drain_activity(false).is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.try_drain_activity(false).is_err());
}

impl StateStore {
    pub(crate) fn fail_app_commits(&self, fail: bool) {
        self.fail_app_commit
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn remove_drain_state(&self) {
        self.write(|tx| {
            tx.open_table(schema::DRAIN)?.remove(())?;
            Ok(())
        })
        .unwrap();
    }

    pub(crate) fn restore_drain_state(&self) {
        self.write(|tx| {
            tx.open_table(schema::DRAIN)?.insert((), (false, 0))?;
            Ok(())
        })
        .unwrap();
    }

    pub(crate) fn corrupt_secrets(&self, app: &str) {
        self.write(|tx| {
            tx.open_table(schema::SECRETS)?.insert(app, &[0u8][..])?;
            Ok(())
        })
        .unwrap();
    }

    pub(crate) fn remove_bindings_table(&self) {
        self.write(|tx| {
            tx.delete_table(schema::BINDINGS)?;
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn fresh_server_starts_with_an_empty_app_registry() {
    let (_dir, store) = temp_store();
    assert!(store.load_apps().unwrap().is_empty());
}

#[test]
fn primary_and_contender_share_upgrade_state_across_processes() {
    const CHILD_PATH: &str = "TAKO_TEST_STANDBY_STATE_PATH";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let path = PathBuf::from(path);
        let contender = StateStore::open(path.clone(), TEST_KEY).unwrap();
        assert!(!contender.try_acquire_upgrade_lock("contender").unwrap());
        let releases = load_persisted_releases_read_only(&path).unwrap();
        assert_eq!(releases[0].app_id, "my-app/production");
        contender.request_drain_until(1234).unwrap();
        return;
    }
    let (_dir, primary) = temp_store();
    primary.upsert_app(&sample_config(), &[]).unwrap();
    assert!(primary.try_acquire_upgrade_lock("primary").unwrap());
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "state_store::tests::primary_and_contender_share_upgrade_state_across_processes",
            "--nocapture",
        ])
        .env(CHILD_PATH, &primary.path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "contender failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(primary.drain_deadline_unix_ms().unwrap(), 1234);
    assert!(primary.release_upgrade_lock("primary").unwrap());
    assert!(primary.upgrade_lock_owner().unwrap().is_none());
}

#[test]
fn http_generation_commits_atomically_and_only_clears_the_matching_candidate() {
    let (_dir, store) = temp_store();
    let mut config = sample_config();
    let app = config.deployment_id();
    config.http_generation = "committed".into();
    store.commit_deployment(&config, &[], None, None).unwrap();
    config.http_generation = "replacement".into();
    store
        .begin_http_deployment(&app, &config.http_generation)
        .unwrap();
    store.fail_app_commits(true);
    assert!(store.commit_deployment(&config, &[], None, None).is_err());
    store.fail_app_commits(false);
    store.clear_http_deployment(&app, "earlier").unwrap();
    assert_eq!(
        store.load_apps().unwrap()[0].config.http_generation,
        "committed"
    );
    assert_eq!(
        store.pending_http_deployments().unwrap(),
        vec![(app.clone(), "replacement".into())]
    );
    store.commit_deployment(&config, &[], None, None).unwrap();
    assert_eq!(
        store.load_apps().unwrap()[0].config.http_generation,
        "replacement"
    );
    assert!(store.pending_http_deployments().unwrap().is_empty());
}
