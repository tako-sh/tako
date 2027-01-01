use super::*;
use tako_network::{
    Approval, DeviceKind, LocalDeviceKeys, NetworkDescriptor, Permissions, ServerInfo, WgChallenge,
};

#[cfg(target_os = "linux")]
impl ServiceDirectory {
    pub(crate) fn set_fixture_address(&mut self, address: Ipv6Addr) {
        self.view.as_mut().unwrap().address = address;
    }
}

#[test]
fn invocations_require_server_attestation_and_bind_target_body_and_nonce() {
    use crate::native_invocation::{ReplayGuard, SignedInvocation};
    use tako_core::network::{NetworkInvocation, NetworkRequest};
    let (mut registry, keys, mut directory) = fixture();
    let laptop = LocalDeviceKeys::generate().unwrap();
    let request = laptop
        .enrollment_request(None, DeviceKind::Laptop, "laptop".parse().unwrap())
        .unwrap();
    let (challenge, pending) =
        WgChallenge::begin(&request, registry.network.id.clone(), 1, 60).unwrap();
    let verified = pending
        .verify(
            &laptop.answer_challenge(&challenge, &request, 1).unwrap(),
            1,
        )
        .unwrap();
    let member = registry
        .approve(
            verified,
            Approval {
                kind: MemberKind::Laptop,
                permissions: Permissions::Deploy(Default::default()),
                approved_by: Some(registry.network.initial_admin.clone()),
                independent_root: false,
                created_at: 1,
                expires_at: None,
                client: Some(request.name.clone()),
            },
            &keys,
            registry.network.initial_admin.clone(),
        )
        .unwrap();
    registry.members.push(member);
    let services = lease(&registry, &keys, &["api/prod"], 10);
    directory.replace(&registry, &[services], 10).unwrap();
    let network = registry.network.id.clone();
    let server = keys.device_id(&network, DeviceKind::Server).unwrap();
    let target: ProjectEnv = "api/prod".parse().unwrap();
    let invocation = NetworkInvocation {
        name: "lookup".into(),
        request: NetworkRequest::Call {
            input: serde_json::json!({"id":"one"}),
        },
    };
    let call = SignedInvocation::sign(
        &keys,
        network.clone(),
        server.clone(),
        "caller/prod".parse().unwrap(),
        target.clone(),
        invocation.clone(),
        10,
    )
    .unwrap();
    let peer = IpAddr::V6(network.address(&keys.wg_public_key().unwrap()));
    let key = directory.invocation_key(&call, &target, peer, 10).unwrap();
    assert!(call.verify(&key, 10).is_ok());
    let mut replay = ReplayGuard::default();
    assert!(replay.accept(&call));
    assert!(!replay.accept(&call));
    assert!(
        directory
            .invocation_key(&call, &"other/prod".parse().unwrap(), peer, 10)
            .is_none()
    );
    let laptop_peer = IpAddr::V6(network.address(&laptop.wg_public_key().unwrap()));
    // Laptop membership permits ordinary private HTTP, but never app invocation.
    assert!(directory.admits(peer, laptop_peer, 10));
    assert!(
        directory
            .invocation_key(&call, &target, laptop_peer, 10)
            .is_none()
    );
    let forged = SignedInvocation::sign(
        &laptop,
        network.clone(),
        server,
        "caller/prod".parse().unwrap(),
        target.clone(),
        invocation,
        10,
    )
    .unwrap();
    assert!(
        directory
            .invocation_key(&forged, &target, laptop_peer, 10)
            .is_none()
    );
    let mut changed = call.clone();
    changed.invocation.name = "delete".into();
    assert!(changed.verify(&key, 10).is_err());
    let mut changed = call.clone();
    changed.target = "api/staging".parse().unwrap();
    assert!(changed.verify(&key, 10).is_err());
    let mut changed = call.clone();
    changed.caller = "unknown/prod".parse().unwrap();
    assert!(changed.verify(&key, 10).is_err());
    assert!(call.verify(&key, 41).is_err());
}

