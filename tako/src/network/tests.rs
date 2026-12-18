use super::*;
use tako_network::{
    Approval, DeviceId, MemberKind, NetworkDescriptor, NetworkId, Permissions, ServerInfo,
    WgChallenge,
};

pub(crate) struct Fixture {
    pub keys: LocalDeviceKeys,
    pub profile: Profile,
    pub server: DeviceId,
}

pub(crate) fn fixture() -> Fixture {
    let keys = LocalDeviceKeys::generate().unwrap();
    let network = NetworkId::random().unwrap();
    let request = keys
        .enrollment_request(
            Some(network.clone()),
            DeviceKind::Laptop,
            "owner".parse().unwrap(),
        )
        .unwrap();
    let own = request.device_id_for(&network).unwrap();
    let mut snapshot = RegistrySnapshot {
        network: NetworkDescriptor {
            name: "test".parse().unwrap(),
            id: network,
            initial_admin: own.clone(),
        },
        members: vec![],
        revocations: vec![],
        acks: vec![],
    };
    add_member(
        &mut snapshot,
        &keys,
        request.clone(),
        MemberKind::Laptop,
        None,
        &keys,
        own.clone(),
    );
    let server_keys = LocalDeviceKeys::generate().unwrap();
    let server_request = server_keys
        .enrollment_request(
            Some(snapshot.network.id.clone()),
            DeviceKind::Server,
            "server".parse().unwrap(),
        )
        .unwrap();
    let server = server_request.device_id_for(&snapshot.network.id).unwrap();
    let cert =
        rcgen::generate_simple_self_signed(vec![client::hostname(&snapshot.network.id, &server)])
            .unwrap()
            .cert
            .pem();
    let info = ServerInfo {
        wireguard_endpoint: "192.0.2.10:51820".parse().unwrap(),
        ssh_host_key: server_keys.ssh_public_key().unwrap(),
        ssh_port: 22,
        https_port: 8443,
        https_certificate_pem: Some(cert),
        https_spki_sha256: None,
    };
    add_member(
        &mut snapshot,
        &server_keys,
        server_request,
        MemberKind::Server(info.clone()),
        Some(own.clone()),
        &keys,
        own,
    );
    let profile = Profile::Active {
        profile: NetworkPublicProfile {
            request,
            snapshot,
            trusted_servers: BTreeMap::from([(server.clone(), info)]),
        },
    };
    profile.validate(&keys).unwrap();
    Fixture {
        keys,
        profile,
        server,
    }
}

#[test]
fn snapshot_refresh_keeps_denials_but_allows_ack_compaction() {
    let fixture = fixture();
    let mut previous = fixture.profile.snapshot().clone();
    let member = previous
        .members
        .iter()
        .find(|member| member.device_id == fixture.server)
        .unwrap()
        .clone();
    let sequence = previous.next_sequence().unwrap();
    let revocation = tako_network::Revocation::of(
        tako_network::RevocationId::random().unwrap(),
        &member,
        previous.network.initial_admin.clone(),
        Default::default(),
        now().unwrap(),
        sequence,
        &fixture.keys,
        previous.network.initial_admin.clone(),
    )
    .unwrap();
    previous.revocations.push(revocation.clone());
    previous.acks.push(tako_network::Ack {
        revocation: revocation.id,
        server: fixture.server,
        boot: tako_network::BootId::random().unwrap(),
    });
    let mut incoming = fixture.profile.snapshot().clone();
    merge_snapshot(&mut incoming, &previous).unwrap();
    assert_eq!(incoming.revocations, previous.revocations);
    assert_eq!(incoming.members, previous.members);
    assert!(incoming.acks.is_empty());
}

pub(crate) fn clone_keys(keys: &LocalDeviceKeys) -> LocalDeviceKeys {
    LocalDeviceKeys::from_private_bytes(&keys.to_private_bytes().unwrap()).unwrap()
}

