use super::*;
use hyper::StatusCode;
use std::{fs, os::unix::fs::PermissionsExt, sync::Barrier};
use tako_network::pairing::PairingAction;

struct Fixture {
    temp: tempfile::TempDir,
    token: InvitationToken,
    owner: DeviceId,
    network: NetworkId,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let token = InvitationToken::random().unwrap();
        let fixture = Self {
            temp,
            token,
            owner: "ab".repeat(32).parse().unwrap(),
            network: NetworkId::random().unwrap(),
        };
        fixture.rotate(&fixture.token);
        fixture
    }

    fn rotate(&self, token: &InvitationToken) {
        let dir = Directory::open(self.temp.path(), true).unwrap();
        issue_grant(
            &dir,
            token,
            HostPorts {
                wireguard_endpoint: "192.0.2.1:10443".parse().unwrap(),
                https_port: 9443,
                ssh_port: 2200,
            },
            100,
        )
        .unwrap();
    }

    fn claim(&self, token: &InvitationToken) -> PairingAction {
        PairingAction::Claim {
            token: token.clone(),
            network: self.network.clone(),
            name: "edge".parse().unwrap(),
            owner: self.owner.clone(),
        }
    }

    fn exchange(
        &self,
        action: PairingAction,
        resume: &InvitationToken,
        clock: u64,
    ) -> std::result::Result<(), StatusCode> {
        handle(
            self.temp.path(),
            PairingRequest {
                resume: resume.clone(),
                action,
            },
            clock,
            |req, reserve_claim| {
                match req {
                    BootstrapRequest::Prepare {
                        wireguard_endpoint,
                        https_port,
                        ssh_port,
                        ..
                    } => {
                        assert_eq!(wireguard_endpoint.port(), 10443);
                        assert_eq!((https_port, ssh_port), (9443, 2200));
                        reserve_claim()?;
                    }
                    BootstrapRequest::Sign {
                        request: RpcRequest::Begin { .. },
                        ..
                    } => (),
                    _ => panic!("unexpected bootstrap operation"),
                }
                Ok(BootstrapResponse::Installed {
                    network: self.network.clone(),
                    device: self.owner.clone(),
                })
            },
        )
        .map(|_| ())
    }
}

#[test]
fn expired_and_rotated_tokens_cannot_claim_and_committed_hosts_do_not_reopen() {
    let f = Fixture::new();
    let resume = InvitationToken::random().unwrap();
    assert_eq!(
        f.exchange(f.claim(&f.token), &resume, 700),
        Err(StatusCode::FORBIDDEN)
    );
    let dir = Directory::open(f.temp.path(), true).unwrap();
    let pin = Identity::load_or_create(&dir).unwrap().certificate;
    let fresh = InvitationToken::random().unwrap();
    f.rotate(&fresh);
    assert_eq!(Identity::load_or_create(&dir).unwrap().certificate, pin);
    assert_eq!(
        f.exchange(f.claim(&f.token), &resume, 101),
        Err(StatusCode::FORBIDDEN)
    );
    f.exchange(f.claim(&fresh), &resume, 101).unwrap();
    f.exchange(PairingAction::Resume, &resume, 699).unwrap();
    assert_eq!(
        f.exchange(PairingAction::Resume, &resume, 701),
        Err(StatusCode::FORBIDDEN)
    );
    assert_eq!(
        f.exchange(f.claim(&fresh), &InvitationToken::random().unwrap(), 101),
        Err(StatusCode::FORBIDDEN)
    );
    let host = grant(&dir).unwrap().host;
    assert!(issue_grant(&dir, &f.token, host.clone(), 102).is_err());
    assert!(issue_grant(&dir, &f.token, host.clone(), 701).is_ok());
    dir.write(NODE_CONFIG_FILE, b"enrolled").unwrap();
    assert_eq!(
        f.exchange(PairingAction::Resume, &resume, 101),
        Err(StatusCode::GONE)
    );
    assert!(issue_grant(&dir, &f.token, host, 103).is_err());
}

#[test]
fn first_admission_cannot_outlive_the_claim_window() {
    let f = Fixture::new();
    let resume = InvitationToken::random().unwrap();
    f.exchange(f.claim(&f.token), &resume, 100).unwrap();
    let directory = Directory::open(f.temp.path(), true).unwrap();
    let mut stored = grant(&directory).unwrap();
    stored.claim.as_mut().unwrap().admission = Admission::First;
    persist(&directory, &stored).unwrap();
    f.exchange(PairingAction::Resume, &resume, 699).unwrap();
    assert_eq!(
        f.exchange(PairingAction::Resume, &resume, 701),
        Err(StatusCode::FORBIDDEN)
    );
    assert!(issue_grant(&directory, &f.token, stored.host, 701).is_ok());
}

#[test]
fn simultaneous_claims_bind_one_workstation_and_one_issuer() {
    let f = Fixture::new();
    let resumes = [
        InvitationToken::random().unwrap(),
        InvitationToken::random().unwrap(),
    ];
    let barrier = Barrier::new(2);
    let results = std::thread::scope(|s| {
        let (f, barrier) = (&f, &barrier);
        let claims = resumes.each_ref().map(|resume| {
            s.spawn(move || {
                barrier.wait();
                f.exchange(f.claim(&f.token), resume, 100)
            })
        });
        claims.map(|c| c.join().unwrap())
    });
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "unexpected claim outcomes: {results:?}"
    );
    let winner = results.iter().position(|r| r.is_ok()).unwrap();
    let resume = &resumes[winner];
    f.exchange(
        PairingAction::Begin {
            issuer: f.owner.clone(),
            pending_id: RequestId::random().unwrap(),
        },
        resume,
        100,
    )
    .unwrap();
    assert_eq!(
        f.exchange(
            PairingAction::Begin {
                issuer: "cc".repeat(32).parse().unwrap(),
                pending_id: RequestId::random().unwrap()
            },
            resume,
            100
        ),
        Err(StatusCode::CONFLICT)
    );
}

#[test]
fn mismatched_tls_pin_cannot_claim_or_observe_any_credential() {
    let f = Fixture::new();
    let path = f.temp.path().to_owned();
    let identity = Identity::load_or_create(&Directory::open(&path, true).unwrap()).unwrap();
    let pin = KeyFingerprint::of_bytes(&identity.certificate);
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let task = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(listener::serve(&path, identity, port))
            .unwrap();
    });
    let endpoint = format!("127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(8);
    while check_listener(&endpoint, &pin).is_err() {
        assert!(
            Instant::now() < deadline,
            "pinned listener did not become ready"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = tako_network::pairing::exchange(
        &endpoint,
        &KeyFingerprint::of_bytes(b"other host"),
        &PairingRequest {
            resume: InvitationToken::random().unwrap(),
            action: f.claim(&f.token),
        },
    );
    assert!(result.is_err());
    let directory = Directory::open(f.temp.path(), true).unwrap();
    assert!(grant(&directory).unwrap().claim.is_none());
    directory.write(NODE_CONFIG_FILE, b"enrolled").unwrap();
    task.join().unwrap();
}
