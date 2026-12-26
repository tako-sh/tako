mod remote;
mod render;
mod time;

use crate::commands::server;
use crate::config::ServerInventory;
use crate::context::{Ctx, Ui};
use crate::output;
use crate::task_events::TaskDisplay;
use crate::ui::{TaskIcon, TaskItemState, TaskState, TreeNode};
use serde::Serialize;
use std::collections::HashMap;
use tako_core::ProjectStatus;
use tako_ui::{Outcome, TaskUpdate};
use tracing::Instrument;

pub(super) use remote::parse_list_projects_response;
use remote::{query_global_server_status, status_error};
use render::render_global_status;

#[cfg(test)]
use remote::{
    display_server_version, expand_status_by_running_builds, format_remote_project_label,
    normalize_server_version, parse_remote_project_name, parse_server_env_from_tako_toml,
    sort_global_projects,
};
#[cfg(test)]
use render::{project_state_summary, service_status_display};
#[cfg(test)]
use tako_core::{InstanceState, ProjectState, Response};
#[cfg(test)]
use time::{
    format_deployed_at, format_duration_human, format_unix_timestamp_local,
    format_unix_timestamp_with_offset, parse_uptime_since,
};

/// Server status result from querying a remote server
#[derive(Debug, Clone, Serialize)]
struct ServerStatusResult {
    service_status: String,
    server_version: Option<String>,
    #[serde(rename = "app_status")]
    project_status: Option<ProjectStatus>,
    deployed_at_unix_secs: Option<i64>,
    error: Option<String>,
}

/// Global project status discovered on a specific server.
#[derive(Debug, Clone, Serialize)]
struct GlobalProjectStatusResult {
    #[serde(rename = "app_name")]
    project_name: String,
    env_name: String,
    status: ServerStatusResult,
}

/// Global server status result with all projects discovered on a server.
#[derive(Debug, Serialize)]
struct GlobalServerStatusResult {
    service_status: String,
    server_version: Option<String>,
    server_uptime: Option<String>,
    process_uptime: Option<String>,
    resources: Option<tako_core::HostStats>,
    routes: Vec<(String, String)>,
    #[serde(rename = "apps")]
    projects: Vec<GlobalProjectStatusResult>,
    error: Option<String>,
}

#[cfg(test)]
static LOCAL_OFFSET: std::sync::OnceLock<::time::UtcOffset> = std::sync::OnceLock::new();

pub async fn run(ctx: &Ctx) -> Result<(), Box<dyn std::error::Error>> {
    let json = ctx.is_json();
    let config = ctx.config();
    let networks = choose_networks(ctx.ui)?;
    let mut servers = super::helpers::load_management_servers(ctx.ui, networks.clone()).await?;
    // A server added here joins the network status shows, if it picked one.
    let picked = match networks.as_deref() {
        Some([only]) => Some(only.id.clone()),
        _ => None,
    };

    if !json
        && servers.is_empty()
        && server::prompt_to_add_server(
            ctx.ui,
            "No servers configured yet. Add one now to see deployment status.",
            picked.as_deref(),
        )
        .await?
        .is_some()
    {
        servers = crate::commands::helpers::load_management_servers(ctx.ui, networks).await?;
    }

    let project = load_project(ctx.ui, config, &servers);
    run_global_status(ctx, &servers, project.as_ref()).await
}

/// The networks to show. With several and no `--network`, an interactive
/// terminal asks, offering every network; otherwise status shows them all.
fn choose_networks(
    ui: Ui,
) -> Result<Option<Vec<crate::config::LocalNetwork>>, Box<dyn std::error::Error>> {
    if !ui.mode.interactive || crate::network::network_flag().is_some() {
        return Ok(None);
    }
    let networks = crate::config::LocalNetworks::load()?;
    if networks.networks.len() < 2 {
        return Ok(None);
    }
    let mut options = vec![("All networks".to_string(), None)];
    let mut listed: Vec<_> = networks.networks.values().cloned().collect();
    listed.sort_by(|a, b| a.alias.cmp(&b.alias));
    options.extend(
        listed
            .into_iter()
            .map(|local| (crate::network::network_label(&local), Some(vec![local]))),
    );
    Ok(output::select(
        "Network",
        Some("This machine has several networks. Pass --network to skip this question."),
        options,
    )?)
}

