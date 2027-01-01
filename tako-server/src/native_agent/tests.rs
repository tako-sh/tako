//! Offline fixtures only: no installed helper, firewall or WireGuard device.
use super::*;
use std::{cell::RefCell, rc::Rc};
use tako_network::{
    Ack, DeviceKind, LocalDeviceKeys, Member, MemberKind, NetworkDescriptor, NetworkId, NodeConfig,
    NodeFiles, Permissions, RegistrySnapshot, Revocation, RevocationId, ServerInfo,
    api::{RpcRequest, RuntimeResult},
    registry_store::RegistryStore,
};

pub(super) struct Fixture {
    pub config: NodeConfig,
    pub keys: LocalDeviceKeys,
    pub admin: LocalDeviceKeys,
}

pub(super) fn leases(
    snapshot: &RegistrySnapshot,
    now: u64,
) -> std::collections::BTreeMap<tako_network::DeviceId, tako_network::transport::Lease> {
    snapshot
        .members
        .iter()
        .map(|member| {
            (
                member.device_id.clone(),
                tako_network::transport::Lease::issue(
                    tako_network::RequestId::random().unwrap(),
                    now,
                    None,
                )
                .unwrap(),
            )
        })
        .collect()
}
impl Fixture {
    pub fn new() -> Self {
        let network_id = NetworkId::random().unwrap();
        let admin = LocalDeviceKeys::generate().unwrap();
        let keys = LocalDeviceKeys::generate().unwrap();
        let admin_id = admin.device_id(&network_id, DeviceKind::Laptop).unwrap();
        let server_id = keys.device_id(&network_id, DeviceKind::Server).unwrap();
        let rights = Permissions::Full;
        let mut root = Member {
            network_id: network_id.clone(),
            device_id: admin_id.clone(),
            request: admin
                .enrollment_request(
                    Some(network_id.clone()),
                    DeviceKind::Laptop,
                    "operator".parse().unwrap(),
                )
                .unwrap(),
            kind: MemberKind::Laptop,
            permissions: rights.clone(),
            approved_by: None,
            independent_root: false,
            wg_verified: true,
            created_at: 1,
            sequence: 1,
            expires_at: None,
            client: Some("operator".parse().unwrap()),
            signed_by: admin_id.clone(),
            signature: String::new(),
        };
        root.sign(&admin, admin_id.clone()).unwrap();
        let mut server = Member {
            network_id: network_id.clone(),
            device_id: server_id.clone(),
            request: keys
                .enrollment_request(
                    Some(network_id.clone()),
                    DeviceKind::Server,
                    "node".parse().unwrap(),
                )
                .unwrap(),
            kind: MemberKind::Server(ServerInfo {
                wireguard_endpoint: "203.0.113.7:51820".parse().unwrap(),
                ssh_host_key: keys.ssh_public_key().unwrap(),
                ssh_port: 22,
                https_port: 443,
                https_certificate_pem: None,
                https_spki_sha256: None,
            }),
            permissions: rights,
            approved_by: None,
            independent_root: true,
            wg_verified: true,
            created_at: 1,
            sequence: 2,
            expires_at: None,
            client: None,
            signed_by: admin_id.clone(),
            signature: String::new(),
        };
        server.sign(&admin, admin_id.clone()).unwrap();
        let network = NetworkDescriptor {
            name: "test".parse().unwrap(),
            id: network_id,
            initial_admin: admin_id,
        };
        let config = NodeConfig {
            version: 0,
            network: network.clone(),
            server_id,
            bootstrap: RegistrySnapshot {
                network,
                members: vec![root, server],
                revocations: vec![],
                acks: vec![],
            },
            files: NodeFiles {
                keys: "device-keys.json".into(),
                https_certificate: "https-fullchain.pem".into(),
                https_private_key: "https-key.pem".into(),
            },
            wireguard_listen_port: 51820,
        };
        config.validate().unwrap();
        Self {
            config,
            keys,
            admin,
        }
    }
    pub fn peer(&self, keys: &LocalDeviceKeys, ssh_port: u16) -> Member {
        let mut peer = self.config.bootstrap.members[1].clone();
        peer.device_id = keys
            .device_id(&self.config.network.id, DeviceKind::Server)
            .unwrap();
        peer.request = keys
            .enrollment_request(
                Some(self.config.network.id.clone()),
                DeviceKind::Server,
                "peer-node".parse().unwrap(),
            )
            .unwrap();
        let MemberKind::Server(info) = &mut peer.kind else {
            unreachable!()
        };
        info.ssh_host_key = keys.ssh_public_key().unwrap();
        info.ssh_port = ssh_port;
        peer.sequence = self.config.bootstrap.next_sequence().unwrap();
        peer.sign(&self.admin, self.config.network.initial_admin.clone())
            .unwrap();
        peer
    }
    /// Record a denial as another replica would, without `plan_revocation`'s
    /// refusal to revoke oneself or the last full client.
    pub fn revoke(&self, snapshot: &mut RegistrySnapshot, target: &tako_network::DeviceId) {
        let member = snapshot
            .members
            .iter()
            .find(|member| &member.device_id == target)
            .unwrap();
        let revocation = tako_network::Revocation::of(
            RevocationId::random().unwrap(),
            member,
            self.config.network.initial_admin.clone(),
            [self.config.server_id.clone()].into(),
            2,
            4,
            &self.admin,
            self.config.network.initial_admin.clone(),
        )
        .unwrap();
        snapshot.revocations.push(revocation);
    }
}
#[test]
fn node_config_fullchain_unknown_fields_and_unsafe_paths() {
    let fixture = Fixture::new();
    let bytes = serde_json::to_vec(&fixture.config).unwrap();
    let config: NodeConfig = serde_json::from_slice(&bytes).unwrap();
    config.validate().unwrap();
    assert_eq!(config.files.https_certificate, "https-fullchain.pem");
    for name in [
        "../key",
        "/key",
        "desired.json",
        "management.sock",
        "local-services-owner.json",
        "local-services-export.lock",
        "runtime.redb",
        "agent-process-lock",
    ] {
        let mut config = fixture.config.clone();
        config.files.keys = name.into();
        assert!(config.validate().is_err());
    }
    let mut value = serde_json::to_value(&config).unwrap();
    value["api_addr"] = serde_json::json!("0.0.0.0:9834");
    assert!(serde_json::from_value::<NodeConfig>(value).is_err());
}

