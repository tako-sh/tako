use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::process::{
    AppStartupCancelled, app_name_for, broadcast_app_status, broadcast_dev_event,
    cancel_app_startup, forward_child_log_line, kill_app_process, monitor_handoff_pid,
    push_scoped_log, push_user_action, spawn_and_monitor_app,
};
use crate::protocol::{self, Response};
use crate::route_pattern::split_route_pattern;
use crate::state::{self, RuntimeApp};
use crate::{advertised_https_port, app_short_host, default_hosts};

use super::super::state::State;

pub(super) struct RegisterAppArgs {
    pub(super) app_namespace: String,
    pub(super) config_file: String,
    pub(super) environment: String,
    pub(super) compose_default_host: Option<String>,
    pub(super) compose_base_host: Option<String>,
    pub(super) compose: Option<tako_core::compose::ComposeConfig>,
    pub(super) config_path: String,
    pub(super) project_dir: String,
    pub(super) app_name: String,
    pub(super) variant: Option<String>,
    pub(super) hosts: Vec<String>,
    pub(super) command: Vec<String>,
    pub(super) env: HashMap<String, String>,
    pub(super) secrets: HashMap<String, String>,
    pub(super) images: Box<tako_images::ImagesConfig>,
    pub(super) storages: HashMap<String, tako_core::StorageBinding>,
    pub(super) databases: HashMap<String, String>,
    pub(super) kv: HashMap<String, String>,
    pub(super) client_pid: Option<u32>,
    pub(super) readiness_failure_hint: Option<String>,
    pub(super) worker_command: Option<Vec<String>>,
    pub(super) workflow_retention_ms: Option<i64>,
}

/// What workflow workers of a dev app receive in their bootstrap envelope.
struct WorkerBindings {
    env: HashMap<String, String>,
    storages: HashMap<String, tako_core::StorageBinding>,
    secrets: HashMap<String, String>,
    databases: HashMap<String, tako_core::DatabaseConnection>,
    kv: HashMap<String, tako_core::KvConnection>,
}

// Call after locking the registration key. A rename claims both names until the old
// workflow runtime has stopped; ordering also handles simultaneous renames.
async fn lock_runtime_names(
    state: &Arc<Mutex<State>>,
    config_path: &str,
    new_name: Option<&str>,
) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    let old_name = state
        .lock()
        .unwrap()
        .apps
        .get(config_path)
        .map(|app| app.name.clone());
    let mut names: Vec<_> = old_name.as_deref().into_iter().chain(new_name).collect();
    names.sort_unstable();
    names.dedup();
    let mut guards = Vec::new();
    for name in names {
        guards.push(
            crate::compose::runtime_name_lock(state, name)
                .lock_owned()
                .await,
        );
    }
    guards
}

