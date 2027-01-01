//! Management socket for receiving commands from tako CLI
//!
//! Commands:
//! - deploy: Rolling update of an app
//! - stop: Stop an app
//! - delete: Delete an app from runtime state
//! - status: Get app status
//! - list: List all apps
//! - secrets_digest: Pin an app environment's secret snapshot for a deploy
//! - server_info/enter_upgrading/exit_upgrading: Upgrade orchestration primitives

use std::future::Future;
use std::path::{Path, PathBuf};
use tokio::net::{UnixListener, UnixStream};

use crate::unix::AcceptBackoff;

use tako_socket::serve_jsonl_connection_with_limit;

// Re-export protocol types from tako-core for shared use
pub use tako_core::{
    BuildStatus, Command, InstanceState, InstanceStatus, ProjectState, ProjectStatus, Response,
};

/// The native network writer shares the agent's private 0600 socket.
/// This is deliberately outside the public management command protocol.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryRequest {
    pub network: tako_network::NetworkId,
    pub server: tako_network::DeviceId,
    pub action: DirectoryAction,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum DirectoryAction {
    Confirm(tako_broker::Decision),
    RecordsSince(u64),
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum LocalRequest {
    Directory(DirectoryRequest),
    Command(Command),
}

/// The installer records the service user, home and socket on separate lines.
pub(crate) fn installed_socket() -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    match std::fs::read_to_string("/usr/local/libexec/tako/install-settings") {
        Ok(settings) => settings
            .lines()
            .nth(2)
            .filter(|path| path.starts_with('/'))
            .map(str::to_owned)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid installed socket path")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok("/var/run/tako/tako.sock".into()),
        Err(e) => Err(e),
    }
}

/// SSH sends one command per process. The server keeps the connection open
/// for more commands, so stop after the first reply instead of waiting for EOF.
#[tokio::main(flavor = "current_thread")]
pub async fn request(path: Option<String>) -> std::io::Result<()> {
    use serde_json::Value;
    use std::io::{Error, ErrorKind};
    use tako_socket::{read_json_line, write_json_line};
    use tokio::io::BufReader;

    let path = match path {
        Some(path) => path,
        None => installed_socket()?,
    };
    let input: Command = read_json_line(&mut BufReader::new(tokio::io::stdin()))
        .await?
        .ok_or_else(|| Error::new(ErrorKind::UnexpectedEof, "missing socket request"))?;
    let reply: Value = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut stream = UnixStream::connect(path).await?;
        write_json_line(&mut stream, &input).await?;
        read_json_line(&mut BufReader::new(stream))
            .await?
            .ok_or_else(|| Error::new(ErrorKind::UnexpectedEof, "missing socket reply"))
    })
    .await??;
    println!("{reply}");
    Ok(())
}

/// Management socket server.
///
/// Binds a pid-specific socket (`tako-{pid}.sock`) and atomically swaps a
/// stable symlink (the configured `path`) to point at it. This allows the new
/// server process to take over the symlink before the old one drains, giving
/// zero-downtime management socket handoff during reload.
pub struct SocketServer {
    /// The stable symlink path that CLI clients connect to (e.g. tako.sock)
    symlink_path: PathBuf,
    /// The pid-specific actual socket path (e.g. tako-12345.sock)
    actual_path: PathBuf,
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.actual_path);
    }
}

impl SocketServer {
    pub fn new(path: impl Into<String>) -> Self {
        let symlink_path = PathBuf::from(path.into());
        let dir = symlink_path
            .parent()
            .unwrap_or_else(|| Path::new("/var/run/tako"));
        let pid = std::process::id();
        let actual_path = dir.join(format!("tako-{pid}.sock"));
        Self {
            symlink_path,
            actual_path,
        }
    }

    /// The stable symlink path (used as the configured socket path by callers)
    /// Bind the pid-specific socket and atomically swap the stable symlink.
    ///
    /// This is intentionally **synchronous** so it can run before any async
    /// runtime work (ACME init, state restore, etc.), ensuring the new process
    /// takes over the management socket within milliseconds of starting.
    pub fn bind(&self) -> Result<std::os::unix::net::UnixListener, std::io::Error> {
        // Remove stale pid-specific socket file if present
        let _ = std::fs::remove_file(&self.actual_path);

        if let Some(parent) = self.actual_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let std_listener = std::os::unix::net::UnixListener::bind(&self.actual_path)?;
        std_listener.set_nonblocking(true)?;

        // Restrict socket to owner-only access (0600) so only the service user
        // can send management commands (deploy, secrets, etc.).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.actual_path, std::fs::Permissions::from_mode(0o600));
        }

        // Atomically swap symlink: write to a temp path then rename over the target.
        // rename(2) is atomic so clients see either the old or new target, never nothing.
        #[cfg(unix)]
        {
            let temp_link = self.symlink_path.with_extension("tmp");
            let _ = std::fs::remove_file(&temp_link);
            std::os::unix::fs::symlink(&self.actual_path, &temp_link)?;
            std::fs::rename(&temp_link, &self.symlink_path)?;
        }

        tracing::info!(
            actual = %self.actual_path.display(),
            symlink = %self.symlink_path.display(),
            "Management socket listening"
        );

