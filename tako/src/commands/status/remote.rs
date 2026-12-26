use super::time::format_duration_human;
use super::{GlobalProjectStatusResult, GlobalServerStatusResult, ServerStatusResult};
use crate::management_http::{self, ManagementClient};
use crate::output;
use tako_core::{Command, ListReleasesResponse, ProjectStatus, ReleaseInfo, Response, UpgradeMode};
use time::OffsetDateTime;

#[cfg(test)]
use crate::config::TakoToml;

pub(super) async fn query_global_server_status(
    target: &crate::management_http::NativeTarget,
) -> GlobalServerStatusResult {
    let _t = output::timed("Query status");
    let mut client = match ManagementClient::for_target(target).await {
        Ok(client) => client,
        Err(error) => return status_error(format!("Remote management auth failed: {error}")),
    };
    let hello = match client
        .send(&Command::Hello {
            protocol_version: tako_core::PROTOCOL_VERSION,
        })
        .await
    {
        Ok(response) => {
            match management_http::parse_ok_data::<tako_core::HelloResponse>(response, "hello") {
                Ok(hello) => hello,
                Err(error) => return status_error(format!("Remote management failed: {error}")),
            }
        }
        Err(error) => return status_error(format!("Remote management failed: {error}")),
    };
    let info = match client.send(&Command::ServerInfo).await {
        Ok(response) => {
            match management_http::parse_ok_data::<tako_core::ServerRuntimeInfo>(
                response,
                "server_info",
            ) {
                Ok(info) => info,
                Err(error) => {
                    return status_error(format!("Remote management failed: {error}"));
                }
            }
        }
        Err(error) => {
            return status_error(format!("Remote management failed: {error}"));
        }
    };

    let service_status = match info.mode {
        UpgradeMode::Normal => "active".to_string(),
        UpgradeMode::Upgrading => "upgrading".to_string(),
    };
    let server_version = Some(normalize_server_version(hello.server_version));
    let process_uptime = info
        .process_started_at_unix_secs
        .and_then(process_uptime_since);
    let server_uptime = info
        .host
        .as_ref()
        .and_then(|host| host.uptime_secs)
        .map(format_duration_human);
    let scoped_apps = client.scoped_apps();
    let routes = if scoped_apps.is_some() {
        Vec::new()
    } else {
        fetch_routes(&mut client).await
    };

    let mut effective_service_status = service_status.clone();
    let mut projects = Vec::new();
    let mut error = None;

    if service_status == "active" || service_status == "unknown" {
        let listed = match scoped_apps {
            Some(projects) => Ok(projects),
            None => client
                .send(&Command::List)
                .await
                .map_err(|error| format!("Remote management query failed: {error}"))
                .and_then(parse_list_projects_response),
        };
        match listed {
            Ok(project_names) => {
                tracing::debug!("Found {} project(s)", project_names.len());
                if service_status == "unknown" {
                    effective_service_status = "active".to_string();
                }

                for remote_project_name in project_names {
                    let (display_project_name, env_from_name) =
                        parse_remote_project_name(&remote_project_name);
                    let status = query_connected_project_status(
                        &mut client,
                        &effective_service_status,
                        server_version.clone(),
                        &remote_project_name,
                    )
                    .await;
                    for mut build_status in expand_status_by_running_builds(status) {
                        let project_version = build_status
                            .project_status
                            .as_ref()
                            .map(|app| app.version.clone());

                        let env_name = if let Some(project_version) = project_version {
                            build_status.deployed_at_unix_secs = fetch_project_deployed_at(
                                &mut client,
                                &remote_project_name,
                                &project_version,
                            )
                            .await;
                            env_from_name
                                .clone()
                                .unwrap_or_else(|| "unknown".to_string())
                        } else {
                            env_from_name
                                .clone()
                                .unwrap_or_else(|| "unknown".to_string())
                        };

                        projects.push(GlobalProjectStatusResult {
                            project_name: display_project_name.clone(),
                            env_name,
                            status: build_status,
                        });
                    }
                }
            }
            Err(e) => {
                error = Some(e);
            }
        }
    }

    GlobalServerStatusResult {
        service_status: effective_service_status,
        server_version,
        server_uptime,
        process_uptime,
        resources: info.host,
        routes,
        projects,
        error,
    }
}

