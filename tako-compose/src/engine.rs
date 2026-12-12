use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::{Child, Command};

use crate::plan::{
    DEPENDENCIES_LABEL, FINGERPRINT_LABEL, RELEASE_LABEL, SERVICE_LABEL, SLOT_LABEL,
};
use crate::{ComposeRuntime, DependencyCondition, engine_command, engine_output};

#[derive(Debug, Clone)]
pub struct ServiceContainer {
    pub id: String,
    pub service: String,
    pub generation: String,
    pub slot: u32,
    pub fingerprint: String,
    pub state: String,
    pub health: String,
    pub exit_code: i64,
    pub restart_count: u64,
    pub started_at: String,
    pub port: Option<u16>,
    pub release: Option<PathBuf>,
    pub writable_volumes: BTreeSet<String>,
    stop_timeout: Duration,
    pub(crate) secret_count: u16,
    pub(crate) dependencies: BTreeMap<String, DependencyCondition>,
}

impl ServiceContainer {
    pub fn running(&self) -> bool {
        self.state == "running"
    }
    pub fn healthy(&self) -> bool {
        self.running() && (self.health.is_empty() || self.health == "healthy")
    }
    pub fn completed(&self) -> bool {
        self.state == "exited" && self.exit_code == 0
    }
}

/// Start an already created production container. Conmon and the container
/// have their own cgroups, but rootlessport inherits the launcher's cgroup.
/// Give the start operation a user scope that lasts until its helpers exit.
/// A failed scope must never silently fall back to the server's cgroup.
pub async fn start_detached(id: &str) -> Result<(), String> {
    // A hot upgrade can still carry the previous systemd unit's environment.
    let user_scope = std::env::var_os("TAKO_PODMAN_USER_SCOPE").as_deref() == Some("1".as_ref())
        || [
            "INVOCATION_ID",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
        ]
        .iter()
        .all(|key| std::env::var_os(key).is_some());
    let command = detached_start_command(id, user_scope)?;
    engine_output(command, Duration::from_secs(60)).await?;
    Ok(())
}

fn detached_start_command(id: &str, user_scope: bool) -> Result<Command, String> {
    // Only the inspected full ID crosses this boundary, never the app's
    // arguments, environment, bootstrap, or user-selected unit properties.
    crate::detached::validate_id(id).map_err(|err| err.to_string())?;
    let mut command = if user_scope {
        let mut scope = crate::production_command("systemd-run");
        scope.args(["--user", "--scope", "--quiet", "--collect", "--", "podman"]);
        scope
    } else {
        engine_command(false)
    };
    command
        .args(["container", "start", "--", id])
        .stdin(Stdio::null());
    Ok(command)
}

impl ComposeRuntime {
    pub async fn container_healthy(&self, id: &str) -> Result<bool, String> {
        let Some(container) = inspect_container(id, self.development).await? else {
            return Ok(false);
        };
        if !container.healthy() {
            return Ok(false);
        }
        let Some(port) = container.port else {
            return Ok(false);
        };
        if let Some(sdk) = self.sdk_for(&container.service) {
            return Ok(sdk_ready(port, &sdk.health_host, &sdk.token).await);
        }
        Ok(http_ready(port).await)
    }

    /// The runtime of an `sdk: true` service, which answers Tako's SDK check.
    fn sdk_for(&self, service: &str) -> Option<&crate::SdkRuntime> {
        self.sdk.as_ref().filter(|_| self.config.is_sdk(service))
    }

    /// Why an HTTP app's container is not ready, for deploy and dev errors.
    pub fn readiness_error(&self, service: &str) -> String {
        if self.sdk_for(service).is_some() {
            format!(
                "service '{service}' is marked sdk: true but didn't answer Tako's SDK health check"
            )
        } else {
            format!("Compose service '{service}' did not become ready")
        }
    }

    pub async fn containers(&self) -> Result<Vec<ServiceContainer>, String> {
        project_containers(&self.project, self.development).await
    }