        Ok(std_listener)
    }

    /// Run the accept loop on a pre-bound std listener, dispatching each
    /// connection to `handler`. Converts to tokio internally (must be called
    /// from within a Tokio runtime context).
    pub async fn serve<C, F, Fut>(
        std_listener: std::os::unix::net::UnixListener,
        handler: F,
    ) -> Result<(), std::io::Error>
    where
        C: serde::de::DeserializeOwned + Send + 'static,
        F: Fn(C) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let listener = UnixListener::from_std(std_listener)?;
        let handler = std::sync::Arc::new(handler);
        let mut accept_backoff = AcceptBackoff::new();

        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(accept_backoff.deadline()), if accept_backoff.waiting() => accept_backoff.expired(),
                accepted = listener.accept(), if !accept_backoff.waiting() => match accepted {
                    Ok((stream, _)) => {
                        accept_backoff.reset();
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, handler).await {
                                tracing::error!("Connection error: {}", e);
                            }
                        });
                    }
                    Err(error) => {
                        if let Some(delay) = accept_backoff.record_error(&error) {
                            tracing::warn!(
                                %error,
                                failures = accept_backoff.failures(),
                                ?delay,
                                "Management socket accept failed; backing off"
                            );
                        } else {
                            tracing::error!(%error, "Management socket accept failed permanently");
                            return Err(error);
                        }
                    }
                },
            }
        }
    }

    /// Start listening for commands (convenience wrapper: bind + serve).
    #[cfg(test)]
    pub async fn run<F, Fut>(&self, handler: F) -> Result<(), std::io::Error>
    where
        F: Fn(Command) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let listener = self.bind()?;
        Self::serve(listener, handler).await
    }
}

async fn handle_connection<C, F, Fut>(
    stream: UnixStream,
    handler: std::sync::Arc<F>,
) -> Result<(), std::io::Error>
where
    C: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(C) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    serve_jsonl_connection_with_limit(
        stream,
        tako_network::shared::MAX_SHARED_BYTES + 4096,
        move |cmd| {
            let handler = handler.clone();
            async move {
                // Management requests can carry decrypted deployment secrets.
                tracing::debug!("Received command");
                handler(cmd).await
            }
        },
        |e| Response::error(format!("Invalid command: {}", e)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::sleep;

    #[test]
    fn directory_decisions_are_local_to_the_agent_socket() {
        let identity = DirectoryRequest {
            network: tako_network::NetworkId::random().unwrap(),
            server: "ab".repeat(32).parse().unwrap(),
            action: DirectoryAction::Confirm(tako_broker::Decision::Retire(7)),
        };
        let frame = serde_json::to_vec(&identity).unwrap();
        assert!(serde_json::from_slice::<Command>(&frame).is_err());
        let LocalRequest::Directory(decoded) = serde_json::from_slice(&frame).unwrap() else {
            panic!("expected local directory change");
        };
        assert_eq!(decoded.network, identity.network);
        assert_eq!(decoded.server, identity.server);
        assert_eq!(decoded.action, identity.action);
        let frame = serde_json::to_vec(&Command::List).unwrap();
        assert!(matches!(
            serde_json::from_slice(&frame).unwrap(),
            LocalRequest::Command(Command::List)
        ));
    }

    #[test]
    #[cfg(unix)]
    fn test_socket_server_new_sets_pid_specific_actual_path() {
        let temp = TempDir::new().unwrap();
        let symlink = temp.path().join("tako.sock");
        let server = SocketServer::new(symlink.to_string_lossy().to_string());
        let pid = std::process::id();
        let expected_actual = temp.path().join(format!("tako-{pid}.sock"));
        assert_eq!(server.actual_path, expected_actual);
        assert_eq!(server.symlink_path, symlink);
    }

    #[tokio::test]
    async fn test_handle_connection_returns_error_for_invalid_json() {
        let (mut client, server) = UnixStream::pair().unwrap();

        let handler = Arc::new(|_cmd: Command| async move { Response::ok(serde_json::json!({})) });
        let server_task = tokio::spawn(handle_connection(server, handler));

        client.write_all(b"not-json\n").await.unwrap();
        client.shutdown().await.unwrap();

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        let response = String::from_utf8(raw).unwrap();
        assert!(response.contains("\"status\":\"error\""), "{}", response);
        assert!(response.contains("Invalid command"), "{}", response);

        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_run_creates_pid_socket_and_symlink() {
        let temp = TempDir::new().unwrap();
        let probe_path = temp.path().join("probe.sock");
        if std::os::unix::net::UnixListener::bind(&probe_path).is_err() {
            return;
        }
        let _ = std::fs::remove_file(&probe_path);

        let symlink_path = temp.path().join("sockdir").join("tako.sock");
        std::fs::create_dir_all(symlink_path.parent().unwrap()).unwrap();
        // Write a stale file where the symlink will go — it must be atomically replaced
        std::fs::write(&symlink_path, b"stale-file").unwrap();

        let path_str = symlink_path.to_string_lossy().to_string();
        let server = SocketServer::new(path_str.clone());
        let server_task = tokio::spawn(async move {
            let _ = server
                .run(|cmd| async move {
                    match cmd {
                        Command::List => Response::ok(serde_json::json!({"ok": true})),
                        _ => Response::error("unexpected command"),
                    }
                })
                .await;
        });

        // Wait until the symlink resolves to a connectable socket
        let mut ready = false;
        for _ in 0..100 {
            if let Ok(meta) = std::fs::metadata(&symlink_path)
                && meta.file_type().is_socket()
            {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            ready,
            "socket was not reachable via symlink {}",
            symlink_path.display()
        );

        // Confirm the stable path is now a symlink (not a plain socket file)
        assert!(
            std::fs::symlink_metadata(&symlink_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "expected symlink at {}",
            symlink_path.display()
        );

        let mut client = UnixStream::connect(&path_str).await.unwrap();
        client.write_all(br#"{"command":"list"}"#).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        client.shutdown().await.unwrap();

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        let response = String::from_utf8(raw).unwrap();
        assert!(response.contains("\"status\":\"ok\""), "{}", response);

        server_task.abort();
        let _ = server_task.await;
    }
}
