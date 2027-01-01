use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::ServerState;
use crate::instances::{HealthChecker, HealthConfig, Project, ProjectManager};
use crate::runtime_events::{
    handle_health_event, handle_idle_event, handle_instance_event, reconcile_instances,
};
use crate::scaling::{IdleConfig, IdleMonitor};
use crate::socket::SocketServer;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

pub(super) fn spawn_instance_event_bridge(rt: &Runtime, state: Arc<ServerState>) {
    if let Some(mut event_rx) = state.project_manager().take_event_receiver() {
        let state_clone = state.clone();
        rt.spawn(async move {
            while let Some(event) = event_rx.recv().await {
                handle_instance_event(&state_clone, event).await;
            }
        });
    }
}

/// Promotion or a quick delete and redeploy may replace an app under the
/// same name between ticks. Move both monitors to the new registry object.
async fn monitor_apps(
    manager: Arc<ProjectManager>,
    start: impl Fn(Arc<Project>) -> tokio::task::JoinHandle<()>,
) {
    let mut tasks: HashMap<String, (Arc<Project>, tokio::task::JoinHandle<()>)> = HashMap::new();
    loop {
        tasks.retain(|name, (previous, task)| {
            if manager
                .get_project(name)
                .is_some_and(|current| Arc::ptr_eq(previous, &current))
                && !task.is_finished()
            {
                true
            } else {
                task.abort();
                false
            }
        });
        for name in manager.list_projects() {
            if !tasks.contains_key(&name)
                && let Some(app) = manager.get_project(&name)
            {
                let task = start(app.clone());
                tasks.insert(name, (app, task));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(super) fn spawn_health_monitoring(rt: &Runtime, state: Arc<ServerState>) {
    let (health_event_tx, mut health_event_rx) = mpsc::channel(256);
    let health_checker = Arc::new(HealthChecker::new(HealthConfig::default(), health_event_tx));
    rt.spawn(monitor_apps(state.project_manager(), move |app| {
        let monitor = health_checker.clone();
        tokio::spawn(async move { monitor.monitor_app(app).await })
    }));

    let health_state = state.clone();
    rt.spawn(async move {
        while let Some(event) = health_event_rx.recv().await {
            handle_health_event(&health_state, event).await;
        }
    });
}

/// Health events are edge-triggered and handled by one serial consumer. This
/// periodic pass repairs whatever they left behind, one task per app.
pub(super) fn spawn_instance_reconcile(rt: &Runtime, state: Arc<ServerState>) {
    if state
        .runtime_config()
        .data_dir
        .join("native-network.json")
        .is_file()
    {
        let images = state.clone();
        rt.spawn(async move {
            // Stagger agents after a network restart. A failed run can always
            // retry from durable manifests, including after process death.
            let jitter = getrandom::u32().unwrap_or_default() % 3600;
            tokio::time::sleep(Duration::from_secs(60 + u64::from(jitter))).await;
            loop {
                match crate::network_storage::collect_images(&images).await {
                    Ok(0) => {}
                    Ok(deleted) => tracing::info!(deleted, "Collected unused image objects"),
                    Err(reason) => {
                        tracing::warn!(%reason, "Remote image collection deferred");
                        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
                        continue;
                    }
                }
                tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            }
        });
    }
    let cleanup_state = state.clone();
    rt.spawn(async move {
        let mut pressure = false;
        let mut ticks = tokio::time::interval(Duration::from_secs(60));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            // Preparation spans several RPCs; its persistent pending marker pins
            // staged releases between commands and across server restarts.
            let disk = crate::host_stats::disk_stats(&cleanup_state.runtime_config().data_dir);
            pressure = crate::operations::release_disk_pressure(disk, pressure);
            cleanup_state.compact_inactive_releases(pressure).await;
            cleanup_state.reconcile_project_history().await;
        }
    });
    rt.spawn(async move {
        let mut ticks = tokio::time::interval(crate::runtime_events::INSTANCE_RECONCILE_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            // Recovery tasks run detached; a slow start must not hold the next tick.
            drop(reconcile_instances(&state, std::time::Instant::now()));
        }
    });
}

/// Workflow runtimes whose database did not answer at restore start once it
/// does.
pub(super) fn spawn_workflow_retries(rt: &Runtime, state: Arc<ServerState>) {
    rt.spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if !state.workflows_waiting.lock().is_empty() {
                state.retry_waiting_workflows().await;
            }
        }
    });
}

pub(super) fn spawn_idle_monitoring(rt: &Runtime, state: Arc<ServerState>) {
    let (idle_event_tx, mut idle_event_rx) = mpsc::channel(256);
    let idle_monitor = Arc::new(IdleMonitor::new(IdleConfig::default(), idle_event_tx));
    rt.spawn(monitor_apps(state.project_manager(), move |app| {
        let monitor = idle_monitor.clone();
        tokio::spawn(async move { monitor.monitor_app(app).await })
    }));

    let idle_state = state.clone();
    rt.spawn(async move {
        while let Some(event) = idle_event_rx.recv().await {
            handle_idle_event(&idle_state, event).await;
        }
    });
}

pub(super) fn spawn_management_socket(
    rt: &Runtime,
    state: Arc<ServerState>,
    socket_listener: std::os::unix::net::UnixListener,
    config: Option<&tako_network::NodeConfig>,
) {
    use crate::socket::{DirectoryAction, LocalRequest, Response};
    let identity = config.map(|c| (c.network.id.clone(), c.server_id.clone()));
    rt.spawn(async move {
        if let Err(e) = SocketServer::serve(socket_listener, move |cmd| {
            let state = state.clone();
            let identity = identity.clone();
            async move {
                match cmd {
                    LocalRequest::Command(command) => {
                        crate::management_rpc::handle_rpc_command(state, command).await
                    }
                    LocalRequest::Directory(request) => {
                        if identity != Some((request.network, request.server))
                            || state.is_draining()
                        {
                            return Response::error("network writer unavailable");
                        }
                        // Never acquire the management lock here. Its holder
                        // may itself be waiting for a local directory read.
                        let brokers = &state.databases.brokers;
                        match request.action {
                            DirectoryAction::Confirm(change) => match brokers.confirm(change).await
                            {
                                Ok(()) => Response::ok(()),
                                Err(error) => Response::error(error.to_string()),
                            },
                            DirectoryAction::RecordsSince(index) => Response::ok(
                                brokers
                                    .records_since(index)
                                    .as_ref()
                                    .map(|(at, records)| (*at, records.as_slice())),
                            ),
                        }
                    }
                }
            }
        })
        .await
        {
            tracing::error!("Socket server error: {}", e);
        }
    });
}
