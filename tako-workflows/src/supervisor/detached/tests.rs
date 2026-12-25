use super::*;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV;

fn spec(token: &str, secret: &str) -> WorkerSpec {
    let mut spec = WorkerSpec::external("shop/prod", "v1");
    spec.external = false;
    let mut service = Service::new("example/image:1", None);
    service.program.command.push("./worker".into());
    spec.lanes = vec![WorkerLane {
        name: "default".into(),
        workers: 1,
        concurrency: spec.concurrency,
        command: Some(WorkerCommand::Container(Arc::new(service))),
    }];
    spec.workers = 1;
    spec.env.insert("SECRET".into(), secret.into());
    spec.env.insert(
        TAKO_BOOTSTRAP_DATA_ENV.into(),
        json!({
            "token": token, "secretNames": ["SECRET"],
            "databases": {"db":{"url":"unix:///run/tako/db.sock","auth_token":"db-token"}}
        })
        .to_string(),
    );
    spec
}

#[test]
fn replica_identity_tracks_generation_and_bindings_but_not_the_launch_token() {
    let directory = Path::new("/srv/tako");
    let identity = |spec: &WorkerSpec, revision| {
        Generation::new(spec, directory, Some(revision)).labels("default", 0)
    };
    let old = spec("old-token", "secret");
    let mut fresh = spec("fresh-token", "secret");
    let original = identity(&old, 1);
    assert_eq!(original, identity(&fresh, 1));
    assert_ne!(original, identity(&fresh, 2));
    assert_ne!(original, identity(&spec("old-token", "rotated"), 1));
    assert_ne!(
        original,
        Generation::new(&old, directory, Some(1)).labels("default", 1)
    );
    assert_ne!(
        original,
        Generation::new(&old, Path::new("/other"), Some(1)).labels("default", 0)
    );
    let Some(WorkerCommand::Container(service)) = &mut fresh.lanes[0].command else {
        unreachable!()
    };
    Arc::make_mut(service)
        .program
        .command
        .push("--other".into());
    assert_ne!(original, identity(&fresh, 1));
    let rendered = serde_json::to_string(&original).unwrap();
    assert!(!rendered.contains("secret") && !rendered.contains("token"));
}

