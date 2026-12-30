use crate::instances::{
    ProjectConfig, ProjectLaunch, RollingUpdateConfig, RollingUpdater,
    default_max_instances_for_host, target_new_instances_for_build, validate_requested_instances,
};
use crate::release::{
    apply_release_runtime_to_config, ensure_app_runtime_data_dirs, inject_app_data_dir_env,
    requested_deployment_identity, validate_app_name, validate_deploy_routes,
    validate_release_path_for_app, validate_release_version,
};
use crate::socket::{ProjectState, Response};
use std::collections::HashMap;

pub(crate) struct DeployRequest<'a> {
    pub(crate) app_name: &'a str,
    pub(crate) version: &'a str,
    pub(crate) path: &'a str,
    pub(crate) routes: Vec<String>,
    pub(crate) source_ip: tako_core::SourceIpMode,
    pub(crate) secrets_digest: Option<String>,
    pub(crate) secrets: Option<HashMap<String, String>>,
    pub(crate) storages: Option<HashMap<String, tako_core::StorageBinding>>,
    pub(crate) databases: Option<HashMap<String, tako_core::DatabaseBinding>>,
    pub(crate) ssl: tako_core::SslBinding,
}

impl crate::ServerState {
    pub(crate) async fn deploy_app(&self, request: DeployRequest<'_>) -> Response {
        let lock = self.get_deploy_lock(request.app_name).await;
        let _guard = match self.lock_deploy_for_operator(request.app_name, &lock).await {
            Ok(guard) => guard,
            Err(message) => return Response::error(message),
        };
        self.deploy_app_locked(request).await
    }

    // Deployment is also nested under rollback. Keep both paths small on
    // the default Tokio worker stack, including unoptimized server builds.
    pub(super) fn deploy_app_locked(
        &self,
        request: DeployRequest<'_>,
    ) -> impl Future<Output = Response> {
        Box::pin(async move {
            let app = request.app_name;
            let mut response = self.perform_deployment(request).await;
            if let Response::Error { message, .. } = &mut response
                && validate_app_name(app).is_ok()
                && let Err(error) = self.abandon_failed_deployment(app).await
            {
                message.push_str(&format!(
                    ". Could not release project history. Retry deletion: {error}"
                ));
            }
            response
        })
    }