/// The resources of the project in or named by `config`, when there is one.
/// Status still renders servers when they can't be read.
fn load_project(
    ui: Ui,
    config: Option<&std::path::Path>,
    servers: &ServerInventory,
) -> Option<super::project_resources::ProjectResources> {
    let context = match super::project_context::resolve_optional(config) {
        Ok(Some(context)) => context,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!("No project for status: {error}");
            return None;
        }
    };
    let _t = output::timed("Read project resources");
    match tokio::task::block_in_place(|| super::project_resources::load(ui, &context, servers)) {
        Ok(project) => Some(project),
        Err(error) => {
            output::warning(&format!("Could not read the project's resources: {error}"));
            tracing::warn!("Could not read the project's resources: {error}");
            None
        }
    }
}

async fn run_global_status(
    ctx: &Ctx,
    servers: &ServerInventory,
    project: Option<&super::project_resources::ProjectResources>,
) -> Result<(), Box<dyn std::error::Error>> {
    let json = ctx.is_json();
    if servers.is_empty() {
        if json {
            return render_global_status_json(ctx, servers, &[], &HashMap::new(), project);
        }
        output::warning("No servers configured.");
        tracing::warn!("No servers configured.");
        output::hint(&format!(
            "Run {} to add one.",
            output::strong("tako network server add")
        ));
        if let Some(project) = project {
            render::render_project(ctx.ui, project)?;
        }
        return Ok(());
    }

    let server_names = sorted_server_names(servers);

    let mut results = collect_global_status_results(ctx, servers, &server_names).await?;
    if json {
        render_global_status_json(ctx, servers, &server_names, &results, project)?;
    } else {
        render_global_status(ctx.ui, servers, &server_names, &mut results, project)?;
        if let Some(project) = project {
            render::render_project(ctx.ui, project)?;
        }
    }

    Ok(())
}

fn render_global_status_json(
    ctx: &Ctx,
    servers: &ServerInventory,
    server_names: &[String],
    server_results: &HashMap<String, GlobalServerStatusResult>,
    project: Option<&super::project_resources::ProjectResources>,
) -> Result<(), Box<dyn std::error::Error>> {
    let servers = server_names
        .iter()
        .filter_map(|name| {
            let result = server_results.get(name)?;
            Some(server_status_json(servers, name, result, project))
        })
        .collect::<Vec<_>>();

    ctx.ui.json_result(serde_json::json!({
        "ok": true,
        "command": "status",
        "servers": servers,
        "project": project.map(json_project),
    }))
}

fn server_status_json(
    servers: &ServerInventory,
    name: &str,
    result: &GlobalServerStatusResult,
    project: Option<&super::project_resources::ProjectResources>,
) -> serde_json::Value {
    let entry = servers.get(name);
    serde_json::json!({
        "name": name,
        "host": entry.map(|entry| entry.host.as_str()),
        "port": entry.map(|entry| entry.port),
        "description": entry.and_then(|entry| entry.description.as_deref()),
        "service_status": &result.service_status,
        "server_version": &result.server_version,
        "server_uptime": &result.server_uptime,
        "process_uptime": &result.process_uptime,
        "resources": &result.resources,
        "routes": result.routes.iter().map(|(app, pattern)| {
            serde_json::json!({
                "app": app,
                "pattern": pattern,
            })
        }).collect::<Vec<_>>(),
        "apps": &result.projects,
        "databases": server_databases(servers, name, project)
            .into_iter()
            .map(|(name, bound_by)| serde_json::json!({
                "name": name,
                "bound_by": bound_by,
            }))
            .collect::<Vec<_>>(),
        "error": &result.error,
    })
}

/// The project's databases homed on server `name`, with their binders.
pub(super) fn server_databases(
    servers: &ServerInventory,
    name: &str,
    project: Option<&super::project_resources::ProjectResources>,
) -> Vec<(String, Vec<String>)> {
    let Some(project) = project else {
        return Vec::new();
    };
    servers
        .get(name)
        .and_then(|entry| entry.native.as_ref())
        .map(|target| project.databases_on(&target.server_id.to_string()))
        .unwrap_or_default()
}

fn json_project(project: &super::project_resources::ProjectResources) -> serde_json::Value {
    serde_json::json!({
        "app": project.name,
        "environments": project.envs,
    })
}

fn sorted_server_names(servers: &ServerInventory) -> Vec<String> {
    let mut server_names: Vec<String> = servers.names().into_iter().map(str::to_string).collect();
    server_names.sort();
    server_names
}

