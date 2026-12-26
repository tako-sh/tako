use super::logger::noop_log_handle;
use super::*;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;

#[cfg(unix)]
#[tokio::test]
async fn stopping_native_instance_allows_sigterm_cleanup() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("stopped");
    let mut child = tokio::process::Command::new("sh")
        .args([
            "-c",
            "trap 'echo stopped > \"$1\"; exit 0' TERM; echo ready; while :; do sleep 0.01; done",
            "fixture",
        ])
        .arg(&marker)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
    let instance = Instance::new("shutdown".into(), "v1".into(), noop_log_handle());
    instance.set_process(child);
    instance.kill().await.unwrap();
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "stopped\n");
    assert!(!instance.is_alive().await);
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_stop_keeps_its_force_kill_deadline() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new("sh")
        .args([
            "-c",
            "trap '' TERM; echo ready; while :; do sleep 0.01; done",
        ])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
    let instance = Instance::new("forced".into(), "v1".into(), noop_log_handle());
    instance.set_process(child);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            instance.kill_with_grace(Duration::from_millis(50))
        )
        .await
        .is_err()
    );
    // Resuming with the production grace must preserve the first stop deadline.
    tokio::time::timeout(Duration::from_secs(2), instance.kill())
        .await
        .unwrap()
        .unwrap();
    assert!(!instance.is_alive().await);
}

#[test]
fn test_instance_state_transitions() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    assert_eq!(instance.state(), InstanceState::Starting);

    instance.set_state(InstanceState::Ready);
    assert_eq!(instance.state(), InstanceState::Ready);

    instance.set_state(InstanceState::Healthy);
    assert_eq!(instance.state(), InstanceState::Healthy);
}

#[test]
fn instance_state_round_trips_all_variants() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());

    for state in [
        InstanceState::Starting,
        InstanceState::Ready,
        InstanceState::Healthy,
        InstanceState::Unhealthy,
        InstanceState::Draining,
        InstanceState::Stopped,
    ] {
        instance.set_state(state);
        assert_eq!(instance.state(), state);
    }
}

#[test]
fn stop_error_display_names_stop_failure() {
    let error = InstanceError::StopError(std::io::Error::from_raw_os_error(1));

    assert!(error.to_string().starts_with("Failed to stop instance:"));
}

#[test]
fn host_instance_limit_allows_two_app_processes_per_cpu() {
    assert_eq!(host_instance_limit_for_parallelism(1), 2);
    assert_eq!(host_instance_limit_for_parallelism(2), 4);
    assert_eq!(host_instance_limit_for_parallelism(8), 16);
}

#[test]
fn effective_instance_limit_uses_lower_app_or_host_limit() {
    assert_eq!(
        effective_instance_limit(10),
        10.min(default_max_instances_for_host())
    );
    assert_eq!(effective_instance_limit(0), 0);
    assert_eq!(
        effective_instance_limit(u32::MAX),
        default_max_instances_for_host()
    );
}

#[test]
fn validate_requested_instances_rejects_above_effective_limit() {
    let limit = effective_instance_limit(4);

    assert!(validate_requested_instances(limit, 4).is_ok());
    let error = validate_requested_instances(limit.saturating_add(1), 4).unwrap_err();
    assert!(error.contains(&format!("at most {limit}")));
}

#[test]
fn test_instance_request_tracking() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    assert_eq!(instance.requests_total(), 0);

    instance.request_started();
    instance.request_finished();
    instance.request_started();
    instance.request_finished();
    instance.request_started();
    instance.request_finished();

    assert_eq!(instance.requests_total(), 3);
}

#[test]
fn request_finished_updates_idle_clock_only_when_instance_becomes_idle() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    instance.last_request_ms.store(1, Ordering::Relaxed);

    instance.request_started();
    instance.request_started();
    instance.request_finished();

    assert_eq!(instance.in_flight(), 1);
    assert_eq!(instance.last_request_ms.load(Ordering::Relaxed), 1);

    instance.request_finished();

    assert_eq!(instance.in_flight(), 0);
    assert!(instance.last_request_ms.load(Ordering::Relaxed) > 1);
}

