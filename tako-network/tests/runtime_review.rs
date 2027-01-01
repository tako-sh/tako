#![allow(dead_code)]

include!("support/tempdir.rs");

mod support;

use std::{cell::RefCell, rc::Rc};
use tako_network::{
    api::{RpcRequest, RpcResponse, RuntimeError, RuntimeResult, SignedRequest},
    registry_store::RegistryStore,
    runtime::{RuntimeConfig, RuntimeLimits, ServerRuntime},
    *,
};

#[derive(Clone)]
struct Store(Rc<RefCell<RegistrySnapshot>>);

impl RegistryStore for Store {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        Ok(self.0.borrow().clone())
    }

    fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
        let mut snapshot = self.0.borrow_mut();
        if !snapshot.members.contains(member) {
            snapshot.members.push(member.clone());
        }
        Ok(())
    }

    fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
        let mut snapshot = self.0.borrow_mut();
        if !snapshot.revocations.contains(revocation) {
            snapshot.revocations.push(revocation.clone());
        }
        Ok(())
    }

    fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
        self.0.borrow_mut().acks.push(ack.clone());
        Ok(())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    admin: LocalDeviceKeys,
    laptop: LocalDeviceKeys,
    laptop_id: DeviceId,
    config: RuntimeConfig,
}

impl Fixture {
    fn new(expiry: Option<u64>) -> Self {
        let (mut snapshot, admin, admin_id) = support::bootstrap();
        let dir = private_tempdir();
        let server_keys = LocalDeviceKeys::generate().unwrap();
        server_keys.save_new(&dir.path().join("keys")).unwrap();
        let server_id = server_keys
            .device_id(&snapshot.network.id, DeviceKind::Server)
            .unwrap();
        let server = snapshot
            .approve_independent_root(
                support::verified(&server_keys, &snapshot.network.id, DeviceKind::Server, 2),
                Approval {
                    kind: MemberKind::Server(ServerInfo {
                        wireguard_endpoint: "203.0.113.7:51820".parse().unwrap(),
                        ssh_host_key: server_keys.ssh_public_key().unwrap(),
                        ssh_port: 22,
                        https_port: 443,
                        https_certificate_pem: Some(support::certificate_pem()),
                        https_spki_sha256: None,
                    }),
                    permissions: support::admin(),
                    approved_by: None,
                    independent_root: true,
                    created_at: 2,
                    expires_at: None,
                    client: None,
                },
                &admin,
                admin_id.clone(),
            )
            .unwrap();
        snapshot.members.push(server);
        let laptop = LocalDeviceKeys::generate().unwrap();
        let laptop_id = laptop
            .device_id(&snapshot.network.id, DeviceKind::Laptop)
            .unwrap();
        // A full laptop: servers peer only with full clients and servers.
        let mut approval = support::approval(
            MemberKind::Laptop,
            Permissions::Full,
            Some(admin_id.clone()),
            3,
        );
        approval.expires_at = expiry;
        let member = snapshot
            .approve(
                support::verified(&laptop, &snapshot.network.id, DeviceKind::Laptop, 3),
                approval,
                &admin,
                admin_id.clone(),
            )
            .unwrap();
        snapshot.members.push(member);
        let config = RuntimeConfig {
            network: snapshot.network.clone(),
            server_id,
            boot_id: BootId::random().unwrap(),
            limits: RuntimeLimits::default(),
        };
        Self {
            dir,
            store: Store(Rc::new(RefCell::new(snapshot))),
            admin,
            laptop,
            laptop_id,
            config,
        }
    }

    fn add_second_server(&self) {
        let keys = LocalDeviceKeys::generate().unwrap();
        let mut snapshot = self.store.0.borrow_mut();
        let admin = snapshot.network.initial_admin.clone();
        let _device_id = keys
            .device_id(&snapshot.network.id, DeviceKind::Server)
            .unwrap();
        let member = snapshot
            .approve(
                support::verified_named(
                    &keys,
                    &snapshot.network.id,
                    DeviceKind::Server,
                    "second-server",
                    3,
                ),
                Approval {
                    kind: MemberKind::Server(ServerInfo {
                        wireguard_endpoint: "203.0.113.8:51820".parse().unwrap(),
                        ssh_host_key: keys.ssh_public_key().unwrap(),
                        ssh_port: 22,
                        https_port: 443,
                        https_certificate_pem: Some(support::certificate_pem()),
                        https_spki_sha256: None,
                    }),
                    permissions: support::admin(),
                    approved_by: Some(admin.clone()),
                    independent_root: false,
                    created_at: 3,
                    expires_at: None,
                    client: None,
                },
                &self.admin,
                admin,
            )
            .unwrap();
        snapshot.members.push(member);
    }

