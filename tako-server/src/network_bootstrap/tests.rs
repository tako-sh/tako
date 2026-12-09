use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use tako_network::{
    BootstrapRequest, DeviceId, EnrollmentRequest, LocalDeviceKeys, Member, NetworkDescriptor,
    Permissions, ServerInfo, WgChallenge,
    api::RpcRequest,
    invitation::InvitationToken,
    pairing::{PairingAction, PairingRequest},
};

struct Fixture {
    _temp: tempfile::TempDir,
    data: PathBuf,
    host_key: PathBuf,
    binary: PathBuf,
    receipt: PathBuf,
    network: NetworkId,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let data = temp.path().join("data");
        fs::DirBuilder::new().mode(0o700).create(&data).unwrap();
        let host_key = temp.path().join("ssh_host_ed25519_key.pub");
        let key = LocalDeviceKeys::generate()
            .unwrap()
            .ssh_public_key()
            .unwrap();
        fs::write(&host_key, format!("{} operator@server\n", key.as_str())).unwrap();
        let binary = temp.path().join("corrosion");
        fs::write(&binary, b"test executable bytes").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let receipt = temp.path().join("corrosion.sha256");
        fs::write(
            &receipt,
            format!(
                "{}\n",
                hex::encode(openssl::sha::sha256(b"test executable bytes"))
            ),
        )
        .unwrap();
        Self {
            _temp: temp,
            data,
            host_key,
            binary,
            receipt,
            network: NetworkId::random().unwrap(),
        }
    }

    fn host(&self) -> Host<'_> {
        Host {
            host_key: &self.host_key,
            binary: &self.binary,
            receipt: &self.receipt,
            owner: unsafe { libc::geteuid() },
        }
    }

    fn prepare_request(&self) -> BootstrapRequest {
        BootstrapRequest::Prepare {
            network: self.network.clone(),
            name: "server".parse().unwrap(),
            wireguard_endpoint: "192.0.2.10:51820".parse().unwrap(),
            ssh_port: 22,
            https_port: 443,
        }
    }

    fn call(&self, request: BootstrapRequest) -> Result<BootstrapResponse> {
        handle(&self.data, request, &self.host(), &|| Ok(()))
    }

    fn prepare(&self) -> (EnrollmentRequest, ServerInfo) {
        match self.call(self.prepare_request()).unwrap() {
            BootstrapResponse::Prepared { request, server } => (request, server),
            _ => panic!("expected prepared identity"),
        }
    }

    fn snapshot(&self) -> RegistrySnapshot {
        let (request, server) = self.prepare();
        let device = request.device_id_for(&self.network).unwrap();
        RegistrySnapshot {
            network: NetworkDescriptor {
                name: "test".parse().unwrap(),
                id: self.network.clone(),
                initial_admin: device.clone(),
            },
            members: vec![Member {
                network_id: self.network.clone(),
                device_id: device,
                request,
                kind: MemberKind::Server(server),
                permissions: Permissions::Full,
                approved_by: None,
                independent_root: true,
                wg_verified: true,
                created_at: now() - 1,
                expires_at: None,
                client: None,
            }],
            revocations: vec![],
            acks: vec![],
        }
    }

    fn seed_pairing_grant(&self, token: &InvitationToken) -> Directory {
        let data = Directory::open(&self.data, true).unwrap();
        data.write(
            "pairing-state.json",
            &serde_json::to_vec(&serde_json::json!({
                "version":0, "token_hash":token.hash().unwrap(), "expires_at":now()+60,
                "host":{"wireguard_endpoint":"192.0.2.10:51820","https_port":443,"ssh_port":22},
                "claim":null
            }))
            .unwrap(),
        )
        .unwrap();
        data
    }

    fn network_dir(&self) -> PathBuf {
        self.data.join("networks").join(self.network.to_string())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn prepare_answer_sign_install_and_retry_preserve_identity() {
    let f = Fixture::new();
    let (request, server) = f.prepare();
    assert_eq!(f.prepare(), (request.clone(), server));
    let (challenge, pending) =
        WgChallenge::begin(&request, f.network.clone(), now(), now() + 60).unwrap();
    let BootstrapResponse::Proof { proof } = f
        .call(BootstrapRequest::Answer {
            network: f.network.clone(),
            challenge,
        })
        .unwrap()
    else {
        panic!("expected proof")
    };
    pending.verify(&proof, now()).unwrap();
    let destination: DeviceId = "ab".repeat(32).parse().unwrap();
    let BootstrapResponse::Signed { request: signed } = f
        .call(BootstrapRequest::Sign {
            network: f.network.clone(),
            server: destination.clone(),
            request: RpcRequest::Snapshot,
        })
        .unwrap()
    else {
        panic!("expected signed request")
    };
    assert_eq!(signed.server_id, destination);
    assert_eq!(signed.network_id, f.network);
    assert_eq!(signed.signer, request.device_id_for(&f.network).unwrap());
    assert!(!signed.signature.is_empty());
    SignedRequest::from_slice(&serde_json::to_vec(&signed).unwrap()).unwrap();
    let snapshot = f.snapshot();
    f.call(BootstrapRequest::Install {
        snapshot: snapshot.clone(),
    })
    .unwrap();
    let config_bytes = fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap();
    let token = fs::read(f.network_dir().join(TOKEN_FILE)).unwrap();
    let inode = fs::metadata(f.data.join(NODE_CONFIG_FILE)).unwrap().ino();
    f.call(BootstrapRequest::Install { snapshot }).unwrap();
    assert_eq!(
        fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap(),
        config_bytes
    );
    assert_eq!(
        fs::metadata(f.data.join(NODE_CONFIG_FILE)).unwrap().ino(),
        inode
    );
    assert_eq!(fs::read(f.network_dir().join(TOKEN_FILE)).unwrap(), token);
    let config = NodeConfig::load(&f.data).unwrap();
    assert_eq!(config.files.keys, "device-keys.json");
    assert_eq!(config.wireguard_listen_port, 51820);
    for path in [
        f.data.join(NODE_CONFIG_FILE),
        f.network_dir().join(TOKEN_FILE),
    ] {
        let metadata = fs::metadata(path).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!(metadata.nlink(), 1);
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    }
    assert_eq!(
        fs::metadata(f.network_dir()).unwrap().mode() & 0o7777,
        0o700
    );
}

#[test]
fn pairing_resumes_after_a_crash_between_claim_reservation_and_identity_publication() {
    use hyper::StatusCode;
    let f = Fixture::new();
    let token = InvitationToken::random().unwrap();
    let resume = InvitationToken::random().unwrap();
    f.seed_pairing_grant(&token);
    let owner = LocalDeviceKeys::generate()
        .unwrap()
        .device_id(&f.network, DeviceKind::Laptop)
        .unwrap();
    let claim = || PairingAction::Claim {
        token: token.clone(),
        owner: owner.clone(),
        network: f.network.clone(),
        name: "edge".parse().unwrap(),
    };
    let send = |action, interrupt| {
        crate::pairing::handle(
            &f.data,
            PairingRequest {
                resume: resume.clone(),
                action,
            },
            now(),
            |request, reserve_claim| {
                handle(&f.data, request, &f.host(), &|| {
                    reserve_claim()?;
                    if interrupt {
                        return Err("interrupted before identity publication".into());
                    }
                    Ok(())
                })
            },
        )
    };

    let good_key = fs::read(&f.host_key).unwrap();
    fs::write(&f.host_key, b"invalid host key").unwrap();
    assert_eq!(
        send(claim(), false).err(),
        Some(StatusCode::UNPROCESSABLE_ENTITY)
    );
    assert_eq!(
        send(PairingAction::Resume, false).err(),
        Some(StatusCode::FORBIDDEN)
    );
    fs::write(&f.host_key, good_key).unwrap();

    assert_eq!(
        send(claim(), true).err(),
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    );
    assert!(!f.network_dir().exists());
    let stage = f
        .data
        .join("networks")
        .join(format!("pairing-stage-{}", f.network));
    assert!(stage.is_dir());

    let BootstrapResponse::Prepared { request, .. } = send(PairingAction::Resume, false).unwrap()
    else {
        panic!("expected prepared server after resuming");
    };
    assert_eq!(request.name.as_str(), "edge");
    assert!(f.network_dir().is_dir());
    assert!(!stage.exists());
    assert_eq!(
        ServerIdentity::load(&f.network_dir()).unwrap().request(),
        &request
    );
}

#[test]
fn pairing_installs_only_the_claim_owners_exact_first_snapshot_and_survives_a_lost_reply() {
    use tako_network::{Approval, MemberKind, pairing::sign_install};
    let f = Fixture::new();
    let owner_keys = LocalDeviceKeys::generate().unwrap();
    let owner = owner_keys
        .device_id(&f.network, DeviceKind::Laptop)
        .unwrap();
    let token = InvitationToken::random().unwrap();
    let resume = InvitationToken::random().unwrap();
    let data = f.seed_pairing_grant(&token);
    let call = |action| {
        crate::pairing::handle(
            &f.data,
            PairingRequest {
                resume: resume.clone(),
                action,
            },
            now(),
            |req, reserve_claim| handle(&f.data, req, &f.host(), reserve_claim),
        )
    };
    let BootstrapResponse::Prepared { request, server } = call(PairingAction::Claim {
        token,
        owner: owner.clone(),
        network: f.network.clone(),
        name: "edge".parse().unwrap(),
    })
    .unwrap() else {
        panic!("expected prepared server")
    };
    let device = request.device_id_for(&f.network).unwrap();
    let mut snapshot = RegistrySnapshot {
        network: NetworkDescriptor {
            name: "production".parse().unwrap(),
            id: f.network.clone(),
            initial_admin: owner.clone(),
        },
        members: vec![],
        revocations: vec![],
        acks: vec![],
    };
    let laptop = owner_keys
        .enrollment_request(
            Some(f.network.clone()),
            DeviceKind::Laptop,
            "operator".parse().unwrap(),
        )
        .unwrap();
    let (challenge, pending) =
        WgChallenge::begin(&laptop, f.network.clone(), now(), now() + 60).unwrap();
    let proof = owner_keys
        .answer_challenge(&challenge, &laptop, now())
        .unwrap();
    let member = snapshot
        .approve(
            pending.verify(&proof, now()).unwrap(),
            Approval {
                kind: MemberKind::Laptop,
                permissions: Permissions::Full,
                approved_by: None,
                independent_root: false,
                created_at: now(),
                expires_at: None,
                client: Some("operator".parse().unwrap()),
            },
        )
        .unwrap();
    snapshot.members.push(member);
    let (challenge, pending) =
        WgChallenge::begin(&request, f.network.clone(), now(), now() + 60).unwrap();
    let BootstrapResponse::Proof { proof } = call(PairingAction::Answer { challenge }).unwrap()
    else {
        panic!("expected host proof")
    };
    let member = snapshot
        .approve_independent_root(
            pending.verify(&proof, now()).unwrap(),
            Approval {
                kind: MemberKind::Server(server),
                permissions: Permissions::Full,
                approved_by: None,
                independent_root: true,
                created_at: now(),
                expires_at: None,
                client: None,
            },
        )
        .unwrap();
    snapshot.members.push(member);
    // Client access alone cannot mint records in the supplied bootstrap. Even a
    // copied public admin identity needs a claim-specific hybrid signature.
    let sign = |keys: &LocalDeviceKeys, snapshot: &RegistrySnapshot| PairingAction::Install {
        snapshot: snapshot.clone(),
        signature: sign_install(keys, &resume, snapshot).unwrap(),
        attestation: None,
    };
    assert!(call(sign(&LocalDeviceKeys::generate().unwrap(), &snapshot)).is_err());
    assert!(!data.exists(NODE_CONFIG_FILE).unwrap());
    assert!(
        call(PairingAction::Begin {
            issuer: owner,
            pending_id: tako_network::RequestId::random().unwrap()
        })
        .is_err()
    );
    // Installation must also recover a pending TLS leaf renewal from an
    // earlier attempt. The prepared device identity and pins remain identical.
    let dir = Directory::open(&f.network_dir(), true).unwrap();
    let leaf_update = |name| {
        let bytes = dir.read(name, 64 * 1024).unwrap();
        let pem = std::str::from_utf8(&bytes).unwrap();
        serde_json::json!({"previous_pem": pem, "replacement_pem": pem})
    };
    let metadata = dir.read("identity-prepared.json", 64 * 1024).unwrap();
    let journal = serde_json::json!({
        "version": 0,
        "prepared_digest": tako_network::KeyFingerprint::of_bytes(&metadata),
        "https": leaf_update("https-leaf.pem"),
        "gossip": leaf_update("gossip-leaf.pem"),
    });
    dir.write("leaf-renewal.json", &serde_json::to_vec(&journal).unwrap())
        .unwrap();
    // Simulate loss between the durable commit and receipt by the workstation.
    drop(call(sign(&owner_keys, &snapshot)).unwrap());
    assert!(!dir.exists("leaf-renewal.json").unwrap());
    let committed = NodeConfig::load(&f.data).unwrap();
    assert_eq!(committed.server_id, device);
    assert_eq!(committed.bootstrap, snapshot);
    assert_eq!(
        call(sign(&owner_keys, &snapshot)).err(),
        Some(hyper::StatusCode::GONE)
    );
    assert_eq!(
        NodeConfig::load(&f.data).unwrap().bootstrap.members.len(),
        2
    );
}

#[test]
fn interrupted_private_preparation_stage_is_rebuilt_before_publishing() {
    let f = Fixture::new();
    let networks = f.data.join("networks");
    let stage = networks.join(format!("pairing-stage-{}", f.network));
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&stage)
        .unwrap();
    fs::write(stage.join("prepare-started"), b"1\n").unwrap();
    let (request, _) = f.prepare();
    assert!(!stage.exists());
    assert_eq!(f.prepare().0, request);
}