pub(super) async fn register_app(
    state: Arc<Mutex<State>>,
    args: RegisterAppArgs,
) -> Result<Response, Box<dyn std::error::Error + Send + Sync>> {
    let RegisterAppArgs {
        app_namespace,
        config_file,
        environment,
        compose,
        compose_default_host,
        compose_base_host,
        config_path,
        project_dir,
        app_name,
        variant,
        hosts,
        command,
        env,
        secrets,
        images,
        storages,
        databases,
        kv,
        client_pid,
        readiness_failure_hint,
        worker_command,
        workflow_retention_ms,
    } = args;

    let snapshot = secrets;
    let secrets = tako_core::bootstrap::project_secrets(&snapshot);
    cancel_app_startup(&state, &config_path);
    let lock = crate::compose::app_lock(&state, &config_path);
    let _guard = lock.lock().await;
    let app_name = sanitize_app_name(&app_name);
    // Clients disambiguate names from a snapshot. Serialize claims across config keys
    // so simultaneous starts cannot share a workflow/internal-call identity.
    let _name_guards = lock_runtime_names(&state, &config_path, Some(&app_name)).await;
    if state
        .lock()
        .unwrap()
        .apps
        .iter()
        .any(|(key, app)| key != &config_path && app.name == app_name)
    {
        return Ok(Response::Error {
            message: format!(
                "Dev app name '{app_name}' is already registered. Retry `tako dev` to select an available name."
            ),
        });
    }
    let compose = compose
        .map(|config| {
            let directory = Path::new(&project_dir)
                .canonicalize()
                .map_err(|e| e.to_string())?;
            let canonical_config = Path::new(&config_file)
                .canonicalize()
                .map_err(|e| e.to_string())?;
            // The CLI's resolved process environment includes secrets, with runtime-owned
            // names protected. Merge other SDK-only secrets without replacing those values.
            let mut compose_env = secrets.clone();
            compose_env.extend(env.clone());
            compose_env.insert("ENV".into(), environment.clone());
            let identity = if environment == "development" {
                format!(
                    "{}:{}",
                    canonical_config.display(),
                    variant.as_deref().unwrap_or_default()
                )
            } else {
                format!(
                    "{}:{environment}:{}",
                    canonical_config.display(),
                    variant.as_deref().unwrap_or_default()
                )
            };
            tako_compose::ComposeRuntime::development(directory, config, compose_env, &identity)
                .map(|runtime| {
                    runtime
                        .with_bound_secrets(&snapshot)
                        .with_development_hosts(
                            compose_default_host.unwrap_or_else(|| app_short_host(&app_name)),
                            compose_base_host,
                        )
                })
        })
        .transpose()?;
    crate::compose::stop(&state, &config_path).await?;

    let route_id = format!("reg:{}", config_path);

    let existing_bootstrap = {
        let s = state.lock().unwrap();
        s.apps
            .get(&config_path)
            .map(|app| app.bootstrap_token.clone())
    };
    let bootstrap_token = match existing_bootstrap {
        Some(token) => token,
        None => generate_dev_secret()
            .map_err(|e| format!("failed to generate dev bootstrap token: {e}"))?,
    };

    let compose = compose
        .map(|runtime| {
            crate::compose::with_sdk(
                &state,
                runtime,
                crate::compose::DevelopmentSdk {
                    app_name: &app_name,
                    token: &bootstrap_token,
                    env: &env,
                    secrets: &secrets,
                    storages: &storages,
                },
            )
        })
        .transpose()?;
    // The channel replay binding first: it never changes for a registration,
    // so a later failure leaves it as the running app holds it.
    provision_channels(&state, &config_path, &project_dir, &app_name).await?;
    crate::dev_workflows::provision(&config_path, &project_dir, &app_name)
        .await
        .map_err(|e| format!("failed to serve the local workflow database: {e}"))?;
    // KV stores next: if a database then fails to open, the KV bindings
    // go back to what the running app holds, and neither changes.
    let kv_before = crate::kv::snapshot(&config_path).await;
    let kv = crate::kv::connect(&config_path, &kv)
        .await
        .map_err(|e| format!("failed to serve local KV stores: {e}"))?;
    let databases = match crate::databases::connect(&config_path, &databases).await {
        Ok(databases) => databases,
        Err(error) => {
            if let Err(restore) = crate::kv::restore(&config_path, kv_before).await {
                tracing::warn!(config_path = %config_path, "Could not restore local KV bindings: {restore}");
            }
            return Err(format!("failed to serve local databases: {error}").into());
        }
    };
    let app_kv = kv.clone();
    let app_storages = storages.clone();
    let app_secrets = secrets.clone();
    let app_databases = databases.clone();
    let app_env = env.clone();
    let data_dir = env
        .get("TAKO_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&project_dir).join(".tako/data/app"));

    {
        let s = state.lock().unwrap();
        if let Some(existing) = s.apps.get(&config_path)
            && let Some(pid) = existing.pid
        {
            kill_app_process(pid);
        }
    }

    let (
        url,
        workflows,
        internal_socket,
        worker_log_buffer,
        worker_app_root,
        old_app_name,
        compose_workflows,
    ) = {
        let mut s = state.lock().unwrap();
        s.cancel_idle_exit();
        let old_app_name = s.apps.get(&config_path).map(|app| app.name.clone());
        let old_hosts = s
            .apps
            .get(&config_path)
            .map(|app| app.hosts.clone())
            .unwrap_or_default();

        let hosts = if hosts.is_empty() {
            default_hosts(&app_name)
        } else {
            hosts
        };

        if let Some(db) = &s.db {
            let _ = db.register(
                &config_path,
                &config_file,
                &project_dir,
                &app_name,
                variant.as_deref(),
            );
        }

        let log_buffer = s
            .apps
            .get(&config_path)
            .map(|a| {
                a.log_buffer.clear();
                a.log_buffer.clone()
            })
            .unwrap_or_else(state::LogBuffer::new);

        // Preserve the previously-reported port across re-registration so the
        // proxy keeps routing correctly until the next readiness signal.
        let upstream_port = s
            .apps
            .get(&config_path)
            .map(|a| a.upstream_port)
            .unwrap_or(0);

        let tunnel = old_app_name.as_deref().and_then(|old_name| {
            crate::tunnel::carry_over_tunnel(
                &mut s,
                &config_path,
                (old_name, &old_hosts),
                (&app_name, &hosts),
            )
        });
        // The new registration has no process yet. Its recovery snapshot must
        // not replay the previous registration's ready/error state.
        if tunnel.is_some() {
            s.events.forget_app_status(&config_path);
        } else {
            s.events.forget_app(&config_path);
        }
        let compose_workflows = compose.clone();
        s.apps.insert(
            config_path.clone(),
            RuntimeApp {
                app_namespace,
                config_file: config_file.clone(),
                environment,
                compose,
                project_dir: project_dir.clone(),
                name: app_name.clone(),
                variant: variant.clone(),
                hosts: hosts.clone(),
                upstream_port,
                is_idle: false,
                command,
                worker_command: worker_command.clone(),
                workflow_retention_ms,
                env,
                log_buffer,
                pid: None,
                client_pid,
                tunnel,
                readiness_failure_hint,
                bootstrap_token: bootstrap_token.clone(),
                secrets,
                storages,
                databases,
                kv,
            },
        );

        s.routes.set_routes_with_images_and_channel_store_key(
            route_id.clone(),
            hosts.clone(),
            upstream_port,
            false,
            (*images).clone(),
            app_name.clone(),
        );
        s.routes
            .set_store_auth(&route_id, format!("{}.tako", app_name), bootstrap_token);
        s.routes.set_local_storage(
            &route_id,
            tako_storage::local_http::LocalStorage {
                bindings: app_storages.clone(),
                root: {
                    use sha2::{Digest, Sha256};
                    let config = Path::new(&config_file)
                        .strip_prefix(Path::new(&project_dir))
                        .unwrap_or_else(|_| Path::new(&config_file));
                    let identity =
                        format!("{}\n{}", config.display(), variant.as_deref().unwrap_or(""));
                    data_dir
                        .parent()
                        .unwrap_or(&data_dir)
                        .join("tako/storages")
                        .join(hex::encode(Sha256::digest(identity.as_bytes())))
                        .join("objects")
                },
            },
        );
        if let Some(ref mut mdns) = s.mdns {
            for host in &old_hosts {
                mdns.unpublish(split_route_pattern(host).0);
            }
            for host in &hosts {
                mdns.publish(split_route_pattern(host).0);
            }
        }
        let host = hosts
            .first()
            .cloned()
            .unwrap_or_else(|| app_short_host(&app_name));
        let public_port = advertised_https_port(&s);
        let url = if public_port == 443 {
            format!("https://{}/", host)
        } else {
            format!("https://{}:{}/", host, public_port)
        };
        let worker_log_buffer = s.apps.get(&config_path).map(|a| a.log_buffer.clone());
        let worker_app_root = s
            .apps
            .get(&config_path)
            .and_then(|a| a.env.get("TAKO_APP_ROOT").cloned());
        (
            url,
            s.workflows.clone(),
            s.internal_socket.clone(),
            worker_log_buffer,
            worker_app_root,
            old_app_name,
            compose_workflows,
        )
    };

    if !crate::compose::ensure_workflows(
        workflows.as_ref(),
        compose_workflows.as_ref(),
        workflow_retention_ms,
    )
    .await
    {
        ensure_workflow_runtime(
            workflows.clone(),
            internal_socket,
            &app_name,
            &project_dir,
            worker_command.as_deref(),
            workflow_retention_ms,
            worker_app_root.as_deref(),
            WorkerBindings {
                env: app_env,
                storages: app_storages,
                secrets: app_secrets,
                databases: app_databases,
                kv: app_kv,
            },
            worker_log_buffer,
        )
        .await;
    }
    if let (Some(workflows), Some(old_app_name)) = (workflows, old_app_name)
        && old_app_name != app_name
    {
        workflows.stop(&old_app_name, Duration::from_secs(1)).await;
    }

    spawn_registered_app_process(state, config_path.clone());

    Ok(Response::AppRegistered {
        app_name,
        config_path,
        project_dir,
        url,
    })
}

#[allow(clippy::too_many_arguments)]
async fn ensure_workflow_runtime(
    workflows: Option<Arc<tako_workflows::WorkflowManager>>,
    internal_socket: Option<PathBuf>,
    app_name: &str,
    project_dir: &str,
    worker_command: Option<&[String]>,
    workflow_retention_ms: Option<i64>,
    worker_app_root: Option<&str>,
    bindings: WorkerBindings,
    log_buffer: Option<state::LogBuffer>,
) {
    let WorkerBindings {
        env,
        storages,
        secrets,
        databases,
        kv,
    } = bindings;
    let Some(workflows) = workflows else {
        return;
    };
    let Some(worker_cmd) = worker_command else {
        workflows.stop(app_name, Duration::from_secs(1)).await;
        return;
    };
    if worker_cmd.is_empty() {
        workflows.stop(app_name, Duration::from_secs(1)).await;
        return;
    }

    // Register workflow workers before spawning the app process, so the first
    // SDK workflow enqueue/channel publish hits a known app on the internal socket.
    let Some(socket) = internal_socket else {
        return;
    };

    let app = app_name.to_string();
    let cwd = PathBuf::from(project_dir);
    let app_root = worker_app_root.map(str::to_string);
    let cmd_os: Vec<OsString> = worker_cmd.iter().map(OsString::from).collect();
    let log_sink: Option<tako_workflows::WorkerLogSink> = log_buffer.map(|buf| {
        std::sync::Arc::new(move |line: &str, is_stderr: bool| {
            let level = if is_stderr { "warn" } else { "info" };
            forward_child_log_line(&buf, line.to_string(), level, "worker");
        }) as tako_workflows::WorkerLogSink
    });
    let spec_app = app.clone();
    let spec = tako_workflows::WorkerSpec {
        env: build_worker_env(&spec_app, &env, &socket, app_root.as_deref()),
        app: spec_app.clone(),
        workers: 0,
        concurrency: tako_workflows::MANAGED_WORKER_CLAIM_LIMIT,
        idle_timeout_ms: 3_000,
        command: cmd_os,
        lanes: discover_dev_workflow_lanes(&cwd, app_root.as_deref()),
        cwd,
        secrets,
        storages,
        databases,
        kv,
        log_sink,
        isolation: None,
        external: false,
    };
    if let Err(e) = workflows.ensure(&app, workflow_retention_ms, spec).await {
        tracing::warn!(
            app = %app,
            error = %e,
            "failed to register app with workflow manager; workflows / channel publish will not work",
        );
    }
}

/// Serve the project's dev replay database to the app's channel store.
async fn provision_channels(
    state: &Arc<Mutex<State>>,
    config_path: &str,
    project_dir: &str,
    app_name: &str,
) -> Result<(), String> {
    let Some(channels) = state.lock().unwrap().channels.clone() else {
        return Ok(());
    };
    crate::dev_channels::provision(&channels, config_path, project_dir, app_name)
        .await
        .map_err(|e| format!("failed to serve the local channel replay database: {e}"))
}

async fn release_channels(state: &Arc<Mutex<State>>, config_path: &str) {
    let channels = state.lock().unwrap().channels.clone();
    crate::dev_channels::release(channels.as_ref(), config_path).await;
}

pub(super) async fn unregister_app(state: &Arc<Mutex<State>>, config_path: String) -> Response {
    cancel_app_startup(state, &config_path);
    let lock = crate::compose::app_lock(state, &config_path);
    let _guard = lock.lock().await;
    let _name_guards = lock_runtime_names(state, &config_path, None).await;
    // Retire the routes before stopping their containers.
    state
        .lock()
        .unwrap()
        .routes
        .set_active(&format!("reg:{config_path}"), false);
    if let Err(message) = crate::compose::stop(state, &config_path).await {
        return Response::Error { message };
    }
    let (app_name, workflows) = {
        let mut s = state.lock().unwrap();

        if let Some(app) = s.apps.get(&config_path)
            && let Some(pid) = app.pid
        {
            kill_app_process(pid);
            state::remove_pid_file(&app.project_dir, &config_path);
        }

        let app_name = if let Some(mut app) = s.apps.remove(&config_path) {
            if let Some(ref mut mdns) = s.mdns {
                for host in &app.hosts {
                    mdns.unpublish(split_route_pattern(host).0);
                }
            }
            if let Some(tunnel) = app.tunnel.take() {
                tunnel.abort_handle.abort();
                s.events.broadcast(Response::Event {
                    event: protocol::DevEvent::TunnelModeChanged {
                        config_path: config_path.clone(),
                        app_name: app.name.clone(),
                        enabled: false,
                        url: None,
                        expires_at: None,
                        close_reason: Some(protocol::TunnelCloseReason::Shutdown),
                    },
                });
            }
            app.name
        } else {
            String::new()
        };

        let route_id = format!("reg:{}", config_path);
        s.routes.remove_app(&route_id);

        if !app_name.is_empty() {
            s.events.broadcast(Response::Event {
                event: protocol::DevEvent::AppStatusChanged {
                    config_path: config_path.clone(),
                    app_name: app_name.clone(),
                    status: "stopped".to_string(),
                },
            });
        }

        if s.apps.is_empty() {
            s.schedule_idle_exit();
        }

        (app_name, s.workflows.clone())
    };
    if let Some(workflows) = workflows
        && !app_name.is_empty()
    {
        workflows.stop(&app_name, Duration::from_secs(1)).await;
        workflows.stop_pinned_socket(&app_name).await;
    }
    crate::databases::release(&config_path).await;
    crate::kv::release(&config_path).await;
    release_channels(state, &config_path).await;
    crate::dev_workflows::release(&config_path, &app_name).await;

    Response::AppUnregistered { config_path }
}

pub(super) async fn restart_app(state: &Arc<Mutex<State>>, config_path: String) -> Response {
    cancel_app_startup(state, &config_path);
    let lock = crate::compose::app_lock(state, &config_path);
    let _guard = lock.lock().await;
    let refreshed = {
        let s = state.lock().unwrap();
        s.apps
            .get(&config_path)
            .and_then(|app| app.compose.as_ref())
            .map(|runtime| runtime.reload_development())
            .transpose()
    };
    let refreshed = match refreshed {
        Ok(runtime) => runtime,
        Err(message) => return Response::Error { message },
    };
    // A restart can add or remove sdk: true services.
    let refreshed = match refreshed {
        Some(runtime) => {
            let app = state.lock().unwrap().apps.get(&config_path).map(|app| {
                (
                    app.name.clone(),
                    app.bootstrap_token.clone(),
                    app.env.clone(),
                    app.secrets.clone(),
                    app.storages.clone(),
                )
            });
            match app {
                Some((app_name, token, env, secrets, storages)) => match crate::compose::with_sdk(
                    state,
                    runtime,
                    crate::compose::DevelopmentSdk {
                        app_name: &app_name,
                        token: &token,
                        env: &env,
                        secrets: &secrets,
                        storages: &storages,
                    },
                ) {
                    Ok(runtime) => Some(runtime),
                    Err(message) => return Response::Error { message },
                },
                None => Some(runtime),
            }
        }
        None => None,
    };
    // A new PID is published before readiness. Retire the previous routes
    // before stopping containers so that PID cannot expose stale ports.
    state
        .lock()
        .unwrap()
        .routes
        .set_active(&format!("reg:{config_path}"), false);
    if let Err(message) = crate::compose::stop(state, &config_path).await {
        return Response::Error { message };
    }
    let restart = {
        let s = state.lock().unwrap();
        s.apps.get(&config_path).map(|app| {
            (
                s.workflows.clone(),
                s.internal_socket.clone(),
                app.name.clone(),
                app.project_dir.clone(),
                app.worker_command.clone(),
                app.workflow_retention_ms,
                app.env.get("TAKO_APP_ROOT").cloned(),
                WorkerBindings {
                    env: app.env.clone(),
                    storages: app.storages.clone(),
                    secrets: app.secrets.clone(),
                    databases: app.databases.clone(),
                    kv: app.kv.clone(),
                },
                app.log_buffer.clone(),
            )
        })
    };

    {
        let mut s = state.lock().unwrap();
        if let Some(app) = s.apps.get_mut(&config_path) {
            if let Some(pid) = app.pid.take() {
                kill_app_process(pid);
                state::remove_pid_file(&app.project_dir, &config_path);
            }
            app.is_idle = true;
            if refreshed.is_some() {
                app.compose = refreshed;
            }
        }
    }

    if let Some((
        workflows,
        internal_socket,
        app_name,
        project_dir,
        worker_command,
        workflow_retention_ms,
        app_root,
        bindings,
        log_buffer,
    )) = restart
    {
        let compose = state
            .lock()
            .unwrap()
            .apps
            .get(&config_path)
            .and_then(|app| app.compose.clone());
        // The reload removed the last sdk: true service; nothing mounts the
        // group's pinned socket any more.
        if let Some(workflows) = workflows.as_ref()
            && compose
                .as_ref()
                .is_some_and(|runtime| runtime.sdk().is_none())
        {
            workflows.stop_pinned_socket(&app_name).await;
        }
        if !crate::compose::ensure_workflows(
            workflows.as_ref(),
            compose.as_ref(),
            workflow_retention_ms,
        )
        .await
        {
            ensure_workflow_runtime(
                workflows,
                internal_socket,
                &app_name,
                &project_dir,
                worker_command.as_deref(),
                workflow_retention_ms,
                app_root.as_deref(),
                bindings,
                Some(log_buffer),
            )
            .await;
        }
    }

    let log_buffer = {
        let s = state.lock().unwrap();
        s.apps.get(&config_path).map(|a| a.log_buffer.clone())
    };
    if let Some(ref buf) = log_buffer {
        push_user_action(buf, "restarted");
    }

    spawn_restarted_app_process(Arc::clone(state), config_path.clone());

    Response::AppRestarting { config_path }
}

pub(super) fn set_app_status(
    state: &Arc<Mutex<State>>,
    config_path: String,
    status: String,
) -> Result<Response, Response> {
    let is_idle = match status.as_str() {
        "idle" => true,
        "running" => false,
        _ => {
            return Err(Response::Error {
                message: format!("unknown status: {status}"),
            });
        }
    };

    let mut s = state.lock().unwrap();
    let route_id = format!("reg:{}", config_path);
    s.routes.set_active(&route_id, !is_idle);

    let app_name = if let Some(app) = s.apps.get_mut(&config_path) {
        app.is_idle = is_idle;
        app.name.clone()
    } else {
        String::new()
    };

    if !app_name.is_empty() {
        s.events.broadcast(Response::Event {
            event: protocol::DevEvent::AppStatusChanged {
                config_path: config_path.clone(),
                app_name,
                status: status.clone(),
            },
        });
    }

    Ok(Response::AppStatusUpdated {
        config_path,
        status,
    })
}

pub(super) fn handoff_app(state: &Arc<Mutex<State>>, config_path: String, pid: u32) -> Response {
    let mut s = state.lock().unwrap();
    let project_dir = if let Some(app) = s.apps.get_mut(&config_path) {
        app.pid = Some(pid);
        app.is_idle = false;
        app.project_dir.clone()
    } else {
        String::new()
    };
    if !project_dir.is_empty() {
        state::write_pid_file(&project_dir, &config_path, pid);
    }

    let state_for_monitor = Arc::clone(state);
    let config_for_monitor = config_path.clone();
    let dir_for_monitor = project_dir.clone();
    tokio::spawn(async move {
        monitor_handoff_pid(state_for_monitor, config_for_monitor, dir_for_monitor, pid).await;
    });

    Response::AppHandedOff { config_path }
}

fn sanitize_app_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if (c == '_' || c == '.' || c == '-') && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.starts_with('-') || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.remove(0);
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "app".to_string()
    } else {
        out
    }
}