    fn open(&self) -> ServerRuntime<Store> {
        ServerRuntime::open(
            self.store.clone(),
            LocalDeviceKeys::load(&self.dir.path().join("keys")).unwrap(),
            self.config.clone(),
            &self.dir.path().join("runtime.redb"),
            |_, _| Ok(()),
        )
        .unwrap()
    }

    fn call<S: RegistryStore>(
        &self,
        runtime: &mut ServerRuntime<S>,
        keys: &LocalDeviceKeys,
        request: RpcRequest,
        timestamp: u64,
        now: u64,
    ) -> RuntimeResult<RpcResponse> {
        let path = request.path();
        runtime.handle(
            SignedRequest::sign(
                keys,
                self.config.network.id.clone(),
                self.config.server_id.clone(),
                DeviceKind::Laptop,
                timestamp,
                request,
            )?,
            "POST",
            path,
            now,
        )
    }

    fn establish_tunnel<S: RegistryStore>(&self, runtime: &mut ServerRuntime<S>, now: u64) {
        self.call(
            runtime,
            &self.laptop,
            RpcRequest::WireguardKey {
                generation: RequestId::random().unwrap(),
            },
            now,
            now,
        )
        .unwrap();
        assert!(
            runtime
                .desired_host_state(now)
                .unwrap()
                .peers
                .iter()
                .any(|peer| peer.device_id == self.laptop_id)
        );
    }
}

#[test]
fn observed_revocation_survives_store_rollback_and_reopen() {
    for restart in [false, true] {
        let fixture = Fixture::new(None);
        let before_revocation = fixture.store.0.borrow().clone();
        let mut runtime = fixture.open();
        fixture.establish_tunnel(&mut runtime, 5);
        fixture
            .call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::Revoke {
                    id: RevocationId::random().unwrap(),
                    target: fixture.laptop_id.clone(),
                },
                10,
                10,
            )
            .unwrap();
        let denied = runtime.desired_host_state(11).unwrap();
        assert!(
            !denied
                .peers
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
        runtime.acknowledge_applied(&denied.snapshot).unwrap();
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 11, 11),
            Err(RuntimeError::Denied)
        ));

        *fixture.store.0.borrow_mut() = before_revocation;
        if restart {
            drop(runtime);
            runtime = fixture.open();
        }
        let restored = runtime.desired_host_state(12).unwrap();
        assert!(
            !restored
                .peers
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
        assert!(
            !restored
                .ssh_authorizations
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 12, 12),
            Err(RuntimeError::Denied)
        ));
    }
}

#[test]
fn host_projection_enforces_persisted_clock_floor() {
    for restart in [false, true] {
        let fixture = Fixture::new(Some(30));
        let mut runtime = fixture.open();
        fixture.establish_tunnel(&mut runtime, 10);
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 40, 40)
            .unwrap();
        let expired = runtime.desired_host_state(40).unwrap();
        assert!(
            !expired
                .peers
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
        if restart {
            drop(runtime);
            runtime = fixture.open();
        }
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 20, 20),
            Err(RuntimeError::Invalid("server clock moved backwards"))
        ));
        assert!(matches!(
            runtime.desired_host_state(20),
            Err(RuntimeError::Invalid("server clock moved backwards"))
        ));
    }
}

#[test]
fn member_replay_quota_reserves_revocation_capacity() {
    for budget in [1, 3, 16] {
        let mut fixture = Fixture::new(None);
        fixture.config.limits.max_replays = budget;
        let mut runtime = fixture.open();
        fixture
            .call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 130, 10)
            .unwrap();
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 130, 10),
            Err(RuntimeError::Capacity("replays"))
        ));
        drop(runtime);
        let mut runtime = fixture.open();
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::Revoke {
                    id: RevocationId::random().unwrap(),
                    target: fixture.laptop_id.clone(),
                },
                10,
                10
            ),
            Ok(RpcResponse::Revoked(_))
        ));
        assert!(
            !runtime
                .desired_host_state(10)
                .unwrap()
                .peers
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
    }
}

