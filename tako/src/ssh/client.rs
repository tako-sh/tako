//! SSH client implementation using russh

mod auth;
mod exec;
mod filesystem;
mod tako;

#[cfg(test)]
mod maintenance_tests;

use super::error::{SshError, SshResult};
use russh::Disconnect;
use russh::client::{self, Config, Handle, Handler};
use russh::keys::{PublicKeyOrCertificate, check_known_hosts_path};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tako_core::Response;

const TAKO_SERVER_SERVICE_HELPER: &str = "/usr/local/bin/tako-server-service";

/// SSH connection configuration
#[derive(Clone)]
pub struct SshConfig {
    /// Remote hostname or IP
    pub host: String,
    enrolled_host_key: Option<tako_network::SshPublicKey>,
    /// Remote SSH user
    pub user: String,
    /// SSH port (default 22)
    pub port: u16,
    /// Connection timeout
    pub timeout: Duration,
    /// Path to SSH keys directory (default ~/.ssh)
    pub keys_dir: Option<PathBuf>,
    /// Explicit private key to authenticate with. When set, default keys and
    /// the ssh-agent are not tried.
    pub key_path: Option<PathBuf>,
    /// Passphrase for encrypted local SSH private keys.
    pub key_passphrase: Option<String>,
}

impl std::fmt::Debug for SshConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConfig")
            .field("host", &self.host)
            .field("user", &self.user)
            .field("port", &self.port)
            .field("timeout", &self.timeout)
            .field("keys_dir", &self.keys_dir)
            .field("key_path", &self.key_path)
            .field(
                "key_passphrase",
                &self.key_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl SshConfig {
    /// Create config from server entry
    pub fn from_server(host: &str, port: u16) -> Self {
        Self::for_user(host, port, "tako")
    }

    /// Create config from a configured server, including its pinned SSH key.
    pub fn from_entry(entry: &crate::config::ServerEntry) -> Self {
        Self {
            enrolled_host_key: entry.enrolled_ssh_host_key.clone(),
            ..Self::from_server(&entry.host, entry.port).with_key_path(entry.key_path.as_deref())
        }
    }

    /// Create config for a specific SSH user.
    pub fn for_user(host: &str, port: u16, user: &str) -> Self {
        Self {
            host: host.to_string(),
            enrolled_host_key: None,
            user: user.to_string(),
            port,
            timeout: Duration::from_secs(30),
            keys_dir: None,
            key_path: None,
            key_passphrase: super::configured_key_passphrase(),
        }
    }

    /// Set the explicit private key to authenticate with (`~` is expanded here,
    /// so `key_path` is always directly usable).
    pub fn with_key_path(mut self, key_path: Option<&Path>) -> Self {
        self.key_path = key_path.map(super::expand_tilde);
        self
    }

    /// Same target and key, different SSH user.
    pub fn as_user(&self, user: &str) -> Self {
        Self {
            user: user.to_string(),
            ..self.clone()
        }
    }

    /// Get the SSH keys directory
    pub fn keys_directory(&self) -> PathBuf {
        self.keys_dir.clone().unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".ssh")
        })
    }

    /// Get the known_hosts file path.
    pub fn known_hosts_file(&self) -> PathBuf {
        self.keys_directory().join("known_hosts")
    }
}

/// Output from a command execution
#[derive(Debug, Clone)]
pub struct CommandOutput {
    /// Exit code (0 = success)
    pub exit_code: u32,
    /// Standard output
    pub stdout: String,
    /// Standard error
    pub stderr: String,
}

