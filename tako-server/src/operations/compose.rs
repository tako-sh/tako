use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::instances::{ProjectConfig, RollingUpdateConfig, RollingUpdater};
use crate::socket::{ProjectState, Response};

pub(super) struct ComposeDeployment {
    pub config: ProjectConfig,
    pub routes: Vec<String>,
    pub ssl: Option<tako_core::SslBinding>,
    /// A deploy fails when an SDK group has no workflow database; scaling,
    /// starting and stopping keep the group running without one.
    pub require_workflow_store: bool,
}

impl crate::ServerState {
    /// Caller holds the per-app deployment lock. Preparation and application
    /// readiness precede the durable commit; cleanup follows traffic draining.
    pub(super) fn deploy_compose(
        &self,
        request: ComposeDeployment,
    ) -> impl Future<Output = Response> {
        // This branch is reachable from deploy, scale, start and stop. Don't
        // embed a full rollout in each branch of the management dispatcher.
        Box::pin(self.perform_compose_deployment(request))
    }

    async fn perform_compose_deployment(&self, request: ComposeDeployment) -> Response {
        let ComposeDeployment {
            mut config,
            routes,
            ssl,
            require_workflow_store,
        } = request;
        let app_name = config.deployment_id();
        if config.compose.as_ref().map(|c| {
            c.routes(&config.environment)
                .into_iter()
                .collect::<BTreeSet<_>>()
        }) != Some(routes.iter().cloned().collect())
        {
            return Response::error("Compose routes must match the service routes in the release");
        }
        // Build the runtime with the previous stop intent intact: if this
        // rollout fails, predecessor recovery must still skip dependencies the
        // operator stopped, even ones the new release removes. Only the
        // configuration committed below drops services that no longer exist.
        // SDK containers need the group's token and socket before they start.
        if let Err(error) = self.prepare_container_sdk(&mut config) {
            return Response::error(error);
        }
        let runtime = match crate::compose_runtime::for_config(&config) {
            Ok(runtime) => runtime,
            Err(error) => return Response::error(error),
        };
        config.compose_stopped.retain(|service| {
            config
                .compose
                .as_ref()
                .unwrap()
                .services
                .contains_key(service)
        });
        let mut rollout = match runtime.begin_rollout().await {
            Ok(rollout) => rollout,
            Err(error) => return Response::error(error),
        };
        rollout.set_readiness_gate(self.project_manager.spawner().readiness.clone());
        let replicas = rollout.replicas();
        config.min_instances = runtime.ingress_count(&replicas);
        config
            .compose_replicas
            .retain(|service, _| replicas.contains_key(service));
        // Prepare the release's workflow runtime and install it before its SDK
        // containers start: workers register schedules only for the current
        // build.
        let release_path =
            crate::release::app_release_root(&self.runtime.data_dir, &app_name, &config.version);
        let sdk_workflows = !config.stopped
            && config
                .compose
                .as_ref()
                .is_some_and(|compose| compose.has_sdk_services());
        let mut schedule_revision = None;
        let mut workflows = None;
        // The bindings served until this deployment commits.
        let previous_databases = if sdk_workflows {
            self.state_store
                .get_app_databases(&app_name)
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        if sdk_workflows {
            // The workflow store opens with the new binding's token, so the
            // host must know it first; the running group's tokens stay valid.
            self.databases
                .apply_bindings(&app_name, &[&previous_databases, &config.databases]);
            if config.sdk_socket_dir.is_some()
                && let Err(error) = self.proxy_progress.wait_for_bindings().await
            {
                self.databases
                    .apply_bindings(&app_name, &[&previous_databases]);
                return Response::error(format!(
                    "SQL gateway did not confirm the deployment: {error}"
                ));
            }
            let prepared = self
                .prepare_app_workflows(
                    &app_name,
                    &release_path,
                    crate::server_state::WorkflowBindings {
                        install_key: None,
                        secrets: &tako_core::bootstrap::project_secrets(&config.secrets),
                        storages: &config.storages,
                        databases: &HashMap::new(),
                        kv: &HashMap::new(),
                        store: crate::databases::workflow_store(&app_name, &config.databases),
                        require_store: require_workflow_store,
                    },
                    tako_workflows::manager::ScheduleActivation::Deploy,
                )
                .await;
            match prepared {
                Ok(prepared) => {
                    schedule_revision = prepared.as_ref().and_then(|p| p.schedule_revision());
                    workflows = Some(prepared);
                }
                Err(error) => {
                    self.databases
                        .apply_bindings(&app_name, &[&previous_databases]);
                    return Response::error(format!("Deploy failed to prepare workflows: {error}"));
                }
            }
        }
        let updates: Vec<_> = rollout.changes().into_iter().map(|(service, order)| serde_json::json!({
            "service": service,
            "order": match order { tako_compose::UpdateOrder::StartFirst => "start-first", tako_compose::UpdateOrder::StopFirst => "stop-first" },
        })).collect();
        let default_ssl = tako_core::SslBinding::default();
        for route in &routes {
            self.ensure_route_certificate_with_ssl(
                &app_name,
                route.split('/').next().unwrap_or(route),
                ssl.as_ref().unwrap_or(&default_ssl),
            )
            .await;
        }
        if let Err(error) = self
            .state_store
            .begin_compose_deployment(&app_name, &runtime.project)
        {
            if sdk_workflows {
                self.databases
                    .apply_bindings(&app_name, &[&previous_databases]);
            }
            return Response::error(format!(
                "Could not record pending Compose deployment: {error}"
            ));
        }
        let existing = self.project_manager.get_project(&app_name);
        let previous = existing
            .as_ref()
            .map(|app| (app.config.read().clone(), app.state()));
        config.apply_internal_defaults();
        let app = existing.unwrap_or_else(|| {
            let app = self.project_manager.register_project(config.clone());
            self.load_balancer.register_project(app.clone());
            app
        });
        let replacing_unadopted = app.startup_retry.lock().is_some();
        app.set_state(ProjectState::Deploying);
        let mut instances = Vec::new();
        let updater = Arc::new(RollingUpdater::new(
            self.project_manager.spawner(),
            RollingUpdateConfig::default(),
        ));
        if let Some(prepared) = workflows {
            // From here on, a failure reinstalls the previous runtime.
            self.install_app_workflows(&app_name, prepared);
        }
        let result: Result<_, String> = async {
            rollout.apply().await?;
            for web in rollout.ingresses() {
                let instance =
                    app.allocate_compose_instance(&runtime, &web.service, &config.version);
                app.suppress_instance_routing(&instance.id);
                instances.push(instance.clone());
                self.project_manager
                    .spawner()
                    .attach_compose(&app, instance, &runtime, web, &config)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            updater
                .wait_for_stable_health(&instances)
                .await
                .map_err(|e| e.to_string())?;
            let _lifecycle = app.lifecycle_gate.write().await;
            let old_instances: Vec<_> = app
                .get_instances()
                .into_iter()
                .filter(|old| !instances.iter().any(|new| new.id == old.id))
                .collect();
            app.enable_rollout_routing(&instances, &old_instances, || {
                self.state_store
                    .commit_deployment(&config, &routes, ssl.as_ref(), schedule_revision)
                    .map_err(|e| format!("Could not commit Compose deployment: {e}"))?;
                app.update_config(config.clone());
                app.reset_recovery();
                app.set_compose_desired_replicas(replicas.clone());
                self.routes
                    .write()
                    .set_config_routes(&config, routes.clone());
                self.channel_credentials_generation
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                for instance in &instances {
                    instance.own_compose_container(true);
                }
                Ok(())
            })?;
            Ok(old_instances)
        }
        .await;

        let old_instances = match result {
            Ok(old_instances) => old_instances,
            Err(error) => {
                // Nothing committed, so the previous bindings stay served.
                if sdk_workflows {
                    self.databases
                        .apply_bindings(&app_name, &[&previous_databases]);
                }
                // The transaction owns containers; killing this logical instance
                // only detaches its log client until ownership has been committed.
                for instance in &instances {
                    let _ = instance.kill().await;
                    app.remove_instance(&instance.id);
                }
                let mut recovery = rollout.rollback().await;
                if sdk_workflows {
                    // Restore the previous release's runtime, which its workers
                    // and schedules belong to.
                    match &previous {
                        Some((previous_config, _)) if !previous_config.stopped => {
                            let previous_release = crate::release::app_release_root(
                                &self.runtime.data_dir,
                                &app_name,
                                &previous_config.version,
                            );
                            self.restore_app_workflows(
                                &app_name,
                                &previous_config.version,
                                &previous_release,
                            )
                            .await;
                        }
                        _ => self.workflows.retire(&app_name),
                    }
                }
                if let Some((previous_config, previous_state)) = previous {
                    if recovery.is_ok() && previous_config.compose.is_some() {
                        recovery = self
                            .project_manager
                            .spawner()
                            .restore_previous_compose(&app)
                            .await
                            .map_err(|e| e.to_string());
                    }
                    app.set_state(if recovery.is_ok() {
                        previous_state
                    } else {
                        ProjectState::Error
                    });
                } else if recovery.is_ok() {
                    self.project_manager.remove_project(&app_name);
                    self.load_balancer.unregister_app(&app_name);
                } else {
                    app.set_state(ProjectState::Error);
                }
                let message = match recovery {
                    Ok(()) => {
                        if let Err(pending_error) =
                            self.state_store.clear_compose_deployment(&app_name)
                        {
                            tracing::warn!(app = %app_name, %pending_error, "Could not clear recovered Compose deployment marker");
                        }
                        format!("Deploy failed; previous containers restored: {error}")
                    }
                    Err(recovery_error) => {
                        format!("Deploy failed: {error}; Compose recovery failed: {recovery_error}")
                    }
                };
                app.set_last_error(message.clone());
                return Response::error(message);
            }
        };

        // From here onward the new release is authoritative, including after
        // process termination. Cleanup failures must not roll its metadata back.
        let mut drains = tokio::task::JoinSet::new();
        for old in &old_instances {
            if instances
                .iter()
                .any(|instance| old.compose_container_id() == instance.compose_container_id())
            {
                // An unchanged HTTP container transfers ownership to the new
                // logical release. Retiring the old log client cannot stop it.
                old.own_compose_container(false);
            }
        }
        if replacing_unadopted {
            // Some previous replicas have no logical instance on this agent.
            crate::management_rpc::wait_for_cutover(
                self.proxy_progress.detached_project_idle(&app_name, &app),
            )
            .await;
        } else if !old_instances.is_empty() {
            self.proxy_progress.before_retirement().await;
        }
        for old in &old_instances {
            let app = app.clone();
            let old = old.clone();
            let updater = updater.clone();
            drains.spawn(async move { updater.drain_and_stop(&app, &old).await });
        }
        let mut cleanup_errors = Vec::new();
        if let Err(error) = app.sync_compose_logs(&runtime, rollout.containers()).await {
            cleanup_errors.push(error);
        }
        while let Some(result) = drains.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => cleanup_errors.push(error.to_string()),
                Err(error) => cleanup_errors.push(format!("Replica drain failed: {error}")),
            }
        }
        if let Err(error) = rollout.finish().await {
            cleanup_errors.push(error);
        }
        // Requests admitted before the traffic switch still need the old
        // SQL and KV grants until their containers have drained.
        self.databases
            .apply_bindings(&app_name, &[&config.databases]);
        if config.sdk_socket_dir.is_none() {
            // No SDK container of this release, or of its retired
            // predecessors, still uses the group's socket.
            self.retire_sdk_socket(&app_name).await;
        }
        let cleanup_error = (!cleanup_errors.is_empty()).then(|| cleanup_errors.join("; "));
        app.set_state(if config.stopped {
            ProjectState::Stopped
        } else {
            ProjectState::Running
        });
        if let Some(error) = &cleanup_error {
            app.set_last_error(format!(
                "Deployment activated; old container cleanup pending: {error}"
            ));
        } else {
            app.clear_last_error();
        }
        crate::runtime_events::update_instance_count_metric(&app_name, &app);
        if config.stopped {
            self.cold_start.mark_failed(&app_name, "app_stopped");
            self.workflows
                .stop(&app_name, std::time::Duration::from_secs(120))
                .await;
        } else if !sdk_workflows {
            // SDK groups installed their runtime before the rollout.
            self.sync_app_workflows(&app_name, &release_path).await;
        }
        Response::ok(serde_json::json!({
            "status":"deployed", "app":app_name, "version":config.version,
            "new_app":previous.is_none(), "updates":updates, "cleanup_error":cleanup_error,
            "replicas":replicas, "replica_overrides":config.compose_replicas,
        }))
    }

