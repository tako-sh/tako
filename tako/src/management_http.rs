use std::time::Duration;

use sha2::{Digest, Sha256};
#[cfg(test)]
use tako_core::HelloResponse;
use tako_core::{Command, Response};

mod native;

use tako_network::api::ManagementAction;

const MANAGEMENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGEMENT_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const MANAGEMENT_DEPLOY_RPC_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const HEADER_UPLOAD_APP: &str = "x-tako-app";
const HEADER_UPLOAD_VERSION: &str = "x-tako-version";
const HEADER_UPLOAD_SIZE: &str = "x-tako-images-size";
const HEADER_UPLOAD_EXPANDED_SIZE: &str = "x-tako-images-expanded-size";
const HEADER_UPLOAD_SHA256: &str = "x-tako-images-sha256";
const HEADER_LOG_APP: &str = "x-tako-app";
const HEADER_LOG_PREVIOUS_OFFSET: &str = "x-tako-log-previous-offset";
const HEADER_LOG_CURRENT_OFFSET: &str = "x-tako-log-current-offset";
const HEADER_LOG_SINCE_UNIX_SECS: &str = "x-tako-log-since-unix-secs";
const HEADER_LOG_MAX_BYTES: &str = "x-tako-log-max-bytes";
const HEADER_LOG_PREVIOUS_LEN: &str = "x-tako-log-previous-len";
const HEADER_LOG_CURRENT_LEN: &str = "x-tako-log-current-len";
const HEADER_LOG_TRUNCATED: &str = "x-tako-log-truncated";

#[derive(Debug, thiserror::Error)]
pub(crate) enum ManagementError {
    #[error("{0}")]
    Message(String),
    /// No response from the target. Never substitute a cached result for
    /// a server refusal, a local permissions error or an invalid response.
    #[error("{0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeTarget {
    pub(crate) network: crate::config::LocalNetwork,
    pub(crate) server_id: tako_network::DeviceId,
    pub(crate) server_name: tako_network::DeviceName,
}

pub(crate) struct ManagementClient {
    http: reqwest::Client,
    deploy_http: reqwest::Client,
    identity: native::Identity,
    preflight_scope: Option<tako_network::ProjectEnv>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LogCursor {
    pub(crate) previous: u64,
    pub(crate) current: u64,
}

#[derive(Debug)]
pub(crate) struct LogFetch {
    pub(crate) bytes: bytes::Bytes,
    pub(crate) cursor: LogCursor,
    pub(crate) previous_len: u64,
    pub(crate) current_len: u64,
    pub(crate) truncated: bool,
}

impl ManagementClient {
    pub(crate) async fn for_server(
        server: &crate::config::ServerEntry,
    ) -> Result<Self, ManagementError> {
        let target = server.native.as_ref().ok_or_else(|| {
            ManagementError::Message("Server is not an active native network member".into())
        })?;
        Self::for_target(target).await
    }

    pub(crate) async fn for_target(target: &NativeTarget) -> Result<Self, ManagementError> {
        let identity = native::Identity::load(target)?;
        Ok(Self {
            http: identity.client(MANAGEMENT_RPC_TIMEOUT)?,
            deploy_http: identity.client(MANAGEMENT_DEPLOY_RPC_TIMEOUT)?,
            identity,
            preflight_scope: None,
        })
    }

    pub(crate) fn set_preflight_scope(&mut self, app: &str) -> Result<(), ManagementError> {
        self.preflight_scope = Some(native::scope(app)?);
        Ok(())
    }

    pub(crate) fn can_manage_server(&self) -> bool {
        self.identity.permissions.is_full()
    }

    pub(crate) fn scoped_apps(&self) -> Option<Vec<String>> {
        self.identity
            .permissions
            .deploy_scopes()
            .map(|scopes| scopes.iter().map(ToString::to_string).collect())
    }

    fn request(
        &self,
        http: &reqwest::Client,
        endpoint: &str,
        headers: reqwest::header::HeaderMap,
    ) -> reqwest::RequestBuilder {
        http.post(self.identity.url(endpoint)).headers(headers)
    }

    pub(crate) fn log_fetch_limit(&self, requested: usize) -> usize {
        requested.min(native::MAX_LOG_BYTES)
    }