    // Workflow preparation can register a replica before the release commits.
    // Check durable state under the deploy lock: a failed rollout can also be
    // reported *after* committing, or while an earlier version is still live.
    async fn abandon_failed_deployment(&self, app: &str) -> Result<(), String> {
        if !self
            .state_store
            .history_unowned(app)
            .map_err(|e| e.to_string())?
        {
            return Ok(());
        }
        self.drop_channel_writers(app).await;
        let bus = self.databases.brokers.primary().bus.clone();
        let app = app.to_owned();
        tokio::task::spawn_blocking(move || bus.abandon_project(&app))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    // Recover interrupted deployments and retry cleanup when quorum returns.
    pub(crate) async fn reconcile_project_history(&self) {
        let bus = self.databases.brokers.primary().bus.clone();
        if !bus.online() {
            return;
        }
        let apps = match tokio::task::spawn_blocking(move || bus.registered_projects()).await {
            Ok(Ok(apps)) => apps,
            error => {
                tracing::warn!(?error, "Could not list local project histories");
                return;
            }
        };
        for app in apps {
            let lock = self.get_deploy_lock(&app).await;
            if let Ok(_guard) = lock.try_lock()
                && let Err(error) = self.abandon_failed_deployment(&app).await
            {
                tracing::warn!(%app, %error, "Could not release uncommitted project history");
            }
        }
    }

    async fn perform_deployment(&self, request: DeployRequest<'_>) -> Response {
        let DeployRequest {
            app_name,
            version,
            path,
            routes,
            source_ip,
            secrets_digest,
            secrets,
            storages,
            databases,
            ssl,
        } = request;

        tracing::info!(app = app_name, version = version, "Deploying app");

        if let Err(msg) = validate_app_name(app_name) {
            return Response::error(msg);
        }
        let (name, environment) = requested_deployment_identity(app_name);
        match self
            .state_store
            .deleting(&tako_core::project_deployment_id(&name, &environment))
        {
            Ok(false) => {}
            Ok(true) => {
                return Response::error(format!("Retry deletion of {app_name} before redeploying"));
            }
            Err(error) => {
                return Response::error(format!("Cannot check pending deletion: {error}"));
            }
        }
        if let Err(msg) = validate_release_version(version) {
            return Response::error(msg);
        }
        if !routes.is_empty()
            && let Err(msg) = validate_deploy_routes(&routes)
        {
            return Response::error(msg);
        }
        let release_path =
            match validate_release_path_for_app(&self.runtime.data_dir, app_name, path) {
                Ok(value) => value,
                Err(msg) => return Response::error(msg),
            };
        if let Err(error) = crate::app_command::load_release_manifest(&release_path) {
            return Response::error(error);
        }
        let ssl = match self
            .resolve_deploy_ssl_binding(app_name, &release_path, &routes, ssl)
            .await
        {
            Ok(value) => value,
            Err(msg) => return Response::error(msg),
        };

        let data_paths = match ensure_app_runtime_data_dirs(&self.runtime.data_dir, app_name) {
            Ok(paths) => paths,
            Err(error) => {
                return Response::error(format!("Failed to create app data dirs: {error}"));
            }
        };
        if let Err(error) = crate::isolation::prepare_app_filesystem_isolation(
            &self.runtime.data_dir,
            app_name,
            Some(&release_path),
            &data_paths,
        ) {
            return Response::error(format!("Failed to prepare app isolation: {error}"));
        }

        let secrets = if let Some(new_secrets) = secrets {
            new_secrets
        } else {
            match self.state_store.get_secrets(app_name) {
                Ok(secrets) => secrets,
                Err(error) => return Response::error(format!("Failed to read secrets: {error}")),
            }
        };
        let storages = if let Some(mut new_storages) = storages {
            match self.state_store.get_storages(app_name) {
                Ok(previous) => keep_local_signing_keys(&mut new_storages, &previous),
                Err(error) => return Response::error(format!("Failed to read storages: {error}")),
            }
            new_storages
        } else {
            match self.state_store.get_storages(app_name) {
                Ok(storages) => storages,
                Err(error) => return Response::error(format!("Failed to read storages: {error}")),
            }
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&release_path, std::fs::Permissions::from_mode(0o750));
        }

        let existing = self.project_manager.get_project(app_name);
        let mut config = existing.as_ref().map_or_else(
            || ProjectConfig {
                name,
                environment,
                min_instances: 1,
                max_instances: default_max_instances_for_host(),
                ..Default::default()
            },
            |app| app.config.read().clone(),
        );
        config.version = version.to_string();
        // A scoped deploy or rollback keeps the currently applied credentials.
        if secrets_digest.is_some() {
            config.secrets_digest = secrets_digest;
        }
        config.source_ip = source_ip;
        if let Err(error) = apply_release_runtime_to_config(&mut config, release_path.clone()) {
            return Response::error(format!("Invalid app release: {error}"));
        }
        if config.container_options.tcp_port.is_some() && !routes.is_empty() {
            return Response::error("Private TCP services cannot have HTTP routes");
        }
        if config.compose.is_none()
            && config.container_options.tcp_port.is_none()
            && let Err(msg) = validate_deploy_routes(&routes)
        {
            return Response::error(msg);
        }
        config.install_key = if let ProjectLaunch::Container { image, .. } = &config.launch {
            match crate::process_output::during_preparation(
                self.drain_flag(),
                crate::container_runtime::ensure_release_image(
                    &self.runtime.data_dir,
                    app_name,
                    version,
                    image,
                    None,
                ),
            )
            .await
            {
                Ok(key) => key,
                Err(error) => {
                    return Response::error(format!("Release preparation failed: {error}"));
                }
            }
        } else {
            None
        };
        if let Err(error) = crate::process_output::during_preparation(
            self.drain_flag(),
            crate::release::restore_public_cache(&self.runtime.data_dir, &config),
        )
        .await
        {
            return Response::error(format!("Static asset preparation failed: {error}"));
        }
        inject_app_data_dir_env(&mut config.env_vars, &data_paths);
        let secrets = if config.compose.is_some() {
            secrets
        } else {
            tako_core::bootstrap::project_secrets(&secrets)
        };
        if let Err(error) = tako_core::bootstrap::validate_snapshot(&secrets) {
            return Response::error(error);
        }
        config.secrets = secrets;
        config.storages = storages;
        // A scoped deploy keeps precisely the committed bindings it was authorized
        // against, even if the previous app could not be started during recovery.
        let previous_databases = match self.state_store.get_app_databases(app_name) {
            Ok(previous) => previous,
            Err(error) => {
                return Response::error(format!("Failed to read database bindings: {error}"));
            }
        };
        let requested_databases = databases.unwrap_or_else(|| {
            previous_databases
                .iter()
                .map(|(name, binding)| (name.clone(), binding.binding.clone()))
                .collect()
        });
        // Held until this deploy ends, so a database it binds cannot be
        // deleted between being checked here and the release using it, nor
        // one the previous release binds while its instances drain.
        let _database_pins = match self.databases.pin(
            requested_databases
                .values()
                .map(|binding| binding.name.as_str())
                .chain(
                    previous_databases
                        .values()
                        .map(|binding| binding.binding.name.as_str()),
                ),
        ) {
            Ok(pins) => pins,
            Err(error) => return Response::error(error),
        };
        config.databases =
            match self
                .databases
                .prepare_bindings(&previous_databases, requested_databases, &config)
            {
                Ok(bindings) => bindings,
                Err(error) => return Response::error(error),
            };
        let ssl = ssl.cloudflare_api_token.is_some().then_some(ssl);
        if config.compose.is_some() {
            return self
                .deploy_compose(super::compose::ComposeDeployment {
                    config,
                    routes,
                    ssl,
                    require_workflow_store: true,
                })
                .await;
        }
        if matches!(config.launch, ProjectLaunch::Container { .. }) {
            // The generation changes even when an operator redeploys a
            // version in place with new secrets or database bindings.
            config.http_generation = nanoid::nanoid!(24);
        }
        if let Err(error) = validate_requested_instances(config.min_instances, config.max_instances)
        {
            return Response::error(format!("Deploy failed: {error}"));
        }
        if let Err(error) = self.prepare_container_sdk(&mut config) {
            return Response::error(error);
        }
        config.apply_internal_defaults();
        let database_connections = self.databases.connections(&config.databases);
        let kv_connections = crate::databases::kv_connections(&config.databases);
        // The workflow store opens with the new binding's token, so the host
        // must know it first; the previous release's tokens stay valid.
        self.databases
            .apply_bindings(app_name, &[&previous_databases, &config.databases]);
        if config.sdk_socket_dir.is_some()
            && let Err(error) = self.proxy_progress.wait_for_bindings().await
        {
            self.databases
                .apply_bindings(app_name, &[&previous_databases]);
            return Response::error(format!(
                "SQL gateway did not confirm the deployment: {error}"
            ));
        }
        let workflows = match self
            .prepare_app_workflows(
                app_name,
                &release_path,
                crate::server_state::WorkflowBindings {
                    install_key: config.install_key.as_deref(),
                    secrets: &tako_core::bootstrap::project_secrets(&config.secrets),
                    storages: &config.storages,
                    databases: &database_connections,
                    kv: &kv_connections,
                    store: crate::databases::workflow_store(app_name, &config.databases),
                    require_store: true,
                },
                tako_workflows::manager::ScheduleActivation::Deploy,
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                self.databases
                    .apply_bindings(app_name, &[&previous_databases]);
                return Response::error(format!("Deploy failed to prepare workflows: {error}"));
            }
        };