    pub(crate) async fn create_container(
        &self,
        model: Value,
        generation: &str,
    ) -> Result<ServiceContainer, String> {
        let id = crate::podman::Create::new(self, &model, generation)?
            .execute()
            .await?;
        inspect_container(&id, false)
            .await?
            .filter(|c| c.id == id && c.generation == generation)
            .ok_or_else(|| format!("Podman did not create Compose generation '{generation}'"))
    }

    pub async fn logs(&self, containers: &[ServiceContainer]) -> Result<Child, String> {
        if containers.is_empty() {
            return Err("No Compose containers to follow".into());
        }
        let mut command = engine_command(self.development);
        if self.development {
            command.args(["logs", "--follow", "--tail", "100", &containers[0].id]);
        } else {
            command
                .args(["logs", "--names", "--follow", "--tail", "100", "--"])
                .args(containers.iter().map(|c| &c.id));
        }
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())
    }

    pub async fn stop_container(&self, id: &str) -> Result<(), String> {
        stop_container(id, self.development).await
    }

    pub(crate) async fn start_container(&self, id: &str) -> Result<(), String> {
        if !self.development {
            return start_detached(id).await;
        }
        let mut command = engine_command(true);
        command.args(["container", "start", id]);
        engine_output(command, Duration::from_secs(60)).await?;
        Ok(())
    }

    pub(crate) async fn remove_container(&self, id: &str) -> Result<(), String> {
        self.stop_container(id).await?;
        if let Some(container) = inspect_container(id, self.development).await? {
            if self.development {
                let mut command = engine_command(true);
                command.args(["container", "rm", id]);
                engine_output(command, Duration::from_secs(60)).await?;
            } else {
                crate::service_env::remove_container(id, 0)
                    .await
                    .map_err(|e| e.to_string())?;
                crate::podman::remove_secrets(&self.project, &container).await?;
            }
        }
        Ok(())
    }
}

/// A published TCP port can be accepted by docker-proxy before the container
/// listens. Require an HTTP response from the app; any status (including 404
/// or 405) is sufficient, without requiring an application health endpoint.
async fn http_ready(port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"HEAD / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut prefix = [0u8; 12];
        stream.read_exact(&mut prefix).await?;
        Ok::<_, std::io::Error>(
            (&prefix[..9] == b"HTTP/1.0 " || &prefix[..9] == b"HTTP/1.1 ")
                && (b'1'..=b'5').contains(&prefix[9])
                && prefix[10..].iter().all(u8::is_ascii_digit),
        )
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false))
}

/// SDK readiness: `GET /status` on the app's internal host with its token.
/// The SDK answers with a success status that echoes the token, which a
/// plain server on the same port cannot.
async fn sdk_ready(port: u16, host: &str, token: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const TOKEN_HEADER: &str = "x-tako-internal-token";
    let request = format!(
        "GET /status HTTP/1.1\r\nHost: {host}\r\n{TOKEN_HEADER}: {token}\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::new();
        let mut chunk = [0u8; 1024];
        while !response.windows(4).any(|w| w == b"\r\n\r\n") && response.len() < 8192 {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
        }
        let response = String::from_utf8_lossy(&response);
        let mut lines = response.split("\r\n");
        let status = lines.next().unwrap_or_default();
        let success = status
            .split(' ')
            .nth(1)
            .is_some_and(|code| code.len() == 3 && code.starts_with('2'));
        let echoed = lines
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_once(':'))
            .any(|(name, value)| {
                name.trim().eq_ignore_ascii_case(TOKEN_HEADER) && value.trim() == token
            });
        Ok::<_, std::io::Error>(status.starts_with("HTTP/1.") && success && echoed)
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false))
}

// Allow Podman to finish the container's own grace period and still have time
// to reap the process and remove its network, including after adoption.
fn stop_command_deadline(stop_timeout: Duration) -> Duration {
    Duration::from_secs(300).max(stop_timeout.saturating_add(Duration::from_secs(30)))
}