#[test]
fn mandatory_proxy_protocol_is_rejected_before_identity_creation() {
    let f = Fixture::new();
    fs::write(
        f.data.join("config.json"),
        br#"{"trusted_proxy":{"proxy_protocol":true,"trusted_cidrs":["10.0.0.0/8"]}}"#,
    )
    .unwrap();
    let error = f
        .call(f.prepare_request())
        .err()
        .expect("incompatible ingress must fail")
        .to_string();
    assert!(error.contains("direct TLS"));
    assert!(!f.data.join("networks").exists());
    fs::write(f.data.join("config.json"), b"{broken").unwrap();
    assert!(f.call(f.prepare_request()).is_err());
    assert!(!f.data.join("networks").exists());
}

#[test]
fn install_rejects_invalid_members_without_creating_config_or_token() {
    let f = Fixture::new();
    let valid = f.snapshot();
    for case in 0..12 {
        let mut snapshot = valid.clone();
        let member = &mut snapshot.members[0];
        match case {
            0 => snapshot.members.clear(),
            1 => member.permissions = tako_network::Permissions::Deploy(Default::default()),
            2 => member.wg_verified = false,
            3 => member.created_at = now() + 600,
            4 => {
                member.created_at = now() - 120;
                member.expires_at = Some(now() - 60);
            }
            5 => member.request.proof.clear(),
            6 => {
                if let MemberKind::Server(server) = &mut member.kind {
                    server.ssh_port = 2222;
                }
            }
            7 => {
                if let MemberKind::Server(server) = &mut member.kind {
                    server.https_spki_sha256 = None;
                }
            }
            8 => {
                member.independent_root = false;
                member.approved_by = Some("ab".repeat(32).parse().unwrap());
            }
            9 => {
                member.permissions =
                    tako_network::Permissions::Deploy(["app/prod".parse().unwrap()].into())
            }
            10 => {
                member.request = LocalDeviceKeys::generate()
                    .unwrap()
                    .enrollment_request(
                        Some(f.network.clone()),
                        DeviceKind::Server,
                        "different".parse().unwrap(),
                    )
                    .unwrap();
                member.device_id = member.request.device_id_for(&f.network).unwrap();
                snapshot.network.initial_admin = member.device_id.clone();
            }
            11 => {
                let root_keys = LocalDeviceKeys::generate().unwrap();
                let mut root = member.clone();
                root.request = root_keys
                    .enrollment_request(
                        Some(f.network.clone()),
                        DeviceKind::Laptop,
                        "root".parse().unwrap(),
                    )
                    .unwrap();
                root.device_id = root.request.device_id_for(&f.network).unwrap();
                root.kind = MemberKind::Laptop;
                root.request.proof.clear();
                snapshot.network.initial_admin = root.device_id.clone();
                snapshot.members.push(root);
            }
            _ => unreachable!(),
        }
        assert!(
            f.call(BootstrapRequest::Install { snapshot }).is_err(),
            "case {case}"
        );
        assert!(!f.data.join(NODE_CONFIG_FILE).exists());
        assert!(!f.network_dir().join(TOKEN_FILE).exists());
    }
    let mut revoked = valid.clone();
    revoked.revocations.push(
        tako_network::Revocation::of(
            tako_network::RevocationId::random().unwrap(),
            &valid.members[0],
            valid.members[0].device_id.clone(),
            [valid.members[0].device_id.clone()].into(),
            now(),
        )
        .unwrap(),
    );
    assert!(
        f.call(BootstrapRequest::Install { snapshot: revoked })
            .is_err()
    );
}

