mod config;
mod databases;
mod format;
mod images;
mod manifest;
mod overrides;
pub(crate) use overrides::ImageOverrides;
mod preflight;
mod project;
mod remote;
mod task_tree;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::app::require_app_name_from_config_path;
use crate::build::BuildAdapter;
use crate::commands::project_context;
use crate::config::{SecretsStore, ServerEntry, ServerInventory, TakoToml};
use crate::context::Ctx;
use crate::output;
use crate::validation::{
    validate_full_config, validate_secrets_for_deployment, validate_ssl_for_deployment,
    validate_storages_for_deployment,
};
use tracing::Instrument;

use config::{
    confirm_production_deploy, has_multiple_deploy_targets, required_env_routes,
    resolve_build_preset_ref, resolve_deploy_environment, resolve_deploy_server_names,
    resolve_deploy_server_names_with_setup, resolve_effective_build_adapter,
};
use format::{
    common_https_port_for_servers, format_build_plan_target_label, format_partial_failure_error,
    format_server_deploy_failure, format_server_not_found_error, format_server_targets_summary,
    format_servers_summary, print_deploy_summary_with_https_port,
};
use images::prepare_build_phase;
pub(crate) use images::{BuildOptions, PreviewOptions};
use preflight::run_server_preflight_checks;
#[cfg(test)]
use project::deploy_lock_path;
use project::{acquire_project_deploy_lock, source_bundle_root};
use remote::deploy_to_server;
use task_tree::{DeployTaskTreeController, build_image_target_groups};

pub(crate) use config::{project_needs_channel_replay, project_needs_workflows};
pub(crate) use manifest::resolve_deploy_main;

// Server placement uses inventory keys, while workflow overrides are keyed by member name.
fn workflow_server_name<'a>(servers: &'a ServerInventory, key: &'a str) -> &'a str {
    servers
        .get(key)
        .and_then(|server| server.native.as_ref())
        .map_or(key, |target| target.server_name.as_str())
}

/// A deploy-only client cannot create a service's generated database.
fn unprovisioned_service(service: databases::Service) -> String {
    format!(
        "Keep the servers' current {} database (creating one needs a full-access deploy)",
        service.table()
    )
}

/// Deployment configuration
#[derive(Clone)]
struct DeployConfig {
    app_name: String,
    version: String,
    routes: Vec<String>,
    source_ip: tako_core::SourceIpMode,
    /// The app environment's secret snapshot, pinned by the leader server.
    /// Servers resolve secret values from it; the client never sends them.
    secrets_digest: Option<String>,
    /// S3 bindings name their resource and carry no access keys.
    storages: HashMap<String, tako_core::StorageBinding>,
    ssl: tako_core::SslBinding,
    /// Database bindings, sent with the release command and the deploy.
    databases: HashMap<String, tako_core::DatabaseBinding>,
    channel_database: Option<tako_core::DatabaseBinding>,
    /// The `@workflows` binding of the app's workflow database.
    workflows_database: Option<tako_core::DatabaseBinding>,
    main: String,

    /// Configured release command, used to schedule the leader hook.
    release_command: Option<String>,
    configure_bindings: bool,

    /// Server name that runs the release command. Always
    /// `target_servers.first()` — kept here so per-server code can
    /// compare without re-deriving.
    leader_server: String,
    server_count: usize,
}

#[derive(Clone)]
struct ServerDeployTarget {
    name: String,
    server: ServerEntry,
    target_label: String,
    staging_dir: PathBuf,
}

struct BuildPhaseResult {
    _staging: Vec<tempfile::TempDir>,
    version: String,
    manifest_main: String,
    deploy_storages: HashMap<String, tako_core::StorageBinding>,
    deploy_ssl: tako_core::SslBinding,
    images_by_platform: HashMap<String, PathBuf>,
}

struct ValidationResult {
    tako_config: TakoToml,
    secrets: SecretsStore,
    env: String,
    warnings: Vec<String>,
}

