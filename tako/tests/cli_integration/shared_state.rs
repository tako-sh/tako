//! Exercise actual CLI processes against the signed HTTPS enrollment/secret API.
use crate::support::*;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tako_network::api::{RpcResponse, RuntimeResult, SignedRequest};
use tako_network::registry_store::RegistryStore;
use tako_network::runtime::{RuntimeConfig, RuntimeLimits, ServerRuntime};
use tako_network::shared::{SharedRecord, SharedSnapshot, SharedStore};
use tako_network::*;

#[derive(Clone)]
struct Store(Arc<Mutex<(RegistrySnapshot, SharedSnapshot)>>);
impl RegistryStore for Store {
    fn snapshot(&mut self) -> RuntimeResult<RegistrySnapshot> {
        Ok(self.0.lock().unwrap().0.clone())
    }
    fn append_member(&mut self, value: &Member) -> RuntimeResult<()> {
        let mut state = self.0.lock().unwrap();
        if !state.0.members.contains(value) {
            state.0.members.push(value.clone());
        }
        Ok(())
    }
    fn append_revocation(&mut self, value: &Revocation) -> RuntimeResult<()> {
        let mut state = self.0.lock().unwrap();
        if !state.0.revocations.contains(value) {
            state.0.revocations.push(value.clone());
        }
        Ok(())
    }
    fn append_ack(&mut self, value: &Ack) -> RuntimeResult<()> {
        self.0.lock().unwrap().0.acks.push(value.clone());
        Ok(())
    }
    fn shared_snapshot(&mut self) -> RuntimeResult<SharedSnapshot> {
        Ok(self.0.lock().unwrap().1.clone())
    }
    fn append_record(&mut self, value: &SharedRecord) -> RuntimeResult<()> {
        SharedStore::append_record(&mut self.0.lock().unwrap().1, value)
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn admit(
    snapshot: &mut RegistrySnapshot,
    keys: &LocalDeviceKeys,
    request: EnrollmentRequest,
    kind: MemberKind,
    parent: Option<DeviceId>,
    signer_keys: &LocalDeviceKeys,
    signer: DeviceId,
) {
    let (challenge, pending) =
        WgChallenge::begin(&request, snapshot.network.id.clone(), now(), now() + 60).unwrap();
    let verified = pending
        .verify(
            &keys.answer_challenge(&challenge, &request, now()).unwrap(),
            now(),
        )
        .unwrap();
    let client = matches!(kind, MemberKind::Laptop).then(|| request.name.clone());
    let member = snapshot
        .approve(
            verified,
            Approval {
                kind,
                permissions: Permissions::Full,
                approved_by: parent,
                independent_root: false,
                created_at: now(),
                expires_at: None,
                client,
            },
            signer_keys,
            signer,
        )
        .unwrap();
    snapshot.members.push(member);
}
fn protected_directory(path: &Path) {
    fs::create_dir_all(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

fn read_post(stream: &mut impl Read, limit: usize) -> (String, Vec<u8>) {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") && headers.len() < 16 * 1024 {
        let mut byte = [0];
        if stream.read_exact(&mut byte).is_err() {
            break;
        }
        headers.push(byte[0]);
    }
    let headers = String::from_utf8(headers).unwrap();
    let length = headers
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    assert!(length <= limit);
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).unwrap();
    (headers, bytes)
}

pub(super) struct ApiServer {
    directory: TempDir,
    pub(super) owner_home: PathBuf,
    pub(super) network: NetworkId,
    store: Store,
    stop: Arc<AtomicBool>,
    drop_publication: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl ApiServer {
    pub(super) fn new() -> Self {
        let directory = TempDir::new().unwrap();
        protected_directory(directory.path());
        let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        // A default route can select a VPN address that cannot reach this local listener.
        let ip = nix::ifaddrs::getifaddrs()
            .unwrap()
            .find_map(|interface| {
                use nix::net::if_::InterfaceFlags;
                if !interface.flags.contains(InterfaceFlags::IFF_UP)
                    || interface
                        .flags
                        .intersects(InterfaceFlags::IFF_LOOPBACK | InterfaceFlags::IFF_POINTOPOINT)
                {
                    return None;
                }
                Some(interface.address?.as_sockaddr_in()?.ip())
            })
            .expect("a non-loopback IPv4 interface for pinned HTTPS tests")
            .into();
        let network = NetworkId::random().unwrap();
        let owner = LocalDeviceKeys::generate().unwrap();
        let request = owner
            .enrollment_request(
                Some(network.clone()),
                DeviceKind::Laptop,
                "owner".parse().unwrap(),
            )
            .unwrap();
        let owner_id = request.device_id_for(&network).unwrap();
        let mut snapshot = RegistrySnapshot {
            network: NetworkDescriptor {
                id: network.clone(),
                name: "fleet".parse().unwrap(),
                initial_admin: owner_id.clone(),
            },
            members: vec![],
            revocations: vec![],
            acks: vec![],
        };
        admit(
            &mut snapshot,
            &owner,
            request.clone(),
            MemberKind::Laptop,
            None,
            &owner,
            owner_id.clone(),
        );
        let identity = ServerIdentity::prepare(
            directory.path().join("server-identity"),
            network.clone(),
            "edge".parse().unwrap(),
            std::net::SocketAddr::new(ip, 51820),
            owner.ssh_public_key().unwrap(),
            22,
            listener.local_addr().unwrap().port(),
        )
        .unwrap();
        let server = LocalDeviceKeys::load(identity.keys_path()).unwrap();
        let server_request = identity.request().clone();
        let server_id = server_request.device_id_for(&network).unwrap();
        let info = identity.server_info().clone();
        let tls_paths = identity.tls_paths().clone();
        admit(
            &mut snapshot,
            &server,
            server_request,
            MemberKind::Server(info.clone()),
            Some(owner_id.clone()),
            &owner,
            owner_id.clone(),
        );
        let owner_home = directory.path().join("owner-home");
        let key_directory = owner_home.join("network-keys");
        protected_directory(&key_directory);
        owner
            .save_new(&key_directory.join(format!("{}.json", request.request_id)))
            .unwrap();
        let profile_path = owner_home
            .join("networks")
            .join(network.to_string())
            .join(owner_id.to_string())
            .join("profile.json");
        protected_directory(profile_path.parent().unwrap());
        let profile = NetworkPublicProfile {
            request,
            trusted_servers: BTreeMap::from([(server_id.clone(), info)]),
            snapshot: snapshot.clone(),
        };
        fs::write(
            profile_path,
            serde_json::to_vec(&serde_json::json!({"state":"active","profile":profile})).unwrap(),
        )
        .unwrap();
        fs::write(
            owner_home.join("networks/identities.json"),
            serde_json::to_vec(&serde_json::json!([{"id":network,"device":owner_id}])).unwrap(),
        )
        .unwrap();
        let store = Store(Arc::new(Mutex::new((
            snapshot.clone(),
            SharedSnapshot::empty(network.clone()),
        ))));
        let stop = Arc::new(AtomicBool::new(false));
        let drop_publication = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = stop.clone();
            let store = store.clone();
            let drop_publication = drop_publication.clone();
            let db = directory.path().join("runtime.redb");
            std::thread::spawn(move || {
                use openssl::ssl::{SslAcceptor, SslFiletype, SslMethod};
                let mut tls =
                    SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
                tls.set_private_key_file(&tls_paths.private_key, SslFiletype::PEM)
                    .unwrap();
                tls.set_certificate_chain_file(&tls_paths.fullchain)
                    .unwrap();
                tls.check_private_key().unwrap();
                let tls = tls.build();
                let mut runtime = ServerRuntime::open(
                    store,
                    server,
                    RuntimeConfig {
                        network: snapshot.network,
                        server_id,
                        boot_id: BootId::random().unwrap(),
                        limits: RuntimeLimits::default(),
                    },
                    &db,
                    |_, _| Ok(()),
                )
                .unwrap();
                while !stop.load(Ordering::Relaxed) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let Ok(mut stream) = tls.accept(stream) else {
                        continue;
                    };
                    let (headers, bytes) = read_post(&mut stream, tako_network::api::MAX_RPC_BYTES);
                    let (status, body) = if headers.starts_with("POST /v0/management/rpc ") {
                        let command: tako_core::Command = serde_json::from_slice(&bytes).unwrap();
                        let app = tako_core::project_deployment_id("demo", "production");
                        assert!(
                            matches!(command, tako_core::Command::ListWorkflowRuns {app: ref listed, ..}
                            if listed == &app)
                        );
                        let runs = serde_json::json!({
                            "app": app, "runs": [], "has_more": false
                        });
                        (
                            200,
                            serde_json::to_vec(&tako_core::Response::ok(runs)).unwrap(),
                        )
                    } else {
                        let signed = SignedRequest::from_slice(&bytes).unwrap();
                        let path = signed.request.path();
                        let result = runtime.handle(signed, "POST", path, now());
                        if matches!(&result, Ok(RpcResponse::RecordPublished(_)))
                            && drop_publication.swap(false, Ordering::Relaxed)
                        {
                            continue;
                        }
                        match result {
                            Ok(value) => (200, serde_json::to_vec(&value).unwrap()),
                            Err(_) => (403, b"{}".to_vec()),
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nX-Tako-Network-Ready: true\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                }
            })
        };
        Self {
            directory,
            owner_home,
            network,
            store,
            stop,
            drop_publication,
            worker: Some(worker),
        }
    }
    pub(super) fn project(&self, name: &str) -> PathBuf {
        let path = self.directory.path().join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("tako.toml"),
            format!(
                "name='demo'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\n",
                self.network
            ),
        )
        .unwrap();
        path
    }
    pub(super) fn run(
        &self,
        home: &Path,
        project: &Path,
        args: &[&str],
        input: Option<&str>,
    ) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tako"));
        command
            .env("TAKO_HOME", home)
            .env("TAKO_TELEMETRY", "0")
            .env_remove("RUST_LOG")
            .current_dir(project)
            .args(["--ci", "--json"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_coverage_env(&mut command);
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        } else {
            drop(child.stdin.take());
        }
        child.wait_with_output().unwrap()
    }
    /// Run with `TAKO_CLIENT_IDENTITY` set.
    pub(super) fn run_as(
        &self,
        identity: &str,
        home: &Path,
        project: &Path,
        args: &[&str],
    ) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tako"));
        command
            .env("TAKO_HOME", home)
            .env("TAKO_TELEMETRY", "0")
            .env("TAKO_CLIENT_IDENTITY", identity)
            .env_remove("RUST_LOG")
            .current_dir(project)
            .args(["--ci", "--json"])
            .args(args)
            .stdin(Stdio::null());
        apply_coverage_env(&mut command);
        command.output().unwrap()
    }
    pub(super) fn ok(
        &self,
        home: &Path,
        project: &Path,
        args: &[&str],
        input: Option<&str>,
    ) -> serde_json::Value {
        let result = self.run(home, project, args, input);
        assert!(result.status.success(), "{args:?}: {}", stderr_str(&result));
        serde_json::from_slice(&result.stdout).unwrap()
    }
}
impl Drop for ApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn cached_network_secrets_do_not_block_draft_key_recovery() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    let server = ApiServer::new();
    let publisher = server.project("publisher");
    server.ok(
        &server.owner_home,
        &publisher,
        &["secret", "set", "REMOTE", "--env", "production"],
        Some("published"),
    );
    server.ok(
        &server.owner_home,
        &publisher,
        &["secret", "sync", "--env", "production"],
        None,
    );
    for (name, passphrase, explicit_env) in [
        ("exported", false, true),
        ("inferred", false, false),
        ("passphrase", true, true),
    ] {
        // Each recovery case publishes into the same workspace. Reusing
        // a previous case's key would correctly conflict with its draft.
        let draft_name = format!("LOCAL_{}", name.to_ascii_uppercase());
        let project = server.project(name);
        let config = fs::read(project.join("tako.toml")).unwrap();
        // Create a local draft before selecting a network.
        fs::write(
            project.join("tako.toml"),
            "name='demo'\n[envs.production]\nroute='demo.example.test'\n",
        )
        .unwrap();
        if passphrase {
            server.ok(
                &server.owner_home,
                &project,
                &[
                    "secret",
                    "key",
                    "import",
                    "--passphrase",
                    "--env",
                    "production",
                ],
                Some("recovery-test-passphrase"),
            );
        }
        server.ok(
            &server.owner_home,
            &project,
            &["secret", "set", &draft_name, "--env", "production"],
            Some("recovered-local"),
        );
        let local = project.join(".tako/state.local.json");
        let state: serde_json::Value = serde_json::from_slice(&fs::read(&local).unwrap()).unwrap();
        let values = &state["values"];
        let key_id = values["production"]["key_id"].as_str().unwrap();
        let key_path = server.owner_home.join("keys").join(key_id);
        let key = fs::read_to_string(&key_path).unwrap();
        let bundle = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({
                "version": 0, "id": key_id, "key": key.trim(),
            }))
            .unwrap(),
        );
        fs::remove_file(&key_path).unwrap();
        fs::write(project.join("tako.toml"), config).unwrap();

        let mut args = vec!["secret", "key", "import"];
        if passphrase {
            args.push("--passphrase");
        }
        if explicit_env {
            args.extend(["--env", "production"]);
        }
        server.ok(
            &server.owner_home,
            &project,
            &args,
            Some(if passphrase {
                "recovery-test-passphrase"
            } else {
                &bundle
            }),
        );
        assert!(key_path.is_file());
        server.ok(
            &server.owner_home,
            &project,
            &["secret", "sync", "--env", "production"],
            None,
        );
        let synced: serde_json::Value =
            serde_json::from_slice(&fs::read(project.join(".tako/state.local.json")).unwrap())
                .unwrap();
        let env = &synced["values"]["production"];
        let local_key = fs::read_to_string(
            server
                .owner_home
                .join("keys")
                .join(env["key_id"].as_str().unwrap()),
        )
        .unwrap();
        for (name, expected) in [
            (draft_name.as_str(), "recovered-local"),
            ("REMOTE", "published"),
        ] {
            let ciphertext = env["app"][name]["value"].as_str().unwrap();
            assert!(
                super::secret_commands::decrypt_test_secret(ciphertext, &local_key) == expected
            );
        }
    }
}

