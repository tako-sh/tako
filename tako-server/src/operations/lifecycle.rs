use crate::instances::{Project, RollingUpdateConfig, validate_requested_instances};
use crate::metrics;
use crate::release::{app_root, requested_deployment_identity};
use crate::socket::{InstanceState, ProjectState, Response};
use std::sync::Arc;
use std::time::Duration;

impl crate::ServerState {
    pub(crate) async fn start_app(&self, app_name: &str, service: Option<&str>) -> Response {
        self.set_app_running(app_name, service, true).await
    }

    pub(crate) async fn stop_project(&self, app_name: &str, service: Option<&str>) -> Response {
        self.set_app_running(app_name, service, false).await
    }

    async fn set_app_running(
        &self,
        app_name: &str,
        service: Option<&str>,
        running: bool,
    ) -> Response {
        tracing::info!(app = app_name, service, running, "Setting app lifecycle");
        let lock = self.get_deploy_lock(app_name).await;
        let _guard = lock.lock().await;

        let Some(app) = self.project_manager.get_project(app_name) else {
            return Response::error(format!("App not found: {app_name}"));
        };
        let previous = app.config.read().clone();
        if previous.compose.is_some() {
            return self.set_compose_running(previous, service, running).await;
        }
        if service.is_some() {
            return Response::error("--service requires a Compose application group");
        }
        let _lifecycle = app.lifecycle_gate.write().await;
        let routes = self.routes.read().routes_for_app(app_name);
        let mut config = previous.clone();
        config.stopped = !running;
        if running {
            if !previous.stopped && app.state() == ProjectState::Running {
                return Response::ok(serde_json::json!({"status":"started", "app":app_name}));
            }
            let previous_state = app.state();
            app.update_config(config.clone());
            self.cold_start.reset(app_name);
            let result = async {
                self.project_manager
                    .start_project_locked(&app)
                    .await
                    .map_err(|e| e.to_string())?;
                if config.min_instances == 0 && app.get_instances().is_empty() {
                    self.project_manager
                        .spawner()
                        .spawn(&app, app.allocate_instance())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let release = crate::release::app_release_root(
                    &self.runtime.data_dir,
                    app_name,
                    &config.version,
                );
                self.try_sync_app_workflows(app_name, &release)
                    .await
                    .map_err(|e| e.to_string())?;
                self.state_store
                    .upsert_app(&config, &routes)
                    .map_err(|e| e.to_string())
            }
            .await;
            if let Err(error) = result {
                if previous.stopped {
                    self.workflows
                        .stop(app_name, Duration::from_secs(120))
                        .await;
                    let _ = self.project_manager.stop_project_locked(&app).await;
                } else {
                    // The operator never stopped this app: keep what was
                    // already serving and leave cold starts and recovery on.
                    app.set_state(previous_state);
                }
                app.update_config(previous);
                app.set_last_error(format!("Start failed: {error}"));
                return Response::error(format!("Start failed: {error}"));
            }
            app.reset_recovery();
            app.clear_last_error();
            app.set_state(ProjectState::Running);
            self.cold_start.mark_ready(app_name);
            return Response::ok(serde_json::json!({"status":"started", "app":app_name}));
        }
        // Persist intent before teardown: a crash cannot silently resume the app.
        if let Err(error) = self.state_store.upsert_app(&config, &routes) {
            return Response::error(format!("Could not persist stopped state: {error}"));
        }
        app.update_config(config);
        self.cold_start.mark_failed(app_name, "app_stopped");

        // Drain workflow worker first so in-flight tasks get a chance to
        // finish before HTTP instances are torn down. 120s hard cap.
        self.workflows
            .stop(app_name, Duration::from_secs(120))
            .await;

        if let Err(error) = self.project_manager.stop_project_locked(&app).await {
            return Response::error(format!("Stop failed: {error}"));
        }
        if !previous.http_generation.is_empty()
            && let Some(path) = previous.env_vars.get(crate::release::TAKO_APP_DATA_DIR_ENV)
            && let Err(error) = crate::container_runtime::cleanup_app_containers(path).await
        {
            return Response::error(format!("Stop failed: {error}"));
        }
        Response::ok(serde_json::json!({
            "status": "stopped",
            "app": app_name
        }))
    }

    pub(crate) async fn scale_app(
        &self,
        app_name: &str,
        requested_instances: Option<u8>,
        service: Option<&str>,
        reset: bool,
    ) -> Response {
        tracing::info!(
            app = app_name,
            ?requested_instances,
            service,
            reset,
            "Scaling app"
        );
        if reset == requested_instances.is_some() {
            return Response::error("Specify an instance count or reset, exclusively");
        }
        let lock = self.get_deploy_lock(app_name).await;
        let _guard = lock.lock().await;

        let app = match self.project_manager.get_project(app_name) {
            Some(app) => app,
            None => return Response::error(format!("App not found: {}", app_name)),
        };

        let previous_config = app.config.read().clone();
        if previous_config.compose.is_some() {
            return self
                .scale_compose(previous_config, requested_instances, service)
                .await;
        }
        if service.is_some() || reset {
            return Response::error("--service and --reset require a Compose app");
        }
        let requested_instances = requested_instances.unwrap();
        let mut next_config = previous_config.clone();
        if let Err(message) = validate_requested_instances(
            u32::from(requested_instances),
            previous_config.max_instances,
        ) {
            return Response::error(message);
        }
        next_config.min_instances = requested_instances as u32;
        let routes = self.routes.read().routes_for_app(app_name);
        // Persist the desired replica count before changing runtime state. A
        // failed durable write leaves the app exactly as it was, and a crash
        // during scaling recovers to the operator's requested count.
        if let Err(error) = self.state_store.upsert_app(&next_config, &routes) {
            return Response::error(format!("Could not persist replica count: {error}"));
        }
        if next_config.stopped {
            app.update_config(next_config);
            return Response::ok(serde_json::json!({
                "status":"scaled", "app":app_name, "instances":requested_instances,
                "requested_instances":requested_instances, "stopped":true,
            }));
        }
        app.update_config(next_config.clone());

        let running_before = app
            .get_instances()
            .into_iter()
            .filter(|instance| {
                matches!(
                    instance.state(),
                    InstanceState::Starting | InstanceState::Ready | InstanceState::Healthy
                )
            })
            .count();

        if requested_instances as usize > running_before {
            let to_add = requested_instances as usize - running_before;
            let mut started_instances = Vec::with_capacity(to_add);

            for _ in 0..to_add {
                let instance = app.allocate_instance();
                match self
                    .project_manager
                    .spawner()
                    .spawn(&app, instance.clone())
                    .await
                {
                    Ok(()) => started_instances.push(instance),
                    Err(error) => {
                        for started in started_instances {
                            let _ = started.kill().await;
                            app.remove_instance(&started.id);
                        }
                        app.update_config(previous_config.clone());
                        let rollback = self.state_store.upsert_app(&previous_config, &routes);
                        return match rollback {
                            Ok(()) => Response::error(format!("Scale failed: {}", error)),
                            Err(rollback) => Response::error(format!(
                                "Scale failed: {}; could not restore persisted replica count: {rollback}",
                                error
                            )),
                        };
                    }
                }
            }
        } else if (requested_instances as usize) < running_before {
            let mut candidates: Vec<_> = app
                .get_instances()
                .into_iter()
                .filter(|instance| {
                    matches!(
                        instance.state(),
                        InstanceState::Starting | InstanceState::Ready | InstanceState::Healthy
                    )
                })
                .collect();
            candidates.sort_by_key(|instance| std::cmp::Reverse(instance.idle_time()));

            let to_remove = running_before - requested_instances as usize;
            for instance in candidates.into_iter().take(to_remove) {
                if let Err(error) = self.drain_and_stop_instance(&app, &instance).await {
                    app.update_config(previous_config.clone());
                    let rollback = self.state_store.upsert_app(&previous_config, &routes);
                    return match rollback {
                        Ok(()) => Response::error(format!("Scale failed: {}", error)),
                        Err(rollback) => Response::error(format!(
                            "Scale failed: {}; could not restore persisted replica count: {rollback}",
                            error
                        )),
                    };
                }
            }
        }

        crate::runtime_events::update_instance_count_metric(app_name, &app);
        // The operator just set the instance count and saw it take effect;
        // earlier crash history and its backoff no longer apply.
        app.reset_recovery();
        if app.get_instances().is_empty() && requested_instances == 0 {
            app.set_state(ProjectState::Idle);
            self.cold_start.reset(app_name);
        } else {
            app.set_state(ProjectState::Running);
        }

        Response::ok(serde_json::json!({
            "status": "scaled",
            "app": app_name,
            "instances": requested_instances,
            "requested_instances": requested_instances,
        }))
    }

    pub(crate) async fn drain_and_stop_instance(
        &self,
        app: &Arc<Project>,
        instance: &Arc<crate::instances::Instance>,
    ) -> Result<(), String> {
        let previous = app.set_instance_state(instance, InstanceState::Draining);
        if let Err(error) = self.proxy_progress.wait_for_bindings().await {
            app.set_instance_state(instance, previous);
            return Err(format!("Proxy has not confirmed replica removal: {error}"));
        }
        if !crate::instances::wait_for_short_requests(
            instance,
            RollingUpdateConfig::default().drain_timeout,
        )
        .await
        {
            tracing::warn!(
                app = %app.name(),
                instance = %instance.id,
                in_flight = instance.in_flight(),
                "Scale drain timeout exceeded, forcing stop"
            );
        }

        instance
            .kill()
            .await
            .map_err(|error| format!("failed to stop instance '{}': {}", instance.id, error))?;
        app.remove_instance(&instance.id);
        metrics::remove_instance_metrics(&app.name(), &instance.id);
        Ok(())
    }

    pub(super) async fn drop_channel_writers(&self, app_name: &str) {
        let Ok(scope) = crate::native_channel_client::app_scope(app_name) else {
            return;
        };
        self.direct_channel_stores.remove(&scope);
        if let Ok(Some(client)) = crate::server_state::native_channel_client(&self.runtime.data_dir)
            && let Err(error) = client.unregister(scope).await
        {
            // An offline native broker holds no writers. Even a draining
            // writer cannot recreate ownership from a maintenance tick.
            tracing::warn!(%app_name, %error, "Could not unregister native channel writer");
        }
    }

    pub(crate) async fn delete_app(&self, app_name: &str) -> Response {
        if let Some(message) = self.compose_child_delete_error(app_name) {
            return Response::error(message);
        }
        // A bare name denotes production. Its filesystem path alone is the
        // shared parent of every environment, so qualify it before any cleanup.
        let (name, environment) = requested_deployment_identity(app_name);
        let deployment = tako_core::project_deployment_id(&name, &environment);
        let app_name = deployment.as_str();
        tracing::info!(app = app_name, "Deleting app");

        let lock = self.get_deploy_lock(app_name).await;
        let _guard = lock.lock().await;

        // Drain local producers before retiring the shared history.
        self.workflows
            .stop(app_name, Duration::from_secs(120))
            .await;
        self.workflows.retire(app_name);

        let app_root = app_root(&self.runtime.data_dir, app_name);
        let owns_compose = app_root.join("compose").is_dir()
            || self
                .project_manager
                .get_project(app_name)
                .is_some_and(|app| app.config.read().compose.is_some());
        let mut existed = false;
        if self.project_manager.get_project(app_name).is_some() {
            existed = true;
            if let Err(e) = self.project_manager.stop_project(app_name).await {
                return Response::error(format!("Delete failed: {}", e));
            }
        }
        // A failed restore or interrupted first deployment can leave no
        // in-memory app. Resolve ownership from durable state before removing
        // the files backing any detached HTTP or worker container.
        let owns_http = match self.state_store.load_apps() {
            Ok(apps) => apps.iter().any(|stored| {
                stored.config.deployment_id() == app_name
                    && !stored.config.http_generation.is_empty()
            }),
            Err(error) => return Response::error(format!("Delete failed: {error}")),
        };
        let pending_http = match self.state_store.pending_http_deployments() {
            Ok(entries) => entries.iter().any(|(name, _)| name == app_name),
            Err(error) => return Response::error(format!("Delete failed: {error}")),
        };
        if (owns_http || pending_http)
            && let Err(error) = crate::container_runtime::cleanup_app_containers(
                &app_root.join("data/app").to_string_lossy(),
            )
            .await
        {
            return Response::error(format!("Delete failed: {error}"));
        }
        if owns_compose {
            if let Err(error) =
                tako_compose::remove_app_containers(&app_root.join("data/app")).await
            {
                return Response::error(format!("Delete failed: {error}"));
            }
        }
        self.retire_sdk_socket(app_name).await;
        // Remove a stale directory even if this process never restored the app.
        let project = tako_compose::production_project(&app_root.join("data/app"));
        let _ = std::fs::remove_dir_all(
            crate::compose_runtime::socket_root(&self.runtime.data_dir).join(project),
        );

        // Retire shared history only once this release can no longer
        // restart. An interrupted cleanup is retried by the same command.
        if let Err(e) = self.state_store.delete_app(&name, &environment) {
            tracing::warn!(
                app = app_name,
                "Failed to delete persisted app state: {}",
                e
            );
            return Response::error(format!("Delete failed: {e}"));
        }
        self.project_manager.remove_project(app_name);
        self.databases.remove_bindings(app_name);
        self.drop_channel_writers(app_name).await;

        self.load_balancer.unregister_app(app_name);
        self.cold_start.reset(app_name);
        self.restore_failures.write().remove(app_name);

        {
            let mut route_table = self.routes.write();
            route_table.remove_app_routes(app_name);
        }

        self.channel_credentials_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let bus = self.databases.brokers.primary().bus.clone();
        let scope = app_name.to_owned();
        if let Err(error) = tokio::task::spawn_blocking(move || bus.retire_project(&scope))
            .await
            .map_err(|e| e.to_string())
            .and_then(|result| result.map_err(|e| e.to_string()))
        {
            return Response::error(format!(
                "Could not retire project history. Retry deletion: {error}"
            ));
        }

        let removed = std::fs::remove_dir_all(&app_root);
        self.request_image_gc();
        if let Err(e) = removed
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                app = app_name,
                path = %app_root.display(),
                "Failed to remove app root: {}",
                e
            );
            return Response::error(format!(
                "Delete partially completed, but failed to remove app files '{}': {}",
                app_root.display(),
                e
            ));
        }

        if let Err(error) = self.state_store.finish_delete(app_name) {
            return Response::error(format!("Retry deletion to finish cleanup: {error}"));
        }

        // A waiting retry must share this lock with the next deployment.
        let mut locks = self.deploy_locks.write().await;
        if Arc::strong_count(&lock) == 2 {
            locks.remove(app_name);
        }
        Response::ok(serde_json::json!({
            "status": "deleted",
            "app": app_name,
            "existed": existed
        }))
    }

    pub(crate) fn compose_child_delete_error(&self, app_name: &str) -> Option<String> {
        let (group, service) = app_name.rsplit_once('/')?;
        let app = self.project_manager.get_project(group)?;
        let config = app.config.read();
        config.compose.as_ref()?;
        Some(format!(
            "Cannot delete app '{service}' individually: it belongs to application group '{group}'. Remove the service from the Compose file and redeploy, or delete the whole group."
        ))
    }
}
