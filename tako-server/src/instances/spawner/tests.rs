use super::super::ProjectConfig;
use super::super::logger::noop_log_handle;
use super::readiness::{
    format_startup_exit_error, format_startup_timeout_error, truncate_chars, wait_for_ready,
};
use super::spawn_command::{build_container_env, build_instance_env, spawn_child_process};
use super::*;
use crate::instances::INTERNAL_TOKEN_HEADER;
use std::collections::HashMap;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run as capability-bearing service user with TAKO_TEST_CGROUP and TAKO_TEST_APP_UID/GID"]
async fn service_spawner_executes_app_in_its_cgroup() {
    let uid: u32 = std::env::var("TAKO_TEST_APP_UID").unwrap().parse().unwrap();
    let gid: u32 = std::env::var("TAKO_TEST_APP_GID").unwrap().parse().unwrap();
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "exercise the nonroot parent path"
    );
    let cgroup = std::path::PathBuf::from(std::env::var("TAKO_TEST_CGROUP").unwrap());
    let config = ProjectConfig {
        path: "/tmp".into(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat /proc/self/cgroup; cat /proc/self/status; sleep 1".into(),
        ],
        ..Default::default()
    };
    let policy = tako_spawn::ProcessIsolation {
        user: Some(tako_spawn::UserIds {
            uid,
            gid,
            supplementary_gids: vec![],
        }),
        cgroup: Some(tako_spawn::CgroupAssignment {
            path: cgroup.clone(),
        }),
        ..Default::default()
    };
    let (child, readiness) =
        spawn_child_process(&config, &HashMap::new(), policy, "test", &HashMap::new())
            .expect("service spawner should finish after child isolation succeeds");
    drop(readiness);
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(cgroup.file_name().unwrap().to_str().unwrap()),
        "{text}"
    );
    assert!(
        text.contains(&format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}")),
        "{text}"
    );
    assert!(text.contains("CapEff:\t0000000000000000"), "{text}");
}

#[tokio::test]
async fn app_and_subprocess_receive_env_secrets_and_metadata_only_once() {
    let dir = crate::isolation::fixture::TestDataDir::new().unwrap();
    let config = ProjectConfig {
        path: dir.path().into(),
        command: vec!["/bin/sh".into(), "-c".into(),
            r#"test "$API_KEY" = private && sh -c 'test "$API_KEY" = private' && printf '%s' "$TAKO_BOOTSTRAP_DATA""#.into()],
        ..Default::default()
    };
    let (child, _) = spawn_child_process(
        &config,
        &HashMap::new(),
        crate::isolation::app_process_isolation(dir.path(), "demo/production").unwrap(),
        "token",
        &HashMap::from([("API_KEY".into(), "private".into())]),
    )
    .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(metadata["secretNames"], serde_json::json!(["API_KEY"]));
    assert_eq!(metadata["token"], "token");
    assert!(!metadata.to_string().contains("private"));
}

#[test]
fn test_spawner_creation() {
    let _spawner = Spawner::new();
    // Just verify it creates without panic
}

#[test]
#[cfg(unix)]
fn explicit_process_fixture_uses_current_user() {
    let temp = crate::isolation::fixture::TestDataDir::new().unwrap();

    let isolation =
        crate::isolation::app_process_isolation(temp.path(), "demo/production").unwrap();
    assert!(isolation.user.is_none());
    assert!(isolation.cgroup.is_none());
}

#[test]
#[cfg(unix)]
fn spawn_child_process_returns_permission_denied_when_app_user_switch_fails() {
    if crate::unix::is_root() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let config = ProjectConfig {
        path: dir.path().to_path_buf(),
        command: vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()],
        ..Default::default()
    };
    let result = spawn_child_process(
        &config,
        &HashMap::new(),
        tako_spawn::ProcessIsolation {
            user: Some(tako_spawn::UserIds {
                uid: 0,
                gid: 0,
                supplementary_gids: Vec::new(),
            }),
            resource_limits: tako_spawn::ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            ..Default::default()
        },
        "token",
        &HashMap::new(),
    );

    match result {
        Ok((mut child, _)) => {
            let _ = child.start_kill();
            panic!("spawn unexpectedly retried as the service user");
        }
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn spawn_child_process_does_not_inherit_server_env() {
    let parent_secret = EnvGuard::set("TAKO_SERVER_PARENT_SECRET", "should-not-leak");
    let dir = tempfile::tempdir().unwrap();
    let config = ProjectConfig {
        path: dir.path().to_path_buf(),
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf %s \"${TAKO_SERVER_PARENT_SECRET:-missing}\"".to_string(),
        ],
        ..Default::default()
    };
    let (child, readiness_fd) = spawn_child_process(
        &config,
        &HashMap::new(),
        tako_spawn::ProcessIsolation {
            resource_limits: tako_spawn::ResourceLimits {
                open_files: None,
                processes: None,
                address_space_bytes: None,
            },
            ..Default::default()
        },
        "token",
        &HashMap::new(),
    )
    .unwrap();
    drop(readiness_fd);

    let output = child.wait_with_output().await.unwrap();

    drop(parent_secret);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "missing");
}