#[test]
fn deploy_and_secret_commands_materialize_the_selected_config() {
    let server = ApiServer::new();
    for (app, key) in [("demo", "DEFAULT_ONLY"), ("alternate", "ALTERNATE_ONLY")] {
        let publisher = server.project(app);
        let config = fs::read_to_string(publisher.join("tako.toml"))
            .unwrap()
            .replace("name='demo'", &format!("name='{app}'"));
        fs::write(publisher.join("tako.toml"), config).unwrap();
        server.ok(
            &server.owner_home,
            &publisher,
            &["secret", "set", key, "--env", "production"],
            Some("fixture-value"),
        );
        server.ok(
            &server.owner_home,
            &publisher,
            &["secret", "sync", "--env", "production"],
            None,
        );
    }
    for command in ["deploy", "secret"] {
        let project = server.project(command);
        fs::write(project.join("alternate.toml"), format!(
            "name='alternate'\nimage='example/alternate:latest'\n[envs.production]\nnetwork='{}'\nroute='alternate.example.test'\nservers=['missing']\n",
            server.network,
        )).unwrap();
        let args = if command == "deploy" {
            vec!["--file", "alternate.toml", "deploy", "--env", "production"]
        } else {
            vec!["--file", "alternate.toml", "secret", "list"]
        };
        let result = server.run(&server.owner_home, &project, &args, None);
        if command == "deploy" {
            // Stop safely at invalid placement, after config/cache loading, without deploying.
            assert!(!result.status.success());
            assert!(
                stderr_str(&result).contains("Server 'missing' is not a trusted server"),
                "{}",
                stderr_str(&result)
            );
        } else {
            assert!(result.status.success(), "{}", stderr_str(&result));
        }
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(project.join(".tako/state.local.json")).unwrap())
                .unwrap();
        let secrets = &state["values"]["production"]["app"];
        assert!(secrets.get("ALTERNATE_ONLY").is_some());
        assert!(secrets.get("DEFAULT_ONLY").is_none());
        // Unpublished drafts stay protected when a different config is selected later.
        server.ok(
            &server.owner_home,
            &project,
            &[
                "--file",
                "alternate.toml",
                "secret",
                "set",
                "UNPUBLISHED",
                "--env",
                "production",
            ],
            Some("local-draft"),
        );
        let wrong = server.run(&server.owner_home, &project, &["secret", "list"], None);
        assert!(!wrong.status.success());
        assert!(
            stderr_str(&wrong).contains("unpublished production secrets for app alternate"),
            "{}",
            stderr_str(&wrong)
        );
        server.ok(
            &server.owner_home,
            &project,
            &[
                "--file",
                "alternate.toml",
                "secret",
                "sync",
                "--env",
                "production",
            ],
            None,
        );
    }
}