#[test]
fn projection_alone_advances_clock_across_reopen() {
    let fixture = Fixture::new(Some(30));
    let mut runtime = fixture.open();
    fixture.establish_tunnel(&mut runtime, 10);
    assert!(
        !runtime
            .desired_host_state(40)
            .unwrap()
            .peers
            .iter()
            .any(|p| p.device_id == fixture.laptop_id)
    );
    drop(runtime);
    let mut runtime = fixture.open();
    assert!(matches!(
        runtime.desired_host_state(20),
        Err(RuntimeError::Invalid("server clock moved backwards"))
    ));
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 20, 20),
        Err(RuntimeError::Invalid("server clock moved backwards"))
    ));
}

#[test]
fn replay_quotas_never_evict_unexpired_nonces() {
    let mut fixture = Fixture::new(None);
    fixture.config.limits.max_replays = 3;
    let mut runtime = fixture.open();
    let envelope = SignedRequest::sign(
        &fixture.admin,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Laptop,
        130,
        RpcRequest::Snapshot,
    )
    .unwrap();
    runtime
        .handle(envelope.clone(), "POST", RpcRequest::Snapshot.path(), 10)
        .unwrap();
    fixture
        .call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 130, 10)
        .unwrap();
    drop(runtime);
    let mut runtime = fixture.open();
    for now in [10, 250] {
        assert!(matches!(
            runtime.handle(envelope.clone(), "POST", RpcRequest::Snapshot.path(), now),
            Err(RuntimeError::Replay)
        ));
        assert!(matches!(
            fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, now, now),
            Err(RuntimeError::Capacity("replays"))
        ));
    }
    fixture
        .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 251, 251)
        .unwrap();
}

#[test]
fn observed_authority_cannot_be_replaced_after_reopen() {
    let fixture = Fixture::new(None);
    drop(fixture.open());
    {
        let members = &mut fixture.store.0.borrow_mut().members;
        members[2].permissions = if members[2].permissions.is_full() {
            tako_network::Permissions::Deploy(Default::default())
        } else {
            tako_network::Permissions::Full
        };
    }
    let mut runtime = ServerRuntime::open(
        fixture.store.clone(),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    // The conflicting replicated row is quarantined; the accepted authority
    // remains in force for unrelated operations.
    let snapshot = runtime.snapshot().unwrap();
    assert_eq!(snapshot.members[2].permissions, Permissions::Full);
    assert!(snapshot.is_full(&fixture.laptop_id, 10).unwrap());
}

#[test]
fn oversized_store_delivery_is_quarantined_without_wedging_other_records() {
    let fixture = Fixture::new(None);
    let original = fixture.store.0.borrow().clone();
    let mut runtime = fixture.open();
    let member = original.members[2].clone();
    fixture.store.0.borrow_mut().members =
        vec![member; tako_network::registry_store::MAX_REGISTRY_ROWS + 1];
    let desired = runtime.desired_host_state(10).unwrap();
    assert_eq!(desired.snapshot.members.len(), original.members.len());
    *fixture.store.0.borrow_mut() = original.clone();
    runtime.desired_host_state(11).unwrap();
    drop(runtime);
    let mut runtime = ServerRuntime::open(
        fixture.store.clone(),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(
        runtime.snapshot().unwrap().members.len(),
        original.members.len()
    );
}

#[test]
fn revocation_receipt_is_durable_before_any_projection_or_ack() {
    let fixture = Fixture::new(None);
    let original = fixture.store.0.borrow().clone();
    let mut runtime = fixture.open();
    fixture
        .call(
            &mut runtime,
            &fixture.admin,
            RpcRequest::Revoke {
                id: RevocationId::random().unwrap(),
                target: fixture.laptop_id.clone(),
            },
            10,
            10,
        )
        .unwrap();
    *fixture.store.0.borrow_mut() = original;
    drop(runtime);
    let mut runtime = fixture.open();
    assert!(
        !runtime
            .desired_host_state(11)
            .unwrap()
            .peers
            .iter()
            .any(|p| p.device_id == fixture.laptop_id)
    );
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.laptop, RpcRequest::Snapshot, 11, 11),
        Err(RuntimeError::Denied)
    ));
}