pub(crate) fn fixture() -> (RegistrySnapshot, LocalDeviceKeys, ServiceDirectory) {
    let keys = LocalDeviceKeys::generate().unwrap();
    let network = NetworkId::random().unwrap();
    let id = keys.device_id(&network, DeviceKind::Server).unwrap();
    let request = keys
        .enrollment_request(None, DeviceKind::Server, "server".parse().unwrap())
        .unwrap();
    let (challenge, pending) = WgChallenge::begin(&request, network.clone(), 1, 60).unwrap();
    let verified = pending
        .verify(&keys.answer_challenge(&challenge, &request, 1).unwrap(), 1)
        .unwrap();
    let mut registry = RegistrySnapshot {
        network: NetworkDescriptor {
            name: "test".parse().unwrap(),
            id: network.clone(),
            initial_admin: id.clone(),
        },
        members: vec![],
        revocations: vec![],
        acks: vec![],
    };
    let member = registry
        .approve(
            verified,
            Approval {
                kind: MemberKind::Server(ServerInfo {
                    wireguard_endpoint: "192.0.2.1:51820".parse().unwrap(),
                    ssh_host_key: keys.ssh_public_key().unwrap(),
                    ssh_port: 22,
                    https_certificate_pem: None,
                    https_spki_sha256: None,
                    https_port: 443,
                }),
                permissions: Permissions::Full,
                approved_by: None,
                independent_root: false,
                created_at: 1,
                expires_at: None,
                client: None,
            },
            &keys,
            id.clone(),
        )
        .unwrap();
    registry.members.push(member);
    let directory = ServiceDirectory::new(network, id);
    (registry, keys, directory)
}

pub(crate) fn add_server(
    registry: &mut RegistrySnapshot,
    name: &str,
    created_at: u64,
    signer_keys: &LocalDeviceKeys,
    signer: DeviceId,
) -> LocalDeviceKeys {
    let keys = LocalDeviceKeys::generate().unwrap();
    let request = keys
        .enrollment_request(None, DeviceKind::Server, name.parse().unwrap())
        .unwrap();
    let (challenge, pending) = WgChallenge::begin(
        &request,
        registry.network.id.clone(),
        created_at,
        created_at + 60,
    )
    .unwrap();
    let verified = pending
        .verify(
            &keys
                .answer_challenge(&challenge, &request, created_at)
                .unwrap(),
            created_at,
        )
        .unwrap();
    let mut member = registry.members[0].clone();
    let approval = Approval {
        kind: member.kind.clone(),
        permissions: member.permissions.clone(),
        approved_by: Some(member.device_id.clone()),
        independent_root: false,
        created_at,
        expires_at: None,
        client: member.client.clone(),
    };
    member = registry
        .approve(verified, approval, signer_keys, signer)
        .unwrap();
    registry.members.push(member);
    keys
}

pub(super) fn lease(
    registry: &RegistrySnapshot,
    keys: &LocalDeviceKeys,
    apps: &[&str],
    now: u64,
) -> ServiceLease {
    ServiceLease::sign(
        keys,
        registry.network.id.clone(),
        apps.iter().map(|s| s.parse().unwrap()).collect(),
        now,
    )
    .unwrap()
}

#[test]
fn private_host_requires_actual_destination_and_peer_even_for_local_app() {
    let (registry, keys, mut directory) = fixture();
    let lease = lease(&registry, &keys, &["api/prod"], 10);
    directory.replace(&registry, &[lease], 10).unwrap();
    let wg = IpAddr::V6(registry.network.id.address(&keys.wg_public_key().unwrap()));
    let host = "api.prod.tako".to_string();
    assert_eq!(
        directory.route(&host, wg, wg, 10),
        PrivateRoute::Local("api/prod".parse().unwrap())
    );
    for (destination, peer) in [
        ("192.0.2.1".parse().unwrap(), wg),
        (wg, "192.0.2.1".parse().unwrap()),
        (wg, "127.0.0.1".parse().unwrap()),
        (wg, "fd00::99".parse().unwrap()),
        ("10.70.80.1".parse().unwrap(), "10.70.80.2".parse().unwrap()),
        ("10.70.80.1".parse().unwrap(), "10.71.80.2".parse().unwrap()),
        ("10.70.80.2".parse().unwrap(), "10.70.80.3".parse().unwrap()),
    ] {
        assert_eq!(
            directory.route(&host, destination, peer, 10),
            PrivateRoute::Forbidden
        );
    }
    let api = "api/prod".parse().unwrap();
    assert_eq!(
        directory.destination(&api, None, 10).map(IpAddr::V6),
        Some(wg)
    );
    assert_eq!(
        directory.route("a.b.unknown.tako", wg, wg, 10),
        PrivateRoute::Forbidden
    );
    assert_eq!(
        directory.route("example.com", wg, wg, 10),
        PrivateRoute::Public
    );
    directory.clear();
    assert_eq!(directory.destination(&api, None, 10), None);
}