#[test]
fn project_code_run_with_an_identity_finds_no_identity_keys() {
    let server = ApiServer::new();
    let owner = server.project("owner-checkout");
    let created = server.ok(
        &server.owner_home,
        &owner,
        &[
            "network",
            "client",
            "add",
            "github-ci",
            "--network",
            "fleet",
            "--identity",
        ],
        None,
    );
    let identity = created["identity"].as_str().unwrap().to_owned();

    let ci_home = server.directory.path().join("ci-home");
    let ci_project = server.project("ci-checkout");
    let temporary = server.directory.path().join("ci-tmp");
    std::fs::create_dir_all(&temporary).unwrap();
    // The child sees neither the identity nor a key file written from it.
    let mut command = Command::new(env!("CARGO_BIN_EXE_tako"));
    command
        .env("TAKO_HOME", &ci_home)
        .env("TAKO_TELEMETRY", "0")
        .env("TAKO_CLIENT_IDENTITY", &identity)
        .env("TMPDIR", &temporary)
        .env_remove("RUST_LOG")
        .current_dir(&ci_project)
        .args(["--ci", "run", "--", "sh", "-c"])
        .arg(
            "test -z \"${TAKO_CLIENT_IDENTITY-}\" || exit 3; \
             find \"$TMPDIR\" \"$TAKO_HOME\" -path '*tako-identity-*' -o -path '*network-keys*' \
             | grep -q . && exit 4; exit 0",
        )
        .stdin(Stdio::null());
    apply_coverage_env(&mut command);
    let result = command.output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{}", stderr_str(&result));
}

