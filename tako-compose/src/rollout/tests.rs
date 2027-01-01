use super::*;
use crate::{docker_command, engine_output};
use roka_oci::client;
use std::collections::HashMap;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn broker_recovery_selects_only_live_ingresses_from_the_committed_plan() {
    use serde_json::json;
    let mut fixture = Fixture::new();
    let runtime = fixture.unprepared_release(
        "v1",
        "services: {web: {build: .}, worker: {image: busybox}}",
    );
    let plan = Plan::new(
        json!({"services": {
            "web": {"image":"sha256:web"}, "worker": {"image":"sha256:worker"}
        }}),
        &runtime,
    )
    .unwrap();
    let mut before = Vec::new();
    for service in &plan.services {
        before.push(
            crate::engine::parse_container(
                &json!({
                    "id": "a".repeat(64), "state": "running", "health": "healthy",
                    "labels": { "sh.tako.compose.service": service.name,
                        "sh.tako.compose.fingerprint": service.fingerprint }
                }),
                false,
            )
            .unwrap(),
        );
    }
    let mut rollout = Rollout {
        runtime,
        plan,
        before,
        selected: vec![],
        readiness: Default::default(),
    };
    assert_eq!(
        rollout
            .running_ingresses()
            .map(|c| c.service.as_str())
            .collect::<Vec<_>>(),
        ["web"]
    );
    let web = rollout
        .before
        .iter_mut()
        .find(|c| c.service == "web")
        .unwrap();
    web.health = "unhealthy".into();
    assert_eq!(rollout.running_ingresses().count(), 0);
    let web = rollout
        .before
        .iter_mut()
        .find(|c| c.service == "web")
        .unwrap();
    web.health = "healthy".into();
    web.fingerprint = "superseded".into();
    assert_eq!(rollout.running_ingresses().count(), 0);
}

#[test]
fn clearing_compose_command_never_restores_image_cmd() {
    use serde_json::json;
    let image = json!({"Config": {"Entrypoint":["/app", "--prod"], "Cmd":["migrate"]}});
    for command in [json!([]), json!(""), Value::Null, json!(["serve"])] {
        let mut model = crate::production::normalize(
            json!({"services":{"web":{"image":"example/app","command":command}}}),
            &HashMap::new(),
        )
        .unwrap();
        let web = &mut model["services"]["web"];
        resolve_empty_command(web, &image).unwrap();
        if command == json!([]) || command == "" {
            assert_eq!(web["entrypoint"], image["Config"]["Entrypoint"]);
            assert_eq!(web["command"], json!([]));
        } else {
            assert!(web["entrypoint"].is_null());
            assert_eq!(web["command"], command);
        }
    }
    let mut explicit = json!({"entrypoint":["run"], "command":[]});
    resolve_empty_command(&mut explicit, &image).unwrap();
    assert_eq!(explicit["entrypoint"], json!(["run"]));
    assert!(resolve_empty_command(&mut json!({"command":[]}), &json!({})).is_err());
    assert!(resolve_empty_command(&mut json!({"entrypoint":[]}), &image).is_err());
}

struct Fixture {
    dir: tempfile::TempDir,
    env: HashMap<String, String>,
    runtimes: Vec<ComposeRuntime>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let env = HashMap::from([
            (
                crate::TAKO_APP_DATA_DIR_ENV.into(),
                dir.path().join("data/app").display().to_string(),
            ),
            ("FIXTURE_TOKEN".into(), "fixture-only".into()),
            ("LITERAL".into(), "literal$VALUE/${UNKNOWN}/$$".into()),
        ]);
        Self {
            dir,
            env,
            runtimes: Vec::new(),
        }
    }

    async fn release(&mut self, version: &str, yaml: &str) -> ComposeRuntime {
        let runtime = self.unprepared_release(version, yaml);
        prepare_fixture(&runtime).await.unwrap();
        runtime
    }

    fn unprepared_release(&mut self, version: &str, yaml: &str) -> ComposeRuntime {
        let dir = self.dir.path().join(version).join("app");
        std::fs::create_dir_all(&dir).unwrap();
        // Fixtures use both YAML and JSON (valid Compose YAML). Tag the web
        // app in either representation so every rollout exercises app readiness.
        let mut model: Value = serde_yaml_ng::from_str(yaml).unwrap();
        model["services"]["web"]["expose"] = serde_json::json!(["8080"]);
        model["services"]["web"]["x-tako"] = serde_json::json!({
            "envs": {"production": {"route": "web.localhost"}}
        });
        std::fs::write(
            dir.join("compose.yaml"),
            serde_json::to_vec(&model).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("Dockerfile"), format!("FROM docker.io/library/busybox:1.37\nRUN mkdir -p /www && echo {version} > /www/index.html\nCMD [\"sh\",\"-c\",\"echo web-ready; exec httpd -f -p 8080 -h /www\"]\n")).unwrap();
        let config = crate::load_config(&dir, "compose.yaml").unwrap();
        let runtime = ComposeRuntime::new(dir, config, self.env.clone()).unwrap();
        self.runtimes.push(runtime.clone());
        runtime
    }
}

async fn package_and_prepare_fixture(
    runtime: &ComposeRuntime,
    project_dir: &Path,
) -> Result<(), String> {
    let release_root = runtime.directory.parent().unwrap();
    let platform = if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let vars = runtime.env.clone().into_iter().collect();
    crate::package_compose_images(
        project_dir,
        project_dir,
        &runtime.config,
        platform,
        &vars,
        release_root,
    )
    .await?;
    std::fs::remove_file(runtime.directory.join("Dockerfile"))
        .map_err(|error| error.to_string())?;
    if release_root.join("images").is_dir() {
        let fixture = release_root.parent().unwrap();
        let staging = tempfile::tempdir_in(fixture).map_err(|e| e.to_string())?;
        std::fs::rename(release_root.join("images"), staging.path().join("images"))
            .map_err(|e| e.to_string())?;
        let archive = runtime.retained_archive.as_deref().unwrap_or(release_root);
        std::fs::create_dir_all(archive).map_err(|e| e.to_string())?;
        crate::image_bundle::retained::publish(
            staging.path(),
            archive,
            &crate::image_bundle::retained::test_store(archive).await?,
            "local",
        )
        .await?;
    }
    runtime
        .clone()
        .with_image_store(crate::image_bundle::retained::test_store)
        .prepare(release_root)
        .await
}

