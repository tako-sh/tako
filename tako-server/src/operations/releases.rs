use crate::app_command::{ReleaseKind, load_release_manifest};
use crate::release::{
    app_release_root, directory_modified_unix_secs, ensure_app_runtime_data_dirs,
    inject_app_data_dir_env, prepare_release_runtime, read_release_manifest_metadata,
    validate_deploy_routes, validate_release_path_for_app,
};
use crate::socket::Response;
use std::collections::HashMap;
use tako_core::{ListReleasesResponse, ReleaseInfo, RollbackPhase};

impl crate::ServerState {
    pub(crate) async fn prepare_deploy(
        &self,
        app_name: &str,
        version: &str,
        path: &str,
        routes: Vec<String>,
        ssl: tako_core::SslBinding,
    ) -> Response {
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
        let manifest = match load_release_manifest(&release_path) {
            Ok(manifest) => manifest,
            Err(error) => return Response::error(error),
        };
        if manifest.container_options.tcp_port.is_some() && !routes.is_empty() {
            return Response::error("Private TCP services cannot have HTTP routes");
        }
        if routes.is_empty()
            && manifest.compose.is_none()
            && manifest.container_options.tcp_port.is_none()
        {
            return Response::error("Deploy rejected: app must define at least one route");
        }
        if let Err(error) = self.validate_deploy_ssl_binding(&routes, &ssl).await {
            return Response::error(format!("Cloudflare credential check failed: {error}"));
        }

        if crate::server_state::ssl_binding_needs_cloudflare_token(ssl.provider, &routes) {
            self.stage_prepared_deploy_ssl(app_name, &release_path, routes, ssl)
                .await;
        } else {
            self.clear_prepared_deploy_ssl(app_name, &release_path)
                .await;
        }

        Response::ok(serde_json::json!({
            "status": "prepared",
            "app": app_name,
            "version": version
        }))
    }

    pub(crate) async fn cleanup_prepared_deploy(&self, app_name: &str, version: &str) -> Response {
        let release_path = app_release_root(&self.runtime.data_dir, app_name, version);
        self.clear_prepared_deploy_ssl(app_name, &release_path)
            .await;
        Response::ok(serde_json::json!({ "status": "cleaned" }))
    }

    pub(crate) async fn prepare_release(
        &self,
        app_name: &str,
        path: &str,
        secrets: HashMap<String, String>,
    ) -> Response {
        let release_path =
            match validate_release_path_for_app(&self.runtime.data_dir, app_name, path) {
                Ok(value) => value,
                Err(msg) => return Response::error(msg),
            };
        let manifest = match load_release_manifest(&release_path) {
            Ok(manifest) => manifest,
            Err(error) => return Response::error(format!("Invalid app release: {}", error)),
        };

        let allow_mutable_pull = if manifest.container_image.is_some() {
            let version = release_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            match self.state_store.release_routing(app_name, version) {
                Ok(historical) => historical.is_none(),
                Err(error) => {
                    return Response::error(format!("Failed to read release history: {error}"));
                }
            }
        } else {
            true
        };
        let mut release_env = manifest.env_vars;
        let secrets = tako_core::bootstrap::project_secrets(&secrets);
        if let Err(error) = tako_core::bootstrap::validate_secrets(&secrets) {
            return Response::error(error);
        }
        release_env.extend(secrets);
        let data_paths = match ensure_app_runtime_data_dirs(&self.runtime.data_dir, app_name) {
            Ok(paths) => paths,
            Err(error) => return Response::error(format!("Release preparation failed: {error}")),
        };
        if let Err(error) = crate::isolation::prepare_app_filesystem_isolation(
            &self.runtime.data_dir,
            app_name,
            Some(&release_path),
            &data_paths,
        ) {
            return Response::error(format!("Release preparation failed: {error}"));
        }
        inject_app_data_dir_env(&mut release_env, &data_paths);

        match crate::process_output::during_preparation(
            self.drain_flag(),
            prepare_release_runtime(&release_path, &release_env, allow_mutable_pull),
        )
        .await
        {
            Ok(_) => Response::ok(serde_json::json!({ "status": "prepared" })),
            Err(error) => Response::error(format!("Release preparation failed: {error}")),
        }
    }