pub(crate) async fn stop_container(id: &str, development: bool) -> Result<(), String> {
    if let Some(container) = inspect_container(id, development).await?
        && (container.running() || container.state == "restarting" || container.state == "paused")
    {
        let mut command = engine_command(development);
        // Omitting --time lets the engine use the original container setting.
        command.args(["container", "stop", id]);
        engine_output(command, stop_command_deadline(container.stop_timeout)).await?;
    }
    Ok(())
}

pub(crate) async fn project_containers(
    project: &str,
    development: bool,
) -> Result<Vec<ServiceContainer>, String> {
    let mut list = engine_command(development);
    list.args([
        "container",
        "ls",
        "--all",
        "--quiet",
        "--no-trunc",
        "--filter",
    ])
    .arg(if development {
        format!("label=com.docker.compose.project={project}")
    } else {
        format!("label={}={project}", crate::podman::PROJECT)
    });
    let ids = engine_output(list, Duration::from_secs(15)).await?;
    let ids = String::from_utf8_lossy(&ids);
    let mut containers = Vec::new();
    for id in ids.split_whitespace() {
        if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("Container engine returned an invalid container ID".into());
        }
        if let Some(container) = inspect_container(id, development).await? {
            containers.push(container);
        }
    }
    containers.sort_by(|a, b| (&a.service, a.slot, &a.id).cmp(&(&b.service, b.slot, &b.id)));
    Ok(containers)
}