async fn prepare_fixture(runtime: &ComposeRuntime) -> Result<(), String> {
    let project = tempfile::tempdir().map_err(|error| error.to_string())?;
    for file in ["compose.yaml", "Dockerfile"] {
        std::fs::copy(runtime.directory.join(file), project.path().join(file))
            .map_err(|error| error.to_string())?;
    }
    package_and_prepare_fixture(runtime, project.path()).await
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtimes.first() {
            let project = runtime.project.clone();
            // Drop runs inside the test executor, including on panic. A separate
            // thread can drive the bounded runtime requests without nesting it.
            let _ = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(crate::cleanup_pending_project(&project))
            })
            .join();
        }
    }
}

fn service<'a>(containers: &'a [ServiceContainer], name: &str) -> &'a ServiceContainer {
    containers.iter().find(|c| c.service == name).unwrap()
}

async fn exec(container: &ServiceContainer, args: &[&str]) -> String {
    let argv = args.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
    let result = client::exec(&container.id, &argv, Vec::new())
        .await
        .unwrap();
    assert_eq!(
        result["exit_code"], 0,
        "exec {args:?} in {}: {}",
        container.service, result["stderr"]
    );
    result["stdout"].as_str().unwrap().to_owned()
}

async fn http(container: &ServiceContainer) -> String {
    // A rollout with monitor: 0s can finish before httpd binds. Perform the
    // same HTTP readiness check as the proxy before asserting the response.
    let port = container.port.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !crate::engine::http_ready(port).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture did not start serving HTTP");
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    socket
        .write_all(b"GET / HTTP/1.0\r\nHost: fixture\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.0 200") || response.starts_with("HTTP/1.1 200"),
        "{response}"
    );
    response
}

#[tokio::test]
async fn compose_model_preserves_large_environment_values() {
    let mut fixture = Fixture::new();
    let value = "x".repeat(96 * 1024);
    let model = serde_json::json!({"services": {"web": {
        "image": "docker.io/library/busybox:1.37",
        "environment": {"LARGE_VALUE": value}
    }}});
    let runtime = fixture.unprepared_release("large", &model.to_string());
    std::fs::write(
        runtime.directory.join(".env"),
        "COMPOSE_FILE=/opt/tako/secret.key\nCOMPOSE_ENV_FILES=/opt/tako/secret.key\n",
    )
    .unwrap();
    let (snapshot, _guard) = runtime.snapshot().unwrap();
    let resolved = snapshot.model().await.unwrap();
    assert_eq!(
        resolved["services"]["web"]["environment"]["LARGE_VALUE"],
        value
    );
}