pub(super) fn status_error(message: String) -> GlobalServerStatusResult {
    GlobalServerStatusResult {
        service_status: "unknown".to_string(),
        server_version: None,
        server_uptime: None,
        process_uptime: None,
        resources: None,
        routes: Vec::new(),
        projects: Vec::new(),
        error: Some(message),
    }
}

fn process_uptime_since(epoch: i64) -> Option<String> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let secs = (now - epoch).max(0) as u64;
    Some(format_duration_human(secs))
}

async fn fetch_routes(client: &mut ManagementClient) -> Vec<(String, String)> {
    let Ok(response) = client.send(&Command::Routes).await else {
        return Vec::new();
    };

    match response {
        Response::Ok { data } => {
            let mut result = Vec::new();
            if let Some(routes) = data.get("routes").and_then(|v| v.as_array()) {
                for entry in routes {
                    let app = entry
                        .get("app")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let app = format_remote_project_label(app);
                    if let Some(patterns) = entry.get("routes").and_then(|v| v.as_array()) {
                        for pattern in patterns {
                            if let Some(p) = pattern.as_str() {
                                result.push((app.clone(), p.to_string()));
                            }
                        }
                    }
                }
            }
            result
        }
        Response::Error { .. } => Vec::new(),
    }
}

pub(super) fn sort_global_projects(projects: &mut [GlobalProjectStatusResult]) {
    projects.sort_by(|a, b| {
        let a_version = a
            .status
            .project_status
            .as_ref()
            .map(|s| s.version.as_str())
            .unwrap_or_default();
        let b_version = b
            .status
            .project_status
            .as_ref()
            .map(|s| s.version.as_str())
            .unwrap_or_default();
        (&a.project_name, &a.env_name, a_version).cmp(&(&b.project_name, &b.env_name, b_version))
    });
}

pub(super) fn parse_remote_project_name(project_name: &str) -> (String, Option<String>) {
    match tako_core::split_project_deployment_id(project_name) {
        Some((base_project_name, env_name)) => {
            (base_project_name.to_string(), Some(env_name.to_string()))
        }
        None => (project_name.to_string(), None),
    }
}

pub(super) fn format_remote_project_label(project_name: &str) -> String {
    let (base_project_name, env_name) = parse_remote_project_name(project_name);
    match env_name {
        Some(env_name) => format!("{base_project_name} ({env_name})"),
        None => base_project_name,
    }
}

async fn query_connected_project_status(
    client: &mut ManagementClient,
    service_status: &str,
    server_version: Option<String>,
    project_name: &str,
) -> ServerStatusResult {
    let mut project_status = None;
    let deployed_at_unix_secs = None;
    let mut error = None;

    if service_status == "active" {
        match client
            .send(&Command::Status {
                app: project_name.to_string(),
            })
            .await
        {
            Ok(Response::Ok { data }) => match serde_json::from_value::<ProjectStatus>(data) {
                Ok(status) => {
                    project_status = Some(status);
                }
                Err(e) => {
                    error = Some(format!("Failed to parse app status: {}", e));
                }
            },
            Ok(Response::Error { message, .. }) => {
                if !message.contains("not found") {
                    error = Some(message);
                }
            }
            Err(e) => {
                error = Some(format!("Remote management query failed: {}", e));
            }
        }
    }

    ServerStatusResult {
        service_status: service_status.to_string(),
        server_version,
        project_status,
        deployed_at_unix_secs,
        error,
    }
}

