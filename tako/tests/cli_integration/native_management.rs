use crate::support::*;
use std::collections::BTreeMap;
use tako_network::{
    Approval, DeviceId, DeviceKind, EnrollmentRequest, LocalDeviceKeys, MemberKind,
    NetworkDescriptor, NetworkId, NetworkPublicProfile, Permissions, RegistrySnapshot, ServerInfo,
    WgChallenge,
};

pub(super) struct Fixture {
    pub(super) directory: TempDir,
    pub(super) home: PathBuf,
    pub(super) tako_home: PathBuf,
    pub(super) profile_path: PathBuf,
    pub(super) profile: NetworkPublicProfile,
    pub(super) servers: Vec<DeviceId>,
    pub(super) keys: LocalDeviceKeys,
}

fn admit(
    snapshot: &mut RegistrySnapshot,
    keys: &LocalDeviceKeys,
    request: EnrollmentRequest,
    kind: MemberKind,
    approver: Option<DeviceId>,
    signer_keys: &LocalDeviceKeys,
    signer: DeviceId,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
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
                permissions: Permissions::Full,
                approved_by: approver,
                independent_root: false,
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

impl Fixture {
    fn new() -> Self {
        Self::with_servers(&["node", "node"])
    }

    pub(super) fn with_servers(names: &[&str]) -> Self {
        let directory = TempDir::new().unwrap();
        let home = directory.path().join("home");
        let tako_home = directory.path().join("tako-home");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(tako_home.join("network-keys")).unwrap();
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
        keys.save_new(
            &tako_home
                .join("network-keys")
                .join(format!("{}.json", request.request_id)),
        )
        .unwrap();
        let mut snapshot = RegistrySnapshot {
            network: NetworkDescriptor {
                name: "fleet".parse().unwrap(),
                id: network.clone(),
                initial_admin: own.clone(),
            },
            members: Vec::new(),
            revocations: Vec::new(),
            acks: Vec::new(),
        };
        admit(
            &mut snapshot,
            &keys,
            request.clone(),
            MemberKind::Laptop,
            None,
            &keys,
            own.clone(),
        );
        let mut trusted_servers = BTreeMap::new();
        // Approve each server against the laptop-only registry so fixtures can
        // model registries from before active server names had to be unique.
        let laptop_only = snapshot.clone();
        for (index, name) in names.iter().enumerate() {
            let server_keys = LocalDeviceKeys::generate().unwrap();
            let request = server_keys
                .enrollment_request(
                    Some(network.clone()),
                    DeviceKind::Server,
                    name.parse().unwrap(),
                )
                .unwrap();
            let id = request.device_id_for(&network).unwrap();
            let info = ServerInfo {
                wireguard_endpoint: format!("192.0.2.{}:51820", 10 + index).parse().unwrap(),
                ssh_host_key: server_keys.ssh_public_key().unwrap(),
                ssh_port: 22,
                https_port: 8443,
                https_certificate_pem: None,
                https_spki_sha256: None,
            };
            let mut scratch = laptop_only.clone();
            admit(
                &mut scratch,
                &server_keys,
                request,
                MemberKind::Server(info.clone()),
                Some(own.clone()),
                &keys,
                own.clone(),
            );
            snapshot.members.push(scratch.members.pop().unwrap());
            trusted_servers.insert(id, info);
        }
        let servers = trusted_servers.keys().cloned().collect();
        let profile = NetworkPublicProfile {
            request,
            snapshot,
            trusted_servers,
        };
        let profile_path = tako_home
            .join("networks")
            .join(network.to_string())
            .join(own.to_string())
            .join("profile.json");
        fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        fs::write(
            tako_home.join("networks/identities.json"),
            serde_json::to_vec(&serde_json::json!([{"id":network,"device":own,"alias":"fleet"}]))
                .unwrap(),
        )
        .unwrap();
        fs::write(tako_home.join("config.toml"), "").unwrap();
        let fixture = Self {
            directory,
            home,
            tako_home,
            profile_path,
            profile,
            servers,
            keys,
        };
        fixture.save();
        fixture
    }

    fn save(&self) {
        fs::write(
            &self.profile_path,
            serde_json::to_vec(&serde_json::json!({"state": "active", "profile": self.profile}))
                .unwrap(),
        )
        .unwrap();
    }

    fn install_network(&self, other: &Self) {
        let profile_path = self
            .tako_home
            .join(other.profile_path.strip_prefix(&other.tako_home).unwrap());
        fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        fs::copy(&other.profile_path, profile_path).unwrap();
        let key = PathBuf::from("network-keys")
            .join(format!("{}.json", other.profile.request.request_id));
        fs::copy(other.tako_home.join(&key), self.tako_home.join(&key)).unwrap();
        let index_path = self.tako_home.join("networks/identities.json");
        let mut index: Vec<serde_json::Value> =
            serde_json::from_slice(&fs::read(&index_path).unwrap()).unwrap();
        let mut other_index: Vec<serde_json::Value> = serde_json::from_slice(
            &fs::read(other.tako_home.join("networks/identities.json")).unwrap(),
        )
        .unwrap();
        other_index[0]["alias"] = "fleet-2".into();
        index.extend(other_index);
        fs::write(index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    }

    fn status(&self) -> serde_json::Value {
        let output = run_tako_with_env(
            &["--dry-run", "--json", "status"],
            self.directory.path(),
            &self.home,
            &self.tako_home,
        );
        assert!(output.status.success(), "{}", stderr_str(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[test]
fn same_named_networks_keep_distinct_servers_and_lifecycle_selectors() {
    let first = Fixture::with_servers(&["edge"]);
    let second = Fixture::with_servers(&["edge"]);
    first.install_network(&second);
    let status = first.status();
    let servers = status["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 2);
    for (fixture, alias) in [(&first, "fleet"), (&second, "fleet-2")] {
        let expected = format!("{alias}/edge");
        assert!(servers.iter().any(|server| server["name"] == expected));
        // Project selection uses the network ID and the same unique selector.
        fs::write(first.directory.path().join("tako.toml"), format!(
            "name='demo'\nimage='example/demo:latest'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\n",
            fixture.profile.snapshot.network.id,
        )).unwrap();
        let selected = run_tako_with_env(
            &[
                "--ci",
                "--dry-run",
                "scale",
                "2",
                "--env",
                "production",
                "--server",
                &expected,
            ],
            first.directory.path(),
            &first.home,
            &first.tako_home,
        );
        assert!(selected.status.success(), "{}", stderr_str(&selected));
    }
    let ambiguous = run_tako_with_env(
        &[
            "--ci",
            "--dry-run",
            "network",
            "server",
            "remove",
            "edge",
            "--yes",
        ],
        first.directory.path(),
        &first.home,
        &first.tako_home,
    );
    assert!(!ambiguous.status.success());
    assert!(
        stderr_str(&ambiguous).contains("Pass --network"),
        "{}",
        stderr_str(&ambiguous)
    );
}

#[test]
fn deploy_ignores_unrelated_inactive_networks_but_rejects_a_selected_inactive_network() {
    for revoked in [false, true] {
        let healthy = Fixture::with_servers(&["edge"]);
        let mut stale = Fixture::with_servers(&["edge"]);
        let own = stale.profile.snapshot.network.initial_admin.clone();
        if revoked {
            // Another device revoked this one.
            let member = stale
                .profile
                .snapshot
                .members
                .iter()
                .find(|member| member.device_id == own)
                .unwrap();
            let revocation = tako_network::Revocation::of(
                tako_network::RevocationId::random().unwrap(),
                member,
                own.clone(),
                Default::default(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                100,
                &stale.keys,
                own.clone(),
            )
            .unwrap();
            stale.profile.snapshot.revocations.push(revocation);
        } else {
            stale
                .profile
                .snapshot
                .members
                .iter_mut()
                .find(|member| member.device_id == own)
                .unwrap()
                .expires_at = Some(1);
        }
        stale.save();
        healthy.install_network(&stale);
        for (fixture, reaches_placement) in [(&healthy, true), (&stale, false)] {
            fs::write(healthy.directory.path().join("tako.toml"), format!(
                "name='demo'\nimage='example/demo:latest'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\nservers=['missing']\n",
                fixture.profile.snapshot.network.id,
            )).unwrap();
            let output = run_tako_with_env(
                &["--ci", "--dry-run", "deploy", "--env", "production"],
                healthy.directory.path(),
                &healthy.home,
                &healthy.tako_home,
            );
            assert!(!output.status.success());
            assert_eq!(
                stderr_str(&output).contains("Server 'missing' is not a trusted server"),
                reaches_placement,
                "{}",
                stderr_str(&output)
            );
        }
    }
}

#[test]
fn selected_environment_ignores_another_environments_inactive_secret_cache() {
    let healthy = Fixture::with_servers(&["edge"]);
    let mut stale = Fixture::with_servers(&["edge"]);
    let own = stale.profile.snapshot.network.initial_admin.clone();
    stale
        .profile
        .snapshot
        .members
        .iter_mut()
        .find(|member| member.device_id == own)
        .unwrap()
        .expires_at = Some(1);
    stale.save();
    healthy.install_network(&stale);
    for fixture in [&healthy, &stale] {
        let cache = healthy
            .tako_home
            .join(
                fixture
                    .profile_path
                    .strip_prefix(&fixture.tako_home)
                    .unwrap(),
            )
            .with_file_name("secrets.json");
        fs::write(
            cache,
            serde_json::to_vec(&tako_network::shared::SharedSnapshot::empty(
                fixture.profile.snapshot.network.id.clone(),
            ))
            .unwrap(),
        )
        .unwrap();
    }
    fs::write(healthy.directory.path().join("tako.toml"), format!(
        "name='demo'\nimage='example/demo:latest'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\nservers=['missing']\n[envs.staging]\nnetwork='{}'\nroute='staging.example.test'\n",
        healthy.profile.snapshot.network.id, stale.profile.snapshot.network.id,
    )).unwrap();
    let deploy = run_tako_with_env(
        &["--ci", "--dry-run", "deploy", "--env", "production"],
        healthy.directory.path(),
        &healthy.home,
        &healthy.tako_home,
    );
    assert!(!deploy.status.success());
    assert!(
        stderr_str(&deploy).contains("Server 'missing' is not a trusted server"),
        "{}",
        stderr_str(&deploy)
    );

    let edit = run_tako_with_stdin_and_env(
        &["--ci", "secret", "set", "TOKEN", "--env", "production"],
        healthy.directory.path(),
        "local-value\n",
        &healthy.home,
        &healthy.tako_home,
    );
    assert!(edit.status.success(), "{}", stderr_str(&edit));
    let path = healthy.directory.path().join(".tako/state.local.json");
    let before = fs::read(&path).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&before).unwrap();
    assert!(state["environments"].get("production").is_some());
    assert!(state["environments"].get("staging").is_none());
    let rejected = run_tako_with_stdin_and_env(
        &["--ci", "secret", "set", "TOKEN", "--env", "staging"],
        healthy.directory.path(),
        "must-not-be-written\n",
        &healthy.home,
        &healthy.tako_home,
    );
    assert!(!rejected.status.success());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn native_status_resolves_members_without_ssh_keys_and_rejects_missing_pins() {
    let fixture = Fixture::new();
    let before = fs::read(&fixture.profile_path).unwrap();
    let status = fixture.status();
    let servers = status["servers"].as_array().unwrap();
    assert_eq!(
        servers.len(),
        2,
        "same display names must not hide a server"
    );
    for server in servers {
        assert!(server["name"].as_str().unwrap().starts_with("fleet/node/"));
        let error = server["error"].as_str().unwrap();
        assert!(error.contains("pinned HTTPS"), "{error}");
        assert!(!error.contains("SSH"), "{error}");
    }
    assert_eq!(fs::read(&fixture.profile_path).unwrap(), before);
    assert!(!fixture.home.join(".ssh").exists());
    assert_eq!(
        fs::read_dir(fixture.tako_home.join("network-keys"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn native_inventory_omits_revoked_server_even_with_stale_saved_pins() {
    let mut fixture = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let revocation = fixture
        .profile
        .snapshot
        .plan_revocation(
            tako_network::RevocationId::random().unwrap(),
            &fixture.profile.snapshot.network.initial_admin,
            &fixture.servers[0],
            now,
            &fixture.keys,
            fixture.profile.snapshot.network.initial_admin.clone(),
        )
        .unwrap();
    fixture.profile.snapshot.revocations.push(revocation);
    fixture.save();
    let status = fixture.status();
    let servers = status["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    let expected = fixture.profile.trusted_servers[&fixture.servers[1]]
        .wireguard_endpoint
        .ip()
        .to_string();
    assert_eq!(servers[0]["host"], expected);
}

#[test]
fn project_native_environment_never_falls_back_to_legacy_inventory() {
    let directory = TempDir::new().unwrap();
    let home = directory.path().join("home");
    let tako_home = directory.path().join("tako-home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&tako_home).unwrap();
    fs::write(
        tako_home.join("config.toml"),
        "[[servers]]\nname = 'legacy'\nhost = '127.0.0.1'\n",
    )
    .unwrap();
    let id = "a".repeat(32);
    fs::write(directory.path().join("tako.toml"), format!("name = 'demo'\nimage = 'example/demo:latest'\n[envs.production]\nnetwork = '{id}'\nroute = 'demo.example.com'\n")).unwrap();
    for command in [
        vec!["logs"],
        vec!["scale", "2", "--env", "production"],
        vec!["release", "list"],
        vec!["deploy", "--yes"],
    ] {
        let mut args = vec!["--ci", "--dry-run"];
        args.extend(command);
        let output = run_tako_with_env(&args, directory.path(), &home, &tako_home);
        assert!(!output.status.success(), "{args:?}");
        let error = stderr_str(&output);
        assert!(
            error.contains(&id) && error.contains("hasn't joined"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("No SSH keys"), "{args:?}: {error}");
    }
}

#[test]
fn secret_network_recording_uses_only_the_selected_config() {
    let fixture = Fixture::with_servers(&["edge"]);
    let project = fixture.directory.path();
    let original =
        "# deployment\nname = 'demo'\n[envs.production]\nroute = 'demo.example.test' # public\n";
    let default = project.join("tako.toml");
    let alternate = project.join("release.toml");
    fs::write(&default, original).unwrap();
    fs::write(&alternate, original).unwrap();

    let preview = run_tako_with_env(
        &[
            "--ci",
            "--config",
            "release",
            "--network",
            "fleet",
            "--dry-run",
            "secret",
            "sync",
            "--env",
            "production",
        ],
        project,
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(preview.status.success(), "{}", stderr_str(&preview));
    assert_eq!(fs::read_to_string(&alternate).unwrap(), original);
    assert!(!project.join(".tako").exists());

    let set = run_tako_with_stdin_and_env(
        &[
            "--ci",
            "--config",
            "release",
            "--network",
            "fleet",
            "secret",
            "set",
            "TOKEN",
            "--env",
            "production",
        ],
        project,
        "local draft",
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(set.status.success(), "{}", stderr_str(&set));
    let written = fs::read_to_string(&alternate).unwrap();
    assert!(written.starts_with(original), "{written}");
    let config: toml::Value = toml::from_str(&written).unwrap();
    assert_eq!(
        config["envs"]["production"]["network"].as_str(),
        Some(fixture.profile.snapshot.network.id.to_string().as_str())
    );
    assert_eq!(fs::read_to_string(&default).unwrap(), original);
    assert!(!project.join(".tako/project.json").exists());

    let list = run_tako_with_env(
        &["--ci", "--config", "release", "--json", "secret", "list"],
        project,
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(list.status.success(), "{}", stderr_str(&list));
    assert!(stdout_str(&list).contains("TOKEN") || stderr_str(&list).contains("TOKEN"));
}

#[test]
fn secret_sync_dry_run_preserves_drafts_with_retry_expired() {
    let fixture = Fixture::with_servers(&["edge"]);
    let project = fixture.directory.path();
    fs::write(
        project.join("tako.toml"),
        format!(
            "name='demo'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\n",
            fixture.profile.snapshot.network.id,
        ),
    )
    .unwrap();
    let set = run_tako_with_stdin_and_env(
        &["--ci", "secret", "set", "TOKEN", "--env", "production"],
        project,
        "local draft",
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(set.status.success(), "{}", stderr_str(&set));
    let draft = project.join(".tako/state.local.json");
    let before = fs::read(&draft).unwrap();
    let preview = run_tako_with_env(
        &[
            "--ci",
            "secret",
            "sync",
            "--env",
            "production",
            "--retry-expired",
            "--dry-run",
        ],
        project,
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(preview.status.success(), "{}", stderr_str(&preview));
    assert!(stderr_str(&preview).contains("Publish secret drafts for production"));
    assert_eq!(fs::read(draft).unwrap(), before);
}

#[test]
fn javascript_deploy_dry_run_leaves_project_files_untouched() {
    let fixture = Fixture::with_servers(&["edge"]);
    let project = fixture.directory.path();
    fs::write(project.join("tako.toml"), format!(
        "name='demo'\nruntime='bun'\npreset='bun'\nmain='index.ts'\n[envs.production]\nnetwork='{}'\nroute='demo.example.test'\n",
        fixture.profile.snapshot.network.id,
    )).unwrap();
    fs::write(project.join("package.json"), r#"{"name":"demo"}"#).unwrap();
    // Running the Bun lockfile preflight would fail on this file.
    fs::write(project.join("bun.lock"), "preview fixture\n").unwrap();
    fs::create_dir_all(project.join("src/workflows")).unwrap();
    let workflow = project.join("src/workflows/mail.ts");
    fs::write(&workflow, "\n").unwrap();

    let output = run_tako_with_env(
        &["--ci", "deploy", "--dry-run"],
        project,
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(output.status.success(), "{}", stderr_str(&output));
    assert!(stderr_str(&output).contains("Deploy to fleet/edge"));
    assert!(!project.join("tako.d.ts").exists());
    assert!(!project.join(".tako").exists());
    assert_eq!(fs::read_to_string(workflow).unwrap(), "\n");
    assert_eq!(
        fs::read_to_string(project.join("bun.lock")).unwrap(),
        "preview fixture\n"
    );
}

#[test]
fn native_scale_resolves_the_enrolled_server_name_and_excludes_legacy_servers() {
    let fixture = Fixture::new();
    fs::write(
        fixture.directory.path().join("tako.toml"),
        format!("name = 'demo'\nimage = 'example/demo:latest'\n[envs.production]\nnetwork = '{}'\nroute = 'demo.example.com'\n", fixture.profile.snapshot.network.id),
    ).unwrap();
    let config = fixture.tako_home.join("config.toml");
    let mut contents = fs::read_to_string(&config).unwrap();
    contents.push_str("\n[[servers]]\nname = 'legacy'\nhost = '127.0.0.1'\n");
    fs::write(config, contents).unwrap();
    let selected = format!("fleet/node/{}", fixture.servers[0]);
    for server in [selected.as_str(), "legacy"] {
        let output = run_tako_with_env(
            &[
                "--ci",
                "--dry-run",
                "scale",
                "2",
                "--env",
                "production",
                "--server",
                server,
            ],
            fixture.directory.path(),
            &fixture.home,
            &fixture.tako_home,
        );
        let report = stderr_str(&output);
        if server == selected {
            assert!(output.status.success(), "{report}");
            assert!(
                report.contains(&format!("to 2 instance(s) on {selected}")),
                "{report}"
            );
        } else {
            assert!(!output.status.success());
            assert!(report.contains("Server 'legacy' not found"), "{report}");
        }
    }
}

#[test]
fn project_operations_use_each_apps_placement_on_a_shared_network() {
    let fixture = Fixture::with_servers(&["edge-a", "edge-b", "billing-c"]);
    let network = &fixture.profile.snapshot.network.id;
    let before = fs::read(&fixture.profile_path).unwrap();
    let configure = |name, servers| {
        fs::write(fixture.directory.path().join("tako.toml"), format!(
            "name = '{name}'\nimage = 'example/{name}:v1'\n[envs.production]\nnetwork = '{network}'\nroute = '{name}.example.com'\n{servers}\n"
        )).unwrap();
    };

    for (app, placement, expected) in [
        (
            "shop",
            "servers = ['edge-a', 'edge-b']",
            vec!["edge-a", "edge-b"],
        ),
        ("billing", "servers = ['billing-c']", vec!["billing-c"]),
        ("metrics", "", vec!["edge-a", "edge-b", "billing-c"]),
    ] {
        configure(app, placement);
        for server in ["edge-a", "edge-b", "billing-c"] {
            let output = run_tako_with_env(
                &[
                    "--ci",
                    "--dry-run",
                    "scale",
                    "2",
                    "--env",
                    "production",
                    "--server",
                    &format!("fleet/{server}"),
                ],
                fixture.directory.path(),
                &fixture.home,
                &fixture.tako_home,
            );
            assert_eq!(
                output.status.success(),
                expected.contains(&server),
                "{app} on {server}: {}",
                stderr_str(&output)
            );
        }
    }
    configure("shop", "servers = ['edge-a', 'missing']");
    let deploy = run_tako_with_env(
        &["--ci", "--dry-run", "deploy", "--env", "production"],
        fixture.directory.path(),
        &fixture.home,
        &fixture.tako_home,
    );
    assert!(!deploy.status.success());
    assert!(
        stderr_str(&deploy).contains("Server 'missing' is not a trusted server"),
        "{}",
        stderr_str(&deploy)
    );
    assert_eq!(fs::read(&fixture.profile_path).unwrap(), before);
    assert_eq!(fixture.status()["servers"].as_array().unwrap().len(), 3);
}