    pub(crate) async fn run_release(&self, run: ReleaseRun<'_>) -> Response {
        use crate::release_command;
        let ReleaseRun {
            app_name,
            version,
            path,
            vars,
            secrets,
            storages,
            databases,
        } = run;

        let release_path =
            match validate_release_path_for_app(&self.runtime.data_dir, app_name, path) {
                Ok(value) => value,
                Err(msg) => return Response::error(msg),
            };
        // Acquire the per-app deploy lock so the release command runs inside
        // the same logical deploy transaction. A concurrent deploy or release
        // attempt for the same app sees the existing "already in progress"
        // error; automatic recovery gets a moment to step aside.
        let lock = self.get_deploy_lock(app_name).await;
        let _guard = match self.lock_deploy_for_operator(app_name, &lock).await {
            Ok(guard) => guard,
            Err(message) => return Response::error(message),
        };

        let manifest = match load_release_manifest(&release_path) {
            Ok(manifest) => manifest,
            Err(error) => return Response::error(format!("Invalid app release: {}", error)),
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

        if release_path.file_name().and_then(|name| name.to_str()) != Some(version) {
            return Response::error("Release version does not match the release directory");
        }

        if manifest.release_kind != ReleaseKind::Container {
            return Response::error("Release hooks require a standalone image");
        }
        let Some(hook) = manifest.hook.as_deref() else {
            return Response::error("Image release has no packaged release hook");
        };
        let image = match crate::container_runtime::release_image(&manifest) {
            Ok(image) => image,
            Err(error) => return Response::error(error),
        };
        let install = match crate::process_output::during_preparation(
            self.drain_flag(),
            crate::container_runtime::ensure_release_image(
                &self.runtime.data_dir,
                app_name,
                version,
                &image,
                None,
            ),
        )
        .await
        {
            Ok(key) => key,
            Err(error) => {
                return Response::error(format!("Release hook image is unavailable: {error}"));
            }
        };
        let socket_dir = if manifest.container_options.sdk {
            match self.prepare_sdk_socket(app_name) {
                Ok(path) => Some(path),
                Err(error) => return Response::error(error),
            }
        } else {
            None
        };
        let mut env = manifest.env_vars.clone();
        env.extend(vars);
        inject_app_data_dir_env(&mut env, &data_paths);
        env.insert("TAKO_BUILD".to_string(), version.to_string());
        let release_databases = ReleaseDatabases {
            state: self,
            app: app_name,
        };
        let mut connections = (HashMap::new(), HashMap::new());
        let has_database_bindings = !databases.is_empty();
        if has_database_bindings {
            let mut release_config = crate::instances::ProjectConfig {
                launch: crate::instances::ProjectLaunch::Container {
                    image: image.clone(),
                    port: manifest.container_options.port,
                },
                container_options: manifest.container_options.clone(),
                ..Default::default()
            };
            if let Some(app) = self.project_manager.get_project(app_name) {
                release_config.databases = app.config.read().databases.clone();
            }
            connections = match self
                .databases
                .begin_release(app_name, &release_config, databases)
            {
                Ok(connections) => connections,
                Err(error) => return Response::error(format!("Release command failed: {error}")),
            };
        }
        if socket_dir.is_some()
            && let Err(error) = self.proxy_progress.wait_for_bindings().await
        {
            return Response::error(format!("SQL gateway did not confirm the release: {error}"));
        }
        let storages = if manifest.container_options.sdk {
            match storages {
                Some(requested) => requested,
                None => match self.state_store.get_storages(app_name) {
                    Ok(applied) => applied,
                    Err(error) => {
                        return Response::error(format!("Failed to read storages: {error}"));
                    }
                },
            }
        } else {
            HashMap::new()
        };
        env.insert(
            tako_core::instance_env::TAKO_APP_NAME_ENV.into(),
            app_name.into(),
        );
        env.insert(
            tako_core::container::TAKO_RELEASE_ROLE.into(),
            "hook".into(),
        );
        let outcome = async {
            let name = format!("tako-hook-{}", nanoid::nanoid!(16));
            let service = crate::container_runtime::role_service(
                &image,
                &env,
                hook,
                socket_dir.as_deref(),
                &manifest.container_options,
                Some(&name),
                install.as_deref(),
            )?;
            let runtime = crate::container_runtime::build_container_run_env(
                &env,
                &nanoid::nanoid!(32),
                tako_core::bootstrap::Bindings {
                    secrets: &secrets,
                    storages: &storages,
                    databases: &crate::databases::for_container(connections.0),
                    kv: &connections.1,
                },
                manifest.container_options.port,
                &manifest.container_options,
            )?;
            #[cfg(test)]
            if image == crate::container_runtime::TEST_IMAGE {
                let mut runtime = runtime;
                inject_app_data_dir_env(&mut runtime, &data_paths);
                if let Some(dir) = socket_dir {
                    runtime.insert(
                        "TAKO_INTERNAL_SOCKET".into(),
                        dir.join("internal.sock").to_string_lossy().into_owned(),
                    );
                }
                return release_command::run_fixture(hook, &release_path, &runtime).await;
            }
            release_command::run(&name, service, &release_path, &runtime).await
        };
        let outcome = crate::process_output::during_preparation(self.drain_flag(), outcome).await;
        drop(release_databases);
        match outcome {
            Err(spawn_err) => Response::error(format!("Release command failed: {spawn_err}")),
            Ok(outcome) if outcome.succeeded() => Response::ok(serde_json::json!({
                "status": "released",
                "exit_code": 0,
                "stdout_tail": tail_string(&outcome.stdout, 4_000),
                "stderr_tail": tail_string(&outcome.stderr, 4_000),
            })),
            Ok(outcome) if outcome.timed_out => Response::error(format!(
                "Release command timed out after {}s\n--- stderr ---\n{}",
                release_command::RELEASE_COMMAND_TIMEOUT.as_secs(),
                tail_string(&outcome.stderr, 4_000),
            )),
            Ok(outcome) => Response::error(format!(
                "Release command exit {}\n--- stderr ---\n{}",
                outcome
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                tail_string(&outcome.stderr, 4_000),
            )),
        }
    }

    pub(crate) async fn list_releases(&self, app_name: &str) -> Response {
        let replicas = self.databases.brokers.release_replicas(app_name);
        let current_version = match self.state_store.committed_release_version(app_name) {
            Ok(version) => version,
            Err(error) => {
                return Response::error(format!("Failed to read committed release: {error}"));
            }
        };
        if current_version.is_none() && self.project_manager.get_project(app_name).is_none() {
            // A peer can serve a cached report even if it has never
            // hosted this deployment. Never advertise a remote archive as local.
            if replicas.is_empty() {
                return Response::error(format!("App not found: {}", app_name));
            }
            return Response::ok(ListReleasesResponse {
                app: app_name.to_owned(),
                releases: Vec::new(),
                replicas,
            });
        }

        let app_root = self.runtime.data_dir.join("apps").join(app_name);
        let releases_root = app_root.join("releases");

        let mut releases = Vec::new();
        let entries = match super::release_images::release_entries(&releases_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Response::ok(ListReleasesResponse {
                    app: app_name.to_string(),
                    releases,
                    replicas,
                });
            }
            Err(error) => {
                return Response::error(format!(
                    "Failed to read releases directory '{}': {}",
                    releases_root.display(),
                    error
                ));
            }
        };

        for (version, release_root) in entries {
            // An upload is staged before activation. A rollback can stage
            // an already committed release, which remains part of history.
            if release_root.join("pending").exists() {
                match self.state_store.release_routing(app_name, &version) {
                    Ok(None) => continue,
                    Ok(Some(_)) => {}
                    Err(error) => {
                        return Response::error(format!("Failed to read release history: {error}"));
                    }
                }
            }
            let manifest_path = release_root.join("app.json");
            let metadata = read_release_manifest_metadata(&manifest_path);
            releases.push(ReleaseInfo {
                current: current_version.as_deref() == Some(version.as_str()),
                deployed_at_unix_secs: directory_modified_unix_secs(
                    &release_root.join("image-release"),
                ),
                version,
                commit_message: metadata.commit_message,
                description: metadata.description,
                git_dirty: metadata.git_dirty,
                sdk: metadata.sdk,
            });
        }

        releases.sort_by(|a, b| {
            b.deployed_at_unix_secs
                .cmp(&a.deployed_at_unix_secs)
                .then_with(|| b.version.cmp(&a.version))
        });

        Response::ok(ListReleasesResponse {
            app: app_name.to_string(),
            releases,
            replicas,
        })
    }

