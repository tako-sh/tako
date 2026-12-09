use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;

// CodeQL[rust/cleartext-logging]: hardcoded fixture secrets in tests; set_secrets encrypts at rest and update_secrets logs only app name.
#[tokio::test]
async fn run_release_executes_command_in_release_dir() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();

    // App name uses '/' separator; filesystem encodes this as two directory components.
    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app")
        .join("production")
        .join("releases")
        .join("abc1234");
    std::fs::create_dir_all(&release_dir).unwrap();
    let manifest = serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION,
        "release_kind": "container",
        "container_image": "docker.io/library/alpine:latest",
        "main": "index.ts",
        "idle_timeout": 300,
        "app_dir": "",
        "env_vars": {"NODE_ENV": "production"},
    });
    std::fs::write(
        release_dir.join("app.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // Seed stale secrets for the app. The release command must use the pinned
    // snapshot, because Deploy stores the new values only after the release
    // command runs.
    state
        .state_store
        .set_secrets(
            "my-app/production",
            &HashMap::from([("DATABASE_URL".to_string(), "postgres://old".to_string())]),
        )
        .unwrap();

    let response = state
        .handle_command(Command::RunRelease {
            app: "my-app/production".to_string(),
            version: "abc1234".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            command_line: Some("printf %s \"$NODE_ENV-$DATABASE_URL\" > out.txt".to_string()),
            storages: None,
            vars: HashMap::new(),
            secrets_digest: Some(crate::secret_snapshot::test_file::pin(
                temp.path(),
                "my-app/production",
                crate::secret_snapshot::test_file::TestScope {
                    app: [("DATABASE_URL".to_string(), "postgres://new".to_string())].into(),
                    ..Default::default()
                },
            )),
            databases: HashMap::new(),
            force: false,
        })
        .await;

    let data = match response {
        Response::Ok { data } => data,
        Response::Error { .. } => panic!("expected release command to succeed"),
    };
    assert_eq!(data.get("exit_code").and_then(|v| v.as_i64()), Some(0));

    let written = std::fs::read_to_string(release_dir.join("out.txt")).unwrap();
    assert_eq!(written, "production-postgres://new");
}

// CodeQL[rust/cleartext-logging]: hardcoded fixture secrets in tests; set_secrets encrypts at rest and update_secrets logs only app name.
#[tokio::test]
async fn run_release_returns_error_on_nonzero_exit() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();

    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app")
        .join("production")
        .join("releases")
        .join("abc1234");
    std::fs::create_dir_all(&release_dir).unwrap();
    let manifest = serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION,
        "release_kind": "container",
        "container_image": "docker.io/library/alpine:latest",
        "main": "index.ts",
        "idle_timeout": 300,
        "app_dir": "",
    });
    std::fs::write(
        release_dir.join("app.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let response = state
        .handle_command(Command::RunRelease {
            app: "my-app/production".to_string(),
            version: "abc1234".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            command_line: Some("echo boom 1>&2; exit 3".to_string()),
            storages: None,
            vars: HashMap::new(),
            secrets_digest: None,
            databases: HashMap::new(),
            force: false,
        })
        .await;

    let Response::Error { message, .. } = response else {
        // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
        panic!("expected error response, got: {response:?}");
    };
    // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
    assert!(
        message.contains('3'),
        "expected exit code in message: {message}"
    );
    // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
    assert!(
        message.contains("boom"),
        "expected stderr in message: {message}"
    );
}

#[tokio::test]
async fn run_release_rejects_path_outside_release_root() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();

    let response = state
        .handle_command(Command::RunRelease {
            app: "my-app/production".to_string(),
            version: "abc1234".to_string(),
            path: "/etc/passwd".to_string(),
            command_line: Some("true".to_string()),
            storages: None,
            vars: HashMap::new(),
            secrets_digest: None,
            databases: HashMap::new(),
            force: false,
        })
        .await;

    assert!(matches!(response, Response::Error { .. }));
}