#[test]
fn client_identities_work_from_the_environment_or_join_without_touching_the_home() {
    let server = ApiServer::new();
    let owner = server.project("owner-checkout");
    let add = |name: &str, extra: &[&str]| -> serde_json::Value {
        let mut args = vec![
            "network",
            "client",
            "add",
            name,
            "--network",
            "fleet",
            "--identity",
        ];
        args.extend_from_slice(extra);
        server.ok(&server.owner_home, &owner, &args, None)
    };
    let created = add("github-ci", &["--deploy", "demo/production"]);
    let identity = created["identity"].as_str().unwrap().to_owned();
    assert!(identity.starts_with("tako-identity-v0-"));
    assert!(identity.len() <= 48 * 1024);
    assert!(created.get("invitation").is_none());

    // From the environment: the client acts with no state in its home.
    let ci_home = server.directory.path().join("ci-home");
    let ci_project = server.project("ci-checkout");
    let result = server.run_as(
        &identity,
        &ci_home,
        &ci_project,
        &["network", "status", "fleet"],
    );
    assert!(result.status.success(), "{}", stderr_str(&result));
    assert!(!ci_home.join("network-keys").exists());
    assert!(!ci_home.join("networks").exists());

    // The owner sees one admitted deploy client under that name.
    let rows = server.ok(
        &server.owner_home,
        &owner,
        &["network", "client", "list", "--network", "fleet"],
        None,
    );
    let row = rows["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "github-ci")
        .unwrap()
        .clone();
    assert_eq!(row["access"], "deploy");
    assert_eq!(row["status"], "active");

    // `join` stores an identity like a joined device.
    let laptop_home = server.directory.path().join("laptop-home");
    let laptop_project = server.project("laptop-checkout");
    server.ok(
        &laptop_home,
        &laptop_project,
        &["network", "join", "--invitation-stdin"],
        Some(&identity),
    );
    server.ok(
        &laptop_home,
        &laptop_project,
        &["network", "status", "fleet"],
        None,
    );
    assert!(laptop_home.join("network-keys").exists());

    // Revoking the client stops the identity.
    server.ok(
        &server.owner_home,
        &owner,
        &[
            "network",
            "client",
            "revoke",
            "github-ci",
            "--network",
            "fleet",
        ],
        None,
    );
    let result = server.run_as(
        &identity,
        &ci_home,
        &ci_project,
        &["network", "status", "fleet"],
    );
    assert!(!result.status.success());

    // A full-access identity comes with a warning.
    let result = server.run(
        &server.owner_home,
        &owner,
        &[
            "network",
            "client",
            "add",
            "ops",
            "--network",
            "fleet",
            "--identity",
        ],
        None,
    );
    assert!(result.status.success(), "{}", stderr_str(&result));
    assert!(
        stderr_str(&result).contains("full access"),
        "{}",
        stderr_str(&result)
    );
}

#[test]
fn invitations_and_worktree_secret_publication_use_real_cli_and_pinned_https() {
    let server = ApiServer::new();
    let owner = server.project("owner-checkout");
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "set", "ALPHA", "--env", "production"],
        Some("initial-alpha"),
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "set", "BETA", "--env", "production"],
        Some("initial-beta"),
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["credential", "set", "ssl.cloudflare", "--env", "production"],
        Some("cf-token-fixture"),
    );
    assert!(server.store.0.lock().unwrap().1.records.is_empty());
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "sync", "--env", "production"],
        None,
    );
    let invitation = server.ok(
        &server.owner_home,
        &owner,
        &["network", "client", "add", "second", "--network", "fleet"],
        None,
    )["invitation"]
        .as_str()
        .unwrap()
        .to_string();
    let client_home = server.directory.path().join("client-home");
    let client = server.project("client-checkout");
    server.ok(
        &client_home,
        &client,
        &["network", "join", "--invitation-stdin"],
        Some(&invitation),
    );
    let listed = server.ok(&client_home, &client, &["secret", "list"], None);
    assert_eq!(listed["secrets"].as_array().unwrap().len(), 2);
    for entry in listed["secrets"].as_array().unwrap() {
        let change = &entry["last_changed"]["production"];
        assert_eq!(change["published"], true);
        assert_eq!(change["device"], "owner");
    }
    let replay_home = server.directory.path().join("replay-home");
    assert!(
        !server
            .run(
                &replay_home,
                &client,
                &["network", "join", "--invitation-stdin"],
                Some(&invitation)
            )
            .status
            .success()
    );
    server.ok(
        &client_home,
        &client,
        &["secret", "set", "BETA", "--env", "production"],
        Some("client-draft"),
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "set", "ALPHA", "--env", "production"],
        Some("owner-edit"),
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "sync", "--env", "production"],
        None,
    );
    let before = server.store.0.lock().unwrap().1.records.len();
    server.drop_publication.store(true, Ordering::Relaxed);
    assert!(
        !server
            .run(
                &client_home,
                &client,
                &["secret", "sync", "--env", "production"],
                None
            )
            .status
            .success()
    );
    // A lost response is recovered from the server state without a new revision.
    server.ok(
        &client_home,
        &client,
        &["secret", "sync", "--env", "production"],
        None,
    );
    let state = server.store.0.lock().unwrap().1.clone();
    assert_eq!(state.records.len(), before);
    let latest = state.latest().unwrap();
    let alpha = latest
        .values()
        .find(|record| record.address.name == "ALPHA")
        .unwrap();
    let beta = latest
        .values()
        .find(|record| record.address.name == "BETA")
        .unwrap();
    assert_eq!(alpha.revision, 2);
    assert_eq!(beta.revision, 2);
    // Removing a draft after an uncertain write must publish a tombstone after
    // recovering that write, rather than resurrecting the acknowledged value.
    server.ok(
        &client_home,
        &client,
        &["secret", "set", "GAMMA", "--env", "production"],
        Some("uncertain"),
    );
    server.drop_publication.store(true, Ordering::Relaxed);
    assert!(
        !server
            .run(
                &client_home,
                &client,
                &["secret", "sync", "--env", "production"],
                None
            )
            .status
            .success()
    );
    server.ok(
        &client_home,
        &client,
        &["secret", "rm", "GAMMA", "--env", "production", "--yes"],
        None,
    );
    server.ok(
        &client_home,
        &client,
        &["secret", "sync", "--env", "production"],
        None,
    );
    let state = server.store.0.lock().unwrap().1.clone();
    let latest = state.latest().unwrap();
    let gamma = latest
        .values()
        .find(|record| record.address.name == "GAMMA")
        .unwrap();
    assert!(gamma.is_deletion());
    assert_eq!(gamma.revision, 2);
    let untouched = server.project("new-worktree");
    server.ok(&client_home, &untouched, &["secret", "list"], None);
    server.ok(
        &client_home,
        &untouched,
        &["secret", "sync", "--env", "production"],
        None,
    );
    assert_eq!(
        server.store.0.lock().unwrap().1.records.len(),
        state.records.len()
    );
    let scoped_invitation = server.ok(
        &server.owner_home,
        &owner,
        &[
            "network",
            "client",
            "add",
            "scoped",
            "--network",
            "fleet",
            "--deploy",
            "demo/production",
        ],
        None,
    )["invitation"]
        .as_str()
        .unwrap()
        .to_owned();
    let scoped_home = server.directory.path().join("scoped-home");
    let scoped_project = server.project("scoped-checkout");
    server.ok(
        &scoped_home,
        &scoped_project,
        &["network", "join", "--invitation-stdin"],
        Some(&scoped_invitation),
    );
    server.ok(&scoped_home, &scoped_project, &["workflow", "list"], None);
    assert!(!scoped_project.join(".tako/state.local.json").exists());
    let devices = fs::read_dir(
        scoped_home
            .join("networks")
            .join(server.network.to_string()),
    )
    .unwrap();
    let device = devices
        .map(|entry| entry.unwrap())
        .find(|entry| entry.path().is_dir())
        .unwrap();
    let cache: SharedSnapshot =
        serde_json::from_slice(&fs::read(device.path().join("secrets.json")).unwrap()).unwrap();
    // A deploy client caches no values, not even its own environment's.
    assert!(
        cache
            .records
            .iter()
            .all(|record| !record.address.kind.is_secret())
    );
    let count = server.store.0.lock().unwrap().1.records.len();
    for (command, value) in [
        (
            ["secret", "set", "SCOPED", "--env", "production"],
            "refused",
        ),
        (
            ["credential", "set", "ssl.cloudflare", "--env", "production"],
            "cf-token-forbidden",
        ),
    ] {
        server.ok(&scoped_home, &scoped_project, &command, Some(value));
        assert!(
            !server
                .run(
                    &scoped_home,
                    &scoped_project,
                    &["secret", "sync", "--env", "production"],
                    None
                )
                .status
                .success()
        );
    }
    assert_eq!(server.store.0.lock().unwrap().1.records.len(), count);
    // A client that `second` invited goes with it under --include-invited.
    let third = server.ok(
        &client_home,
        &client,
        &["network", "client", "add", "third", "--network", "fleet"],
        None,
    );
    let third_home = server.directory.path().join("third-home");
    let third_project = server.project("third-checkout");
    server.ok(
        &third_home,
        &third_project,
        &["network", "join", "--invitation-stdin"],
        Some(third["invitation"].as_str().unwrap()),
    );
    let revoke_with_invited = |extra: &[&str]| {
        let mut args = vec![
            "network",
            "client",
            "revoke",
            "second",
            "--include-invited",
            "--network",
            "fleet",
        ];
        args.extend_from_slice(extra);
        server.run(&server.owner_home, &owner, &args, None)
    };
    let asked = revoke_with_invited(&[]);
    assert!(!asked.status.success());
    assert!(
        stderr_str(&asked).contains("--yes"),
        "{}",
        stderr_str(&asked)
    );
    let revoked = revoke_with_invited(&["--yes"]);
    assert!(revoked.status.success(), "{}", stderr_str(&revoked));
    let revoked: serde_json::Value = serde_json::from_slice(&revoked.stdout).unwrap();
    let names: Vec<_> = revoked["revoked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["client"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["second", "third"]);
    // Revoke descendants first, even when their approval and revocation share a clock tick.
    assert_eq!(
        revoked["revocations"][0]["target"],
        revoked["revoked"][1]["device"]
    );
    assert_eq!(
        revoked["revocations"][1]["target"],
        revoked["revoked"][0]["device"]
    );
    assert!(
        !server
            .run(
                &third_home,
                &third_project,
                &["network", "sync", "fleet"],
                None
            )
            .status
            .success()
    );
    assert!(
        !server
            .run(&client_home, &client, &["network", "sync", "fleet"], None)
            .status
            .success()
    );
    let clients = |all: bool| {
        let mut args = vec!["network", "client", "list", "--network", "fleet"];
        if all {
            args.push("--all");
        }
        server.ok(&server.owner_home, &owner, &args, None)["clients"]
            .as_array()
            .unwrap()
            .clone()
    };
    let named = |rows: &[serde_json::Value], status: &str| {
        rows.iter()
            .filter(|row| row["name"] == "second" && row["status"] == status)
            .count()
    };
    assert_eq!(named(&clients(false), "active"), 0);
    assert_eq!(named(&clients(true), "revoked"), 1);

    // Adding a revoked client's name brings the same client back with a new key.
    let returned = server.ok(
        &server.owner_home,
        &owner,
        &["network", "client", "add", "second", "--network", "fleet"],
        None,
    );
    assert_eq!(returned["replaced"], serde_json::Value::Null);
    let back_home = server.directory.path().join("back-home");
    let back = server.project("back-checkout");
    server.ok(
        &back_home,
        &back,
        &["network", "join", "--invitation-stdin"],
        Some(returned["invitation"].as_str().unwrap()),
    );
    server.ok(&back_home, &back, &["network", "sync", "fleet"], None);
    // The revoked key now shows as replaced by the new one.
    let rows = clients(true);
    assert_eq!(named(&rows, "active"), 1);
    assert_eq!(named(&rows, "replaced"), 1);

    // An active name needs --yes outside a terminal, and replacing it revokes
    // the current key before the new invitation is shown.
    let refused = server.run(
        &server.owner_home,
        &owner,
        &["network", "client", "add", "second", "--network", "fleet"],
        None,
    );
    assert!(!refused.status.success());
    assert!(
        stderr_str(&refused).contains("--yes"),
        "{}",
        stderr_str(&refused)
    );
    let replaced = server.ok(
        &server.owner_home,
        &owner,
        &[
            "network",
            "client",
            "add",
            "second",
            "--network",
            "fleet",
            "--yes",
        ],
        None,
    );
    assert!(replaced["replaced"].is_string());
    assert!(
        !server
            .run(&back_home, &back, &["network", "sync", "fleet"], None)
            .status
            .success()
    );
    // The new key has not joined yet, so the last key shows as revoked.
    let rows = clients(true);
    assert_eq!(named(&rows, "active"), 0);
    assert_eq!(named(&rows, "replaced"), 1);
    assert_eq!(named(&rows, "revoked"), 1);
    // The owner cannot revoke or replace the client it runs as.
    let own = server.run(
        &server.owner_home,
        &owner,
        &["network", "client", "revoke", "owner", "--network", "fleet"],
        None,
    );
    assert!(!own.status.success());
}

