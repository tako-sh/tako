use std::path::Path;

use crate::build::{
    BuildAdapter, infer_adapter_from_preset_reference, qualify_runtime_local_preset_ref,
};
use crate::commands::server;
use crate::config::{SecretsStore, ServerInventory, TakoToml};
use crate::output;

use super::format::format_environment_not_found_error;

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
    if routes.is_empty()
        && tako_config.compose.is_none()
        && tako_config.container_options.tcp_port.is_none()
    {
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

fn image_platform(arch: &str) -> Result<String, String> {
    match arch {
        "x86_64" | "amd64" => Ok("linux/amd64".into()),
        "aarch64" | "arm64" => Ok("linux/arm64".into()),
        _ => Err(format!("Unsupported server architecture '{arch}'")),
    }
}

pub(super) async fn resolve_image_platforms(
    servers: &mut ServerInventory,
    server_names: &[String],
) -> Result<Vec<(String, String)>, String> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut resolved = Vec::with_capacity(server_names.len());
    for name in server_names {
        let server = servers
            .get(name)
            .ok_or_else(|| format!("Unknown server '{name}'"))?;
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
                "server image platform",
            )
            .map_err(|error| format!("{name}: {error}"))?;
            let target = image_platform(&info.arch).map_err(|error| format!("{name}: {error}"))?;
            Ok::<_, String>((name, target, info.http_port))
        });
    }
    while let Some(result) = tasks.join_next().await {
        let (name, target, http_port) = result.map_err(|error| error.to_string())??;
        resolved.push((name.clone(), target));
        if let Some(server) = servers.servers.get_mut(&name) {
            server.http_port = http_port;
        }
    }
    resolved.sort();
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
            format!("Invalid runtime '{adapter_override}'. Expected bun, node, go or rust.")
        });
    }

    // A Next.js project can use Bun to install while running on Node.
    if tako_config
        .preset
        .as_deref()
        .is_some_and(crate::build::is_nextjs_preset)
    {
        return Ok(BuildAdapter::Node);
    }

    // A workspace-level frontend lockfile must not select Bun for a compiled service.
    if project_dir.join("Cargo.toml").is_file() {
        return Ok(BuildAdapter::Rust);
    }
    if project_dir.join("go.mod").is_file() {
        return Ok(BuildAdapter::Go);
    }

    if !tako_config.start.is_empty() {
        // Require an explicit runtime for an arbitrary command with only frontend tooling.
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
    let runtime = match configured_or_detected {
        BuildAdapter::Unknown => infer_adapter_from_preset_reference(preset_ref),
        other => other,
    };
    if tako_config.compile && runtime != BuildAdapter::Bun {
        return Err("compile = true requires the Bun runtime".into());
    }
    Ok(runtime)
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