#[tokio::test]
async fn production_rejects_file_assets_outside_the_image() {
    let mut fixture = Fixture::new();
    let runtime = fixture.unprepared_release(
        "bind",
        "services: {web: {image: busybox, volumes: ['./input:/input:ro']}}",
    );
    assert!(runtime.snapshot().err().unwrap().contains("bind mounts"));
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn rollout_uses_private_prepared_inputs_after_release_tampering() {
    let mut fixture = Fixture::new();
    let mut model: Value = serde_yaml_ng::from_str(SMALL_STACK).unwrap();
    model["secrets"] = serde_json::json!({"token": {"environment": "FIXTURE_TOKEN"}});
    model["configs"] = serde_json::json!({"token_config": {"environment": "FIXTURE_TOKEN"}});
    model["services"]["web"]["secrets"] = serde_json::json!(["token"]);
    model["services"]["web"]["configs"] =
        serde_json::json!([{"source":"token_config", "target":"/token-config"}]);
    let yaml = model.to_string();
    let runtime = fixture.release("immutable", &yaml).await;
    std::fs::write(
        runtime.directory.join("compose.yaml"),
        "services:\n  web:\n    image: busybox\n    privileged: true\n    pid: host\n",
    )
    .unwrap();
    std::fs::write(
        runtime.directory.join(".tako-compose-images.json"),
        "{\"web\":\"unprepared-image\"}",
    )
    .unwrap();
    std::fs::write(runtime.directory.join("Dockerfile"), "FROM scratch\n").unwrap();
    let mut rollout = runtime.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    assert!(
        http(rollout.ingress().unwrap())
            .await
            .ends_with("immutable\n")
    );
    assert!(
        rollout
            .containers()
            .iter()
            .any(|container| container.service == "redis")
    );
    // Restricted services cannot gain privileges across exec.
    let status = exec(rollout.ingress().unwrap(), &["cat", "/proc/1/status"]).await;
    assert!(
        status
            .lines()
            .any(|line| line.starts_with("NoNewPrivs:") && line.ends_with('1'))
    );
    let redis_id = service(rollout.containers(), "redis").id.clone();
    let web_id = rollout.ingress().unwrap().id.clone();
    assert_eq!(
        exec(
            rollout.ingress().unwrap(),
            &["cat", "/run/secrets/token", "/token-config"]
        )
        .await,
        "fixture-onlyfixture-only"
    );
    rollout.finish().await.unwrap();

    // Secret changes still interpolate the captured source, without rebuilding
    // images or rereading app-writable files.
    let mut changed = runtime.clone();
    changed
        .env
        .insert("FIXTURE_TOKEN".into(), "rotated-fixture-only".into());
    let mut rotated = changed.begin_rollout().await.unwrap();
    rotated.apply().await.unwrap();
    assert_ne!(rotated.ingress().unwrap().id, web_id);
    assert_eq!(
        exec(
            rotated.ingress().unwrap(),
            &["cat", "/run/secrets/token", "/token-config"]
        )
        .await,
        "rotated-fixture-onlyrotated-fixture-only"
    );
    assert_eq!(service(rotated.containers(), "redis").id, redis_id);
    rotated.finish().await.unwrap();
    fn assert_private_files(path: &std::path::Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_private_files(&path);
            } else {
                let bytes = std::fs::read(path).unwrap();
                assert!(
                    !bytes
                        .windows(b"rotated-fixture-only".len())
                        .any(|v| v == b"rotated-fixture-only")
                );
            }
        }
    }
    assert_private_files(&runtime.preparation_root().unwrap());
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn rollback_restarts_renamed_dependencies_before_waiting_for_consumers() {
    let mut fixture = Fixture::new();
    let model = serde_json::json!({
        "services": {
            "z-redis": {
                "image": "docker.io/library/redis:7-alpine",
                "volumes": ["state:/data"],
                "command": ["sh", "-c", "sleep 2; exec redis-server"],
                "healthcheck": {"test": ["CMD", "redis-cli", "ping"], "interval":"1s", "timeout":"1s", "retries":3},
                "deploy": {"update_config": {"monitor":"0s"}}
            },
            "web": {
                "image": "docker.io/library/redis:7-alpine", "tmpfs": ["/data"],
                "command": ["sh", "-c", "redis-cli -h z-redis ping || exit 1; while true; do sleep 1; done"],
                "depends_on": {"z-redis": {"condition":"service_healthy"}},
                "healthcheck": {"test": ["CMD", "redis-cli", "-h", "z-redis", "ping"], "interval":"1s", "timeout":"1s", "retries":3},
                "deploy": {"update_config": {"order":"stop-first", "monitor":"0s"}}
            }
        },
        "volumes": {"state": {}}
    });
    let runtime = fixture.release("before-rename", &model.to_string()).await;
    let mut before = runtime.begin_rollout().await.unwrap();
    before.apply().await.unwrap();
    before.finish().await.unwrap();
    let web = before.ingress().unwrap().clone();
    let redis = service(before.containers(), "z-redis").clone();
    exec(&redis, &["redis-cli", "SET", "marker", "preserved"]).await;

    let mut next = model;
    next["services"]["cache"] = next["services"]
        .as_object_mut()
        .unwrap()
        .remove("z-redis")
        .unwrap();
    next["services"]["web"]["depends_on"] =
        serde_json::json!({"cache": {"condition":"service_healthy"}});
    next["services"]["web"]["command"] = serde_json::json!(["sh", "-c", "exit 1"]);
    next["services"]["web"]["deploy"]["update_config"]["monitor"] = "1s".into();
    let changed = fixture.release("after-rename", &next.to_string()).await;
    let mut pending = changed.begin_rollout().await.unwrap();
    assert!(pending.apply().await.is_err());
    assert!(
        !inspect_container(&redis.id, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    assert!(
        !inspect_container(&web.id, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    tokio::time::timeout(Duration::from_secs(30), pending.rollback())
        .await
        .unwrap()
        .unwrap();
    assert!(
        inspect_container(&web.id, false)
            .await
            .unwrap()
            .unwrap()
            .healthy()
    );
    assert_eq!(
        exec(&web, &["redis-cli", "-h", "z-redis", "GET", "marker"])
            .await
            .trim(),
        "preserved"
    );
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn rollback_preserves_started_and_completed_dependency_conditions() {
    let mut fixture = Fixture::new();
    let model = serde_json::json!({
        "services": {
            "z-parent": {
                "image": "docker.io/library/busybox:1.37",
                "volumes": ["state:/state"],
                "command": ["sh", "-c", "rm -f /state/ready; while true; do sleep 1; done"],
                "healthcheck": {"test": ["CMD", "test", "-f", "/state/ready"], "interval":"1s", "timeout":"1s", "retries":10},
                "deploy": {"update_config": {"monitor":"0s"}}
            },
            "job": {
                "image": "docker.io/library/busybox:1.37",
                "volumes": ["state:/state"],
                "command": ["sh", "-c", "echo migration >> /state/migrations"],
                "depends_on": {"z-parent": {"condition":"service_started"}},
                "deploy": {"update_config": {"monitor":"0s"}}
            },
            "web": {
                "image": "docker.io/library/busybox:1.37",
                "volumes": ["state:/state"],
                "command": ["sh", "-c", "while true; do touch /state/ready; sleep 1; done"],
                "depends_on": {
                    "z-parent": {"condition":"service_started"},
                    "job": {"condition":"service_completed_successfully"}
                },
                "deploy": {"update_config": {"monitor":"0s"}}
            }
        },
        "volumes": {"state": {}}
    });
    let runtime = fixture
        .release("dependency-conditions", &model.to_string())
        .await;
    let mut before = runtime.begin_rollout().await.unwrap();
    before.apply().await.unwrap();
    before.finish().await.unwrap();
    let parent = service(before.containers(), "z-parent");
    let job = service(before.containers(), "job");
    let web = before.ingress().unwrap();

    let mut next = model;
    next["services"]["z-parent"]["environment"] = serde_json::json!({"REVISION":"two"});
    next["services"]["web"]["command"] = serde_json::json!(["sh", "-c", "exit 1"]);
    next["services"]["web"]["deploy"]["update_config"]["monitor"] = "1s".into();
    let changed = fixture
        .release("failed-conditions", &next.to_string())
        .await;
    let mut pending = changed.begin_rollout().await.unwrap();
    assert!(pending.apply().await.is_err());
    tokio::time::timeout(Duration::from_secs(30), pending.rollback())
        .await
        .unwrap()
        .unwrap();
    assert!(
        inspect_container(&parent.id, false)
            .await
            .unwrap()
            .unwrap()
            .healthy()
    );
    assert!(
        inspect_container(&web.id, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    let restored_job = inspect_container(&job.id, false).await.unwrap().unwrap();
    assert!(restored_job.completed());
    assert_eq!(restored_job.started_at, job.started_at);
    assert_eq!(
        exec(web, &["cat", "/state/migrations"]).await,
        "migration\n"
    );
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn build_inputs_remain_with_the_image_builder() {
    let mut fixture = Fixture::new();
    let runtime = fixture.unprepared_release(
        "build-inputs",
        r#"
services:
  web:
    build:
      context: .
      additional_contexts:
        extra: ./extra
      secrets: [build_token]
secrets:
  build_token:
    file: ./build-token
"#,
    );
    let project = tempfile::tempdir().unwrap();
    let source = project.path();
    std::fs::copy(
        runtime.directory.join("compose.yaml"),
        source.join("compose.yaml"),
    )
    .unwrap();
    std::fs::create_dir(source.join("extra")).unwrap();
    std::fs::write(source.join("extra/marker"), "safe-context\n").unwrap();
    std::fs::write(source.join("build-token"), "safe-build-token").unwrap();
    std::fs::write(source.join("Dockerfile"), "FROM docker.io/library/busybox:1.37\nCOPY --from=extra marker /www/index.html\nRUN --mount=type=secret,id=build_token test \"$(cat /run/secrets/build_token)\" = safe-build-token\nCMD [\"httpd\",\"-f\",\"-p\",\"8080\",\"-h\",\"/www\"]\n").unwrap();
    package_and_prepare_fixture(&runtime, source).await.unwrap();
    for input in ["Dockerfile", "extra", "build-token"] {
        assert!(
            !runtime.directory.join(input).exists(),
            "{input} reached the release"
        );
    }
    std::fs::write(source.join("extra/marker"), "changed-after-build\n").unwrap();
    let mut rollout = runtime.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    assert!(
        http(rollout.ingress().unwrap())
            .await
            .ends_with("safe-context\n")
    );
    rollout.finish().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn production_rollouts_preserve_dependencies_and_recover_interrupted_generations() {
    let mut fixture = Fixture::new();
    let yaml = include_str!("../../../e2e/fixtures/compose/web-worker/compose.yaml").replace(
        "    build: .\n    environment:",
        "    build: .\n    restart: unless-stopped\n    environment:\n      LITERAL: ${LITERAL}",
    );
    let v1 = fixture.release("v1", &yaml).await;
    let mut first = v1.begin_rollout().await.unwrap();
    first.apply().await.unwrap();
    first.finish().await.unwrap();
    let initial = first.containers().to_vec();
    // An already passing runtime health check must not bypass an explicitly
    // requested observation window (dependency readiness uses a zero window).
    let monitoring_started = Instant::now();
    wait_ready(service(&initial, "web"), None, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(monitoring_started.elapsed() >= Duration::from_secs(1));
    assert!(http(service(&initial, "web")).await.ends_with("v1\n"));
    assert_eq!(
        exec(service(&initial, "web"), &["printenv", "LITERAL"])
            .await
            .trim(),
        "literal$VALUE/${UNKNOWN}/$$"
    );
    // Resolve the service name through the app's resolver and check the
    // actual peer. BusyBox nslookup also queries unrelated host search domains
    // and can exit nonzero despite a successful answer from Aardvark.
    let reply = exec(
        service(&initial, "web"),
        &["sh", "-c", r"printf 'PING\r\nQUIT\r\n' | nc redis 6379"],
    )
    .await;
    assert_eq!(reply.lines().next(), Some("+PONG"), "{reply}");
    let web = client::inspect(&service(&initial, "web").id).await.unwrap();
    assert_eq!(web["restart"], "unless-stopped");
    exec(
        service(&initial, "redis"),
        &["redis-cli", "SET", "marker", "retained"],
    )
    .await;

    // Log clients are observers, not the owners of any container.
    let mut logs = v1.logs(first.containers()).await.unwrap();
    let mut stdout = logs.stdout.take().unwrap();
    let mut buffer = vec![0; 4096];
    let n = tokio::time::timeout(Duration::from_secs(10), stdout.read(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0);
    drop(logs);
    let mut adopted = v1.begin_rollout().await.unwrap();
    assert!(adopted.changes().is_empty());
    adopted.apply().await.unwrap();
    adopted.finish().await.unwrap();
    assert_eq!(adopted.ingress().unwrap().id, service(&initial, "web").id);
    assert_eq!(
        adopted.ingress().unwrap().port,
        service(&initial, "web").port
    );

    let v2 = fixture.release("v2", &yaml).await;
    let mut pending = v2.begin_rollout().await.unwrap();
    assert_eq!(
        pending.changes(),
        vec![("web".into(), UpdateOrder::StartFirst)]
    );
    pending.apply().await.unwrap();
    let candidate_id = pending.ingress().unwrap().id.clone();
    assert!(http(pending.ingress().unwrap()).await.ends_with("v2\n"));
    assert!(http(service(&initial, "web")).await.ends_with("v1\n"));
    for name in ["redis", "worker"] {
        assert_eq!(
            service(pending.containers(), name).id,
            service(&initial, name).id
        );
    }
    // Termination before commit: the committed v1 reconciler adopts its own
    // healthy generation and removes only the abandoned candidate.
    drop(pending);
    let mut recovered = v1.begin_rollout().await.unwrap();
    recovered.apply().await.unwrap();
    recovered.finish().await.unwrap();
    assert_eq!(recovered.ingress().unwrap().id, service(&initial, "web").id);
    assert!(
        inspect_container(&candidate_id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        exec(
            service(recovered.containers(), "redis"),
            &["redis-cli", "GET", "marker"]
        )
        .await
        .trim(),
        "retained"
    );

    // Termination after commit: reconciling v2 adopts its already-running web
    // container rather than recreating it, then removes v1.
    let mut committed = v2.begin_rollout().await.unwrap();
    committed.apply().await.unwrap();
    let committed_id = committed.ingress().unwrap().id.clone();
    drop(committed);
    let mut restarted = v2.begin_rollout().await.unwrap();
    restarted.apply().await.unwrap();
    restarted.finish().await.unwrap();
    assert_eq!(restarted.ingress().unwrap().id, committed_id);
    assert!(
        inspect_container(&service(&initial, "web").id, false)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        service(restarted.containers(), "redis").id,
        service(&initial, "redis").id
    );

    let bad = fixture
        .release(
            "bad",
            &yaml.replace(
                "wget -Y off -q -O /dev/null http://127.0.0.1:8080/",
                "exit 1",
            ),
        )
        .await;
    let mut failed = bad.begin_rollout().await.unwrap();
    assert!(failed.apply().await.is_err());
    assert!(http(restarted.ingress().unwrap()).await.ends_with("v2\n"));
    failed.rollback().await.unwrap();
    assert_eq!(v2.containers().await.unwrap().len(), 3);

    // A failed Redis change uses stop-first, then restores the exact previous
    // container and its named volume. The HTTP container remains untouched.
    let bad_data = fixture
        .release(
            "bad-data",
            &yaml.replace(
                "[redis-server, --appendonly, \"yes\"]",
                "[sh, -c, \"exit 42\"]",
            ),
        )
        .await;
    let mut failed = bad_data.begin_rollout().await.unwrap();
    assert!(failed.apply().await.is_err());
    failed.rollback().await.unwrap();
    assert_eq!(
        exec(service(&initial, "redis"), &["redis-cli", "GET", "marker"])
            .await
            .trim(),
        "retained"
    );
    assert!(http(restarted.ingress().unwrap()).await.ends_with("v2\n"));
    v2.stop_container(&committed_id).await.unwrap();
    assert!(
        inspect_container(&service(&initial, "redis").id, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    v2.stop().await.unwrap();
    assert!(v2.containers().await.unwrap().iter().all(|c| !c.running()));
}

const SMALL_STACK: &str = r#"
services:
  web:
    build: .
    depends_on:
      redis:
        condition: service_healthy
    healthcheck:
      test: [CMD-SHELL, "wget -Y off -q -O /dev/null http://127.0.0.1:8080/"]
      interval: 1s
      retries: 2
  redis:
    image: docker.io/library/redis:7-alpine
    command: [redis-server, --appendonly, "yes"]
    volumes: [redis-data:/data]
    healthcheck:
      test: [CMD, redis-cli, ping]
      interval: 1s
      retries: 10
volumes:
  redis-data:
  web-data:
"#;

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn image_volumes_require_an_exact_explicit_mount() {
    async fn prepare(fixture: &mut Fixture, version: &str, yaml: &str) -> ComposeRuntime {
        let runtime = fixture.unprepared_release(version, yaml);
        let path = runtime.directory.join("Dockerfile");
        let dockerfile = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{dockerfile}\nVOLUME [\"/state/data\"]\n")).unwrap();
        prepare_fixture(&runtime).await.unwrap();
        runtime
    }
    let mut fixture = Fixture::new();
    let parent_volume = SMALL_STACK.replace(
        "    build: .",
        "    build: .\n    volumes: [web-data:/state]",
    );
    let parent_tmpfs = SMALL_STACK.replace("    build: .", "    build: .\n    tmpfs: [/state]");
    for (version, yaml) in [
        ("parent-volume", &parent_volume),
        ("parent-tmpfs", &parent_tmpfs),
    ] {
        let runtime = prepare(&mut fixture, version, yaml).await;
        let error = runtime
            .begin_rollout()
            .await
            .err()
            .expect("a parent mount must not hide an implicit anonymous image volume");
        assert!(error.contains("image volume '/state/data'"), "{error}");
        assert!(runtime.containers().await.unwrap().is_empty());
    }

    let exact_volume = parent_volume.replace("web-data:/state", "web-data:/state/data");
    let runtime = prepare(&mut fixture, "exact-volume", &exact_volume).await;
    let mut rollout = runtime.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    assert_eq!(
        rollout.ingress().unwrap().writable_volumes,
        BTreeSet::from([format!("{}_web-data", runtime.project)]),
    );
    assert!(
        http(rollout.ingress().unwrap())
            .await
            .ends_with("exact-volume\n")
    );
    rollout.finish().await.unwrap();

    let exact_tmpfs = parent_tmpfs.replace("tmpfs: [/state]", "tmpfs: [/state/data]");
    let runtime = prepare(&mut fixture, "exact-tmpfs", &exact_tmpfs).await;
    runtime.begin_rollout().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn readiness_rejects_restarts_between_healthy_observations() {
    let mut fixture = Fixture::new();
    let runtime = fixture.release("restart-monitor", SMALL_STACK).await;
    let mut rollout = runtime.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    let before = rollout.ingress().unwrap().clone();
    assert!(before.healthy());
    runtime.stop_container(&before.id).await.unwrap();
    runtime.start_container(&before.id).await.unwrap();
    let after = inspect_container(&before.id, false).await.unwrap().unwrap();
    let after = wait_ready(&after, None, Duration::ZERO).await.unwrap();
    assert!(after.healthy());
    assert!(before.started_at != after.started_at || before.restart_count != after.restart_count);
    // Both observations are healthy and the ID is unchanged, but the process
    // did not remain stable. A state-only polling loop would accept this.
    let error = wait_ready(&before, None, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(error.contains("restarted"), "{error}");
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn rebuilt_image_ids_with_identical_runtime_content_keep_running_containers() {
    let mut fixture = Fixture::new();
    let runtime = fixture.unprepared_release(
        "image-identity",
        r#"
services:
  web:
    image: docker.io/library/busybox:1.37
    command: [sh, -c, 'mkdir -p /www; echo stable > /www/index.html; exec httpd -f -p 8080 -h /www']
    deploy:
      update_config:
        monitor: 0s
"#,
    );
    let archive = fixture.dir.path().join("rootfs.tar");
    let mut create = docker_command();
    create.args(["create", "docker.io/library/busybox:1.37", "sh"]);
    let source = String::from_utf8(
        engine_output(create, Duration::from_secs(30))
            .await
            .unwrap(),
    )
    .unwrap();
    let mut export = docker_command();
    export
        .args(["export", "--output"])
        .arg(&archive)
        .arg(source.trim());
    engine_output(export, Duration::from_secs(30))
        .await
        .unwrap();
    let mut remove = docker_command();
    remove.args(["rm", source.trim()]);
    engine_output(remove, Duration::from_secs(30))
        .await
        .unwrap();
    let mut previous = None;
    for attempt in 0..2 {
        // Generate two client-side images differing only in OCI history.
        let mut import = docker_command();
        import
            .args(["image", "import", "--message"])
            .arg(format!("{} {attempt}", runtime.project))
            .args(["--change", r#"CMD ["sh"]"#])
            .arg(&archive);
        let docker_id = String::from_utf8(
            engine_output(import, Duration::from_secs(30))
                .await
                .unwrap(),
        )
        .unwrap();
        let docker_id = docker_id.trim();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        let staging = tempfile::tempdir().unwrap();
        let result =
            crate::image_bundle::export_image_by_id(docker_id, platform, staging.path()).await;
        let mut remove = docker_command();
        remove.args(["image", "rm", docker_id]);
        engine_output(remove, Duration::from_secs(30))
            .await
            .unwrap();
        let expected = result.unwrap();
        let archive = staging
            .path()
            .join("images")
            .join(format!("{}.tar", expected.trim_start_matches("sha256:")));
        let id = client::import_archive(&archive, &expected).await.unwrap();
        let id = id.trim_start_matches("sha256:");
        let metadata = client::inspect_image(id).await.unwrap();
        let identity = crate::image_fingerprint(&metadata).unwrap();
        let tag = runtime.prepared_alias("web", &identity);
        client::image_tag(id, &tag).await.unwrap();
        // An equivalent rebuild can retain the first immutable content pin.
        let pinned_id = client::inspect_image(&tag).await.unwrap()["Id"].clone();
        let (_, snapshot) = runtime.snapshot().unwrap();
        runtime
            .commit_preparation(snapshot, BTreeMap::from([("web".into(), tag)]))
            .unwrap();
        let mut rollout = runtime.begin_rollout().await.unwrap();
        assert_eq!(rollout.plan.model["services"]["web"]["image"], pinned_id);
        if let Some((old_id, old_identity, _)) = &previous {
            assert_ne!(old_id, id);
            assert_eq!(old_identity, &identity);
            assert!(rollout.changes().is_empty());
        }
        rollout.apply().await.unwrap();
        let container = rollout.ingress().unwrap();
        assert!(http(container).await.ends_with("stable\n"));
        if attempt == 1 {
            assert_eq!(container.id, previous.as_ref().unwrap().2);
        }
        previous = Some((id.to_string(), identity, container.id.clone()));
        rollout.finish().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn pruned_bundled_image_recovers_from_the_retained_release_on_prepare_and_start() {
    let mut fixture = Fixture::new();
    let archive = fixture.dir.path().join("retained");
    let runtime = fixture
        .unprepared_release("pruned", "services: {web: {build: .}}")
        .with_image_store(crate::image_bundle::retained::test_store)
        .with_retained_archive(archive.clone());
    let release = runtime.directory.parent().unwrap();
    std::fs::write(
        runtime.directory.join("Dockerfile"),
        "FROM scratch\nCOPY Dockerfile /release-marker\nLABEL recovery=first\nEXPOSE 8080\nCMD [\"/app\"]\n",
    )
    .unwrap();
    prepare_fixture(&runtime).await.unwrap();
    let (_, pins) = runtime.prepared().unwrap();
    let alias = &pins["web"];
    let first = crate::inspect_prepared_image(alias, None).await.unwrap();
    let first_fingerprint = crate::image_fingerprint(&first).unwrap();
    assert!(!release.join("images").exists());
    // Simulate a host cutover with only the old runtime's private preparation.
    // The working copy may have disappeared during release compaction.
    let root = runtime.preparation_root().unwrap();
    let previous = root.join(crate::prepared::PREVIOUS_RECORD);
    std::fs::rename(root.join(crate::prepared::OCI_RECORD), &previous).unwrap();
    let record = std::fs::read(&previous).unwrap();
    std::fs::remove_file(runtime.directory.join("compose.yaml")).unwrap();
    client::remove_image(first["Id"].as_str().unwrap())
        .await
        .unwrap();
    runtime.begin_rollout().await.unwrap();
    assert_eq!(std::fs::read(&previous).unwrap(), record);
    assert_eq!(runtime.prepared().unwrap().1, pins);
    for start in [false, true] {
        let image = crate::inspect_prepared_image(alias, None).await.unwrap();
        client::remove_image(image["Id"].as_str().unwrap())
            .await
            .unwrap();
        assert!(crate::inspect_prepared_image(alias, None).await.is_err());
        if start {
            runtime.begin_rollout().await.unwrap();
        } else {
            runtime.prepare(release).await.unwrap();
        }
        let restored = crate::inspect_prepared_image(alias, None).await.unwrap();
        assert_eq!(
            crate::image_fingerprint(&restored).unwrap(),
            first_fingerprint
        );
    }
    // A healthy alias requires no archive access.
    std::fs::remove_dir_all(&archive).unwrap();
    runtime.prepare(release).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn concurrent_preparations_pin_their_own_images() {
    let mut fixture = Fixture::new();
    let shared_tag = format!(
        "tako-compose-test/shared:{}",
        crate::digest(&fixture.dir.path().display().to_string())
    );
    let yaml = SMALL_STACK.replace(
        "    build: .",
        &format!("    build: .\n    image: {shared_tag}"),
    );
    let left = fixture.unprepared_release("parallel-left", &yaml);
    let right = fixture.unprepared_release("parallel-right", &yaml);
    tokio::try_join!(prepare_fixture(&left), prepare_fixture(&right)).unwrap();
    let mut first = left.begin_rollout().await.unwrap();
    first.apply().await.unwrap();
    assert!(
        http(first.ingress().unwrap())
            .await
            .ends_with("parallel-left\n")
    );
    let mut second = right.begin_rollout().await.unwrap();
    second.apply().await.unwrap();
    assert!(
        http(second.ingress().unwrap())
            .await
            .ends_with("parallel-right\n")
    );
    assert!(
        http(first.ingress().unwrap())
            .await
            .ends_with("parallel-left\n")
    );
    // Repeating preparation cannot replace the approved source or images,
    // even when the original release directory has changed in the meantime.
    std::fs::write(
        right.directory.join("Dockerfile"),
        "FROM docker.io/library/busybox:1.37\nCMD [\"false\"]\n",
    )
    .unwrap();
    right
        .prepare(right.directory.parent().unwrap())
        .await
        .unwrap();
    let restarted = ComposeRuntime::new(
        right.directory.clone(),
        right.config.clone(),
        right.env.clone(),
    )
    .unwrap();
    let mut repeated = restarted.begin_rollout().await.unwrap();
    assert!(repeated.changes().is_empty());
    repeated.apply().await.unwrap();
    assert_eq!(repeated.ingress().unwrap().id, second.ingress().unwrap().id);
    assert!(
        http(repeated.ingress().unwrap())
            .await
            .ends_with("parallel-right\n")
    );
    second.finish().await.unwrap();
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn stateful_ingress_recovers_without_overlapping_volume_writers() {
    let mut fixture = Fixture::new();
    let yaml = SMALL_STACK.replace(
        "    build: .",
        "    build: .\n    volumes: [web-data:/state]",
    );
    let v1 = fixture.release("stateful-v1", &yaml).await;
    let mut first = v1.begin_rollout().await.unwrap();
    assert!(
        first
            .changes()
            .contains(&("web".into(), UpdateOrder::StopFirst))
    );
    first.apply().await.unwrap();
    first.finish().await.unwrap();
    let old = first.ingress().unwrap().clone();
    exec(&old, &["sh", "-c", "echo retained > /state/marker"]).await;
    let v2 = fixture.release("stateful-v2", &yaml).await;
    let mut pending = v2.begin_rollout().await.unwrap();
    pending.apply().await.unwrap();
    assert!(
        !inspect_container(&old.id, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    assert_eq!(
        exec(pending.ingress().unwrap(), &["cat", "/state/marker"])
            .await
            .trim(),
        "retained"
    );
    let candidate = pending.ingress().unwrap().id.clone();
    drop(pending);
    let mut recovered = v1.begin_rollout().await.unwrap();
    recovered.apply().await.unwrap();
    // Restarting the committed writer stops the abandoned writer first, even
    // when recovery has no in-memory handle for the interrupted deployment.
    assert!(
        !inspect_container(&candidate, false)
            .await
            .unwrap()
            .unwrap()
            .running()
    );
    assert_eq!(recovered.ingress().unwrap().id, old.id);
    assert!(
        http(recovered.ingress().unwrap())
            .await
            .ends_with("stateful-v1\n")
    );
    recovered.finish().await.unwrap();
    assert_eq!(
        exec(recovered.ingress().unwrap(), &["cat", "/state/marker"])
            .await
            .trim(),
        "retained"
    );
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn worker_replicas_and_completed_jobs_keep_their_independent_lifecycles() {
    let mut fixture = Fixture::new();
    let job = r#"  migrate:
    image: docker.io/library/redis:7-alpine
    tmpfs: [/data]
    command: [redis-cli, -h, redis, INCR, migrations]
    restart: "no"
    depends_on:
      redis:
        condition: service_healthy
  worker:
    image: docker.io/library/redis:7-alpine
    tmpfs: [/data]
    command: [sh, -c, "while true; do sleep 1; done"]
    environment:
      WORKER_VERSION: one
    deploy:
      replicas: 2
      update_config:
        order: start-first
        monitor: 0s
"#;
    let yaml = SMALL_STACK
        .replacen(
            "    depends_on:",
            "    depends_on:\n      migrate:\n        condition: service_completed_successfully",
            1,
        )
        .replace("\nvolumes:\n", &format!("\n{job}volumes:\n"));
    let v1 = fixture.release("jobs-v1", &yaml).await;
    let mut first = v1.begin_rollout().await.unwrap();
    first.apply().await.unwrap();
    first.finish().await.unwrap();
    let job_id = service(first.containers(), "migrate").id.clone();
    let initial_workers: BTreeSet<_> = first
        .containers()
        .iter()
        .filter(|c| c.service == "worker")
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(initial_workers.len(), 2);
    assert_eq!(
        exec(
            service(first.containers(), "redis"),
            &["redis-cli", "GET", "migrations"]
        )
        .await
        .trim(),
        "1"
    );

    let v2 = fixture
        .release(
            "jobs-v2",
            &yaml.replace("WORKER_VERSION: one", "WORKER_VERSION: two"),
        )
        .await;
    let mut next = v2.begin_rollout().await.unwrap();
    next.apply().await.unwrap();
    assert_eq!(service(next.containers(), "migrate").id, job_id);
    let overlapping = v2
        .containers()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.service == "worker" && c.running())
        .count();
    assert_eq!(overlapping, 4);
    next.finish().await.unwrap();
    let workers: BTreeSet<_> = next
        .containers()
        .iter()
        .filter(|c| c.service == "worker")
        .map(|c| c.id.clone())
        .collect();
    assert!(workers.is_disjoint(&initial_workers));
    assert_eq!(
        exec(
            service(next.containers(), "redis"),
            &["redis-cli", "GET", "migrations"]
        )
        .await
        .trim(),
        "1"
    );

    let scaled_yaml = yaml
        .replace("WORKER_VERSION: one", "WORKER_VERSION: two")
        .replace("replicas: 2", "replicas: 3");
    let v3 = fixture.release("jobs-v3", &scaled_yaml).await;
    let mut scaled = v3.begin_rollout().await.unwrap();
    scaled.apply().await.unwrap();
    scaled.finish().await.unwrap();
    let scaled_workers: BTreeSet<_> = scaled
        .containers()
        .iter()
        .filter(|c| c.service == "worker")
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(scaled_workers.len(), 3);
    assert!(workers.is_subset(&scaled_workers));
    assert_eq!(service(scaled.containers(), "migrate").id, job_id);
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn multiple_apps_have_independent_endpoints_and_failed_api_update_recovers_group() {
    let mut fixture = Fixture::new();
    let yaml = r#"
services:
  web:
    build: .
    deploy: {update_config: {monitor: 0s}}
  api:
    image: docker.io/library/busybox:1.37
    expose: [9090]
    x-tako:
      envs:
        production:
          route: api.localhost
    command: [sh, -c, 'mkdir -p /www; echo api-v1 > /www/index.html; exec httpd -f -p 9090 -h /www']
    healthcheck:
      test: [CMD, wget, -Y, 'off', -q, -O, /dev/null, 'http://127.0.0.1:9090/']
      interval: 1s
      timeout: 1s
      retries: 1
    deploy: {update_config: {monitor: 0s}}
  worker:
    image: docker.io/library/busybox:1.37
    command: [sleep, '3600']
    volumes: [data:/data]
    deploy: {update_config: {monitor: 0s}}
volumes:
  data:
"#;
    let first = fixture.release("v1", yaml).await;
    let mut rollout = first.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    assert_eq!(rollout.ingresses().count(), 2);
    // A restarting agent can reattach both HTTP services without
    // applying the plan or touching the background worker.
    let recovering = first.begin_rollout().await.unwrap();
    assert_eq!(
        recovering
            .running_ingresses()
            .map(|c| &c.id)
            .collect::<Vec<_>>(),
        rollout.ingresses().map(|c| &c.id).collect::<Vec<_>>(),
    );
    let before = rollout.containers().to_vec();
    let web = service(&before, "web");
    let api = service(&before, "api");
    let worker = service(&before, "worker");
    assert_ne!(web.port, api.port);
    assert!(worker.port.is_none());
    assert!(http(web).await.contains("v1"));
    assert!(http(api).await.contains("api-v1"));
    rollout.finish().await.unwrap();

    // Route edits preserve both containers; scaling one app preserves the other.
    let renamed = fixture
        .release("v2", &yaml.replace("api.localhost", "renamed.localhost"))
        .await;
    let mut scaled = renamed
        .with_replicas(BTreeMap::from([("api".into(), 2)]))
        .begin_rollout()
        .await
        .unwrap();
    scaled.apply().await.unwrap();
    assert_eq!(scaled.ingresses().filter(|c| c.service == "api").count(), 2);
    assert_eq!(service(scaled.containers(), "api").id, api.id);
    assert_eq!(service(scaled.containers(), "worker").id, worker.id);
    scaled.finish().await.unwrap();

    let broken = fixture
        .release(
            "bad",
            &yaml.replace("http://127.0.0.1:9090/", "http://127.0.0.1:9090/missing"),
        )
        .await;
    let mut pending = broken.begin_rollout().await.unwrap();
    assert!(pending.apply().await.is_err());
    pending.rollback().await.unwrap();
    assert!(first.container_healthy(&api.id).await.unwrap());
    assert_eq!(
        first
            .containers()
            .await
            .unwrap()
            .iter()
            .find(|c| c.service == "worker")
            .unwrap()
            .id,
        worker.id
    );
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn published_port_without_http_listener_is_not_ready() {
    let mut fixture = Fixture::new();
    let runtime = fixture
        .release(
            "no-listener",
            r#"
services:
  web:
    image: docker.io/library/busybox:1.37
    command: [sleep, '3600']
    deploy: {update_config: {monitor: 0s}}
"#,
        )
        .await;
    let mut rollout = runtime.begin_rollout().await.unwrap();
    rollout.apply().await.unwrap();
    let web = rollout.ingress().unwrap();
    assert!(web.running());
    assert!(web.port.is_some());
    assert!(!runtime.container_healthy(&web.id).await.unwrap());
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn failed_stop_first_update_restores_consumer_of_an_explicitly_stopped_app() {
    let mut fixture = Fixture::new();
    let yaml = r#"
services:
  web:
    build: .
    depends_on: [api]
    deploy: {update_config: {order: stop-first, monitor: 1s}}
  api:
    image: docker.io/library/busybox:1.37
    expose: [9090]
    # A private backend: no routes, so it declares `http: true`.
    x-tako: {http: true}
    command: [httpd, -f, -p, '9090']
    deploy: {update_config: {monitor: 0s}}
"#;
    let original = fixture.release("consumer-v1", yaml).await;
    let mut first = original.begin_rollout().await.unwrap();
    first.apply().await.unwrap();
    first.finish().await.unwrap();
    let stopped = BTreeSet::from(["api".to_string()]);
    let mut pause = original
        .clone()
        .with_stopped(false, stopped.clone())
        .begin_rollout()
        .await
        .unwrap();
    pause.apply().await.unwrap();
    pause.finish().await.unwrap();
    let web = service(pause.containers(), "web").clone();
    let changed = fixture
        .release(
            "consumer-v2",
            &yaml.replace(
                "    build: .",
                "    build: .\n    command: [sh, -c, 'exit 1']",
            ),
        )
        .await;
    let mut pending = changed
        .with_stopped(false, stopped)
        .begin_rollout()
        .await
        .unwrap();
    assert!(pending.apply().await.is_err());
    pending.rollback().await.unwrap();
    assert!(original.container_healthy(&web.id).await.unwrap());
    assert!(
        original
            .containers()
            .await
            .unwrap()
            .iter()
            .all(|container| container.service != "api")
    );
}

#[tokio::test]
#[ignore = "requires a running Tako OCI service and a client image builder"]
async fn failed_update_that_removes_a_stopped_dependency_restores_its_consumer() {
    let mut fixture = Fixture::new();
    let yaml = r#"
services:
  web:
    build: .
    depends_on: [api]
    deploy: {update_config: {order: stop-first, monitor: 1s}}
  api:
    image: docker.io/library/busybox:1.37
    expose: [9090]
    # A private backend: no routes, so it declares `http: true`.
    x-tako: {http: true}
    command: [httpd, -f, -p, '9090']
    deploy: {update_config: {monitor: 0s}}
"#;
    let original = fixture.release("removal-v1", yaml).await;
    let mut first = original.begin_rollout().await.unwrap();
    first.apply().await.unwrap();
    first.finish().await.unwrap();
    let stopped = BTreeSet::from(["api".to_string()]);
    let mut pause = original
        .clone()
        .with_stopped(false, stopped.clone())
        .begin_rollout()
        .await
        .unwrap();
    pause.apply().await.unwrap();
    pause.finish().await.unwrap();
    let web = service(pause.containers(), "web").clone();
    // The next release drops both the stopped app and the dependency on it.
    // Recovery still needs the previous stop intent for the old consumer.
    let changed = fixture
        .release(
            "removal-v2",
            r#"
services:
  web:
    build: .
    command: [sh, -c, 'exit 1']
    deploy: {update_config: {order: stop-first, monitor: 1s}}
"#,
        )
        .await;
    let mut pending = changed
        .with_stopped(false, stopped)
        .begin_rollout()
        .await
        .unwrap();
    assert!(pending.apply().await.is_err());
    pending.rollback().await.unwrap();
    assert!(original.container_healthy(&web.id).await.unwrap());
}

#[test]
fn startup_backoff_is_bounded_and_nonzero() {
    let mut backoff = ReadinessBackoff::new(Duration::from_millis(64));
    for delay in [1, 2, 4, 8, 16, 32, 64, 64, 64] {
        assert_eq!(backoff.next_delay(), Duration::from_millis(delay));
    }
}

#[tokio::test]
async fn suspended_readiness_interrupts_checks_and_allows_resume() {
    let gate = ReadinessGate::default();
    let close = gate.clone();
    let pending = gate.check(std::future::pending::<Result<(), String>>());
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = &mut pending => panic!("check unexpectedly finished"),
        _ = std::future::ready(()) => close.suspend(),
    }
    let result = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .unwrap();
    assert!(result.unwrap_err().contains("cancelled"));
    assert!(gate.check(async { Ok(()) }).await.is_err());
    gate.resume();
    assert!(gate.check(async { Ok(()) }).await.is_ok());
}