#[test]
fn installed_config_cannot_be_changed_or_repaired_implicitly() {
    let f = Fixture::new();
    let snapshot = f.snapshot();
    f.call(BootstrapRequest::Install {
        snapshot: snapshot.clone(),
    })
    .unwrap();
    let previous = fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap();
    let mut changed = snapshot.clone();
    changed.members[0].created_at -= 1;
    assert!(
        f.call(BootstrapRequest::Install { snapshot: changed })
            .is_err()
    );
    assert_eq!(fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap(), previous);
    fs::remove_file(f.network_dir().join(TOKEN_FILE)).unwrap();
    assert!(f.call(BootstrapRequest::Install { snapshot }).is_err());
    assert!(!f.network_dir().join(TOKEN_FILE).exists());
    let mut request = f.prepare_request();
    if let BootstrapRequest::Prepare { network, .. } = &mut request {
        *network = NetworkId::random().unwrap();
    }
    assert!(f.call(request).is_err());
}

#[test]
fn installation_retry_accepts_new_members_without_replacing_bootstrap() {
    let f = Fixture::new();
    let mut snapshot = f.snapshot();
    f.call(BootstrapRequest::Install {
        snapshot: snapshot.clone(),
    })
    .unwrap();
    let previous = fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap();
    let request = LocalDeviceKeys::generate()
        .unwrap()
        .enrollment_request(
            Some(f.network.clone()),
            DeviceKind::Laptop,
            "new-laptop".parse().unwrap(),
        )
        .unwrap();
    snapshot.members.push(Member {
        network_id: f.network.clone(),
        device_id: request.device_id_for(&f.network).unwrap(),
        request,
        kind: MemberKind::Laptop,
        permissions: Permissions::Deploy(Default::default()),
        approved_by: Some(snapshot.network.initial_admin.clone()),
        independent_root: false,
        wg_verified: true,
        created_at: now(),
        expires_at: None,
        client: Some("new-laptop".parse().unwrap()),
    });
    f.call(BootstrapRequest::Install { snapshot }).unwrap();
    assert_eq!(fs::read(f.data.join(NODE_CONFIG_FILE)).unwrap(), previous);
}

