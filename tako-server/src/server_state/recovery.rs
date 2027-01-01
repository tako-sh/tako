use super::*;
use crate::operations::RecoveryMode;
use futures_util::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};

const STARTUP_PARALLELISM: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restore {
    Startup(RecoveryMode),
    Resume,
}

type RestoredProject = (Arc<crate::instances::Project>, bool);
type RestoredProjects = Vec<RestoredProject>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PreparationRetry {
    mode: RecoveryMode,
    failures: u32,
    due: std::time::Instant,
    hold_routes: bool,
}

struct PrepareFailure {
    reason: String,
    retryable: bool,
}

impl PrepareFailure {
    fn retryable(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retryable: true,
        }
    }

    fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retryable: false,
        }
    }
}

impl From<StateStoreError> for PrepareFailure {
    fn from(error: StateStoreError) -> Self {
        match error {
            StateStoreError::Storage(_) | StateStoreError::WorkflowStoreUnavailable(_) => {
                Self::retryable(error.to_string())
            }
            _ => Self::permanent(error.to_string()),
        }
    }
}

impl ServerState {
    #[cfg(test)]
    pub async fn restore_from_state_store(&self) -> Result<(), StateStoreError> {
        let apps = self.prepare_startup(RecoveryMode::Primary).await?;
        self.start_prepared_apps(apps).await;
        Ok(())
    }

    pub(crate) async fn prepare_startup(
        &self,
        mode: RecoveryMode,
    ) -> Result<RestoredProjects, StateStoreError> {
        self.restore_apps(Restore::Startup(mode)).await
    }

    pub(crate) async fn resume_apps_from_state_store(&self) -> Result<(), StateStoreError> {
        let apps = self.restore_apps(Restore::Resume).await?;
        for (app, cold_start) in apps {
            let app_name = app.name();
            let lock = self.get_deploy_lock(&app_name).await;
            let _guard = lock.lock().await;
            if let Err(error) = Box::pin(self.start_restored_project_locked(&app, cold_start)).await
            {
                return Err(StateStoreError::InvalidData(format!("{app_name}: {error}")));
            }
        }
        Ok(())
    }

    pub(crate) async fn start_prepared_apps(&self, apps: RestoredProjects) {
        stream::iter(apps)
            .for_each_concurrent(STARTUP_PARALLELISM, |(app, cold_start)| async move {
                let app_name = app.name();
                let lock = self.get_deploy_lock(&app_name).await;
                let _spawning = self.spawn_gate.read().await;
                let _guard = lock.lock().await;
                if !self.is_draining()
                    && self
                        .project_manager
                        .get_project(&app_name)
                        .is_some_and(|current| Arc::ptr_eq(&current, &app))
                {
                    let _ = self.start_restored_project_locked(&app, cold_start).await;
                }
                self.project_manager.spawner().finish_project_recovery(
                    &app,
                    &lock,
                    &self.proxy_progress,
                );
            })
            .await;
    }

