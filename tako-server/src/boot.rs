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

static LISTENER: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

pub(crate) async fn listener_progress() -> bool {
    let Some(worker) = LISTENER.get() else {
        return false;
    };
    worker
        .spawn(async { tokio::task::yield_now().await })
        .await
        .is_ok()
}

pub(crate) fn sd_notify_ready() {
    let _ = LISTENER.set(tokio::runtime::Handle::current());
    crate::activation::ready();
}
