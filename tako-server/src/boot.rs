use crate::SIGNAL_PARENT_ON_READY_ENV;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) async fn certificate_renewal_task(state: Arc<crate::ServerState>, interval: Duration) {
    tracing::info!(
        interval_hours = interval.as_secs() / 3600,
        "Starting certificate renewal task"
    );

    loop {
        tokio::time::sleep(interval).await;
        tracing::info!("Checking for certificates needing renewal…");

        let results = state.check_certificate_renewals().await;
        for result in results {
            match result {
                Ok(cert) => {
                    tracing::info!(
                        domain = %cert.domain,
                        expires_in_days = cert.days_until_expiry(),
                        "Certificate renewed successfully"
                    );
                }
                Err(e) => {
                    tracing::error!("Certificate renewal failed: {}", e);
                }
            }
        }
    }
}

pub(crate) fn install_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_some() {
        return;
    }

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

pub(crate) fn should_signal_parent_on_ready() -> bool {
    matches!(
        std::env::var(SIGNAL_PARENT_ON_READY_ENV).as_deref(),
        Ok("1")
    )
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct ServerConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) acme_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trusted_proxy: Option<ServerConfigTrustedProxy>,
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct ServerConfigTrustedProxy {
    #[serde(default)]
    pub(crate) proxy_protocol: bool,
    #[serde(default)]
    pub(crate) trusted_cidrs: Vec<String>,
    #[serde(default)]
    pub(crate) client_ip_headers: Vec<String>,
}

pub(crate) fn read_server_config(data_dir: &Path) -> ServerConfigFile {
    let config_path = data_dir.join("config.json");
    if let Ok(contents) = std::fs::read_to_string(&config_path)
        && let Ok(config) = serde_json::from_str::<ServerConfigFile>(&contents)
    {
        return config;
    }
    ServerConfigFile::default()
}