#[test]
fn failed_denial_publication_retains_local_intent_and_retries_after_reopen() {
    struct Unavailable(Store);
    impl RegistryStore for Unavailable {
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            self.0.snapshot()
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            self.0.append_member(member)
        }
        fn append_revocation(&mut self, _: &Revocation) -> RuntimeResult<()> {
            Err(RuntimeError::Transport)
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            self.0.append_ack(ack)
        }
    }
    let fixture = Fixture::new(None);
    let mut runtime = ServerRuntime::open(
        Unavailable(fixture.store.clone()),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    let request = RpcRequest::Revoke {
        id: RevocationId::random().unwrap(),
        target: fixture.laptop_id.clone(),
    };
    let signed = SignedRequest::sign(
        &fixture.admin,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Laptop,
        10,
        request.clone(),
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(signed, "POST", request.path(), 10),
        Err(RuntimeError::Transport)
    ));
    assert!(fixture.store.0.borrow().revocations.is_empty());
    drop(runtime);
    let mut runtime = fixture.open();
    assert!(
        !runtime
            .desired_host_state(11)
            .unwrap()
            .peers
            .iter()
            .any(|p| p.device_id == fixture.laptop_id)
    );
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, request, 11, 11),
        Ok(RpcResponse::Revoked(_))
    ));
    assert_eq!(fixture.store.0.borrow().revocations.len(), 1);
}

#[derive(Clone, Copy)]
enum StoreFailure {
    AdmissionQuota,
    CandidateBytes,
    RevocationHistory,
    AckHistory,
}

struct FailingStore(Store, StoreFailure);

impl RegistryStore for FailingStore {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        self.0.snapshot()
    }
    fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
        match self.1 {
            StoreFailure::AdmissionQuota => Err(RuntimeError::Capacity("registry admissions")),
            StoreFailure::CandidateBytes => Err(RuntimeError::Capacity("registry record")),
            _ => self.0.append_member(member),
        }
    }
    fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
        match self.1 {
            StoreFailure::RevocationHistory => Err(RuntimeError::Capacity("registry projection")),
            _ => self.0.append_revocation(revocation),
        }
    }
    fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
        match self.1 {
            StoreFailure::AckHistory => Err(RuntimeError::Capacity("registry stored record")),
            _ => self.0.append_ack(ack),
        }
    }
}

#[test]
fn candidate_capacity_rejection_does_not_latch_the_runtime() {
    for fault in [StoreFailure::AdmissionQuota, StoreFailure::CandidateBytes] {
        let fixture = Fixture::new(None);
        let mut runtime = ServerRuntime::open(
            FailingStore(fixture.store.clone(), fault),
            LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
            fixture.config.clone(),
            &fixture.dir.path().join("runtime.redb"),
            |_, _| Ok(()),
        )
        .unwrap();
        fixture.establish_tunnel(&mut runtime, 9);
        let applicant = LocalDeviceKeys::generate().unwrap();
        let grant = tako_network::api::ApproveRequest {
            pending_id: RequestId::random().unwrap(),
            request: applicant
                .enrollment_request(None, DeviceKind::Laptop, "applicant".parse().unwrap())
                .unwrap(),
            kind: MemberKind::Laptop,
            permissions: Permissions::Deploy(Default::default()),
            expires_at: 1000,
            member_expires_at: None,
            client: Some("test-laptop".parse().unwrap()),
        };
        fixture
            .call(
                &mut runtime,
                &fixture.admin,
                RpcRequest::Approve(Box::new(grant.clone())),
                10,
                10,
            )
            .unwrap();
        let RpcResponse::Challenge {
            challenge_id,
            challenge,
        } = fixture
            .call(
                &mut runtime,
                &applicant,
                RpcRequest::Begin {
                    pending_id: grant.pending_id.clone(),
                },
                11,
                11,
            )
            .unwrap()
        else {
            panic!("expected challenge")
        };
        let proof = applicant
            .answer_challenge(&challenge, &grant.request, 12)
            .unwrap();
        assert!(matches!(
            fixture.call(
                &mut runtime,
                &applicant,
                RpcRequest::Complete {
                    pending_id: grant.pending_id,
                    challenge_id,
                    proof,
                },
                12,
                12
            ),
            Err(RuntimeError::Capacity(
                "registry admissions" | "registry record"
            ))
        ));
        assert!(
            runtime
                .desired_host_state(13)
                .unwrap()
                .peers
                .iter()
                .any(|p| p.device_id == fixture.laptop_id)
        );
        drop(runtime);
        let mut runtime = fixture.open();
        fixture
            .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 14, 14)
            .unwrap();
    }
}