impl CommandOutput {
    /// Check if command succeeded
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    /// Get combined output (stdout + stderr)
    pub fn combined(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.clone()
        } else if self.stdout.is_empty() {
            self.stderr.clone()
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

/// Handler for SSH client events
pub struct SshHandler {
    /// Expected host name
    host: String,
    /// Expected host port
    port: u16,
    enrolled_host_key: Option<tako_network::SshPublicKey>,
    /// Path to known_hosts file
    known_hosts_path: PathBuf,
}

impl Handler for SshHandler {
    type Error = SshError;

    fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> impl Future<Output = std::result::Result<bool, Self::Error>> + Send {
        let host = self.host.clone();
        let port = self.port;
        let known_hosts_path = self.known_hosts_path.clone();
        let known_hosts_display = known_hosts_path.display().to_string();
        let key = server_public_key.public_key();
        let verification = if let Some(expected) = &self.enrolled_host_key {
            key.to_openssh()
                .map_err(|error| error.to_string())
                .and_then(|presented| {
                    if presented == expected.as_str() {
                        Ok(true)
                    } else {
                        Err(
                            "presented SSH key differs from the enrolled server's Ed25519 host key"
                                .into(),
                        )
                    }
                })
        } else {
            check_known_hosts_path(&host, port, &key, &known_hosts_path)
                .map_err(|error| error.to_string())
        };

        async move {
            match verification {
                Ok(true) => Ok(true),
                Ok(false) => Err(SshError::HostKeyVerification {
                    host: format!("{host}:{port} (not found in {known_hosts_display})"),
                }),
                Err(error) => Err(SshError::HostKeyVerification {
                    host: format!("{host}:{port} ({error})"),
                }),
            }
        }
    }
}

/// SSH client for remote operations
pub struct SshClient {
    config: SshConfig,
    /// SSH session handle (public for SFTP access)
    pub handle: Option<Handle<SshHandler>>,
    authenticated_public_key: Option<String>,

    tako_hello_checked: std::sync::atomic::AtomicBool,
}

impl SshClient {
    /// Create a new SSH client
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            handle: None,
            authenticated_public_key: None,
            tako_hello_checked: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Create and connect to a configured server in one step.
    pub async fn connect_to(entry: &crate::config::ServerEntry) -> SshResult<Self> {
        let mut client = Self::new(SshConfig::from_entry(entry));
        client.connect().await?;
        Ok(client)
    }

    fn interpret_hello_response(resp: &Response) -> Result<(), String> {
        match resp {
            Response::Ok { .. } => Ok(()),
            Response::Error { message, .. } => {
                if message.to_lowercase().contains("protocol version mismatch") {
                    return Err(format!("Remote tako-server protocol mismatch: {message}"));
                }
                Err(format!("tako-server handshake failed: {message}"))
            }
        }
    }

    /// Connect to the remote server
    pub async fn connect(&mut self) -> SshResult<()> {
        let _t = crate::output::timed(&format!(
            "SSH connect to {}@{}:{}",
            self.config.user, self.config.host, self.config.port
        ));
        let mut ssh_config = Config {
            preferred: russh::Preferred {
                kex: std::borrow::Cow::Borrowed(&[
                    russh::kex::MLKEM768X25519_SHA256,
                    russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
                    russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
                ]),
                ..Default::default()
            },
            inactivity_timeout: Some(self.config.timeout),
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max: 3,
            ..Default::default()
        };

        if self.config.enrolled_host_key.is_some() {
            ssh_config.preferred.key =
                std::borrow::Cow::Borrowed(&[russh::keys::Algorithm::Ed25519]);
        }
        let known_hosts_path = self.config.known_hosts_file();
        let handler = SshHandler {
            host: self.config.host.clone(),
            port: self.config.port,
            known_hosts_path,
            enrolled_host_key: self.config.enrolled_host_key.clone(),
        };

        let addr = (self.config.host.trim_matches(['[', ']']), self.config.port);

        let mut handle = tokio::time::timeout(self.config.timeout, async {
            client::connect(Arc::new(ssh_config), addr, handler).await
        })
        .await
        .map_err(|_| SshError::Timeout("Connection timed out".to_string()))?
        .map_err(|e| {
            let msg = e.to_string();
            // Strip verbose OS error codes like "(os error 61)"
            let clean = if let Some(pos) = msg.find(" (os error") {
                &msg[..pos]
            } else {
                &msg
            };
            SshError::Connection(format!("Connection failed: {clean}"))
        })?;

        // Authenticate with SSH keys
        self.authenticate(&mut handle).await?;

        self.handle = Some(handle);

        Ok(())
    }

    /// Disconnect from the server
    pub async fn disconnect(&mut self) -> SshResult<()> {
        if let Some(handle) = self.handle.take() {
            handle
                .disconnect(Disconnect::ByApplication, "", "en")
                .await
                .map_err(|e| SshError::Connection(e.to_string()))?;
        }
        Ok(())
    }

    /// Check if connected
    pub fn is_connected(&self) -> bool {
        self.handle.is_some()
    }

    /// Get the config
    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    pub fn authenticated_public_key(&self) -> Option<&str> {
        self.authenticated_public_key.as_deref()
    }
}

impl Drop for SshClient {
    fn drop(&mut self) {
        // Connection will be closed when handle is dropped
    }
}

#[cfg(test)]
mod tests;