fn generate_dev_secret() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn build_worker_env(
    app: &str,
    app_env: &HashMap<String, String>,
    internal_socket: &Path,
    app_root: Option<&str>,
) -> HashMap<String, String> {
    let mut env = app_env.clone();
    env.insert(
        tako_core::instance_env::TAKO_APP_NAME_ENV.into(),
        app.to_string(),
    );
    env.insert(
        tako_core::instance_env::TAKO_INTERNAL_SOCKET_ENV.into(),
        internal_socket.to_string_lossy().to_string(),
    );
    if let Ok(shared) = tako_cli::paths::shared_data_dir() {
        env.insert("TAKO_SHARED_DATA_DIR".into(), shared.display().to_string());
    }
    if let Some(app_root) = app_root {
        env.insert("TAKO_APP_ROOT".into(), app_root.to_string());
    }
    env
}

fn spawn_registered_app_process(state: Arc<Mutex<State>>, config_path: String) {
    tokio::spawn(async move {
        match spawn_and_monitor_app(Arc::clone(&state), &config_path).await {
            Ok(pid) => {
                tracing::info!(config_path = %config_path, pid = pid, "spawned app process");
                broadcast_dev_event(
                    &state,
                    protocol::DevEvent::AppReady {
                        config_path: config_path.clone(),
                        app_name: app_name_for(&state, &config_path),
                    },
                );
                broadcast_app_status(&state, &config_path, "running");
            }
            Err(e) if e.is::<AppStartupCancelled>() => {}
            Err(e) => {
                tracing::warn!(config_path = %config_path, error = %e, "failed to spawn app");
                let log_buffer = {
                    let s = state.lock().unwrap();
                    s.apps.get(&config_path).map(|a| a.log_buffer.clone())
                };
                broadcast_app_status(&state, &config_path, "idle");
                let msg = format!("failed to start app: {e}");
                if let Some(buf) = log_buffer {
                    push_scoped_log(&buf, "Error", "tako", &msg);
                }
                broadcast_dev_event(
                    &state,
                    protocol::DevEvent::AppError {
                        config_path: config_path.clone(),
                        app_name: app_name_for(&state, &config_path),
                        message: msg,
                    },
                );
            }
        }
    });
}

