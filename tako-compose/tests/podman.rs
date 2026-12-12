//! Exercise the production engine boundary without a daemon, registry or a
//! machine-wide PATH change. The isolated test child sees only the fake CLI.
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tako_compose::ComposeRuntime;

#[tokio::test]
async fn registry_only_lifecycle() {
    let Some(root) = std::env::var_os("TAKO_PODMAN_FIXTURE") else {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().canonicalize().unwrap();
        let executable = dir.join("podman");
        fs::write(&executable, include_str!("podman.py")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fs::hard_link(&executable, dir.join("systemd-run")).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "registry_only_lifecycle", "--nocapture"])
            .env("TAKO_PODMAN_FIXTURE", &dir)
            .env("PATH", &dir);
        // A hot upgrade inherits the old unit's environment. It must still
        // use a user scope and must not retry a failed start unscoped.
        fs::write(dir.join("deny-scope"), "").unwrap();
        let denied = child
            .env_remove("TAKO_PODMAN_USER_SCOPE")
            .env("INVOCATION_ID", "old-unit")
            .env("XDG_RUNTIME_DIR", &dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/fake/bus")
            .output()
            .unwrap();
        assert!(
            denied.status.success(),
            "{}",
            String::from_utf8_lossy(&denied.stderr)
        );
        assert!(!dir.join("events").exists());
        fs::remove_file(dir.join("deny-scope")).unwrap();
        let result = child
            .env_remove("INVOCATION_ID")
            .env("TAKO_PODMAN_USER_SCOPE", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    };
    let root = std::path::PathBuf::from(root);
    if root.join("deny-scope").exists() {
        let err = tako_compose::start_detached(&"b".repeat(64))
            .await
            .unwrap_err();
        assert!(err.contains("user scope unavailable"), "{err}");
        return;
    }
    let release = root.join("release");
    fs::create_dir(&release).unwrap();
    fs::write(
        release.join("compose.yaml"),
        r#"
services:
  worker:
    image: docker.io/library/busybox:1.37
    x-tako: {http: true}
    expose: ["8080"]
    command: [sleep, "3600"]
    stop_grace_period: 3m
    environment: [TOKEN=$TOKEN]
    volumes: [state:/state]
    secrets: [password]
    deploy: {update_config: {monitor: 0s}}
volumes: {state: {}}
secrets: {password: {environment: TOKEN}}
"#,
    )
    .unwrap();
    let config = tako_compose::load_config(&release, "compose.yaml").unwrap();
    let runtime = ComposeRuntime::new(
        release.clone(),
        config,
        HashMap::from([
            (
                "TAKO_DATA_DIR".into(),
                root.join("data/app").display().to_string(),
            ),
            ("TOKEN".into(), "sensitive$literal".into()),
        ]),
    )
    .unwrap();
    fs::write(root.join("rootful"), "").unwrap();
    assert!(
        runtime
            .prepare(&release)
            .await
            .unwrap_err()
            .contains("rootless")
    );
    fs::remove_file(root.join("rootful")).unwrap();
    runtime.prepare(&release).await.unwrap();
    let mut initial = runtime.begin_rollout().await.unwrap();
    initial.apply().await.unwrap();
    let first = initial.containers()[0].clone();
    assert!(first.healthy());
    assert!(
        first
            .writable_volumes
            .contains(&format!("{}_state", runtime.project))
    );
    initial.finish().await.unwrap();
    fs::remove_file(release.join("compose.yaml")).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(root.join("port"), port.to_string()).unwrap();
    let mut adopted = runtime.begin_rollout().await.unwrap();
    adopted.restore_after_shutdown().await.unwrap();
    assert_eq!(adopted.containers()[0].id, first.id);
    assert_eq!(adopted.containers()[0].port, Some(port));
    adopted.finish().await.unwrap();
    drop(listener);
    // Normal reconciliation never restarts a running peer, even with
    // a dead forwarder. A cold primary repairs it once and keeps its ID.
    let mut normal = runtime.begin_rollout().await.unwrap();
    normal.apply().await.unwrap();
    normal.finish().await.unwrap();
    assert!(
        !fs::read_to_string(root.join("events"))
            .unwrap()
            .contains("container stop")
    );
    let mut recovered = runtime.begin_rollout().await.unwrap();
    recovered.restore_after_shutdown().await.unwrap();
    assert_eq!(recovered.containers()[0].id, first.id);
    recovered.finish().await.unwrap();
    let output = runtime
        .logs(adopted.containers())
        .await
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    assert_eq!(output.stdout, b"fixture-log\n");
    runtime.stop().await.unwrap();
    assert!(!runtime.containers().await.unwrap()[0].running());
    tako_compose::cleanup_pending_project(&runtime.project)
        .await
        .unwrap();
    assert!(runtime.containers().await.unwrap().is_empty());
    assert!(!root.join("secret").exists());
    assert!(!root.join("network").exists());
    assert!(root.join("volume").exists());
    let events = fs::read_to_string(root.join("events")).unwrap();
    assert_eq!(events.matches("container create").count(), 1);
    assert_eq!(events.matches("container start").count(), 2);
    assert_eq!(
        fs::read_to_string(root.join("scopes"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(events.matches("pull --quiet").count(), 1);
    assert!(!events.contains("sensitive"));
}