#[test]
fn expired_publication_preserves_current_draft_and_requires_explicit_retry() {
    let server = ApiServer::new();
    let project = server.project("expired-retry");
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("first"),
    );
    server.drop_publication.store(true, Ordering::Relaxed);
    assert!(
        !server
            .run(
                &server.owner_home,
                &project,
                &["secret", "sync", "--env", "production"],
                None
            )
            .status
            .success()
    );
    // Simulate returning after the durable request's fixed retry window.
    // The draft is edited since that failed attempt; only its current value
    // should be published when the user explicitly retries.
    let path = project.join(".tako/state.local.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pending = state["environments"]["production"]["pending"]
        .as_array_mut()
        .unwrap();
    assert_eq!(pending.len(), 1);
    pending[0]["mutation"]["expires_at"] = serde_json::json!(0);
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("current-draft"),
    );
    let before = server.store.0.lock().unwrap().1.clone();
    let failed = server.run(
        &server.owner_home,
        &project,
        &["secret", "sync", "--env", "production"],
        None,
    );
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("retry-expired")
            || String::from_utf8_lossy(&failed.stdout).contains("retry-expired")
    );
    assert_eq!(server.store.0.lock().unwrap().1, before);
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "sync", "--env", "production", "--retry-expired"],
        None,
    );
    let after = server.store.0.lock().unwrap().1.clone();
    assert_eq!(after.records.len(), 1);
    assert_eq!(after.records[0].revision, 2);
    assert_ne!(after.records[0].id, before.records[0].id);
    let registry = server.store.0.lock().unwrap().0.clone();
    let admin = registry
        .members
        .iter()
        .find(|member| member.device_id == registry.network.initial_admin)
        .unwrap();
    let keys = LocalDeviceKeys::load(
        &server
            .owner_home
            .join("network-keys")
            .join(format!("{}.json", admin.request.request_id)),
    )
    .unwrap();
    let plaintext = after.records[0]
        .open(&after, &keys, &admin.device_id)
        .unwrap()
        .unwrap();
    let content: tako_network::shared::RecordContent = serde_json::from_slice(&plaintext).unwrap();
    assert_eq!(&*content.value, "current-draft");
    let disk: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(
        disk["environments"]["production"]["pending"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !serde_json::to_string(&disk)
            .unwrap()
            .contains("current-draft")
    );
}

