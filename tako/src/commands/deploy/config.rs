use std::path::Path;

use crate::build::{
    BuildAdapter, infer_adapter_from_preset_reference, qualify_runtime_local_preset_ref,
};
use crate::commands::server;
use crate::config::{SecretsStore, ServerInventory, ServerTarget, TakoToml};
use crate::output;

use super::format::{format_environment_not_found_error, format_server_target_metadata_error};

pub(super) fn resolve_deploy_environment(
    requested_env: Option<&str>,
    tako_config: &TakoToml,
) -> Result<String, String> {
    let env = if let Some(env) = requested_env {
        if env == "development" {
            return Err(
                "Environment 'development' is reserved for local development and cannot be deployed."
                    .to_string(),
            );
        }
        env.to_string()
    } else {
        "production".to_string()
    };

    if !tako_config.envs.contains_key(env.as_str()) {
        let available: Vec<String> = tako_config.envs.keys().cloned().collect();
        return Err(format_environment_not_found_error(&env, &available));
    }

    Ok(env)
}

pub(super) fn required_env_routes(
    tako_config: &TakoToml,
    env: &str,
) -> Result<Vec<String>, String> {
    let routes = tako_config
        .get_routes(env)
        .ok_or_else(|| format!("Environment '{env}' has no routes configured"))?;
    if routes.is_empty() && tako_config.compose.is_none() {
        return Err(format!(
            "Environment '{}' must define at least one route",
            env
        ));
    }
    Ok(routes)
}

pub(super) fn should_confirm_production_deploy(env: &str, skip: bool, interactive: bool) -> bool {
    env == "production" && !skip && interactive
}

/// Whether more than one deployable environment is configured. With a single
/// one, an implicit production deploy is unambiguous and needs no confirmation.
pub(super) fn has_multiple_deploy_targets(tako_config: &TakoToml) -> bool {
    tako_config.deployable_env_names().nth(1).is_some()
}

pub(super) fn format_production_deploy_confirm_prompt() -> String {
    format!("Deploy to {} now?", output::strong("production"),)
}

pub(super) fn format_production_deploy_confirm_hint() -> String {
    output::theme_muted("Pass --yes/-y to skip this prompt.")
}

pub(super) fn confirm_production_deploy(env: &str, skip: bool) -> std::io::Result<()> {
    if !should_confirm_production_deploy(env, skip, output::is_interactive()) {
        return Ok(());
    }

    output::warning(&format!(
        "You are deploying to {}.",
        output::strong("production")
    ));
    let hint = format_production_deploy_confirm_hint();
    let confirmed = output::confirm_with_description(
        &format_production_deploy_confirm_prompt(),
        Some(&hint),
        false,
    )
    .map_err(|e| std::io::Error::new(e.kind(), format!("Failed to read confirmation: {e}")))?;
    if confirmed {
        Ok(())
    } else {
        Err(output::operation_cancelled_error())
    }
}

pub(super) fn resolve_deploy_server_names(
    tako_config: &TakoToml,
    servers: &ServerInventory,
    env: &str,
) -> Result<Vec<String>, String> {
    let mut names = super::super::helpers::resolve_servers_for_env(tako_config, servers, env)?;
    names.sort();
    names.dedup();
    super::super::helpers::validate_server_names(&names, servers)?;
    Ok(names)
}

/// Deploy targets, offering to add a server when the environment's network
/// has none yet.
pub(super) async fn resolve_deploy_server_names_with_setup(
    tako_config: &TakoToml,
    servers: &mut ServerInventory,
    env: &str,
) -> Result<Vec<String>, String> {
    let original_error = match resolve_deploy_server_names(tako_config, servers, env) {
        Ok(names) => return Ok(names),
        Err(error) => error,
    };
    let Some(network) = crate::commands::env_network::resolved(env) else {
        return Err(original_error);
    };
    let empty = !servers.servers.values().any(|entry| {
        entry
            .native
            .as_ref()
            .is_some_and(|target| target.network.id == network.id)
    });
    if !empty {
        return Err(original_error);
    }
    let added = server::prompt_to_add_server(
        &format!(
            "Network {} has no servers yet. Deploying {env} needs at least one.",
            network.alias
        ),
        Some(&network.id),
    )
    .await
    .map_err(|e| format!("Failed to run server setup: {}", e))?;
    if added.is_none() {
        return Err(original_error);
    }
    *servers = crate::commands::helpers::load_management_servers(Some(vec![network])).await?;
    resolve_deploy_server_names(tako_config, servers, env)
}

