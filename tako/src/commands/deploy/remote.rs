use std::future::Future;
use std::path::Path;

use crate::management_http::{self, ManagementClient};
use crate::output;
use tako_core::{Command, ReleaseUploadPlan, Response};

use super::DeployConfig;
use super::format::{format_deploy_step_failure, format_size};
use super::task_tree::DeployTaskTreeController;

type StartPermission = tokio::sync::oneshot::Sender<Result<(), String>>;

pub(super) enum ReleasePreparation {
    Leader(tokio::sync::mpsc::Receiver<StartPermission>),
    Follower(tokio::sync::mpsc::Sender<StartPermission>),
}

impl ReleasePreparation {
    // Dropping either side on an upload or install error must unblock its
    // peers without letting them activate a partially prepared deployment.
    async fn synchronize(
        self,
        server_count: usize,
        release: impl Future<Output = Result<(), String>>,
    ) -> Result<(), String> {
        const CANCELLED: &str = "Deployment cancelled before all servers were ready";
        match self {
            Self::Leader(mut prepared) => {
                let mut followers = Vec::new();
                for _ in 1..server_count {
                    followers.push(prepared.recv().await.ok_or(CANCELLED)?);
                }
                let result = release.await;
                for follower in followers {
                    let _ = follower.send(result.clone());
                }
                result
            }
            Self::Follower(prepared) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                prepared.send(tx).await.map_err(|_| CANCELLED)?;
                drop(prepared);
                rx.await.map_err(|_| CANCELLED)?
            }
        }
    }
}