pub(crate) fn add_member(
    snapshot: &mut RegistrySnapshot,
    keys: &LocalDeviceKeys,
    request: EnrollmentRequest,
    kind: MemberKind,
    by: Option<DeviceId>,
    signer_keys: &LocalDeviceKeys,
    signer: DeviceId,
) {
    let now = now().unwrap();
    let (challenge, pending) =
        WgChallenge::begin(&request, snapshot.network.id.clone(), now, now + 60).unwrap();
    let verified = pending
        .verify(
            &keys.answer_challenge(&challenge, &request, now).unwrap(),
            now,
        )
        .unwrap();
    let client = matches!(kind, MemberKind::Laptop).then(|| request.name.clone());
    let member = snapshot
        .approve(
            verified,
            Approval {
                kind,
                approved_by: by,
                independent_root: false,
                permissions: Permissions::Full,
                created_at: now,
                expires_at: None,
                client,
            },
            signer_keys,
            signer,
        )
        .unwrap();
    snapshot.members.push(member);
}

/// Adds a server the way a registry from before unique names could hold it:
/// approved without the existing servers in view, so `name` may repeat one.
pub(crate) fn add_legacy_server(fixture: &mut Fixture, name: &str) -> DeviceId {
    let keys = LocalDeviceKeys::generate().unwrap();
    let existing = super::server_members(&fixture.profile).unwrap();
    let MemberKind::Server(info) = &existing[&fixture.server].kind else {
        unreachable!()
    };
    let mut info = info.clone();
    info.ssh_host_key = keys.ssh_public_key().unwrap();
    let signer_keys = clone_keys(&fixture.keys);
    let Profile::Active { profile } = &mut fixture.profile else {
        panic!()
    };
    let request = keys
        .enrollment_request(
            Some(profile.snapshot.network.id.clone()),
            DeviceKind::Server,
            name.parse().unwrap(),
        )
        .unwrap();
    let id = request.device_id_for(&profile.snapshot.network.id).unwrap();
    let admin = profile.snapshot.network.initial_admin.clone();
    let mut legacy = profile.snapshot.clone();
    legacy
        .members
        .retain(|member| !matches!(member.kind, MemberKind::Server(_)));
    add_member(
        &mut legacy,
        &keys,
        request,
        MemberKind::Server(info),
        Some(admin.clone()),
        &signer_keys,
        admin,
    );
    profile.snapshot.members.push(legacy.members.pop().unwrap());
    id
}

#[test]
fn public_profile_roundtrip_requires_its_own_keys() {
    let Fixture { keys, profile, .. } = fixture();
    let bytes = serde_json::to_vec(&profile).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains(keys.wireguard_private_key().unwrap().as_str()));
    assert!(!text.contains("PRIVATE KEY"));
    let imported: Profile = serde_json::from_slice(&bytes).unwrap();
    imported.validate(&keys).unwrap();
    assert!(
        imported
            .validate(&LocalDeviceKeys::generate().unwrap())
            .is_err()
    );
}

#[test]
fn private_directory_rejects_symlink_ancestors_without_chmod() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&real, dir.path().join("link")).unwrap();
    assert!(private_directory(&dir.path().join("link/keys")).is_err());
    assert!(!real.join("keys").exists());
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn json_persistence_rejects_linked_files() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    write_json(&source, &serde_json::json!({"original": true}), false).unwrap();
    let before = fs::read(&source).unwrap();
    for hard in [false, true] {
        let path = dir.path().join(if hard { "hard" } else { "symbolic" });
        if hard {
            fs::hard_link(&source, &path).unwrap();
        } else {
            symlink(&source, &path).unwrap();
        }
        assert!(read_json::<serde_json::Value>(&path).is_err());
        assert!(write_json(&path, &serde_json::json!({"replaced": true}), true).is_err());
        assert_eq!(fs::read(&source).unwrap(), before);
        fs::remove_file(path).unwrap();
    }
}

pub(crate) struct TestHome {
    previous: Option<std::ffi::OsString>,
    pub directory: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TestHome {
    pub fn new() -> Self {
        let lock = crate::paths::test_tako_home_env_lock();
        let directory = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let previous = std::env::var_os("TAKO_HOME");
        unsafe {
            std::env::set_var("TAKO_HOME", directory.path());
        }
        Self {
            previous,
            directory,
            _lock: lock,
        }
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("TAKO_HOME", value),
                None => std::env::remove_var("TAKO_HOME"),
            }
        }
    }
}

