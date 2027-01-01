use super::*;
use crate::compose_runtime::runtime_fixture::{self, Cleanup};
use base64::Engine as _;
use tako_compose::ComposeRuntime;

const APP: &str = "sdk/production";
/// This socket fixture exercises the local workflow backend and live-only channels.
const WORKFLOWS: &str = "sdk-workflows";

/// A server whose database host is open, as after startup.
async fn state(dir: &Path) -> Arc<ServerState> {
    let state = Arc::new(
        ServerState::new(
            dir.into(),
            Arc::new(CertManager::new(CertManagerConfig {
                cert_dir: dir.join("certs"),
                ..Default::default()
            })),
            None,
            empty_challenge_tokens(),
        )
        .unwrap(),
    );
    state.open_databases(None).await.unwrap();
    state
}

/// A shell SDK stand-in: it answers Tako's SDK check with the group token
/// and reports what Tako injected. Images build from a local base so the test
/// pulls nothing.
const HANDLER: &str = r#"#!/bin/sh
token=$(printf '%s' "$TAKO_BOOTSTRAP_DATA" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
read -r method path version
auth=
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  [ -z "$line" ] && break
  case "$line" in
    [Xx]-[Tt]ako-[Ii]nternal-[Tt]oken:*) auth=$(printf '%s' "${line#*:}" | tr -d ' ') ;;
  esac
done
if [ "$path" = /status ]; then
  if [ -n "$token" ] && [ "$auth" = "$token" ]; then
    body='{"status":"healthy"}'
    printf 'HTTP/1.1 200 OK\r\nx-tako-internal-token: %s\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$token" "${#body}" "$body"
  else
    printf 'HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n'
  fi
  exit 0
fi
secret=$API_KEY
socket=no
[ -S /run/tako/internal.sock ] && socket=yes
body=$(printf '{"TAKO_APP_NAME":"%s","TAKO_INTERNAL_SOCKET":"%s","TAKO_DATA_DIR":"%s","TAKO_BUILD":"%s","ENV":"%s","HOST":"%s","PORT":"%s","TAKO_COMPOSE_SERVICE":"%s","token":"%s","secret":"%s","socket":"%s"}' "$TAKO_APP_NAME" "$TAKO_INTERNAL_SOCKET" "$TAKO_DATA_DIR" "$TAKO_BUILD" "$ENV" "$HOST" "$PORT" "$TAKO_COMPOSE_SERVICE" "$token" "$secret" "$socket")
printf 'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#body}" "$body"
"#;

const DOCKERFILE: &str = "FROM docker.io/library/busybox:1.37\nCOPY handler.sh /handler.sh\nRUN chmod 0755 /handler.sh\n";

const COMPOSE: &str = r#"
services:
  web:
    build: .
    command: [sh, -c, 'exec nc -lk -p "$$PORT" -e /handler.sh']
    deploy: {update_config: {monitor: 0s}}
    x-tako: {sdk: true, envs: {production: {route: sdk.localhost}}}
  worker:
    build: .
    command: [sleep, '3600']
    deploy: {update_config: {monitor: 0s}}
    x-tako: {sdk: true}
  plain:
    build: .
    command: [sleep, '3600']
    deploy: {update_config: {monitor: 0s}}
"#;

/// Send one command through the group's socket from the host.
async fn socket_command(path: &Path, app: &str) -> Value {
    socket_send(
        path,
        serde_json::json!({
            "command": "channel_publish", "app": app, "channel": "demo",
            "payload": {"type": "m", "data": 1, "lifecycle": {"ephemeral": true}}
        }),
    )
    .await
}