#[test]
fn withdrawal_stale_replay_expiry_and_revocation_remove_placements() {
    let (mut registry, keys, mut directory) = fixture();
    let app = "api/prod".parse().unwrap();
    let old = lease(&registry, &keys, &["api/prod"], 10);
    directory
        .replace(&registry, std::slice::from_ref(&old), 10)
        .unwrap();
    assert_eq!(directory.placements(&app, 10).len(), 1);
    let withdrawn = lease(&registry, &keys, &[], 11);
    directory.replace(&registry, &[withdrawn], 11).unwrap();
    assert!(directory.placements(&app, 11).is_empty());
    directory
        .replace(&registry, std::slice::from_ref(&old), 12)
        .unwrap();
    assert!(directory.placements(&app, 12).is_empty());
    let fresh = lease(&registry, &keys, &["api/prod"], 13);
    directory
        .replace(&registry, std::slice::from_ref(&fresh), 13)
        .unwrap();
    assert!(directory.placements(&app, 43).is_empty());
    let root_id = registry.members[0].device_id.clone();
    registry.members[0].expires_at = Some(20);
    registry.members[0].sign(&keys, root_id.clone()).unwrap();
    directory
        .replace(&registry, std::slice::from_ref(&fresh), 14)
        .unwrap();
    assert!(directory.placements(&app, 20).is_empty());
    registry.members[0].expires_at = None;
    registry.members[0].sign(&keys, root_id.clone()).unwrap();
    let id = registry.members[0].device_id.clone();
    let revocation = tako_network::Revocation::of(
        tako_network::RevocationId::random().unwrap(),
        &registry.members[0],
        id.clone(),
        [id.clone()].into(),
        15,
        16,
        &keys,
        id,
    )
    .unwrap();
    registry.revocations.push(revocation);
    assert!(directory.replace(&registry, &[fresh], 15).is_err());
    assert!(directory.placements(&app, 15).is_empty());
}

#[test]
fn fast_publisher_clock_places_at_once_without_outliving_the_signed_lifetime() {
    use tako_network::services::CLOCK_SKEW_SECONDS;
    let (registry, keys, mut directory) = fixture();
    let app = "api/prod".parse().unwrap();
    let server = registry.members[0].device_id.clone();
    // The publisher's clock runs ahead of this verifier's by the full tolerance.
    let ahead = lease(&registry, &keys, &["api/prod"], 10 + CLOCK_SKEW_SECONDS);
    directory
        .replace(&registry, std::slice::from_ref(&ahead), 10)
        .unwrap();
    let placements = directory.placements(&app, 10);
    assert_eq!(placements.len(), 1);
    assert!(placements[0].expires_at <= 10 + MAX_LEASE_SECONDS);
    // The verifier honors the lease for its signed lifetime, not for that plus
    // the skew, and re-reading the same lease never moves the deadline later.
    let limit = Instant::now() + Duration::from_secs(MAX_LEASE_SECONDS);
    let first = directory.latest[&server].1;
    assert!(first <= limit);
    directory
        .replace(&registry, std::slice::from_ref(&ahead), 12)
        .unwrap();
    assert_eq!(directory.latest[&server].1, first);
    assert_eq!(directory.placements(&app, 12).len(), 1);

    // Ordering stays by the publisher's own timestamps: an older lease cannot
    // replace the early one, and the next renewal can.
    let older = lease(&registry, &keys, &["api/prod"], 12);
    directory.replace(&registry, &[older], 13).unwrap();
    assert!(directory.placements(&app, 13).is_empty());
    let renewed = lease(&registry, &keys, &[], 25);
    directory.replace(&registry, &[renewed], 20).unwrap();
    assert!(directory.placements(&app, 20).is_empty());
    assert_eq!(directory.latest[&server].0.issued_at, 25);

    // Beyond the tolerance the lease is ignored until the clocks agree.
    let (registry, keys, mut directory) = fixture();
    let far = lease(&registry, &keys, &["api/prod"], 11 + CLOCK_SKEW_SECONDS);
    directory
        .replace(&registry, std::slice::from_ref(&far), 10)
        .unwrap();
    assert!(directory.placements(&app, 10).is_empty());
    assert!(directory.latest.is_empty());
    directory.replace(&registry, &[far], 11).unwrap();
    assert_eq!(directory.placements(&app, 11).len(), 1);
}