    #[cfg(test)]
    pub(crate) async fn rollback_app(&self, app_name: &str, version: &str) -> Response {
        self.rollback_app_as(app_name, version, super::Caller::Full, None)
            .await
    }

    pub(crate) async fn rollback_app_as(
        &self,
        app_name: &str,
        version: &str,
        caller: super::Caller,
        phase: Option<RollbackPhase>,
    ) -> Response {
        if let Err(message) = crate::release::validate_app_name(app_name)
            .and_then(|_| crate::release::validate_release_version(version))
        {
            return Response::error(message);
        }
        if let Some(response) = self.reject_mutating_when_upgrading("rollback").await {
            return response;
        }
        let lock = self.get_deploy_lock(app_name).await;
        let _guard = match self.lock_deploy_for_operator(app_name, &lock).await {
            Ok(guard) => guard,
            Err(error) => return Response::error(error),
        };
        let candidate = app_release_root(&self.runtime.data_dir, app_name, version);
        let release_preexisted = candidate.is_dir();
        let pending = match self.pending_release_marker(app_name, version) {
            Ok(marker) => marker,
            Err(error) => return Response::error(error),
        };
        let pending_preexisted = pending.exists();
        if let Some(RollbackPhase::Activate { token } | RollbackPhase::Cancel { token }) = &phase {
            let key = match crate::container_runtime::install::read_key(&candidate) {
                Ok(key) => key,
                Err(error) => return Response::error(error),
            };
            // Bind the token to both this attempt and the installation. Even
            // two consecutive rollbacks of a self-contained image must differ.
            let expected = serde_json::json!([token, key]).to_string();
            if !release_preexisted
                || token.len() != 32
                || !pending
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
                || std::fs::read_to_string(&pending).as_ref().ok() != Some(&expected)
            {
                return Response::error("Rollback preparation changed or expired");
            }
            if matches!(phase, Some(RollbackPhase::Cancel { .. })) {
                // Keep the expanded tree until any old tasks have drained.
                // Compaction will collect it with other inactive releases.
                return match self
                    .discard_restored_release(app_name, version, true, false)
                    .await
                {
                    Ok(()) => Response::ok(serde_json::json!({"status":"cancelled"})),
                    Err(error) => Response::error(error),
                };
            }
        }
        let response = self
            .rollback_app_locked(app_name, version, caller, phase, &pending)
            .await;
        if !response.is_ok()
            && !self
                .project_manager
                .get_project(app_name)
                .is_some_and(|app| app.version() == version)
        {
            // Keep the immutable archive and any rollback phase token when
            // preparation or readiness fails so the operation can retry.
            if let Err(error) = self
                .discard_restored_release(app_name, version, release_preexisted, pending_preexisted)
                .await
            {
                tracing::warn!(app = app_name, version, %error, "Could not clean up failed rollback");
            }
        }
        response
    }