#[test]
fn capacity_in_denial_or_ack_publication_isolated_without_global_latch() {
    for fault in [StoreFailure::RevocationHistory, StoreFailure::AckHistory] {
        let fixture = Fixture::new(None);
        let original = fixture.store.0.borrow().clone();
        let mut runtime = ServerRuntime::open(
            FailingStore(fixture.store.clone(), fault),
            LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
            fixture.config.clone(),
            &fixture.dir.path().join("runtime.redb"),
            |_, _| Ok(()),
        )
        .unwrap();
        let command = RpcRequest::Revoke {
            id: RevocationId::random().unwrap(),
            target: fixture.laptop_id.clone(),
        };
        let revoke = fixture.call(&mut runtime, &fixture.admin, command.clone(), 10, 10);
        let RpcRequest::Revoke { id, .. } = &command else {
            unreachable!()
        };
        match fault {
            StoreFailure::RevocationHistory => {
                assert!(matches!(revoke, Err(RuntimeError::Capacity(_))));
                assert!(fixture.store.0.borrow().revocations.is_empty());
                assert!(runtime.snapshot().unwrap().revocations.is_empty());
                assert!(matches!(
                    runtime.republish_revocation(id),
                    Err(RuntimeError::Invalid("revocation is not recorded"))
                ));
                // Unrelated operations continue without a global latch.
                runtime.desired_host_state(11).unwrap();
                fixture
                    .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 11, 11)
                    .unwrap();
            }
            StoreFailure::AckHistory => {
                revoke.unwrap();
                let applied = runtime.desired_host_state(11).unwrap().snapshot;
                assert!(matches!(
                    runtime.acknowledge_applied(&applied),
                    Err(RuntimeError::Capacity(_))
                ));
                assert_eq!(runtime.snapshot().unwrap().revocations.len(), 1);
                assert!(fixture.store.0.borrow().acks.is_empty());
                // Unrelated reads and new boots remain usable without a latch.
                runtime.desired_host_state(11).unwrap();
                fixture
                    .call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 11, 11)
                    .unwrap();
            }
            _ => unreachable!(),
        }
        *fixture.store.0.borrow_mut() = original;
        drop(runtime);
        let mut runtime = fixture.open();
        let snapshot = runtime.snapshot().unwrap();
        assert_eq!(
            snapshot.revocations.len(),
            usize::from(matches!(fault, StoreFailure::AckHistory))
        );
    }
}

#[test]
fn rereview_full_ordinary_pool_still_allows_administrative_revocation() {
    let mut fixture = Fixture::new(None);
    fixture.config.limits.max_replays = 16;
    let root = fixture.config.network.initial_admin.clone();
    let others: Vec<_> = (0..15)
        .map(|_| {
            support::add_laptop(
                &mut fixture.store.0.borrow_mut(),
                &root,
                Permissions::Deploy(Default::default()),
                false,
                4,
            )
            .0
        })
        .collect();
    let mut runtime = fixture.open();
    for keys in std::iter::once(&fixture.laptop).chain(others.iter()) {
        fixture
            .call(&mut runtime, keys, RpcRequest::Snapshot, 130, 10)
            .unwrap();
    }
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 130, 10),
        Err(RuntimeError::Capacity("replays"))
    ));
    drop(runtime);
    let mut runtime = fixture.open();
    fixture
        .call(
            &mut runtime,
            &fixture.admin,
            RpcRequest::Revoke {
                id: RevocationId::random().unwrap(),
                target: fixture.laptop_id.clone(),
            },
            10,
            10,
        )
        .unwrap();
    assert!(matches!(
        fixture.call(
            &mut runtime,
            &fixture.admin,
            RpcRequest::Revoke {
                id: RevocationId::random().unwrap(),
                target: others[0]
                    .device_id(&fixture.config.network.id, DeviceKind::Laptop)
                    .unwrap()
            },
            10,
            10
        ),
        Err(RuntimeError::Capacity("replays"))
    ));
    let keys = LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap();
    let request = RpcRequest::Revoke {
        id: RevocationId::random().unwrap(),
        target: others[0]
            .device_id(&fixture.config.network.id, DeviceKind::Laptop)
            .unwrap(),
    };
    let path = request.path();
    let signed = SignedRequest::sign(
        &keys,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Server,
        10,
        request,
    )
    .unwrap();
    runtime.handle(signed, "POST", path, 10).unwrap();
    assert_eq!(fixture.store.0.borrow().revocations.len(), 2);
}