#[test]
fn stale_import_cannot_erase_a_revocation_or_corrupt_saved_state() {
    let _home = TestHome::new();
    let Fixture {
        keys,
        profile,
        server,
    } = fixture();
    store_keys(&profile.request().request_id, &keys).unwrap();
    let alias = save_profile(&profile).unwrap();
    let mut revoked = profile.clone();
    let Profile::Active { profile: active } = &mut revoked else {
        panic!()
    };
    let member = active
        .snapshot
        .members
        .iter()
        .find(|member| member.device_id == server)
        .unwrap()
        .clone();
    let sequence = active.snapshot.next_sequence().unwrap();
    let revocation = tako_network::Revocation::of(
        tako_network::RevocationId::random().unwrap(),
        &member,
        active.snapshot.network.initial_admin.clone(),
        Default::default(),
        now().unwrap(),
        sequence,
        &keys,
        active.snapshot.network.initial_admin.clone(),
    )
    .unwrap();
    active.snapshot.revocations.push(revocation.clone());
    active.trusted_servers.clear();
    assert!(save_profile(&revoked).is_err());
    assert!(load_profile(&alias).is_err());
    assert!(save_profile(&profile).is_err());
    let saved: Profile = read_json(&alias.profile_path().unwrap()).unwrap();
    assert_eq!(saved.snapshot().revocations, vec![revocation]);
    fs::write(alias.profile_path().unwrap(), b"corrupt").unwrap();
    assert!(save_profile(&profile).is_err());
    assert_eq!(fs::read(alias.profile_path().unwrap()).unwrap(), b"corrupt");
}

#[test]
fn revoked_local_identity_is_persisted_and_cannot_be_restored_by_stale_import() {
    let _home = TestHome::new();
    let Fixture {
        keys,
        profile,
        server,
    } = fixture();
    store_keys(&profile.request().request_id, &keys).unwrap();
    let alias = save_profile(&profile).unwrap();
    let mut revoked = profile.clone();
    let Profile::Active { profile: active } = &mut revoked else {
        panic!()
    };
    let own = active.snapshot.network.initial_admin.clone();
    // Another device revoked this one after it approved the server; this device
    // records what it observes.
    let member = active
        .snapshot
        .members
        .iter()
        .find(|member| member.device_id == own)
        .unwrap();
    let server_approved_at = active
        .snapshot
        .members
        .iter()
        .find(|member| member.device_id == server)
        .unwrap()
        .created_at;
    let sequence = active.snapshot.next_sequence().unwrap();
    let revocation = tako_network::Revocation::of(
        tako_network::RevocationId::random().unwrap(),
        member,
        own.clone(),
        Default::default(),
        server_approved_at + 1,
        sequence,
        &keys,
        own.clone(),
    )
    .unwrap();
    active.snapshot.revocations.push(revocation.clone());
    // Revocation doesn't cascade: the server this device approved stays a
    // member, so its pin stays.
    revoked.validate_for_storage(&keys).unwrap();
    assert!(revoked.validate(&keys).is_err());
    assert!(save_profile(&revoked).is_err());
    assert!(save_profile(&profile).is_err());
    assert!(load_profile(&alias).is_err());
    let saved: Profile = read_json(&alias.profile_path().unwrap()).unwrap();
    assert_eq!(saved.snapshot().revocations, vec![revocation]);
}

#[test]
fn bounded_json_reads_only_limit_plus_one_and_rejects_trailing_data() {
    use std::cell::Cell;
    struct Infinite<'a>(&'a Cell<usize>);
    impl Read for Infinite<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b' ');
            self.0.set(self.0.get() + buf.len());
            Ok(buf.len())
        }
    }
    let read = Cell::new(0);
    let error = read_bounded_json::<serde_json::Value>(Infinite(&read)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("{} MiB", MAX_JSON_BYTES >> 20))
    );
    assert_eq!(read.get(), MAX_JSON_BYTES + 1);
    let mut exact = vec![b' '; MAX_JSON_BYTES];
    exact[0..2].copy_from_slice(b"{}");
    assert_eq!(
        read_bounded_json::<serde_json::Value>(&exact[..]).unwrap(),
        serde_json::json!({})
    );
    assert!(read_bounded_json::<serde_json::Value>(&b"{}{}"[..]).is_err());
}

