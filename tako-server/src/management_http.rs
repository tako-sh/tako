use std::convert::Infallible;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::http::StatusCode;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use tako_core::Command;
use tokio::net::TcpListener;

use crate::ServerState;
use crate::management_auth::{ManagementAuthState, verify_signed_request};

pub(crate) const MANAGEMENT_PORT: u16 = 9844;
const MAX_RPC_BODY_BYTES: usize = 1024 * 1024;
const HEADER_LOG_APP: &str = "x-tako-app";
const HEADER_LOG_PREVIOUS_OFFSET: &str = "x-tako-log-previous-offset";
const HEADER_LOG_CURRENT_OFFSET: &str = "x-tako-log-current-offset";
const HEADER_LOG_SINCE_UNIX_SECS: &str = "x-tako-log-since-unix-secs";
const HEADER_LOG_MAX_BYTES: &str = "x-tako-log-max-bytes";
const HEADER_LOG_PREVIOUS_LEN: &str = "x-tako-log-previous-len";
const HEADER_LOG_CURRENT_LEN: &str = "x-tako-log-current-len";
const HEADER_LOG_TRUNCATED: &str = "x-tako-log-truncated";

type ResponseBody = Full<Bytes>;

pub(crate) async fn serve(
    host: String,
    state: Arc<ServerState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener =
        bind_listener_with_retry(host.as_str(), MANAGEMENT_PORT, Duration::from_millis(250))
            .await?;
    let local_addr = listener.local_addr()?;
    let auth_state = Arc::new(ManagementAuthState::default());
    tracing::info!(%local_addr, "Remote management HTTP listening");

    loop {
        let (stream, peer_addr) = listener.accept().await?;
        let io = TokioIo::new(stream);
        let state = state.clone();
        let auth_state = auth_state.clone();

        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = state.clone();
                let auth_state = auth_state.clone();
                async move {
                    Ok::<_, Infallible>(handle_request(request, state, auth_state, peer_addr).await)
                }
            });

            // Bound how long a peer may dribble headers (or sit idle between
            // keep-alive requests) — this port is reachable over the network.
            let result = http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .serve_connection(io, service)
                .await;
            if let Err(error) = result {
                tracing::debug!(%peer_addr, %error, "Management HTTP connection ended");
            }
        });
    }
}

async fn bind_listener_with_retry(
    host: &str,
    port: u16,
    retry_delay: Duration,
) -> std::io::Result<TcpListener> {
    let mut logged_addr_in_use = false;

    loop {
        match TcpListener::bind((host, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                if !logged_addr_in_use {
                    tracing::warn!(
                        host = %host,
                        port,
                        "Remote management HTTP port is still in use; retrying"
                    );
                    logged_addr_in_use = true;
                }
                tokio::time::sleep(retry_delay).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn handle_request(
    request: Request<Incoming>,
    state: Arc<ServerState>,
    auth_state: Arc<ManagementAuthState>,
    peer_addr: SocketAddr,
) -> Response<ResponseBody> {
    if request.method() == Method::POST && request.uri().path() == "/logs" {
        return handle_logs(request, state, auth_state).await;
    }

    if request.method() != Method::POST || request.uri().path() != "/rpc" {
        return json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "status": "error", "message": "not found" }),
        );
    }

    let (parts, body) = request.into_parts();
    let collected = match Limited::new(body, MAX_RPC_BODY_BYTES).collect().await {
        Ok(collected) => collected,
        Err(error) if error.is::<LengthLimitError>() => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &serde_json::json!({ "status": "error", "message": "request body too large" }),
            );
        }
        Err(error) => {
            tracing::debug!(%peer_addr, %error, "Failed to read management RPC body");
            return json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "status": "error", "message": "invalid request body" }),
            );
        }
    };
    let body = collected.to_bytes();

    let command = match serde_json::from_slice::<Command>(&body) {
        Ok(command) => command,
        Err(error) => {
            tracing::debug!(%peer_addr, %error, "Invalid management RPC JSON");
            return json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "status": "error", "message": "invalid command" }),
            );
        }
    };

    if !command_is_public_probe(&command)
        && let Err(error) = verify_signed_request(
            &state.runtime_config().data_dir,
            &auth_state,
            &parts.headers,
            &body,
        )
    {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &tako_core::Response::error(error.to_string()),
        );
    }

    let response = handle_rpc_command(state, command).await;
    let status = if response.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_response(status, &response)
}