#[test]
#[cfg(unix)]
fn startup_exit_error_prefers_stderr_and_includes_status() {
    use std::os::unix::process::ExitStatusExt;

    let status = ExitStatus::from_raw(2 << 8);
    let message = format_startup_exit_error(status, b"", b"missing wrapper");
    assert!(message.contains("exit code 2"));
    assert!(message.contains("missing wrapper"));
}

#[test]
#[cfg(unix)]
fn startup_exit_error_uses_stdout_when_stderr_empty() {
    use std::os::unix::process::ExitStatusExt;

    let status = ExitStatus::from_raw(0);
    let message = format_startup_exit_error(status, b"hello", b"");
    assert!(message.contains("hello"));
}

#[test]
fn startup_timeout_error_prefers_stderr() {
    let message = format_startup_timeout_error(Duration::from_millis(500), b"", b"startup boom");
    assert!(message.contains("exceeded 500ms"));
    assert!(message.contains("startup boom"));
}

#[test]
fn truncate_chars_adds_ellipsis_when_over_limit() {
    let text = "a".repeat(405);
    let truncated = truncate_chars(&text, 400);
    assert_eq!(truncated.len(), 403);
    assert!(truncated.ends_with("..."));
}

#[tokio::test]
async fn spawn_timeout_reports_startup_timeout() {
    let dir = crate::isolation::fixture::TestDataDir::new().unwrap();
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            path: dir.path().to_path_buf(),
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo startup boom >&2; exec sleep 2".to_string(),
            ],
            startup_timeout: Duration::from_millis(500),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );

    let spawner = Spawner::new().with_data_dir(dir.path().to_path_buf());
    let instance = app.allocate_instance();
    let err = spawner.spawn(&app, instance).await.unwrap_err();

    let message = err.to_string();
    assert!(message.contains("Instance startup timeout"), "{message}");
}

fn shell_app(dir: &std::path::Path, script: &str, startup_timeout: Duration) -> Project {
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            path: dir.to_path_buf(),
            command: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
            startup_timeout,
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    )
}

#[tokio::test]
#[cfg(unix)]
async fn startup_output_larger_than_a_pipe_buffer_does_not_block_readiness() {
    let dir = crate::isolation::fixture::TestDataDir::new().unwrap();
    // 256 KiB fills any pipe buffer before the app can report readiness.
    let app = shell_app(
        dir.path(),
        "i=0; while [ $i -lt 4096 ]; do echo 'startup log line padded to sixty-four bytes .......'; \
         echo 'and the same on stderr, also padded to sixty-four bytes ......' >&2; i=$((i+1)); done; \
         echo 43123 >&4; sleep 30",
        Duration::from_secs(20),
    );
    let spawner = Spawner::new().with_data_dir(dir.path().to_path_buf());
    let instance = app.allocate_instance();
    spawner.spawn(&app, instance.clone()).await.unwrap();
    assert_eq!(instance.port(), Some(43123));
    let _ = instance.kill().await;
}