#[test]
fn clearing_an_environment_publishes_deletions_and_leaves_other_drafts_local() {
    let server = ApiServer::new();
    let owner = server.project("clear-owner");
    let other = server.project("clear-other");
    for name in ["ALPHA", "BETA"] {
        server.ok(
            &server.owner_home,
            &owner,
            &["secret", "set", name, "--env", "production"],
            Some("published"),
        );
    }
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "sync", "--env", "production"],
        None,
    );
    // Published from another worktree, so it is absent from the owner's drafts.
    server.ok(
        &server.owner_home,
        &other,
        &["secret", "set", "GAMMA", "--env", "production"],
        Some("from-other-worktree"),
    );
    server.ok(
        &server.owner_home,
        &other,
        &["secret", "sync", "--env", "production"],
        None,
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "set", "DRAFT_ONLY", "--env", "production"],
        Some("unpublished"),
    );
    // A draft-only removal of a published value is still reported and deleted.
    server.ok(
        &server.owner_home,
        &owner,
        &["secret", "rm", "BETA", "--env", "production", "--yes"],
        None,
    );
    server.ok(
        &server.owner_home,
        &owner,
        &["credential", "set", "ssl.cloudflare", "--env", "production"],
        Some("cf-token-fixture"),
    );
    let published = server.store.0.lock().unwrap().1.records.len();
    let expected = ["ALPHA", "BETA", "DRAFT_ONLY", "GAMMA"];

    let unconfirmed = server.run(
        &server.owner_home,
        &owner,
        &["secret", "clear", "--env", "production"],
        None,
    );
    assert!(!unconfirmed.status.success());
    assert!(
        stderr_str(&unconfirmed).contains("requires --yes"),
        "{}",
        stderr_str(&unconfirmed)
    );

    let preview = server.ok(
        &server.owner_home,
        &owner,
        &["--dry-run", "secret", "clear", "--env", "production"],
        None,
    );
    assert_eq!(preview["cleared"], serde_json::json!(expected));
    assert_eq!(preview["dry_run"], true);
    assert_eq!(server.store.0.lock().unwrap().1.records.len(), published);

    let cleared = server.ok(
        &server.owner_home,
        &owner,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert_eq!(cleared["command"], "secret");
    assert_eq!(cleared["environment"], "production");
    assert_eq!(cleared["cleared"], serde_json::json!(expected));
    assert_eq!(cleared["dry_run"], false);

    let state = server.store.0.lock().unwrap().1.clone();
    let latest = state.latest().unwrap();
    for name in ["ALPHA", "BETA", "GAMMA"] {
        let record = latest
            .values()
            .find(|record| record.address.name == name)
            .unwrap();
        assert!(record.is_deletion(), "{name} was not deleted");
    }
    // Deletion markers replace the published values. The unpublished app draft
    // is discarded, and the credential draft stays local.
    assert_eq!(state.records.len(), published);
    assert!(latest.values().all(
        |record| record.address.name != "DRAFT_ONLY" && record.address.name != "ssl.cloudflare"
    ));
    let local: serde_json::Value =
        serde_json::from_slice(&fs::read(owner.join(".tako/state.local.json")).unwrap()).unwrap();
    let values = &local["values"]["production"];
    assert!(values["app"].as_object().is_none_or(|app| app.is_empty()));
    assert!(values["credentials"].get("ssl.cloudflare").is_some());

    // Other worktrees drop the deleted values on their next sync.
    server.ok(
        &server.owner_home,
        &other,
        &["secret", "sync", "--env", "production"],
        None,
    );
    let listed = server.ok(&server.owner_home, &other, &["secret", "list"], None);
    assert_eq!(listed["secrets"], serde_json::json!([]));

    // Clearing again publishes nothing new.
    let again = server.ok(
        &server.owner_home,
        &owner,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert_eq!(again["cleared"], serde_json::json!([]));
    assert_eq!(server.store.0.lock().unwrap().1, state);
}

#[test]
fn clearing_requires_an_environment_bound_to_a_network() {
    let server = ApiServer::new();
    let project = server.project("clear-unbound");
    fs::write(
        project.join("tako.toml"),
        "name='demo'\n[envs.production]\nroute='demo.example.test'\n",
    )
    .unwrap();
    let result = server.run(
        &server.owner_home,
        &project,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert!(!result.status.success());
    assert!(
        stderr_str(&result).contains("has no network yet"),
        "{}",
        stderr_str(&result)
    );
}

#[test]
fn interrupted_clear_keeps_its_deletions_and_finishes_when_rerun() {
    let server = ApiServer::new();
    let project = server.project("clear-interrupted");
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("published"),
    );
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "sync", "--env", "production"],
        None,
    );
    server.drop_publication.store(true, Ordering::Relaxed);
    let failed = server.run(
        &server.owner_home,
        &project,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert!(!failed.status.success());
    let message = format!("{}{}", stderr_str(&failed), stdout_str(&failed));
    assert!(message.contains("did not finish"), "{message}");
    assert!(
        message.contains("tako secret clear --env production"),
        "{message}"
    );
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    let state = server.store.0.lock().unwrap().1.clone();
    let latest = state.latest().unwrap();
    assert!(latest.values().all(|record| record.is_deletion()));
    let local: serde_json::Value =
        serde_json::from_slice(&fs::read(project.join(".tako/state.local.json")).unwrap()).unwrap();
    assert!(
        local["environments"]["production"]["pending"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn clear_supersedes_expired_app_secret_commands() {
    let server = ApiServer::new();
    let project = server.project("clear-expired");
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("published"),
    );
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "sync", "--env", "production"],
        None,
    );
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("uncertain"),
    );
    server.drop_publication.store(true, Ordering::Relaxed);
    assert!(
        !server
            .run(
                &server.owner_home,
                &project,
                &["secret", "sync", "--env", "production"],
                None,
            )
            .status
            .success()
    );
    let path = project.join(".tako/state.local.json");
    let mut local: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pending = local["environments"]["production"]["pending"]
        .as_array_mut()
        .unwrap();
    assert_eq!(pending.len(), 1);
    pending[0]["mutation"]["expires_at"] = serde_json::json!(0);
    fs::write(&path, serde_json::to_vec(&local).unwrap()).unwrap();
    server.ok(
        &server.owner_home,
        &project,
        &["credential", "set", "ssl.cloudflare", "--env", "production"],
        Some("cf-token-fixture"),
    );

    let cleared = server.ok(
        &server.owner_home,
        &project,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert_eq!(cleared["cleared"], serde_json::json!(["TOKEN"]));
    let state = server.store.0.lock().unwrap().1.clone();
    let latest = state.latest().unwrap();
    let token = latest
        .values()
        .find(|record| record.address.name == "TOKEN")
        .unwrap();
    assert!(token.is_deletion());
    // The unrelated credential draft was not published along the way.
    assert!(
        latest
            .values()
            .all(|record| record.address.name != "ssl.cloudflare")
    );
}

