mod certificates;
mod recovery;
mod startup;
mod workflows;

pub(crate) use certificates::ssl_binding_needs_cloudflare_token;
pub(crate) use startup::native_channel_client;
pub(crate) use workflows::WorkflowBindings;

use crate::container_runtime::{build_container_run_env, release_image, role_service};
use crate::instances::{ProjectManager, clamp_instances_to_limit};
use crate::lb::LoadBalancer;
use crate::release::release_app_path;
use crate::release::{ensure_app_runtime_data_dirs, inject_app_data_dir_env};
use crate::routing::RouteTable;
use crate::socket::{ProjectState, Response};
use crate::state_store::{StateStore, StateStoreError, load_or_create_device_key};
use crate::tls::{AcmeClient, CertManager, ChallengeTokens};
use parking_lot::RwLock as SyncRwLock;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tako_core::{ServerRuntimeInfo, UpgradeMode};
use tokio::sync::RwLock as AsyncRwLock;

#[derive(Debug, Clone)]
pub struct ServerRuntimeConfig {
    pub(crate) pid: u32,
    pub(crate) process_started_at_unix_secs: Option<i64>,
    pub(crate) socket: String,
    pub(crate) data_dir: PathBuf,
    pub(crate) http_port: u16,
    pub(crate) https_port: u16,
    pub(crate) no_acme: bool,
    pub(crate) acme_staging: bool,
    pub(crate) renewal_interval_hours: u64,
    pub(crate) metrics_port: Option<u16>,
    pub(crate) server_name: Option<String>,
    pub(crate) network_member_name: Option<String>,
    pub(crate) server_identity: Option<String>,
}

impl ServerRuntimeConfig {
    pub(crate) fn for_defaults(data_dir: PathBuf) -> Self {
        Self {
            pid: std::process::id(),
            process_started_at_unix_secs: None,
            socket: "/var/run/tako/tako.sock".to_string(),
            data_dir,
            http_port: 80,
            https_port: 443,
            no_acme: false,
            acme_staging: false,
            renewal_interval_hours: 12,
            metrics_port: Some(9898),
            server_name: None,
            network_member_name: None,
            server_identity: None,
        }
    }

    pub(crate) fn to_runtime_info(&self, mode: UpgradeMode) -> ServerRuntimeInfo {
        ServerRuntimeInfo {
            pid: self.pid,
            arch: std::env::consts::ARCH.into(),
            libc: if cfg!(target_env = "gnu") {
                "glibc"
            } else if cfg!(target_env = "musl") {
                "musl"
            } else {
                "unsupported"
            }
            .into(),
            mode,
            process_started_at_unix_secs: self.process_started_at_unix_secs,
            socket: self.socket.clone(),
            data_dir: self.data_dir.to_string_lossy().to_string(),
            http_port: self.http_port,
            https_port: self.https_port,
            no_acme: self.no_acme,
            acme_staging: self.acme_staging,
            acme_email: None,
            renewal_interval_hours: self.renewal_interval_hours,
            metrics_port: self.metrics_port,
            server_name: self.server_name.clone(),
            server_identity: self.server_identity.clone(),
            host: None,
        }
    }
}