#[tokio::test]
#[cfg(unix)]
async fn failed_starts_still_report_their_output() {
    let dir = crate::isolation::fixture::TestDataDir::new().unwrap();
    let spawner = Spawner::new().with_data_dir(dir.path().to_path_buf());
    for (script, expected) in [
        ("echo exit boom >&2; exit 3", "exit code 3): exit boom"),
        (
            "echo timeout boom >&2; exec sleep 5",
            "readiness: timeout boom",
        ),
    ] {
        let app = shell_app(dir.path(), script, Duration::from_millis(1500));
        let error = spawner
            .spawn(&app, app.allocate_instance())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
#[cfg(unix)]
fn build_instance_env_only_has_app_vars() {
    use std::collections::HashMap;

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            env_vars: HashMap::from([("FOO".to_string(), "bar".to_string())]),
            secrets: HashMap::from([("SECRET".to_string(), "shh".to_string())]),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();
    instance.set_port(48_123);

    let env = build_instance_env(&app.config.read().clone(), &instance, None);
    assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(env.get("HOST").map(String::as_str), Some("127.0.0.1"));
    assert!(env.contains_key("PORT"));
    // Secrets are applied at spawn time, after the base variables.
    assert!(!env.contains_key("SECRET"));
}

#[test]
fn build_container_env_uses_container_network_contract() {
    let config = ProjectConfig {
        name: "my-app".to_string(),
        environment: "production".to_string(),
        env_vars: HashMap::from([
            ("HOST".to_string(), "127.0.0.1".to_string()),
            ("PORT".to_string(), "0".to_string()),
        ]),
        ..Default::default()
    };

    let env = build_container_env(&config, 3000);

    assert_eq!(
        env.get("TAKO_APP_NAME").map(String::as_str),
        Some("my-app/production")
    );
    assert_eq!(env.get("HOST").map(String::as_str), Some("0.0.0.0"));
    assert_eq!(env.get("PORT").map(String::as_str), Some("3000"));
    assert_eq!(env.get("NODE_ENV").map(String::as_str), Some("production"));
}

#[test]
fn build_instance_env_sets_port_zero_and_host_loopback() {
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();

    let env = build_instance_env(&app.config.read().clone(), &instance, None);
    assert_eq!(env.get("PORT").map(String::as_str), Some("0"));
    assert_eq!(env["TAKO_INSTANCE_ID"], instance.id);
    assert_eq!(env["TAKO_RELEASE_ROLE"], "http");
    assert_eq!(env.get("HOST").map(String::as_str), Some("127.0.0.1"));
}

#[test]
fn build_instance_env_overwrites_user_host_with_loopback() {
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            env_vars: HashMap::from([("HOST".to_string(), "0.0.0.0".to_string())]),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();

    let env = build_instance_env(&app.config.read().clone(), &instance, None);
    assert_eq!(env.get("HOST").map(String::as_str), Some("127.0.0.1"));
}

#[test]
fn build_instance_env_sets_tako_runtime_vars_when_socket_available() {
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "my-app".to_string(),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();
    let sock = std::path::Path::new("/tmp/tako.sock");

    let env = build_instance_env(&app.config.read().clone(), &instance, Some(sock));
    assert_eq!(
        env.get("TAKO_INTERNAL_SOCKET").map(String::as_str),
        Some("/tmp/tako.sock"),
    );
    assert!(
        env.get("TAKO_APP_NAME")
            .map(|v| !v.is_empty())
            .unwrap_or(false),
        "TAKO_APP_NAME must be set whenever the app is spawned"
    );
}

#[test]
fn build_instance_env_always_sets_app_name_even_without_socket() {
    // Apps may run with no internal socket in tests, but the app name
    // is always a known, required identity — set it regardless so
    // any tooling that reads `TAKO_APP_NAME` gets a valid value.
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "my-app".to_string(),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();

    let env = build_instance_env(&app.config.read().clone(), &instance, None);
    assert!(
        env.get("TAKO_APP_NAME")
            .map(|v| !v.is_empty())
            .unwrap_or(false),
    );
    assert!(!env.contains_key("TAKO_INTERNAL_SOCKET"));
}

#[tokio::test]
async fn publish_identity_from_instance_env_matches_the_proxy_registry_key() {
    // The proxy loads a channel registry under the routed app id and the
    // instance's build. An app's `channel_publish` sends `TAKO_APP_NAME` and
    // `TAKO_BUILD` from this env; they must name the same registry entry, or
    // publish params would never be validated.
    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "shop".to_string(),
            environment: "production".to_string(),
            version: "v7".to_string(),
            env_vars: HashMap::from([("TAKO_BUILD".to_string(), "v7".to_string())]),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();
    let env = build_instance_env(&app.config.read().clone(), &instance, None);

    let registry = crate::channels::registry::ChannelRegistry::new();
    let definition: crate::channels::ChannelDefinitionMeta =
        serde_json::from_value(serde_json::json!({
            "channel": "chat",
            "paramsSchema": {
                "type": "object",
                "properties": {"room": {"type": "string"}},
                "required": ["room"],
                "additionalProperties": false
            },
            "auth": false
        }))
        .unwrap();
    registry
        .get_or_load(&app.name(), instance.build_version(), "chat", || async {
            Ok(vec![definition])
        })
        .await
        .unwrap();

    let publish = |params: serde_json::Value| {
        crate::channels::trusted_publication(
            &registry,
            tako_workflows::ChannelPublishRequest {
                app: &env["TAKO_APP_NAME"],
                channel: "chat",
                params: &params,
                build: env.get("TAKO_BUILD").map(String::as_str),
                write: tako_workflows::ChannelWrite::Publish(
                    serde_json::json!({"type": "msg", "data": 1}),
                ),
            },
        )
    };
    publish(serde_json::json!({"room": "a"})).unwrap();
    assert!(matches!(
        publish(serde_json::json!({"rom": "a"})),
        Err(crate::channels::ChannelError::ParamsInvalid(_))
    ));
}

#[cfg(unix)]
struct EnvGuard {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl EnvGuard {
    fn set(name: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(name);
        unsafe { std::env::set_var(name, value) };
        Self { name, previous }
    }
}

#[cfg(unix)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(value) = self.previous.take() {
            unsafe { std::env::set_var(self.name, value) };
        } else {
            unsafe { std::env::remove_var(self.name) };
        }
    }
}

