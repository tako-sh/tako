use super::*;
use crate::isolation::fixture::TestDataDir as TempDir;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn operator_stop_survives_scale_deploy_and_server_restart() {
    let temp = TempDir::new().unwrap();
    let certs = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let state = ServerState::new(
        temp.path().into(),
        certs.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    let release = crate::release::app_release_root(temp.path(), "paused/production", "v1");
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(
        &release,
        "node",
        "index.js",
        &["/bin/sh", "-c", "exit 99"],
        Some("true"),
        300,
    );
    let app = state.project_manager.register_project(ProjectConfig {
        name: "paused".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: release.clone(),
        min_instances: 1,
        ..Default::default()
    });
    state.load_balancer.register_project(app.clone());
    state
        .routes
        .write()
        .set_app_routes("paused/production".into(), vec!["paused.localhost".into()]);
    assert!(matches!(
        state
            .handle_command(Command::Stop {
                app: app.name(),
                service: None
            })
            .await,
        Response::Ok { .. }
    ));
    assert_eq!(app.state(), ProjectState::Stopped);
    assert_eq!(app.config.read().min_instances, 1);
    assert!(matches!(
        state
            .handle_command(Command::Scale {
                app: app.name(),
                instances: Some(0),
                service: None,
                reset: false
            })
            .await,
        Response::Ok { .. }
    ));
    assert_eq!(
        app.state(),
        ProjectState::Stopped,
        "scale-to-zero must not re-enable cold starts"
    );
    assert!(matches!(state.handle_command(serde_json::from_value(serde_json::json!({
        "command":"deploy", "app":app.name(), "version":"v1", "path":release, "routes":["paused.localhost"]
    })).unwrap()).await, Response::Ok { .. }));
    assert!(
        app.get_instances().is_empty(),
        "deploy must not execute the failing command while stopped"
    );
    drop(app);
    drop(state);
    let restored =
        ServerState::new(temp.path().into(), certs, None, empty_challenge_tokens()).unwrap();
    restored.restore_from_state_store().await.unwrap();
    let app = restored
        .project_manager
        .get_project("paused/production")
        .unwrap();
    assert_eq!(app.state(), ProjectState::Stopped);
    assert!(app.config.read().stopped);
    assert_eq!(app.config.read().min_instances, 0);
    assert!(restored.load_balancer.get_backend(&app.name()).is_none());
    assert!(matches!(
        restored
            .handle_command(Command::Start {
                app: app.name(),
                service: Some("api".into())
            })
            .await,
        Response::Error { .. }
    ));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn failed_start_of_an_idle_app_keeps_cold_starts_enabled() {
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
    let release = crate::release::app_release_root(temp.path(), "idle/production", "v1");
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(
        &release,
        "node",
        "index.js",
        &["/bin/sh", "-c", "exit 99"],
        Some("true"),
        300,
    );
    let app = state.project_manager.register_project(ProjectConfig {
        name: "idle".into(),
        environment: "production".into(),
        version: "v1".into(),
        command: vec!["/bin/sh".into(), "-c".into(), "exit 99".into()],
        path: release,
        min_instances: 0,
        ..Default::default()
    });
    app.set_state(ProjectState::Idle);
    assert!(matches!(
        state
            .handle_command(Command::Start {
                app: app.name(),
                service: None
            })
            .await,
        Response::Error { .. }
    ));
    assert!(!app.config.read().stopped);
    assert_eq!(
        app.state(),
        ProjectState::Idle,
        "a failed start must not stop an app the operator never stopped"
    );
}

#[tokio::test]
async fn deleting_a_compose_child_preserves_the_group_and_files() {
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
    let app = state.project_manager.register_project(ProjectConfig {
        name: "shop".into(),
        environment: "production".into(),
        compose: Some(
            serde_json::from_value(
                serde_json::json!({"file":"compose.yaml", "services":{"api":{"http":true}}}),
            )
            .unwrap(),
        ),
        ..Default::default()
    });
    let root = crate::release::app_root(temp.path(), &app.name());
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("keep"), "group data").unwrap();
    state.persist_app_state(&app.name()).await.unwrap();
    let response = state
        .handle_command(Command::Delete {
            app: "shop/production/api".into(),
        })
        .await;
    let Response::Error { message, .. } = response else {
        panic!("child deletion must fail")
    };
    assert!(message.contains("whole group"));
    assert!(message.contains("Compose file"));
    assert!(root.join("keep").is_file());
    assert!(state.project_manager.get_project(&app.name()).is_some());
    assert_eq!(state.state_store.load_apps().unwrap().len(), 1);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn scale_command_persists_zero_instances_across_restore() {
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
    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app/production")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    write_release_manifest(
        &release_dir,
        "native",
        "",
        &["/bin/sh", "-c", "sleep 600"],
        None,
        300,
    );

    let app = state_a.project_manager.register_project(ProjectConfig {
        name: "my-app/production".to_string(),
        version: "v1".to_string(),
        path: release_dir.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "sleep 600".to_string(),
        ],
        min_instances: 2,
        max_instances: 4,
        idle_timeout: Duration::from_secs(300),
        ..Default::default()
    });
    state_a.load_balancer.register_project(app.clone());
    {
        let mut route_table = state_a.routes.write();
        route_table.set_app_routes(
            "my-app/production".to_string(),
            vec!["api.example.com".to_string()],
        );
    }

    let first = app.allocate_instance();
    app.set_instance_state(&first, InstanceState::Healthy);
    let second = app.allocate_instance();
    app.set_instance_state(&second, InstanceState::Healthy);

    let response = state_a
        .handle_command(Command::Scale {
            app: "my-app/production".to_string(),
            instances: Some(0),
            service: None,
            reset: false,
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));
    assert_eq!(app.config.read().min_instances, 0);
    assert!(app.get_instances().is_empty());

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
        .get_project("my-app/production")
        .expect("app restored");
    assert_eq!(restored.config.read().min_instances, 0);
    assert_eq!(restored.state(), ProjectState::Idle);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn deploy_preserves_scaled_instance_count() {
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

    let current_release = temp
        .path()
        .join("apps")
        .join("my-app/production")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&current_release).unwrap();
    write_release_manifest(
        &current_release,
        "native",
        "",
        &["/bin/sh", "-c", "sleep 600"],
        None,
        300,
    );

    let app = state.project_manager.register_project(ProjectConfig {
        name: "my-app/production".to_string(),
        version: "v1".to_string(),
        path: current_release.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "sleep 600".to_string(),
        ],
        min_instances: 2,
        max_instances: 4,
        idle_timeout: Duration::from_secs(300),
        ..Default::default()
    });
    state.load_balancer.register_project(app.clone());
    {
        let mut route_table = state.routes.write();
        route_table.set_app_routes(
            "my-app/production".to_string(),
            vec!["api.example.com".to_string()],
        );
    }

    let old_instance = app.allocate_instance();
    app.set_instance_state(&old_instance, InstanceState::Healthy);

    let broken_release = temp
        .path()
        .join("apps")
        .join("my-app/production")
        .join("releases")
        .join("v2");
    std::fs::create_dir_all(&broken_release).unwrap();
    write_release_manifest(
        &broken_release,
        "native",
        "",
        &["/bin/sh", "-c", "exit 1"],
        None,
        300,
    );

    let response = state
        .handle_command(Command::Deploy {
            app: "my-app/production".to_string(),
            version: "v2".to_string(),
            path: broken_release.to_string_lossy().to_string(),
            routes: vec!["api.example.com".to_string()],
            source_ip: tako_core::SourceIpMode::Auto,
            secrets_digest: None,
            storages: Some(HashMap::new()),
            databases: None,
            ssl: tako_core::SslBinding::default(),
        })
        .await;

    assert!(matches!(response, Response::Error { .. }));
    assert_eq!(app.config.read().min_instances, 2);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn rollback_extracts_a_removed_release_from_its_archive() {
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
    let release = temp.path().join("apps/my-app/production/releases/v1");
    std::fs::create_dir_all(&release).unwrap();
    write_release_manifest(
        &release,
        "node",
        "index.js",
        &["/bin/sh", "-c", "echo 43210 >&4; exec sleep 30"],
        None,
        300,
    );
    let archive_path = temp.path().join("original");
    std::fs::rename(&release, &archive_path).unwrap();
    state
        .store_uploaded_release_images(app_id, "v1", &archive_path)
        .unwrap();
    std::fs::remove_dir_all(&release).unwrap();
    state.project_manager.register_project(ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v2".into(),
        min_instances: 0,
        ..Default::default()
    });
    state
        .routes
        .write()
        .set_app_routes(app_id.into(), vec!["my-app.localhost".into()]);
    let response = state
        .handle_command(Command::Rollback {
            app: app_id.into(),
            version: "v1".into(),
        })
        .await;
    assert!(response.is_ok(), "rollback should succeed: {response:?}");
    assert!(release.join("app.json").is_file());
    assert_eq!(
        std::fs::read(
            temp.path()
                .join("apps/my-app/production/archives/v1/app.json")
        )
        .unwrap(),
        std::fs::read(archive_path.join("app.json")).unwrap(),
    );
    state.project_manager.stop_project(app_id).await.unwrap();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn delete_command_removes_persisted_state_for_next_boot() {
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

    let release_dir = temp
        .path()
        .join("apps")
        .join("my-app/production")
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
        ..Default::default()
    });
    state_a.load_balancer.register_project(app);
    {
        let mut route_table = state_a.routes.write();
        route_table.set_app_routes(
            "my-app/production".to_string(),
            vec!["api.example.com".to_string()],
        );
    }
    state_a
        .persist_app_state("my-app/production")
        .await
        .unwrap();

    // Simulate a crash after removing the durable deployment, before
    // retiring history and removing local files.
    state_a
        .state_store
        .delete_app("my-app", "production")
        .unwrap();
    drop(state_a);
    let state_a = ServerState::new(
        temp.path().into(),
        cert_manager.clone(),
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_a.restore_from_state_store().await.unwrap();
    assert!(
        state_a
            .project_manager
            .get_project("my-app/production")
            .is_none()
    );
    assert!(state_a.state_store.deleting("my-app/production").unwrap());
    let response = state_a
        .handle_command(Command::Delete {
            app: "my-app/production".to_string(),
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));

    assert!(!state_a.state_store.deleting("my-app/production").unwrap());
    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_b.restore_from_state_store().await.unwrap();
    assert!(
        state_b
            .project_manager
            .get_project("my-app/production")
            .is_none()
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
async fn deploy_on_demand_validates_startup_and_fails_for_unhealthy_build() {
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
        .join("broken-app")
        .join("releases")
        .join("v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    write_release_manifest(
        &release_dir,
        "native",
        "",
        &["/bin/sh", "-c", "exit 1"],
        None,
        300,
    );

    let response = state
        .handle_command(Command::Deploy {
            app: "broken-app".to_string(),
            version: "v1".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            routes: vec!["broken.localhost".to_string()],
            source_ip: tako_core::SourceIpMode::Auto,
            secrets_digest: None,
            storages: Some(HashMap::new()),
            databases: None,
            ssl: tako_core::SslBinding::default(),
        })
        .await;

    // CodeQL[rust/cleartext-logging]: this isolated lifecycle fixture has no app secrets; only test responses are printed.
    assert!(
        matches!(response, Response::Error { .. }),
        "expected startup validation failure for on-demand deploy: {response:?}"
    );
}

#[tokio::test]
async fn instance_idle_event_resets_cold_start_when_app_scales_to_zero() {
    idle_replica(false).await;
}

#[tokio::test(start_paused = true)]
async fn disconnected_proxy_cancels_eviction_and_releases_management() {
    idle_replica(true).await;
}

async fn idle_replica(disconnected: bool) {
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

    let app = state.project_manager.register_project(ProjectConfig {
        name: "idle-app".to_string(),
        version: "v1".to_string(),
        min_instances: 0,
        idle_timeout: Duration::ZERO,
        ..Default::default()
    });
    state.load_balancer.register_project(app.clone());
    app.set_state(ProjectState::Running);

    let instance = app.allocate_instance();
    app.set_instance_state(&instance, InstanceState::Healthy);

    // Simulate a prior successful cold start.
    state.cold_start.begin("idle-app");
    state.cold_start.mark_ready("idle-app");
    assert!(!state.cold_start.begin("idle-app").leader);

    tokio::time::sleep(Duration::from_millis(2)).await;

    if disconnected {
        state
            .proxy_progress
            .refresh(std::process::id() as i32, None, 0);
    }
    tokio::time::timeout(
        Duration::from_secs(6),
        handle_idle_event(
            &state,
            crate::scaling::IdleEvent::InstanceIdle {
                app: "idle-app".to_string(),
                instance_id: instance.id.clone(),
            },
        ),
    )
    .await
    .expect("idle eviction held the management lock");
    if disconnected {
        assert!(state.management_lock.try_lock().is_ok());
        assert_eq!(app.state(), ProjectState::Running);
        assert_eq!(instance.state(), InstanceState::Healthy);
        assert_eq!(app.healthy_instances().len(), 1);
        assert!(!state.cold_start.begin("idle-app").leader);
        return;
    }
    assert!(app.get_instances().is_empty());
    assert_eq!(app.state(), ProjectState::Idle);
    assert!(state.cold_start.begin("idle-app").leader);
}

#[tokio::test]
async fn instance_ready_event_sets_health_metric() {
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

    let app = state.project_manager.register_project(ProjectConfig {
        name: "metrics-app".to_string(),
        version: "v1".to_string(),
        min_instances: 1,
        ..Default::default()
    });
    state.load_balancer.register_project(app.clone());
    app.set_state(ProjectState::Running);

    let instance = app.allocate_instance();
    // Spawner marks the instance serving before emitting Ready.
    app.set_instance_state(&instance, InstanceState::Healthy);

    handle_instance_event(
        &state,
        crate::instances::InstanceEvent::Ready {
            app: "metrics-app".to_string(),
            instance_id: instance.id.clone(),
        },
    )
    .await;

    let health = crate::metrics::INSTANCE_HEALTH
        .with_label_values(&[crate::metrics::server(), "metrics-app", &instance.id])
        .get();
    assert_eq!(
        health, 1,
        "InstanceEvent::Ready should set tako_instance_health to 1"
    );

    let running = crate::metrics::INSTANCES_RUNNING
        .with_label_values(&[crate::metrics::server(), "metrics-app"])
        .get();
    assert_eq!(
        running, 1,
        "InstanceEvent::Ready should update tako_instances_running"
    );
}

#[tokio::test]
async fn status_includes_running_builds_for_each_version() {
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

    let app = state.project_manager.register_project(ProjectConfig {
        name: "my-app/production".to_string(),
        version: "v1".to_string(),
        min_instances: 0,
        ..Default::default()
    });

    let old = app.allocate_instance();
    app.set_instance_state(&old, InstanceState::Healthy);

    let mut cfg = app.config.read().clone();
    cfg.version = "v2".to_string();
    app.update_config(cfg);

    let new = app.allocate_instance();
    app.set_instance_state(&new, InstanceState::Healthy);

    let response = state
        .handle_command(Command::Status {
            app: "my-app/production".to_string(),
        })
        .await;

    let Response::Ok { data } = response else {
        panic!("expected ok status response");
    };

    let builds = data
        .get("builds")
        .and_then(Value::as_array)
        .expect("status should include builds");
    let versions: Vec<&str> = builds
        .iter()
        .filter_map(|b| b.get("version").and_then(Value::as_str))
        .collect();
    // CodeQL[rust/cleartext-logging]: this isolated lifecycle fixture has no app secrets; only test responses are printed.
    assert!(
        versions.contains(&"v1") && versions.contains(&"v2"),
        "expected status to include both running builds: {data}"
    );
}

#[tokio::test]
async fn failed_scale_persistence_leaves_memory_and_disk_unchanged() {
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
    let app_id = "my-app/production";
    let config = ProjectConfig {
        name: "my-app".into(),
        environment: "production".into(),
        version: "v1".into(),
        min_instances: 1,
        max_instances: 4,
        ..Default::default()
    };
    state.state_store.upsert_app(&config, &[]).unwrap();
    let app = state.project_manager.register_project(config);
    app.set_state(ProjectState::Running);

    state.state_store.fail_app_commits(true);
    let response = state
        .handle_command(Command::Scale {
            app: app_id.into(),
            instances: Some(0),
            service: None,
            reset: false,
        })
        .await;
    let Response::Error { message, .. } = response else {
        panic!("scale persistence failure must be reported");
    };
    assert!(
        message.contains("Could not persist replica count"),
        "{message}"
    );
    assert_eq!(app.config.read().min_instances, 1);
    assert_eq!(
        state
            .state_store
            .load_apps()
            .unwrap()
            .into_iter()
            .find(|persisted| persisted.config.deployment_id() == app_id)
            .unwrap()
            .config
            .min_instances,
        1
    );

    state.state_store.fail_app_commits(false);
    let retried = state
        .handle_command(Command::Scale {
            app: app_id.into(),
            instances: Some(0),
            service: None,
            reset: false,
        })
        .await;
    assert!(matches!(retried, Response::Ok { .. }), "{retried:?}");
    assert_eq!(app.config.read().min_instances, 0);
    assert_eq!(
        state
            .state_store
            .load_apps()
            .unwrap()
            .into_iter()
            .find(|persisted| persisted.config.deployment_id() == app_id)
            .unwrap()
            .config
            .min_instances,
        0
    );
}
