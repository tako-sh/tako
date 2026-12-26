use super::*;

#[tokio::test]
async fn delete_command_removes_runtime_registration_and_routes() {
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

    let app_root = temp.path().join("apps/my-app/production");
    let sibling = temp.path().join("apps/my-app/staging/data/app");
    std::fs::create_dir_all(&sibling).unwrap();
    let release_dir = app_root.join("releases").join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    std::fs::create_dir_all(app_root.join("data/app")).unwrap();
    std::fs::create_dir_all(app_root.join("data/tako")).unwrap();

    let config = ProjectConfig {
        name: "my-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        path: release_dir.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "exit 0".to_string(),
        ],
        min_instances: 0,
        ..Default::default()
    };

    let app = state.project_manager.register_project(config);
    state.load_balancer.register_project(app);
    {
        let mut route_table = state.routes.write();
        route_table.set_app_routes(
            "my-app/production".to_string(),
            vec!["api.example.com".to_string()],
        );
    }

    let response = state
        .handle_command(Command::Delete {
            app: "my-app".to_string(),
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));
    assert!(
        state
            .project_manager
            .get_project("my-app/production")
            .is_none()
    );
    assert!(sibling.is_dir());
    assert!(!app_root.exists());

    let route_table = state.routes.read();
    assert!(route_table.routes_for_app("my-app/production").is_empty());
    assert_eq!(route_table.select("api.example.com", "/"), None);
}

#[tokio::test]
async fn delete_command_is_idempotent_for_missing_app() {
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
        .handle_command(Command::Delete {
            app: "missing-app".to_string(),
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));
    assert!(state.project_manager.get_project("missing-app").is_none());
}

#[tokio::test]
async fn delete_command_rejects_invalid_app_name() {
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
        .handle_command(Command::Delete {
            app: "../bad".to_string(),
        })
        .await;

    let Response::Error { message, .. } = response else {
        panic!("expected invalid app name to be rejected");
    };
    // CodeQL[rust/cleartext-logging]: this invalid-name delete fixture supplies no secrets.
    assert!(message.contains("Invalid app name"), "got: {message}");
}

#[tokio::test]
async fn upgrading_mode_blocks_mutating_commands() {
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
    state.set_server_mode(UpgradeMode::Upgrading).await.unwrap();

    let response = state
        .handle_command(Command::Delete {
            app: "my-app".to_string(),
        })
        .await;

    let Response::Error { message, .. } = response else {
        panic!("expected blocked mutating command while upgrading");
    };
    assert!(message.contains("Server is upgrading"));
    assert!(message.contains("delete"));
}

#[tokio::test]
async fn server_mode_resets_upgrading_on_boot() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));

    let state_a = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_a
        .set_server_mode(UpgradeMode::Upgrading)
        .await
        .unwrap();
    // Simulate an upgrade lock left behind by a crashed CLI.
    assert!(state_a.try_enter_upgrading("crashed-cli").await.unwrap());
    drop(state_a);

    // On restart, stale Upgrading mode AND orphaned lock should be cleared.
    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    assert_eq!(*state_b.server_mode.read().await, UpgradeMode::Normal);
    // A new owner should be able to acquire immediately (no 10-min stale wait).
    assert!(state_b.try_enter_upgrading("new-cli").await.unwrap());
}

#[tokio::test]
async fn controlled_reload_preserves_upgrading_mode_and_owner() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let data_dir = temp.path().to_path_buf();
    let state_a = ServerState::new(
        data_dir.clone(),
        cert_manager.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    assert!(state_a.try_enter_upgrading("controller-a").await.unwrap());
    drop(state_a);

    let state_b = ServerState::new_with_runtime_for_reload(
        data_dir.clone(),
        cert_manager,
        None,
        empty_challenge_tokens(),
        ServerRuntimeConfig::for_defaults(data_dir),
        "controller-a",
    )
    .unwrap();

    assert_eq!(*state_b.server_mode.read().await, UpgradeMode::Upgrading);
    assert_eq!(
        state_b.state_store.upgrade_lock_owner().unwrap().as_deref(),
        Some("controller-a")
    );
}

#[tokio::test]
async fn upgrading_lock_allows_single_owner() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state_a = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();

    assert!(state_a.try_enter_upgrading("controller-a").await.unwrap());
    assert!(!state_b.try_enter_upgrading("controller-b").await.unwrap());
    assert!(state_a.exit_upgrading("controller-a").await.unwrap());
    assert!(state_b.try_enter_upgrading("controller-b").await.unwrap());
}