#[tokio::test]
async fn health_check_requires_matching_internal_token() {
    let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await else {
        return;
    };
    let port = listener.local_addr().expect("listener addr").port();
    let token = "spawner-health-token".to_string();
    let closure_token = token.clone();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request_buf = [0_u8; 2048];
        let n = tokio::io::AsyncReadExt::read(&mut socket, &mut request_buf)
            .await
            .expect("read request");
        let request = String::from_utf8_lossy(&request_buf[..n]);
        let is_internal_status = request.starts_with("GET /status ")
            && request
                .lines()
                .any(|line| line.eq_ignore_ascii_case("host: tako"));
        let has_token = request.lines().any(|line| {
            line.eq_ignore_ascii_case(&format!("{INTERNAL_TOKEN_HEADER}: {closure_token}"))
        });

        let response = if is_internal_status && has_token {
            format!(
                "HTTP/1.1 200 OK\r\n{INTERNAL_TOKEN_HEADER}: {closure_token}\r\nContent-Length: 2\r\n\r\nok"
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found".to_string()
        };

        let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
    });

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        health_check_path: "/status".to_string(),
        health_check_host: "tako".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, instance_tx, noop_log_handle());
    let instance = app.allocate_instance();
    instance.set_port(port);
    let token_field = instance.internal_token().to_string();
    assert_ne!(token_field, token, "test should use the instance token");

    let spawner = Spawner::new();
    assert!(
        !spawner.health_check(&app, &instance).await,
        "mismatched token must fail"
    );
}