/// Management state owned by the node agent.
pub struct ServerState {
    pub(crate) native_services:
        std::sync::OnceLock<std::sync::Weak<crate::native_proxy::NativeProxy>>,
    pub(crate) project_manager: Arc<ProjectManager>,
    pub(crate) load_balancer: Arc<LoadBalancer>,
    pub(crate) cert_manager: Arc<CertManager>,
    pub(crate) acme_client: Option<Arc<AcmeClient>>,
    pub(crate) proxy_progress: crate::proxy_feed::Progress,
    pub(crate) recovering_routes: AtomicBool,
    pub(crate) challenge_tokens: ChallengeTokens,
    pub(crate) routes: Arc<SyncRwLock<RouteTable>>,
    pub(crate) management_lock: Arc<crate::management_rpc::ManagementGate>,
    /// Drain holds this for writing while it stops instances. Cold starts and
    /// health replacements hold it for reading while they spawn, so an instance
    /// started concurrently with a drain is still stopped by it. Deployments do
    /// not take it: the management lock must not stall other apps' spawns.
    pub(crate) spawn_gate: Arc<tokio::sync::RwLock<()>>,
    /// claim_node owns the data directory for the lifetime of this agent.
    /// Publishers share this gate through commit, inventory takes it exclusively.
    pub(crate) image_publication: Arc<tokio::sync::RwLock<()>>,
    /// Bumped whenever an app's runtime credentials change, so the proxy
    /// re-resolves channel backends only then instead of on every request.
    pub(crate) channel_credentials_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Channel definitions per app build, shared by the proxy and the
    /// server-side publisher.
    pub(crate) channel_registry: Arc<crate::channels::registry::ChannelRegistry>,
    pub(crate) direct_channel_stores: Arc<crate::channels::DirectChannelStores>,
    pub(crate) deploy_locks: AsyncRwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    prepared_deploy_ssl: AsyncRwLock<HashMap<PreparedDeployKey, PreparedDeploySsl>>,
    pub(crate) cold_start: Arc<crate::scaling::ColdStartManager>,
    pub(crate) state_store: Arc<StateStore>,
    pub(crate) server_mode: AsyncRwLock<UpgradeMode>,
    pub(crate) drain_requested: Arc<AtomicBool>,
    /// Process-local retirement must never trigger a shared drain/resume.
    retiring: AtomicBool,
    pub(crate) drain_activity: parking_lot::Mutex<Option<crate::state_store::DrainLease>>,
    pub(crate) drain_observer_started: AtomicBool,
    pub(crate) proxy_requests: Arc<crate::request_drain::RequestDrain>,
    pub(crate) runtime: ServerRuntimeConfig,
    pub(crate) workflows: Arc<crate::workflows::WorkflowManager>,
    /// Hosted databases and the database bindings of apps on this server.
    pub(crate) databases: Arc<crate::databases::Databases>,
    /// Apps in durable state that the last restore could not register, by
    /// deployment ID. Status and the app list report them until a recovery,
    /// deployment or deletion resolves the failure.
    pub(crate) restore_failures: SyncRwLock<HashMap<String, RestoreFailure>>,
    /// Releases waiting for workflow storage, keyed by deployment ID.
    /// Standalone apps can already serve while a retry is pending.
    pub(crate) workflows_waiting: parking_lot::Mutex<HashMap<String, WaitingWorkflows>>,
}

/// The restored release whose workflow runtime waits for its database.
#[derive(Debug, Clone)]
pub(crate) struct WaitingWorkflows {
    pub(crate) version: String,
    pub(crate) release_path: std::path::PathBuf,
    /// The release replaces a failed deployment's runtime, whose schedules
    /// may have registered, so it takes a newer schedule revision.
    pub(crate) fresh_revision: bool,
    /// Cold Compose workers register schedules on boot. Start their group
    /// only after its own runtime is installed, never a replacement project.
    pub(crate) cold_compose: Option<std::sync::Weak<crate::instances::Project>>,
}