async fn socket_send(path: &Path, command: Value) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let stream = tokio::net::UnixStream::connect(path).await.unwrap();
    let (read, mut write) = stream.into_split();
    write
        .write_all(format!("{command}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(read)
        .read_line(&mut line)
        .await
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn deploy(state: &ServerState, dir: &Path, secret: &str) {
    let digest = crate::secret_snapshot::test_file::pin(
        dir,
        APP,
        crate::secret_snapshot::test_file::TestScope {
            app: [("API_KEY".into(), secret.into())].into(),
            ..Default::default()
        },
    );
    let response = state
        .handle_command(
            serde_json::from_value(serde_json::json!({
                "command":"deploy", "app":APP, "version":"v1",
                "path":crate::release::app_release_root(dir, APP, "v1"),
                "routes":["sdk.localhost"], "secrets_digest":digest,
                "databases": {
                    "@workflows": {"name": WORKFLOWS, "server": "local"}
                }
            }))
            .unwrap(),
        )
        .await;
    assert!(
        matches!(response, Response::Ok { .. }),
        "deploy failed: {response:?}"
    );
}

async fn report(state: &ServerState) -> Value {
    let app = state.project_manager.get_project(APP).unwrap();
    let instances = app.get_instances();
    assert_eq!(instances.len(), 1);
    let endpoint = instances[0].endpoint().unwrap();
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("http://{endpoint}/env"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn container(runtime: &ComposeRuntime, service: &str) -> String {
    runtime
        .containers()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.service == service && c.running())
        .unwrap()
        .id
}

async fn exec(id: &str, script: &str) -> (bool, String) {
    let (ok, output) = runtime_fixture::exec(id, &["sh", "-c", script]).await;
    (ok, output.trim().to_owned())
}

#[tokio::test]
#[ignore = "requires a Compose image builder and the rootless Tako runtime on the test host"]
async fn sdk_services_receive_the_group_runtime_through_restart_and_secret_rotation() {
    let dir = crate::isolation::fixture::TestDataDir::for_runtime().unwrap();
    let data = crate::release::ensure_app_runtime_data_dirs(dir.path(), APP).unwrap();
    let compose = tako_core::compose::ComposeConfig {
        file: "compose.yaml".into(),
        services: serde_json::from_value(serde_json::json!({
            "web": {"sdk": true, "envs": {"production": {"route": "sdk.localhost"}}},
            "worker": {"sdk": true}
        }))
        .unwrap(),
    };
    let release = crate::release::app_release_root(dir.path(), APP, "v1");
    std::fs::create_dir_all(&release).unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("compose.yaml"), COMPOSE).unwrap();
    std::fs::write(project.path().join("Dockerfile"), DOCKERFILE).unwrap();
    std::fs::write(project.path().join("handler.sh"), HANDLER).unwrap();
    let platform = if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let upload = tempfile::tempdir_in(dir.path()).unwrap();
    tako_compose::package_compose_images(
        project.path(),
        project.path(),
        &compose,
        platform,
        &std::collections::BTreeMap::new(),
        upload.path(),
    )
    .await
    .unwrap();
    let archive = crate::release::app_root(dir.path(), APP).join("archives/v1");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::create_dir_all(dir.path().join("test-bucket")).unwrap();
    tako_compose::image_bundle::retained::publish(
        upload.path(),
        &archive,
        &crate::network_storage::images(dir.path()).await.unwrap(),
        "local",
    )
    .await
    .unwrap();
    std::fs::rename(upload.path().join("app"), release.join("app")).unwrap();
    std::fs::write(
        release.join("app.json"),
        serde_json::json!({
            "protocol_version":tako_core::PROTOCOL_VERSION, "release_kind":"compose",
            "app_name":"sdk", "environment":"production", "version":"v1",
            "idle_timeout":300, "compose":compose, "app_dir":"app",
            "env_vars":{"TAKO_BUILD":"v1"},
        })
        .to_string(),
    )
    .unwrap();
    let runtime = ComposeRuntime::new(
        release.join("app"),
        compose,
        HashMap::from([(
            crate::release::TAKO_APP_DATA_DIR_ENV.into(),
            data.app.display().to_string(),
        )]),
    )
    .unwrap()
    .with_image_store(crate::network_storage::archive_store)
    .with_retained_archive(archive);
    let _cleanup = Cleanup(runtime.project.clone());
    runtime.prepare(&release).await.unwrap();

    let server = state(dir.path()).await;
    {
        let (name, key) = (WORKFLOWS, 7u8);
        let created = server
            .handle_command(Command::CreateDatabase {
                name: name.into(),
                engine: tako_core::DatabaseEngine::Sql,
                generation: format!("{key:032x}"),
                backup_key_base64: base64::engine::general_purpose::STANDARD.encode([key; 32]),
                backup: None,
                recovery: false,
            })
            .await;
        assert!(matches!(created, Response::Ok { .. }), "{created:?}");
    }
    deploy(&server, dir.path(), "first").await;
    let gateway = crate::databases::gateway::Gateway::new(dir.path());
    gateway.publish(server.databases.sql_routes()).unwrap();
    let token = server.state_store.get_compose_token(APP).unwrap().unwrap();
    assert_eq!(token.len(), 64);
    let app = server.project_manager.get_project(APP).unwrap();
    assert_eq!(app.get_instances()[0].internal_token(), token);
    let env = report(&server).await;
    assert_eq!(env["TAKO_APP_NAME"], APP);
    assert_eq!(env["TAKO_INTERNAL_SOCKET"], "/run/tako/internal.sock");
    assert_eq!(env["TAKO_DATA_DIR"], "/tako/data");
    assert_eq!(env["TAKO_BUILD"], "v1");
    assert_eq!(env["ENV"], "production");
    assert_eq!(env["HOST"], "0.0.0.0");
    assert_eq!(env["PORT"], "3000");
    assert_eq!(env["TAKO_COMPOSE_SERVICE"], "web");
    assert_eq!(env["token"], token.as_str());
    assert_eq!(env["secret"], "first");
    // The relative symlink resolves through the container's mount.
    assert_eq!(env["socket"], "yes");
    let socket = crate::compose_runtime::socket_root(dir.path())
        .join(&runtime.project)
        .join("internal.sock");
    let published = socket_command(&socket, APP).await;
    assert_eq!(published["status"], "ok", "{published}");
    let foreign = socket_command(&socket, "other/production").await;
    assert!(
        foreign["message"]
            .as_str()
            .unwrap()
            .contains("internal socket app mismatch"),
        "{foreign}"
    );

    let web = container(&runtime, "web").await;
    let worker = container(&runtime, "worker").await;
    let plain = container(&runtime, "plain").await;
    assert_eq!(
        exec(
            &worker,
            "test -S /run/tako/internal.sock && test -S /run/tako/db.sock && printenv TAKO_APP_NAME"
        )
        .await,
        (true, APP.to_string())
    );
    assert!(!exec(&worker, "printenv PORT").await.0);
    assert!(!exec(&plain, "test -S /run/tako/db.sock").await.0);
    assert!(!exec(&plain, "printenv TAKO_BOOTSTRAP_DATA").await.0);
    assert!(!exec(&plain, "printenv TAKO_COMPOSE_SERVICE").await.0);
    assert!(exec(&web, "echo kept > /tako/data/marker").await.0);
    assert_eq!(
        std::fs::read_to_string(data.app.join("marker")).unwrap(),
        "kept\n"
    );
    // The project directory is mounted, not the socket file, behind a
    // directory only Tako can list.
    let socket_root = crate::compose_runtime::socket_root(dir.path());
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&socket_root), 0o700);
        assert_eq!(mode(&socket_root.join(&runtime.project)), 0o711);
    }

    // The group's workflow runtime exists before any worker claims: the
    // queue accepts work, and only workers of the current build register.
    let enqueued = socket_send(
        &socket,
        serde_json::json!({"command": "enqueue_run", "app": APP, "name": "send", "payload": {}}),
    )
    .await;
    assert_eq!(enqueued["status"], "ok", "{enqueued}");
    let register = |build: &str| {
        serde_json::json!({"command": "register_schedules", "app": APP, "build": build,
            "schedules": [{"name": "nightly", "cron": "0 0 0 * * *"}]})
    };
    assert_eq!(
        socket_send(&socket, register("v0")).await["data"]["count"],
        0
    );
    assert_eq!(
        socket_send(&socket, register("v1")).await["data"]["count"],
        1
    );
    let runs = server
        .handle_command(Command::ListWorkflowRuns {
            app: APP.into(),
            status: None,
            name: None,
            limit: None,
        })
        .await;
    let Response::Ok { data: listed } = runs else {
        panic!("workflow runs of the group: {runs:?}")
    };
    assert_eq!(listed["runs"][0]["name"], "send", "{listed}");

    // A restarted server re-binds the socket and re-attaches the containers,
    // which keep matching the stored token.
    server.project_manager.shutdown_all().await;
    server.workflows.shutdown_all(Duration::from_secs(1)).await;
    server.stop_databases().await;
    drop(server);
    let restarted = state(dir.path()).await;
    restarted.restore_from_state_store().await.unwrap();
    assert_eq!(container(&runtime, "web").await, web);
    assert_eq!(container(&runtime, "worker").await, worker);
    let app = restarted.project_manager.get_project(APP).unwrap();
    assert_eq!(app.get_instances()[0].internal_token(), token);
    assert_eq!(report(&restarted).await["socket"], "yes");
    let published = socket_command(&socket, APP).await;
    assert_eq!(published["status"], "ok", "{published}");
    // External workers claim from the recovered runtime; nothing is spawned.
    let claimed = socket_send(
        &socket,
        serde_json::json!({"command": "claim_run", "app": APP, "worker_id": "worker-1",
            "names": ["send"], "lease_ms": 30000}),
    )
    .await;
    assert_eq!(claimed["data"]["name"], "send", "{claimed}");

    // The test snapshot grants API_KEY project-wide, including plain.
    deploy(&restarted, dir.path(), "second").await;
    assert_ne!(container(&runtime, "web").await, web);
    assert_ne!(container(&runtime, "worker").await, worker);
    let rotated_plain = container(&runtime, "plain").await;
    assert_ne!(rotated_plain, plain);
    assert!(exec(&rotated_plain, "test \"$API_KEY\" = second").await.0);
    let env = report(&restarted).await;
    assert_eq!(env["secret"], "second");
    assert_eq!(env["token"], token.as_str());
    assert_eq!(
        std::fs::read_to_string(data.app.join("marker")).unwrap(),
        "kept\n"
    );

    assert!(matches!(
        restarted
            .handle_command(Command::Delete { app: APP.into() })
            .await,
        Response::Ok { .. }
    ));
    assert!(!socket_root.join(&runtime.project).exists());
    assert_eq!(restarted.state_store.get_compose_token(APP).unwrap(), None);
}

