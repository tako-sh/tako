use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;

#[tokio::test]
async fn get_secrets_hash_returns_hash_of_app_secrets() {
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

    // No secrets file → hash of empty map
    let response = state
        .handle_command(Command::GetSecretsHash {
            app: "my-app".to_string(),
        })
        .await;
    let Response::Ok { data } = &response else {
        // CodeQL[rust/cleartext-logging]: this temporary store contains only empty or fabricated fixture secrets.
        panic!("expected ok response: {response:?}");
    };
    let empty_hash = data.get("hash").and_then(Value::as_str).unwrap();
    assert_eq!(empty_hash, tako_core::compute_secrets_hash(&HashMap::new()));

    // Store secrets and check hash changes
    let secrets: HashMap<String, String> = [("KEY".to_string(), "val".to_string())]
        .into_iter()
        .collect();
    state.state_store.set_secrets("my-app", &secrets).unwrap();

    let response = state
        .handle_command(Command::GetSecretsHash {
            app: "my-app".to_string(),
        })
        .await;
    let Response::Ok { data } = &response else {
        panic!("expected ok response");
    };
    let with_secrets_hash = data.get("hash").and_then(Value::as_str).unwrap();
    assert_ne!(with_secrets_hash, empty_hash);
    assert_eq!(with_secrets_hash, tako_core::compute_secrets_hash(&secrets));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn deploy_without_secrets_keeps_existing() {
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

    // Pre-store secrets for the app
    let secrets: HashMap<String, String> = [("API_KEY".to_string(), "original".to_string())]
        .into_iter()
        .collect();
    state.state_store.set_secrets("keep-app", &secrets).unwrap();

    let release_dir = temp
        .path()
        .join("apps")
        .join("keep-app")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    write_release_manifest(
        &release_dir,
        "node",
        "index.js",
        &["/bin/sh", "-lc", "sleep 600"],
        Some("true"),
        300,
    );

    // Deploy with secrets: None — should keep existing
    let _response = state
        .handle_command(Command::Deploy {
            app: "keep-app".to_string(),
            version: "v1".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            routes: vec!["keep.localhost".to_string()],
            source_ip: tako_core::SourceIpMode::Auto,
            secrets_digest: None,
            storages: None,
            databases: None,
            ssl: tako_core::SslBinding::default(),
        })
        .await;

    // Verify secrets still have original value
    let loaded = state.state_store.get_secrets("keep-app").unwrap();
    assert_eq!(loaded.get("API_KEY"), Some(&"original".to_string()));
}

#[tokio::test]
async fn failed_deploy_does_not_persist_credentials_for_unregistered_app() {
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
        .join("bad-app")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    std::fs::write(
        release_dir.join("app.json"),
        r#"{"protocol_version":0,"runtime":"python","main":"server.py","idle_timeout":300}"#,
    )
    .unwrap();

    let secrets: HashMap<String, String> = [("API_KEY".to_string(), "new".to_string())]
        .into_iter()
        .collect();
    let storages: HashMap<String, tako_core::StorageBinding> = [(
        "uploads".to_string(),
        tako_core::StorageBinding {
            provider: tako_core::StorageProvider::Local,
            resource: None,
            bucket: None,
            endpoint: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            force_path_style: false,
            public_base_url: None,
            path: Some("uploads".to_string()),
            signing_key: None,
        },
    )]
    .into_iter()
    .collect();

    let response = state
        .handle_command(Command::Deploy {
            app: "bad-app".to_string(),
            version: "v1".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            routes: vec!["bad.localhost".to_string()],
            source_ip: tako_core::SourceIpMode::Auto,
            secrets_digest: Some(crate::secret_snapshot::test_file::pin(
                temp.path(),
                "bad-app",
                crate::secret_snapshot::test_file::TestScope {
                    app: secrets.into_iter().collect(),
                    ..Default::default()
                },
            )),
            storages: Some(storages),
            databases: None,
            ssl: tako_core::SslBinding::default(),
        })
        .await;

    // CodeQL[rust/cleartext-logging]: this temporary store contains only empty or fabricated fixture secrets.
    assert!(
        matches!(response, Response::Error { .. }),
        "expected unsupported runtime deploy failure: {response:?}"
    );
    assert!(state.state_store.get_secrets("bad-app").unwrap().is_empty());
    assert!(
        state
            .state_store
            .get_storages("bad-app")
            .unwrap()
            .is_empty()
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn restore_from_state_store_rehydrates_apps_routes_and_secrets() {
    let temp = TempDir::new().unwrap();
    let app_id = "my-app/production";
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
    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app")
        .join("production")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    write_release_manifest(
        &release_dir,
        "node",
        "index.js",
        &["/bin/sh", "-lc", "sleep 600"],
        Some("true"),
        300,
    );

    let app_secrets: HashMap<String, String> =
        [("DATABASE_URL".to_string(), "postgresql://db".to_string())]
            .into_iter()
            .collect();
    state_a
        .state_store
        .set_secrets(app_id, &app_secrets)
        .unwrap();

    let app = state_a.project_manager.register_project(ProjectConfig {
        name: "my-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        path: release_dir.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "sleep 600".to_string(),
        ],
        min_instances: 0,
        max_instances: 4,
        source_ip: tako_core::SourceIpMode::CloudflareProxy,
        idle_timeout: Duration::from_secs(300),
        ..Default::default()
    });
    state_a.load_balancer.register_project(app);
    {
        let mut route_table = state_a.routes.write();
        route_table.set_app_routes_with_source_ip(
            app_id.to_string(),
            vec![
                "api.example.com".to_string(),
                "example.com/api/*".to_string(),
            ],
            tako_core::SourceIpMode::CloudflareProxy,
        );
    }
    state_a.persist_app_state(app_id).await.unwrap();
    drop(state_a);

    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_b.restore_from_state_store().await.unwrap();

    let restored = state_b
        .project_manager
        .get_project(app_id)
        .expect("app restored");
    assert_eq!(restored.version(), "v1");
    assert_eq!(
        restored.config.read().source_ip,
        tako_core::SourceIpMode::CloudflareProxy
    );
    assert_eq!(restored.state(), crate::socket::ProjectState::Idle);
    let route_table = state_b.routes.read();
    assert_eq!(
        route_table.routes_for_app(app_id),
        vec![
            "api.example.com".to_string(),
            "example.com/api/*".to_string()
        ]
    );
    assert_eq!(
        route_table
            .select_with_route("api.example.com", "/")
            .expect("route restored")
            .source_ip,
        tako_core::SourceIpMode::CloudflareProxy
    );
    let restored_secrets = restored.config.read().secrets.clone();
    assert_eq!(
        restored_secrets.get("DATABASE_URL"),
        Some(&"postgresql://db".to_string())
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn restore_does_not_start_an_app_whose_secrets_cannot_be_read() {
    let temp = TempDir::new().unwrap();
    let app_id = "my-app/production";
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
    let release_dir = temp.path().join("apps/my-app/production/releases/v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    write_release_manifest(
        &release_dir,
        "node",
        "index.js",
        &["/bin/sh", "-lc", "sleep 600"],
        Some("true"),
        300,
    );
    state_a
        .state_store
        .set_secrets(
            app_id,
            &HashMap::from([("DATABASE_URL".to_string(), "postgresql://db".to_string())]),
        )
        .unwrap();
    let app = state_a.project_manager.register_project(ProjectConfig {
        name: "my-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        path: release_dir,
        command: vec!["/bin/sh".into(), "-lc".into(), "sleep 600".into()],
        min_instances: 1,
        max_instances: 4,
        ..Default::default()
    });
    state_a.load_balancer.register_project(app);
    state_a.persist_app_state(app_id).await.unwrap();
    state_a.state_store.corrupt_secrets(app_id);
    drop(state_a);

    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_b.restore_from_state_store().await.unwrap();

    // Unregistered, so neither a cold start nor an operator can start it
    // without its secrets; status still reports it.
    assert!(
        state_b.project_manager.get_project(app_id).is_none(),
        "an app must not be startable without its secrets"
    );
    assert!(state_b.routes.read().routes_for_app(app_id).is_empty());
    let Response::Ok { data } = state_b
        .handle_command(Command::Status {
            app: app_id.to_string(),
        })
        .await
    else {
        panic!("an app that failed to restore must have a status");
    };
    let status: tako_core::ProjectStatus = serde_json::from_value(data).unwrap();
    assert_eq!(status.state, ProjectState::Error);
    let error = status.last_error.unwrap();
    assert!(error.starts_with("Restore failed: "), "{error}");
    assert!(
        !error.contains(app_id),
        "the app prefix is dropped: {error}"
    );
}

#[tokio::test]
async fn restore_reports_an_interrupted_compose_deployment_it_cannot_remove() {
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
    // A first deployment that never committed, whose candidates cannot be
    // removed (an invalid project name fails before any engine call).
    state
        .state_store
        .begin_compose_deployment("web/production", "not-a-tako-project")
        .unwrap();

    state.restore_from_state_store().await.unwrap();

    let Response::Ok { data } = state
        .handle_command(Command::Status {
            app: "web/production".to_string(),
        })
        .await
    else {
        panic!("the interrupted deployment must have a status");
    };
    let status: tako_core::ProjectStatus = serde_json::from_value(data).unwrap();
    assert_eq!(status.state, ProjectState::Error);
    assert_eq!(status.kind, tako_core::ProjectKind::Compose);
    let error = status.last_error.unwrap();
    assert!(
        error.starts_with("Restore failed: could not remove an interrupted Compose deployment"),
        "{error}"
    );
    let Response::Ok { data } = state.handle_command(Command::List).await else {
        panic!("list failed");
    };
    assert_eq!(data["apps"][0]["name"], "web/production");
    assert_eq!(data["apps"][0]["state"], "error");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn restore_uses_the_image_command_for_http_instances() {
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
    let release_dir = temp.path().join("apps/demo/production/releases/v1");
    write_release_manifest(&release_dir, "native", "", &["/bin/true"], None, 300);
    let command = release_dir.join("test-command.json");
    state
        .state_store
        .upsert_app(
            &ProjectConfig {
                name: "demo".to_string(),
                environment: "production".to_string(),
                version: "v1".to_string(),
                min_instances: 0,
                ..Default::default()
            },
            &["demo.example.com".to_string()],
        )
        .unwrap();

    state.restore_from_state_store().await.unwrap();

    let app = state
        .project_manager
        .get_project("demo/production")
        .unwrap();
    assert_eq!(app.config.read().command[0], "/bin/true");
    assert_eq!(app.state(), ProjectState::Idle);

    // A missing image command prevents this release from being restored.
    std::fs::remove_file(command).unwrap();
    drop(state);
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
    state.restore_from_state_store().await.unwrap();
    assert!(
        state
            .project_manager
            .get_project("demo/production")
            .is_none()
    );
    assert!(
        state
            .routes
            .read()
            .routes_for_app("demo/production")
            .is_empty()
    );

    // Unregistered, it is still reported, with why it is not running.
    let Response::Ok { data } = state
        .handle_command(Command::Status {
            app: "demo/production".to_string(),
        })
        .await
    else {
        panic!("an app that failed to restore must have a status");
    };
    let status: tako_core::ProjectStatus = serde_json::from_value(data).unwrap();
    assert_eq!(status.state, ProjectState::Error);
    assert_eq!(status.version, "v1");
    assert!(status.instances.is_empty());
    let error = status.last_error.unwrap();
    assert!(error.starts_with("Restore failed: "), "{error}");
    let Response::Ok { data } = state.handle_command(Command::List).await else {
        panic!("list failed");
    };
    assert_eq!(
        data["apps"],
        serde_json::json!([{
            "name": "demo/production",
            "kind": "application",
            "version": "v1",
            "state": "error",
            "instances": 0
        }])
    );

    // Deleting the app clears the report.
    assert!(
        state
            .handle_command(Command::Delete {
                app: "demo/production".to_string(),
            })
            .await
            .is_ok()
    );
    assert!(
        !state
            .handle_command(Command::Status {
                app: "demo/production".to_string(),
            })
            .await
            .is_ok()
    );
    let Response::Ok { data } = state.handle_command(Command::List).await else {
        panic!("list failed");
    };
    assert_eq!(data["apps"], serde_json::json!([]));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn restore_from_state_store_restarts_internal_socket_for_apps_with_workflows() {
    let temp = TempDir::new().unwrap();
    let app_id = "workflow-app/production";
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
    let release_dir = temp
        .path()
        .join("apps")
        .join("workflow-app")
        .join("production")
        .join("releases")
        .join("v1");
    write_js_workflow_scaffold(&release_dir);
    write_release_manifest(
        &release_dir,
        "node",
        "index.js",
        &["/bin/sh", "-lc", "sleep 600"],
        Some("true"),
        300,
    );

    let app = state_a.project_manager.register_project(ProjectConfig {
        name: "workflow-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        path: release_dir.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "sleep 600".to_string(),
        ],
        min_instances: 0,
        max_instances: 4,
        idle_timeout: Duration::from_secs(300),
        ..Default::default()
    });
    state_a.load_balancer.register_project(app);
    state_a.persist_app_state(app_id).await.unwrap();
    drop(state_a);

    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let _workflow_db = super::workflows::serve_workflows(&state_b);
    state_b.restore_from_state_store().await.unwrap();

    assert!(
        state_b.project_manager.get_project(app_id).is_some(),
        "restored workflow app should be present in the app manager"
    );
    assert!(
        state_b.workflows.has(app_id),
        "restored workflow app should be re-registered with the workflow manager"
    );

    let socket = state_b.workflows.socket_path();
    let socket_ready = socket_ready(&socket);
    assert!(
        socket_ready,
        "restored workflow apps must restart the shared internal socket at {}",
        socket.display()
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test(flavor = "multi_thread")]
async fn restored_apps_serve_while_their_workflow_database_is_unreachable() {
    recover_workflow_store(false).await;
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test(flavor = "multi_thread")]
async fn deferred_workflow_recovery_releases_the_lock_for_the_next_deploy() {
    recover_workflow_store(true).await;
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn recover_workflow_store(deferred: bool) {
    let temp = TempDir::new().unwrap();
    let app_id = "workflow-app/production";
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
    let release_dir = temp.path().join("apps/workflow-app/production/releases/v1");
    write_js_workflow_scaffold(&release_dir);
    write_release_manifest(
        &release_dir,
        "node",
        "index.js",
        &["/bin/sh", "-lc", "sleep 600"],
        Some("true"),
        300,
    );
    let app = state_a.project_manager.register_project(ProjectConfig {
        name: "workflow-app".to_string(),
        environment: "production".to_string(),
        version: "v1".to_string(),
        path: release_dir.clone(),
        command: vec!["/bin/sh".into(), "-lc".into(), "sleep 600".into()],
        min_instances: 0,
        max_instances: 4,
        idle_timeout: Duration::from_secs(300),
        ..Default::default()
    });
    state_a.load_balancer.register_project(app);
    state_a.persist_app_state(app_id).await.unwrap();
    drop(state_a);

    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    // The database's server is not reachable yet, as right after a restart.
    let token = tako_db::testing::TestServer::start()
        .database("tests#workflows")
        .token;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    state_b.workflows.set_store_resolver(Arc::new(move |app| {
        Some(tako_workflows::WorkflowStoreConfig::hosted(
            url.clone(),
            token.clone(),
            app,
        ))
    }));
    state_b.restore_from_state_store().await.unwrap();
    assert!(
        state_b.project_manager.get_project(app_id).is_some(),
        "an unreachable workflow database must not take the app's routes away"
    );
    assert!(!state_b.workflows.has(app_id));
    assert!(state_b.workflows_waiting.lock().contains_key(app_id));

    // Model the deferred Compose startup with a zero-instance project so
    // this exercises the real locks and finalization without a container daemon.
    let project = state_b.project_manager.get_project(app_id).unwrap();
    if deferred {
        project.set_state(ProjectState::Deploying);
        state_b
            .workflows_waiting
            .lock()
            .get_mut(app_id)
            .unwrap()
            .cold_compose = Some(Arc::downgrade(&project));
    }
    let _workflow_db = super::workflows::serve_workflows(&state_b);
    tokio::time::timeout(Duration::from_secs(10), state_b.retry_waiting_workflows())
        .await
        .expect("workflow recovery deadlocked during finalization");
    let lock = state_b.get_deploy_lock(app_id).await;
    assert!(lock.try_lock().is_ok(), "deployment lock must be free");
    assert_ne!(project.state(), ProjectState::Deploying);
    assert!(state_b.workflows.has(app_id));
    assert!(state_b.workflows_waiting.lock().is_empty());
}

#[tokio::test]
async fn server_state_starts_internal_socket_at_boot() {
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

    let socket = state.workflows.socket_path();
    assert!(
        socket_ready(&socket),
        "server boot must start the shared internal socket at {} so app-side channel .publish() works without workflows/",
        socket.display()
    );
}

#[test]
fn server_state_new_outside_tokio_runtime_does_not_panic() {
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
    .expect("server state should initialize without an entered Tokio runtime");

    assert_eq!(
        state.workflows.socket_path(),
        temp.path().join("internal.sock")
    );
}

#[tokio::test]
async fn restore_isolates_one_apps_persistence_failure_and_restores_the_other() {
    let temp = TempDir::new().unwrap();
    let certs = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state_a = ServerState::new(
        temp.path().into(),
        certs.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    for name in ["bad", "good"] {
        let release =
            crate::release::app_release_root(temp.path(), &format!("{name}/production"), "v1");
        std::fs::create_dir_all(&release).unwrap();
        let image = if name == "good" {
            crate::container_runtime::TEST_IMAGE.to_string()
        } else {
            format!("sha256:{}", "a".repeat(64))
        };
        std::fs::write(
            release.join("app.json"),
            serde_json::json!({
                "protocol_version": tako_core::PROTOCOL_VERSION,
                "release_kind": "container",
                "app_name": name,
                "environment": "production",
                "version": "v1",
                "container_image_id": image,
                "container_options": {"port": 3000, "sdk": false},
                "idle_timeout": 300,
            })
            .to_string(),
        )
        .unwrap();
        if name == "good" {
            std::fs::write(
                release.join("test-command.json"),
                serde_json::to_vec(&serde_json::json!(["/bin/true"])).unwrap(),
            )
            .unwrap();
        }
        let config = ProjectConfig {
            name: name.into(),
            environment: "production".into(),
            version: "v1".into(),
            http_generation: if name == "good" {
                "generation-good".into()
            } else {
                String::new()
            },
            min_instances: 0,
            ..Default::default()
        };
        state_a
            .state_store
            .upsert_app(&config, &[format!("{name}.localhost")])
            .unwrap();
    }
    drop(state_a);

    let state_b =
        ServerState::new(temp.path().into(), certs, None, empty_challenge_tokens()).unwrap();
    state_b.state_store.fail_app_commits(true);
    state_b.restore_from_state_store().await.unwrap();
    assert!(
        state_b
            .project_manager
            .get_project("bad/production")
            .is_none()
    );
    assert!(
        state_b
            .project_manager
            .get_project("good/production")
            .is_some(),
        "restore failures: {:?}",
        state_b
            .restore_failures
            .read()
            .iter()
            .map(|(app, failure)| (app.clone(), failure.error.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        state_b.routes.read().routes_for_app("good/production"),
        ["good.localhost"]
    );
    assert!(
        state_b
            .routes
            .read()
            .routes_for_app("bad/production")
            .is_empty()
    );
    assert!(
        state_b
            .restore_failures
            .read()
            .contains_key("bad/production")
    );
    state_b.state_store.fail_app_commits(false);
}