    pub(crate) async fn send(&mut self, command: &Command) -> Result<Response, ManagementError> {
        let body = serde_json::to_vec(command)
            .map_err(|error| ManagementError::Message(error.to_string()))?;
        let action = native::rpc_action(command, &body, self.preflight_scope.as_ref())?;
        let headers = self.identity.headers(action)?;
        let timeout = management_rpc_timeout_for_command(command);
        let http = if timeout == MANAGEMENT_DEPLOY_RPC_TIMEOUT {
            &self.deploy_http
        } else {
            &self.http
        };
        let response = self
            .request(http, "rpc", headers)
            .timeout(timeout)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() || error.is_timeout() {
                    ManagementError::Unavailable(error.to_string())
                } else {
                    ManagementError::Message(error.to_string())
                }
            })?;
        parse_response(response).await
    }

    pub(crate) async fn upload_release_images(
        &mut self,
        app: &str,
        version: &str,
        mut upload: tako_compose::image_bundle::transfer::Upload,
    ) -> Result<Response, ManagementError> {
        use futures_util::{StreamExt, stream};
        use tokio_util::io::ReaderStream;
        let (upload, sha256) = tokio::task::spawn_blocking(move || {
            let sha256 = upload.sha256().map_err(|e| e.to_string())?;
            Ok::<_, String>((upload, sha256))
        })
        .await
        .map_err(|e| ManagementError::Message(e.to_string()))?
        .map_err(ManagementError::Message)?;
        let size = upload.size;
        let auth_body = tako_core::release_images_upload_auth_body(
            app,
            version,
            size,
            upload.expanded_size,
            &sha256,
        );
        let headers = self.identity.headers(ManagementAction::ReleaseImages {
            scope: Some(native::scope(app)?),
            sha256: hex::encode(Sha256::digest(&auth_body)),
        })?;
        let prefix = ReaderStream::new(std::io::Cursor::new(upload.header));
        let images = stream::iter(upload.images)
            .flat_map(|file| ReaderStream::with_capacity(file.into_reader(), 128 * 1024));
        let response = self
            .request(&self.deploy_http, "release-images", headers)
            .header(HEADER_UPLOAD_APP, app)
            .header(HEADER_UPLOAD_VERSION, version)
            .header(HEADER_UPLOAD_SIZE, size.to_string())
            .header(
                HEADER_UPLOAD_EXPANDED_SIZE,
                upload.expanded_size.to_string(),
            )
            .header(HEADER_UPLOAD_SHA256, sha256)
            .header("content-type", tako_core::RELEASE_IMAGES_MEDIA_TYPE)
            .header("content-length", size)
            .timeout(tako_core::release_images_upload_timeout(size) + MANAGEMENT_DEPLOY_RPC_TIMEOUT)
            .body(reqwest::Body::wrap_stream(prefix.chain(images)))
            .send()
            .await
            .map_err(|error| ManagementError::Message(error.to_string()))?;
        parse_response(response).await
    }

    pub(crate) async fn fetch_log_bytes(
        &mut self,
        app: &str,
        cursor: LogCursor,
        since_unix_secs: Option<i64>,
        max_bytes: usize,
    ) -> Result<LogFetch, ManagementError> {
        let max_bytes = self.log_fetch_limit(max_bytes);
        let auth_body = tako_core::logs_request_auth_body(
            app,
            cursor.previous,
            cursor.current,
            since_unix_secs,
            max_bytes,
        );
        let headers = self.identity.headers(ManagementAction::Logs {
            scope: Some(native::scope(app)?),
            sha256: hex::encode(Sha256::digest(&auth_body)),
        })?;
        let mut request = self
            .request(&self.http, "logs", headers)
            .header(HEADER_LOG_APP, app)
            .header(HEADER_LOG_PREVIOUS_OFFSET, cursor.previous.to_string())
            .header(HEADER_LOG_CURRENT_OFFSET, cursor.current.to_string())
            .header(HEADER_LOG_MAX_BYTES, max_bytes.to_string());
        if let Some(since_unix_secs) = since_unix_secs {
            request = request.header(HEADER_LOG_SINCE_UNIX_SECS, since_unix_secs.to_string());
        }
        let response = request
            .send()
            .await
            .map_err(|error| ManagementError::Message(error.to_string()))?;
        parse_log_fetch(response).await
    }
}

