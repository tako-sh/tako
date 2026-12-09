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
    let app = state.app_manager.register_app(AppConfig {
        name: "paused".into(),
        environment: "production".into(),
        version: "v1".into(),
        path: release.clone(),
        min_instances: 1,
        ..Default::default()
    });
    state.load_balancer.register_app(app.clone());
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
    assert_eq!(app.state(), AppState::Stopped);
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
        AppState::Stopped,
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
    let app = restored.app_manager.get_app("paused/production").unwrap();
    assert_eq!(app.state(), AppState::Stopped);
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
    let app = state.app_manager.register_app(AppConfig {
        name: "idle".into(),
        environment: "production".into(),
        version: "v1".into(),
        command: vec!["/bin/sh".into(), "-c".into(), "exit 99".into()],
        path: release,
        min_instances: 0,
        ..Default::default()
    });
    app.set_state(AppState::Idle);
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
        AppState::Idle,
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
    let app = state.app_manager.register_app(AppConfig {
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
    state.persist_app_state(&app.name()).await;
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
    assert!(state.app_manager.get_app(&app.name()).is_some());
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

    let app = state_a.app_manager.register_app(AppConfig {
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
    state_a.load_balancer.register_app(app.clone());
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
        .app_manager
        .get_app("my-app/production")
        .expect("app restored");
    assert_eq!(restored.config.read().min_instances, 0);
    assert_eq!(restored.state(), AppState::Idle);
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

    let app = state.app_manager.register_app(AppConfig {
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
    state.load_balancer.register_app(app.clone());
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
            force: false,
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
        &[
            "/bin/sh",
            "-c",
            "cat <&3 >/dev/null; echo 43210 >&4; exec sleep 30",
        ],
        None,
        300,
    );
    let archive_path = temp.path().join("original.tar.zst");
    let encoder =
        zstd::stream::write::Encoder::new(std::fs::File::create(&archive_path).unwrap(), 3)
            .unwrap();
    let mut archive = tar::Builder::new(encoder);
    archive.append_dir_all(".", &release).unwrap();
    archive.into_inner().unwrap().finish().unwrap();
    std::fs::remove_dir_all(&release).unwrap();
    state
        .store_uploaded_release_artifact(app_id, "v1", &archive_path)
        .unwrap();
    std::fs::remove_dir_all(&release).unwrap();
    state.app_manager.register_app(AppConfig {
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
                .join("apps/my-app/production/archives/v1/release.tar.zst")
        )
        .unwrap(),
        std::fs::read(&archive_path).unwrap(),
    );
    state.app_manager.stop_app(app_id).await.unwrap();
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
    let app = state_a.app_manager.register_app(AppConfig {
        name: "my-app/production".to_string(),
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
    state_a.load_balancer.register_app(app);
    {
        let mut route_table = state_a.routes.write();
        route_table.set_app_routes(
            "my-app/production".to_string(),
            vec!["api.example.com".to_string()],
        );
    }
    state_a.persist_app_state("my-app/production").await;

    let response = state_a
        .handle_command(Command::Delete {
            app: "my-app/production".to_string(),
        })
        .await;
    assert!(matches!(response, Response::Ok { .. }));

    let state_b = ServerState::new(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
    )
    .unwrap();
    state_b.restore_from_state_store().await.unwrap();
    assert!(state_b.app_manager.get_app("my-app/production").is_none());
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
            force: false,
        })
        .await;

    // CodeQL[rust/cleartext-logging]: this isolated lifecycle fixture has no app secrets; only test responses are printed.
    assert!(
        matches!(response, Response::Error { .. }),
        "expected startup validation failure for on-demand deploy: {response:?}"
    );
}

// TODO: This test needs a rewrite to work with the plugin-derived launch
// command. The fake bun script exits immediately because the spawner's
// binary resolution doesn't find the fake bun via the manifest's PATH.
// The deploy lifecycle is fully covered by e2e tests (e2e/fixtures/).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[tokio::test]
#[ignore = "needs rewrite for plugin architecture"]
async fn deploy_on_demand_keeps_one_warm_instance_after_successful_deploy() {
    if !python3_ok() || !python3_can_bind_loopback_tcp() {
        return;
    }

    let temp = TempDir::new().unwrap();
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: temp.path().join("certs"),
        ..Default::default()
    }));
    let runtime = ServerRuntimeConfig {
        socket: "/tmp/tako-warm.sock".to_string(),
        ..ServerRuntimeConfig::for_defaults(temp.path().to_path_buf())
    };
    let state = ServerState::new_with_runtime(
        temp.path().to_path_buf(),
        cert_manager,
        None,
        empty_challenge_tokens(),
        runtime,
    )
    .unwrap();

    let fake_bin_dir = temp.path().join("bin");
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    let release_dir = temp.path().join("apps/warm-app/releases/v1");
    std::fs::create_dir_all(&release_dir).unwrap();
    std::fs::write(
        release_dir.join("http.py"),
        r#"import json, os
from http.server import BaseHTTPRequestHandler, HTTPServer
with os.fdopen(3) as pipe:
    token = json.load(pipe)["token"]
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("X-Tako-Internal-Token", token)
        self.end_headers()
        self.wfile.write(b'{"status":"ok"}')
    def log_message(self, *args):
        pass
server = HTTPServer(("127.0.0.1", 0), Handler)
with os.fdopen(4, "w") as ready:
    print(server.server_port, file=ready)
server.serve_forever()
"#,
    )
    .unwrap();
    write_release_manifest(
        &release_dir,
        "native",
        "http.py",
        &["python3", "{main}"],
        None,
        300,
    );

    let app = state.app_manager.register_app(AppConfig {
        name: "warm-app".to_string(),
        version: "v0".to_string(),
        path: release_dir.clone(),
        command: vec![
            "/bin/sh".to_string(),
            "-lc".to_string(),
            "exit 0".to_string(),
        ],
        min_instances: 0,
        max_instances: 4,
        ..Default::default()
    });
    state.load_balancer.register_app(app);

    let response = state
        .handle_command(Command::Deploy {
            app: "warm-app".to_string(),
            version: "v1".to_string(),
            path: release_dir.to_string_lossy().to_string(),
            routes: vec!["warm.localhost".to_string()],
            source_ip: tako_core::SourceIpMode::Auto,
            secrets_digest: None,
            storages: Some(HashMap::new()),
            databases: None,
            ssl: tako_core::SslBinding::default(),
            force: false,
        })
        .await;
    // CodeQL[rust/cleartext-logging]: this isolated lifecycle fixture has no app secrets; only test responses are printed.
    assert!(
        matches!(response, Response::Ok { .. }),
        "expected successful on-demand deploy: {response:?}"
    );

    let status = state
        .handle_command(Command::Status {
            app: "warm-app".to_string(),
        })
        .await;
    let Response::Ok { data } = status else {
        panic!("expected status response for warm-app");
    };

    assert_eq!(data.get("state").and_then(Value::as_str), Some("running"));
    let instances = data
        .get("instances")
        .and_then(Value::as_array)
        .expect("status should include instances");
    assert_eq!(instances.len(), 1);
}

#[tokio::test]
async fn instance_idle_event_resets_cold_start_when_app_scales_to_zero() {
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

    let app = state.app_manager.register_app(AppConfig {
        name: "idle-app".to_string(),
        version: "v1".to_string(),
        min_instances: 0,
        idle_timeout: Duration::ZERO,
        ..Default::default()
    });
    state.load_balancer.register_app(app.clone());
    app.set_state(AppState::Running);

    let instance = app.allocate_instance();
    app.set_instance_state(&instance, InstanceState::Healthy);

    // Simulate a prior successful cold start.
    state.cold_start.begin("idle-app");
    state.cold_start.mark_ready("idle-app");
    assert!(!state.cold_start.begin("idle-app").leader);

    tokio::time::sleep(Duration::from_millis(2)).await;

    handle_idle_event(
        &state,
        crate::scaling::IdleEvent::InstanceIdle {
            app: "idle-app".to_string(),
            instance_id: instance.id.clone(),
        },
    )
    .await;

    assert!(app.get_instances().is_empty());
    assert_eq!(app.state(), AppState::Idle);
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

    let app = state.app_manager.register_app(AppConfig {
        name: "metrics-app".to_string(),
        version: "v1".to_string(),
        min_instances: 1,
        ..Default::default()
    });
    state.load_balancer.register_app(app.clone());
    app.set_state(AppState::Running);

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

    let app = state.app_manager.register_app(AppConfig {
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