#[test]
fn monotonic_deadlines_survive_wall_clock_rollback_and_file_rereads() {
    let (registry, keys, mut directory) = fixture();
    let app = "api/prod".parse().unwrap();
    let lease = lease(&registry, &keys, &["api/prod"], 10);
    let mut snapshot = ServiceSnapshot {
        observed_at: 10,
        registry,
        leases: vec![lease],
    };
    directory.replace_snapshot(&snapshot, 12).unwrap();
    let deadline = directory.envelope.unwrap().1;
    assert!(directory.replace_snapshot(&snapshot, 11).is_err());
    assert!(directory.envelope.unwrap().1 <= deadline);
    directory.latest.values_mut().next().unwrap().1 = Instant::now() - Duration::from_secs(1);
    snapshot.observed_at = 13;
    directory.replace_snapshot(&snapshot, 13).unwrap();
    assert!(directory.placements(&app, 13).is_empty());
    snapshot.observed_at = 12;
    assert!(directory.replace_snapshot(&snapshot, 13).is_err());
    assert!(directory.placements(&app, 13).is_empty());
}

#[test]
fn compose_may_relay_but_wireguard_requests_cannot_loop() {
    let (mut registry, keys, mut directory) = fixture();
    let remote_keys = LocalDeviceKeys::generate().unwrap();
    let request = remote_keys
        .enrollment_request(None, DeviceKind::Server, "remote".parse().unwrap())
        .unwrap();
    let (challenge, pending) =
        WgChallenge::begin(&request, registry.network.id.clone(), 2, 60).unwrap();
    let verified = pending
        .verify(
            &remote_keys
                .answer_challenge(&challenge, &request, 2)
                .unwrap(),
            2,
        )
        .unwrap();
    let mut member = registry.members[0].clone();
    let approval = Approval {
        kind: member.kind.clone(),
        permissions: member.permissions.clone(),
        approved_by: Some(member.device_id.clone()),
        independent_root: false,
        created_at: 2,
        expires_at: None,
        client: member.client.clone(),
    };
    member = registry
        .approve(
            verified,
            approval,
            &keys,
            registry.network.initial_admin.clone(),
        )
        .unwrap();
    registry.members.push(member);
    let sql = "data/prod/postgres:5432";
    let remote = lease(&registry, &remote_keys, &["api/prod", sql], 10);
    directory.replace(&registry, &[remote], 10).unwrap();
    let host = "api.prod.tako".to_string();
    let local_ip = IpAddr::V6(registry.network.id.address(&keys.wg_public_key().unwrap()));
    let remote_ip = registry
        .network
        .id
        .address(&remote_keys.wg_public_key().unwrap());
    let target = sql.parse().unwrap();
    assert_eq!(directory.destination(&target, None, 10), Some(remote_ip));
    assert_eq!(
        directory.destination(&target, Some(IpAddr::V6(remote_ip)), 10),
        None
    );
    assert_eq!(
        directory.route(&host, local_ip, IpAddr::V6(remote_ip), 10),
        PrivateRoute::Unavailable
    );
    assert_eq!(
        directory.destination(&"api/prod".parse().unwrap(), None, 10),
        Some(remote_ip)
    );
}