#[test]
fn a_refused_server_retirement_never_enters_the_registry() {
    let fixture = Fixture::new(None);
    fixture.add_second_server();
    let mut runtime = ServerRuntime::open(
        fixture.store.clone(),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |config, change| {
            assert!(
                matches!(change, tako_network::runtime::DirectoryChange::Retire(target)
                if *target == config.server_id)
            );
            Err(RuntimeError::Conflict("removal pending"))
        },
    )
    .unwrap();
    let request = RpcRequest::Revoke {
        id: RevocationId::random().unwrap(),
        target: fixture.config.server_id.clone(),
    };
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, request.clone(), 10, 10),
        Err(RuntimeError::Conflict("removal pending"))
    ));
    assert!(runtime.snapshot().unwrap().revocations.is_empty());
    assert!(fixture.store.0.borrow().revocations.is_empty());
    drop(runtime);
    let mut runtime = fixture.open();
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, request, 11, 11),
        Ok(RpcResponse::Revoked(_))
    ));
}

#[test]
fn failed_serving_server_denial_rolls_back_and_can_retry() {
    struct FailPublication(Store);
    impl RegistryStore for FailPublication {
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            self.0.snapshot()
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            self.0.append_member(member)
        }
        fn append_revocation(&mut self, _: &Revocation) -> RuntimeResult<()> {
            Err(RuntimeError::Transport)
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            self.0.append_ack(ack)
        }
    }
    let fixture = Fixture::new(None);
    fixture.add_second_server();
    let target = fixture.config.server_id.clone();
    let request = RpcRequest::Revoke {
        id: RevocationId::random().unwrap(),
        target,
    };
    let mut runtime = ServerRuntime::open(
        FailPublication(fixture.store.clone()),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    let signed = SignedRequest::sign(
        &fixture.admin,
        fixture.config.network.id.clone(),
        fixture.config.server_id.clone(),
        DeviceKind::Laptop,
        10,
        request.clone(),
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(signed, "POST", request.path(), 10),
        Err(RuntimeError::Transport)
    ));
    // Neither the observed journal nor the store commits a failed append.
    assert!(runtime.snapshot().unwrap().revocations.is_empty());
    assert!(fixture.store.0.borrow().revocations.is_empty());
    drop(runtime);
    let mut runtime = fixture.open();
    let RpcResponse::Revoked(denial) = fixture
        .call(&mut runtime, &fixture.admin, request.clone(), 11, 11)
        .unwrap()
    else {
        panic!("expected revocation");
    };
    assert_eq!(fixture.store.0.borrow().revocations, vec![denial]);
    let desired = runtime.desired_host_state(11).unwrap();
    assert!(desired.peers.is_empty());
    assert!(desired.ssh_authorizations.is_empty());
    assert!(matches!(
        fixture.call(&mut runtime, &fixture.admin, RpcRequest::Snapshot, 11, 11),
        Err(RuntimeError::Denied)
    ));
}