#[test]
fn receipt_checks_digest_owner_mode_and_links() {
    let f = Fixture::new();
    verify_binary(&f.host()).unwrap();
    let mut wrong_owner = f.host();
    wrong_owner.owner = u32::MAX;
    assert!(verify_binary(&wrong_owner).is_err());
    fs::write(&f.binary, b"substituted executable").unwrap();
    assert!(verify_binary(&f.host()).is_err());
    fs::write(&f.binary, b"test executable bytes").unwrap();
    fs::set_permissions(&f.receipt, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(verify_binary(&f.host()).is_err());
    fs::set_permissions(&f.receipt, fs::Permissions::from_mode(0o644)).unwrap();
    let saved = f.receipt.with_extension("saved");
    fs::rename(&f.receipt, &saved).unwrap();
    symlink(&saved, &f.receipt).unwrap();
    assert!(verify_binary(&f.host()).is_err());
    fs::remove_file(&f.receipt).unwrap();
    fs::hard_link(&saved, &f.receipt).unwrap();
    assert!(verify_binary(&f.host()).is_err());
}

#[test]
fn prepare_refuses_unsafe_paths_and_changed_public_configuration() {
    let f = Fixture::new();
    let (request, _) = f.prepare();
    let mut changed = f.prepare_request();
    if let BootstrapRequest::Prepare { ssh_port, .. } = &mut changed {
        *ssh_port = 2222;
    }
    assert!(f.call(changed).is_err());
    assert_eq!(f.prepare().0, request);
    let alias = f.data.with_extension("alias");
    symlink(&f.data, &alias).unwrap();
    assert!(handle(&alias, f.prepare_request(), &f.host(), &|| Ok(())).is_err());
    fs::set_permissions(f.network_dir(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(f.call(f.prepare_request()).is_err());
    assert!(
        f.call(BootstrapRequest::Sign {
            network: f.network.clone(),
            server: request.device_id.unwrap(),
            request: RpcRequest::Snapshot
        })
        .is_err()
    );
}

#[test]
fn host_key_comments_are_stripped_and_rotation_blocks_install() {
    let f = Fixture::new();
    let snapshot = f.snapshot();
    assert!(
        !read_host_key(&f.host())
            .unwrap()
            .as_str()
            .contains("operator@")
    );
    let key = LocalDeviceKeys::generate()
        .unwrap()
        .ssh_public_key()
        .unwrap();
    fs::write(&f.host_key, key.as_str()).unwrap();
    assert!(f.call(BootstrapRequest::Install { snapshot }).is_err());
    fs::write(&f.host_key, "ssh-ed25519 not-a-key\n").unwrap();
    assert!(read_host_key(&f.host()).is_err());
    fs::write(&f.host_key, "x".repeat(4097)).unwrap();
    assert!(read_host_key(&f.host()).is_err());
}

#[test]
fn protected_token_and_config_reject_links_and_permissions() {
    for token_case in [true, false] {
        let f = Fixture::new();
        let snapshot = f.snapshot();
        let target = if token_case {
            f.network_dir().join(TOKEN_FILE)
        } else {
            f.data.join(NODE_CONFIG_FILE)
        };
        let other = f.data.join("other");
        fs::write(&other, b"must remain unchanged").unwrap();
        symlink(&other, &target).unwrap();
        assert!(
            f.call(BootstrapRequest::Install {
                snapshot: snapshot.clone()
            })
            .is_err()
        );
        assert_eq!(fs::read(&other).unwrap(), b"must remain unchanged");
        fs::remove_file(&target).unwrap();
        fs::write(&target, b"unsafe").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.call(BootstrapRequest::Install { snapshot }).is_err());
    }
}

#[test]
fn bootstrap_lock_refuses_concurrent_mutation() {
    let f = Fixture::new();
    let directory = Directory::open(&f.data, false).unwrap();
    let _guard = directory.lock("bootstrap.lock").unwrap();
    assert!(f.call(f.prepare_request()).is_err());
    assert!(!f.data.join("networks").exists());
}

#[test]
fn bounded_exchange_writes_public_json_only_after_success() {
    let f = Fixture::new();
    let input = serde_json::to_vec(&f.prepare_request()).unwrap();
    let mut output = Vec::new();
    exchange(input.as_slice(), &mut output, |request| f.call(request)).unwrap();
    assert_eq!(output.last(), Some(&b'\n'));
    assert!(serde_json::from_slice::<BootstrapResponse>(&output).is_ok());
    assert!(!String::from_utf8(output).unwrap().contains("PRIVATE KEY"));
    for input in [
        b"{".to_vec(),
        vec![b' '; MAX_BOOTSTRAP_BYTES + 1],
        [input.clone(), input].concat(),
    ] {
        let mut output = Vec::new();
        assert!(
            exchange(input.as_slice(), &mut output, |_| panic!(
                "invalid input reached handler"
            ))
            .is_err()
        );
        assert!(output.is_empty());
    }
    let mut output = Vec::new();
    assert!(
        exchange(
            serde_json::to_vec(&f.prepare_request()).unwrap().as_slice(),
            &mut output,
            |_| Err("failure".into())
        )
        .is_err()
    );
    assert!(output.is_empty());
}