#[test]
fn clear_leaves_other_pending_publications_queued() {
    let server = ApiServer::new();
    let project = server.project("clear-deferred");
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "set", "TOKEN", "--env", "production"],
        Some("published"),
    );
    server.ok(
        &server.owner_home,
        &project,
        &["secret", "sync", "--env", "production"],
        None,
    );
    // An interrupted sync leaves a credential publication pending, now expired.
    server.ok(
        &server.owner_home,
        &project,
        &["credential", "set", "ssl.cloudflare", "--env", "production"],
        Some("cf-token-fixture"),
    );
    server.drop_publication.store(true, Ordering::Relaxed);
    assert!(
        !server
            .run(
                &server.owner_home,
                &project,
                &["secret", "sync", "--env", "production"],
                None,
            )
            .status
            .success()
    );
    let path = project.join(".tako/state.local.json");
    let mut local: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pending = local["environments"]["production"]["pending"]
        .as_array_mut()
        .unwrap();
    assert_eq!(pending.len(), 1);
    pending[0]["mutation"]["expires_at"] = serde_json::json!(0);
    fs::write(&path, serde_json::to_vec(&local).unwrap()).unwrap();
    let before = server.store.0.lock().unwrap().1.clone();
    let credential = before
        .latest()
        .unwrap()
        .values()
        .find(|record| record.address.name == "ssl.cloudflare")
        .map(|record| record.id.clone());

    let cleared = server.ok(
        &server.owner_home,
        &project,
        &["secret", "clear", "--env", "production", "--yes"],
        None,
    );
    assert_eq!(cleared["cleared"], serde_json::json!(["TOKEN"]));
    let after = server.store.0.lock().unwrap().1.clone();
    let latest = after.latest().unwrap();
    assert!(
        latest
            .values()
            .find(|record| record.address.name == "TOKEN")
            .unwrap()
            .is_deletion()
    );
    // The credential command was neither retried nor dropped by the clear.
    assert_eq!(
        latest
            .values()
            .find(|record| record.address.name == "ssl.cloudflare")
            .map(|record| record.id.clone()),
        credential
    );
    let local: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pending = local["environments"]["production"]["pending"]
        .as_array()
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["mutation"]["address"]["name"], "ssl.cloudflare");
}