        if config.stopped {
            // A release may advance while paused, but must not start HTTP or
            // workflow processes. Start will use this newly committed release.
            // Stop with the previous configuration so a Compose -> standalone image
            // transition also tears down untagged dependency containers.
            if existing.is_some()
                && let Err(error) = self.project_manager.stop_project(app_name).await
            {
                self.databases
                    .apply_bindings(app_name, &[&previous_databases]);
                return Response::error(format!("Could not stop previous release: {error}"));
            }
            if let Err(error) = self.state_store.commit_deployment(
                &config,
                &routes,
                ssl.as_ref(),
                workflows
                    .as_ref()
                    .and_then(|runtime| runtime.schedule_revision()),
            ) {
                self.databases
                    .apply_bindings(app_name, &[&previous_databases]);
                return Response::error(format!("Could not commit stopped deployment: {error}"));
            }
            self.databases
                .apply_bindings(app_name, &[&config.databases]);
            let app =
                existing.unwrap_or_else(|| self.project_manager.register_project(config.clone()));
            app.update_config(config.clone());
            self.load_balancer.register_project(app.clone());
            self.routes
                .write()
                .set_config_routes(&config, routes.clone());
            self.channel_credentials_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.cold_start.mark_failed(app_name, "app_stopped");
            self.workflows
                .stop(app_name, std::time::Duration::from_secs(120))
                .await;
            if config.sdk_socket_dir.is_none() {
                self.retire_sdk_socket(app_name).await;
            }
            app.set_state(ProjectState::Stopped);
            for route in &routes {
                self.ensure_route_certificate(app_name, route.split('/').next().unwrap_or(route))
                    .await;
            }
            return Response::ok(serde_json::json!({
                "status":"deployed", "app":app_name, "version":version, "stopped":true
            }));
        }

