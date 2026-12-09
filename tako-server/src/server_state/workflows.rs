use super::*;
use tako_workflows::manager::{PreparedWorkflow, ScheduleActivation};

pub(crate) struct WorkflowBindings<'a> {
    pub(crate) secrets: &'a HashMap<String, String>,
    pub(crate) storages: &'a HashMap<String, tako_core::StorageBinding>,
    pub(crate) databases: &'a HashMap<String, tako_core::DatabaseConnection>,
    pub(crate) kv: &'a HashMap<String, tako_core::KvConnection>,
    /// The hosted store of the app's workflow runs, from its `@workflows`
    /// binding. A release that defines workflows gets no runtime without it.
    pub(crate) store: Option<tako_workflows::WorkflowStoreConfig>,
    /// Whether such a release fails instead, as a deploy does: only a full
    /// client can provision the database, so the deploy must not seem to
    /// succeed without it.
    pub(crate) require_store: bool,
}

impl ServerState {
    /// Reconcile workflow + channel runtime support for the active release.
    ///
    /// Deploys, restores, and secret rotations all funnel through here so the
    /// worker runtime follows the current release and its current secrets. If a
    /// new release drops the configured workflows directory, any previously
    /// managed worker is drained and removed.
    pub(crate) async fn sync_app_workflows(&self, app_name: &str, release_path: &std::path::Path) {
        if self.is_draining() {
            return;
        }
        if let Err(error) = self.try_sync_app_workflows(app_name, release_path).await {
            tracing::warn!(app = app_name, %error, "Failed to synchronize workflows");
        }
    }

    pub(crate) async fn try_sync_app_workflows(
        &self,
        app_name: &str,
        release_path: &std::path::Path,
    ) -> Result<(), StateStoreError> {
        let activation =
            ScheduleActivation::Recover(self.state_store.workflow_schedule_revision(app_name)?);
        self.sync_app_workflows_as(app_name, release_path, activation)
            .await
            .map(|_| ())
    }

    /// Reinstall the runtime of the committed release a failed deployment
    /// fell back to. The candidate's workers may have registered its
    /// schedules already, so the restored release takes a newer revision
    /// than the candidate's, and keeps it for later recoveries.
    /// If its database does not answer, the candidate's runtime stops and a
    /// background task restores the release's once it does.
    pub(crate) async fn restore_app_workflows(
        &self,
        app_name: &str,
        version: &str,
        release_path: &std::path::Path,
    ) {
        if self.is_draining() {
            return;
        }
        let Err(error) = self.reinstall_app_workflows(app_name, release_path).await else {
            return;
        };
        tracing::warn!(app = app_name, %error, "Failed to restore workflows");
        self.workflows.retire(app_name);
        if matches!(error, StateStoreError::WorkflowStoreUnavailable(_)) {
            self.workflows_waiting.lock().insert(
                app_name.to_string(),
                crate::server_state::WaitingWorkflows {
                    version: version.to_string(),
                    release_path: release_path.to_path_buf(),
                    fresh_revision: true,
                },
            );
        }
    }

    /// Install the release's runtime under a new schedule revision, and keep
    /// that revision for later recoveries.
    async fn reinstall_app_workflows(
        &self,
        app_name: &str,
        release_path: &std::path::Path,
    ) -> Result<(), StateStoreError> {
        let revision = self
            .sync_app_workflows_as(app_name, release_path, ScheduleActivation::Deploy)
            .await?;
        if let Some(revision) = revision {
            self.state_store
                .set_workflow_schedule_revision(app_name, revision)?;
        }
        Ok(())
    }

    /// Install the release's runtime and return its schedule revision.
    async fn sync_app_workflows_as(
        &self,
        app_name: &str,
        release_path: &std::path::Path,
        activation: ScheduleActivation,
    ) -> Result<Option<i64>, StateStoreError> {
        let secrets = self.state_store.get_secrets(app_name)?;
        let storages = self.state_store.get_storages(app_name)?;
        let bindings = self.state_store.get_app_databases(app_name)?;
        let databases = self.databases.connections(&bindings);
        let kv = crate::databases::kv_connections(&bindings);
        let prepared = self
            .prepare_app_workflows(
                app_name,
                release_path,
                WorkflowBindings {
                    secrets: &secrets,
                    storages: &storages,
                    databases: &databases,
                    kv: &kv,
                    // The committed binding, through the same resolver
                    // operator commands use.
                    store: self.workflows.workflow_store_config(app_name),
                    require_store: false,
                },
                activation,
            )
            .await?;
        let revision = prepared
            .as_ref()
            .and_then(|runtime| runtime.schedule_revision());
        self.install_app_workflows(app_name, prepared);
        Ok(revision)
    }

    pub(crate) fn install_app_workflows(&self, app_name: &str, prepared: Option<PreparedWorkflow>) {
        match prepared {
            Some(runtime) => self.workflows.install(app_name, runtime),
            None => self.workflows.retire(app_name),
        }
    }