#[tokio::test]
async fn sdk_bootstrap_carries_sql_and_kv_but_no_server_owned_tokens() {
    use tako_core::{DatabaseBinding, DatabaseEngine};

    let dir = tempfile::tempdir().unwrap();
    let server = state(dir.path()).await;
    let mut config = ProjectConfig {
        name: "sdk".into(),
        environment: "production".into(),
        launch: crate::instances::ProjectLaunch::Compose,
        compose: Some(tako_core::compose::ComposeConfig {
            file: "compose.yaml".into(),
            services: serde_json::from_value(serde_json::json!({
                "web": {"sdk": true},
                "plain": {"sdk": false}
            }))
            .unwrap(),
        }),
        ..Default::default()
    };
    config.env_vars.insert(
        crate::release::TAKO_APP_DATA_DIR_ENV.into(),
        dir.path().display().to_string(),
    );
    for (name, engine) in [
        ("main", DatabaseEngine::Sql),
        ("sessions", DatabaseEngine::Kv),
        (tako_core::WORKFLOWS_BINDING, DatabaseEngine::Sql),
    ] {
        config.databases.insert(
            name.into(),
            crate::state_store::AppDatabase {
                binding: DatabaseBinding {
                    name: "example".into(),
                    server: "local".into(),
                    sql_gateways: vec![],
                    peer_key: None,
                    engine,
                },
                token: format!("{name}-token"),
            },
        );
    }
    server.prepare_container_sdk(&mut config).unwrap();
    let gateway = crate::databases::gateway::Gateway::new(dir.path());
    gateway.publish(server.databases.sql_routes()).unwrap();
    let sdk = crate::compose_runtime::sdk_runtime(&config).unwrap();
    let data: Value = serde_json::from_str(&sdk.envelope).unwrap();
    assert_eq!(
        data["databases"],
        serde_json::json!({
            "main": {"url":"unix:///run/tako/db.sock", "authToken":"main-token"}
        })
    );
    assert_eq!(
        data["kv"],
        serde_json::json!({"sessions":{"token":"sessions-token"}})
    );
    assert!(sdk.socket_dir.join("db.sock").exists());
    assert!(sdk.socket_dir.join("internal.sock").exists());

    config.compose.as_mut().unwrap().services.remove("web");
    server.prepare_container_sdk(&mut config).unwrap();
    assert!(config.sdk_socket_dir.is_none());
    assert!(crate::compose_runtime::sdk_runtime(&config).is_none());
    server.retire_sdk_socket(APP).await;
    server.stop_databases().await;
}