        // Prepare TLS with the incoming binding before publishing new hostnames.
        for route in &routes {
            self.ensure_route_certificate_with_ssl(
                app_name,
                route.split('/').next().unwrap_or(route),
                ssl.as_ref().unwrap_or(&tako_core::SslBinding::default()),
            )
            .await;
        }

        if matches!(config.launch, ProjectLaunch::Container { .. })
            && let Err(error) = self
                .state_store
                .begin_http_deployment(app_name, &config.http_generation)
        {
            self.databases
                .apply_bindings(app_name, &[&previous_databases]);
            return Response::error(format!("Could not record pending HTTP deployment: {error}"));
        }
        let first_deploy = existing.is_none();
        let app = existing.unwrap_or_else(|| self.project_manager.prepare_project(config.clone()));
        let previous_compose = app.config.read().compose.is_some();
        let previous_state = app.set_state(ProjectState::Deploying);
        if previous_compose {
            let _lifecycle = app.lifecycle_gate.write().await;
            if let Err(error) = self.project_manager.stop_project_locked(&app).await {
                self.databases
                    .apply_bindings(app_name, &[&previous_databases]);
                app.set_state(ProjectState::Error);
                if let Err(error) = self
                    .state_store
                    .clear_http_deployment(app_name, &config.http_generation)
                {
                    tracing::warn!(%app_name, %error, "Failed to clear unused HTTP deployment marker");
                }
                app.set_last_error(format!("Failed to stop the previous stack: {error}"));
                return Response::error(format!("Failed to stop the previous stack: {error}"));
            }
            app.set_state(ProjectState::Deploying);
        }
        // Old and new instances run side by side during the rollout.
        self.databases
            .apply_bindings(app_name, &[&previous_databases, &config.databases]);
        let old_count = app.get_instances().len();
        let target = target_new_instances_for_build(config.min_instances, old_count);
        let updater = RollingUpdater::new(
            self.project_manager.spawner(),
            RollingUpdateConfig::default(),
        )
        .with_proxy(&self.proxy_progress);
        // Old instances can fail to drain after the commit; the committed
        // bindings must then stay served.
        let committed = std::sync::atomic::AtomicBool::new(false);
        let rollout = updater
            .update(&app, &config, target, || {
                self.state_store
                    .commit_deployment(
                        &config,
                        &routes,
                        ssl.as_ref(),
                        workflows
                            .as_ref()
                            .and_then(|runtime| runtime.schedule_revision()),
                    )
                    .map_err(|error| format!("Could not commit deployment: {error}"))?;
                committed.store(true, std::sync::atomic::Ordering::Release);
                app.update_config(config.clone());
                if first_deploy {
                    self.project_manager.publish_project(&app);
                    self.load_balancer.register_project(app.clone());
                }
                self.routes.write().set_app_routes_with_source_ip(
                    app_name.to_string(),
                    routes,
                    source_ip,
                );
                self.channel_credentials_generation
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                self.install_app_workflows(app_name, workflows);
                app.clear_last_error();
                app.reset_recovery();
                if config.min_instances == 0 {
                    self.cold_start.mark_ready(app_name);
                }
                Ok(())
            })
            .await;
        let result = match rollout {
            Ok(result) if result.success => {
                self.databases
                    .apply_bindings(app_name, &[&config.databases]);
                result
            }
            failed => {
                let committed = committed.load(std::sync::atomic::Ordering::Acquire);
                if !committed
                    && !config.http_generation.is_empty()
                    && let Err(error) = self
                        .discard_http_deployment(app_name, &config.http_generation)
                        .await
                {
                    tracing::warn!(%app_name, %error, "HTTP rollback cleanup will retry at startup");
                }
                let served = if committed {
                    &config.databases
                } else {
                    &previous_databases
                };
                self.databases.apply_bindings(app_name, &[served]);
                let error = match failed {
                    Ok(result) => result
                        .error
                        .unwrap_or_else(|| "Rolling update failed".into()),
                    Err(error) => error.to_string(),
                };
                let _lifecycle = app.lifecycle_gate.write().await;
                app.set_state(
                    if previous_state == ProjectState::Idle && app.healthy_instance_count() > 0 {
                        ProjectState::Running
                    } else {
                        previous_state
                    },
                );
                app.set_last_error(format!("Rolling update failed: {error}"));
                if previous_compose
                    && matches!(
                        previous_state,
                        ProjectState::Running | ProjectState::Deploying
                    )
                    && let Err(restart_error) =
                        self.project_manager.start_project_locked(&app).await
                {
                    app.set_state(ProjectState::Error);
                    let message = format!(
                        "Deploy failed: {error}; previous stack could not restart: {restart_error}"
                    );
                    app.set_last_error(message.clone());
                    return Response::error(message);
                }
                return if first_deploy {
                    Response::error(format!("Deploy failed: {error}"))
                } else {
                    Response::error(format!(
                        "Deploy failed; rolled back to previous release: {error}"
                    ))
                };
            }
        };