#[test]
fn helper_projection_revokes_peers_and_ssh_on_self_revocation() {
    let fixture = Fixture::new();
    let mut snapshot = fixture.config.bootstrap.clone();
    let desired = projection::desired(
        &fixture.config,
        &fixture.keys,
        &snapshot,
        &super::tests::leases(&snapshot, 2),
        2,
        false,
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&desired).unwrap();
    assert_eq!(value["ssh_port"], 22);
    assert_eq!(value["peers"].as_array().unwrap().len(), 1);
    assert_eq!(value["peers"][0]["kind"], "laptop");
    assert_eq!(value["peers"][0]["ssh_user"], "tako");
    assert!(value["peers"][0].get("endpoint").is_none());
    assert!(value.get("ssh_authorizations").is_none());
    fixture.revoke(&mut snapshot, &fixture.config.server_id);
    let bytes = projection::desired(
        &fixture.config,
        &fixture.keys,
        &snapshot,
        &super::tests::leases(&snapshot, 2),
        2,
        false,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["peers"],
        serde_json::json!([])
    );
}

#[test]
fn deploy_clients_are_neither_peers_nor_shell_users() {
    let fixture = Fixture::new();
    let mut snapshot = fixture.config.bootstrap.clone();
    let network_id = snapshot.network.id.clone();
    let ci = LocalDeviceKeys::generate().unwrap();
    let request = ci
        .enrollment_request(
            Some(network_id.clone()),
            DeviceKind::Laptop,
            "ci".parse().unwrap(),
        )
        .unwrap();
    let mut member = Member {
        network_id: network_id.clone(),
        device_id: request.device_id_for(&network_id).unwrap(),
        request,
        kind: MemberKind::Laptop,
        permissions: Permissions::Deploy(["shop/production".parse().unwrap()].into()),
        approved_by: Some(snapshot.network.initial_admin.clone()),
        independent_root: false,
        wg_verified: true,
        created_at: 1,
        sequence: 3,
        expires_at: None,
        client: Some("ci".parse().unwrap()),
        signed_by: snapshot.network.initial_admin.clone(),
        signature: String::new(),
    };
    member
        .sign(&fixture.admin, snapshot.network.initial_admin.clone())
        .unwrap();
    snapshot.members.push(member);
    let bytes = projection::desired(
        &fixture.config,
        &fixture.keys,
        &snapshot,
        &super::tests::leases(&snapshot, 2),
        2,
        false,
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let peers = value["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 1, "only the full laptop peers");
    assert_eq!(
        peers[0]["device_id"],
        snapshot.network.initial_admin.to_string()
    );
    assert_eq!(peers[0]["ssh_user"], "tako");
    let bytes = projection::desired(
        &fixture.config,
        &fixture.keys,
        &snapshot,
        &super::tests::leases(&snapshot, 2),
        2,
        true,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["peers"],
        serde_json::json!([])
    );
}

#[derive(Clone)]
pub(super) struct MemoryStore(pub(super) Rc<RefCell<RegistrySnapshot>>);
impl RegistryStore for MemoryStore {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        Ok(self.0.borrow().clone())
    }
    fn append_member(&mut self, value: &Member) -> RuntimeResult<()> {
        self.0.borrow_mut().members.push(value.clone());
        Ok(())
    }
    fn append_revocation(&mut self, value: &Revocation) -> RuntimeResult<()> {
        self.0.borrow_mut().revocations.push(value.clone());
        Ok(())
    }
    fn append_ack(&mut self, value: &Ack) -> RuntimeResult<()> {
        self.0.borrow_mut().acks.push(value.clone());
        Ok(())
    }
}

#[test]
fn actual_method_path_and_nonce_are_checked_by_guarded_runtime() {
    use tako_network::runtime::{RuntimeConfig, RuntimeLimits, ServerRuntime};
    let fixture = Fixture::new();
    let temp = crate::isolation::fixture::private_tempdir();
    let snapshot = fixture.config.bootstrap.clone();
    let backend = MemoryStore(Rc::new(RefCell::new(snapshot)));
    let config = RuntimeConfig {
        network: fixture.config.network.clone(),
        server_id: fixture.config.server_id.clone(),
        boot_id: BootId::random().unwrap(),
        limits: RuntimeLimits::default(),
    };
    let mut runtime = ServerRuntime::open(
        backend,
        fixture.keys,
        config,
        &temp.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    let signed = tako_network::api::SignedRequest::sign(
        &fixture.admin,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Laptop,
        2,
        RpcRequest::Snapshot,
    )
    .unwrap();
    assert!(
        runtime
            .handle(signed.clone(), "GET", "/v0/network/snapshot", 2)
            .is_err()
    );
    assert!(
        runtime
            .handle(signed.clone(), "POST", "/v0/network/revoke", 2)
            .is_err()
    );
    runtime
        .handle(signed.clone(), "POST", "/v0/network/snapshot", 2)
        .unwrap();
    assert!(
        runtime
            .handle(signed, "POST", "/v0/network/snapshot", 2)
            .is_err()
    );
}

#[test]
fn guarded_runtime_retries_exact_durable_denial_after_local_store_recovers() {
    use std::cell::Cell;
    use tako_network::{
        api::{RpcResponse, RuntimeError, SignedRequest},
        runtime::{RuntimeConfig, RuntimeLimits, ServerRuntime},
    };
    struct RecoveringStore {
        inner: MemoryStore,
        fail: Rc<Cell<bool>>,
    }
    impl RegistryStore for RecoveringStore {
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            self.inner.snapshot()
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            self.inner.append_member(member)
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            self.inner.append_ack(ack)
        }
        fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
            if self.fail.get() {
                return Err(RuntimeError::Transport);
            }
            self.inner.append_revocation(revocation)
        }
    }
    let f = Fixture::new();
    let temp = crate::isolation::fixture::private_tempdir();
    let key_path = temp.path().join("keys");
    f.keys.save_new(&key_path).unwrap();
    // Revoking the local server requires another full server to remain.
    let mut bootstrap = f.config.bootstrap.clone();
    bootstrap
        .members
        .push(f.peer(&LocalDeviceKeys::generate().unwrap(), 22));
    let backend = Rc::new(RefCell::new(bootstrap));
    let fail = Rc::new(Cell::new(true));
    let open = || {
        ServerRuntime::open(
            RecoveringStore {
                inner: MemoryStore(backend.clone()),
                fail: fail.clone(),
            },
            LocalDeviceKeys::load(&key_path).unwrap(),
            RuntimeConfig {
                network: f.config.network.clone(),
                server_id: f.config.server_id.clone(),
                boot_id: BootId::random().unwrap(),
                limits: RuntimeLimits::default(),
            },
            &temp.path().join("runtime.redb"),
            |_, _| Ok(()),
        )
        .unwrap()
    };
    let sign = |id, time| {
        SignedRequest::sign(
            &f.admin,
            f.config.network.id.clone(),
            f.config.server_id.clone(),
            DeviceKind::Laptop,
            time,
            RpcRequest::Revoke {
                id,
                target: f.config.server_id.clone(),
            },
        )
        .unwrap()
    };
    let id = RevocationId::random().unwrap();
    let mut runtime = open();
    assert!(matches!(
        runtime.handle(sign(id.clone(), 2), "POST", "/v0/network/revoke", 2),
        Err(RuntimeError::Transport)
    ));
    assert!(backend.borrow().revocations.is_empty());
    assert!(runtime.desired_host_state(2).unwrap().peers.is_empty());
    drop(runtime);
    let mut runtime = open();
    assert!(runtime.desired_host_state(3).unwrap().peers.is_empty());
    fail.set(false);
    let RpcResponse::Revoked(revocation) = runtime
        .handle(sign(id.clone(), 3), "POST", "/v0/network/revoke", 3)
        .unwrap()
    else {
        panic!("wrong response")
    };
    assert_eq!(revocation.id, id);
    assert_eq!(backend.borrow().revocations.as_slice(), &[revocation]);
    assert!(backend.borrow().acks.is_empty()); // local persistence proves no remote enforcement
    assert!(runtime.desired_host_state(4).unwrap().peers.is_empty());
    assert!(matches!(
        runtime.handle(
            sign(RevocationId::random().unwrap(), 4),
            "POST",
            "/v0/network/revoke",
            4
        ),
        Err(RuntimeError::Denied)
    ));
}