async fn fetch_project_deployed_at(
    client: &mut ManagementClient,
    project_name: &str,
    version: &str,
) -> Option<i64> {
    let response = client
        .send(&Command::ListReleases {
            app: project_name.to_string(),
        })
        .await
        .ok()?;
    let releases = parse_list_releases_response(response).ok()?;
    releases
        .into_iter()
        .find(|release| release.version == version)
        .and_then(|release| release.deployed_at_unix_secs)
}

pub(super) fn expand_status_by_running_builds(
    status: ServerStatusResult,
) -> Vec<ServerStatusResult> {
    let Some(project_status) = status.project_status.as_ref() else {
        return vec![status];
    };

    if project_status.kind == tako_core::ProjectKind::Compose || project_status.builds.is_empty() {
        return vec![status];
    }

    let mut per_build = Vec::new();
    for build in &project_status.builds {
        if build.instances.is_empty() {
            continue;
        }

        per_build.push(ServerStatusResult {
            service_status: status.service_status.clone(),
            server_version: status.server_version.clone(),
            project_status: Some(ProjectStatus {
                service_urls: Default::default(),
                kind: project_status.kind,
                managed_services: project_status.managed_services.clone(),
                replica_overrides: project_status.replica_overrides.clone(),
                services: project_status.services.clone(),
                services_error: project_status.services_error.clone(),
                name: project_status.name.clone(),
                version: build.version.clone(),
                instances: build.instances.clone(),
                builds: Vec::new(),
                state: build.state,
                last_error: project_status.last_error.clone(),
                // Recovery is about the instances of the current release.
                recovery: project_status
                    .recovery
                    .clone()
                    .filter(|_| build.version == project_status.version),
            }),
            deployed_at_unix_secs: status.deployed_at_unix_secs,
            error: status.error.clone(),
        });
    }

    if per_build.is_empty() {
        vec![status]
    } else {
        per_build
    }
}

pub(in crate::commands) fn parse_list_projects_response(
    response: Response,
) -> Result<Vec<String>, String> {
    match response {
        Response::Ok { data } => {
            let mut names = data
                .get("apps")
                .and_then(|value| value.as_array())
                .map(|projects| {
                    projects
                        .iter()
                        .filter_map(|app| {
                            app.get("name")
                                .and_then(|name| name.as_str())
                                .map(|name| name.to_string())
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            names.sort();
            names.dedup();
            Ok(names)
        }
        Response::Error { message, .. } => Err(format!("tako-server error (list): {}", message)),
    }
}

fn parse_list_releases_response(response: Response) -> Result<Vec<ReleaseInfo>, String> {
    match response {
        Response::Ok { data } => {
            let parsed: ListReleasesResponse = serde_json::from_value(data)
                .map_err(|e| format!("invalid list_releases response: {}", e))?;
            Ok(parsed.releases)
        }
        Response::Error { message, .. } => {
            Err(format!("tako-server error (list_releases): {message}"))
        }
    }
}

#[cfg(test)]
pub(super) fn parse_server_env_from_tako_toml(content: &str, server_name: &str) -> Option<String> {
    let config = TakoToml::parse(content).ok()?;

    let mut matching_envs = Vec::new();
    let mut configured_envs = Vec::new();
    for (env_name, env_config) in &config.envs {
        if env_name == "development" {
            continue;
        }

        if env_config.servers.iter().any(|name| name == server_name) {
            matching_envs.push(env_name.clone());
        }
        if !env_config.servers.is_empty() {
            configured_envs.push(env_name.clone());
        }
    }
    matching_envs.sort();
    matching_envs.dedup();
    if matching_envs.len() == 1 {
        return matching_envs.into_iter().next();
    }

    configured_envs.sort();
    configured_envs.dedup();
    if configured_envs.len() == 1 {
        configured_envs.into_iter().next()
    } else {
        None
    }
}

pub(super) fn normalize_server_version(raw: String) -> String {
    raw.trim()
        .strip_prefix("tako-server ")
        .unwrap_or(raw.trim())
        .to_string()
}

pub(super) fn display_server_version(version: &str) -> String {
    if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{}", version)
    }
}