#[tokio::test]
async fn adopted_worker_survives_handoff_and_only_explicit_stop_removes_its_bootstrap() {
    // Run with an isolated engine path without changing the test process's env.
    if std::env::var_os("TAKO_TEST_WORKER_OBSERVER").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "supervisor::detached::tests::adopted_worker_survives_handoff_and_only_explicit_stop_removes_its_bootstrap", "--nocapture"])
            .env("TAKO_TEST_WORKER_OBSERVER", "1")
            .env("HOME",root)
            .env("XDG_RUNTIME_DIR",root)
            .env("PATH",format!("{}:/usr/bin:/bin",root.display()))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let listener_dir = tako_oci::run_dir();
    fs::create_dir_all(&listener_dir).unwrap();
    let socket = tokio::net::UnixListener::bind(listener_dir.join("control.sock")).unwrap();
    let fixture = root.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = socket.accept().await {
            let root = fixture.clone();
            tokio::spawn(async move {
                use serde_json::Value;
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut request = vec![0; stream.read_u32().await.unwrap() as usize];
                stream.read_exact(&mut request).await.unwrap();
                let request: Value = serde_json::from_slice(&request).unwrap();
                let (method, args) = request.as_object().unwrap().iter().next().unwrap();
                let id = args
                    .as_str()
                    .or_else(|| args[0].as_str())
                    .unwrap_or_default();
                let metadata = |id: &str| -> Value {
                    serde_json::from_slice(&fs::read(root.join(id)).unwrap()).unwrap()
                };
                let result = match method.as_str() {
                    "List" => Value::Array(
                        fs::read_to_string(root.join("ids"))
                            .unwrap()
                            .lines()
                            .map(metadata)
                            .collect(),
                    ),
                    "Inspect" => metadata(id),
                    "Wait" => {
                        fs::write(root.join(format!("observing-{id}")), []).unwrap();
                        while !root.join(format!("stop-{id}")).exists() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        json!(0)
                    }
                    "Stop" | "Terminate" => {
                        fs::write(root.join(format!("stop-{id}")), []).unwrap();
                        Value::Null
                    }
                    "Remove" => {
                        fs::write(root.join(format!("removed-{id}")), []).unwrap();
                        Value::Null
                    }
                    _ => {
                        fs::write(root.join("unexpected"), method).unwrap();
                        return;
                    }
                };
                let response = serde_json::to_vec(&json!({"Ok":result})).unwrap();
                let _ = stream.write_u32(response.len() as u32).await;
                let _ = stream.write_all(&response).await;
            });
        }
    });
    let secret = "x".repeat(128 * 1024);
    let old = spec("original", &secret);
    let id = "a".repeat(64);
    let stale = "b".repeat(64);
    let foreign = "c".repeat(64);
    let gen_id = "t".repeat(24);
    let private = root.join(format!("tako-task-{gen_id}"));
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(private.join("token"), "original").unwrap();
    fs::write(private.join("owner"), &id).unwrap();
    fs::write(
        private.join("bootstrap.json"),
        &old.env[TAKO_BOOTSTRAP_DATA_ENV],
    )
    .unwrap();
    fs::write(root.join("ids"), format!("{id}\n{stale}\n{foreign}\n")).unwrap();
    for (container, revision, owner) in [
        (&id, 2, &root),
        (&stale, 1, &root),
        (&foreign, 2, &root.join("other")),
    ] {
        let mut labels = Generation::new(&old, owner, Some(revision)).labels("default", 0);
        labels.insert(
            "sh.tako.detached".into(),
            if container == &id {
                gen_id.clone()
            } else {
                "z".repeat(24)
            },
        );
        fs::write(
            root.join(container),
            json!({"id":container, "running":true, "labels":labels, "exit_code":0,"pid":123,"started_at":999}).to_string(),
        )
        .unwrap();
    }
    let observed = root.join(format!("observing-{id}"));
    let removed = root.join(format!("removed-{id}"));
    let stale_removed = root.join(format!("removed-{stale}"));
    let stop = root.join(format!("stop-{id}"));
    for handoff in [true, false] {
        let current = Arc::new(WorkerSupervisor::managed(
            spec("new-token", &secret),
            &root,
            Some(2),
        ));
        current.activate(detached::list(&scope(&root)).await.unwrap(), !handoff);
        tokio::time::timeout(Duration::from_secs(4), async {
            while !observed.exists() || (!handoff && !stale_removed.exists()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(current.remaining_children(), 1);
        if handoff {
            current.detach();
            current.shutdown(Duration::ZERO).await;
            assert_eq!(current.remaining_children(), 0);
            fs::remove_file(&observed).unwrap();
            assert!(!stop.exists() && !removed.exists() && !stale_removed.exists());
            assert_eq!(
                fs::read_to_string(private.join("bootstrap.json")).unwrap(),
                old.env[TAKO_BOOTSTRAP_DATA_ENV]
            );
        } else {
            tokio::time::timeout(
                Duration::from_secs(4),
                current.shutdown(Duration::from_secs(2)),
            )
            .await
            .unwrap();
            assert!(stop.exists() && removed.exists());
            assert!(!private.exists());
        }
    }
    // If the hosted store is offline, the supervisor is not installed yet.
    // A handoff still leaves the replica intact and an explicit drain stops it.
    let pending = "d".repeat(64);
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(&id)).unwrap()).unwrap();
    metadata["id"] = json!(pending);
    fs::write(root.join(&pending), metadata.to_string()).unwrap();
    fs::write(root.join("ids"), &pending).unwrap();
    let manager = crate::WorkflowManager::new(&root);
    let active = HashMap::from([("shop/prod".into(), "v1".into())]);
    manager.reconcile_workers(&active, true).await.unwrap();
    manager.detach_all().await;
    let pending_stop = root.join(format!("stop-{pending}"));
    assert!(!pending_stop.exists());
    manager.reconcile_workers(&active, true).await.unwrap();
    manager.begin_server_drain();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !manager.server_drain_status().is_complete() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(pending_stop.exists());
    assert!(root.join(format!("removed-{pending}")).exists());
    assert!(!root.join(format!("removed-{foreign}")).exists());
    assert!(!root.join("unexpected").exists());
}