fn management_rpc_timeout_for_command(command: &Command) -> Duration {
    match command {
        // Restore downloads a checkpoint and seeds a new archive. Each
        // transfer can take 30 minutes. Match the management relay budget.
        Command::RestoreDatabase { .. } => Duration::from_secs(4000),
        Command::DrainServer { timeout_seconds } => {
            Duration::from_secs((*timeout_seconds).min(3600) + 30)
        }
        Command::ResumeServer
        | Command::PrepareReleaseUpload { .. }
        | Command::PrepareRelease { .. }
        | Command::PrepareDeploy { .. }
        | Command::CleanupPreparedDeploy { .. }
        | Command::CleanupRelease { .. }
        | Command::FinalizeRelease { .. }
        | Command::RunRelease { .. }
        | Command::Deploy { .. }
        | Command::Scale { .. }
        | Command::Start { .. }
        | Command::Stop { .. }
        | Command::Delete { .. }
        | Command::Rollback { .. }
        | Command::StageRollback { .. }
        // A server waits for a pinned secret snapshot to replicate to it.
        | Command::SecretsDigest { .. }
        // Snapshots, restores, transfers, and queries can outlast a probe.
        | Command::CreateBroker | Command::BrokerStatus | Command::ReserveDatabase { .. } | Command::CreateDatabase { .. }
        | Command::DeleteDatabase { .. }
        | Command::DeleteOrphanedKv { .. }
        | Command::FenceDatabase { .. }
        | Command::ConfigureDatabaseBackup { .. }
        | Command::GrantDatabases { .. }
        | Command::SnapshotDatabase { .. }
        | Command::ListDatabaseSnapshots { .. }
        | Command::QueryDatabase { .. }
        | Command::QueryKv { .. }
        | Command::MigrateDatabase { .. }
        | Command::ResetDatabase { .. }
        | Command::BeginDatabaseImport { .. }
        | Command::DatabaseImportChunk { .. }
        | Command::FinishDatabaseImport { .. }
        | Command::BeginDatabaseExport { .. }
        | Command::DatabaseExportChunk { .. }
        | Command::FinishDatabaseExport { .. } => MANAGEMENT_DEPLOY_RPC_TIMEOUT,
        Command::Hello { .. }
        | Command::ServerInfo
        | Command::List
        | Command::ServiceInventory
        | Command::Routes
        | Command::EnterUpgrading { .. }
        | Command::ExitUpgrading { .. }
        | Command::InjectChallengeToken { .. }
        | Command::CheckDeploySpace { .. }
        | Command::DatabaseStatus { .. }
        | Command::Status { .. }
        | Command::ListReleases { .. }
        | Command::GetSecretsHash { .. }
        | Command::EnqueueRun { .. }
        | Command::Signal { .. }
        | Command::ListWorkflowRuns { .. }
        | Command::GetWorkflowRun { .. }
        | Command::RetryWorkflowRun { .. }
        | Command::CancelWorkflowRun { .. }
        | Command::RegisterSchedules { .. }
        | Command::ClaimRun { .. }
        | Command::HeartbeatRun { .. }
        | Command::SaveStep { .. }
        | Command::GetRunResult { .. }
        | Command::CompleteRun { .. }
        | Command::CancelRun { .. }
        | Command::FailRun { .. }
        | Command::DeferRun { .. }
        | Command::WaitForEvent { .. }
        | Command::WaitForRun { .. }
        | Command::NetworkCall { .. }
        | Command::Cache { .. }
        | Command::Kv { .. }
        | Command::ChannelPublish { .. }
        | Command::ChannelClose { .. } => MANAGEMENT_RPC_TIMEOUT,
    }
}

async fn parse_response(response: reqwest::Response) -> Result<Response, ManagementError> {
    let body = response
        .bytes()
        .await
        .map_err(|error| ManagementError::Message(error.to_string()))?;

    serde_json::from_slice::<Response>(&body).map_err(|error| {
        ManagementError::Message(format!("Remote management returned invalid JSON: {error}"))
    })
}

async fn parse_log_fetch(response: reqwest::Response) -> Result<LogFetch, ManagementError> {
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .bytes()
        .await
        .map_err(|error| ManagementError::Message(error.to_string()))?;

    if !status.is_success() {
        let parsed = serde_json::from_slice::<Response>(&body).map_err(|error| {
            ManagementError::Message(format!(
                "Remote management returned invalid error JSON: {error}"
            ))
        })?;
        return Err(ManagementError::Message(
            parsed
                .error_message()
                .unwrap_or("remote log request failed")
                .to_string(),
        ));
    }

    Ok(LogFetch {
        bytes: body,
        cursor: LogCursor {
            previous: response_u64_header(&headers, HEADER_LOG_PREVIOUS_OFFSET)?,
            current: response_u64_header(&headers, HEADER_LOG_CURRENT_OFFSET)?,
        },
        previous_len: response_u64_header(&headers, HEADER_LOG_PREVIOUS_LEN)?,
        current_len: response_u64_header(&headers, HEADER_LOG_CURRENT_LEN)?,
        truncated: response_bool_header(&headers, HEADER_LOG_TRUNCATED)?,
    })
}

fn response_u64_header(
    headers: &reqwest::header::HeaderMap,
    name: &'static str,
) -> Result<u64, ManagementError> {
    let value = headers
        .get(name)
        .ok_or_else(|| ManagementError::Message(format!("Remote log response missing {name}")))?;
    let value = value
        .to_str()
        .map_err(|_| ManagementError::Message(format!("Remote log response has invalid {name}")))?;
    value
        .parse::<u64>()
        .map_err(|_| ManagementError::Message(format!("Remote log response has invalid {name}")))
}