#[tokio::test]
async fn server_info_command_reports_runtime_config() {
    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let runtime = ServerRuntimeConfig {
        pid: std::process::id(),
        process_started_at_unix_secs: Some(1_778_220_000),
        socket: "/var/run/tako/tako-custom.sock".to_string(),
        data_dir: temp.path().to_path_buf(),
        http_port: 8080,
        https_port: 8443,
        no_acme: true,
        acme_staging: false,
        renewal_interval_hours: 24,
        standby: false,
        metrics_port: Some(9898),
        server_name: Some("test-server".to_string()),
        network_member_name: None,
        server_identity: Some("SHA256:testidentity".to_string()),
    };
    let state = ServerState::new_with_runtime(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
        runtime,
    )
    .unwrap();
    state
        .set_server_mode(UpgradeMode::Upgrading)
        .await
        .expect("mode set");

    let response = state.handle_command(Command::ServerInfo).await;
    let Response::Ok { data } = response else {
        panic!("expected server info response");
    };
    assert_eq!(
        data.get("pid").and_then(Value::as_u64),
        Some(std::process::id() as u64)
    );
    assert_eq!(data.get("mode").and_then(Value::as_str), Some("upgrading"));
    assert_eq!(
        data.get("socket").and_then(Value::as_str),
        Some("/var/run/tako/tako-custom.sock")
    );
    assert_eq!(data.get("http_port").and_then(Value::as_u64), Some(8080));
    assert_eq!(data.get("https_port").and_then(Value::as_u64), Some(8443));
    assert_eq!(data.get("no_acme").and_then(Value::as_bool), Some(true));
    assert_eq!(
        data.get("server_identity").and_then(Value::as_str),
        Some("SHA256:testidentity")
    );
    let disk = data
        .pointer("/host/disk")
        .expect("data directory disk stats");
    assert_eq!(
        disk.get("path").and_then(Value::as_str),
        Some(temp.path().to_str().unwrap())
    );
    assert!(disk.get("total_bytes").and_then(Value::as_u64).unwrap() > 0);
}

#[tokio::test]
async fn enter_and_exit_upgrading_commands_use_owner_lock() {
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

    let enter = state
        .handle_command(Command::EnterUpgrading {
            owner: "controller-a".to_string(),
        })
        .await;
    assert!(matches!(enter, Response::Ok { .. }));

    let reject = state
        .handle_command(Command::EnterUpgrading {
            owner: "controller-b".to_string(),
        })
        .await;
    let Response::Error { message, .. } = reject else {
        panic!("expected lock owner rejection");
    };
    assert!(message.contains("already upgrading"));
    assert!(message.contains("controller-a"));

    let wrong_exit = state
        .handle_command(Command::ExitUpgrading {
            owner: "controller-b".to_string(),
        })
        .await;
    assert!(matches!(wrong_exit, Response::Error { .. }));

    let exit = state
        .handle_command(Command::ExitUpgrading {
            owner: "controller-a".to_string(),
        })
        .await;
    assert!(matches!(exit, Response::Ok { .. }));
}

#[tokio::test]
async fn delete_propagates_durable_delete_failure_and_is_retryable() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let app_id = "my-app/production";
    let app_root = temp.path().join("apps/my-app/production");
    let release = app_root.join("releases/v1");
    std::fs::create_dir_all(&release).unwrap();
    std::fs::write(app_root.join("owned-data"), "keep").unwrap();
    let config = ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: release,
        ..Default::default()
    };
    state
        .state_store
        .upsert_app(&config, &["api.example.com".into()])
        .unwrap();
    let app = state.project_manager.register_project(config);
    state.load_balancer.register_project(app);
    state
        .routes
        .write()
        .set_app_routes(app_id.into(), vec!["api.example.com".into()]);

    state.state_store.fail_app_commits(true);
    let failed = state
        .handle_command(Command::Delete {
            app: "my-app".into(),
        })
        .await;
    let Response::Error { message, .. } = failed else {
        panic!("delete must report durable failure");
    };
    assert!(message.contains("Delete failed"), "{message}");
    assert!(
        state
            .state_store
            .load_apps()
            .unwrap()
            .iter()
            .any(|app| app.config.deployment_id() == app_id)
    );
    assert!(state.project_manager.get_project(app_id).is_some());
    assert_eq!(
        state.routes.read().routes_for_app(app_id),
        ["api.example.com"]
    );
    assert_eq!(
        std::fs::read_to_string(app_root.join("owned-data")).unwrap(),
        "keep"
    );

    state.state_store.fail_app_commits(false);
    let retried = state
        .handle_command(Command::Delete {
            app: "my-app".into(),
        })
        .await;
    assert!(matches!(retried, Response::Ok { .. }), "{retried:?}");
    assert!(state.state_store.load_apps().unwrap().is_empty());
    assert!(state.project_manager.get_project(app_id).is_none());
    assert!(!app_root.exists());
}