// Installation and enrollment must fail on unreadable or malformed config.
// The normal startup reader above can fall back to defaults.
pub(crate) fn checked_server_config<T: serde::de::DeserializeOwned>(
    data_dir: &Path,
    limit: usize,
) -> Result<Option<T>, Box<dyn std::error::Error>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(data_dir.join("config.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o022 != 0
        || (metadata.uid() != 0 && metadata.uid() != rustix::process::geteuid().as_raw())
    {
        return Err("unsafe server configuration".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("config.json exceeds the size limit".into());
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(crate) fn server_name(
    data_dir: &Path,
    name: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    use serde_json::{Map, Value};
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    const LIMIT: usize = 1024 * 1024;
    tako_network::node_config::protected::Directory::open(data_dir, false)?;
    if std::fs::symlink_metadata(data_dir)?.uid() != rustix::process::geteuid().as_raw() {
        return Err("run --server-name as the server data owner".into());
    }

    // Keep fields that this server version doesn't know about.
    let mut config =
        checked_server_config::<Map<String, Value>>(data_dir, LIMIT)?.unwrap_or_default();
    if let Some(name) = name {
        config.insert("server_name".into(), Value::String(name.into()));
        let mut bytes = serde_json::to_vec(&config)?;
        bytes.push(b'\n');
        if bytes.len() > LIMIT {
            return Err("config.json exceeds the size limit".into());
        }
        let mut temporary = tempfile::NamedTempFile::new_in(data_dir)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary.persist(data_dir.join("config.json"))?;
        std::fs::File::open(data_dir)?.sync_all()?;
    }
    Ok(config
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

pub(crate) fn sd_notify_ready() {
    #[cfg(unix)]
    {
        if let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") {
            use std::os::unix::net::UnixDatagram;
            if let Ok(sock) = UnixDatagram::unbound() {
                let pid = std::process::id();
                let msg = format!("READY=1\nMAINPID={pid}\n");
                let path = if let Some(stripped) = socket_path.strip_prefix('@') {
                    format!("\0{}", stripped)
                } else {
                    socket_path
                };
                let _ = sock.send_to(msg.as_bytes(), path);
            }
        }

        if !should_signal_parent_on_ready() {
            return;
        }
        let ppid = unsafe { libc::getppid() };
        if ppid > 1 {
            unsafe { libc::kill(ppid, libc::SIGUSR1) };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrimaryStatus {
    Alive,
    IsUs,
    Down,
}

/// Bound every standby probe so a wedged primary listener cannot block
/// failure detection (and promotion) forever.
const PRIMARY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn probe_primary_socket(
    socket_path: &str,
    our_pid: u32,
) -> Result<PrimaryStatus, String> {
    probe_primary_socket_with_timeout(socket_path, our_pid, PRIMARY_PROBE_TIMEOUT).await
}

pub(crate) async fn probe_primary_socket_with_timeout(
    socket_path: &str,
    our_pid: u32,
    timeout: Duration,
) -> Result<PrimaryStatus, String> {
    match tokio::time::timeout(timeout, probe_primary_socket_inner(socket_path, our_pid)).await {
        Ok(status) => Ok(status),
        Err(_) => Err(format!(
            "timed out probing primary management socket '{socket_path}' after {} ms",
            timeout.as_millis()
        )),
    }
}

async fn probe_primary_socket_inner(socket_path: &str, our_pid: u32) -> PrimaryStatus {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Ok(mut stream) = tokio::net::UnixStream::connect(socket_path).await else {
        return PrimaryStatus::Down;
    };

    let cmd = "{\"command\":\"server_info\"}\n";
    if stream.write_all(cmd.as_bytes()).await.is_err() {
        return PrimaryStatus::Down;
    }
    let _ = stream.shutdown().await;

    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).await.is_err() {
        return PrimaryStatus::Down;
    }
    let response = String::from_utf8_lossy(&buf);

    if !response.contains("\"status\":\"ok\"") {
        return PrimaryStatus::Down;
    }

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&response)
        && let Some(pid) = parsed
            .get("data")
            .and_then(|d| d.get("pid"))
            .and_then(|p| p.as_u64())
        && pid as u32 == our_pid
    {
        return PrimaryStatus::IsUs;
    }

    PrimaryStatus::Alive
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn probe_reports_timeout_and_closes_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("primary.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = [0u8; 64];
            let _ = stream.read(&mut line).await;
            // Hold without answering until the probe has timed out and
            // dropped its connection; the server then observes EOF.
            let _ = release_rx.await;
            let mut byte = [0u8; 1];
            let eof = stream.read(&mut byte).await.ok() == Some(0);
            let _ = closed_tx.send(eof);
        });
        let started = std::time::Instant::now();
        let error = probe_primary_socket_with_timeout(
            &path.to_string_lossy(),
            std::process::id(),
            Duration::from_millis(80),
        )
        .await
        .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "probe must honor its bound"
        );
        let _ = release_tx.send(());
        let eof = tokio::time::timeout(Duration::from_secs(1), closed_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(eof, "timed-out probe must close its connection");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn probe_distinguishes_self_other_and_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("primary.sock");
        let missing = probe_primary_socket_with_timeout(
            &dir.path().join("missing.sock").to_string_lossy(),
            std::process::id(),
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert!(matches!(missing, PrimaryStatus::Down));

        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            for pid in [5678u64, 1234] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut line = Vec::new();
                let mut chunk = [0u8; 64];
                loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    line.extend_from_slice(&chunk[..n]);
                    if n == 0 || line.contains(&b'\n') {
                        break;
                    }
                }
                let body = serde_json::json!({
                    "status": "ok",
                    "data": {"pid": pid}
                })
                .to_string();
                stream.write_all(body.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let socket = path.to_string_lossy();
        assert!(matches!(
            probe_primary_socket_with_timeout(&socket, 5678, Duration::from_secs(1))
                .await
                .unwrap(),
            PrimaryStatus::IsUs
        ));
        assert!(matches!(
            probe_primary_socket_with_timeout(&socket, 9999, Duration::from_secs(1))
                .await
                .unwrap(),
            PrimaryStatus::Alive
        ));
        server.await.unwrap();
    }
}
