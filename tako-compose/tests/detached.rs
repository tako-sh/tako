//! A real container, observed by two independent clients of the service socket.
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tako_compose::{ServiceRole, detached, single_service};
use tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV;
use tako_core::container::ContainerOptions;

#[tokio::test]
#[ignore = "requires a rootless Tako runtime and registry access"]
async fn detached_lifecycle() {
    let root = tako_oci::run_dir().parent().unwrap().to_owned();
    // The runtime accepts SDK mounts only under its own data directory.
    // Use the same empty, disposable root as the serial server tests.
    let data = std::env::var_os("TAKO_TEST_RUNTIME_DATA").expect("set up a disposable runtime");
    assert_eq!(std::env::var_os("TAKO_DATA_DIR").as_ref(), Some(&data));
    let runtime_dir = std::path::PathBuf::from(data).join("runtime");
    let sockets = runtime_dir.join("compose");
    fs::create_dir(&runtime_dir).unwrap();
    fs::create_dir(&sockets).unwrap();
    let socket_dir = tempfile::Builder::new()
        .prefix("worker-test-")
        .tempdir_in(&sockets)
        .unwrap();
    let image = tako_oci::client::pull("docker.io/library/busybox:1.37", None)
        .await
        .unwrap();
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        "trap 'exit 42' TERM; echo 'still running'; while true; do sleep 1; done".into(),
    ];
    let labels = HashMap::from([("sh.tako.test".into(), "revision".into())]);
    for size in [5, 600_000] {
        let env = HashMap::from([
            ("OTHER_KEY".into(), "private\ncredential".into()),
            (
                TAKO_BOOTSTRAP_DATA_ENV.into(),
                serde_json::json!({"token":"private-token","secretNames":["OTHER_KEY"],"kv":{"cache":{"token":"x".repeat(size)}}})
                    .to_string(),
            ),
        ]);
        let service = single_service(
            &image,
            ServiceRole::Worker { command: &command },
            &ContainerOptions::default(),
            &env,
            Some(socket_dir.path()),
            None,
            0o007,
        )
        .unwrap();
        let id = detached::start(service.clone(), &env, "tako-detached-test", &labels)
            .await
            .unwrap();
        let error = detached::start(service, &env, "tako-detached-test", &labels)
            .await
            .unwrap_err();
        assert!(!error.contains("private"));
        let mut observer = detached::logs(&id).await.unwrap();
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(observer.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.as_deref(), Some("still running"));
        drop(observer);
        let items = detached::list(&labels).await.unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert!(item.running);
        assert_eq!(item.id, id);
        assert_eq!(item.token.as_deref(), Some("private-token"));
        let dir = root.join(format!("tako-task-{}", item.labels["sh.tako.detached"]));
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            dir.join("token").metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let owner = dir.join("owner");
        fs::write(&owner, "another-container").unwrap();
        assert!(
            detached::inspect(&id)
                .await
                .unwrap()
                .unwrap()
                .token
                .is_none()
        );
        fs::write(&owner, &id).unwrap();
        assert!(
            !tako_oci::client::inspect(&id)
                .await
                .unwrap()
                .to_string()
                .contains("private")
        );
        detached::terminate(&id).await.unwrap();
        assert_eq!(detached::wait(&id).await.unwrap(), 42);
        detached::remove(&id, 0).await.unwrap();
        detached::remove(&id, 0).await.unwrap();
        assert!(!dir.exists());
    }
    socket_dir.close().unwrap();
    fs::remove_dir(sockets).unwrap();
    fs::remove_dir(runtime_dir).unwrap();
}

#[tokio::test]
#[ignore = "requires a rootless Tako runtime and registry access"]
async fn release_hook_reports_the_command_exit_after_entering_the_mount_namespace() {
    use tako_oci::client;

    let image = client::pull("docker.io/library/busybox:1.37", None)
        .await
        .unwrap();
    let command = ["/bin/sh".into(), "-c".into(), "exit 42".into()];
    let service = single_service(
        &image,
        ServiceRole::Hook {
            name: "tako-test-release-hook",
            command: &command,
        },
        &ContainerOptions {
            sdk: false,
            ..Default::default()
        },
        &HashMap::new(),
        None,
        None,
        0o007,
    )
    .unwrap();
    let id = client::create(service).await.unwrap();
    client::start(&id).await.unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), client::wait(&id)).await;
    client::remove(&id).await.unwrap();
    assert_eq!(result.unwrap().unwrap(), 42);
}