fn response_bool_header(
    headers: &reqwest::header::HeaderMap,
    name: &'static str,
) -> Result<bool, ManagementError> {
    let value = headers
        .get(name)
        .ok_or_else(|| ManagementError::Message(format!("Remote log response missing {name}")))?;
    let value = value
        .to_str()
        .map_err(|_| ManagementError::Message(format!("Remote log response has invalid {name}")))?;
    value
        .parse::<bool>()
        .map_err(|_| ManagementError::Message(format!("Remote log response has invalid {name}")))
}

pub(crate) fn parse_ok_data<T>(response: Response, context: &str) -> Result<T, ManagementError>
where
    T: serde::de::DeserializeOwned,
{
    match response {
        Response::Ok { data } => serde_json::from_value(data).map_err(|error| {
            ManagementError::Message(format!(
                "Invalid remote management {context} response: {error}"
            ))
        }),
        Response::Error { message, .. } => Err(ManagementError::Message(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_lifecycle_commands_use_long_rpc_timeout() {
        assert_eq!(
            management_rpc_timeout_for_command(&Command::PrepareReleaseUpload {
                app: "demo/production".into(),
                version: "v1".into(),
            }),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
        assert_eq!(
            management_rpc_timeout_for_command(&Command::Stop {
                app: "demo/production".into(),
                service: None,
            }),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
        assert_eq!(
            management_rpc_timeout_for_command(&Command::Scale {
                app: "demo/production".into(),
                instances: Some(5),
                service: Some("web".into()),
                reset: false,
            }),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
        assert_eq!(
            management_rpc_timeout_for_command(&Command::PrepareRelease {
                app: "demo".to_string(),
                path: "/opt/tako/apps/demo/production/releases/v1".to_string(),
                secrets_digest: None,
            }),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
        assert_eq!(
            management_rpc_timeout_for_command(&Command::Deploy {
                app: "demo".to_string(),
                version: "v1".to_string(),
                path: "/opt/tako/apps/demo/production/releases/v1".to_string(),
                routes: vec!["demo.tako.sh".to_string()],
                source_ip: tako_core::SourceIpMode::Direct,
                secrets_digest: None,
                storages: None,
                databases: None,
                ssl: tako_core::SslBinding::default(),
            }),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
    }

    #[test]
    fn restore_allows_both_checkpoint_transfers() {
        let command = Command::RestoreDatabase {
            name: "shop".into(),
            target: tako_core::DatabaseRestoreTarget::Latest,
            backup_key_base64: None,
        };
        assert!(management_rpc_timeout_for_command(&command) > Duration::from_secs(60 * 60));
    }

    #[test]
    fn drain_timeout_includes_cleanup_margin_and_resume_uses_deploy_timeout() {
        for (timeout_seconds, expected) in [(0, 30), (30, 60), (3600, 3630), (u64::MAX, 3630)] {
            assert_eq!(
                management_rpc_timeout_for_command(&Command::DrainServer { timeout_seconds }),
                Duration::from_secs(expected)
            );
        }
        assert_eq!(
            management_rpc_timeout_for_command(&Command::ResumeServer),
            MANAGEMENT_DEPLOY_RPC_TIMEOUT
        );
    }

    #[test]
    fn quick_management_commands_keep_short_rpc_timeout() {
        assert_eq!(
            management_rpc_timeout_for_command(&Command::Hello {
                protocol_version: tako_core::PROTOCOL_VERSION,
            }),
            MANAGEMENT_RPC_TIMEOUT
        );
    }

    #[test]
    fn parse_ok_data_extracts_typed_data() {
        let response = Response::ok(HelloResponse {
            protocol_version: tako_core::PROTOCOL_VERSION,
            server_version: "0.0.0".to_string(),
            capabilities: vec!["server_runtime_info".to_string()],
            server_identity: Some("SHA256:test".to_string()),
        });

        let parsed: HelloResponse = parse_ok_data(response, "hello").unwrap();

        assert_eq!(parsed.server_identity.as_deref(), Some("SHA256:test"));
    }

    #[test]
    fn parse_ok_data_surfaces_management_errors() {
        let err =
            parse_ok_data::<HelloResponse>(Response::error("management auth required"), "hello")
                .unwrap_err();

        assert!(err.to_string().contains("management auth required"));
    }

    #[tokio::test]
    async fn for_server_requires_native_membership() {
        let server = crate::config::ServerEntry::default();
        assert!(ManagementClient::for_server(&server).await.is_err());
    }
}