async fn handle_logs(
    request: Request<Incoming>,
    state: Arc<ServerState>,
    auth_state: Arc<ManagementAuthState>,
) -> Response<ResponseBody> {
    let (parts, _body) = request.into_parts();
    let app = match required_header(&parts.headers, HEADER_LOG_APP) {
        Ok(value) => value.to_string(),
        Err(error) => return header_error_response(error),
    };
    let previous_offset = match required_header(&parts.headers, HEADER_LOG_PREVIOUS_OFFSET)
        .and_then(|value| parse_u64_header(HEADER_LOG_PREVIOUS_OFFSET, value))
    {
        Ok(value) => value,
        Err(error) => return header_error_response(error),
    };
    let current_offset = match required_header(&parts.headers, HEADER_LOG_CURRENT_OFFSET)
        .and_then(|value| parse_u64_header(HEADER_LOG_CURRENT_OFFSET, value))
    {
        Ok(value) => value,
        Err(error) => return header_error_response(error),
    };
    let max_bytes = match required_header(&parts.headers, HEADER_LOG_MAX_BYTES)
        .and_then(|value| parse_usize_header(HEADER_LOG_MAX_BYTES, value))
    {
        Ok(value) => value,
        Err(error) => return header_error_response(error),
    };
    let since_unix_secs = match optional_i64_header(&parts.headers, HEADER_LOG_SINCE_UNIX_SECS) {
        Ok(value) => value,
        Err(error) => return header_error_response(error),
    };

    let auth_body = tako_core::logs_request_auth_body(
        &app,
        previous_offset,
        current_offset,
        since_unix_secs,
        max_bytes,
    );
    if let Err(error) = verify_signed_request(
        &state.runtime_config().data_dir,
        &auth_state,
        &parts.headers,
        &auth_body,
    ) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &tako_core::Response::error(error.to_string()),
        );
    }

    match state.read_logs(
        &app,
        previous_offset,
        current_offset,
        since_unix_secs,
        max_bytes,
    ) {
        Ok(logs) => log_bytes_response(StatusCode::OK, logs),
        Err(error) => json_response(StatusCode::BAD_REQUEST, &tako_core::Response::error(error)),
    }
}

fn required_header<'a>(
    headers: &'a hyper::HeaderMap,
    name: &'static str,
) -> Result<&'a str, HeaderParseError> {
    let Some(value) = headers.get(name) else {
        return Err(HeaderParseError::Missing(name));
    };
    let Ok(value) = value.to_str() else {
        return Err(HeaderParseError::Invalid(name));
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(HeaderParseError::Empty(name));
    }
    Ok(value)
}

fn parse_u64_header(name: &'static str, value: &str) -> Result<u64, HeaderParseError> {
    value
        .parse::<u64>()
        .map_err(|_| HeaderParseError::Invalid(name))
}

fn parse_usize_header(name: &'static str, value: &str) -> Result<usize, HeaderParseError> {
    value
        .parse::<usize>()
        .map_err(|_| HeaderParseError::Invalid(name))
}

fn optional_i64_header(
    headers: &hyper::HeaderMap,
    name: &'static str,
) -> Result<Option<i64>, HeaderParseError> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let Ok(value) = value.to_str() else {
        return Err(HeaderParseError::Invalid(name));
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<i64>()
        .map(Some)
        .map_err(|_| HeaderParseError::Invalid(name))
}