    /// Caller holds the per-app deployment lock. Scaling uses the same durable
    /// commit and rollback boundary as deployment, including when only a worker changes.
    pub(super) async fn scale_compose(
        &self,
        mut config: ProjectConfig,
        requested: Option<u8>,
        service: Option<&str>,
    ) -> Response {
        let service = match service {
            Some(service) => service.to_owned(),
            None => match config.compose.as_ref().unwrap().default_service() {
                Ok(service) => service.to_owned(),
                Err(error) => return Response::error(error),
            },
        };
        if let Some(count) = requested {
            config
                .compose_replicas
                .insert(service.clone(), u32::from(count));
        } else {
            config.compose_replicas.remove(&service);
        }
        let runtime = match crate::compose_runtime::for_config(&config) {
            Ok(runtime) => runtime,
            Err(error) => return Response::error(error),
        };
        let plan = match runtime.begin_rollout().await {
            Ok(plan) => plan,
            Err(error) => return Response::error(error),
        };
        let Some(count) = plan.configured_replicas().get(&service).copied() else {
            return Response::error(format!("Unknown Compose service '{service}'"));
        };
        let stopped = config.stopped || config.compose_stopped.contains(&service);
        match self.apply_compose_config(config).await {
            Response::Ok { mut data } => {
                data["status"] = serde_json::json!("scaled");
                data["service"] = serde_json::json!(service);
                data["instances"] = serde_json::json!(count);
                data["requested_instances"] = serde_json::json!(requested);
                data["stopped"] = serde_json::json!(stopped);
                Response::Ok { data }
            }
            error => error,
        }
    }