        if config.sdk_socket_dir.is_none() {
            self.retire_sdk_socket(app_name).await;
        }
        app.set_state(ProjectState::Running);
        let mut response =
            serde_json::json!({ "status": "deployed", "app": app_name, "version": version });
        if old_count == 0 {
            response["new_app"] = first_deploy.into();
            response["on_demand"] = (config.min_instances == 0).into();
        } else {
            response["new_instances"] = result.new_instances.into();
            response["old_instances"] = result.old_instances.into();
            response["rolled_back"] = false.into();
        }
        if config.min_instances == 0 {
            response["on_demand"] = true.into();
            response["startup_validated"] = true.into();
            response["warm_instance"] = true.into();
        }
        Response::ok(response)
    }
}

/// Signed local-storage URLs must outlive a deploy, but every deploy brings a
/// fresh key. Keep the key a local binding already has while it serves the
/// same path; a new path starts with the new key.
pub(super) fn keep_local_signing_keys(
    storages: &mut HashMap<String, tako_core::StorageBinding>,
    previous: &HashMap<String, tako_core::StorageBinding>,
) {
    for (name, binding) in storages.iter_mut() {
        let Some(old) = previous.get(name) else {
            continue;
        };
        if binding.provider == tako_core::StorageProvider::Local
            && old.provider == tako_core::StorageProvider::Local
            && binding.path == old.path
            && let Some(key) = old.signing_key.as_ref().filter(|key| !key.is_empty())
        {
            binding.signing_key = Some(key.clone());
        }
    }
}