#[test]
fn expired_pending_state_does_not_block_a_bound_activation() {
    let _home = TestHome::new();
    let Fixture {
        keys,
        profile,
        server,
    } = fixture();
    let Profile::Active { profile: active } = &profile else {
        panic!()
    };
    store_keys(&profile.request().request_id, &keys).unwrap();
    let mut pending = Profile::Pending {
        profile: PendingApprovalProfile {
            request: active.request.clone(),
            pending_id: RequestId::random().unwrap(),
            issuer: server,
            expires_at: now().unwrap() + 60,
            trusted_servers: active.trusted_servers.clone(),
            snapshot: active.snapshot.clone(),
        },
    };
    let alias = save_profile(&pending).unwrap();
    let Profile::Pending { profile: stored } = &mut pending else {
        panic!()
    };
    stored.expires_at = now().unwrap() - 1;
    write_json(&alias.profile_path().unwrap(), &pending, true).unwrap();
    assert!(matches!(
        load_profile(&alias).unwrap(),
        Profile::Pending { .. }
    ));
    let Profile::Pending { profile: expired } = &pending else {
        panic!()
    };
    assert!(expired.validate_for(&keys, now().unwrap()).is_err());
    save_profile(&profile).unwrap();
    load_profile(&alias).unwrap().validate(&keys).unwrap();
}

#[test]
fn oversized_json_write_preserves_existing_output() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profile.json");
    write_json(&path, &serde_json::json!({"valid": true}), false).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(write_json(&path, &"x".repeat(MAX_JSON_BYTES), true).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(write_json_within(&path, &"x".repeat(64), true, 64).is_err());
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn client_json_limits_cover_a_full_server_response_pretty_printed() {
    assert!(MAX_JSON_BYTES >= 2 * tako_network::api::MAX_RESPONSE_BYTES);
    assert!(
        tako_network::api::MAX_RESPONSE_BYTES >= tako_network::registry_store::MAX_REGISTRY_BYTES
    );
}

#[test]
fn large_network_files_fall_back_to_compact_json_within_the_limit() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profile.json");
    // Pretty printing puts every element on its own indented line, which
    // exceeds the limit long before the compact form the server bounds does.
    let value = vec![0u8; 16];
    write_json_within(&path, &value, false, 48).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes, b"[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]\n");
    assert_eq!(read_json::<Vec<u8>>(&path).unwrap(), value);
    write_json_within(&path, &value, true, 256).unwrap();
    assert!(fs::read(&path).unwrap().starts_with(b"[\n  0,\n"));
}

