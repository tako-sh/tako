use super::*;
use std::time::Duration;
use tempfile::tempdir;

async fn wait_for_exit(sup: &WorkerSupervisor) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while sup.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker did not exit");
}

fn sleep_spec(cwd: PathBuf, workers: u32, sleep_secs: &str) -> WorkerSpec {
    WorkerSpec {
        app: "test".into(),
        workers,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["sleep".into(), sleep_secs.into()],
        cwd,
        env: HashMap::new(),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    }
}

#[tokio::test]
async fn external_workers_are_never_spawned_and_stay_healthy_until_drained() {
    let sup = WorkerSupervisor::new(WorkerSpec::external("shop/production", "v1"));
    sup.start().await.unwrap();
    sup.wake().unwrap();
    sup.bootstrap_schedules().unwrap();
    assert!(!sup.is_running());
    assert_eq!(sup.remaining_children(), 0);
    assert_eq!(sup.check_startup_health(), Ok(()));
    sup.begin_drain();
    assert!(sup.check_startup_health().is_err());
}

#[test]
fn workflow_lanes_from_dir_include_default_and_declared_groups() {
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("send-email.ts"),
        r#"export default defineWorkflow("send-email", { worker: "email", handler: async () => {} });"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("notes.ts"),
        "export default defineWorkflow(\"notes\", { handler: async () => {} });",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("ignored.ts"),
        "// worker: \"commented\"\nconst worker = \"not-a-key\";",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("network.d.ts"),
        "export type Remote = { worker: 'remote-only' };",
    )
    .unwrap();

    let mut spec = sleep_spec(dir.path().into(), 0, "10");
    spec.concurrency = crate::MANAGED_WORKER_CLAIM_LIMIT;
    spec.lanes = workflow_lanes_from_dir(dir.path());
    let lanes = spec.resolved_lanes();
    for lane in &lanes {
        assert_eq!(lane.workers, 0);
        assert_eq!(spec.effective_env(lane)["TAKO_WORKER_CONCURRENCY"], "10");
    }
    let names: Vec<&str> = lanes.iter().map(|lane| lane.name.as_str()).collect();
    assert_eq!(names, ["default", "email"]);
}

#[tokio::test]
async fn start_noop_when_workers_zero() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 0, "10"));
    sup.start().await.unwrap();
    assert!(!sup.is_running());
}

#[tokio::test]
async fn start_spawns_n_workers_when_workers_positive() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 2, "10"));
    sup.start().await.unwrap();
    assert!(sup.is_running());
    assert_eq!(sup.state.lock().children.len(), 2);
    sup.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn wake_spawns_one_on_scale_to_zero_when_none_running() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 0, "10"));
    sup.wake().unwrap();
    assert!(sup.is_running());
    sup.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn wake_does_not_oversubscribe_when_already_running() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 0, "10"));
    sup.wake().unwrap();
    sup.wake().unwrap();
    sup.wake().unwrap();
    assert_eq!(sup.state.lock().children.len(), 1);
    sup.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn shutdown_sigterms_children_and_waits() {
    let dir = tempdir().unwrap();
    // Use a short sleep so the child exits promptly on SIGTERM (default
    // disposition for `sleep` is to exit on SIGTERM).
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 1, "60"));
    sup.start().await.unwrap();
    assert!(sup.is_running());
    sup.shutdown(Duration::from_secs(2)).await;
    assert!(!sup.is_running());
}

#[tokio::test]
async fn shutdown_reaps_children_that_ignore_sigterm() {
    let dir = tempdir().unwrap();
    let spec = WorkerSpec {
        app: "test".into(),
        workers: 1,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["sh".into(), "-c".into(), "trap '' TERM; sleep 60".into()],
        cwd: dir.path().into(),
        env: HashMap::new(),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    };
    let sup = WorkerSupervisor::new(spec);
    sup.start().await.unwrap();
    assert!(sup.is_running());
    sup.shutdown(Duration::from_millis(50)).await;
    assert_eq!(sup.state.lock().children.len(), 0);
}

