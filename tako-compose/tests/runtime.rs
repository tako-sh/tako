//! Registry-only release on the real rootless runtime. The runtime and its
//! network owner must already be running as the test user.
use std::collections::HashMap;
use std::fs;

use tako_compose::ComposeRuntime;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::{Duration, timeout};

struct Project(String);

impl Drop for Project {
    fn drop(&mut self) {
        let project = self.0.clone();
        let _ = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(tako_compose::cleanup_pending_project(&project))
        })
        .join();
    }
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and registry access"]
async fn registry_only_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let release = root.path().join("release");
    fs::create_dir(&release).unwrap();
    fs::write(
        release.join("compose.yaml"),
        r#"
services:
  quiet:
    image: docker.io/library/busybox:1.37
    user: "65534:65534"
    command: [sh, -ec, 'test -x / && test ! -w /; echo omitted; exec /bin/sleep 600']
    logging: {driver: none}
    deploy: {update_config: {monitor: 0s}}
  web:
    image: docker.io/library/busybox:1.37
    x-tako: {http: true}
    expose: ["8080"]
    command: [sh, -c, 'echo fixture-log; mkdir -p /www; echo ready > /www/index.html; exec httpd -f -p 8080 -h /www']
    stop_grace_period: 3m
    environment: [TOKEN=$TOKEN]
    secrets: [password]
    deploy: {update_config: {monitor: 0s}}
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
                root.path().join("data/app").display().to_string(),
            ),
            ("TOKEN".into(), "sensitive$literal".into()),
        ]),
    )
    .unwrap();
    let _cleanup = Project(runtime.project.clone());
    runtime.prepare(&release).await.unwrap();
    let mut initial = runtime.begin_rollout().await.unwrap();
    initial.apply().await.unwrap();
    assert_eq!(initial.containers().len(), 2);
    let first = initial
        .containers()
        .iter()
        .find(|c| c.service == "web")
        .unwrap()
        .clone();
    assert!(first.healthy());
    assert!(runtime.container_running(&first.id).await.unwrap());
    let inspected = tako_oci::client::inspect(&first.id).await.unwrap();
    assert_eq!(inspected["stop_timeout"], 180);
    assert!(!inspected.to_string().contains("sensitive"));
    let result = tako_oci::client::exec(
        &first.id,
        &["cat".into(), "/run/secrets/password".into()],
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["stdout"], "sensitive$literal");
    initial.finish().await.unwrap();
    fs::remove_file(release.join("compose.yaml")).unwrap();
    let mut adopted = runtime.begin_rollout().await.unwrap();
    adopted.restore_after_shutdown().await.unwrap();
    let web = adopted
        .containers()
        .iter()
        .find(|c| c.service == "web")
        .unwrap();
    assert_eq!(web.id, first.id);
    assert_eq!(web.port, first.port);
    assert_eq!(web.started_at, first.started_at);
    adopted.finish().await.unwrap();

    let mut logs = runtime.logs(adopted.containers()).await.unwrap();
    let mut line = String::new();
    timeout(
        Duration::from_secs(10),
        BufReader::new(logs.stdout.take().unwrap()).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(line.ends_with("fixture-log\n"));
    drop(logs);
    assert!(runtime.container_healthy(&first.id).await.unwrap());
    runtime.stop().await.unwrap();
    assert!(!runtime.container_running(&first.id).await.unwrap());
    assert!(
        runtime
            .containers()
            .await
            .unwrap()
            .iter()
            .all(|c| !c.running())
    );
    tako_compose::cleanup_pending_project(&runtime.project)
        .await
        .unwrap();
    assert!(runtime.containers().await.unwrap().is_empty());
}