#[test]
fn long_lived_requests_are_counted_in_flight_but_not_short() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    instance.last_request_ms.store(1, Ordering::Relaxed);

    instance.request_started();
    instance.request_started();
    instance.request_became_long_lived();
    assert_eq!(instance.in_flight(), 2);
    assert_eq!(instance.short_in_flight(), 1);
    assert_eq!(instance.long_lived_in_flight(), 1);

    instance.request_finished();
    assert_eq!(instance.in_flight(), 1);
    assert_eq!(instance.short_in_flight(), 0);
    assert_eq!(instance.last_request_ms.load(Ordering::Relaxed), 1);

    instance.long_lived_request_finished();
    assert_eq!(instance.in_flight(), 0);
    assert_eq!(instance.short_in_flight(), 0);
    assert_eq!(instance.long_lived_in_flight(), 0);
    assert!(instance.last_request_ms.load(Ordering::Relaxed) > 1);
}

#[test]
fn test_app_allocate_instances() {
    let (tx, _rx) = mpsc::channel(16);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        version: "v1".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, tx, noop_log_handle());

    let i1 = app.allocate_instance();
    assert!(!i1.id.is_empty());

    let i2 = app.allocate_instance();
    assert_ne!(i1.id, i2.id);

    let i3 = app.allocate_instance();
    assert_ne!(i2.id, i3.id);
    assert!(i3.internal_token().len() >= 16);
}

#[test]
fn test_allocate_instance_tracks_build_version() {
    let (tx, _rx) = mpsc::channel(16);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        version: "v1".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, tx, noop_log_handle());

    let v1_instance = app.allocate_instance();
    assert_eq!(v1_instance.build_version(), "v1");

    let mut next = app.config.read().clone();
    next.version = "v2".to_string();
    app.update_config(next);

    let v2_instance = app.allocate_instance();
    assert_eq!(v2_instance.build_version(), "v2");
}

#[test]
fn test_instance_internal_token_is_stable() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    let token = instance.internal_token().to_string();
    assert!(!token.is_empty());
    assert_eq!(instance.internal_token(), token);
}

#[test]
fn app_config_defaults_internal_host_to_app_scoped_tako_host() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(
        ProjectConfig {
            name: "demo".to_string(),
            version: "v1".to_string(),
            ..Default::default()
        },
        tx,
        noop_log_handle(),
    );

    assert_eq!(app.config.read().health_check_host, "demo.tako");
}

#[test]
fn internal_app_host_for_deployment_id_uses_base_app_name() {
    assert_eq!(internal_app_host_for_app_id("demo/production"), "demo.tako");
}

#[test]
fn test_instance_port_round_trips() {
    let instance = Instance::new("test-1".to_string(), "v1".to_string(), noop_log_handle());
    assert_eq!(instance.port(), None);
    instance.set_port(48_123);
    assert_eq!(instance.port(), Some(48_123));
}

#[tokio::test]
async fn test_app_manager_register() {
    let manager = ProjectManager::new(PathBuf::from("/tmp/tako-test"));

    let config = ProjectConfig {
        name: "my-app".to_string(),
        version: "1.0.0".to_string(),
        ..Default::default()
    };

    manager.register_project(config);

    let app = manager.get_project("my-app").unwrap();
    assert_eq!(app.name(), "my-app");
    assert_eq!(app.version(), "1.0.0");

    let apps = manager.list_projects();
    assert_eq!(apps.len(), 1);
    assert!(apps.contains(&"my-app".to_string()));
}

#[tokio::test]
async fn app_manager_shutdown_all_stops_registered_instances() {
    let dir = tempfile::tempdir().unwrap();
    let manager = ProjectManager::new(dir.path().to_path_buf());

    let app = manager.register_project(ProjectConfig {
        name: "my-app".to_string(),
        version: "1.0.0".to_string(),
        ..Default::default()
    });

    let instance = app.allocate_instance();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn test child");
    instance.set_process(child);
    assert!(instance.is_alive().await);

    manager.shutdown_all().await;

    assert!(app.get_instances().is_empty());
    assert_eq!(app.state(), ProjectState::Stopped);
}

#[test]
fn test_get_healthy_instances() {
    let (tx, _rx) = mpsc::channel(16);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, tx, noop_log_handle());

    let i1 = app.allocate_instance();
    let i2 = app.allocate_instance();
    let i3 = app.allocate_instance();

    app.set_instance_state(&i1, InstanceState::Healthy);
    app.set_instance_state(&i2, InstanceState::Starting);
    app.set_instance_state(&i3, InstanceState::Healthy);

    let healthy = app.get_healthy_instances();
    assert_eq!(healthy.len(), 2);
}