#[test]
fn snapshot_read_capacity_failure_does_not_latch_other_operations() {
    struct FailingRead(Store, bool);
    impl RegistryStore for FailingRead {
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            if std::mem::take(&mut self.1) {
                self.0.snapshot()
            } else {
                Err(RuntimeError::Capacity("registry record"))
            }
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            self.0.append_member(member)
        }
        fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
            self.0.append_revocation(revocation)
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            self.0.append_ack(ack)
        }
    }
    let fixture = Fixture::new(None);
    let mut runtime = ServerRuntime::open(
        FailingRead(fixture.store.clone(), true),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    assert!(matches!(
        runtime.desired_host_state(10),
        Err(RuntimeError::Capacity("registry record"))
    ));
    assert!(matches!(
        runtime.desired_host_state(11),
        Err(RuntimeError::Capacity("registry record"))
    ));
    drop(runtime);
    let runtime = ServerRuntime::open(
        FailingRead(fixture.store.clone(), true),
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    );
    assert!(runtime.is_ok());
}

#[test]
fn failed_publication_rolls_back_and_republication_restores_exact_denial() {
    use std::cell::Cell;
    struct PublicationStore {
        inner: Store,
        publication_down: Rc<Cell<bool>>,
        reads_down: Rc<Cell<bool>>,
        writes: Rc<Cell<usize>>,
    }
    impl RegistryStore for PublicationStore {
        fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
            if self.reads_down.get() {
                Err(RuntimeError::Transport)
            } else {
                self.inner.snapshot()
            }
        }
        fn append_member(&mut self, member: &Member) -> RuntimeResult<()> {
            self.inner.append_member(member)
        }
        fn append_revocation(&mut self, revocation: &Revocation) -> RuntimeResult<()> {
            self.writes.set(self.writes.get() + 1);
            if self.publication_down.get() {
                Err(RuntimeError::Transport)
            } else {
                self.inner.append_revocation(revocation)
            }
        }
        fn append_ack(&mut self, ack: &Ack) -> RuntimeResult<()> {
            self.inner.append_ack(ack)
        }
    }
    let fixture = Fixture::new(None);
    fixture.add_second_server();
    let publication_down = Rc::new(Cell::new(true));
    let reads_down = Rc::new(Cell::new(false));
    let writes = Rc::new(Cell::new(0));
    let mut runtime = ServerRuntime::open(
        PublicationStore {
            inner: fixture.store.clone(),
            publication_down: publication_down.clone(),
            reads_down: reads_down.clone(),
            writes: writes.clone(),
        },
        LocalDeviceKeys::load(&fixture.dir.path().join("keys")).unwrap(),
        fixture.config.clone(),
        &fixture.dir.path().join("runtime.redb"),
        |_, _| Ok(()),
    )
    .unwrap();
    let id = RevocationId::random().unwrap();
    assert!(matches!(
        fixture.call(
            &mut runtime,
            &fixture.admin,
            RpcRequest::Revoke {
                id: id.clone(),
                target: fixture.config.server_id.clone(),
            },
            10,
            10
        ),
        Err(RuntimeError::Transport)
    ));
    assert_eq!(writes.get(), 1);
    assert!(runtime.snapshot().unwrap().revocations.is_empty());
    assert!(fixture.store.0.borrow().revocations.is_empty());
    assert!(matches!(
        runtime.republish_revocation(&id),
        Err(RuntimeError::Invalid("revocation is not recorded"))
    ));
    publication_down.set(false);
    let before = fixture
        .call(
            &mut runtime,
            &fixture.admin,
            RpcRequest::Revoke {
                id: id.clone(),
                target: fixture.config.server_id.clone(),
            },
            11,
            11,
        )
        .unwrap();
    let RpcResponse::Revoked(before) = before else {
        panic!("expected revocation");
    };
    assert_eq!(writes.get(), 2);
    assert_eq!(fixture.store.0.borrow().revocations, vec![before.clone()]);
    // Simulate a store rollback after the accepted denial was observed.
    fixture.store.0.borrow_mut().revocations.clear();
    publication_down.set(true);
    assert!(matches!(
        runtime.republish_revocation(&id),
        Err(RuntimeError::Transport)
    ));
    assert!(fixture.store.0.borrow().revocations.is_empty());
    assert_eq!(
        runtime.snapshot().unwrap().revocations,
        vec![before.clone()]
    );
    publication_down.set(false);
    assert_eq!(runtime.republish_revocation(&id).unwrap(), before);
    assert_eq!(fixture.store.0.borrow().revocations, vec![before.clone()]);
    assert!(fixture.store.0.borrow().acks.is_empty());
}