#[tokio::test]
async fn wake_respawns_missing_always_on_worker() {
    let dir = tempdir().unwrap();
    // Start with 1 always-on worker that sleeps briefly then exits.
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 1, "0.05"));
    sup.start().await.unwrap();
    wait_for_exit(&sup).await;
    assert!(!sup.is_running());
    sup.wake().unwrap();
    assert!(sup.is_running());
    sup.shutdown(Duration::from_secs(1)).await;
}

fn failing_spec(cwd: PathBuf) -> WorkerSpec {
    // `false` exits immediately with status 1. Simulates a worker whose
    // bootstrap throws (bad code, missing entrypoint, etc.) — exits
    // non-zero without claiming any runs.
    WorkerSpec {
        app: "test".into(),
        workers: 0,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["false".into()],
        cwd,
        env: HashMap::new(),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    }
}

#[tokio::test]
async fn health_check_ok_before_any_spawn() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(sleep_spec(dir.path().into(), 0, "10"));
    assert!(sup.check_startup_health().is_ok());
}

#[tokio::test]
async fn health_check_fails_after_worker_exits_without_claiming() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(failing_spec(dir.path().into()));
    sup.wake().unwrap();
    wait_for_exit(&sup).await;
    // Re-poll: this call processes exits and flips the health flag.
    let err = sup.check_startup_health().expect_err("should be unhealthy");
    assert!(
        err.contains("worker exited"),
        "error should describe cold exit, got: {err}"
    );
}

#[tokio::test]
async fn notify_claimed_clears_unhealthy_state() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(failing_spec(dir.path().into()));
    sup.wake().unwrap();
    wait_for_exit(&sup).await;
    sup.check_startup_health().unwrap_err();
    sup.notify_claimed();
    assert!(sup.check_startup_health().is_ok());
}

#[tokio::test]
async fn wake_returns_error_while_in_unhealthy_cooldown() {
    let dir = tempdir().unwrap();
    let sup = WorkerSupervisor::new(failing_spec(dir.path().into()));
    sup.wake().unwrap();
    wait_for_exit(&sup).await;
    // First wake after cold-exit observation must refuse to respawn.
    sup.check_startup_health().unwrap_err();
    let err = sup.wake().expect_err("wake during cooldown should error");
    assert!(matches!(err, SupervisorError::Unhealthy(_)));
}

#[tokio::test]
async fn clean_idle_exit_does_not_mark_unhealthy() {
    // `true` exits 0 immediately — simulates a clean idle-out.
    let dir = tempdir().unwrap();
    let spec = WorkerSpec {
        app: "test".into(),
        workers: 0,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["true".into()],
        cwd: dir.path().into(),
        env: HashMap::new(),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    };
    let sup = WorkerSupervisor::new(spec);
    sup.wake().unwrap();
    wait_for_exit(&sup).await;
    assert!(sup.check_startup_health().is_ok());
}

#[tokio::test]
async fn background_reaper_collects_clean_idle_exit_without_poll() {
    let dir = tempdir().unwrap();
    let spec = WorkerSpec {
        app: "test".into(),
        workers: 0,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["true".into()],
        cwd: dir.path().into(),
        env: HashMap::new(),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    };
    let sup = WorkerSupervisor::new(spec);
    sup.wake().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !sup.state.lock().children.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background reaper did not collect exited worker");
}

#[cfg(unix)]
#[tokio::test]
async fn wake_accepts_clean_exit_when_worker_closes_bootstrap_pipe() {
    let dir = tempdir().unwrap();
    let spec = WorkerSpec {
        app: "test".into(),
        workers: 0,
        concurrency: 1,
        idle_timeout_ms: 0,
        command: vec!["sh".into(), "-c".into(), "exec 3<&-; true".into()],
        cwd: dir.path().into(),
        env: HashMap::new(),
        secrets: HashMap::from([("BIG_SECRET".to_string(), "x".repeat(1024 * 1024))]),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    };
    let sup = WorkerSupervisor::new(spec);

    sup.wake().unwrap();
    wait_for_exit(&sup).await;

    assert!(sup.check_startup_health().is_ok());
}

