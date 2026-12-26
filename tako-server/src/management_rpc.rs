use std::sync::Arc;

use bytes::Bytes;
use http_body_util::Full;
use hyper::StatusCode;
use hyper::{Response, header};
use tako_core::Command;

use crate::ServerState;

const HEADER_LOG_PREVIOUS_OFFSET: &str = "x-tako-log-previous-offset";
const HEADER_LOG_CURRENT_OFFSET: &str = "x-tako-log-current-offset";
const HEADER_LOG_PREVIOUS_LEN: &str = "x-tako-log-previous-len";
const HEADER_LOG_CURRENT_LEN: &str = "x-tako-log-current-len";
const HEADER_LOG_TRUNCATED: &str = "x-tako-log-truncated";

type ResponseBody = Full<Bytes>;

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

pub(crate) fn json_response(
    status: StatusCode,
    value: &impl serde::Serialize,
) -> Response<ResponseBody> {
    match serde_json::to_vec(value) {
        Ok(body) => Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Full::new(Bytes::from(body)))
            .expect("management HTTP response should build"),
        Err(error) => {
            tracing::error!(%error, "Failed to serialize management HTTP response");
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store")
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
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store")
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
        let app = state
            .project_manager
            .register_project(crate::instances::ProjectConfig {
                name: "disconnect".into(),
                environment: "production".into(),
                ..Default::default()
            });
        app.set_state(crate::socket::ProjectState::Running);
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
            while app.state() != crate::socket::ProjectState::Stopped {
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
    async fn rpc_handles_hello_probe() {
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
    async fn rpc_handles_server_info_probe() {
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
