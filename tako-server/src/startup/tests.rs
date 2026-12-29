use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn prepare_data_dir_creates_dir_with_group_traverse_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tako-data");

    prepare_data_dir(&dir).expect("prepare_data_dir");

    assert!(dir.is_dir());
    assert_eq!(
        mode_of(&dir),
        0o710,
        "app processes need group traversal to reach their release executables"
    );
}

#[test]
fn prepare_data_dir_sets_mode_on_existing_dir() {
    // Existing directories need the same traversal permission as new ones.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tako-data");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    prepare_data_dir(&dir).expect("prepare_data_dir");

    assert_eq!(mode_of(&dir), 0o710);
}

#[test]
fn prepare_data_dir_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("tako-data");

    prepare_data_dir(&dir).expect("prepare_data_dir first call");
    prepare_data_dir(&dir).expect("prepare_data_dir second call");

    assert_eq!(mode_of(&dir), 0o710);
}

#[test]
fn prepare_data_dir_keeps_certificate_and_account_directories_private() {
    let tmp = tempfile::tempdir().unwrap();
    prepare_data_dir(tmp.path()).unwrap();
    assert_eq!(mode_of(&tmp.path().join("certs")), 0o700);
    assert_eq!(mode_of(&tmp.path().join("acme")), 0o700);
}

fn start_state(data_dir: &Path) -> Result<ServerState, String> {
    ServerState::new_with_runtime(
        data_dir.to_path_buf(),
        Arc::new(crate::tls::CertManager::new(
            crate::tls::CertManagerConfig {
                cert_dir: data_dir.join("certs"),
                ..Default::default()
            },
        )),
        None,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        crate::ServerRuntimeConfig::for_defaults(data_dir.to_path_buf()),
    )
    .map_err(|error| error.to_string())
}

/// A normal start holds the drain activity lease exclusively while it
/// sweeps the data directory, which can take longer than a service manager
/// allows for quick restarts: another start waits for it instead of failing
/// at once, and fails only once the wait runs out.
#[test]
fn a_start_waits_while_another_start_recovers_the_data_directory() {
    use crate::state_store::DrainLease;
    let tmp = tempfile::tempdir().unwrap();
    let recovering = DrainLease::try_exclusive_in(tmp.path()).unwrap().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(recovering);
    });
    let other = start_state(tmp.path());
    release.join().unwrap();
    assert!(
        other.is_ok(),
        "a start must wait for another start's recovery"
    );
    drop(other);

    let _recovering = DrainLease::try_exclusive_in(tmp.path()).unwrap().unwrap();
    assert!(
        start_state(tmp.path()).is_err_and(|error| error.contains("retry startup")),
        "a start must fail once the wait runs out"
    );
}

/// Only sweep interrupted work when no other agent holds an activity lease.
#[test]
fn a_normal_start_only_sweeps_while_no_other_server_serves_the_data() {
    use crate::operations::RecoveryMode;
    let tmp = tempfile::tempdir().unwrap();
    let store =
        crate::state_store::StateStore::open(tmp.path().join("state.redb"), [7u8; 32]).unwrap();

    let other = store.try_drain_activity(false).unwrap();
    assert!(other.is_some(), "a serving process holds a shared lease");
    let (mode, lease) = startup_recovery_mode(tmp.path());
    assert_eq!(mode, RecoveryMode::Successor);
    assert!(lease.is_none());
    drop(other);

    let (mode, lease) = startup_recovery_mode(tmp.path());
    assert_eq!(mode, RecoveryMode::Primary);
    assert!(lease.is_some());
    assert!(
        store.try_drain_activity(false).unwrap().is_none(),
        "no server process starts serving while a normal start recovers"
    );
    drop(lease);
    assert!(store.try_drain_activity(false).unwrap().is_some());
}

#[test]
fn node_ownership_is_exclusive_until_agent_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let agent = claim_node(tmp.path()).unwrap();
    assert!(claim_node(tmp.path()).is_err());
    drop(agent);
    claim_node(tmp.path()).unwrap();
}
