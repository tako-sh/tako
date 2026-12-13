use super::*;
use russh::keys::load_secret_key;

#[cfg(unix)]
#[test]
fn management_key_enrollment_writes_as_service_user() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let directory = tempfile::tempdir().unwrap();
    let key_path = directory.path().join("management-authorized-keys");
    let command = SshClient::enroll_management_key_command().replace(
        "/opt/tako/management-authorized-keys",
        key_path.to_str().unwrap(),
    );
    let mut child = Command::new("sh")
        .args(["-c", &format!("sudo() {{ return 99; }}; {command}")])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let public_key = "ssh-ed25519 test-key\n";
    child
        .stdin
        .take()
        .unwrap()
        .write_all(public_key.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(&key_path).unwrap(), public_key);
    assert_eq!(
        std::fs::metadata(key_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

const ENCRYPTED_ED25519_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABCRv2KPnI\n\
IRphE01i7dWiijAAAAGAAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIBS7MYzXocRVMCqK\n\
uxD+2gS1Q9ZtX7zYh74IFWEKRZ4OAAAAkEa8z/fYTNnkt7g2yLcFM8IQFw67+aUeTzC6V2\n\
g+KleH6OSa4Q3cbBSMhWFkNY/IjTKNNg7P2XszrFMJblBkWokMvKgh3oGfJV4Axh3RZUsS\n\
ep5Su4gT/9WhaF3n32sxVB3BhK8IDBQBfsXh+YLhP0bZFdN+jLffuAQlINtoFYY8/4vvsn\n\
l4QMs5cmnWfrM0GQ==\n\
-----END OPENSSH PRIVATE KEY-----\n";

#[cfg(unix)]
fn can_bind_localhost() -> bool {
    std::net::TcpListener::bind(("127.0.0.1", 0)).is_ok()
}

#[cfg(unix)]
fn can_bind_unix_socket() -> bool {
    let Ok(dir) = tempfile::TempDir::new() else {
        return false;
    };
    let socket_path = dir.path().join("agent.sock");
    std::os::unix::net::UnixListener::bind(socket_path).is_ok()
}

#[cfg(unix)]
fn ssh_auth_sock_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Test SSH server that accepts exactly one public key.
#[cfg(unix)]
#[derive(Clone)]
struct KeyAuthTestServer {
    allowed_key: russh::keys::PublicKey,
}

#[cfg(unix)]
impl russh::server::Server for KeyAuthTestServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        self.clone()
    }
}

#[cfg(unix)]
impl russh::server::Handler for KeyAuthTestServer {
    type Error = russh::Error;