pub(super) fn parse_existing_routes_response(
    response: Response,
) -> Result<Vec<(String, Vec<String>)>, String> {
    match response {
        Response::Ok { data } => Ok(data
            .get("routes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let app = item.get("app")?.as_str()?.to_string();
                        let routes = item
                            .get("routes")
                            .and_then(|r| r.as_array())
                            .map(|r| {
                                r.iter()
                                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        Some((app, routes))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()),
        Response::Error { message, .. } => Err(format!("tako-server error (routes): {}", message)),
    }
}

pub(super) async fn run_deploy_step<T, E, Fut>(
    loading: &str,
    success: &str,
    use_spinner: bool,
    work: Fut,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    Fut: Future<Output = Result<T, E>> + Send,
    T: Send,
    E: Send + std::fmt::Display + Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if use_spinner {
        let error_label = format!("{} failed", loading.trim_end_matches('…'));
        output::with_spinner_async_err(loading, success, &error_label, work)
            .await
            .map_err(Into::into)
    } else {
        tracing::debug!("{}", loading);
        work.await.map_err(Into::into)
    }
}

pub(super) async fn run_task_tree_deploy_step<T, E, Fut>(
    task_tree: &DeployTaskTreeController,
    server_name: &str,
    step: &str,
    work: Fut,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    Fut: Future<Output = Result<T, E>> + Send,
    T: Send,
    E: Send + std::fmt::Display + Into<Box<dyn std::error::Error + Send + Sync>>,
{
    run_task_tree_deploy_step_with_detail(task_tree, server_name, step, None, work).await
}

async fn run_task_tree_deploy_step_with_detail<T, E, Fut>(
    task_tree: &DeployTaskTreeController,
    server_name: &str,
    step: &str,
    success_detail: Option<String>,
    work: Fut,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    Fut: Future<Output = Result<T, E>> + Send,
    T: Send,
    E: Send + std::fmt::Display + Into<Box<dyn std::error::Error + Send + Sync>>,
{
    run_task_tree_deploy_step_with_detail_and_error_cleanup(
        task_tree,
        server_name,
        step,
        success_detail,
        work,
        || async {},
    )
    .await
}

pub(super) async fn run_task_tree_deploy_step_with_detail_and_error_cleanup<
    T,
    E,
    Fut,
    Cleanup,
    CleanupFut,
>(
    task_tree: &DeployTaskTreeController,
    server_name: &str,
    step: &str,
    success_detail: Option<String>,
    work: Fut,
    cleanup_on_error: Cleanup,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    Fut: Future<Output = Result<T, E>> + Send,
    T: Send,
    E: Send + std::fmt::Display + Into<Box<dyn std::error::Error + Send + Sync>>,
    Cleanup: FnOnce() -> CleanupFut + Send,
    CleanupFut: Future<Output = ()> + Send,
{
    task_tree.mark_deploy_step_running(server_name, step);
    match work.await {
        Ok(value) => {
            let success_label = match step {
                "connecting" => "Preflight",
                "uploading" => "Uploaded",
                "preparing" => "Prepared",
                "starting" => "Started",
                "finalizing" => "Finalized",
                _ => step,
            };
            task_tree.rename_deploy_step(server_name, step, success_label);
            task_tree.succeed_deploy_step(server_name, step, success_detail);
            Ok(value)
        }
        Err(error) => {
            let message = error.to_string();
            cleanup_on_error().await;
            task_tree.fail_deploy_step(server_name, step, message.clone());
            let failed_label = match step {
                "connecting" => "Preflight failed",
                "uploading" => "Upload failed",
                "preparing" => "Prepare failed",
                "starting" => "Start failed",
                "finalizing" => "Finalize failed",
                _ => step,
            };
            task_tree.rename_deploy_step(server_name, step, failed_label);
            task_tree.fail_deploy_target_without_detail(server_name);
            task_tree.cancel_pending_deploy_children(server_name);
            Err(error.into())
        }
    }
}

fn release_response_result(response: Response) -> Result<serde_json::Value, String> {
    match response {
        Response::Ok { data } => Ok(data),
        Response::Error { message, .. } => Err(message
            .strip_prefix("Deploy failed: ")
            .unwrap_or(&message)
            .to_string()),
    }
}

async fn prepare_release_upload_plan(
    client: &mut ManagementClient,
    config: &DeployConfig,
) -> Result<ReleaseUploadPlan, management_http::ManagementError> {
    let response = client
        .send(&Command::PrepareReleaseUpload {
            app: config.app_name.clone(),
            version: config.version.clone(),
        })
        .await?;
    management_http::parse_ok_data(response, "release upload plan")
}

async fn prepare_deploy_metadata(
    config: &DeployConfig,
    client: &mut ManagementClient,
    release_dir: &str,
) -> Result<(), management_http::ManagementError> {
    let response = client
        .send(&Command::PrepareDeploy {
            app: config.app_name.clone(),
            version: config.version.clone(),
            path: release_dir.to_string(),
            routes: config.routes.clone(),
            ssl: ssl_binding_for_start_command(&config.ssl),
            secrets_digest: config.secrets_digest.clone(),
            force: config.force,
        })
        .await?;
    release_response_result(response).map_err(management_http::ManagementError::Message)?;
    Ok(())
}

async fn plan_image_transfer(
    config: &DeployConfig,
    staging_dir: &Path,
    cached_layers: std::collections::BTreeMap<String, u64>,
) -> Result<tako_compose::image_bundle::transfer::Upload, management_http::ManagementError> {
    let root = staging_dir.to_owned();
    let app = config.app_name.clone();
    let version = config.version.clone();
    tokio::task::spawn_blocking(move || {
        tako_compose::image_bundle::transfer::prepare_with_cache(
            &root,
            &app,
            &version,
            &cached_layers,
        )
    })
    .await
    .map_err(|e| management_http::ManagementError::Message(e.to_string()))?
    .map_err(management_http::ManagementError::Message)
}

async fn upload_release_images(
    client: &mut ManagementClient,
    config: &DeployConfig,
    server_name: &str,
    staging_dir: &Path,
    upload_plan: ReleaseUploadPlan,
    use_spinner: bool,
    task_tree: Option<&DeployTaskTreeController>,
) -> Result<ReleaseUploadPlan, Box<dyn std::error::Error + Send + Sync>> {
    if !upload_plan.upload_required {
        tracing::debug!("Release already exists, skipping image upload");
        if let Some(task_tree) = task_tree {
            task_tree.skip_deploy_step(server_name, "uploading", "cached");
        }
        return Ok(upload_plan);
    }

    let has_server_cache = !upload_plan.cached_layers.is_empty();
    let upload = plan_image_transfer(config, staging_dir, upload_plan.cached_layers).await?;
    let upload_detail = format_size(upload.size);
    let upload_timer = output::timed(&format!("Upload images ({upload_detail})"));
    let transfer = async {
        let used_cache = has_server_cache && upload.size < upload.expanded_size;
        let mut response = client
            .upload_release_images(&config.app_name, &config.version, upload)
            .await?;
        // A concurrent activation can replace the advertised layer inventory.
        // Retry only this condition, with a fresh body and signature.
        if used_cache
            && response
                .error_message()
                .is_some_and(tako_compose::image_bundle::transfer::is_cache_miss)
        {
            tracing::debug!("Image layer inventory changed, retrying without server cache");
            let full = plan_image_transfer(config, staging_dir, Default::default()).await?;
            response = client
                .upload_release_images(&config.app_name, &config.version, full)
                .await?;
        }
        management_http::parse_ok_data::<ReleaseUploadPlan>(response, "release image upload")
    };
    let result = if let Some(task_tree) = task_tree {
        run_task_tree_deploy_step_with_detail(
            task_tree,
            server_name,
            "uploading",
            Some(upload_detail),
            transfer,
        )
        .await
    } else {
        run_deploy_step("Uploading…", "Uploaded", use_spinner, transfer).await
    };
    drop(upload_timer);

    result.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
        format_deploy_step_failure("Uploading", &e.to_string()).into()
    })
}

async fn prepare_release(
    config: &DeployConfig,
    client: &mut ManagementClient,
    release_dir: &str,
) -> Result<(), management_http::ManagementError> {
    let response = client
        .send(&Command::PrepareRelease {
            app: config.app_name.clone(),
            path: release_dir.to_string(),
            secrets_digest: config.secrets_digest.clone(),
            force: config.force,
        })
        .await?;
    release_response_result(response).map_err(management_http::ManagementError::Message)?;
    Ok(())
}

pub(super) fn ssl_binding_for_start_command(ssl: &tako_core::SslBinding) -> tako_core::SslBinding {
    tako_core::SslBinding {
        provider: ssl.provider,
        cloudflare_api_token: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_uploaded_release(
    config: &DeployConfig,
    client: &mut ManagementClient,
    server_name: &str,
    release_dir: &str,
    preparation_required: bool,
    use_spinner: bool,
    task_tree: Option<&DeployTaskTreeController>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let result = if let Some(task_tree) = task_tree {
        run_task_tree_deploy_step(task_tree, server_name, "preparing", async {
            prepare_deploy_metadata(config, client, release_dir).await?;
            if preparation_required {
                prepare_release(config, client, release_dir).await?;
            }
            Ok::<_, management_http::ManagementError>(())
        })
        .await
    } else {
        run_deploy_step("Preparing…", "Prepared", use_spinner, async {
            prepare_deploy_metadata(config, client, release_dir).await?;
            if preparation_required {
                prepare_release(config, client, release_dir).await?;
            }
            Ok::<_, management_http::ManagementError>(())
        })
        .await
    };

    result.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
        format_deploy_step_failure("Preparing", &e.to_string()).into()
    })
}

async fn finish_preparation(
    config: &DeployConfig,
    client: &mut ManagementClient,
    server_name: &str,
    release_dir: &str,
    task_tree: Option<&DeployTaskTreeController>,
    preparation: ReleasePreparation,
) -> Result<(), String> {
    let is_leader = matches!(preparation, ReleasePreparation::Leader(_));
    let task_tree = task_tree.filter(|_| config.release_command.is_some());
    if let Some(tree) = task_tree {
        tree.add_release_step(server_name, is_leader);
    }
    let release = async {
        let Some(command) = config.release_command_payload(release_dir) else {
            return Ok(());
        };
        if let Some(tree) = task_tree {
            tree.mark_release_step_running(server_name);
        }
        let response = client.send(&command).await.map_err(|e| e.to_string())?;
        release_response_result(response)
            .map(|_| ())
            .map_err(|message| format_deploy_step_failure("Release command", &message))
    };
    let result = preparation.synchronize(config.server_count, release).await;
    if let Some(tree) = task_tree {
        match &result {
            Ok(()) => tree.succeed_release_step(server_name, None),
            Err(message) if is_leader => tree.fail_release_step(server_name, message.clone()),
            Err(_) => tree.cancel_release_step(server_name, "release cancelled"),
        }
    }
    result
}

async fn send_deploy_command(
    config: &DeployConfig,
    client: &mut ManagementClient,
    release_dir: &str,
) -> Result<(), management_http::ManagementError> {
    let server_admin = client.can_manage_server();
    let response = client
        .send(&Command::Deploy {
            app: config.app_name.clone(),
            version: config.version.clone(),
            path: release_dir.to_string(),
            routes: config.routes.clone(),
            source_ip: config.source_ip,
            secrets_digest: config.secrets_digest.clone(),
            storages: Some(config.storages.clone()),
            // Database bindings need grants, which only full clients make.
            databases: config.deploy_databases(server_admin),
            ssl: ssl_binding_for_start_command(&config.ssl),
            force: config.force,
        })
        .await?;
    release_response_result(response).map_err(management_http::ManagementError::Message)?;
    Ok(())
}

async fn cleanup_prepared_deploy_with_client(
    client: &mut ManagementClient,
    app: &str,
    version: &str,
) -> Result<(), String> {
    let response = client
        .send(&Command::CleanupPreparedDeploy {
            app: app.to_string(),
            version: version.to_string(),
        })
        .await
        .map_err(|error| error.to_string())?;
    release_response_result(response)?;
    Ok(())
}

async fn cleanup_release_with_client(
    client: &mut ManagementClient,
    app: &str,
    version: &str,
) -> Result<(), String> {
    let response = client
        .send(&Command::CleanupRelease {
            app: app.to_string(),
            version: version.to_string(),
        })
        .await
        .map_err(|error| error.to_string())?;
    release_response_result(response)?;
    Ok(())
}

async fn finish_deploy_housekeeping(
    config: &DeployConfig,
    client: &mut ManagementClient,
    server_name: &str,
    use_spinner: bool,
    task_tree: Option<&DeployTaskTreeController>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let finalize = async {
        let response = client
            .send(&Command::FinalizeRelease {
                app: config.app_name.clone(),
                version: config.version.clone(),
            })
            .await?;
        release_response_result(response).map_err(management_http::ManagementError::Message)?;
        Ok::<(), management_http::ManagementError>(())
    };

    if let Some(task_tree) = task_tree {
        run_task_tree_deploy_step(task_tree, server_name, "finalizing", finalize).await?;
    } else {
        run_deploy_step("Finalizing…", "Finalized", use_spinner, finalize).await?;
    }

    if let Some(task_tree) = task_tree {
        task_tree.succeed_deploy_target(server_name, None);
    }

    Ok(())
}

fn should_cleanup_release_after_deploy_error(
    release_preexisted: bool,
    release_start_attempted: bool,
) -> bool {
    // Once the start RPC is attempted, a transport error is ambiguous: the
    // server may already have activated this version.
    !release_preexisted && !release_start_attempted
}

fn should_cleanup_prepared_deploy_after_error(release_start_attempted: bool) -> bool {
    !release_start_attempted
}

/// Deploy to a single server over signed HTTP management.
#[allow(clippy::too_many_arguments)]
pub(super) async fn deploy_to_server(
    config: &DeployConfig,
    server_name: &str,
    server: &crate::config::ServerEntry,
    staging_dir: &Path,
    target_label: &str,
    use_spinner: bool,
    task_tree: Option<DeployTaskTreeController>,
    preparation: ReleasePreparation,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _server_deploy_timer =
        output::timed(&format!("Server deploy ({target_label}:{})", server.host));
    let mut client = ManagementClient::for_server(server)
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
    let upload_plan = prepare_release_upload_plan(&mut client, config)
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
    let release_preexisted = !upload_plan.upload_required && !upload_plan.preparation_required;
    let release_dir = upload_plan.path.clone();
    let mut release_start_attempted = false;

    let result = async {
        let uploaded_plan = upload_release_images(
            &mut client,
            config,
            server_name,
            staging_dir,
            upload_plan,
            use_spinner,
            task_tree.as_ref(),
        )
        .await?;
        let release_dir = uploaded_plan.path;

        prepare_uploaded_release(
            config,
            &mut client,
            server_name,
            &release_dir,
            uploaded_plan.preparation_required,
            use_spinner,
            task_tree.as_ref(),
        )
        .await?;

        finish_preparation(
            config,
            &mut client,
            server_name,
            &release_dir,
            task_tree.as_ref(),
            preparation,
        )
        .await?;

        tracing::debug!(
            "{}",
            super::format::format_deploy_main_message(&config.main, target_label,)
        );

        release_start_attempted = true;

        let start_result = if let Some(task_tree) = &task_tree {
            run_task_tree_deploy_step_with_detail_and_error_cleanup(
                task_tree,
                server_name,
                "starting",
                None,
                async { send_deploy_command(config, &mut client, &release_dir).await },
                || async {},
            )
            .await
        } else {
            run_deploy_step("Starting…", "Started", use_spinner, async {
                send_deploy_command(config, &mut client, &release_dir).await
            })
            .await
        };
        start_result.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
            format_deploy_step_failure("Starting", &e.to_string()).into()
        })?;

        finish_deploy_housekeeping(
            config,
            &mut client,
            server_name,
            use_spinner,
            task_tree.as_ref(),
        )
        .await?;

        Ok(())
    }
    .await;

    if result.is_err()
        && should_cleanup_prepared_deploy_after_error(release_start_attempted)
        && let Err(error) =
            cleanup_prepared_deploy_with_client(&mut client, &config.app_name, &config.version)
                .await
    {
        tracing::warn!("Failed to cleanup prepared deploy metadata: {error}");
    }

    if result.is_err()
        && should_cleanup_release_after_deploy_error(release_preexisted, release_start_attempted)
        && let Err(error) =
            cleanup_release_with_client(&mut client, &config.app_name, &config.version).await
    {
        tracing::warn!("Failed to cleanup partial release {release_dir}: {error}");
    }

    result
}

/// Query the remote server for the SHA-256 hash of an app's current secrets.
/// Returns `None` if the query fails.
/// Pin the app environment's secret snapshot on the leader server, after it
/// holds every version this deploy published.
pub(super) async fn query_secrets_digest(
    client: &mut ManagementClient,
    app_name: &str,
    published: Vec<tako_core::PublishedSecret>,
) -> Result<String, String> {
    let response = client
        .send(&Command::SecretsDigest {
            app: app_name.to_string(),
            published,
        })
        .await
        .map_err(|error| error.to_string())?;
    let data = release_response_result(response)?;
    data.get("digest")
        .and_then(|digest| digest.as_str())
        .map(str::to_string)
        .ok_or_else(|| "The server did not return a secret snapshot".to_string())
}

#[cfg(test)]
mod tests;