    async fn rollback_app_locked(
        &self,
        app_name: &str,
        version: &str,
        caller: super::Caller,
        phase: Option<RollbackPhase>,
        pending: &std::path::Path,
    ) -> Response {
        let environment = match self.project_manager.get_project(app_name) {
            Some(app) => app.config.read().environment.clone(),
            None => return Response::error(format!("App not found: {}", app_name)),
        };

        let (target_path, needs_preparation) =
            match self.restore_release_images(app_name, version).await {
                Ok(restored) => restored,
                Err(error) => return Response::error(error),
            };

        let target = match load_release_manifest(&target_path) {
            Ok(manifest) => manifest,
            Err(error) => return Response::error(error),
        };
        let historical = match self.state_store.release_routing(app_name, version) {
            Ok(value) => value,
            Err(error) => {
                return Response::error(format!("Failed to read release routes: {error}"));
            }
        };
        // Compose routes are part of the immutable service configuration. A
        // rollback restores those bindings, including a Docker-only group.
        let routes = match &target.compose {
            Some(compose) => compose.routes(&environment),
            None => historical
                .as_ref()
                .map(|routing| routing.routes.clone())
                .unwrap_or_else(|| self.routes.read().routes_for_app(app_name)),
        };
        if target.container_options.tcp_port.is_some() && !routes.is_empty() {
            return Response::error("Private TCP services cannot have HTTP routes");
        }
        if routes.is_empty()
            && target.compose.is_none()
            && target.container_options.tcp_port.is_none()
        {
            return Response::error(format!(
                "Cannot rollback '{}': no routes are configured",
                app_name
            ));
        }
        // An older release may name a route another app environment owns now.
        if let Err(error) = self.refuse_claimed_routes(app_name, &routes, caller) {
            return Response::error(error);
        }
        let ssl = match self.state_store.get_ssl(app_name) {
            Ok(value) => value.unwrap_or_default(),
            Err(error) => {
                return Response::error(format!("Failed to read SSL credentials: {error}"));
            }
        };
        let source_ip = historical
            .map(|routing| routing.source_ip)
            .unwrap_or_else(|| {
                self.project_manager
                    .get_project(app_name)
                    .map(|app| app.config.read().source_ip)
                    .unwrap_or_default()
            });

        // Reinstall even if an earlier generation of this version is
        // draining. A rollback never invokes the leader's migration hook.
        let activate = matches!(phase, Some(RollbackPhase::Activate { .. }));
        let path = target_path.to_string_lossy();
        if !activate && (needs_preparation || target.release_kind == ReleaseKind::Container) {
            let secrets = if target.release_kind == ReleaseKind::Compose {
                match self.state_store.get_secrets(app_name) {
                    Ok(secrets) => secrets,
                    Err(error) => {
                        return Response::error(format!("Failed to read secrets: {error}"));
                    }
                }
            } else {
                HashMap::new()
            };
            let prepared = self.prepare_release(app_name, &path, secrets).await;
            if !prepared.is_ok() {
                return prepared;
            }
        }
        let key = match crate::container_runtime::install::read_key(&target_path) {
            Ok(key) => key,
            Err(error) => return Response::error(error),
        };
        if matches!(phase, Some(RollbackPhase::Prepare)) {
            let token = nanoid::nanoid!(32);
            let contents = serde_json::json!([token, key]).to_string();
            if let Err(error) = std::fs::write(pending, contents) {
                return Response::error(format!("Record rollback preparation: {error}"));
            }
            return Response::ok(serde_json::json!({"token":token}));
        }
        if activate && let Some(key) = key {
            let image = match crate::container_runtime::release_image(&target) {
                Ok(image) => image,
                Err(error) => return Response::error(error),
            };
            let data = crate::release::app_runtime_data_paths(&self.runtime.data_dir, app_name);
            let scope = roka_oci::install_scope(&data.app.to_string_lossy());
            if !matches!(
                roka_oci::client::has_install(&key, &image, &scope).await,
                Ok(true)
            ) {
                return Response::error("Rollback installation is no longer available");
            }
        }
        let response = self
            .deploy_app_locked(super::deploy::DeployRequest {
                app_name,
                version,
                path: &path,
                routes,
                source_ip,
                secrets_digest: None,
                secrets: None,
                storages: None,
                databases: None,
                ssl,
            })
            .await;
        if matches!(response, Response::Ok { .. }) {
            // Rollback runs directly through this RPC rather than the CLI's
            // deploy pipeline, which normally finalizes the release marker.
            if let Err(error) = self.finalize_release_locked(app_name, version).await {
                return Response::error(format!(
                    "Rollback activated '{version}', but release finalization failed: {error}"
                ));
            }
        }
        response
    }
}

fn tail_string(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &s[start..])
}

/// A release command to run once before a deploy's rollout.
pub(crate) struct ReleaseRun<'a> {
    pub(crate) app_name: &'a str,
    pub(crate) version: &'a str,
    pub(crate) path: &'a str,
    pub(crate) vars: HashMap<String, String>,
    pub(crate) secrets: HashMap<String, String>,
    pub(crate) storages: Option<HashMap<String, tako_core::StorageBinding>>,
    pub(crate) databases: HashMap<String, tako_core::DatabaseBinding>,
}

/// Removes a release command's temporary database bindings.
struct ReleaseDatabases<'a> {
    state: &'a crate::ServerState,
    app: &'a str,
}

impl Drop for ReleaseDatabases<'_> {
    fn drop(&mut self) {
        self.state.databases.end_release(self.app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_string_handles_multibyte_boundary() {
        let input = "あ".repeat(2_000);

        let tail = tail_string(&input, 4_000);

        assert!(tail.starts_with('…'));
        assert!(tail.len() <= 4_000 + "…".len());
    }
}