#[test]
fn healthy_instance_count_ignores_non_healthy_instances() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let healthy = app.allocate_instance();
    app.set_instance_state(&healthy, InstanceState::Healthy);
    let ready = app.allocate_instance();
    app.set_instance_state(&ready, InstanceState::Ready);
    let unhealthy = app.allocate_instance();
    app.set_instance_state(&unhealthy, InstanceState::Unhealthy);

    assert_eq!(app.healthy_instance_count(), 1);
}

#[test]
fn completed_health_probe_cannot_restore_a_draining_instance() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());
    let instance = app.allocate_instance();
    app.set_instance_state(&instance, InstanceState::Healthy);
    app.set_instance_state(&instance, InstanceState::Draining);
    assert!(!app.set_instance_health_state(&instance, InstanceState::Healthy));
    assert!(!app.set_instance_health_state(&instance, InstanceState::Unhealthy));
    assert_eq!(instance.state(), InstanceState::Draining);
    assert!(app.healthy_backend_for_request(0).is_none());
    app.set_instance_state(&instance, InstanceState::Stopped);
    assert!(!app.set_instance_health_state(&instance, InstanceState::Healthy));
}

#[test]
fn active_instance_list_tracks_state_changes_and_removal() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let instance = app.allocate_instance();
    assert_eq!(app.healthy_instance_count(), 0);

    app.set_instance_state(&instance, InstanceState::Healthy);
    assert_eq!(app.healthy_instance_count(), 1);

    app.set_instance_state(&instance, InstanceState::Healthy);
    assert_eq!(app.healthy_instance_count(), 1);

    app.set_instance_state(&instance, InstanceState::Draining);
    assert_eq!(app.healthy_instance_count(), 0);

    app.set_instance_state(&instance, InstanceState::Healthy);
    assert_eq!(app.healthy_instance_count(), 1);

    app.remove_instance(&instance.id);
    assert_eq!(app.healthy_instance_count(), 0);
}

#[test]
fn routing_suppression_keeps_healthy_instance_out_of_request_pool() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let instance = app.allocate_instance();
    app.suppress_instance_routing(&instance.id);
    app.set_instance_state(&instance, InstanceState::Healthy);

    assert!(app.is_instance_routing_suppressed(&instance.id));
    assert_eq!(app.healthy_instance_count(), 0);
    assert!(app.healthy_instance_at(0).is_none());
}

#[test]
fn rollout_cutover_leaves_all_candidates_suppressed_if_any_have_died() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());
    let candidates = [app.allocate_instance(), app.allocate_instance()];
    for candidate in &candidates {
        app.suppress_instance_routing(&candidate.id);
        app.set_instance_state(candidate, InstanceState::Healthy);
    }
    app.set_instance_health_state(&candidates[1], InstanceState::Stopped);
    let error = app
        .enable_rollout_routing(&candidates, &[], || panic!("must not commit"))
        .unwrap_err();
    assert!(error.contains(&candidates[1].id));
    assert!(error.contains("stopped"));
    assert!(
        candidates
            .iter()
            .all(|candidate| app.is_instance_routing_suppressed(&candidate.id))
    );
    assert_eq!(app.healthy_instance_count(), 0);
}

#[test]
fn rollout_cutover_publishes_all_healthy_candidates() {
    let (tx, _rx) = mpsc::channel(16);
    let app = std::sync::Arc::new(Project::new(
        ProjectConfig::default(),
        tx,
        noop_log_handle(),
    ));
    let candidates = [app.allocate_instance(), app.allocate_instance()];
    for candidate in &candidates {
        app.suppress_instance_routing(&candidate.id);
        app.set_instance_state(candidate, InstanceState::Healthy);
    }
    let (done, result) = std::sync::mpsc::channel();
    let worker_app = app.clone();
    let worker = std::thread::spawn(move || {
        let _ = done.send(worker_app.enable_rollout_routing(&candidates, &[], || Ok(())));
    });
    assert_eq!(
        result
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("rollout cutover must complete"),
        Ok(())
    );
    worker.join().unwrap();
    assert_eq!(app.healthy_instance_count(), 2);
    assert!(
        app.get_instances()
            .iter()
            .all(|instance| !app.is_instance_routing_suppressed(&instance.id))
    );
}