async fn collect_global_status_results(
    ctx: &Ctx,
    servers: &ServerInventory,
    server_names: &[String],
) -> Result<HashMap<String, GlobalServerStatusResult>, Box<dyn std::error::Error>> {
    let mut join_set = tokio::task::JoinSet::new();
    // A panicking task still has an ID. Keep it associated with its server
    // so a failure cannot mark a different in-flight query as failed.
    let mut indices = HashMap::new();
    for (index, name) in server_names.iter().enumerate() {
        let entry = servers
            .get(name)
            .ok_or_else(|| format!("Server '{name}' not found."))?;
        let target = entry.native_target();
        let handle = join_set.spawn(
            async move {
                match target {
                    Ok(target) => query_global_server_status(&target).await,
                    Err(error) => status_error(error.to_string()),
                }
            }
            .instrument(output::scope(name)),
        );
        indices.insert(handle.id(), index);
    }

    let mut progress = ctx.uses_task_tree().then(|| {
        let mut root = status_task_tree(server_names);
        let display = ctx.ui.tasks(|| vec![TreeNode::Task(root.clone())]);
        start_status_tasks(&mut root, &display);
        (root, display)
    });
    let mut results = HashMap::new();

    while let Some(join_result) = join_set.join_next_with_id().await {
        let (id, status) = match join_result {
            Ok(pair) => pair,
            Err(err) => (
                err.id(),
                status_error(format!("Status task panicked: {err}")),
            ),
        };
        let index = indices[&id];
        if let Some((root, display)) = &mut progress {
            finish_status_task(
                root,
                display,
                index,
                status.error.is_some(),
                join_set.is_empty(),
            );
        }
        results.insert(server_names[index].clone(), status);
    }

    if let Some((_, display)) = progress {
        display.finalize();
        if display.is_live() {
            ctx.ui.blank_line();
        }
    }

    Ok(results)
}

fn status_task_tree(server_names: &[String]) -> TaskItemState {
    TaskItemState::pending("status", "Retrieving status").with_children(
        server_names
            .iter()
            .map(|name| {
                TaskItemState::pending(format!("status:{name}"), name).with_icon(TaskIcon::Box)
            })
            .collect(),
    )
}

fn start_status_tasks(root: &mut TaskItemState, display: &TaskDisplay) {
    display.send(root, None, TaskUpdate::Start);
    for task in &mut root.children {
        display.send(task, Some(&root.label), TaskUpdate::Start);
    }
    display.redraw(|| vec![TreeNode::Task(root.clone())]);
}

fn finish_status_task(
    root: &mut TaskItemState,
    display: &TaskDisplay,
    index: usize,
    failed: bool,
    last: bool,
) {
    let outcome = if failed {
        Outcome::Failed
    } else {
        Outcome::Succeeded
    };
    display.send(
        &mut root.children[index],
        Some(&root.label),
        TaskUpdate::finish(outcome, None),
    );
    if last {
        let group = if root
            .children
            .iter()
            .all(|child| matches!(child.state, TaskState::Succeeded { .. }))
        {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        };
        display.send(root, None, TaskUpdate::finish(group, None));
    }
    display.redraw(|| vec![TreeNode::Task(root.clone())]);
}

#[cfg(test)]
fn local_offset() -> ::time::UtcOffset {
    *LOCAL_OFFSET
        .get_or_init(|| ::time::UtcOffset::current_local_offset().unwrap_or(::time::UtcOffset::UTC))
}

#[cfg(test)]
fn format_unix_timestamp_with_date_command(unix_secs: i64) -> Option<String> {
    use std::process::Command;
    let unix = unix_secs.to_string();

    let mut bsd = Command::new("date");
    bsd.args(["-r", &unix, "+%c"]);
    if let Some(value) = run_local_date_command(bsd) {
        return Some(value);
    }

    let mut gnu = Command::new("date");
    gnu.args(["-d", &format!("@{}", unix_secs), "+%c"]);
    run_local_date_command(gnu)
}

