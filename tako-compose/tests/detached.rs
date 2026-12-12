//! Simulate a Podman installation in a separate process. The observer may
//! disappear while the claimed name, bootstrap and application stay alive.
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tako_compose::{Service, ServiceRole, detached};
use tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV;
use tako_core::container::ContainerOptions;

#[tokio::test]
async fn detached_lifecycle() {
    let Some(root) = std::env::var_os("TAKO_DETACHED_FIXTURE") else {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let executable = root.join("podman");
        fs::write(&executable, include_str!("detached.py")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "detached_lifecycle", "--nocapture"])
            .env("TAKO_DETACHED_FIXTURE", &root)
            .env("XDG_RUNTIME_DIR", &root)
            .env_remove("TAKO_PODMAN_USER_SCOPE")
            .env_remove("INVOCATION_ID")
            .env("PATH", &root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    };
    let root = std::path::PathBuf::from(root);
    let command = vec!["task".into(), "--literal".into()];
    let labels = HashMap::from([("sh.tako.test".into(), "revision".into())]);
    for (role, size) in [
        (ServiceRole::Worker { command: &command }, 5),
        (
            ServiceRole::Http {
                name: "test",
                host_port: 3001,
                container_port: 3000,
            },
            600_000,
        ),
    ] {
        let env = HashMap::from([
            ("OTHER_KEY".into(), "private\ncredential".into()),
            (
                TAKO_BOOTSTRAP_DATA_ENV.into(),
                serde_json::json!({
                    "token":"private-token", "secrets":{"key": "x".repeat(size)}
                })
                .to_string(),
            ),
        ]);
        let args = Service::single(
            "image",
            role,
            &ContainerOptions::default(),
            &env,
            Some(&root),
            None,
            0o007,
        )
        .unwrap()
        .podman_args();
        let id = detached::start(&args, &env, "test", &labels).await.unwrap();
        // A duplicate claim must never destroy the running generation.
        let error = detached::start(&args, &env, "test", &labels)
            .await
            .unwrap_err();
        assert!(!error.contains("private"));
        drop(detached::logs(&id).await.unwrap());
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
        if size > 512_000 {
            let path = dir.join("bootstrap.json");
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o444);
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                env[TAKO_BOOTSTRAP_DATA_ENV]
            );
        }
        let logs = detached::logs(&id)
            .await
            .unwrap()
            .wait_with_output()
            .await
            .unwrap();
        assert_eq!(logs.stdout, b"still running\n");
        detached::terminate(&id).await.unwrap();
        assert_eq!(detached::wait(&id).await.unwrap(), 42);
        detached::remove(&id, 0).await.unwrap();
        detached::remove(&id, 0).await.unwrap();
        assert!(!dir.exists());
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .all(|entry| entry.unwrap().file_name() == "podman")
        );
    }
}