pub(super) async fn refresh_native_build_targets(
    servers: &mut ServerInventory,
    server_names: &[String],
    require_bun: bool,
) -> Result<(), String> {
    let mut tasks = tokio::task::JoinSet::new();
    for name in server_names {
        let Some(server) = servers.get(name) else {
            continue;
        };
        if server.native.is_none() {
            if require_bun {
                return Err(format!(
                    "{name}: Cannot verify the Bun executable target. Upgrade Tako on this server before deploying."
                ));
            }
            continue;
        }
        let target = server.management_target();
        let name = name.clone();
        tasks.spawn(async move {
            let mut client = crate::management_http::ManagementClient::for_target(&target)
                .await
                .map_err(|error| format!("{name}: {error}"))?;
            let response = client
                .send(&tako_core::Command::ServerInfo)
                .await
                .map_err(|error| format!("{name}: {error}"))?;
            let info = crate::management_http::parse_ok_data::<tako_core::ServerRuntimeInfo>(
                response,
                "native server build target",
            )
            .map_err(|error| format!("{name}: {error}"))?;
            let target = ServerTarget::normalized(&info.arch, &info.libc).map_err(|error| format!("{name}: {error}"))?;
            if require_bun {
                let expected = tako_core::native_release::NativeTarget::from_linux(&target.arch, &target.libc)
                    .ok_or_else(|| format!("{name}: Unsupported Bun target {}", target.label()))?;
                if info.bun_executable_target.as_deref() != Some(expected.bun_target()) {
                    return Err(format!("{name}: Bun target {} is unavailable. Upgrade Tako and verify the glibc and CPU requirements, or deploy with Docker.", expected.bun_target()));
                }
            }
            Ok::<_, String>((name, target, info.http_port))
        });
    }
    while let Some(result) = tasks.join_next().await {
        let (name, target, http_port) = result.map_err(|error| error.to_string())??;
        servers
            .set_target(&name, target)
            .map_err(|error| error.to_string())?;
        if let Some(server) = servers.servers.get_mut(&name) {
            server.http_port = http_port;
        }
    }
    Ok(())
}

pub(super) fn resolve_deploy_server_targets(
    servers: &ServerInventory,
    server_names: &[String],
) -> Result<Vec<(String, ServerTarget)>, String> {
    let mut resolved = Vec::with_capacity(server_names.len());
    let mut missing = Vec::new();
    let mut invalid = Vec::new();

    for server_name in server_names {
        let Some(raw_target) = servers.get_target(server_name) else {
            missing.push(server_name.clone());
            continue;
        };

        match ServerTarget::normalized(&raw_target.arch, &raw_target.libc) {
            Ok(target) => resolved.push((server_name.clone(), target)),
            Err(err) => invalid.push(format!(
                "{} (arch='{}', libc='{}': {})",
                server_name, raw_target.arch, raw_target.libc, err
            )),
        }
    }

    if !missing.is_empty() || !invalid.is_empty() {
        return Err(format_server_target_metadata_error(&missing, &invalid));
    }

    Ok(resolved)
}

mod runtime_state;
pub(super) use runtime_state::{needs_channel_replay, needs_workflows};
pub(crate) use runtime_state::{project_needs_channel_replay, project_needs_workflows};

pub(super) fn resolve_build_adapter(
    project_dir: &Path,
    tako_config: &TakoToml,
) -> Result<BuildAdapter, String> {
    if let Some(adapter_override) = tako_config
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return BuildAdapter::from_id(adapter_override).ok_or_else(|| {
            format!(
                "Invalid runtime '{}'; expected one of: bun, node, go",
                adapter_override
            )
        });
    }

    if !tako_config.start.is_empty() {
        // An explicit start is a packaged executable. Unrelated workspace
        // tools should not select an adapter for its release.
        let Some(preset) = tako_config
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(BuildAdapter::Unknown);
        };
        let inferred = infer_adapter_from_preset_reference(preset);
        if inferred != BuildAdapter::Unknown {
            return Ok(inferred);
        }
    }

    Ok(crate::build::detect_build_adapter(project_dir))
}

pub(super) fn resolve_effective_build_adapter(
    project_dir: &Path,
    tako_config: &TakoToml,
    preset_ref: &str,
) -> Result<BuildAdapter, String> {
    let configured_or_detected = resolve_build_adapter(project_dir, tako_config)?;
    if configured_or_detected != BuildAdapter::Unknown {
        return Ok(configured_or_detected);
    }

    let inferred = infer_adapter_from_preset_reference(preset_ref);
    if inferred != BuildAdapter::Unknown {
        return Ok(inferred);
    }

    Ok(configured_or_detected)
}

pub(super) fn resolve_build_preset_ref(
    project_dir: &Path,
    tako_config: &TakoToml,
) -> Result<String, String> {
    let runtime = resolve_build_adapter(project_dir, tako_config)?;
    if let Some(preset_ref) = tako_config
        .preset
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return qualify_runtime_local_preset_ref(runtime, preset_ref);
    }
    Ok(runtime.default_preset().to_string())
}

/// Recheck the fixed release snapshot after publication has merged concurrent
/// changes. Early preflight validation may have observed different values.
pub(super) fn validate_release_secret_snapshot(
    config: &TakoToml,
    secrets: &SecretsStore,
    env: &str,
    server_count: usize,
    configure_bindings: bool,
) -> crate::validation::ValidationResult {
    let mut result = crate::validation::validate_secrets_for_deployment(secrets, env);
    if configure_bindings {
        result.merge(crate::validation::validate_ssl_for_deployment(
            &config.get_routes(env).unwrap_or_default(),
            config.get_ssl_provider(env),
            secrets,
            env,
        ));
        result.merge(crate::validation::validate_storages_for_deployment(
            config,
            secrets,
            env,
            server_count,
        ));
    }
    result
}

#[cfg(test)]
mod tests;