#[test]
fn expired_server_pins_are_pruned_on_load_and_import_without_extending_own_membership() {
    let _home = TestHome::new();
    let Fixture {
        keys,
        mut profile,
        server: expired,
    } = fixture();
    let Profile::Active { profile: active } = &mut profile else {
        panic!()
    };
    let now = now().unwrap();
    let own = active.snapshot.network.initial_admin.clone();
    for member in &mut active.snapshot.members {
        member.created_at = now - 120;
        if member.device_id == expired {
            member.expires_at = Some(now - 1);
        }
        member.sign(&keys, own.clone()).unwrap();
    }
    let server_keys = LocalDeviceKeys::generate().unwrap();
    let request = server_keys
        .enrollment_request(
            Some(active.snapshot.network.id.clone()),
            DeviceKind::Server,
            "surviving-server".parse().unwrap(),
        )
        .unwrap();
    let server = request.device_id_for(&active.snapshot.network.id).unwrap();
    let mut info = active.trusted_servers[&expired].clone();
    info.ssh_host_key = server_keys.ssh_public_key().unwrap();
    info.https_certificate_pem = Some(
        rcgen::generate_simple_self_signed(vec![client::hostname(
            &active.snapshot.network.id,
            &server,
        )])
        .unwrap()
        .cert
        .pem(),
    );
    add_member(
        &mut active.snapshot,
        &server_keys,
        request,
        MemberKind::Server(info.clone()),
        Some(own.clone()),
        &keys,
        own.clone(),
    );
    active.trusted_servers.insert(server.clone(), info);
    assert!(active.validate_for(&keys, now).is_err());
    profile.validate(&keys).unwrap();
    store_keys(&profile.request().request_id, &keys).unwrap();
    let alias = LocalNetwork {
        alias: "test".into(),
        name: "test".into(),
        id: profile.snapshot().network.id.to_string(),
        device: own.to_string(),
    };
    private_directory(alias.profile_path().unwrap().parent().unwrap()).unwrap();
    write_json(&alias.profile_path().unwrap(), &profile, false).unwrap();
    LocalNetworks::save_identity(&alias).unwrap();
    let Profile::Active { profile: loaded } = load_profile(&alias).unwrap() else {
        panic!()
    };
    assert_eq!(
        loaded.trusted_servers.keys().collect::<Vec<_>>(),
        vec![&server]
    );
    save_profile(&profile).unwrap();
    let Profile::Active { profile: imported } = load_profile(&alias).unwrap() else {
        panic!()
    };
    assert_eq!(imported.trusted_servers, loaded.trusted_servers);
    let pending_keys = LocalDeviceKeys::generate().unwrap();
    let pending_request = pending_keys
        .enrollment_request(
            Some(imported.snapshot.network.id.clone()),
            DeviceKind::Laptop,
            "pending-laptop".parse().unwrap(),
        )
        .unwrap();
    store_keys(&pending_request.request_id, &pending_keys).unwrap();
    let pending = Profile::Pending {
        profile: PendingApprovalProfile {
            request: pending_request,
            pending_id: RequestId::random().unwrap(),
            issuer: server.clone(),
            expires_at: now + 60,
            trusted_servers: match &profile {
                Profile::Active { profile } => profile.trusted_servers.clone(),
                _ => unreachable!(),
            },
            snapshot: imported.snapshot.clone(),
        },
    };
    pending.validate(&pending_keys).unwrap();
    let pending_alias = save_profile(&pending).unwrap();
    let Profile::Pending {
        profile: loaded_pending,
    } = load_profile(&pending_alias).unwrap()
    else {
        panic!()
    };
    assert_eq!(loaded_pending.trusted_servers, loaded.trusted_servers);
    let mut expired_issuer = pending.clone();
    let Profile::Pending {
        profile: pending_issuer,
    } = &mut expired_issuer
    else {
        panic!()
    };
    pending_issuer.issuer = expired.clone();
    assert!(expired_issuer.validate(&pending_keys).is_err());
    let mut missing_pin = profile.clone();
    let Profile::Active { profile: missing } = &mut missing_pin else {
        panic!()
    };
    missing.trusted_servers.remove(&server);
    assert!(missing_pin.validate(&keys).is_err());
    assert!(save_profile(&missing_pin).is_err());
    let Profile::Active {
        profile: expired_own,
    } = &mut profile
    else {
        panic!()
    };
    expired_own
        .snapshot
        .members
        .iter_mut()
        .find(|member| member.device_id == own)
        .unwrap()
        .expires_at = Some(now - 1);
    assert!(profile.validate(&keys).is_err());
    assert!(save_profile(&profile).is_err());
}

#[test]
fn recording_self_or_last_server_revocation_succeeds_and_is_idempotent() {
    let _home = TestHome::new();
    for revoke_self in [false, true] {
        let Fixture {
            keys,
            profile,
            server,
        } = fixture();
        store_keys(&profile.request().request_id, &keys).unwrap();
        let alias = save_profile(&profile).unwrap();
        let own = &profile.snapshot().network.initial_admin;
        let target = if revoke_self { own } else { &server };
        let member = profile
            .snapshot()
            .members
            .iter()
            .find(|member| &member.device_id == target)
            .unwrap();
        let revocation = tako_network::Revocation::of(
            tako_network::RevocationId::random().unwrap(),
            member,
            own.clone(),
            Default::default(),
            now().unwrap(),
            100,
            &keys,
            own.clone(),
        )
        .unwrap();
        record_revocation(&alias, revocation.clone()).unwrap();
        record_revocation(&alias, revocation.clone()).unwrap();
        let saved: Profile = read_json(&alias.profile_path().unwrap()).unwrap();
        assert_eq!(saved.snapshot().revocations, vec![revocation.clone()]);
        saved.validate_for_storage(&keys).unwrap();
        assert!(load_profile(&alias).is_err());
        assert!(save_profile(&profile).is_err());
        let before = fs::read(alias.profile_path().unwrap()).unwrap();
        let mut conflicting = revocation;
        conflicting.created_at += 1;
        assert!(record_revocation(&alias, conflicting).is_err());
        assert_eq!(fs::read(alias.profile_path().unwrap()).unwrap(), before);
    }
}