enum HeaderParseError {
    Missing(&'static str),
    Invalid(&'static str),
    Empty(&'static str),
}

fn header_error_response(error: HeaderParseError) -> Response<ResponseBody> {
    let message = match error {
        HeaderParseError::Missing(name) => format!("missing {name} header"),
        HeaderParseError::Invalid(name) => format!("invalid {name} header"),
        HeaderParseError::Empty(name) => format!("empty {name} header"),
    };
    json_response(
        StatusCode::BAD_REQUEST,
        &tako_core::Response::error(message),
    )
}

pub(crate) async fn management_guard<'a>(
    state: &'a ServerState,
    command: &Command,
) -> Result<Option<tokio::sync::MutexGuard<'a, ()>>, tako_core::Response> {
    use crate::operations::{ManagementLock, command_policy};
    let (lock, _) = command_policy(command);
    match lock {
        ManagementLock::Skip => Ok(None),
        ManagementLock::Wait => Ok(Some(state.management_lock.lock().await)),
        // An accepted task outlives its socket. Never queue upgrade entry
        // behind a release hook that can outlast the caller's deadline.
        ManagementLock::Try => state.management_lock.try_lock().map(Some).map_err(|_| {
            tako_core::Response::error(
                "Server is busy with a management operation. Retry the upgrade later.",
            )
        }),
    }
}

pub(crate) async fn handle_rpc_command(
    state: Arc<ServerState>,
    command: Command,
) -> tako_core::Response {
    match tokio::spawn(async move {
        if let Command::DrainServer { timeout_seconds } = &command {
            return state.drain_server_before_management(*timeout_seconds).await;
        }
        let _guard = match management_guard(&state, &command).await {
            Ok(guard) => guard,
            Err(response) => return response,
        };
        state.handle_command(command).await
    })
    .await
    {
        Ok(response) => response,
        Err(_) => tako_core::Response::error("Management operation failed"),
    }
}

fn command_is_public_probe(command: &Command) -> bool {
    matches!(command, Command::Hello { .. } | Command::ServerInfo)
}

pub(crate) fn json_response(
    status: StatusCode,
    value: &impl serde::Serialize,
) -> Response<ResponseBody> {
    match serde_json::to_vec(value) {
        Ok(body) => Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .header("cache-control", "no-store")
            .body(Full::new(Bytes::from(body)))
            .expect("management HTTP response should build"),
        Err(error) => {
            tracing::error!(%error, "Failed to serialize management HTTP response");
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header("content-type", "application/json")
                .header("cache-control", "no-store")
                .body(Full::new(Bytes::from_static(
                    br#"{"status":"error","message":"internal server error"}"#,
                )))
                .expect("management HTTP error response should build")
        }
    }
}

pub(crate) fn log_bytes_response(
    status: StatusCode,
    logs: crate::operations::logs::LogRead,
) -> Response<ResponseBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/octet-stream")
        .header("cache-control", "no-store")
        .header(HEADER_LOG_PREVIOUS_OFFSET, logs.previous_offset.to_string())
        .header(HEADER_LOG_CURRENT_OFFSET, logs.current_offset.to_string())
        .header(HEADER_LOG_PREVIOUS_LEN, logs.previous_len.to_string())
        .header(HEADER_LOG_CURRENT_LEN, logs.current_len.to_string())
        .header(HEADER_LOG_TRUNCATED, logs.truncated.to_string())
        .body(Full::new(Bytes::from(logs.bytes)))
        .expect("management HTTP log response should build")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::{CertManager, CertManagerConfig};
    use parking_lot::RwLock;
    use std::collections::HashMap;
    use std::time::Duration;
    use tako_core::PROTOCOL_VERSION;
    use tempfile::TempDir;

    fn empty_challenge_tokens() -> crate::tls::ChallengeTokens {
        Arc::new(RwLock::new(HashMap::new()))
    }

    fn test_state() -> Arc<ServerState> {
        std::thread::spawn(|| {
            let temp = TempDir::new().expect("tempdir");
            let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
                cert_dir: temp.path().join("certs"),
                ..Default::default()
            }));
            let runtime = crate::ServerRuntimeConfig {
                server_identity: Some("SHA256:testidentity".to_string()),
                ..crate::ServerRuntimeConfig::for_defaults(temp.path().to_path_buf())
            };