#[cfg(test)]
mod signing_key_tests {
    use super::*;

    fn local(path: &str, key: &str) -> tako_core::StorageBinding {
        tako_core::StorageBinding {
            provider: tako_core::StorageProvider::Local,
            resource: None,
            bucket: None,
            endpoint: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            force_path_style: false,
            public_base_url: None,
            path: Some(path.into()),
            signing_key: Some(key.into()),
        }
    }

    #[test]
    fn deploys_keep_a_local_bindings_signing_key_while_its_path_is_unchanged() {
        let previous = HashMap::from([
            ("files".to_string(), local("storage/files", "old")),
            ("moved".to_string(), local("storage/before", "old")),
        ]);
        let mut next = HashMap::from([
            ("files".to_string(), local("storage/files", "new")),
            ("moved".to_string(), local("storage/after", "new")),
            ("added".to_string(), local("storage/added", "new")),
        ]);
        keep_local_signing_keys(&mut next, &previous);
        let key = |name: &str| next[name].signing_key.as_deref().unwrap();
        assert_eq!(key("files"), "old", "issued URLs keep verifying");
        assert_eq!(key("moved"), "new");
        assert_eq!(key("added"), "new");
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[tokio::test]
    async fn image_hook_uses_the_signing_key_the_next_release_will_keep() {
        let temp = crate::isolation::fixture::TestDataDir::new().unwrap();
        let state = crate::ServerState::new(
            temp.path().to_path_buf(),
            std::sync::Arc::new(crate::tls::CertManager::new(
                crate::tls::CertManagerConfig {
                    cert_dir: temp.path().join("certs"),
                    ..Default::default()
                },
            )),
            None,
            Default::default(),
        )
        .unwrap();
        let app_id = "hook/production";
        let version = "v2";
        state
            .state_store
            .commit_deployment(
                &ProjectConfig {
                    name: "hook".into(),
                    environment: "production".into(),
                    version: "v1".into(),
                    storages: HashMap::from([("files".into(), local("storage/files", "previous"))]),
                    ..Default::default()
                },
                &[],
                None,
                None,
            )
            .unwrap();
        let path = crate::release::app_release_root(temp.path(), app_id, version);
        crate::tests::write_release_manifest(&path, "container", "", &["/bin/true"], None, 300);
        crate::tests::mutate_release_manifest(&path, |manifest| {
            manifest["hook"] = serde_json::json!([
                "/bin/sh",
                "-c",
                r#"case "$TAKO_BOOTSTRAP_DATA" in *'"signing_key":"previous"'*) exit 0;; *) exit 1;; esac"#,
            ]);
        });

        let result = state
            .run_release(super::super::releases::ReleaseRun {
                app_name: app_id,
                version,
                path: path.to_str().unwrap(),
                vars: HashMap::new(),
                secrets: HashMap::new(),
                databases: HashMap::new(),
                storages: Some(HashMap::from([(
                    "files".into(),
                    local("storage/files", "new"),
                )])),
            })
            .await;
        assert!(matches!(result, Response::Ok { .. }));
    }
}