#[test]
fn enabling_routing_adds_suppressed_healthy_instance_to_request_pool() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let instance = app.allocate_instance();
    app.suppress_instance_routing(&instance.id);
    app.set_instance_state(&instance, InstanceState::Healthy);

    app.enable_instance_routing(&instance);

    assert!(!app.is_instance_routing_suppressed(&instance.id));
    let selected = app
        .healthy_instance_at(0)
        .expect("enabled healthy instance should be selectable");
    assert_eq!(selected.id, instance.id);
}

#[test]
fn routing_enable_and_health_failure_leave_no_unhealthy_backend() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());
    let instance = app.allocate_instance();
    let barrier = std::sync::Barrier::new(3);
    let mut invalid_backends = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..5_000 {
                barrier.wait();
                app.enable_instance_routing(&instance);
                barrier.wait();
            }
        });
        scope.spawn(|| {
            for _ in 0..5_000 {
                barrier.wait();
                app.set_instance_health_state(&instance, InstanceState::Unhealthy);
                barrier.wait();
            }
        });
        for _ in 0..5_000 {
            app.suppress_instance_routing(&instance.id);
            app.set_instance_state(&instance, InstanceState::Healthy);
            barrier.wait();
            barrier.wait();
            invalid_backends += usize::from(app.healthy_backend_for_request(0).is_some());
        }
    });
    assert_eq!(
        invalid_backends, 0,
        "unhealthy instances must never remain routable"
    );
}

#[test]
fn routing_suppression_and_health_success_leave_no_suppressed_backend() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());
    let instance = app.allocate_instance();
    let barrier = std::sync::Barrier::new(3);
    let mut invalid_backends = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..5_000 {
                barrier.wait();
                app.suppress_instance_routing(&instance.id);
                barrier.wait();
            }
        });
        scope.spawn(|| {
            for _ in 0..5_000 {
                barrier.wait();
                app.set_instance_health_state(&instance, InstanceState::Healthy);
                barrier.wait();
            }
        });
        for _ in 0..5_000 {
            app.set_instance_state(&instance, InstanceState::Unhealthy);
            app.enable_instance_routing(&instance);
            barrier.wait();
            barrier.wait();
            invalid_backends += usize::from(app.healthy_backend_for_request(0).is_some());
        }
    });
    assert_eq!(
        invalid_backends, 0,
        "suppressed instances must never remain routable"
    );
}

#[test]
fn healthy_instance_at_returns_only_healthy_instances() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let ready = app.allocate_instance();
    app.set_instance_state(&ready, InstanceState::Ready);
    let healthy = app.allocate_instance();
    app.set_instance_state(&healthy, InstanceState::Healthy);
    let unhealthy = app.allocate_instance();
    app.set_instance_state(&unhealthy, InstanceState::Unhealthy);

    let selected = app
        .healthy_instance_at(0)
        .expect("one healthy instance should be selectable");

    assert_eq!(selected.id, healthy.id);
    assert!(app.healthy_instance_at(1).is_none());
}

#[test]
fn has_starting_instance_detects_startup_states_without_snapshotting() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    assert!(!app.has_starting_instance());

    app.allocate_instance().set_state(InstanceState::Healthy);
    assert!(!app.has_starting_instance());

    app.allocate_instance().set_state(InstanceState::Ready);
    assert!(app.has_starting_instance());
}

#[test]
fn has_starting_instance_keeps_fast_probes_for_suppressed_rollout_instances() {
    let (tx, _rx) = mpsc::channel(16);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());

    let instance = app.allocate_instance();
    app.suppress_instance_routing(&instance.id);
    app.set_instance_state(&instance, InstanceState::Healthy);

    assert!(app.has_starting_instance());

    app.enable_instance_routing(&instance);

    assert!(!app.has_starting_instance());
}

#[test]
fn app_last_error_roundtrip() {
    let (tx, _rx) = mpsc::channel(1);
    let app = Project::new(ProjectConfig::default(), tx, noop_log_handle());
    assert_eq!(app.last_error(), None);

    app.set_last_error("boom");
    assert_eq!(app.last_error(), Some("boom".to_string()));

    app.clear_last_error();
    assert_eq!(app.last_error(), None);
}