fn discover_dev_workflow_lanes(
    project_dir: &Path,
    app_root: Option<&str>,
) -> Vec<tako_workflows::WorkerLane> {
    let workflows_dir = match app_root.filter(|root| !root.is_empty() && *root != ".") {
        Some(root) => project_dir.join(root).join("workflows"),
        None => project_dir.join("workflows"),
    };
    tako_workflows::workflow_lanes_from_dir(&workflows_dir)
}

fn spawn_restarted_app_process(state: Arc<Mutex<State>>, config_path: String) {
    tokio::spawn(async move {
        match spawn_and_monitor_app(Arc::clone(&state), &config_path).await {
            Ok(pid) => {
                tracing::info!(config_path = %config_path, pid = pid, "restarted app process");
                broadcast_dev_event(
                    &state,
                    protocol::DevEvent::AppReady {
                        config_path: config_path.clone(),
                        app_name: app_name_for(&state, &config_path),
                    },
                );
                broadcast_app_status(&state, &config_path, "running");
            }
            Err(e) if e.is::<AppStartupCancelled>() => {}
            Err(e) => {
                tracing::warn!(config_path = %config_path, error = %e, "failed to restart app");
                let log_buffer = {
                    let s = state.lock().unwrap();
                    s.apps.get(&config_path).map(|a| a.log_buffer.clone())
                };
                let msg = format!("restart failed: {e}");
                if let Some(buf) = log_buffer {
                    push_scoped_log(&buf, "Error", "tako", &msg);
                }
                broadcast_dev_event(
                    &state,
                    protocol::DevEvent::AppError {
                        config_path: config_path.clone(),
                        app_name: app_name_for(&state, &config_path),
                        message: msg,
                    },
                );
            }
        }
    });
}