#[test]
fn helper_projection_pins_custom_local_ssh_port_during_isolation() {
    let mut fixture = Fixture::new();
    let MemberKind::Server(info) = &mut fixture.config.bootstrap.members[1].kind else {
        unreachable!()
    };
    info.ssh_port = 2222;
    fixture.config.bootstrap.members[1]
        .sign(&fixture.admin, fixture.config.network.initial_admin.clone())
        .unwrap();
    fixture.config.wireguard_listen_port = 443;
    fixture.config.validate().unwrap();
    let mut snapshot = fixture.config.bootstrap.clone();
    // A peer server advertises a different SSH endpoint. It must not choose
    // the local helper port or add per-peer SSH listener fields.
    let peer_keys = LocalDeviceKeys::generate().unwrap();
    let peer = fixture.peer(&peer_keys, 2200);
    snapshot.members.insert(0, peer);
    for isolate in [false, true] {
        let bytes = projection::desired(
            &fixture.config,
            &fixture.keys,
            &snapshot,
            &super::tests::leases(&snapshot, 2),
            2,
            isolate,
        )
        .unwrap();
        let desired: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(desired["ssh_port"], 2222);
        assert_eq!(desired["listen_port"], 443);
        assert!(
            desired["peers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|peer| peer.get("ssh_port").is_none())
        );
        if isolate {
            assert_eq!(desired["peers"], serde_json::json!([]));
        }
    }
    fixture.revoke(&mut snapshot, &fixture.config.server_id);
    let bytes = projection::desired(
        &fixture.config,
        &fixture.keys,
        &snapshot,
        &super::tests::leases(&snapshot, 3),
        3,
        false,
    )
    .unwrap();
    let desired: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(desired["ssh_port"], 2222);
    assert_eq!(desired["peers"], serde_json::json!([]));
}

#[test]
fn node_config_wireguard_port_accepts_udp443_and_unprivileged() {
    let mut config = Fixture::new().config;
    for port in [443, 1024, 8787, 51820, u16::MAX] {
        config.wireguard_listen_port = port;
        config.validate().unwrap();
    }
    for port in [0, 22, 53, 80, 442, 444, 1023] {
        config.wireguard_listen_port = port;
        assert!(
            config.validate().is_err(),
            "accepted invalid WireGuard port {port}"
        );
    }
}

#[test]
fn trusted_authority_recheck_does_not_replay_or_consume_the_original_nonce() {
    use tako_network::{
        api::{ManagementAction, RpcResponse, SignedRequest},
        runtime::{RuntimeConfig, RuntimeLimits, ServerRuntime},
    };
    let fixture = Fixture::new();
    let temp = crate::isolation::fixture::private_tempdir();
    let snapshot = fixture.config.bootstrap.clone();
    let backend = Rc::new(RefCell::new(snapshot.clone()));
    let mut runtime = ServerRuntime::open(
        MemoryStore(backend.clone()),
        fixture.keys,
        RuntimeConfig {
            network: fixture.config.network.clone(),
            server_id: fixture.config.server_id.clone(),
            boot_id: BootId::random().unwrap(),
            limits: RuntimeLimits::default(),
        },
        &temp.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    let signed = SignedRequest::sign(
        &fixture.admin,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Laptop,
        2,
        RpcRequest::Authorize {
            action: ManagementAction::ReleaseImages {
                scope: Some("api/prod".parse().unwrap()),
                sha256: "a".repeat(64),
            },
        },
    )
    .unwrap();
    let original = runtime
        .handle(signed.clone(), "POST", "/v0/network/authorize", 2)
        .unwrap();
    let current = runtime.desired_host_state(500).unwrap().snapshot;
    let (control, _, _) = lifecycle::Control::new();
    control.publish_enforced(&current);
    for _ in 0..2 {
        let rechecked =
            authority::check(&fixture.config, &signed, &current, 500, true, &control).unwrap();
        assert_eq!(rechecked, original);
        assert!(matches!(rechecked, RpcResponse::Authorized { .. }));
    }
    assert_eq!(*backend.borrow(), snapshot); // no registry mutation
    drop(runtime);
    let journal = tako_network::runtime::verify_journal(&temp.path().join("runtime.redb")).unwrap();
    assert_eq!(journal.consumed_nonces, 1); // first authentication only
}