    pub(crate) async fn prepare_app_workflows(
        &self,
        app_name: &str,
        release_path: &std::path::Path,
        bindings: WorkflowBindings<'_>,
        activation: ScheduleActivation,
    ) -> Result<Option<PreparedWorkflow>, StateStoreError> {
        let manifest = match crate::app_command::load_release_manifest(release_path) {
            Ok(manifest) => manifest,
            Err(e) => {
                tracing::warn!(app = app_name, error = %e, "Skipping workflow engine: could not load release manifest");
                return Err(StateStoreError::InvalidData(e.to_string()));
            }
        };
        let app_path = match manifest.working_dir(release_path) {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!(app = app_name, error = %e, "Skipping workflow engine: invalid app_dir in manifest");
                return Err(StateStoreError::InvalidData(e.to_string()));
            }
        };
        let compose = manifest.release_kind == crate::app_command::ReleaseKind::Compose;
        if compose
            && !manifest
                .compose
                .as_ref()
                .is_some_and(|compose| compose.has_sdk_services())
        {
            return Ok(None);
        }
        let data_paths = match ensure_app_runtime_data_dirs(&self.runtime.data_dir, app_name) {
            Ok(paths) => paths,
            Err(error) => {
                tracing::warn!(app = app_name, error = %error, "Skipping workflow engine: failed to prepare app data dirs");
                return Err(StateStoreError::InvalidData(error.to_string()));
            }
        };
        if compose {
            // Workers are always-on Compose services that reach the group's
            // pinned socket. Tako never spawns them. Every group with an SDK
            // service gets a runtime, so HTTP services can enqueue first.
            let build = manifest
                .env_vars
                .get("TAKO_BUILD")
                .filter(|build| !build.is_empty())
                .cloned()
                .unwrap_or_else(|| manifest.version.clone());
            let Some(store) = bindings.store else {
                return without_store(app_name, bindings.require_store);
            };
            return self
                .workflows
                .prepare(
                    store,
                    manifest.workflow_retention_ms,
                    tako_workflows::WorkerSpec::external(app_name, &build),
                    activation,
                )
                .await
                .map(Some)
                .map_err(workflow_error);
        }
        let internal_socket = self.workflows.socket_path();

        let WorkflowBindings {
            secrets,
            storages,
            databases,
            kv,
            store,
            require_store,
        } = bindings;
        let mut worker_env = manifest.env_vars.clone();
        // Older manifests can omit the version. Their release directory still
        // identifies the build used by the server during deploy and recovery.
        let build = if manifest.version.is_empty() {
            release_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
        } else {
            &manifest.version
        };
        worker_env.insert("TAKO_BUILD".into(), build.to_string());
        inject_app_data_dir_env(&mut worker_env, &data_paths);

        let mut workflow_lanes = Vec::new();
        let worker_command = match manifest.release_kind {
            crate::app_command::ReleaseKind::Container => {
                let Some(run) = manifest.workflow_run.as_deref() else {
                    return Ok(None);
                };
                let engine = match detect_container_engine() {
                    Ok(engine) => engine,
                    Err(error) => {
                        tracing::warn!(app = app_name, error = %error, "Skipping workflow engine: container engine not available");
                        return Err(StateStoreError::InvalidData(error.to_string()));
                    }
                };
                let image = match release_image(&manifest) {
                    Ok(image) => image,
                    Err(error) => {
                        tracing::warn!(app = app_name, error = %error, "Skipping workflow engine: invalid container image tag");
                        return Err(StateStoreError::InvalidData(error.to_string()));
                    }
                };
                crate::process_output::during_preparation(
                    self.drain_flag(),
                    crate::container_runtime::ensure_release_image(
                        &self.runtime.data_dir,
                        app_name,
                        build,
                        &image,
                    ),
                )
                .await
                .map_err(StateStoreError::InvalidData)?;
                worker_env.insert(
                    tako_core::instance_env::TAKO_APP_NAME_ENV.to_string(),
                    app_name.to_string(),
                );
                worker_env.insert(
                    tako_core::instance_env::TAKO_INTERNAL_SOCKET_ENV.to_string(),
                    internal_socket.display().to_string(),
                );
                let token = nanoid::nanoid!(32);
                let container_env = build_container_run_env(
                    &worker_env,
                    &token,
                    secrets,
                    storages,
                    crate::container_runtime::DEFAULT_CONTAINER_PORT,
                    &manifest.container_options,
                )
                .into_iter()
                .collect();
                let args = match build_container_workflow_run_args(
                    &image,
                    &worker_env,
                    &token,
                    secrets,
                    storages,
                    run,
                    &internal_socket,
                    &manifest.container_options,
                ) {
                    Ok(args) => args,
                    Err(error) => {
                        tracing::warn!(app = app_name, error = %error, "Skipping workflow engine: invalid container workflow run");
                        return Err(StateStoreError::InvalidData(error.to_string()));
                    }
                };
                worker_env = container_env;
                std::iter::once(std::ffi::OsString::from(engine.binary()))
                    .chain(args.into_iter().map(std::ffi::OsString::from))
                    .collect()
            }
            crate::app_command::ReleaseKind::Native => {
                let native = manifest.native().map_err(StateStoreError::InvalidData)?;
                let server_name = self
                    .runtime
                    .network_member_name
                    .as_deref()
                    .or(self.runtime.server_name.as_deref());
                let workers = native.workers_for_server(server_name);
                if workers.is_empty() {
                    return Ok(None);
                }
                manifest
                    .validate_native(release_path)
                    .map_err(StateStoreError::InvalidData)?;
                worker_env.remove("TAKO_BOOTSTRAP_DATA");
                worker_env.insert(
                    tako_core::native_release::TAKO_RELEASE_ROLE.into(),
                    "worker".into(),
                );
                for (name, worker) in workers {
                    let command = worker
                        .command
                        .resolve(release_path, native.target)
                        .map_err(StateStoreError::InvalidData)?
                        .into_iter()
                        .map(std::ffi::OsString::from)
                        .collect();
                    workflow_lanes.push(tako_workflows::WorkerLane {
                        name: name.clone(),
                        workers: worker.workers,
                        concurrency: worker.concurrency,
                        command: Some(command),
                    });
                }
                Vec::new()
            }
            crate::app_command::ReleaseKind::Compose => return Ok(None),
        };
        let isolation = if manifest.release_kind == crate::app_command::ReleaseKind::Container {
            None
        } else {
            match crate::isolation::app_process_isolation(&self.runtime.data_dir, app_name) {
                Ok(isolation) => Some(isolation),
                Err(error) => {
                    tracing::warn!(app = app_name, error = %error, "Skipping workflow engine: failed to prepare app isolation");
                    return Err(StateStoreError::InvalidData(error.to_string()));
                }
            }
        };