    pub(super) async fn set_compose_running(
        &self,
        mut config: ProjectConfig,
        service: Option<&str>,
        running: bool,
    ) -> Response {
        if let Some(service) = service {
            if !config
                .compose
                .as_ref()
                .unwrap()
                .services
                .contains_key(service)
            {
                return Response::error(format!(
                    "'{service}' is not a Tako app in this group; individual start/stop requires x-tako"
                ));
            }
            if running && config.stopped {
                return Response::error("The application group is stopped; start the group first");
            }
            if running {
                config.compose_stopped.remove(service);
            } else {
                config.compose_stopped.insert(service.to_owned());
            }
        } else {
            config.stopped = !running;
        }
        match self.apply_compose_config(config).await {
            Response::Ok { mut data } => {
                data["status"] = serde_json::json!(if running { "started" } else { "stopped" });
                data["service"] = serde_json::json!(service);
                Response::Ok { data }
            }
            error => error,
        }
    }

    /// Only SDK containers receive the read-only mount. Compose also needs
    /// a persistent token, so an unchanged service can survive a rollout.
    pub(crate) fn prepare_container_sdk(&self, config: &mut ProjectConfig) -> Result<(), String> {
        if !config
            .compose
            .as_ref()
            .map_or(config.container_options.sdk, |c| c.has_sdk_services())
        {
            config.sdk_socket_dir = None;
            return Ok(());
        }
        let app = config.deployment_id();
        if config.compose.is_some() && config.compose_token.is_none() {
            let stored = self
                .state_store
                .get_compose_token(&app)
                .map_err(|e| format!("Could not read the Compose SDK token: {e}"))?;
            config.compose_token = Some(match stored {
                Some(token) => token,
                None => generate_compose_token()?,
            });
        }
        config.sdk_socket_dir = Some(self.prepare_sdk_socket(&app)?);
        Ok(())
    }