#[test]
fn local_export_excludes_stale_or_future_heartbeats() {
    let export = LocalServices {
        brokers: Default::default(),
        observed_at: 10,
        apps: BTreeSet::new(),
    };
    assert!(export.validate(10).is_ok());
    assert!(export.validate(9).is_err());
    assert!(export.validate(25).is_err());
    let serialized = serde_json::to_value(export).unwrap();
    assert_eq!(
        serialized,
        serde_json::json!({"observed_at":10,"apps":[], "brokers":{}})
    );
}

#[test]
fn a_full_local_export_keeps_broker_dns_and_the_bounded_app_list() {
    use tako_network::services::{MAX_LEASE_BYTES, MAX_SERVICES};
    let mut export = LocalServices {
        observed_at: 10,
        brokers: [("broker.tako".to_owned(), vec![1])].into(),
        apps: (0..=MAX_SERVICES)
            .map(|i| format!("app{i:03}/prod").parse().unwrap())
            .collect(),
    };
    assert!(export.validate(10).is_err());
    export.limit_apps();
    assert!(export.validate(10).is_ok());
    assert!(serde_json::to_vec(&export).unwrap().len() <= MAX_LEASE_BYTES);
    assert_eq!(export.apps.len(), MAX_SERVICES);
    assert_eq!(export.brokers["broker.tako"], [1]);
}

#[test]
fn conflicting_application_leases_leave_enforced_membership_available() {
    let (registry, keys, mut directory) = fixture();
    let initial = lease(&registry, &keys, &["api/prod"], 10);
    let conflict = lease(&registry, &keys, &["other/prod"], 10);
    directory.replace(&registry, &[initial], 10).unwrap();
    directory.replace(&registry, &[conflict], 10).unwrap();
    assert!(
        directory
            .placements(&"api/prod".parse().unwrap(), 10)
            .is_empty()
    );
    assert!(
        directory
            .placements(&"other/prod".parse().unwrap(), 10)
            .is_empty()
    );
    assert_eq!(directory.server_addresses(10).len(), 1);
}

#[test]
fn remote_placements_rotate_and_wireguard_peers_cannot_hop() {
    let (mut registry, local_keys, mut directory) = fixture();
    let admin = registry.network.initial_admin.clone();
    let remote_a = add_server(&mut registry, "remote-a", 2, &local_keys, admin.clone());
    let remote_b = add_server(&mut registry, "remote-b", 3, &local_keys, admin);
    let target = "data/production/postgres:5432";
    let lease_a = lease(&registry, &remote_a, &[target], 10);
    let lease_b = lease(&registry, &remote_b, &[target], 10);
    directory
        .replace(&registry, &[lease_a, lease_b], 10)
        .unwrap();
    let address_a = registry
        .network
        .id
        .address(&remote_a.wg_public_key().unwrap());
    let address_b = registry
        .network
        .id
        .address(&remote_b.wg_public_key().unwrap());
    let mut expected = vec![address_a, address_b];
    expected.sort();
    let target: ServiceTarget = target.parse().unwrap();

    // Per-request round-robin order is deterministic from the sorted placements.
    assert_eq!(directory.destination(&target, None, 10), Some(expected[0]));
    assert_eq!(directory.destination(&target, None, 10), Some(expected[1]));
    assert_eq!(directory.destination(&target, None, 10), Some(expected[0]));
    let candidates = directory.destinations(&target, None, 10);
    assert_eq!(candidates, [expected[1], expected[0]]);
    // A mesh peer may terminate only on its own server, never relay again.
    assert_eq!(
        directory.destination(&target, Some(IpAddr::V6(address_a)), 10),
        None
    );
}