#[cfg(test)]
fn run_local_date_command(mut cmd: std::process::Command) -> Option<String> {
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::shell_single_quote;
    use ::time::UtcOffset;
    use tako_core::{BuildStatus, InstanceStatus};

    #[test]
    fn sort_global_projects_orders_by_app_then_env() {
        let status = ServerStatusResult {
            service_status: "active".to_string(),
            server_version: None,
            project_status: None,
            deployed_at_unix_secs: None,
            error: None,
        };
        let mut projects = vec![
            GlobalProjectStatusResult {
                project_name: "web".to_string(),
                env_name: "staging".to_string(),
                status: status.clone(),
            },
            GlobalProjectStatusResult {
                project_name: "api".to_string(),
                env_name: "production".to_string(),
                status: status.clone(),
            },
            GlobalProjectStatusResult {
                project_name: "web".to_string(),
                env_name: "production".to_string(),
                status,
            },
        ];

        sort_global_projects(&mut projects);

        let ordered: Vec<(String, String)> = projects
            .into_iter()
            .map(|entry| (entry.project_name, entry.env_name))
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("api".to_string(), "production".to_string()),
                ("web".to_string(), "production".to_string()),
                ("web".to_string(), "staging".to_string()),
            ]
        );
    }

    #[test]
    fn expand_status_by_running_builds_returns_one_entry_per_build() {
        let status = ServerStatusResult {
            service_status: "active".to_string(),
            server_version: Some("0.1.0".to_string()),
            project_status: Some(ProjectStatus {
                service_urls: Default::default(),
                kind: Default::default(),
                managed_services: Vec::new(),
                replica_overrides: Default::default(),
                services: Vec::new(),
                services_error: None,
                name: "demo".to_string(),
                version: "v2".to_string(),
                instances: vec![],
                builds: vec![
                    BuildStatus {
                        version: "v1".to_string(),
                        state: ProjectState::Running,
                        instances: vec![InstanceStatus {
                            id: "abc1".to_string(),
                            state: InstanceState::Healthy,
                            pid: Some(111),
                            uptime_secs: 10,
                            requests_total: 0,
                        }],
                    },
                    BuildStatus {
                        version: "v2".to_string(),
                        state: ProjectState::Running,
                        instances: vec![InstanceStatus {
                            id: "abc2".to_string(),
                            state: InstanceState::Healthy,
                            pid: Some(222),
                            uptime_secs: 12,
                            requests_total: 0,
                        }],
                    },
                ],
                state: ProjectState::Deploying,
                last_error: None,
                recovery: None,
            }),
            deployed_at_unix_secs: None,
            error: None,
        };

        let mut status = status;
        status.project_status.as_mut().unwrap().recovery = Some(tako_core::RecoveryStatus {
            restart_count: 2,
            last_exit: None,
            next_restart_at_unix_secs: None,
        });
        let expanded = expand_status_by_running_builds(status);
        let versions: Vec<&str> = expanded
            .iter()
            .filter_map(|entry| {
                entry
                    .project_status
                    .as_ref()
                    .map(|app| app.version.as_str())
            })
            .collect();
        assert_eq!(expanded.len(), 2);
        assert!(versions.contains(&"v1"));
        assert!(versions.contains(&"v2"));
        // Restarts belong to the current release, not the one being replaced.
        for entry in &expanded {
            let app = entry.project_status.as_ref().unwrap();
            assert_eq!(
                app.recovery.is_some(),
                app.version == "v2",
                "{}",
                app.version
            );
        }
    }

    #[test]
    fn normalize_server_version_strips_binary_prefix() {
        assert_eq!(
            normalize_server_version("tako-server 0.1.0".to_string()),
            "0.1.0"
        );
        assert_eq!(normalize_server_version("0.2.0".to_string()), "0.2.0");
    }

    #[test]
    fn format_unix_timestamp_with_offset_formats_in_requested_timezone() {
        let utc = format_unix_timestamp_with_offset(0, UtcOffset::UTC).unwrap();
        assert_eq!(utc, "1970-01-01 00:00:00");

        let plus_two = UtcOffset::from_hms(2, 0, 0).unwrap();
        let plus_two_formatted = format_unix_timestamp_with_offset(0, plus_two).unwrap();
        assert_eq!(plus_two_formatted, "1970-01-01 02:00:00");
    }

    #[test]
    fn format_unix_timestamp_local_uses_locale_or_fallback() {
        let rendered = format_unix_timestamp_local(0).expect("formatted timestamp");
        assert!(!rendered.is_empty());
    }

    #[test]
    fn display_server_version_prefixes_v_when_missing() {
        assert_eq!(display_server_version("0.1.0"), "v0.1.0");
        assert_eq!(display_server_version("v0.2.0"), "v0.2.0");
    }

    #[test]
    fn shell_single_quote_escapes_single_quotes() {
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn failed_status_query_finishes_group_as_failed_after_other_servers() {
        use crate::task_events::test_support::RecordingReporter;
        use std::sync::Arc;
        let recorder = Arc::new(RecordingReporter::default());
        let display = TaskDisplay::reporting(recorder.clone());
        let mut root = status_task_tree(&["prod-a".into(), "prod-b".into()]);
        start_status_tasks(&mut root, &display);
        assert_eq!(recorder.take().len(), 3);
        finish_status_task(&mut root, &display, 1, true, false);
        assert_eq!(recorder.take(), vec![root.children[1].clone()]);
        finish_status_task(&mut root, &display, 0, false, true);
        assert!(matches!(root.state, TaskState::Failed { .. }));
        assert_eq!(recorder.take(), vec![root.children[0].clone(), root]);
    }

    #[test]
    fn status_task_tree_uses_group_with_boxed_server_rows() {
        let mut root = status_task_tree(&["prod-a".into(), "prod-b".into()]);
        start_status_tasks(&mut root, &TaskDisplay::Silent);
        finish_status_task(&mut root, &TaskDisplay::Silent, 0, false, false);
        let lines = crate::ui::render_plain_lines(&[TreeNode::Task(root)]);

        assert_eq!(lines[0], "Retrieving status…");
        assert!(lines[1].starts_with("  ■ prod-a"));
        assert!(lines[2].starts_with("  ◧ prod-b…"));
    }

    #[test]
    fn parse_list_projects_response_extracts_unique_sorted_names() {
        let response = Response::Ok {
            data: serde_json::json!({
                "apps": [
                    { "name": "web" },
                    { "name": "api" },
                    { "name": "api" }
                ]
            }),
        };

        let names = parse_list_projects_response(response).unwrap();
        assert_eq!(names, vec!["api".to_string(), "web".to_string()]);
    }

    #[test]
    fn parse_remote_project_name_extracts_env_from_deployment_id() {
        assert_eq!(
            parse_remote_project_name("web/staging"),
            ("web".to_string(), Some("staging".to_string()))
        );
        assert_eq!(format_remote_project_label("web/staging"), "web (staging)");
    }

    #[test]
    fn parse_server_env_from_tako_toml_prefers_matching_server_name() {
        let content = r#"
[envs.production]
route = "app.example.com"
servers = ["eu"]

[envs.staging]
route = "staging.example.com"
servers = ["us"]
"#;
        let env = parse_server_env_from_tako_toml(content, "us");
        assert_eq!(env.as_deref(), Some("staging"));
    }

    #[test]
    fn parse_server_env_from_tako_toml_falls_back_to_single_mapping() {
        let content = r#"
[envs.production]
route = "app.example.com"
servers = ["only"]
"#;
        let env = parse_server_env_from_tako_toml(content, "missing");
        assert_eq!(env.as_deref(), Some("production"));
    }

    #[test]
    fn parse_server_env_from_tako_toml_returns_none_for_ambiguous_mappings() {
        let content = r#"
[envs.production]
route = "app.example.com"
servers = ["first"]

[envs.staging]
route = "staging.example.com"
servers = ["second"]
"#;
        assert!(parse_server_env_from_tako_toml(content, "missing").is_none());
    }

    #[tokio::test]
    async fn collect_global_status_task_maps_join_error_to_unknown_status() {
        let handle: tokio::task::JoinHandle<GlobalServerStatusResult> = tokio::spawn(async move {
            panic!("boom");
        });

        let result = match handle.await {
            Ok(status) => status,
            Err(err) => GlobalServerStatusResult {
                service_status: "unknown".to_string(),
                server_version: None,
                server_uptime: None,
                process_uptime: None,
                resources: None,
                routes: Vec::new(),
                projects: Vec::new(),
                error: Some(format!("Status task failed: {}", err)),
            },
        };

        assert_eq!(result.service_status, "unknown");
        assert!(result.server_version.is_none());
        assert!(result.projects.is_empty());
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Status task failed")
        );
    }

    #[test]
    fn server_status_json_keeps_the_address_beside_the_resources() {
        let mut servers = ServerInventory::default();
        servers
            .add(
                "prod-a".to_string(),
                crate::config::ServerEntry {
                    host: "203.0.113.7".to_string(),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut result = GlobalServerStatusResult {
            service_status: "active".to_string(),
            server_version: None,
            server_uptime: Some("1d 0h".to_string()),
            process_uptime: None,
            resources: Some(tako_core::HostStats {
                uptime_secs: Some(86_400),
                ..Default::default()
            }),
            routes: Vec::new(),
            projects: Vec::new(),
            error: None,
        };

        let json = server_status_json(&servers, "prod-a", &result, None);
        assert_eq!(json["host"], "203.0.113.7");
        assert_eq!(json["resources"]["uptime_secs"], 86_400);

        result.resources = None;
        let json = server_status_json(&servers, "prod-a", &result, None);
        assert_eq!(json["host"], "203.0.113.7");
        assert!(json["resources"].is_null());
    }

    #[test]
    fn format_duration_human_formats_days_hours_minutes() {
        assert_eq!(format_duration_human(0), "0m");
        assert_eq!(format_duration_human(59), "0m");
        assert_eq!(format_duration_human(60), "1m");
        assert_eq!(format_duration_human(3600), "1h 0m");
        assert_eq!(format_duration_human(3660), "1h 1m");
        assert_eq!(format_duration_human(86400), "1d 0h");
        assert_eq!(format_duration_human(90000), "1d 1h");
        assert_eq!(format_duration_human(7 * 86400 + 11 * 3600), "7d 11h");
    }

    #[test]
    fn parse_uptime_since_parses_standard_format() {
        let dt = parse_uptime_since("2026-02-27 14:30:00").unwrap();
        assert_eq!(dt.year(), 2026);
        assert_eq!(dt.month() as u8, 2);
        assert_eq!(dt.day(), 27);
        assert_eq!(dt.hour(), 14);
        assert_eq!(dt.minute(), 30);
    }

    #[test]
    fn parse_uptime_since_returns_none_for_garbage() {
        assert!(parse_uptime_since("not a date").is_none());
        assert!(parse_uptime_since("").is_none());
    }

    #[test]
    fn service_status_display_maps_states_correctly() {
        let (label, _) = service_status_display("active");
        assert_eq!(label, "active");

        let (label, _) = service_status_display("inactive");
        assert_eq!(label, "offline");

        let (label, _) = service_status_display("unknown");
        assert_eq!(label, "offline");

        let (label, _) = service_status_display("upgrading");
        assert_eq!(label, "upgrading");
    }

    #[test]
    fn project_state_summary_shows_healthy_count() {
        let status = ServerStatusResult {
            service_status: "active".to_string(),
            server_version: Some("0.1.0".to_string()),
            project_status: Some(ProjectStatus {
                service_urls: Default::default(),
                kind: Default::default(),
                managed_services: Vec::new(),
                replica_overrides: Default::default(),
                services: Vec::new(),
                services_error: None,
                name: "demo".to_string(),
                version: "v123".to_string(),
                instances: vec![
                    InstanceStatus {
                        id: "abc1".to_string(),
                        state: InstanceState::Healthy,
                        pid: Some(111),
                        uptime_secs: 10,
                        requests_total: 0,
                    },
                    InstanceStatus {
                        id: "abc2".to_string(),
                        state: InstanceState::Healthy,
                        pid: Some(112),
                        uptime_secs: 10,
                        requests_total: 0,
                    },
                    InstanceStatus {
                        id: "abc3".to_string(),
                        state: InstanceState::Starting,
                        pid: Some(113),
                        uptime_secs: 1,
                        requests_total: 0,
                    },
                ],
                builds: vec![],
                state: ProjectState::Running,
                last_error: None,
                recovery: None,
            }),
            deployed_at_unix_secs: None,
            error: None,
        };

        let (summary, _) = project_state_summary(Some(&status));
        assert_eq!(summary, "healthy 2/3");
    }

    #[test]
    fn project_state_summary_shows_deploying() {
        let status = ServerStatusResult {
            service_status: "active".to_string(),
            server_version: Some("0.1.0".to_string()),
            project_status: Some(ProjectStatus {
                service_urls: Default::default(),
                kind: Default::default(),
                managed_services: Vec::new(),
                replica_overrides: Default::default(),
                services: Vec::new(),
                services_error: None,
                name: "demo".to_string(),
                version: "v123".to_string(),
                instances: vec![],
                builds: vec![],
                state: ProjectState::Deploying,
                last_error: None,
                recovery: None,
            }),
            deployed_at_unix_secs: None,
            error: None,
        };

        let (summary, _) = project_state_summary(Some(&status));
        assert_eq!(summary, "deploying");
    }

    #[test]
    fn format_deployed_at_formats_epoch_in_local_time() {
        let ts = 1772798400;
        let formatted = format_deployed_at(ts).unwrap();
        assert!(formatted.starts_with("Mar 6, 2026"));
    }
}