/// Resolve the effective release command for an environment.
///
/// Precedence:
/// 1. `[envs.<env>].release` if set (including empty string, which clears).
/// 2. Top-level `release` if set.
/// 3. None.
///
/// An empty string (top-level or per-env) yields `None`.
pub(super) fn resolve_release_command(config: &TakoToml, env_name: &str) -> Option<String> {
    let candidate = config
        .envs
        .get(env_name)
        .and_then(|e| e.release.clone())
        .or_else(|| config.release.clone());
    candidate.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() { None } else { Some(s) }
    })
}

impl DeployConfig {
    /// Scoped clients assert only the runtime services' targets. The server
    /// supplies the existing bindings' secret peer keys and preserves all app
    /// SQL bindings.
    fn deploy_databases(&self, full: bool) -> Option<HashMap<String, tako_core::DatabaseBinding>> {
        let mut bindings = if full {
            self.databases.clone()
        } else {
            HashMap::new()
        };
        if let Some(replay) = &self.channel_database {
            bindings.insert(tako_core::CHANNEL_REPLAY_BINDING.to_owned(), replay.clone());
        }
        if let Some(workflows) = &self.workflows_database {
            bindings.insert(tako_core::WORKFLOWS_BINDING.to_owned(), workflows.clone());
        }
        (full || !bindings.is_empty()).then_some(bindings)
    }

    fn release_command_payload(&self, release_dir: &str) -> Option<tako_core::Command> {
        self.release_command.as_ref()?;
        Some(tako_core::Command::RunRelease {
            app: self.app_name.clone(),
            version: self.version.clone(),
            path: release_dir.to_string(),
            vars: HashMap::new(),
            secrets_digest: self.secrets_digest.clone(),
            storages: self.configure_bindings.then(|| self.storages.clone()),
            databases: self.databases.clone(),
        })
    }
}

pub fn run(
    ctx: &Ctx,
    images: ImageOverrides,
    env: Option<&str>,
    assume_yes: bool,
    description: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(ctx, images, env, assume_yes, description))
}