#[cfg(unix)]
#[test]
fn bootstrap_pipe_envelope_has_token_and_secrets() {
    use std::io::Read;

    let secrets = HashMap::from([
        ("DATABASE_URL".to_string(), "libsql://x".to_string()),
        ("API_KEY".to_string(), "sk-123".to_string()),
    ]);
    let storages = HashMap::from([(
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
            path: Some("storage/uploads".to_string()),
            signing_key: Some("local-signing-key".to_string()),
        },
    )]);
    let token = "worker-token-abc";

    let (read_end, writer) = create_bootstrap_pipe(
        token,
        tako_core::bootstrap::Bindings {
            secrets: &secrets,
            storages: &storages,
            databases: &HashMap::new(),
            kv: &HashMap::new(),
        },
    )
    .expect("create pipe");

    let mut buf = String::new();
    let mut file = std::fs::File::from(read_end);
    file.read_to_string(&mut buf).expect("read pipe");
    writer.join().expect("writer thread").expect("write ok");

    let parsed: serde_json::Value = serde_json::from_str(&buf).expect("valid JSON");
    assert_eq!(parsed["token"].as_str(), Some(token));
    assert_eq!(
        parsed["secrets"]["DATABASE_URL"].as_str(),
        Some("libsql://x")
    );
    assert_eq!(parsed["secrets"]["API_KEY"].as_str(), Some("sk-123"));
    assert_eq!(
        parsed["storages"]["uploads"]["provider"].as_str(),
        Some("local")
    );
    assert_eq!(
        parsed["storages"]["uploads"]["path"].as_str(),
        Some("storage/uploads")
    );
}

#[cfg(unix)]
#[test]
fn bootstrap_pipe_is_always_created_even_with_empty_secrets() {
    use std::io::Read;

    let secrets: HashMap<String, String> = HashMap::new();
    let token = "still-has-a-token";

    let storages = HashMap::new();
    let (read_end, writer) = create_bootstrap_pipe(
        token,
        tako_core::bootstrap::Bindings {
            secrets: &secrets,
            storages: &storages,
            databases: &HashMap::new(),
            kv: &HashMap::new(),
        },
    )
    .expect("create pipe");

    let mut buf = String::new();
    let mut file = std::fs::File::from(read_end);
    file.read_to_string(&mut buf).expect("read pipe");
    writer.join().expect("writer thread").expect("write ok");

    let parsed: serde_json::Value = serde_json::from_str(&buf).expect("valid JSON");
    assert_eq!(parsed["token"].as_str(), Some(token));
    assert!(parsed["secrets"].is_object());
    assert_eq!(parsed["secrets"].as_object().unwrap().len(), 0);
}

#[tokio::test]
async fn effective_env_sets_concurrency_and_idle_timeout() {
    let spec = WorkerSpec {
        app: "a".into(),
        workers: 1,
        concurrency: 7,
        idle_timeout_ms: 12_000,
        command: vec!["sleep".into(), "0".into()],
        cwd: ".".into(),
        env: HashMap::from([("FOO".to_string(), "bar".to_string())]),
        secrets: HashMap::new(),
        storages: HashMap::new(),
        databases: HashMap::new(),
        kv: HashMap::new(),
        log_sink: None,
        isolation: None,
        lanes: Vec::new(),
        external: false,
    };
    let [mut lane] = spec.resolved_lanes().try_into().unwrap();
    let env = spec.effective_env(&lane);
    assert_eq!(
        env.get("TAKO_WORKER_CONCURRENCY").map(String::as_str),
        Some("7")
    );
    assert_eq!(
        env.get("TAKO_WORKER_IDLE_TIMEOUT_MS").map(String::as_str),
        Some("0")
    );
    lane.workers = 0;
    assert_eq!(
        spec.effective_env(&lane)["TAKO_WORKER_IDLE_TIMEOUT_MS"],
        "12000"
    );
    assert_eq!(
        env.get("TAKO_WORKFLOW_WORKER").map(String::as_str),
        Some("default")
    );
    assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
}