    /// Call only with an exclusive startup or deployment lease. A second
    /// deployment may use the same version with different credentials.
    pub(crate) async fn discard_http_deployment(
        &self,
        app: &str,
        generation: &str,
    ) -> Result<(), String> {
        let data = crate::release::app_runtime_data_paths(&self.runtime.data_dir, app);
        for replica in
            crate::container_runtime::http_containers(&data.app.to_string_lossy()).await?
        {
            if replica.fingerprint == generation {
                crate::container_runtime::remove_container(&replica.id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        self.state_store
            .clear_http_deployment(app, generation)
            .map_err(|error| error.to_string())
    }

    fn restore_apps(
        &self,
        mode: Restore,
    ) -> impl Future<Output = Result<RestoredProjects, StateStoreError>> {
        // Resume runs through the same dispatcher as deploy and rollback.
        Box::pin(self.restore_runtime(mode))
    }

    pub(crate) fn drained_compose_projects(
        &self,
        apps: &[crate::state_store::PersistedApp],
    ) -> Result<std::collections::BTreeSet<String>, StateStoreError> {
        let mut projects: std::collections::BTreeSet<_> = self
            .state_store
            .pending_compose_deployments()?
            .into_iter()
            .map(|(_, project)| project)
            .collect();
        for row in apps.iter().filter(|row| row.compose) {
            let paths = crate::release::app_runtime_data_paths(
                &self.runtime.data_dir,
                &row.config.deployment_id(),
            );
            projects.insert(tako_compose::production_project(&paths.app));
        }
        Ok(projects)
    }

    async fn restore_runtime(&self, mode: Restore) -> Result<RestoredProjects, StateStoreError> {
        let mut prepared = Vec::new();
        let strict = mode == Restore::Resume;
        if !strict && self.is_draining() {
            // The old process might have died after persisting a drain but
            // before it could stop detached tasks. Never infer teardown from
            // an in-memory gate or a failed read of the shared intent.
            if mode == Restore::Startup(RecoveryMode::Primary)
                && let Some(_operation) = self.state_store.try_drain_operation()?
                && let Some(_exclusive) = self.state_store.try_drain_activity(true)?
                && self.state_store.drain_requested()?
            {
                let persisted = self.state_store.load_apps()?;
                for project in self.drained_compose_projects(&persisted)? {
                    tako_compose::cleanup_pending_project(&project)
                        .await
                        .map_err(StateStoreError::InvalidData)?;
                }
                let mut apps: std::collections::BTreeSet<_> = persisted
                    .into_iter()
                    .filter(|row| !row.config.http_generation.is_empty())
                    .map(|row| row.config.deployment_id())
                    .collect();
                apps.extend(
                    self.state_store
                        .pending_http_deployments()?
                        .into_iter()
                        .map(|(app, _)| app),
                );
                for app in apps {
                    let paths =
                        crate::release::app_runtime_data_paths(&self.runtime.data_dir, &app);
                    crate::container_runtime::cleanup_app_containers(&paths.app.to_string_lossy())
                        .await
                        .map_err(StateStoreError::InvalidData)?;
                }
            }
            return Ok(prepared);
        }
        let exclusive = !matches!(mode, Restore::Startup(RecoveryMode::Successor));
        self.reconcile_workflow_workers(exclusive).await?;
        let apps: BTreeMap<_, _> = self
            .state_store
            .load_apps()?
            .into_iter()
            .map(|row| (row.config.deployment_id(), row))
            .collect();
        let http: BTreeMap<_, _> = self
            .state_store
            .pending_http_deployments()?
            .into_iter()
            .collect();
        let compose: BTreeMap<_, _> = self
            .state_store
            .pending_compose_deployments()?
            .into_iter()
            .collect();
        let names: BTreeSet<_> = apps
            .keys()
            .chain(http.keys())
            .chain(compose.keys())
            .collect();
        for name in names {
            let lock = self.get_deploy_lock(name).await;
            let _guard = lock.lock().await;
            match self
                .prepare_restored_project_locked(
                    mode,
                    name,
                    apps.get(name),
                    http.get(name).map(String::as_str),
                    compose.get(name).map(String::as_str),
                )
                .await
            {
                Ok(project) => {
                    self.restore_failures.write().remove(name);
                    prepared.extend(project);
                }
                Err(error) => {
                    self.record_preparation_failure(
                        mode,
                        name,
                        apps.get(name),
                        compose.contains_key(name),
                        &error,
                    );
                    if strict {
                        return Err(StateStoreError::InvalidData(format!(
                            "{name}: {}",
                            error.reason
                        )));
                    }
                }
            }
        }
        Ok(prepared)
    }

    /// Both startup and the periodic reconciler prepare the same committed
    /// row under the deployment lock. An interrupted first deploy has
    /// cleanup work but has no release to register.
    async fn prepare_restored_project_locked(
        &self,
        mode: Restore,
        app_name: &str,
        persisted: Option<&crate::state_store::PersistedApp>,
        pending_http: Option<&str>,
        pending_compose: Option<&str>,
    ) -> Result<Option<RestoredProject>, PrepareFailure> {
        crate::release::validate_app_name(app_name).map_err(PrepareFailure::permanent)?;
        let exclusive = !matches!(mode, Restore::Startup(RecoveryMode::Successor));
        let mut config = if let Some(persisted) = persisted {
            let mut config = persisted.config.clone();
            crate::release::validate_release_version(&config.version)
                .map_err(PrepareFailure::permanent)?;
            let release_path = release_app_path(&self.runtime.data_dir, &config);
            let manifest_path = release_path.join("app.json");
            let content = std::fs::read_to_string(&manifest_path).map_err(|error| {
                let reason = format!(
                    "failed to read deploy manifest {}: {error}",
                    manifest_path.display()
                );
                match error.kind() {
                    std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::IsADirectory
                    | std::io::ErrorKind::NotADirectory => PrepareFailure::permanent(reason),
                    _ => PrepareFailure::retryable(reason),
                }
            })?;
            let manifest = crate::app_command::parse_release_manifest(&manifest_path, &content)
                .map_err(PrepareFailure::permanent)?;
            crate::release::apply_release_manifest_to_config(&mut config, &release_path, manifest)
                .map_err(PrepareFailure::permanent)?;
            Some(config)
        } else {
            None
        };

        if exclusive && let Some(generation) = pending_http {
            self.discard_http_deployment(app_name, generation)
                .await
                .map_err(|error| {
                    PrepareFailure::retryable(format!(
                        "could not remove an interrupted HTTP deployment: {error}"
                    ))
                })?;
        }
        if let Some(project) = pending_compose
            && config
                .as_ref()
                .is_none_or(|config| config.compose.is_none())
        {
            let data = crate::release::app_runtime_data_paths(&self.runtime.data_dir, app_name);
            if project != tako_compose::production_project(&data.app) {
                return Err(PrepareFailure::permanent(
                    "could not remove an interrupted Compose deployment: invalid project identity",
                ));
            }
            tako_compose::cleanup_pending_project(project)
                .await
                .map_err(|error| {
                    PrepareFailure::retryable(format!(
                        "could not remove an interrupted Compose deployment: {error}"
                    ))
                })?;
            self.state_store.clear_compose_deployment(app_name)?;
        }

        let (Some(config), Some(persisted)) = (config.as_mut(), persisted) else {
            return Ok(None);
        };
        let release_path = release_app_path(&self.runtime.data_dir, config);
        let routes = &persisted.routes;
        crate::release::restore_public_cache(&self.runtime.data_dir, config)
            .await
            .map_err(PrepareFailure::retryable)?;
        if config.compose.is_none()
            && let Some((requested_instances, max_instances)) = clamp_instances_to_limit(config)
        {
            tracing::warn!(app = %app_name, requested_instances, max_instances,
                "Clamped restored app instance count to server maximum");
        }
        let http = matches!(
            config.launch,
            crate::instances::ProjectLaunch::Container { .. }
        );
        let data = ensure_app_runtime_data_dirs(&self.runtime.data_dir, app_name)
            .map_err(PrepareFailure::retryable)?;
        inject_app_data_dir_env(&mut config.env_vars, &data);
        config.secrets = self.state_store.get_secrets(app_name)?;
        config.storages = self.state_store.get_storages(app_name)?;
        config.databases = self.state_store.get_app_databases(app_name)?;
        if config.compose.is_some() {
            config.compose_token = self.state_store.get_compose_token(app_name)?;
        }
        if http && config.stopped && !config.http_generation.is_empty() && exclusive {
            crate::container_runtime::cleanup_app_containers(&data.app.to_string_lossy())
                .await
                .map_err(PrepareFailure::retryable)?;
        }

        self.databases
            .apply_bindings(app_name, &[&config.databases]);
        let result = async {
            self.prepare_container_sdk(config).map_err(PrepareFailure::retryable)?;

            // An interrupted transition to Compose can leave the retired
            // standalone generation serving after the new commit.
            if config.compose.is_some() && !config.http_generation.is_empty() && exclusive {
                if let Err(error) = self.discard_http_deployment(app_name, &config.http_generation).await {
                    tracing::warn!(%app_name, %error, "Could not remove retired HTTP generation");
                } else {
                    config.http_generation.clear();
                    self.state_store.upsert_app(config, routes)?;
                }
            }
            if http && config.http_generation.is_empty() {
                config.http_generation = nanoid::nanoid!(24);
                self.state_store.upsert_app(config, routes)?;
            }

            let app = self.project_manager.register_project(config.clone());
            self.load_balancer.register_project(app.clone());
            self.routes.write().set_config_routes(config, routes.clone());

            if !config.stopped && let Err(error) = self.try_sync_app_workflows(app_name, &release_path).await {
                if let StateStoreError::WorkflowStoreUnavailable(_) = error {
                    // Cold Compose workers need their schedules endpoint at
                    // boot. Reattach healthy HTTP services while it recovers.
                    let defer = mode == Restore::Startup(RecoveryMode::Primary)
                        && config.compose.is_some() && self.databases.kv.uses_broker();
                    tracing::warn!(%app_name, %error, defer, "Workflow store unavailable, retrying in the background");
                    self.workflows_waiting.lock().insert(
                        app_name.to_owned(),
                        WaitingWorkflows {
                            version: config.version.clone(),
                            release_path: release_path.clone(),
                            fresh_revision: false,
                            cold_compose: defer.then(|| Arc::downgrade(&app)),
                        },
                    );
                    if defer {
                        app.set_state(ProjectState::Deploying);
                        if let Err(error) = self.project_manager.spawner().adopt_compose_ingresses(&app).await {
                            tracing::warn!(app = %app_name, %error, "Waiting for full Compose recovery");
                        }
                        return Ok(None);
                    }
                } else {
                    self.project_manager.remove_project(app_name);
                    self.load_balancer.unregister_app(app_name);
                    self.routes.write().remove_app_routes(app_name);
                    return Err(error.into());
                }
            }
            if config.stopped && config.compose.is_none() {
                app.set_state(ProjectState::Stopped);
                self.cold_start.mark_failed(app_name, "app_stopped");
            } else if http || config.compose.is_some() || config.min_instances > 0 {
                let cold_start = if http { exclusive } else { mode == Restore::Startup(RecoveryMode::Primary) };
                return Ok(Some((app, cold_start)));
            } else {
                app.set_state(ProjectState::Idle);
                self.cold_start.reset(app_name);
            }
            if let Err(error) = self.finalize_release_locked(app_name, &config.version).await {
                tracing::warn!(%app_name, %error, "Could not finalize restored release");
            }
            Ok(None)
        }.await;
        if result.is_err() {
            self.databases.remove_bindings(app_name);
            self.retire_sdk_socket(app_name).await;
        }
        result
    }

    pub(crate) fn routes_awaiting_preparation(&self) -> BTreeSet<String> {
        self.restore_failures
            .read()
            .iter()
            .filter(|(app, failure)| {
                failure.retry.is_some_and(|retry| retry.hold_routes)
                    && self.project_manager.get_project(app).is_none()
            })
            .map(|(app, _)| app.clone())
            .collect()
    }

    pub(crate) fn retry_preparations(
        self: &Arc<Self>,
        now: std::time::Instant,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        self.restore_failures
            .read()
            .iter()
            .filter(|(_, failure)| failure.retry.is_some_and(|retry| retry.due <= now))
            .map(|(app, _)| {
                let state = self.clone();
                let app = app.clone();
                tokio::spawn(async move { state.retry_preparation(&app, now).await })
            })
            .collect()
    }

    async fn retry_preparation(&self, name: &str, now: std::time::Instant) {
        let Ok(_spawning) = self.spawn_gate.try_read() else {
            return;
        };
        let lock = self.get_deploy_lock(name).await;
        // Publish ownership before releasing management admission so an
        // operator command cannot hold the host lock waiting on this retry.
        let Ok(management) = self.management_lock.try_lock() else {
            return;
        };
        let Ok(_guard) = lock.try_lock() else {
            return;
        };
        if self.is_draining() {
            return;
        }
        let Some(retry) = self
            .restore_failures
            .read()
            .get(name)
            .and_then(|failure| failure.retry)
            .filter(|retry| retry.due <= now)
        else {
            return;
        };
        if self.project_manager.get_project(name).is_some() {
            self.restore_failures.write().remove(name);
            return;
        }

        let spawner = self.project_manager.spawner();
        spawner.begin_recovery([name.to_owned()]);
        drop(management);
        let mode = Restore::Startup(retry.mode);
        let mut persisted = None;
        let mut pending_compose = None;
        let result = async {
            persisted = self.state_store.load_app(name)?;
            let pending_http = self
                .state_store
                .pending_http_deployments()?
                .into_iter()
                .find(|(app, _)| app == name)
                .map(|(_, generation)| generation);
            pending_compose = self
                .state_store
                .pending_compose_deployments()?
                .into_iter()
                .find(|(app, _)| app == name)
                .map(|(_, project)| project);
            self.prepare_restored_project_locked(
                mode,
                name,
                persisted.as_ref(),
                pending_http.as_deref(),
                pending_compose.as_deref(),
            )
            .await
        }
        .await;
        match result {
            Ok(prepared) => {
                self.restore_failures.write().remove(name);
                if let Some((app, cold_start)) = prepared {
                    if !app.config.read().databases.is_empty()
                        && let Err(error) = self.proxy_progress.wait_for_bindings().await
                    {
                        tracing::warn!(app = %name, %error, "Proxy has not confirmed restored SQL bindings");
                    }
                    if !self.is_draining() {
                        let _ = self.start_restored_project_locked(&app, cold_start).await;
                    }
                    spawner.finish_project_recovery(&app, &lock, &self.proxy_progress);
                    return;
                }
            }
            Err(error) => {
                self.record_preparation_failure(
                    mode,
                    name,
                    persisted.as_ref(),
                    pending_compose.is_some(),
                    &error,
                );
            }
        }
        spawner.cancel_recovery(name);
    }

    fn record_preparation_failure(
        &self,
        mode: Restore,
        name: &str,
        persisted: Option<&crate::state_store::PersistedApp>,
        pending_compose: bool,
        error: &PrepareFailure,
    ) {
        tracing::warn!(app = %name, error = %error.reason, retry = error.retryable && mode != Restore::Resume,
            "Could not prepare project during recovery");
        let mut failures = self.restore_failures.write();
        let previous = failures.get(name);
        let failures_count = previous
            .and_then(|failure| failure.retry)
            .map_or(1, |retry| retry.failures.saturating_add(1));
        let retry = match mode {
            Restore::Startup(mode) if error.retryable => Some(PreparationRetry {
                mode,
                failures: failures_count,
                due: std::time::Instant::now() + crate::instances::restart_backoff(failures_count),
                hold_routes: persisted.map_or_else(
                    || {
                        previous
                            .and_then(|failure| failure.retry)
                            .is_some_and(|retry| retry.hold_routes)
                    },
                    |persisted| !persisted.config.stopped,
                ),
            }),
            _ => None,
        };
        let version = persisted
            .map(|row| row.config.version.as_str())
            .or_else(|| previous.map(|failure| failure.version.as_str()))
            .unwrap_or_default()
            .to_owned();
        let compose = persisted.map_or(
            pending_compose || previous.is_some_and(|failure| failure.compose),
            |row| row.compose,
        );
        failures.insert(
            name.to_owned(),
            RestoreFailure {
                version,
                compose,
                error: format!("Restore failed: {}", error.reason),
                retry,
            },
        );
    }

    /// Both workflow and inventory retries can encounter containers still
    /// serving the proxy's last acknowledged routes.
    pub(crate) async fn retry_restored_project_locked(
        &self,
        app: &Arc<crate::instances::Project>,
        lock: &Arc<tokio::sync::Mutex<()>>,
        cold_start: bool,
    ) {
        let spawner = self.project_manager.spawner();
        spawner.begin_recovery([app.name()]);
        let _ = self.start_restored_project_locked(app, cold_start).await;
        spawner.finish_project_recovery(app, lock, &self.proxy_progress);
    }

    /// Hold one deploy lock through startup and finalization. The deferred
    /// workflow retry already took it before checking the release identity.
    async fn start_restored_project_locked(
        &self,
        app: &crate::instances::Project,
        cold_start: bool,
    ) -> Result<(), String> {
        let app_name = app.name();
        if let Err(error) = self
            .project_manager
            .restore_project(&app_name, cold_start)
            .await
        {
            app.set_state(ProjectState::Error);
            app.set_last_error(format!("Restore startup failed: {error}"));
            if !app.config.read().stopped {
                *app.startup_retry.lock() = Some(cold_start);
                app.record_instance_exit(tako_core::InstanceExit {
                    reason: tako_core::InstanceExitReason::FailedToStart,
                    exit_code: None,
                    signal: None,
                    at_unix_secs: (crate::drain_observer::unix_millis() / 1000) as i64,
                });
            }
            tracing::error!(app = %app_name, %error, "Failed to start restored app");
            return Err(error.to_string());
        }
        let config = app.config.read().clone();
        app.startup_retry.lock().take();
        app.clear_last_error();
        app.set_state(if config.stopped {
            ProjectState::Stopped
        } else if matches!(
            config.launch,
            crate::instances::ProjectLaunch::Container { .. }
        ) && config.min_instances == 0
            && app.get_instances().is_empty()
        {
            self.cold_start.reset(&app_name);
            ProjectState::Idle
        } else {
            ProjectState::Running
        });
        if let Err(error) = self
            .finalize_release_locked(&app_name, &config.version)
            .await
        {
            tracing::warn!(app = %app_name, %error, "Could not finalize restored release");
        }
        if config.compose.is_some()
            && let Err(error) = self.state_store.clear_compose_deployment(&app_name)
        {
            tracing::error!(app = %app_name, %error, "Could not clear restored Compose deployment marker");
            return Err(error.to_string());
        }
        tracing::info!(app = %app_name, "Restored and started app");
        Ok(())
    }

    pub async fn persist_app_state(&self, app_name: &str) -> Result<(), StateStoreError> {
        let Some(app) = self.project_manager.get_project(app_name) else {
            return Ok(());
        };
        let config = app.config.read().clone();
        let routes = {
            let route_table = self.routes.read();
            route_table.routes_for_app(app_name)
        };
        self.state_store.upsert_app(&config, &routes)
    }
}