        self.ensure_internal_socket_started()?;
        let Some(store) = store else {
            return without_store(app_name, require_store);
        };
        let mut spec = crate::workflows::worker_spec_for_command(
            app_name,
            0,
            500,
            300_000,
            &internal_socket,
            worker_command,
            &app_path,
            worker_env,
            secrets.clone(),
            storages.clone(),
            isolation,
        );
        spec.lanes = workflow_lanes;
        // Containerized workers have no loopback route to the database host.
        if manifest.release_kind == crate::app_command::ReleaseKind::Native {
            spec.databases = databases.clone();
            spec.kv = kv.clone();
        }
        self.workflows
            .prepare(store, manifest.workflow_retention_ms, spec, activation)
            .await
            .map(Some)
            .map_err(workflow_error)
    }

    /// Start the workflow runtimes that recovery left waiting for their
    /// database. An app deployed, stopped or removed since then is dropped:
    /// its own operation decided its runtime.
    pub(crate) async fn retry_waiting_workflows(&self) {
        let waiting: Vec<_> = self
            .workflows_waiting
            .lock()
            .iter()
            .map(|(app, waiting)| (app.clone(), waiting.clone()))
            .collect();
        for (app_name, waiting) in waiting {
            if self.is_draining() {
                return;
            }
            let lock = self.get_deploy_lock(&app_name).await;
            let _guard = lock.lock().await;
            // A drain may have begun while this waited for the lock.
            if self.is_draining() {
                return;
            }
            let current = self.app_manager.get_app(&app_name).filter(|app| {
                let config = app.config.read();
                config.version == waiting.version && !config.stopped
            });
            // A retired runtime may still drain; only a running one, which a
            // deploy installed meanwhile, ends the wait.
            if current.is_some() && !self.workflows.is_running(&app_name) {
                let release_path = &waiting.release_path;
                let started = if waiting.fresh_revision {
                    self.reinstall_app_workflows(&app_name, release_path).await
                } else {
                    self.try_sync_app_workflows(&app_name, release_path).await
                };
                match started {
                    Err(StateStoreError::WorkflowStoreUnavailable(_)) => continue,
                    Err(error) => {
                        tracing::warn!(app = %app_name, %error, "Failed to start workflows")
                    }
                    Ok(()) => tracing::info!(app = %app_name, "Started workflows"),
                }
            }
            self.workflows_waiting.lock().remove(&app_name);
        }
    }
}

/// A database that did not answer stays retryable.
fn workflow_error(error: tako_workflows::manager::WorkflowManagerError) -> StateStoreError {
    if error.is_unavailable() {
        StateStoreError::WorkflowStoreUnavailable(error.to_string())
    } else {
        StateStoreError::InvalidData(error.to_string())
    }
}

/// A release defines workflows, but its environment has no workflow
/// database: deploys from a full client provision one. A deploy fails
/// without it; recovery starts the app without its workflow engine.
fn without_store(app: &str, require: bool) -> Result<Option<PreparedWorkflow>, StateStoreError> {
    if require {
        return Err(StateStoreError::InvalidData(format!(
            "this release runs workflows, but {app} has no workflow database; deploy once with full access to provision it"
        )));
    }
    tracing::warn!(
        app,
        "Skipping workflow engine: the environment has no workflow database; deploy it again from a full client"
    );
    Ok(None)
}