#[tokio::test]
async fn claims_in_one_lane_do_not_mask_a_cold_crash_in_another() {
    let dir = tempdir().unwrap();
    let mut spec = sleep_spec(dir.path().into(), 0, "60");
    spec.lanes = vec![
        WorkerLane {
            name: "alpha".into(),
            workers: 1,
            concurrency: 1,
            command: Some(WorkerCommand::Process(vec![
                "sh".into(),
                "-c".into(),
                "sleep 0.05; exit 1".into(),
            ])),
        },
        WorkerLane {
            name: "beta".into(),
            workers: 1,
            concurrency: 1,
            command: Some(WorkerCommand::Process(vec!["sleep".into(), "60".into()])),
        },
    ];
    let sup = WorkerSupervisor::new(spec);
    sup.start().await.unwrap();
    assert_eq!(sup.state.lock().children.len(), 2);
    // A worker in beta claims a run. It must not count as a claim for alpha.
    sup.notify_claimed_by("worker-beta-123-id");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let _ = sup.check_startup_health();
            if !sup
                .state
                .lock()
                .children
                .iter()
                .any(|child| child.lane == "alpha")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let err = sup
        .check_startup_health()
        .expect_err("alpha crashed before claiming a run");
    assert!(err.contains("worker exited"), "{err}");
    assert!(err.contains("alpha"), "{err}");
    // A later claim in beta must not clear alpha's cooldown either.
    sup.notify_claimed_by("worker-beta-124-id");
    assert!(sup.check_startup_health().is_err());
    sup.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn a_crashed_lane_does_not_block_spawning_another_lane() {
    let dir = tempdir().unwrap();
    let mut spec = sleep_spec(dir.path().into(), 0, "60");
    spec.lanes = vec![
        WorkerLane {
            name: "alpha".into(),
            workers: 1,
            concurrency: 1,
            command: Some(WorkerCommand::Process(vec!["false".into()])),
        },
        WorkerLane {
            name: "beta".into(),
            workers: 0,
            concurrency: 1,
            command: Some(WorkerCommand::Process(vec!["sleep".into(), "60".into()])),
        },
    ];
    let sup = WorkerSupervisor::new(spec);
    sup.start().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let _ = sup.check_startup_health();
            if sup.state.lock().children.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let err = sup.check_startup_health().expect_err("alpha cold crashed");
    assert!(err.contains("worker exited"), "{err}");

    // Alpha's cooldown must not stop beta from waking; alpha itself stays
    // skipped, and another wake does not duplicate beta.
    let err = sup.wake().expect_err("alpha is still unhealthy");
    assert!(matches!(err, SupervisorError::Unhealthy(_)), "{err:?}");
    {
        let state = sup.state.lock();
        let lanes: Vec<&str> = state
            .children
            .iter()
            .map(|child| child.lane.as_str())
            .collect();
        assert_eq!(lanes, ["beta"]);
    }
    let _ = sup.wake();
    assert_eq!(
        sup.state
            .lock()
            .children
            .iter()
            .filter(|child| child.lane == "beta")
            .count(),
        1
    );
    sup.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn server_drain_retains_workers_after_cancel_and_reports_forced_kill() {
    let dir = tempdir().unwrap();
    let mut spec = sleep_spec(dir.path().into(), 1, "60");
    spec.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap '' TERM; touch ready; exec sleep 60".into(),
    ];
    let sup = Arc::new(WorkerSupervisor::new(spec));
    sup.start().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !dir.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let task = tokio::spawn({
        let sup = sup.clone();
        async move { sup.shutdown_gracefully().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !sup.state.lock().shutting_down {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(sup.remaining_children(), 1);
    sup.wake().unwrap();
    assert_eq!(sup.remaining_children(), 1);
    assert_eq!(sup.force_stop(), (1, 0));
    tokio::time::timeout(Duration::from_secs(2), async {
        while sup.remaining_children() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    sup.wake().unwrap();
    assert_eq!(sup.remaining_children(), 0);
    assert_eq!(sup.force_stop(), (0, 0));
}