    /// The parent is accessible only to Tako. Inside the container an
    /// arbitrary image UID may connect, but cannot replace either socket.
    pub(crate) fn prepare_sdk_socket(&self, app: &str) -> Result<std::path::PathBuf, String> {
        let data = crate::release::app_runtime_data_paths(&self.runtime.data_dir, app);
        let project = tako_compose::production_project(&data.app);
        let directory =
            crate::compose_runtime::prepare_socket_dir(&self.runtime.data_dir, &project)?;
        self.workflows
            .start_pinned_socket(app, &directory.join(tako_compose::SDK_SOCKET_FILE), 0o666)
            .map_err(|e| format!("Could not start the app internal socket: {e}"))?;
        self.databases
            .start_app_socket(app, &directory)
            .map_err(|e| format!("Could not start the app SQL socket: {e}"))?;
        Ok(directory)
    }

    pub(crate) async fn retire_sdk_socket(&self, app: &str) {
        self.databases.stop_app_socket(app);
        if let Some(path) = self.workflows.stop_pinned_socket(app).await
            && let Some(directory) = path.parent()
        {
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    pub(super) async fn apply_compose_config(&self, config: ProjectConfig) -> Response {
        let app = config.deployment_id();
        let ssl = match self.state_store.get_ssl(&app) {
            Ok(ssl) => ssl,
            Err(error) => {
                return Response::error(format!("Could not load deployment credentials: {error}"));
            }
        };
        // Persisted route rows can have a different order after a restart.
        // The release's per-service metadata remains authoritative.
        let routes = config.compose.as_ref().unwrap().routes(&config.environment);
        self.deploy_compose(ComposeDeployment {
            config,
            routes,
            ssl,
            require_workflow_store: false,
        })
        .await
    }
}

/// One random 32-byte token per group. Stored rather than derived, so it can
/// be rotated later.
fn generate_compose_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("Could not generate the Compose SDK token: {e}"))?;
    Ok(hex::encode(bytes))
}