#[tokio::test]
async fn upgrading_mode_blocks_every_release_mutation_dispatch_path() {
    let temp = TempDir::new().unwrap();
    let state = ServerState::new(
        temp.path().to_path_buf(),
        Arc::new(CertManager::new(CertManagerConfig {
            cert_dir: temp.path().join("certs"),
            ..Default::default()
        })),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state.set_server_mode(UpgradeMode::Upgrading).await.unwrap();

    let mut commands = vec![
        Command::PrepareRelease {
            app: "my-app".into(),
            path: temp.path().join("release").display().to_string(),
            secrets_digest: None,
        },
        Command::PrepareReleaseUpload {
            app: "my-app".into(),
            version: "v2".into(),
        },
        Command::PrepareDeploy {
            app: "my-app".into(),
            version: "v2".into(),
            path: temp.path().join("release").display().to_string(),
            routes: vec!["api.example.com".into()],
            ssl: Default::default(),
            secrets_digest: None,
        },
        Command::CleanupPreparedDeploy {
            app: "my-app".into(),
            version: "v2".into(),
        },
        Command::CleanupRelease {
            app: "my-app".into(),
            version: "v2".into(),
        },
        Command::FinalizeRelease {
            app: "my-app".into(),
            version: "v2".into(),
        },
        Command::RunRelease {
            app: "my-app".into(),
            version: "v2".into(),
            path: temp.path().join("release").display().to_string(),
            vars: HashMap::new(),
            secrets_digest: None,
            storages: None,
            databases: HashMap::new(),
        },
        Command::Deploy {
            app: "my-app".into(),
            version: "v2".into(),
            path: temp.path().join("release").display().to_string(),
            routes: vec!["api.example.com".into()],
            source_ip: Default::default(),
            secrets_digest: None,
            storages: None,
            databases: None,
            ssl: Default::default(),
        },
        Command::Scale {
            app: "my-app".into(),
            instances: Some(2),
            service: None,
            reset: false,
        },
        Command::Start {
            app: "my-app".into(),
            service: None,
        },
        Command::Stop {
            app: "my-app".into(),
            service: None,
        },
        Command::Delete {
            app: "my-app".into(),
        },
        Command::Rollback {
            app: "my-app".into(),
            version: "v1".into(),
        },
        Command::StageRollback {
            app: "my-app".into(),
            version: "v1".into(),
            phase: tako_core::RollbackPhase::Prepare,
        },
        Command::RetryWorkflowRun {
            app: "my-app".into(),
            id: "run".into(),
        },
        Command::CancelWorkflowRun {
            app: "my-app".into(),
            id: "run".into(),
        },
        Command::QueryDatabase {
            name: "db".into(),
            sql: "SELECT 1".into(),
        },
        Command::QueryKv {
            name: "kv".into(),
            request: tako_core::KvRequest::Put {
                key: "k".into(),
                json: "1".into(),
                ttl_ms: None,
            },
        },
    ];
    let mut expectations = vec![
        "prepare-release",
        "prepare-release-upload",
        "prepare-deploy",
        "cleanup-prepared-deploy",
        "cleanup-release",
        "finalize-release",
        "run-release",
        "deploy",
        "scale",
        "start",
        "stop",
        "delete",
        "rollback",
        "rollback",
        "retry-workflow-run",
        "cancel-workflow-run",
        "database",
        "database",
    ];
    while let Some(command) = commands.pop() {
        let expected = expectations.pop().unwrap();
        let response = state.handle_command(command).await;
        let Response::Error { message, .. } = response else {
            panic!("expected upgrading rejection for {expected}: {response:?}");
        };
        assert!(
            message.contains("Server is upgrading"),
            "{expected}: {message}"
        );
        assert!(message.contains(expected), "{expected}: {message}");
    }
    assert!(expectations.is_empty());
}