#[tokio::test]
async fn run_release_rejects_protocol_mismatch_before_executing_command() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app")
        .join("production")
        .join("releases")
        .join("abc1234");
    std::fs::create_dir_all(&release_dir).unwrap();
    std::fs::write(
        release_dir.join("app.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "protocol_version": tako_core::PROTOCOL_VERSION + 1,
            "release_kind": "container",
            "container_image": "docker.io/library/alpine:latest",
            "main": "index.ts",
            "idle_timeout": 300,
            "app_dir": "",
        }))
        .unwrap(),
    )
    .unwrap();

    let response = state
        .handle_command(Command::RunRelease {
            app: "my-app/production".to_string(),
            version: "abc1234".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            command_line: Some("touch should-not-exist".to_string()),
            storages: None,
            vars: HashMap::new(),
            secrets_digest: None,
            databases: HashMap::new(),
            force: false,
        })
        .await;

    let Response::Error { message, .. } = response else {
        // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
        panic!("expected protocol mismatch, got: {response:?}");
    };
    // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
    assert!(
        message.contains("Protocol version mismatch"),
        "got: {message}"
    );
    assert!(!release_dir.join("should-not-exist").exists());
}

#[tokio::test]
async fn run_release_force_attempts_protocol_mismatch() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app")
        .join("production")
        .join("releases")
        .join("abc1234");
    std::fs::create_dir_all(&release_dir).unwrap();
    std::fs::write(
        release_dir.join("app.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "protocol_version": tako_core::PROTOCOL_VERSION + 1,
            "release_kind": "container",
            "container_image": "docker.io/library/alpine:latest",
            "main": "index.ts",
            "idle_timeout": 300,
            "app_dir": "",
        }))
        .unwrap(),
    )
    .unwrap();

    let response = state
        .handle_command(Command::RunRelease {
            app: "my-app/production".to_string(),
            version: "abc1234".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            command_line: Some("touch forced".to_string()),
            storages: None,
            vars: HashMap::new(),
            secrets_digest: None,
            databases: HashMap::new(),
            force: true,
        })
        .await;

    let Response::Ok { .. } = response else {
        // CodeQL[rust/cleartext-logging]: release-command assertions use only empty secrets or fabricated fixture credentials.
        panic!("expected forced release command to run, got: {response:?}");
    };
    assert!(release_dir.join("forced").exists());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn native_hook_uses_packaged_arguments_and_validates_every_role_even_with_force() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().into(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let version = "v1";
    let app = "native-hook/production";
    let release = crate::release::app_release_root(temp.path(), app, version);
    write_release_manifest(&release, "native", "", &["/bin/true"], None, 300);
    std::fs::copy("/bin/sh", release.join("hook")).unwrap();
    mutate_release_manifest(&release, |manifest| {
        manifest["native"]["hook"] = serde_json::json!({
            "executable": "hook",
            "args": ["-c", r#"printf '%s\n' "$1""#, "hook", "a b; $literal"],
        });
    });
    let request = |command_line| Command::RunRelease {
        app: app.into(),
        version: version.into(),
        path: release.to_string_lossy().into(),
        command_line,
        vars: Default::default(),
        secrets_digest: None,
        databases: Default::default(),
        storages: None,
        force: true,
    };
    let response = state.handle_command(request(None)).await;
    let Response::Ok { data } = response else {
        panic!("packaged hook failed");
    };
    assert_eq!(data["stdout_tail"], "a b; $literal\n");

    let rejected = state
        .handle_command(request(Some("echo request command".into())))
        .await;
    assert!(
        rejected
            .error_message()
            .unwrap()
            .contains("packaged in app.json")
    );
    mutate_release_manifest(&release, |manifest| {
        manifest["native"]["workers"]["background"] = serde_json::json!({
            "command": {"executable":"missing-worker","args":[]}, "workers":0,"concurrency":1
        });
    });
    let rejected = state.handle_command(request(None)).await;
    assert!(rejected.error_message().unwrap().contains("missing-worker"));
}
