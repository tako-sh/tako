use crate::config::{ServerEntry, ServerInventory};
use crate::output;

use super::task_tree::ImageBuildGroup;

/// A label + value pair for the deploy summary. The label is rendered in accent
/// color and the value in the default (normal) color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SummaryLine {
    pub(super) label: String,
    pub(super) value: String,
}

pub(super) fn format_build_plan_target_label(group: &ImageBuildGroup) -> String {
    group
        .display_target_label
        .as_deref()
        .unwrap_or("shared target")
        .to_string()
}

pub(super) fn format_preflight_complete_message(server_names: &[String]) -> String {
    if server_names.len() == 1 {
        format!("Checked {}", server_names[0])
    } else {
        format!("Checked {} servers", server_names.len())
    }
}

pub(super) fn format_deploy_summary_lines_with_https_port(
    primary_label: &str,
    primary_value: &str,
    routes: &[String],
    https_port: Option<u16>,
) -> Vec<SummaryLine> {
    let mut lines = vec![SummaryLine {
        label: primary_label.to_string(),
        value: primary_value.to_string(),
    }];
    if let Some((first_route, remaining_routes)) = routes.split_first() {
        lines.push(SummaryLine {
            label: "Routes".to_string(),
            value: format_route_url_with_https_port(first_route, https_port),
        });
        for route in remaining_routes {
            lines.push(SummaryLine {
                label: String::new(),
                value: format_route_url_with_https_port(route, https_port),
            });
        }
    }
    lines
}

pub(super) fn print_deploy_summary_with_https_port(
    primary_label: &str,
    primary_value: &str,
    routes: &[String],
    https_port: Option<u16>,
) {
    let lines = format_deploy_summary_lines_with_https_port(
        primary_label,
        primary_value,
        routes,
        https_port,
    );
    let max_label_width = lines.iter().map(|l| l.label.len()).max().unwrap_or(0);
    for line in lines {
        let padded_label = format!("{:<width$}", line.label, width = max_label_width);
        let formatted = format!("{} {}", padded_label, line.value);
        if output::is_pretty() {
            output::line(&formatted);
        } else {
            tracing::info!("{}", formatted);
        }
    }
}

pub(super) fn format_route_url_with_https_port(route: &str, https_port: Option<u16>) -> String {
    let Some(port) = https_port.filter(|port| *port != 443) else {
        return format!("https://{route}");
    };
    let (host, path) = route.split_once('/').unwrap_or((route, ""));
    if path.is_empty() {
        format!("https://{host}:{port}")
    } else {
        format!("https://{host}:{port}/{path}")
    }
}

pub(super) fn common_https_port_for_servers(
    server_names: &[String],
    servers: &ServerInventory,
) -> Option<u16> {
    let mut ports = server_names
        .iter()
        .filter_map(|name| servers.get(name).map(|server| server.https_port));
    let first = ports.next()?;
    ports.all(|port| port == first).then_some(first)
}

#[cfg(test)]
pub(super) fn format_build_stages_summary_for_output(
    stage_summary: &[String],
    target_label: Option<&str>,
) -> Option<String> {
    if stage_summary.is_empty() {
        return None;
    }
    Some(format_build_stages_summary(stage_summary, target_label))
}

#[cfg(test)]
pub(super) fn format_build_stages_summary(
    stage_summary: &[String],
    target_label: Option<&str>,
) -> String {
    match target_label {
        Some(label) => format!("Build stages for {}: {}", label, stage_summary.join(" -> ")),
        None => format!("Build stages: {}", stage_summary.join(" -> ")),
    }
}

pub(super) fn format_prepare_image_message(target_label: Option<&str>) -> String {
    match target_label {
        Some(label) => format!("Preparing image for {}", label),
        None => "Preparing image".to_string(),
    }
}

pub(super) fn format_deploy_main_message(main: &str, target_label: &str) -> String {
    format!("Deploy main: {} (image platform: {})", main, target_label)
}

pub(super) fn format_parallel_deploy_step(server_count: usize) -> String {
    format!("Deploying to {} server(s) in parallel", server_count)
}

pub(super) fn format_server_deploy_target(name: &str, entry: &ServerEntry) -> String {
    if entry.native.is_some() {
        format!("{name} (HTTPS {}:{})", entry.host, entry.https_port)
    } else {
        format!("{name} (tako@{}:{})", entry.host, entry.port)
    }
}

pub(super) fn format_server_deploy_success(name: &str, entry: &ServerEntry) -> String {
    format_server_deploy_target(name, entry)
}

pub(super) fn format_server_deploy_failure(name: &str, entry: &ServerEntry, error: &str) -> String {
    format!("{}: {}", format_server_deploy_target(name, entry), error)
}

pub(super) fn format_deploy_step_failure(step: &str, error: &str) -> String {
    format!("{step} failed: {error}")
}

pub(super) fn format_environment_not_found_error(env: &str, available: &[String]) -> String {
    let available_text = if available.is_empty() {
        "(none)".to_string()
    } else {
        available.join(", ")
    };
    format!(
        "Environment '{}' not found. Available: {}",
        env, available_text
    )
}

pub(super) fn format_server_not_found_error(server_name: &str) -> String {
    format!(
        "Server '{}' not found in enrolled network membership. Run 'tako network server add --name {}'.",
        server_name, server_name
    )
}

pub(super) fn format_partial_failure_error(failed_servers: usize) -> String {
    format!("{} server(s) failed", failed_servers)
}

pub(super) fn format_servers_summary(server_names: &[String]) -> String {
    format!("Servers: {}", server_names.join(", "))
}

pub(super) fn format_server_targets_summary(
    server_targets: &[(String, String)],
    shared_image: bool,
) -> Option<String> {
    if shared_image {
        return None;
    }
    let mut labels = server_targets
        .iter()
        .map(|(_, target)| target.clone())
        .collect::<Vec<_>>();
    labels.sort();
    labels.dedup();
    Some(format!("Server targets: {}", labels.join(", ")))
}

pub(super) fn should_use_per_server_spinners(server_count: usize, interactive: bool) -> bool {
    interactive && server_count == 1
}

/// Alias for the shared size formatter.
pub(super) fn format_size(bytes: u64) -> String {
    output::format_size(bytes)
}

#[cfg(test)]
pub(super) fn format_prepare_deploy_section(env: &str) -> String {
    format!("Preparing deployment for {}", output::strong(env))
}

#[cfg(test)]
pub(super) fn format_deploy_overview_lines(
    app_name: &str,
    _env: &str,
    target_count: usize,
    primary_target_and_server: Option<(&str, &ServerEntry)>,
) -> Vec<String> {
    let mut lines = vec![format!("App       : {app_name}")];
    match primary_target_and_server {
        Some((target_name, server)) => {
            lines.push(format!("Target    : {target_name}"));
            lines.push(format!("Host      : tako@{}:{}", server.host, server.port));
        }
        None => {
            let label = if target_count == 1 {
                "1 server".to_string()
            } else {
                format!("{target_count} servers")
            };
            lines.push(format!("Target    : {label}"));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