#[tokio::test]
async fn health_check_uses_loopback_tcp_with_matching_internal_token() {
    let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await else {
        return;
    };
    let port = listener.local_addr().expect("listener addr").port();

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        health_check_path: "/status".to_string(),
        health_check_host: "tako".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, instance_tx, noop_log_handle());
    let instance = app.allocate_instance();
    instance.set_port(port);
    let token = instance.internal_token().to_string();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request_buf = [0_u8; 2048];
        let n = tokio::io::AsyncReadExt::read(&mut socket, &mut request_buf)
            .await
            .expect("read request");
        let request = String::from_utf8_lossy(&request_buf[..n]);
        let is_internal_status = request.starts_with("GET /status ")
            && request
                .lines()
                .any(|line| line.eq_ignore_ascii_case("host: tako"));
        let has_token = request
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("{INTERNAL_TOKEN_HEADER}: {token}")));

        let response = if is_internal_status && has_token {
            format!(
                "HTTP/1.1 200 OK\r\n{INTERNAL_TOKEN_HEADER}: {token}\r\nContent-Length: 2\r\n\r\nok"
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found".to_string()
        };

        let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
    });

    let spawner = Spawner::new();
    assert!(spawner.health_check(&app, &instance).await);
}

#[tokio::test]
async fn health_check_reads_response_headers_across_multiple_chunks() {
    let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await else {
        return;
    };
    let port = listener.local_addr().expect("listener addr").port();

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let config = ProjectConfig {
        name: "test-app".to_string(),
        health_check_path: "/status".to_string(),
        health_check_host: "tako".to_string(),
        ..Default::default()
    };
    let app = Project::new(config, instance_tx, noop_log_handle());
    let instance = app.allocate_instance();
    instance.set_port(port);
    let token = instance.internal_token().to_string();

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request_buf = [0_u8; 2048];
        let n = tokio::io::AsyncReadExt::read(&mut socket, &mut request_buf)
            .await
            .expect("read request");
        let request = String::from_utf8_lossy(&request_buf[..n]);
        let is_internal_status = request.starts_with("GET /status ")
            && request
                .lines()
                .any(|line| line.eq_ignore_ascii_case("host: tako"));
        let has_token = request
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("{INTERNAL_TOKEN_HEADER}: {token}")));

        if is_internal_status && has_token {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nX-Tako-Internal-Token: ")
                .await
                .expect("write response prefix");
            tokio::time::sleep(Duration::from_millis(10)).await;
            socket
                .write_all(format!("{token}\r\nContent-Length: 2\r\n\r\nok").as_bytes())
                .await
                .expect("write response suffix");
        } else {
            socket
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found")
                .await
                .expect("write not found");
        }
    });

    let spawner = Spawner::new();
    assert!(spawner.health_check(&app, &instance).await);
}

#[tokio::test]
#[cfg(unix)]
async fn wait_for_ready_reads_port_from_fd4_pipe() {
    use std::io::Write;
    let (read_end, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"43123\n").unwrap();
    drop(writer);

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn test child");
    instance.set_process(child);

    wait_for_ready(instance.clone(), Some(read_end.into()))
        .await
        .unwrap();

    assert_eq!(instance.port(), Some(43123));
    assert_eq!(instance.state(), InstanceState::Ready);
    let _ = instance.kill().await;
}

#[tokio::test]
#[cfg(unix)]
async fn wait_for_ready_rejects_invalid_fd4_payload() {
    use std::io::Write;
    let (read_end, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"not-a-port\n").unwrap();
    drop(writer);

    let (instance_tx, _instance_rx) = mpsc::channel(4);
    let app = Project::new(
        ProjectConfig {
            name: "test-app".to_string(),
            ..Default::default()
        },
        instance_tx,
        noop_log_handle(),
    );
    let instance = app.allocate_instance();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn test child");
    instance.set_process(child);

    let err = wait_for_ready(instance.clone(), Some(read_end.into()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid port"));
    let _ = instance.kill().await;
}
