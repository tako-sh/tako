use std::{cell::Cell, collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use http_body_util::Full;
use hyper::StatusCode;
use hyper::{Response, header};
use tako_core::Command;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

use crate::ServerState;

const HEADER_LOG_PREVIOUS_OFFSET: &str = "x-tako-log-previous-offset";
const HEADER_LOG_CURRENT_OFFSET: &str = "x-tako-log-current-offset";
const HEADER_LOG_PREVIOUS_LEN: &str = "x-tako-log-previous-len";
const HEADER_LOG_CURRENT_LEN: &str = "x-tako-log-current-len";
const HEADER_LOG_TRUNCATED: &str = "x-tako-log-truncated";

type ResponseBody = Full<Bytes>;

type Deployment = (String, String);
pub(crate) type ManagementGate = Mutex<Cutovers>;
type Guard = OwnedMutexGuard<Cutovers>;

/// A stalled cutover keeps the deployment lock. The command owns the only
/// receiver until it reacquires the global lock or its task is dropped.
#[derive(Default)]
pub(crate) struct Cutovers {
    waiting: BTreeMap<Deployment, watch::Sender<()>>,
}

impl Cutovers {
    fn pending(&mut self) -> Option<&watch::Sender<()>> {
        self.waiting.retain(|_, done| !done.is_closed());
        self.waiting.values().next()
    }

    pub(crate) fn idle(&mut self) -> bool {
        self.pending().is_none()
    }
}

/// Drain must wait for all admitted deployments without blocking their cleanup.
pub(crate) async fn exclusive(gate: &Arc<ManagementGate>) -> Guard {
    loop {
        let mut guard = gate.clone().lock_owned().await;
        let Some(done) = guard.pending().cloned() else {
            return guard;
        };
        drop(guard);
        done.closed().await;
    }
}

tokio::task_local! {
    // Scope the guard to this dispatch so only its own post-commit proxy
    // wait can yield it. Other tasks cannot release a command's lock.
    static DEPLOYMENT: Cell<Option<(Deployment, Guard)>>;
}

pub(crate) async fn guarded<T>(
    guard: Option<Guard>,
    command: Command,
    run: impl AsyncFnOnce(Command) -> T,
) -> T {
    if let Command::Deploy { app, .. }
    | Command::Rollback { app, .. }
    | Command::StageRollback { app, .. }
    | Command::Scale { app, .. }
    | Command::Start { app, .. }
    | Command::Stop { app, .. } = &command
        && let Some(guard) = guard
    {
        let key = crate::release::requested_deployment_identity(app);
        return DEPLOYMENT
            .scope(Cell::new(Some((key, guard))), run(command))
            .await;
    }
    run(command).await
}

pub(crate) async fn wait_for_cutover(ack: impl Future<Output = std::io::Result<()>>) {
    let Ok(Some((key, mut guard))) = DEPLOYMENT.try_with(Cell::take) else {
        let _ = ack.await;
        return;
    };
    let gate = OwnedMutexGuard::mutex(&guard).clone();
    let (wait, done) = watch::channel(());
    guard.waiting.insert(key.clone(), wait);
    drop(guard);
    let _ = ack.await;
    let mut guard = gate.lock_owned().await;
    guard.waiting.remove(&key);
    drop(done);
    DEPLOYMENT.with(|slot| slot.set(Some((key, guard))));
}

pub(crate) async fn management_guard(
    state: &ServerState,
    command: &Command,
) -> Result<Option<Guard>, tako_core::Response> {
    use crate::operations::{ManagementLock, command_policy};
    let (lock, _) = command_policy(command);
    let mut guard = match lock {
        ManagementLock::Skip => return Ok(None),
        ManagementLock::Wait => state.management_lock.clone().lock_owned().await,
        // An accepted task outlives its socket. Never queue upgrade entry
        // behind a release hook that can outlast the caller's deadline.
        ManagementLock::Try => state
            .management_lock
            .clone()
            .try_lock_owned()
            .map_err(|_| {
                tako_core::Response::error(
                    "Server is busy with a management operation. Retry the upgrade later.",
                )
            })?,
    };
    if let tako_core::CommandClass::Project {
        app,
        allow_internal: false,
    } = command.class()
    {
        let (name, environment) = crate::release::requested_deployment_identity(app);
        let deployment = tako_core::project_deployment_id(&name, &environment);
        if state.project_manager.spawner().restoring(&deployment) {
            return Err(tako_core::Response::error(
                "Project startup recovery is in progress.",
            ));
        }
    }
    if !guard.idle() {
        if matches!(
            command,
            Command::EnterUpgrading { .. } | Command::ResumeServer
        ) {
            return Err(tako_core::Response::error(
                "Server is busy waiting for proxy cutover.",
            ));
        }
        if let tako_core::CommandClass::Project {
            app,
            allow_internal: false,
        } = command.class()
            && guard
                .waiting
                .contains_key(&crate::release::requested_deployment_identity(app))
        {
            return Err(tako_core::Response::error(
                "Deployment is waiting for proxy cutover.",
            ));
        }
    }
    Ok(Some(guard))
}

pub(crate) async fn handle_rpc_command(
    state: Arc<ServerState>,
    command: Command,
) -> tako_core::Response {
    match tokio::spawn(async move {
        if let Command::DrainServer { timeout_seconds } = &command {
            return state.drain_server_before_management(*timeout_seconds).await;
        }
        let guard = match management_guard(&state, &command).await {
            Ok(guard) => guard,
            Err(response) => return response,
        };
        guarded(guard, command, async |cmd| state.handle_command(cmd).await).await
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

    #[tokio::test(start_paused = true)]
    async fn stalled_proxy_does_not_block_other_projects_or_allow_early_retirement() {
        use futures_util::FutureExt;
        let state = test_state();
        let pid = std::process::id() as i32;
        state.proxy_progress.refresh(pid, None, 0);
        let command = Command::Rollback {
            app: "shop/production".into(),
            version: "1".into(),
        };
        let guard = management_guard(&state, &command).await.unwrap();
        let cutover = guarded(guard, command, async |_| {
            state.proxy_progress.before_retirement().await;
            assert!(
                state.management_lock.try_lock().is_err(),
                "cleanup needs the lock"
            );
        });
        tokio::pin!(cutover);
        assert!(
            tokio::time::timeout(Duration::from_secs(6), &mut cutover)
                .await
                .is_err()
        );
        let stop = |app: &str| Command::Stop {
            app: app.into(),
            service: None,
        };
        assert!(management_guard(&state, &stop("shop")).await.is_err());
        assert!(
            management_guard(
                &state,
                &Command::EnterUpgrading {
                    owner: "test".into()
                }
            )
            .await
            .is_err()
        );
        assert!(exclusive(&state.management_lock).now_or_never().is_none());
        let other = management_guard(&state, &stop("shop/staging"))
            .await
            .unwrap()
            .unwrap();
        state
            .proxy_progress
            .refresh(pid, Some(std::time::Instant::now()), 0);
        assert!(cutover.as_mut().now_or_never().is_none());
        drop(other);
        cutover.await;
        assert!(state.management_lock.try_lock().unwrap().idle());
    }

    #[tokio::test]
    async fn interrupted_cutover_releases_waiting_drain() {
        use futures_util::FutureExt;
        let state = test_state();
        let command = Command::Rollback {
            app: "shop".into(),
            version: "1".into(),
        };
        let guard = management_guard(&state, &command).await.unwrap();
        let mut cutover = Box::pin(guarded(guard, command, async |_| {
            wait_for_cutover(std::future::pending()).await
        }));
        assert!(cutover.as_mut().now_or_never().is_none());
        let drain = exclusive(&state.management_lock);
        tokio::pin!(drain);
        assert!(drain.as_mut().now_or_never().is_none());
        drop(cutover);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), drain)
                .await
                .unwrap()
                .idle()
        );
    }

    #[tokio::test]
    async fn compose_lifecycle_cutovers_release_the_host_gate_while_the_proxy_is_stale() {
        use futures_util::FutureExt;
        let state = test_state();
        let commands = [
            Command::Scale {
                app: "shop".into(),
                instances: Some(2),
                service: Some("web".into()),
                reset: false,
            },
            Command::Start {
                app: "shop".into(),
                service: Some("web".into()),
            },
            Command::Stop {
                app: "shop".into(),
                service: None,
            },
        ];
        for command in commands {
            let guard = management_guard(&state, &command).await.unwrap();
            let mut cutover = Box::pin(guarded(guard, command, async |_| {
                wait_for_cutover(std::future::pending()).await;
            }));
            assert!(cutover.as_mut().now_or_never().is_none());
            let other = Command::Stop {
                app: "shop/staging".into(),
                service: None,
            };
            assert!(
                management_guard(&state, &other)
                    .now_or_never()
                    .unwrap()
                    .is_ok()
            );
            let same = Command::Stop {
                app: "shop/production".into(),
                service: None,
            };
            assert!(
                management_guard(&state, &same)
                    .now_or_never()
                    .unwrap()
                    .is_err()
            );
        }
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