/// Why a persisted app was left unregistered at restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestoreFailure {
    pub(crate) version: String,
    pub(crate) compose: bool,
    pub(crate) error: String,
    retry: Option<recovery::PreparationRetry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PreparedDeployKey {
    app: String,
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedDeploySsl {
    routes: Vec<String>,
    ssl: tako_core::SslBinding,
}

impl ServerState {
    pub(crate) fn project_manager(&self) -> Arc<ProjectManager> {
        self.project_manager.clone()
    }

    pub(crate) fn signal_drain(&self) {
        // A persisted drain stays set until restoration succeeds. Subsequent
        // observations must not cancel the resume operation's new launches.
        if !self.drain_requested.swap(true, Ordering::AcqRel) {
            self.project_manager.spawner().readiness.suspend();
        }
    }

    pub(crate) fn retiring(&self) -> bool {
        self.retiring.load(Ordering::Acquire)
    }

    pub fn is_draining(&self) -> bool {
        if self.retiring.load(Ordering::Acquire) {
            return true;
        }
        match self.state_store.drain_requested() {
            Ok(true) => {
                self.signal_drain();
                true
            }
            Ok(false) => self.drain_requested.load(Ordering::Acquire),
            Err(error) => {
                // Fail closed for this caller only. Flipping the shared gate on a
                // transient read error would make the observer treat the unpersisted
                // in-memory drain as a resume and restart every application.
                tracing::warn!(%error, "Could not read persisted server drain state");
                true
            }
        }
    }

    pub fn drain_flag(&self) -> Arc<AtomicBool> {
        self.drain_requested.clone()
    }

    pub(crate) fn runtime_config(&self) -> &ServerRuntimeConfig {
        &self.runtime
    }

    pub fn cold_start(&self) -> Arc<crate::scaling::ColdStartManager> {
        self.cold_start.clone()
    }

    pub(crate) async fn get_deploy_lock(&self, app_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let locks = self.deploy_locks.read().await;
        if let Some(lock) = locks.get(app_name) {
            return lock.clone();
        }
        drop(locks);

        let mut locks = self.deploy_locks.write().await;
        locks
            .entry(app_name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn routes(&self) -> Arc<SyncRwLock<RouteTable>> {
        self.routes.clone()
    }

    #[cfg(test)]
    pub async fn set_server_mode(&self, mode: UpgradeMode) -> Result<(), StateStoreError> {
        self.state_store.set_server_mode(mode)?;
        *self.server_mode.write().await = mode;
        Ok(())
    }

    pub async fn try_enter_upgrading(&self, owner: &str) -> Result<bool, StateStoreError> {
        let mut mode = self.server_mode.write().await;
        if !self.state_store.try_acquire_upgrade_lock(owner)? {
            return Ok(false);
        }
        *mode = UpgradeMode::Upgrading;
        Ok(true)
    }

    pub async fn exit_upgrading(&self, owner: &str) -> Result<bool, StateStoreError> {
        let mut mode = self.server_mode.write().await;
        if !self.state_store.release_upgrade_lock(owner)? {
            return Ok(false);
        }
        *mode = UpgradeMode::Normal;
        Ok(true)
    }

    pub(crate) fn ensure_internal_socket_started(&self) -> Result<(), StateStoreError> {
        self.workflows
            .start_socket()
            .map_err(|error| StateStoreError::InvalidData(error.to_string()))
    }

    pub(crate) async fn shutdown_runtime(&self) {
        tracing::info!("Detaching management agent from running tasks");
        self.retiring.store(true, Ordering::Release);
        self.project_manager.spawner().readiness.suspend();
        self.workflows.detach_workers();
        // Wait for in-flight launches. The runtime and proxy own the live
        // workloads and requests. Only release local handles and listeners.
        let _spawns = self.spawn_gate.write().await;
        self.project_manager.detach_containers();
        self.workflows.detach_all().await;
        self.stop_databases().await;
    }

    pub(crate) async fn reject_mutating_when_upgrading(&self, command: &str) -> Option<Response> {
        let mode = *self.server_mode.read().await;
        if mode == UpgradeMode::Upgrading {
            return Some(Response::error(format!(
                "Server is upgrading; '{}' is temporarily blocked. Please retry shortly.",
                command
            )));
        }
        None
    }

    pub async fn runtime_info(&self) -> ServerRuntimeInfo {
        let mode = *self.server_mode.read().await;
        let mut info = self.runtime.to_runtime_info(mode);
        let host = crate::host_stats::read(&self.runtime.data_dir);
        info.host = (!host.is_empty()).then_some(host);
        info
    }
}