#[test]
fn occupied_server_name_is_rejected_before_contacting_the_pairing_host() {
    use openssl::ssl::{SslAcceptor, SslFiletype, SslMethod};
    use tako_network::invitation::InvitationToken;
    use tako_network::pairing::{PairingAction, PairingRequest, PairingToken};

    let api = ApiServer::new(); // Active server "edge" in network "fleet".
    let project = api.project("duplicate-server");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let identity = ServerIdentity::load(api.directory.path().join("server-identity")).unwrap();
    let paths = identity.tls_paths();
    let cert = openssl::x509::X509::from_pem(&fs::read(&paths.fullchain).unwrap()).unwrap();
    let token = PairingToken {
        endpoint: listener.local_addr().unwrap().to_string(),
        pin: KeyFingerprint::of_bytes(&cert.to_der().unwrap()),
        token: InvitationToken::random().unwrap(),
    };
    let encoded = token.encode().unwrap();
    let add = |name: &str| {
        api.run(
            &api.owner_home,
            &project,
            &[
                "network",
                "server",
                "add",
                "--network",
                "fleet",
                "--name",
                name,
                "--token-stdin",
            ],
            Some(&encoded),
        )
    };

    let rejected = add("EDGE");
    assert!(!rejected.status.success());
    assert!(
        stderr_str(&rejected).contains("already in use"),
        "{}",
        stderr_str(&rejected)
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    // The original token arrives in a Claim for the replacement name. Stop at
    // that point; the host's one-shot credential is the state under test.
    let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
    tls.set_private_key_file(&paths.private_key, SslFiletype::PEM)
        .unwrap();
    tls.set_certificate_chain_file(&paths.fullchain).unwrap();
    let worker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("pairing listener: {e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut stream = tls.build().accept(socket).unwrap();
        let (_, body) = read_post(&mut stream, MAX_BOOTSTRAP_BYTES);
        let request: PairingRequest = serde_json::from_slice(&body).unwrap();
        assert!(
            matches!(request.action, PairingAction::Claim {token: value, name, ..} if token.token == value && name.as_str() == "second")
        );
        stream.write_all(b"HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let retry = add("second");
    assert!(!retry.status.success());
    assert!(
        stderr_str(&retry).contains("server refused the pairing exchange"),
        "{}",
        stderr_str(&retry)
    );
    worker.join().unwrap();
}

// A real CLI process is killed after the host commits its snapshot and before
// the Install response. On retry only the normal authenticated HTTPS API exists.
#[test]
fn first_pairing_recovers_a_lost_install_response_without_a_token_or_issuer() {
    use openssl::ssl::{SslAcceptor, SslFiletype, SslMethod};
    use tako_network::invitation::InvitationToken;
    use tako_network::pairing::{self, PairingAction, PairingRequest, PairingToken};

    let api = ApiServer::new();
    let home = &api.owner_home;
    let mut initial = api.store.0.lock().unwrap().0.clone();
    let owner = initial.network.initial_admin.clone();
    let server = initial
        .members
        .iter()
        .find(|member| matches!(member.kind, MemberKind::Server(_)))
        .unwrap()
        .clone();
    initial.members.retain(|member| member.device_id == owner);
    let profile_path = home
        .join("networks")
        .join(api.network.to_string())
        .join(owner.to_string())
        .join("profile.json");
    let creator = serde_json::json!({"state":"created","request":initial.members[0].request,"snapshot":initial});
    fs::write(&profile_path, serde_json::to_vec(&creator).unwrap()).unwrap();
    api.store.0.lock().unwrap().0 = initial;
    let identity = ServerIdentity::renew(api.directory.path().join("server-identity")).unwrap();
    let paths = identity.tls_paths();
    let leaf = openssl::x509::X509::from_pem(&fs::read(&paths.fullchain).unwrap()).unwrap();
    let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
    tls.set_private_key_file(&paths.private_key, SslFiletype::PEM)
        .unwrap();
    tls.set_certificate_chain_file(&paths.fullchain).unwrap();
    let tls = tls.build();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let token = PairingToken {
        token: InvitationToken::random().unwrap(),
        pin: KeyFingerprint::of_bytes(&leaf.to_der().unwrap()),
        endpoint: listener.local_addr().unwrap().to_string(),
    };
    let expected = token.token.clone();
    let (committed, signal) = std::sync::mpsc::channel();
    let (stop, wait) = std::sync::mpsc::channel();
    let store = api.store.clone();
    let worker = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let accept = || {
            let start = std::time::Instant::now();
            loop {
                match listener.accept() {
                    Ok((socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        return tls.accept(socket);
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(20) =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("pairing listener: {error}"),
                }
            }
        };
        // The wrong pin aborts TLS before any HTTP request is sent.
        assert!(accept().is_err());
        let mut capability = None;
        for _ in 0..5 {
            let mut connection = accept().unwrap();
            let (headers, bytes) = read_post(&mut connection, MAX_BOOTSTRAP_BYTES);
            assert!(headers.starts_with("POST /v0/pairing "));
            let request: PairingRequest = serde_json::from_slice(&bytes).unwrap();
            let response = match request.action {
                PairingAction::Claim {
                    token,
                    network,
                    name,
                    owner: claimant,
                } => {
                    if token != expected {
                        connection.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        continue;
                    }
                    assert!(capability.is_none());
                    assert_eq!(claimant, owner);
                    assert_eq!(Some(network), identity.request().network_id);
                    assert_eq!(name, identity.request().name);
                    capability = Some(request.resume);
                    // Drop the first valid Claim response after the host bound the
                    // resume capability. No device ID has reached the CLI yet.
                    continue;
                }
                PairingAction::Resume => {
                    assert!(Some(request.resume) == capability);
                    BootstrapResponse::Prepared {
                        request: identity.request().clone(),
                        server: identity.server_info().clone(),
                    }
                }
                PairingAction::Answer { challenge } => {
                    assert!(Some(request.resume) == capability);
                    BootstrapResponse::Proof {
                        proof: identity.answer_challenge(&challenge, now()).unwrap(),
                    }
                }
                PairingAction::Install {
                    snapshot,
                    signature,
                    attestation,
                } => {
                    assert!(Some(&request.resume) == capability.as_ref() && attestation.is_none());
                    pairing::verify_install(&owner, &request.resume, &snapshot, &signature, now())
                        .unwrap();
                    let members = snapshot.effective_members(now()).unwrap();
                    assert_eq!(members.len(), 2);
                    assert!(members[&server.device_id].independent_root);
                    store.0.lock().unwrap().0 = snapshot;
                    committed.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(12)).unwrap();
                    return; // Drop the response and destroy the bootstrap listener.
                }
                _ => panic!("unexpected first-server operation"),
            };
            let body = serde_json::to_vec(&response).unwrap();
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            connection.write_all(&body).unwrap();
            connection.flush().unwrap();
        }
        panic!("pairing did not reach Install");
    });
    let args = [
        "network",
        "server",
        "add",
        "--network",
        "fleet",
        "--name",
        "edge",
        "--token-stdin",
    ];
    let project = api.project("pairing");
    let wrong = PairingToken {
        pin: KeyFingerprint::of_bytes(b"wrong host"),
        ..token.clone()
    };
    let wrong_encoded = wrong.encode().unwrap();
    let rejected = api.run(home, &project, &args, Some(&wrong_encoded));
    assert!(!rejected.status.success());
    assert!(stderr_str(&rejected).contains("pinned pairing endpoint"));
    assert!(!stderr_str(&rejected).contains(wrong_encoded.as_str()));

    let expired = PairingToken {
        token: InvitationToken::random().unwrap(),
        ..token.clone()
    };
    let rejected = api.run(home, &project, &args, Some(&expired.encode().unwrap()));
    assert!(!rejected.status.success());
    assert!(stderr_str(&rejected).contains("pairing credential expired"));
    let interrupted = api.run(home, &project, &args, Some(&token.encode().unwrap()));
    assert!(!interrupted.status.success());

    let mut command = Command::new(env!("CARGO_BIN_EXE_tako"));
    command
        .env("TAKO_HOME", home)
        .env_remove("SSH_AUTH_SOCK")
        .env("HOME", &project)
        .current_dir(&project)
        .args(["--ci", "--json"])
        .args(["network", "server", "add", "--name", "edge", "--resume"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_coverage_env(&mut command);
    let mut child = command.spawn().unwrap();
    if signal.recv_timeout(Duration::from_secs(20)).is_err() {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!("installer did not commit: {}", stderr_str(&output));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    stop.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&profile_path).unwrap()).unwrap()["state"],
        "created"
    );
    let retry = api.run(
        home,
        &project,
        &["network", "server", "add", "--name", "edge", "--resume"],
        None,
    );
    assert!(retry.status.success(), "{}", stderr_str(&retry));
    let result: serde_json::Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(result["ready"], true);
    let status = api.run(home, &project, &["network", "status", "fleet"], None);
    assert!(status.status.success(), "{}", stderr_str(&status));
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["members"].as_object().unwrap().len(), 2);
}

#[test]
fn workspace_rotation_refuses_a_stale_binding_and_supports_targeted_restore() {
    let server = ApiServer::new();
    let shop = server.project("shop");
    let jobs = server.project("jobs");
    fs::write(
        jobs.join("tako.toml"),
        format!(
            "name='jobs'\n[envs.production]\nnetwork='{}'\nroute='jobs.example.test'\n",
            server.network
        ),
    )
    .unwrap();
    let run = |dir: &Path, args: &[&str], value: Option<&str>| {
        server.ok(&server.owner_home, dir, args, value)
    };
    let sync = ["secret", "sync", "--env", "production"];
    let set = ["secret", "set", "token", "--env", "production"];
    run(&shop, &set, Some("original"));
    run(&shop, &sync, None);
    let listed = run(&jobs, &["secret", "list"], None);
    assert_eq!(
        listed["secrets"][0]["bindings"]["production"],
        serde_json::json!({"demo":[]})
    );
    run(
        &jobs,
        &[
            "secret",
            "bind",
            "token",
            "--env",
            "production",
            "--service",
            "worker",
        ],
        None,
    );
    run(&jobs, &sync, None);
    run(&shop, &set, Some("stale"));
    let conflict = server.run(&server.owner_home, &shop, &sync, None);
    assert!(!conflict.status.success());
    assert!(
        stderr_str(&conflict).contains("discard-local")
            || String::from_utf8_lossy(&conflict.stdout).contains("discard-local")
    );
    run(
        &shop,
        &[
            "secret",
            "sync",
            "--env",
            "production",
            "--discard-local",
            "token",
        ],
        None,
    );
    let listed = run(&shop, &["secret", "list"], None);
    assert_eq!(
        listed["secrets"][0]["bindings"]["production"],
        serde_json::json!({"demo":[],"jobs":["worker"]})
    );
    run(
        &shop,
        &["secret", "rm", "token", "--env", "production", "--yes"],
        None,
    );
    run(&shop, &sync, None);
    run(&jobs, &sync, None);
    assert_eq!(
        run(&jobs, &["secret", "list"], None)["secrets"],
        serde_json::json!([])
    );
}