pub(crate) async fn inspect_container(
    id: &str,
    development: bool,
) -> Result<Option<ServiceContainer>, String> {
    let mut command = engine_command(development);
    // Restrict inspection output to lifecycle metadata. In particular, do not
    // request Config.Env or health-check output, both of which can hold secrets.
    let format = if development {
        r#"{"id":{{json .Id}},"labels":{{json .Config.Labels}},"state":{{json .State.Status}},"health":{{with (index .State "Health")}}{{json .Status}}{{else}}""{{end}},"exit_code":{{json .State.ExitCode}},"restart_count":{{json .RestartCount}},"started_at":{{json .State.StartedAt}},"ports":{{json .NetworkSettings.Ports}},"mounts":{{json .Mounts}}}"#
    } else {
        r#"{"id":{{json .ID}},"stop_timeout":{{json .Config.StopTimeout}},"labels":{{json .Config.Labels}},"state":{{json .State.Status}},"health":{{with .State.Health}}{{json .Status}}{{else}}""{{end}},"exit_code":{{json .State.ExitCode}},"restart_count":{{json .RestartCount}},"started_at":{{json .State.StartedAt}},"ports":{{json .NetworkSettings.Ports}},"mounts":{{json .Mounts}}}"#
    };
    command.args(["container", "inspect", "--format", format, id]);
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let output = crate::process_output::capture(
        child,
        Some(Duration::from_secs(15)),
        crate::process_output::StdoutMode::Complete,
    )
    .await
    .map_err(|e| e.to_string())?;
    if !output.status.is_some_and(|s| s.success()) {
        let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if error.contains("no such") || error.contains("no container with") {
            return Ok(None);
        }
        return Err(format!(
            "Could not inspect Compose container: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "Invalid container metadata")?;
    let labels = &value["labels"];
    let generation = labels[if development {
        "com.docker.compose.service"
    } else {
        crate::podman::GENERATION
    }]
    .as_str()
    .unwrap_or_default()
    .to_owned();
    let port = value["ports"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|v| v.as_array().into_iter().flatten())
        .find(|p| p["HostIp"] == "127.0.0.1" || p["HostIP"] == "127.0.0.1")
        .and_then(|p| p["HostPort"].as_str())
        .and_then(|p| p.parse().ok());
    Ok(Some(ServiceContainer {
        id: value["id"]
            .as_str()
            .ok_or("Container metadata has no ID")?
            .into(),
        service: labels[SERVICE_LABEL].as_str().unwrap_or(&generation).into(),
        generation,
        slot: labels[SLOT_LABEL]
            .as_str()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        fingerprint: labels[FINGERPRINT_LABEL]
            .as_str()
            .unwrap_or_default()
            .into(),
        state: value["state"].as_str().unwrap_or_default().into(),
        health: value["health"].as_str().unwrap_or_default().into(),
        exit_code: value["exit_code"].as_i64().unwrap_or_default(),
        restart_count: value["restart_count"].as_u64().unwrap_or_default(),
        started_at: value["started_at"].as_str().unwrap_or_default().into(),
        port,
        release: labels[RELEASE_LABEL].as_str().map(PathBuf::from),
        stop_timeout: Duration::from_secs(value["stop_timeout"].as_u64().unwrap_or_default()),
        secret_count: labels[crate::podman::SECRET_COUNT]
            .as_str()
            .and_then(|v| v.parse().ok())
            .unwrap_or_default(),
        dependencies: labels[DEPENDENCIES_LABEL]
            .as_str()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| "Invalid Compose dependency metadata")?
            .unwrap_or_default(),
        writable_volumes: value["mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["Type"] == "volume" && m["RW"] == true)
            .filter_map(|m| m["Name"].as_str().map(str::to_owned))
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_scope_only_receives_the_container_id() {
        let id = "a".repeat(64);
        let direct = detached_start_command(&id, false).unwrap();
        let scoped = detached_start_command(&id, true).unwrap();
        let direct = direct.as_std();
        let scoped = scoped.as_std();
        assert_eq!(direct.get_program(), "podman");
        assert_eq!(scoped.get_program(), "systemd-run");
        assert_eq!(
            scoped.get_args().collect::<Vec<_>>(),
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--",
                "podman",
                "container",
                "start",
                "--",
                &id
            ]
        );
        assert_eq!(
            scoped.get_envs().collect::<Vec<_>>(),
            direct.get_envs().collect::<Vec<_>>()
        );
        assert!(detached_start_command("--latest", true).is_err());
        assert!(detached_start_command("deadbeef", false).is_err());
    }

    #[test]
    fn stop_command_allows_the_configured_grace_period_to_expire() {
        assert_eq!(
            stop_command_deadline(Duration::ZERO),
            Duration::from_secs(300)
        );
        for seconds in [180, 300, 600] {
            let grace = Duration::from_secs(seconds);
            assert!(stop_command_deadline(grace) > grace);
        }
    }

    #[tokio::test]
    async fn readiness_requires_an_http_response_instead_of_a_proxy_tcp_accept() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (response, expected) in [
            (b"".as_slice(), false),
            (
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".as_slice(),
                true,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 256];
                let length = stream.read(&mut request).await.unwrap();
                assert!(request[..length].starts_with(b"HEAD / HTTP/1.1"));
                stream.write_all(response).await.unwrap();
            });
            assert_eq!(http_ready(port).await, expected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn sdk_readiness_requires_success_and_the_echoed_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (response, expected) in [
            (
                "HTTP/1.1 200 OK\r\nx-tako-internal-token: secret\r\nContent-Length: 0\r\n\r\n",
                true,
            ),
            // A plain server that answers every request is not an SDK.
            ("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", false),
            (
                "HTTP/1.1 200 OK\r\nX-Tako-Internal-Token: other\r\n\r\n",
                false,
            ),
            (
                "HTTP/1.1 403 Forbidden\r\nx-tako-internal-token: secret\r\n\r\n",
                false,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 512];
                let length = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..length]).into_owned();
                assert!(request.starts_with("GET /status HTTP/1.1\r\n"), "{request}");
                assert!(request.contains("Host: shop.tako\r\n"), "{request}");
                assert!(
                    request.contains("x-tako-internal-token: secret\r\n"),
                    "{request}"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            assert_eq!(
                sdk_ready(port, "shop.tako", "secret").await,
                expected,
                "{response}"
            );
            server.await.unwrap();
        }
    }
}