async fn run_async(
    ctx: &Ctx,
    images: ImageOverrides,
    requested_env: Option<&str>,
    assume_yes: bool,
    description: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let context = project_context::resolve_existing(ctx.config())?;
    let project_dir = context.project_dir;
    // Choosing the network can ask, so it happens before any spinner.
    let env = resolve_deploy_environment(
        requested_env,
        &TakoToml::load_from_file(&context.config_path)?,
    )?;
    let network = super::env_network::resolve(
        ctx.ui,
        &context.config_path,
        &env,
        super::env_network::Purpose::Deploy,
    )?;
    let validate = || -> Result<ValidationResult, String> {
        let _t = output::timed("Configuration validation");
        let tako_config =
            TakoToml::load_from_file(&context.config_path).map_err(|e| e.to_string())?;
        let servers = ServerInventory::load(Some(&network.id)).map_err(|e| e.to_string())?;
        // Deploy clients never read local secrets or keys: servers resolve
        // values from the network at deploy.
        let full = super::helpers::can_configure_bindings(&env).map_err(|e| e.to_string())?;
        let secrets = if full {
            SecretsStore::load_selected(&project_dir, &tako_config, Some(&env), ctx.is_dry_run())
                .map_err(|e| e.to_string())?
        } else {
            SecretsStore::default()
        };

        let config_result = validate_full_config(&tako_config, &servers, Some(&env));
        if config_result.has_errors() {
            return Err(format!(
                "Configuration errors:\n  {}",
                config_result.errors.join("\n  ")
            ));
        }
        let warnings = config_result.warnings.clone();

        Ok(ValidationResult {
            tako_config,
            secrets,
            env: env.clone(),
            warnings,
        })
    };
    let validation = if ctx.ui.mode.is_pretty() {
        output::with_spinner_silent("Validating configuration", validate)
            .map_err(|_| output::silent_exit_error())?
    } else {
        validate()?
    };

    let ValidationResult {
        tako_config,
        mut secrets,
        env,
        warnings,
    } = validation;
    let mut tako_config = tako_config;
    let mut servers =
        super::helpers::load_management_servers(ctx.ui, Some(vec![network.clone()])).await?;

    let eff_app_dir = project_dir.clone();

    let explicit_image = tako_config.container.is_some()
        || tako_config.image.is_some()
        || tako_config.compose.is_some();
    let (preflight_preset_ref, preflight_runtime_adapter) = if explicit_image {
        ("container".to_string(), BuildAdapter::Unknown)
    } else {
        let preset_ref = resolve_build_preset_ref(&eff_app_dir, &tako_config)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        let runtime_adapter =
            resolve_effective_build_adapter(&eff_app_dir, &tako_config, &preset_ref)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        (preset_ref, runtime_adapter)
    };

    // Promoting a generated image changes only where its bytes come from.
    // Resolve the app's runtime first so its hooks and worker lanes stay intact.
    let service_images = images.apply(&mut tako_config)?;
    let source_root = source_bundle_root(&project_dir, preflight_runtime_adapter.id());

    // Skip confirmation when the target is unambiguous: the user passed
    // --env production or --yes, or there is no other environment the
    // deploy could have implicitly missed.
    let skip_confirm = assume_yes
        || requested_env.is_some()
        || ctx.is_dry_run()
        || !has_multiple_deploy_targets(&tako_config);
    confirm_production_deploy(&env, skip_confirm, ctx.ui.mode.interactive)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    for warning in &warnings {
        output::warning(&format!("Validation: {}", warning));
    }

    let app_name = require_app_name_from_config_path(&context.config_path).map_err(
        |e| -> Box<dyn std::error::Error> {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()).into()
        },
    )?;
    let _deploy_lock = if ctx.is_dry_run() {
        None
    } else {
        Some(
            acquire_project_deploy_lock(&project_dir)
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?,
        )
    };
    // Fail before building images or uploading artifacts. The server also
    // checks every signed operation against the current network policy.
    let permissions = super::helpers::network_permissions(&network.id)?;
    if !permissions.is_full() && !permissions.can_deploy(&format!("{app_name}/{env}").parse()?) {
        return Err(format!(
            "This device cannot deploy to {app_name}/{env}. Ask a network owner for access."
        )
        .into());
    }
    let configure_bindings = permissions.is_full();
    if configure_bindings && !ctx.is_dry_run() {
        secrets = tokio::task::block_in_place(|| {
            crate::network::secrets::sync_environment(&project_dir, &app_name, &env, false, false)
        })?;
    }
    if configure_bindings {
        let secrets_result = validate_secrets_for_deployment(&secrets, &env);
        if secrets_result.has_errors() {
            return Err(format!("Secret errors: {}", secrets_result.errors.join("; ")).into());
        }
        for warning in secrets_result.warnings {
            output::warning(&warning);
        }
    }
    let routes = required_env_routes(&tako_config, &env)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let source_ip = tako_config.get_source_ip_mode(&env);
    let ssl_provider = tako_config.get_ssl_provider(&env);

    if configure_bindings {
        let ssl_result = validate_ssl_for_deployment(&routes, ssl_provider, &secrets, &env);
        if ssl_result.has_errors() {
            return Err(format!("SSL errors:\n  {}", ssl_result.errors.join("\n  ")).into());
        }
        for warning in ssl_result.warnings {
            output::warning(&format!("Validation: {}", warning));
        }
    }

    let server_names = if ctx.is_dry_run() {
        resolve_deploy_server_names(&tako_config, &servers, &env)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
    } else {
        resolve_deploy_server_names_with_setup(ctx.ui, &tako_config, &mut servers, &env)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
    };

    for server_name in &server_names {
        if !servers.contains(server_name) {
            return Err(format_server_not_found_error(server_name).into());
        }
    }

    let deployment_app_name = tako_core::project_deployment_id(&app_name, &env);
    let needs_replay =
        config::needs_channel_replay(&project_dir, &tako_config, preflight_runtime_adapter);
    let needs_workflows = config::needs_workflows(
        &project_dir,
        &tako_config,
        preflight_runtime_adapter,
        server_names
            .iter()
            .map(|name| workflow_server_name(&servers, name)),
    );
    let environment = &tako_config.envs[&env];
    let sdk_enabled = tako_config
        .compose
        .as_ref()
        .map_or(tako_config.container_options.sdk, |compose| {
            compose.has_sdk_services()
        });
    if (!environment.databases.is_empty() || !environment.kv.is_empty()) && !sdk_enabled {
        return Err("Enable the Tako SDK in the container or Compose service to use database and KV bindings.".into());
    }
    // Only deploys that bind, select, provision or revoke a database read the
    // directory, so an unreadable record cannot block unrelated apps.
    let reads_directory = configure_bindings
        || !environment.databases.is_empty()
        || !environment.kv.is_empty()
        || environment.channels.is_some()
        || environment.workflows.is_some()
        || needs_replay
        || needs_workflows;
    let mut database_records = if reads_directory {
        tokio::task::block_in_place(|| {
            crate::network::databases::list_from(&network, ctx.is_dry_run())
        })?
    } else {
        Vec::new()
    };
    let mut database_plan = databases::plan(
        &tako_config,
        &servers,
        &network.id,
        &env,
        &deployment_app_name,
        &database_records,
        configure_bindings,
        needs_replay,
        needs_workflows,
    )?;
    for service in [databases::Service::Channels, databases::Service::Workflows] {
        if database_plan.service(service).unprovisioned && !ctx.is_dry_run() {
            output::hint(&format!(
                "No {} database is provisioned for {env}; the servers keep their current one. Deploy once with full access to provision it.",
                service.table()
            ));
        }
    }
    if ctx.is_dry_run() {
        for (name, home) in &database_plan.create {
            output::dry_run_skip(&format!(
                "Create database {name} on {} (cached network plan)",
                home.name
            ));
        }
        for service in [databases::Service::Channels, databases::Service::Workflows] {
            let planned = database_plan.service(service);
            if let Some(binding) = &planned.binding {
                output::dry_run_skip(&format!(
                    "Use {} database {} on {} ({})",
                    service.table(),
                    binding.database_name,
                    binding.home.name,
                    if planned.implicit {
                        "automatic"
                    } else {
                        "configured"
                    }
                ));
            } else if planned.unprovisioned {
                output::dry_run_skip(&unprovisioned_service(service));
            }
        }
        output::dry_run_skip("Server checks");
        output::dry_run_skip("Build");
        for name in &server_names {
            output::dry_run_skip(&format!("Deploy to {}", output::strong(name)));
        }
        ctx.ui.blank_line();
        let https_port = common_https_port_for_servers(&server_names, &servers);
        print_deploy_summary_with_https_port(ctx.ui, "App", &app_name, &routes, https_port);
        if ctx.is_json() {
            return ctx.ui.json_result(serde_json::json!({
                "ok": true, "command": "deploy", "dry_run": true, "app": deployment_app_name,
                "servers": server_names, "source": "cached_network",
                "create_databases": database_plan.create.iter().map(|(name, home)| serde_json::json!({"name":name,"server":home.name})).collect::<Vec<_>>(),
                "channel_database": database_plan.replay.binding.as_ref().map(|b| serde_json::json!({"name":b.database_name,"server":b.home.name,"implicit":database_plan.replay.implicit})),
                "channel_replay_unprovisioned": database_plan.replay.unprovisioned,
                "workflows_database": database_plan.workflows.binding.as_ref().map(|b| serde_json::json!({"name":b.database_name,"server":b.home.name,"implicit":database_plan.workflows.implicit})),
                "workflows_unprovisioned": database_plan.workflows.unprovisioned,
            }));
        }
        return Ok(());
    }

    let server_targets = config::resolve_image_platforms(&mut servers, &server_names).await?;
    tracing::debug!("{}", format_servers_summary(&server_names));

    if configure_bindings {
        let storage_result =
            validate_storages_for_deployment(&tako_config, &secrets, &env, server_names.len());
        if storage_result.has_errors() {
            return Err(
                format!("Storage errors:\n  {}", storage_result.errors.join("\n  ")).into(),
            );
        }
        for warning in storage_result.warnings {
            output::warning(&format!("Validation: {}", warning));
        }
    }

    let share_image = tako_config.image.is_some();
    if let Some(server_targets_summary) =
        format_server_targets_summary(&server_targets, share_image)
    {
        tracing::debug!("{}", server_targets_summary);
    }
    let build_groups = build_image_target_groups(&server_targets, share_image);

    // Check the secrets key now, before starting the task tree, so missing-key
    // errors are shown against a clean terminal instead of being overpainted by
    // the live viewport.
    if configure_bindings && !ctx.is_dry_run() {
        crate::commands::secret::ensure_secret_key_available(&env, &secrets, Some(&project_dir))?;
    }

    // Only full clients publish secrets. A deploy client's servers apply what
    // full clients last published.
    if configure_bindings {
        secrets = tokio::task::block_in_place(|| {
            crate::network::secrets::sync_environment(&project_dir, &app_name, &env, true, false)
        })?;
        let final_validation = config::validate_release_secret_snapshot(
            &tako_config,
            &secrets,
            &env,
            server_names.len(),
            configure_bindings,
        );
        if final_validation.has_errors() {
            return Err(format!(
                "Secret errors after network synchronization:\n  {}",
                final_validation.errors.join("\n  ")
            )
            .into());
        }
    }

    let deploy_task_tree = DeployTaskTreeController::for_ctx(ctx, &server_names, &build_groups);
    if let Some(group) = build_groups.first() {
        deploy_task_tree.mark_build_target_running(&format_build_plan_target_label(group));
    }

    let preflight_deploy_app_name = tako_core::project_deployment_id(&app_name, &env);
    let mut preflight_handle = tokio::spawn(run_server_preflight_checks(
        server_names.clone(),
        servers.clone(),
        preflight_deploy_app_name,
        routes.clone(),
        deploy_task_tree.clone(),
    ));
    let build = prepare_build_phase(
        project_dir.clone(),
        source_root.clone(),
        eff_app_dir.clone(),
        app_name.clone(),
        env.clone(),
        tako_config.clone(),
        preflight_preset_ref.clone(),
        preflight_runtime_adapter,
        service_images,
        build_groups.clone(),
        Some(deploy_task_tree.clone()),
        description.map(str::to_owned),
    );

    let fail_phase = |error: String| -> Box<dyn std::error::Error> {
        deploy_task_tree.abort_incomplete();
        if deploy_task_tree.is_live() {
            deploy_task_tree.set_error_summary("Deploy failed".to_string());
            deploy_task_tree.finalize();
            return output::silent_exit_error().into();
        }
        error.into()
    };
    let mut preflight_done = false;
    let mut build_result: Option<BuildPhaseResult> = None;

    // The build runs project code. A client identity signs the server checks
    // first, then keeps its keys off disk until the build finishes.
    let mut suspended_keys = None;
    if crate::network::identity::is_active() {
        let result = (&mut preflight_handle)
            .await
            .map_err(|e| format!("Server checks task failed: {}", e))
            .and_then(|result| result);
        result.map_err(fail_phase)?;
        preflight_done = true;
        suspended_keys = crate::network::identity::suspend_keys()
            .inspect_err(|_| deploy_task_tree.abort_incomplete())?;
    }
    let mut build_handle = tokio::spawn(build);

    while !preflight_done || build_result.is_none() {
        tokio::select! {
            result = &mut preflight_handle, if !preflight_done => {
                let result = result
                    .map_err(|e| format!("Server checks task failed: {}", e))
                    .and_then(|result| result);
                match result {
                    Ok(()) => preflight_done = true,
                    Err(error) => {
                        if build_result.is_none() {
                            build_handle.abort();
                        }
                        return Err(fail_phase(error));
                    }
                }
            }
            result = &mut build_handle, if build_result.is_none() => {
                let result = result
                    .map_err(|e| format!("Build task failed: {}", e))
                    .and_then(|result| result);
                match result {
                    Ok(build) => build_result = Some(build),
                    Err(error) => {
                        if !preflight_done {
                            preflight_handle.abort();
                        }
                        deploy_task_tree.fail_current_build_target(error.clone());
                        return Err(fail_phase(error));
                    }
                }
            }
        }
    }

    let setup = deploy_task_tree.guard_setup();
    if let Some(suspended_keys) = suspended_keys {
        suspended_keys.resume()?;
    }

    let BuildPhaseResult {
        _staging,
        version,
        manifest_main,
        deploy_storages,
        deploy_ssl,
        images_by_platform,
    } = build_result.expect("build result should be present");

    // ===== Deploy =====

    let leader_server = server_names
        .first()
        .cloned()
        .ok_or("no servers selected for deploy")?;
    let release_command = resolve_release_command(&tako_config, &env);
    if configure_bindings {
        databases::provision(
            &database_plan,
            &network,
            &deployment_app_name,
            &mut database_records,
        )
        .await?;
        if tako_config.record_runtime_databases(
            &context.config_path,
            &env,
            &network.id,
            database_plan.generated_bindings_to_record(),
        )? {
            output::hint(&format!(
                "Recorded the database bindings for {env} in {}.",
                context.config_path.display()
            ));
        }
    }
    // An administrator's deploy also revokes the grants of an environment
    // that no longer binds the network's databases.
    let revokes_grants = configure_bindings && !database_records.is_empty();
    let mut granted = None;
    if !database_plan.sql.is_empty() || !database_plan.kv.is_empty() || revokes_grants {
        let prepared = databases::prepare(databases::Preparation {
            plan: &database_plan,
            records: &database_records,
            config: &tako_config,
            servers: &servers,
            secrets: &secrets,
            project_dir: &project_dir,
            env: &env,
            app: &deployment_app_name,
            targets: &server_names,
            administrator: configure_bindings,
            release: release_command.is_some(),
        })
        .await?;
        databases::apply_peer_keys(&mut database_plan.sql, &prepared.peer_keys);
        databases::apply_peer_keys(&mut database_plan.kv, &prepared.peer_keys);
        if let Some(replay) = &mut database_plan.replay.binding {
            replay.binding.peer_key = prepared
                .replay_peer_keys
                .get(&replay.home.device_id)
                .cloned();
        }
        if let Some(workflows) = &mut database_plan.workflows.binding {
            workflows.binding.peer_key = prepared
                .workflows_peer_keys
                .get(&workflows.home.device_id)
                .cloned();
        }
        granted = Some(prepared);
    }
    // Pin the environment's secret snapshot on the leader once it holds what
    // this deploy published. Every server then applies exactly that snapshot.
    let secrets_digest = if ctx.is_dry_run() {
        None
    } else {
        let leader = servers
            .get(&leader_server)
            .ok_or("Leader server is missing from the server inventory")?;
        let mut client = crate::management_http::ManagementClient::for_server(leader).await?;
        let published = std::mem::take(&mut secrets.published);
        Some(
            remote::query_secrets_digest(&mut client, &deployment_app_name, published)
                .await
                .map_err(|error| format!("Could not pin this deploy's secrets: {error}"))?,
        )
    };
    let deploy_config = Arc::new(DeployConfig {
        app_name: deployment_app_name.clone(),
        version: version.clone(),
        routes: routes.clone(),
        source_ip,
        secrets_digest,
        storages: deploy_storages,
        ssl: deploy_ssl,
        // Binding names are unique across databases and KV stores.
        databases: crate::commands::db::target::wire_bindings(&database_plan.sql)
            .into_iter()
            .chain(crate::commands::db::target::wire_bindings(
                &database_plan.kv,
            ))
            .collect(),
        channel_database: database_plan.replay.binding.map(|replay| replay.binding),
        workflows_database: database_plan
            .workflows
            .binding
            .map(|workflows| workflows.binding),
        main: manifest_main,
        release_command,
        configure_bindings,
        leader_server,
        server_count: server_names.len(),
    });
    let target_by_server: HashMap<String, String> = server_targets.into_iter().collect();

    let mut targets = Vec::new();
    for server_name in &server_names {
        let server = servers.get(server_name).unwrap().clone();
        let target = target_by_server.get(server_name).ok_or_else(|| {
            format!(
                "Missing resolved target metadata for server '{}'",
                server_name
            )
        })?;
        let target_label = target.clone();
        let staging_dir = images_by_platform
            .get(&target_label)
            .ok_or_else(|| format!("Missing image for {} on {}", target_label, server_name))?;
        targets.push(ServerDeployTarget {
            name: server_name.clone(),
            server,
            target_label,
            staging_dir: staging_dir.clone(),
        });
    }
    // Every target must finish its install before the leader runs a release
    // hook or any target starts switching traffic.
    let (prepared_tx, prepared_rx) = tokio::sync::mpsc::channel(targets.len());
    let mut prepared_rx = Some(prepared_rx);

    setup.finish();

    // Spawn parallel deploy tasks
    let mut handles = Vec::new();
    for target in &targets {
        let server = target.server.clone();
        let server_name = target.name.clone();
        let target_label = target.target_label.clone();
        let staging_dir = target.staging_dir.clone();
        let deploy_config = deploy_config.clone();
        let task_tree = deploy_task_tree.clone();
        let preparation = if target.name == deploy_config.leader_server {
            remote::ReleasePreparation::Leader(prepared_rx.take().expect("one deploy leader"))
        } else {
            remote::ReleasePreparation::Follower(prepared_tx.clone())
        };

        let span = output::scope(&server_name);
        let handle = tokio::spawn(
            async move {
                deploy_to_server(
                    &deploy_config,
                    &server_name,
                    &server,
                    &staging_dir,
                    &target_label,
                    task_tree,
                    preparation,
                )
                .await
            }
            .instrument(span),
        );
        handles.push(handle);
    }

    drop(prepared_tx);

    let mut failed = 0;
    for (target, handle) in targets.iter().zip(handles) {
        let message = match handle.await {
            Ok(Ok(())) => {
                tracing::debug!("{} deploy succeeded", target.name);
                continue;
            }
            Ok(Err(error)) => error.to_string(),
            Err(error) => format!("Deploy task failed: {error}"),
        };
        failed += 1;
        deploy_task_tree.fail_unfinished_target(&target.name, &message);
        if !deploy_task_tree.is_live() {
            output::error(&format_server_deploy_failure(
                &target.name,
                &target.server,
                &message,
            ));
        }
    }

    // ===== Summary =====
    if failed == 0 {
        // Every server runs the new release; grants only the old one used
        // can go.
        if let Some(granted) = granted {
            databases::narrow_grants(granted).await;
        }
        let https_port = common_https_port_for_servers(&server_names, &servers);
        if deploy_task_tree.is_live() {
            deploy_task_tree.set_success_summary(&version, &routes, https_port);
            deploy_task_tree.finalize();
        } else {
            ctx.ui.blank_line();
            print_deploy_summary_with_https_port(ctx.ui, "Release", &version, &routes, https_port);
        }

        if ctx.is_json() {
            return ctx.ui.json_result(serde_json::json!({
                "ok": true, "command": "deploy",
                "created_databases": database_plan.create.iter().map(|(name, home)| serde_json::json!({"name":name, "server":home.name})).collect::<Vec<_>>()
            }));
        }
        Ok(())
    } else {
        let succeeded = targets.len() - failed;
        let total = targets.len();
        if deploy_task_tree.is_live() {
            deploy_task_tree.set_error_summary(format!("Deployed to {succeeded}/{total} servers"));
            deploy_task_tree.finalize();
            return Err(output::silent_exit_error().into());
        }
        if ctx.ui.mode.is_pretty() {
            ctx.ui.line(&output::theme_error(format!(
                "{succeeded}/{total} servers deployed"
            )));
            return Err(output::silent_exit_error().into());
        }
        Err(format_partial_failure_error(failed).into())
    }
}

#[cfg(test)]
mod release_resolution_tests;

#[cfg(test)]
mod tests;