#[test]
fn a_full_private_address_book_preserves_existing_ips_and_other_environments() {
    use tako_network::node_config::protected::Directory;
    let (registry, keys, mut directory) = fixture();
    let dir = crate::isolation::fixture::private_tempdir();
    let root = dir.path().canonicalize().unwrap();
    let files = Directory::open(&root, true).unwrap();
    files
        .write("environment-slots.json", br#"{"production":1,"staging":2}"#)
        .unwrap();
    let apps: BTreeSet<ServiceTarget> = (0..127)
        .map(|i| format!("app{i}/production").parse().unwrap())
        .collect();
    let lease = ServiceLease::sign(&keys, registry.network.id.clone(), apps, 10).unwrap();
    directory.replace(&registry, &[lease], 10).unwrap();
    directory.allocate_services(&files).unwrap();
    let book: Vec<(String, u16)> =
        serde_json::from_slice(&files.read("service-addresses-1.json", 65536).unwrap()).unwrap();
    assert_eq!(book.len(), 127);
    assert_eq!(directory.view.as_ref().unwrap().hosts.len(), 127);
    let production = "172.30.1.1".parse().unwrap();
    let staging = "172.30.2.1".parse().unwrap();
    let existing = directory
        .scoped_address(production, "app1.internal", 10)
        .unwrap()
        .0;

    let mut apps: BTreeSet<ServiceTarget> = (1..127)
        .map(|i| format!("app{i}/production").parse().unwrap())
        .collect();
    apps.insert("overflow/production".parse().unwrap());
    apps.insert("api/staging".parse().unwrap());
    let lease = ServiceLease::sign(&keys, registry.network.id.clone(), apps, 11).unwrap();
    directory.replace(&registry, &[lease], 11).unwrap();
    directory.allocate_services(&files).unwrap();
    let unchanged: Vec<(String, u16)> =
        serde_json::from_slice(&files.read("service-addresses-1.json", 65536).unwrap()).unwrap();
    assert_eq!(unchanged, book);
    assert_eq!(
        directory
            .scoped_address(production, "app1.internal", 11)
            .unwrap()
            .0,
        existing
    );
    assert!(
        directory
            .scoped_address(production, "app0.internal", 11)
            .is_none()
    );
    assert!(
        directory
            .scoped_address(production, "overflow.internal", 11)
            .is_none()
    );
    assert_eq!(
        directory
            .scoped_address(staging, "api.internal", 11)
            .unwrap()
            .0
            .octets(),
        [172, 30, 2, 128]
    );
    assert_eq!(directory.server_addresses(11).len(), 1);
}

#[test]
fn image_retirement_uses_the_signed_revocation_time_and_exact_identity() {
    let (mut registry, keys, mut directory) = fixture();
    let admin = registry.network.initial_admin.clone();
    let first = add_server(&mut registry, "edge", 2, &keys, admin.clone());
    let first_id = first
        .device_id(&registry.network.id, DeviceKind::Server)
        .unwrap();
    let grace = crate::operations::OLD_RELEASE_RETENTION;
    // A long-offline server has no leases and still owns its images.
    let revoked_at = grace.as_secs() + 10;
    directory.replace(&registry, &[], revoked_at).unwrap();
    assert!(
        directory
            .revoked_servers(revoked_at, grace)
            .next()
            .is_none()
    );
    let denial = registry
        .plan_revocation(
            tako_network::RevocationId::random().unwrap(),
            &admin,
            &first_id,
            revoked_at,
            &keys,
            admin.clone(),
        )
        .unwrap();
    registry.revocations.push(denial);
    let replacement = add_server(&mut registry, "edge", revoked_at + 1, &keys, admin);
    assert_ne!(
        replacement
            .device_id(&registry.network.id, DeviceKind::Server)
            .unwrap(),
        first_id
    );
    let deadline = revoked_at + grace.as_secs();
    directory.replace(&registry, &[], deadline - 1).unwrap();
    assert_eq!(
        directory
            .revoked_servers(deadline - 1, Duration::ZERO)
            .next(),
        Some(&first_id)
    );
    assert!(
        directory
            .revoked_servers(deadline - 1, grace)
            .next()
            .is_none()
    );
    // A restarted agent derives the deadline from membership, not first observation.
    let mut restarted = ServiceDirectory::new(
        registry.network.id.clone(),
        registry.network.initial_admin.clone(),
    );
    restarted.replace(&registry, &[], deadline).unwrap();
    assert_eq!(
        restarted
            .revoked_servers(deadline, grace)
            .collect::<Vec<_>>(),
        [&first_id]
    );
    assert!(
        restarted
            .revoked_servers(deadline + MAX_LEASE_SECONDS, grace)
            .next()
            .is_none()
    );
}