    fn auth_publickey(
        &mut self,
        _user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> impl Future<Output = Result<russh::server::Auth, Self::Error>> + Send {
        let accepted = key.public_key.key_data() == self.allowed_key.key_data();
        async move {
            if accepted {
                Ok(russh::server::Auth::Accept)
            } else {
                Ok(russh::server::Auth::reject())
            }
        }
    }

    fn channel_open_session(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        // No commands run in these tests; just allow opening.
        let _ = channel.id();
        async {
            reply.accept().await;
            Ok(())
        }
    }
}

/// Start a local SSH server accepting only `allowed_key`. Returns the port,
/// host public key, and server task; `None` when localhost cannot be bound.
#[cfg(unix)]
async fn spawn_key_auth_server(
    allowed_key: russh::keys::PublicKey,
) -> Option<(u16, russh::keys::PublicKey, tokio::task::JoinHandle<()>)> {
    spawn_key_auth_server_with_kex(allowed_key, None).await
}

#[cfg(unix)]
async fn spawn_key_auth_server_with_kex(
    allowed_key: russh::keys::PublicKey,
    kex: Option<russh::kex::Name>,
) -> Option<(u16, russh::keys::PublicKey, tokio::task::JoinHandle<()>)> {
    use russh::keys::{Algorithm, PrivateKey};
    use russh::server::Server as _;
    use std::sync::Arc;

    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("host key");
    let host_public_key = host_key.public_key().clone();

    let server_config = Arc::new(russh::server::Config {
        preferred: kex.map_or_else(Default::default, |kex| russh::Preferred {
            kex: std::borrow::Cow::Owned(vec![
                kex,
                russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
            ]),
            ..Default::default()
        }),
        auth_rejection_time: Duration::from_millis(0),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        inactivity_timeout: Some(Duration::from_secs(5)),
        keys: vec![host_key],
        ..Default::default()
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
    let port = listener.local_addr().expect("local addr").port();

    let mut server = KeyAuthTestServer { allowed_key };
    let server_task = tokio::spawn(async move {
        server
            .run_on_socket(server_config, &listener)
            .await
            .expect("server failed");
    });

    Some((port, host_public_key, server_task))
}

#[tokio::test]
async fn maintenance_verifies_enrolled_host_even_with_an_ssh_address_override() {
    use russh::keys::{Algorithm, PrivateKey};
    let key = || PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let expected = key();
    let unrelated = key();
    let directory = tempfile::tempdir().unwrap();
    let mut handler = SshHandler {
        host: "maintenance.example".into(),
        port: 2222,
        known_hosts_path: directory.path().join("absent-known-hosts"),
        enrolled_host_key: Some(expected.public_key().to_openssh().unwrap().parse().unwrap()),
    };
    let correct = expected.public_key().clone().into();
    assert!(handler.check_server_key(&correct).await.unwrap());
    let wrong = unrelated.public_key().clone().into();
    assert!(handler.check_server_key(&wrong).await.is_err());
}

#[tokio::test]
#[cfg(unix)]
async fn ssh_requires_hybrid_kex_and_rejects_classical_only_servers() {
    use russh::keys::{Algorithm, PrivateKey};
    let keys_dir = tempfile::tempdir().unwrap();
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let path = keys_dir.path().join("id_ed25519");
    std::fs::write(
        &path,
        key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap(),
    )
    .unwrap();
    for (algorithm, succeeds) in [
        (russh::kex::MLKEM768X25519_SHA256, true),
        (russh::kex::CURVE25519, false),
    ] {
        let (port, host_key, task) =
            spawn_key_auth_server_with_kex(key.public_key().clone(), Some(algorithm))
                .await
                .expect("localhost is required to exercise SSH downgrade rejection");
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &host_key,
            keys_dir.path().join("known_hosts"),
        )
        .unwrap();
        let mut config = SshConfig::for_user("127.0.0.1", port, "tako");
        config.keys_dir = Some(keys_dir.path().into());
        config.key_path = Some(path.clone());
        let mut client = SshClient::new(config);
        let result = tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .unwrap();
        assert_eq!(result.is_ok(), succeeds, "{algorithm:?}: {result:?}");
        if succeeds {
            client.disconnect().await.unwrap();
        }
        task.abort();
    }
}

#[test]
fn test_ssh_config_creation() {
    let config = SshConfig::from_server("example.com", 22);
    assert_eq!(
        (config.host.as_str(), config.user.as_str(), config.port),
        ("example.com", "tako", 22)
    );
    assert_eq!(
        SshConfig::for_user("example.com", 2222, "root").user,
        "root"
    );
}

#[test]
fn test_ssh_config_keys_directory() {
    let config = SshConfig::from_server("example.com", 22);
    let keys_dir = config.keys_directory();
    assert!(keys_dir.ends_with(".ssh"));
}

#[test]
fn test_command_output_success() {
    let output = CommandOutput {
        exit_code: 0,
        stdout: "hello".to_string(),
        stderr: String::new(),
    };
    assert!(output.success());
}

#[test]
fn test_command_output_failure() {
    let output = CommandOutput {
        exit_code: 1,
        stdout: String::new(),
        stderr: "error".to_string(),
    };
    assert!(!output.success());
}

#[test]
fn test_command_output_combined() {
    let output = CommandOutput {
        exit_code: 0,
        stdout: "out".to_string(),
        stderr: "err".to_string(),
    };
    assert_eq!(output.combined(), "out\nerr");
}

#[test]
fn test_ssh_client_creation() {
    let config = SshConfig::from_server("example.com", 22);
    let client = SshClient::new(config);
    assert!(!client.is_connected());
}

#[test]
fn hello_response_interpretation_surfaces_invalid_command_message() {
    let resp = Response::error(
        "Invalid command: unknown variant `hello`, expected one of ...".to_string(),
    );
    let err = SshClient::interpret_hello_response(&resp).unwrap_err();
    assert!(err.contains("tako-server handshake failed"));
    assert!(err.contains("Invalid command"));
}

#[test]
fn hello_response_interpretation_accepts_ok() {
    let resp = Response::Ok {
        data: serde_json::json!({"protocol_version": tako_core::PROTOCOL_VERSION}),
    };
    SshClient::interpret_hello_response(&resp).unwrap();
}

#[test]
fn extract_socket_stdout_returns_stdout() {
    let output = CommandOutput {
        exit_code: 0,
        stdout: "{\"status\":\"ok\"}\n".to_string(),
        stderr: String::new(),
    };
    let value = SshClient::extract_socket_stdout(output).unwrap();
    assert!(value.contains("\"status\":\"ok\""));
}

#[test]
fn extract_socket_stdout_surfaces_stderr_when_stdout_is_empty() {
    let output = CommandOutput {
        exit_code: 0,
        stdout: String::new(),
        stderr: "sh: nc: command not found".to_string(),
    };
    let err = SshClient::extract_socket_stdout(output).unwrap_err();
    assert!(err.to_string().contains("nc: command not found"));
}

#[test]
fn extract_socket_stdout_errors_on_empty_output() {
    let output = CommandOutput {
        exit_code: 0,
        stdout: "\n".to_string(),
        stderr: String::new(),
    };
    let err = SshClient::extract_socket_stdout(output).unwrap_err();
    assert!(err.to_string().contains("empty response"));
}

#[test]
fn socket_request_command_reads_one_line() {
    let command = SshClient::socket_request_command();
    assert!(command.contains("| head -n 1"));
    assert!(command.contains("nc -U '/var/run/tako/tako.sock'"));
}

#[test]
fn socket_request_command_on_path_uses_custom_socket() {
    let command = SshClient::socket_request_command_on_path("/tmp/tako-next.sock");
    assert!(command.contains("nc -U '/tmp/tako-next.sock'"));
    assert!(command.contains("| head -n 1"));
}

#[test]
fn tako_restart_command_uses_service_helper_with_root_or_sudo() {
    let command = SshClient::tako_restart_command();
    assert!(command.contains("if [ \"$(id -u)\" -eq 0 ]"));
    assert!(command.contains("command -v sudo"));
    assert!(command.contains("/usr/local/bin/tako-server-service restart"));
}

#[test]
fn tako_reload_command_uses_direct_sudo() {
    let command = SshClient::tako_reload_command();
    assert!(command.contains("if [ \"$(id -u)\" -eq 0 ]"));
    assert!(command.contains("command -v sudo"));
    assert!(command.contains("/usr/local/bin/tako-server-service reload"));
    // run_as_root uses direct sudo, not sh -c wrapping
    assert!(
        !command.contains("sudo sh -c"),
        "reload should use direct sudo with restricted sudoers rules"
    );
    assert!(command.contains("then sudo /usr/local/bin/tako-server-service reload"));
}

#[test]
fn run_as_root_uses_direct_sudo() {
    let cmd = SshClient::run_as_root("systemctl restart foo");
    // Direct sudo: `sudo systemctl restart foo`
    assert!(cmd.contains("sudo systemctl restart foo"));
    // No sh -c wrapping
    assert!(!cmd.contains("sudo sh -c"));
}

#[test]
fn run_as_root_when_already_root() {
    let cmd = SshClient::run_as_root("systemctl restart foo");
    // When running as root (id -u == 0), execute directly without sudo
    assert!(cmd.contains("then systemctl restart foo"));
}

#[test]
fn tako_service_status_command_uses_systemd() {
    let command = SshClient::tako_service_status_command();
    assert!(command.contains("systemctl is-active tako-server"));
    assert!(command.contains("echo unknown"));
}

#[test]
fn tako_service_status_preserves_states_with_nonzero_exit_codes() {
    for (status, exit_code) in [
        ("active", 0),
        ("inactive", 3),
        ("failed", 3),
        ("activating", 3),
        ("unknown", 4),
    ] {
        let command = format!(
            "systemctl() {{ printf '%s\\n' '{status}'; return {exit_code}; }}; {}",
            SshClient::tako_service_status_command()
        );
        let output = std::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{status}\n")
        );
    }
}

#[test]
fn tako_service_status_returns_unknown_when_systemd_returns_no_state() {
    let command = format!(
        "systemctl() {{ echo 'Failed to connect to bus' >&2; return 1; }}; {}",
        SshClient::tako_service_status_command()
    );
    let output = std::process::Command::new("sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "unknown\n");
}

#[test]
fn tako_service_status_returns_unknown_without_systemctl() {
    let directory = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", SshClient::tako_service_status_command()])
        .env("PATH", directory.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "unknown\n");
}

#[test]
fn install_server_script_installs_and_verifies_runtime_dependencies() {
    let script = super::tako::INSTALL_SERVER_SCRIPT;
    // Image codecs are statically linked into tako-server.
    assert!(!script.contains("vips"));
    assert!(!script.contains("libheif"));
    assert!(!script.contains("rpms.remirepo.net"));
    assert!(script.contains("verify_tako_server_runtime_deps"));
    assert!(script.contains("missing_runtime_libraries /usr/local/bin/tako-server"));
    assert!(script.contains("install_oci_runtime"));
    assert!(script.contains("crun slirp4netns skopeo bwrap newuidmap newgidmap"));
    assert!(script.contains("for helper in netavark aardvark-dns"));
    assert!(script.contains("verify_oci_subids"));
    assert!(script.contains("install_umoci"));
    assert!(script.contains("Requires=tako-runtime-network.service"));
    assert!(script.contains("Requires=tako-runtime-ready.service"));
    assert!(!script.contains("if ! need_cmd podman"));
    assert!(script.contains("not found"));
    assert!(script.contains("Error loading shared library"));

    let install_index = script
        .find("install -m 0755 \"$tmp_bin\" /usr/local/bin/tako-server")
        .unwrap();
    let runtime_check_index = script.find("\nverify_tako_server_runtime_deps\n").unwrap();
    assert!(install_index < runtime_check_index);
}

#[test]
fn install_server_script_starts_pairing_on_a_fresh_live_host() {
    let script = super::tako::INSTALL_SERVER_SCRIPT;

    assert!(script.contains("TAKO_RESTART_SERVICE=\"${TAKO_RESTART_SERVICE:-1}\""));
    assert!(script.contains("systemctl restart tako-pairing.service"));
    assert!(script.contains("issue_pairing_token"));
    assert!(script.contains("systemctl enable tako-server"));
    assert!(script.contains("TAKO_RESTART_SERVICE    default: 1"));
}

#[test]
fn install_server_script_supports_explicit_stopped_bootstrap_install() {
    let script = super::tako::INSTALL_SERVER_SCRIPT;

    assert!(script.contains("OK installed tako-server service (not started)"));
    assert!(script.contains("Run this installer on each deployed machine to pair it."));
}

#[test]
fn install_server_script_uses_bundled_helper_without_an_interpreter() {
    let script = super::tako::INSTALL_SERVER_SCRIPT;
    assert!(script.contains(
        r#"runuser -u "$TAKO_USER" -- /usr/local/bin/tako-server --data-dir "$TAKO_HOME""#
    ));
    assert!(script.contains(r#"run_tako_server --server-name="$TAKO_SERVER_NAME""#));
    assert!(!script.contains("tako-network-helper --server-name"));
    assert!(script.contains("tako-network-helper --enroll"));
    assert!(script.contains("tako-network-helper --serve"));
    assert!(!script.contains("python"));
}

#[tokio::test]
async fn connect_to_unreachable_host_fails_quickly() {
    let mut cfg = SshConfig::from_server("10.255.255.1", 22);
    cfg.timeout = Duration::from_millis(200);
    let mut client = SshClient::new(cfg);

    let start = std::time::Instant::now();
    let err = client.connect().await.unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2));

    // Depending on platform/network, this can be a timeout or immediate connect failure.
    match err {
        SshError::Timeout(_) | SshError::Connection(_) => {}
        other => panic!("unexpected error: {}", other),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn encrypted_keyfile_authenticates_with_configured_passphrase() {
    use tempfile::TempDir;

    if !can_bind_localhost() {
        return;
    }

    let keys_dir = TempDir::new().expect("temp keys dir");
    let key_path = keys_dir.path().join("id_ed25519");
    std::fs::write(&key_path, ENCRYPTED_ED25519_KEY).expect("write key file");
    // This should be private to satisfy OpenSSH conventions (and some parsers).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key file");
    }

    let client_key = load_secret_key(&key_path, Some("testpass")).expect("load encrypted key");
    let allowed_key = client_key.public_key().clone();

    let Some((port, host_public_key, server_task)) = spawn_key_auth_server(allowed_key).await
    else {
        return;
    };
    let known_hosts_path = keys_dir.path().join("known_hosts");
    russh::keys::known_hosts::learn_known_hosts_path(
        "127.0.0.1",
        port,
        &host_public_key,
        &known_hosts_path,
    )
    .expect("write known_hosts entry");

    let _ssh_auth_sock_guard = ssh_auth_sock_test_lock().lock().await;
    let prev_sock = std::env::var("SSH_AUTH_SOCK").ok();
    // Ensure we don't accidentally use an agent in this test.
    unsafe { std::env::remove_var("SSH_AUTH_SOCK") };

    let mut ssh_config = SshConfig::from_server("127.0.0.1", port);
    ssh_config.timeout = Duration::from_secs(5);
    ssh_config.keys_dir = Some(keys_dir.path().to_path_buf());
    ssh_config.key_passphrase = Some("testpass".to_string());

    let mut ssh = SshClient::new(ssh_config);
    tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect("encrypted key auth should work");
    ssh.disconnect().await.expect("disconnect");

    // Cleanup.
    server_task.abort();
    match prev_sock {
        Some(v) => unsafe { std::env::set_var("SSH_AUTH_SOCK", v) },
        None => unsafe { std::env::remove_var("SSH_AUTH_SOCK") },
    }
}

#[tokio::test]
#[cfg(unix)]
async fn ssh_agent_authenticates_when_no_key_files_exist() {
    use russh::keys::agent::client::AgentClient;
    use russh::keys::{Algorithm, PrivateKey};
    use std::process::Stdio;
    use tempfile::TempDir;

    if !can_bind_localhost() || !can_bind_unix_socket() {
        return;
    }

    // Start a private ssh-agent with a temporary socket (daemonized by ssh-agent).
    let agent_dir = TempDir::new().expect("tempdir");
    let agent_path = agent_dir.path().join("agent.sock");
    let agent_out = tokio::process::Command::new("ssh-agent")
        .arg("-a")
        .arg(&agent_path)
        .arg("-s")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("start ssh-agent");
    if !agent_out.status.success() {
        return;
    }
    let agent_stdout = String::from_utf8_lossy(&agent_out.stdout);
    let Some(pid) = agent_stdout
        .split(';')
        .find_map(|part| part.trim().strip_prefix("SSH_AGENT_PID="))
        .and_then(|v| v.parse::<u32>().ok())
    else {
        return;
    };

    // Generate a client key and load it into the agent.
    let client_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("client key");
    let client_pub = client_key.public_key().clone();

    let stream = tokio::net::UnixStream::connect(&agent_path)
        .await
        .expect("connect to agent");
    let mut agent = AgentClient::connect(stream);
    agent
        .add_identity(&client_key, &[])
        .await
        .expect("add identity");

    let _ssh_auth_sock_guard = ssh_auth_sock_test_lock().lock().await;
    // Point SSH_AUTH_SOCK at the test agent so SshClient can find it.
    let prev_sock = std::env::var("SSH_AUTH_SOCK").ok();
    // SAFETY: tests in this crate are not expected to rely on concurrent env var mutation.
    unsafe { std::env::set_var("SSH_AUTH_SOCK", &agent_path) };

    // Start an SSH server that accepts only the agent-loaded public key.
    let Some((port, host_public_key, server_task)) = spawn_key_auth_server(client_pub).await else {
        let _ = tokio::process::Command::new("kill")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        return;
    };

    // Ensure we don't find any key files on disk.
    let keys_dir = TempDir::new().expect("temp keys dir");
    let known_hosts_path = keys_dir.path().join("known_hosts");
    russh::keys::known_hosts::learn_known_hosts_path(
        "127.0.0.1",
        port,
        &host_public_key,
        &known_hosts_path,
    )
    .expect("write known_hosts entry");
    let mut ssh_config = SshConfig::from_server("127.0.0.1", port);
    ssh_config.timeout = Duration::from_secs(5);
    ssh_config.keys_dir = Some(keys_dir.path().to_path_buf());

    let mut ssh = SshClient::new(ssh_config);
    tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect("agent auth should work");
    ssh.disconnect().await.expect("disconnect");

    // Cleanup.
    server_task.abort();
    let _ = tokio::process::Command::new("kill")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    if let Some(prev) = prev_sock {
        // SAFETY: see note above.
        unsafe { std::env::set_var("SSH_AUTH_SOCK", prev) };
    } else {
        // SAFETY: see note above.
        unsafe { std::env::remove_var("SSH_AUTH_SOCK") };
    }
}

#[tokio::test]
#[cfg(unix)]
async fn explicit_key_path_is_used_exclusively() {
    use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    if !can_bind_localhost() {
        return;
    }

    let write_key = |path: &std::path::Path, key: &PrivateKey| {
        std::fs::write(path, key.to_openssh(LineEnding::LF).expect("serialize key"))
            .expect("write key file");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key file");
    };

    let accepted_key = PrivateKey::random(
        &mut rand::rng(),
        Algorithm::Ecdsa {
            curve: ssh_key::EcdsaCurve::NistP256,
        },
    )
    .expect("ECDSA key");
    let rejected_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");

    let key_dir = TempDir::new().expect("temp key dir");
    let accepted_path = key_dir.path().join("deploy_key");
    let rejected_path = key_dir.path().join("other_key");
    write_key(&accepted_path, &accepted_key);
    write_key(&rejected_path, &rejected_key);

    let Some((port, host_public_key, server_task)) =
        spawn_key_auth_server(accepted_key.public_key().clone()).await
    else {
        return;
    };

    let _ssh_auth_sock_guard = ssh_auth_sock_test_lock().lock().await;
    let prev_sock = std::env::var("SSH_AUTH_SOCK").ok();
    // Ensure we don't accidentally use an agent in this test.
    unsafe { std::env::remove_var("SSH_AUTH_SOCK") };

    let config_with_key = |keys_dir: &TempDir, key_path: &std::path::Path| {
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            port,
            &host_public_key,
            keys_dir.path().join("known_hosts"),
        )
        .expect("write known_hosts entry");
        let mut config = SshConfig::from_server("127.0.0.1", port).with_key_path(Some(key_path));
        config.timeout = Duration::from_secs(5);
        config.keys_dir = Some(keys_dir.path().to_path_buf());
        config
    };

    // Explicit key at a non-default path authenticates with no default keys on disk.
    let empty_keys_dir = TempDir::new().expect("temp keys dir");
    let mut ssh = SshClient::new(config_with_key(&empty_keys_dir, &accepted_path));
    tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect("explicit key auth should work");
    ssh.disconnect().await.expect("disconnect");

    // A rejected explicit key fails even when the default key would be accepted.
    let default_keys_dir = TempDir::new().expect("temp keys dir");
    write_key(&default_keys_dir.path().join("id_ecdsa"), &accepted_key);
    let mut ssh = SshClient::new(config_with_key(&default_keys_dir, &rejected_path));
    let err = tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect_err("rejected explicit key must not fall back to default keys");
    assert!(matches!(err, SshError::Authentication(_)), "got: {err}");

    // A missing explicit key file fails fast with a key load error.
    let missing_path = key_dir.path().join("missing_key");
    let mut ssh = SshClient::new(config_with_key(&empty_keys_dir, &missing_path));
    let err = tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect_err("missing explicit key must fail");
    assert!(matches!(err, SshError::KeyLoad { .. }), "got: {err}");

    // An RSA key at a custom path is recognized even without an RSA signer.
    let rsa_path = key_dir.path().join("old-maintenance-key");
    assert!(
        std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "rsa", "-b", "2048", "-N", "", "-f"])
            .arg(&rsa_path)
            .status()
            .expect("ssh-keygen")
            .success()
    );
    let mut ssh = SshClient::new(config_with_key(&default_keys_dir, &rsa_path));
    let err = tokio::time::timeout(Duration::from_secs(10), ssh.connect())
        .await
        .expect("connect timed out")
        .expect_err("RSA key must be rejected");
    assert!(
        err.to_string()
            .contains("Use an authorized Ed25519 or ECDSA key"),
        "{err}"
    );

    // Cleanup.
    server_task.abort();
    match prev_sock {
        Some(v) => unsafe { std::env::set_var("SSH_AUTH_SOCK", v) },
        None => unsafe { std::env::remove_var("SSH_AUTH_SOCK") },
    }
}

#[test]
fn expand_tilde_resolves_home_prefix() {
    let home = dirs::home_dir().expect("home dir");
    assert_eq!(
        crate::ssh::expand_tilde(std::path::Path::new("~/.ssh/deploy_key")),
        home.join(".ssh/deploy_key")
    );
    assert_eq!(crate::ssh::expand_tilde(std::path::Path::new("~")), home);
    assert_eq!(
        crate::ssh::expand_tilde(std::path::Path::new("/abs/key")),
        std::path::PathBuf::from("/abs/key")
    );
    assert_eq!(
        crate::ssh::expand_tilde(std::path::Path::new("relative/key")),
        std::path::PathBuf::from("relative/key")
    );
}
