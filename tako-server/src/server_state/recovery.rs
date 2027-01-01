use super::*;
use crate::operations::RecoveryMode;
use futures_util::{StreamExt, stream};

const STARTUP_PARALLELISM: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Restore {
    Startup(RecoveryMode),
    Resume,
}

type RestoredProjects = Vec<(Arc<crate::instances::Project>, bool)>;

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
        let mut errors = Vec::new();
        // Interrupted Compose deployments whose candidates could not be
        // removed. Their app is not started over containers left running.
        let mut pending_cleanup_errors = HashMap::new();
        let apps = self.state_store.load_apps()?;
        let exclusive = !matches!(mode, Restore::Startup(RecoveryMode::Successor));
        self.reconcile_workflow_workers(exclusive).await?;
        if exclusive {
            for (app, generation) in self.state_store.pending_http_deployments()? {
                if let Err(error) = self.discard_http_deployment(&app, &generation).await {
                    tracing::error!(%app, %error, "Could not remove interrupted HTTP deployment");
                    errors.push(format!("{app}: {error}"));
                }
            }
        }
        let pending = self.state_store.pending_compose_deployments()?;
        for (app, project) in pending {
            self.restore_failures.write().remove(&app);
            let existing = apps
                .iter()
                .find(|persisted| persisted.config.deployment_id() == app);
            let was_compose = if let Some(persisted) = existing {
                let mut config = persisted.config.clone();
                let release_path = release_app_path(&self.runtime.data_dir, &config);
                if let Err(error) = apply_release_runtime_to_config(&mut config, release_path) {
                    // Missing/corrupt release metadata cannot establish who
                    // owns these containers. Leave them and the recovery marker
                    // intact so a running committed release is not destroyed.
                    tracing::error!(%app, %error, "Cannot determine interrupted Compose deployment ownership");
                    errors.push(format!("{app}: {error}"));
                    continue;
                }
                config.compose.is_some()
            } else {
                false
            };
            // Existing Compose apps reconcile the committed release below.
            // Interrupted first deployments (or standalone image -> Compose transitions)
            // have no committed Compose owner and must leave no live candidates.
            if !was_compose {
                match tako_compose::cleanup_pending_project(&project).await {
                    Ok(()) => {
                        if let Err(error) = self.state_store.clear_compose_deployment(&app) {
                            tracing::error!(%app, %error, "Could not clear interrupted Compose deployment marker");
                            let message = format!(
                                "could not clear interrupted Compose deployment marker: {error}"
                            );
                            errors.push(format!("{app}: {message}"));
                            if existing.is_none() {
                                self.record_restore_failure(&app, "", true, &message);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(%app, %error, "Could not clean interrupted Compose deployment");
                        let error =
                            format!("could not remove an interrupted Compose deployment: {error}");
                        if existing.is_none() {
                            // A first deployment: no app restores below to report it.
                            errors.push(format!("{app}: {error}"));
                            self.record_restore_failure(&app, "", true, &error);
                        } else {
                            pending_cleanup_errors.insert(app, error);
                        }
                    }
                }
            }
        }
        if apps.is_empty() {
            if strict && !errors.is_empty() {
                return Err(StateStoreError::InvalidData(errors.join("; ")));
            }
            return Ok(prepared);
        }

        tracing::info!(apps = apps.len(), "Restoring apps from durable state");

        for persisted in apps {
            let mut config = persisted.config.clone();
            let app_name = config.deployment_id();
            let routes = persisted.routes.clone();
            let errors_before = errors.len();
            self.restore_failures.write().remove(&app_name);
            if let Some(error) = pending_cleanup_errors.remove(&app_name) {
                errors.push(format!("{app_name}: {error}"));
            }

            let release_path = release_app_path(&self.runtime.data_dir, &config);
            if let Err(error) = apply_release_runtime_to_config(&mut config, release_path.clone()) {
                tracing::error!(app = %app_name, "Failed to restore app config: {}", error);
                errors.push(format!("{app_name}: {error}"));
                self.record_persisted_restore_failure(&persisted.config, &error);
                continue;
            }
            if let Err(error) =
                crate::release::restore_public_cache(&self.runtime.data_dir, &config).await
            {
                errors.push(format!("{app_name}: {error}"));
                self.record_persisted_restore_failure(&persisted.config, &error);
                continue;
            }
            if config.compose.is_none() {
                if let Some((requested_instances, max_instances)) =
                    clamp_instances_to_limit(&mut config)
                {
                    tracing::warn!(
                        app = %app_name,
                        requested_instances,
                        max_instances,
                        "Clamped restored app instance count to server maximum"
                    );
                }
            }
            let http = matches!(
                config.launch,
                crate::instances::ProjectLaunch::Container { .. }
            );
            // An on-demand replica may still be serving traffic despite its
            // minimum of zero. Reconnect it before deciding the app is idle.
            let should_start = http || config.compose.is_some() || config.min_instances > 0;
            match ensure_app_runtime_data_dirs(&self.runtime.data_dir, &app_name) {
                Ok(paths) => inject_app_data_dir_env(&mut config.env_vars, &paths),
                Err(error) => {
                    tracing::error!(app = %app_name, "Failed to prepare app data dirs: {}", error);
                    errors.push(format!("{app_name}: {error}"));
                    self.record_persisted_restore_failure(&persisted.config, &error);
                    continue;
                }
            }
            config.secrets = self.state_store.get_secrets(&app_name).unwrap_or_else(|e| {
                tracing::warn!(app = %app_name, "Failed to read secrets: {}", e);
                errors.push(format!("{app_name}: {e}"));
                HashMap::new()
            });
            if http
                && config.stopped
                && !config.http_generation.is_empty()
                && exclusive
                && let Some(path) = config.env_vars.get(crate::release::TAKO_APP_DATA_DIR_ENV)
                && let Err(error) = crate::container_runtime::cleanup_app_containers(path).await
            {
                errors.push(format!("{app_name}: {error}"));
                self.record_persisted_restore_failure(&persisted.config, &error);
                continue;
            }
            config.storages = self
                .state_store
                .get_storages(&app_name)
                .unwrap_or_else(|e| {
                    tracing::warn!(app = %app_name, "Failed to read storages: {}", e);
                    errors.push(format!("{app_name}: {e}"));
                    HashMap::new()
                });
            config.databases = match self.state_store.get_app_databases(&app_name) {
                Ok(bindings) => bindings,
                Err(e) => {
                    tracing::error!(app = %app_name, "Failed to read database bindings: {}", e);
                    errors.push(format!("{app_name}: {e}"));
                    continue;
                }
            };
            // Before the app's processes start, so they can reach them.
            self.databases
                .apply_bindings(&config.deployment_id(), &[&config.databases]);
            if config.compose.is_some() {
                // Re-bind the group's socket before re-attaching its SDK
                // containers. They keep the stored token.
                config.compose_token = self
                    .state_store
                    .get_compose_token(&app_name)
                    .unwrap_or_else(|e| {
                        tracing::warn!(app = %app_name, "Failed to read the Compose SDK token: {}", e);
                        errors.push(format!("{app_name}: {e}"));
                        None
                    });
            }
            if let Err(error) = self.prepare_container_sdk(&mut config) {
                tracing::error!(app = %app_name, %error, "Failed to prepare the SDK runtime");
                errors.push(format!("{app_name}: {error}"));
            }

            // An app whose own state could not be read is not registered, so
            // neither a request nor an operator can start it without that state.
            if errors.len() > errors_before {
                self.databases.remove_bindings(&app_name);
                self.retire_sdk_socket(&app_name).await;
                let error = app_restore_error(&app_name, &errors[errors_before..]);
                self.record_persisted_restore_failure(&config, &error);
                if strict {
                    break;
                }
                continue;
            }

            // An interrupted transition to Compose can leave the retired
            // standalone generation serving after the new commit.
            if config.compose.is_some() && !config.http_generation.is_empty() && exclusive {
                if let Err(error) = self
                    .discard_http_deployment(&app_name, &config.http_generation)
                    .await
                {
                    tracing::warn!(%app_name, %error, "Could not remove retired HTTP generation");
                } else {
                    config.http_generation.clear();
                    if let Err(error) = self.state_store.upsert_app(&config, &routes) {
                        tracing::error!(app = %app_name, %error, "Failed to persist restored release state");
                        errors.push(format!("{app_name}: {error}"));
                        self.databases.remove_bindings(&app_name);
                        self.retire_sdk_socket(&app_name).await;
                        let error = app_restore_error(&app_name, &errors[errors_before..]);
                        self.record_persisted_restore_failure(&persisted.config, &error);
                        if strict {
                            break;
                        }
                        continue;
                    }
                }
            }
            if http && config.http_generation.is_empty() {
                config.http_generation = nanoid::nanoid!(24);
                if let Err(error) = self.state_store.upsert_app(&config, &routes) {
                    tracing::error!(app = %app_name, %error, "Failed to persist restored release state");
                    errors.push(format!("{app_name}: {error}"));
                    self.databases.remove_bindings(&app_name);
                    self.retire_sdk_socket(&app_name).await;
                    let error = app_restore_error(&app_name, &errors[errors_before..]);
                    self.record_persisted_restore_failure(&persisted.config, &error);
                    if strict {
                        break;
                    }
                    continue;
                }
            }
            let app = self.project_manager.register_project(config.clone());
            self.load_balancer.register_project(app.clone());

            {
                let mut route_table = self.routes.write();
                route_table.set_config_routes(&config, routes);
            }

            if config.stopped && config.compose.is_none() {
                app.set_state(ProjectState::Stopped);
                self.cold_start.mark_failed(&app_name, "app_stopped");
                if let Err(error) = self
                    .finalize_release_inner(&app_name, &config.version)
                    .await
                {
                    tracing::warn!(app = %app_name, %error, "Could not finalize restored release");
                }
                continue;
            }
            if !config.stopped
                && let Err(error) = self.try_sync_app_workflows(&app_name, &release_path).await
            {
                if let StateStoreError::WorkflowStoreUnavailable(_) = error {
                    // A cold Compose worker needs its schedule endpoint at
                    // boot. Defer just this group, without holding up other
                    // apps or the management socket during broker election.
                    let defer = mode == Restore::Startup(RecoveryMode::Primary)
                        && config.compose.is_some()
                        && self.databases.kv.uses_broker();
                    tracing::warn!(app = %app_name, %error, defer, "Workflow store unavailable, retrying in the background");
                    self.workflows_waiting.lock().insert(
                        app_name.clone(),
                        crate::server_state::WaitingWorkflows {
                            version: config.version.clone(),
                            release_path: release_path.clone(),
                            fresh_revision: false,
                            cold_compose: defer.then(|| Arc::downgrade(&app)),
                        },
                    );
                    if defer {
                        app.set_state(ProjectState::Deploying);
                        if let Err(error) = self
                            .project_manager
                            .spawner()
                            .adopt_compose_ingresses(&app)
                            .await
                        {
                            tracing::warn!(app = %app_name, %error, "Waiting for full Compose recovery");
                        }
                        continue;
                    }
                } else {
                    errors.push(format!("{app_name}: {error}"));
                }
            }
            if strict && !errors.is_empty() {
                break;
            }
            // Without strict mode the other apps still restore. This one is
            // unregistered again, as if its state had failed to read: nothing
            // has started it yet, and a cold start must not.
            if errors.len() > errors_before {
                self.project_manager.remove_project(&app_name);
                self.load_balancer.unregister_app(&app_name);
                self.routes.write().remove_app_routes(&app_name);
                self.databases.remove_bindings(&app_name);
                self.retire_sdk_socket(&app_name).await;
                let error = app_restore_error(&app_name, &errors[errors_before..]);
                self.record_persisted_restore_failure(&config, &error);
                continue;
            }

            if should_start {
                let cold_start = if http {
                    exclusive
                } else {
                    mode == Restore::Startup(RecoveryMode::Primary)
                };
                prepared.push((app, cold_start));
            } else {
                app.set_state(ProjectState::Idle);
                self.cold_start.reset(&app_name);
                if let Err(error) = self
                    .finalize_release_inner(&app_name, &config.version)
                    .await
                {
                    tracing::warn!(app = %app_name, %error, "Could not finalize restored release");
                }
                tracing::info!(app = %app_name, "Restored on-demand app in idle state");
            }
        }

        if strict && !errors.is_empty() {
            return Err(StateStoreError::InvalidData(errors.join("; ")));
        }
        if !errors.is_empty() {
            tracing::error!(
                failed = errors.len(),
                detail = %errors.join("; "),
                "Some persisted apps failed to restore; other apps remain available"
            );
        }
        Ok(prepared)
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

    /// An app a restore could not register keeps no routes or instances, so
    /// status reports it from here rather than from the app manager.
    fn record_restore_failure(
        &self,
        app_name: &str,
        version: &str,
        compose: bool,
        error: &impl std::fmt::Display,
    ) {
        self.restore_failures.write().insert(
            app_name.to_string(),
            super::RestoreFailure {
                version: version.to_string(),
                compose,
                error: format!("Restore failed: {error}"),
            },
        );
    }

    fn record_persisted_restore_failure(
        &self,
        config: &crate::instances::ProjectConfig,
        error: &impl std::fmt::Display,
    ) {
        self.record_restore_failure(
            &config.deployment_id(),
            &config.version,
            config.compose.is_some(),
            error,
        );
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

/// This app's entries of the run-wide error list, without their app prefix.
fn app_restore_error(app_name: &str, errors: &[String]) -> String {
    let prefix = format!("{app_name}: ");
    errors
        .iter()
        .map(|error| error.strip_prefix(&prefix).unwrap_or(error))
        .collect::<Vec<_>>()
        .join("; ")
}