            Arc::new(
                ServerState::new_with_runtime(
                    temp.path().to_path_buf(),
                    cert_manager,
                    None,
                    empty_challenge_tokens(),
                    runtime,
                )
                .expect("server state"),
            )
        })
        .join()
        .expect("state fixture thread")
    }

    #[tokio::test]
    async fn client_disconnect_does_not_cancel_an_accepted_lifecycle_operation() {
        let state = test_state();
        let app = state.app_manager.register_app(crate::instances::AppConfig {
            name: "disconnect".into(),
            environment: "production".into(),
            ..Default::default()
        });
        app.set_state(crate::socket::AppState::Running);
        let lock = state.get_deploy_lock("disconnect/production").await;
        let guard = lock.lock().await;
        let request = tokio::spawn(handle_rpc_command(
            state.clone(),
            Command::Stop {
                app: "disconnect/production".into(),
                service: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            // The operation has cloned the app lock and is waiting to mutate it.
            while Arc::strong_count(&lock) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(state.management_lock.try_lock().is_err());
        request.abort();
        let _ = request.await;
        assert!(state.management_lock.try_lock().is_err());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.state() != crate::socket::AppState::Stopped {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn busy_upgrade_cannot_enter_after_the_caller_times_out() {
        let state = test_state();
        let release_hook = state.management_lock.lock().await;
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            handle_rpc_command(
                state.clone(),
                Command::EnterUpgrading {
                    owner: "abandoned".into(),
                },
            ),
        )
        .await
        .expect("upgrade must not queue behind a release hook");
        assert!(
            matches!(response, tako_core::Response::Error { message, .. } if message.contains("busy"))
        );
        drop(release_hook);
        let _guard = state.management_lock.lock().await;
        assert_eq!(state.state_store.upgrade_lock_owner().unwrap(), None);
        assert_eq!(
            state.runtime_info().await.mode,
            tako_core::UpgradeMode::Normal
        );
    }

    #[tokio::test]
    async fn read_only_commands_answer_while_the_management_lock_is_held() {
        let state = test_state();
        let _deploying = state.management_lock.lock().await;
        for command in [Command::List, Command::ServerInfo, Command::Routes] {
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                handle_rpc_command(state.clone(), command),
            )
            .await
            .expect("inspection must not queue behind lifecycle work");
            assert!(matches!(response, tako_core::Response::Ok { .. }));
        }
    }

    #[tokio::test]
    async fn database_work_bypasses_the_global_lock_but_stops_serialize() {
        use futures_util::FutureExt;
        let state = test_state();
        let deploying = state.management_lock.lock().await;
        for app in [None, Some("shop/production".to_owned())] {
            let migrate = Command::MigrateDatabase {
                name: "orders".into(),
                owner: "shop".into(),
                migrations: vec![],
                dry_run: false,
                app,
            };
            assert!(matches!(
                management_guard(&state, &migrate).now_or_never(),
                Some(Ok(None))
            ));
        }
        for service in [None, Some("web".to_owned())] {
            let stop = Command::Stop {
                app: "shop/production".into(),
                service,
            };
            assert!(management_guard(&state, &stop).now_or_never().is_none());
        }
        drop(deploying);
    }

    #[tokio::test]
    async fn rpc_allows_hello_probe_without_management_auth() {
        let response = handle_rpc_command(
            test_state(),
            Command::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .await;

        let tako_core::Response::Ok { data } = response else {
            panic!("expected hello ok response");
        };
        assert_eq!(
            data.get("server_identity")
                .and_then(serde_json::Value::as_str),
            Some("SHA256:testidentity")
        );
    }

    #[tokio::test]
    async fn rpc_allows_server_info_probe_without_management_auth() {
        let response = handle_rpc_command(test_state(), Command::ServerInfo).await;

        let tako_core::Response::Ok { data } = response else {
            panic!("expected server info ok response");
        };
        assert_eq!(
            data.get("server_identity")
                .and_then(serde_json::Value::as_str),
            Some("SHA256:testidentity")
        );
    }

    #[tokio::test]
    async fn bind_listener_retries_until_reload_port_is_released() {
        let occupied = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind occupied listener");
        let port = occupied.local_addr().expect("occupied addr").port();

        let bind_task = tokio::spawn(bind_listener_with_retry(
            "127.0.0.1",
            port,
            Duration::from_millis(10),
        ));

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !bind_task.is_finished(),
            "bind should wait while the old reload process still owns the port"
        );

        drop(occupied);

        let listener = tokio::time::timeout(Duration::from_secs(1), bind_task)
            .await
            .expect("bind retry should complete")
            .expect("bind task should not panic")
            .expect("bind retry should succeed");
        assert_eq!(listener.local_addr().expect("new addr").port(), port);
    }

    #[test]
    fn rpc_treats_non_probe_commands_as_private() {
        assert!(!command_is_public_probe(&Command::List));
    }

    #[tokio::test]
    async fn rpc_allows_hello_mismatch_to_return_protocol_error() {
        let response = handle_rpc_command(
            test_state(),
            Command::Hello {
                protocol_version: 999,
            },
        )
        .await;

        assert!(
            response
                .error_message()
                .is_some_and(|message| message.contains("Protocol version mismatch"))
        );
    }
}
