use std::collections::BTreeMap;
use std::process::Command as ProcessCommand;
use std::sync::OnceLock;

use clap::Subcommand;
use futures_util::future::join_all;
use time::{OffsetDateTime, UtcOffset};

use crate::app::require_app_name_from_config_path;
use crate::commands::project_context;
use crate::config::{ServerEntry, ServerInventory, TakoToml};
use crate::context::{Ctx, Ui};
use crate::management_http::{ManagementClient, ManagementError};
use crate::output;
use tako_core::{
    Command, ListReleasesResponse, ReleaseInfo, ReleaseReplica, Response, RollbackPhase,
};
use tracing::Instrument;

static LOCAL_OFFSET: OnceLock<UtcOffset> = OnceLock::new();

#[derive(Subcommand)]
pub enum ReleaseCommands {
    /// List previously deployed releases/builds for the current app
    #[command(visible_alias = "ls")]
    List {
        /// Environment to query (defaults to production)
        #[arg(long)]
        env: Option<String>,
        /// Query servers assigned to this environment in Tako Console
        #[arg(long)]
        platform: bool,
    },

    /// Roll back the current app/environment to a previous release/build id
    Rollback {
        /// Target release/build id
        release: String,

        /// Environment to roll back (defaults to production)
        #[arg(long)]
        env: Option<String>,

        /// Skip confirmation prompt
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Roll back on servers assigned to this environment in Tako Console
        #[arg(long)]
        platform: bool,
    },
}

pub fn run(ctx: &Ctx, cmd: ReleaseCommands) -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run_async(ctx, cmd))
}

async fn run_async(ctx: &Ctx, cmd: ReleaseCommands) -> Result<(), Box<dyn std::error::Error>> {
    let context = project_context::resolve_existing(ctx.config())?;
    let app_name = require_app_name_from_config_path(&context.config_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    let tako_config = TakoToml::load_from_file(&context.config_path)?;

    let (requested_env, platform) = match &cmd {
        ReleaseCommands::List { env, platform }
        | ReleaseCommands::Rollback { env, platform, .. } => (env, *platform),
    };
    let env = resolve_env_name(requested_env.as_deref(), &tako_config)?;
    let network = super::env_network::resolve(
        ctx.ui,
        &context.config_path,
        &env,
        super::env_network::Purpose::Use,
    )?;
    let servers =
        super::helpers::load_management_servers(ctx.ui, Some(vec![network.clone()])).await?;
    let (server_names, artifact_versions) = if platform {
        let assignment = super::auth::platform::placement(&network, &app_name, &env, None).await?;
        (assignment.targets(&servers)?, assignment.artifact_versions)
    } else {
        (
            resolve_server_names_for_env(&tako_config, &servers, &env)?,
            vec![],
        )
    };
    match cmd {
        ReleaseCommands::List { .. } => {
            list_releases(
                ctx.ui,
                &app_name,
                &env,
                &server_names,
                &servers,
                &artifact_versions,
            )
            .await
        }
        ReleaseCommands::Rollback { release, yes, .. } => {
            rollback_release(
                ctx.ui,
                &app_name,
                &release,
                &env,
                yes,
                &server_names,
                &servers,
            )
            .await
        }
    }
}

fn resolve_env_name(requested_env: Option<&str>, tako_config: &TakoToml) -> Result<String, String> {
    let env = super::helpers::resolve_env(requested_env);
    if !tako_config.envs.contains_key(env.as_str()) {
        let mut available: Vec<String> = tako_config.envs.keys().cloned().collect();
        available.sort();
        let available = if available.is_empty() {
            "(none)".to_string()
        } else {
            available.join(", ")
        };
        return Err(format!(
            "Environment '{}' not found in tako.toml. Available: {}",
            env, available
        ));
    }
    Ok(env)
}

fn resolve_server_names_for_env(
    tako_config: &TakoToml,
    servers: &ServerInventory,
    env: &str,
) -> Result<Vec<String>, String> {
    let mut resolved = super::helpers::resolve_servers_for_env(tako_config, servers, env)?;
    resolved.sort();
    resolved.dedup();
    super::helpers::validate_server_names(&resolved, servers)?;
    Ok(resolved)
}

async fn list_releases(
    ui: Ui,
    app_name: &str,
    env: &str,
    server_names: &[String],
    servers: &ServerInventory,
    artifact_versions: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let remote_app_name = tako_core::project_deployment_id(app_name, env);
    output::section("Releases");
    output::info(&format!(
        "{} ({})",
        output::strong(app_name),
        output::strong(env)
    ));

    let deployment = remote_app_name.as_str();
    if !artifact_versions.is_empty() && !ui.mode.json {
        output::info(&format!(
            "Platform artifacts available for reuse: {}",
            artifact_versions.join(", ")
        ));
    }
    let targets = server_names.iter().map(|name| async move {
        let Some(server) = servers.get(name) else {
            return (
                name,
                Err(ManagementError::Message(format!("Unknown server '{name}'"))),
            );
        };
        let result = fetch_releases_for_server(server, deployment)
            .instrument(output::scope(name))
            .await;
        (name, result)
    });
    let responses = output::with_spinner_async_simple(
        &format!("Loading releases from {} server(s)", server_names.len()),
        join_all(targets),
    )
    .await;
    // env_network::servers returns one network. Consult other admitted peers
    // when a target is unreachable, even for a single-server environment.
    let mut reports = Reports::default();
    for (_, result) in &responses {
        if let Ok(response) = result {
            reports.observe(&response.replicas);
        }
    }
    if responses
        .iter()
        .any(|(_, r)| matches!(r, Err(ManagementError::Unavailable(_))))
    {
        let peers = servers
            .names()
            .into_iter()
            .filter(|peer| !server_names.iter().any(|target| target == peer))
            .filter_map(|peer| servers.get(peer))
            .map(|peer| fetch_releases_for_server(peer, &remote_app_name));
        for response in join_all(peers).await.into_iter().flatten() {
            reports.observe(&response.replicas);
        }
    }
    let mut merged: BTreeMap<String, ReleaseInfo> = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut live_versions = std::collections::BTreeSet::new();
    let mut active_versions = std::collections::BTreeSet::new();
    let mut any_success = false;
    for (name, result) in responses {
        let id = server_prefix(servers, name);
        let (releases, revision) = match reports.history(id.as_deref(), result) {
            Ok(history) => history,
            Err(error) => {
                output::warning(&format!(
                    "{}: failed to load releases ({error})",
                    output::strong(name)
                ));
                origins.insert(name, serde_json::json!({"source":"unavailable"}));
                continue;
            }
        };
        any_success = true;
        let current = releases
            .iter()
            .find(|r| r.current)
            .map(|r| r.version.as_str());
        if let Some(version) = current {
            active_versions.insert(version.to_owned());
        }
        if revision.is_some() {
            output::warning(&format!(
                "{} is unreachable. Last reported active release: {}.",
                output::strong(name),
                current.unwrap_or("none")
            ));
        } else if server_names.len() > 1 {
            output::info(&format!(
                "{}: {}",
                output::strong(name),
                current.unwrap_or("no active release")
            ));
        }
        // Keep the applied report separate from live data. A report may
        // still have the previous pin during a same-version redeploy.
        let report = id.as_ref().and_then(|key| reports.0.get(key));
        origins.insert(
            name,
            serde_json::json!({
                "source": if revision.is_some() { "last_reported" } else { "live" },
                "revision": report.map(|r| r.revision),
                "reported": report.and_then(|r| r.releases.iter().find(|v| v.release.current)).map(|v| serde_json::json!({
                    "version": v.release.version,
                    "manifest_sha256": v.manifest_sha256,
                    "git_commit": v.git_commit,
                    "artifact": v.artifact,
                    "secrets_digest": v.secrets_digest,
                })),
                "retained": report.map(|r| &r.releases),
                "current": current,
                "versions": releases.iter().map(|r| &r.version).collect::<Vec<_>>(),
            }),
        );
        for mut release in releases {
            if revision.is_some() {
                // A disconnected target cannot confirm a live deployment.
                if live_versions.contains(&release.version) {
                    continue;
                }
                release.current = false;
            } else if live_versions.insert(release.version.clone()) {
                // A stale report must never override live manifest metadata.
                merged.insert(release.version.clone(), release);
                continue;
            }
            let entry = merged
                .entry(release.version.clone())
                .or_insert_with(|| release.clone());
            entry.current |= release.current;
            entry.deployed_at_unix_secs =
                max_unix_secs(entry.deployed_at_unix_secs, release.deployed_at_unix_secs);
            entry.commit_message = entry.commit_message.take().or(release.commit_message);
            entry.description = entry.description.take().or(release.description);
            entry.git_dirty = merge_git_dirty(entry.git_dirty, release.git_dirty);
            entry.sdk = entry.sdk.take().or(release.sdk);
        }
    }

    if !any_success {
        return Err("Failed to query releases from all target servers".into());
    }

    let mut releases: Vec<ReleaseInfo> = merged.into_values().collect();
    releases.sort_by(|a, b| {
        b.deployed_at_unix_secs
            .cmp(&a.deployed_at_unix_secs)
            .then_with(|| b.version.cmp(&a.version))
    });
    // Preserve old rollback targets even for a temporarily disconnected server.
    // Only a live response can mark its version as current.
    let mut position = 0;
    releases.retain(|release| {
        position += 1;
        position <= tako_core::RELEASE_HISTORY_LIMIT || active_versions.contains(&release.version)
    });

    if ui.mode.json {
        return ui.json_result(serde_json::json!({
            "ok": true,
            "command": "release",
            "app": app_name,
            "environment": env,
            "releases": releases,
            "artifact_versions": artifact_versions,
            "servers": origins,
        }));
    }

    if releases.is_empty() {
        output::muted("No releases found.");
        return Ok(());
    }

    for release in releases {
        output_release_lines(&release);
        if !live_versions.contains(&release.version) {
            output::muted("  Last reported only");
        }
    }

    Ok(())
}

async fn rollback_release(
    ui: Ui,
    app_name: &str,
    release: &str,
    env: &str,
    assume_yes: bool,
    server_names: &[String],
    servers: &ServerInventory,
) -> Result<(), Box<dyn std::error::Error>> {
    let remote_app_name = tako_core::project_deployment_id(app_name, env);
    if should_confirm_production_rollback(env, assume_yes, ui.mode.interactive) {
        let confirmed = output::confirm(
            &format!(
                "Rollback {} in {} to {}?",
                output::strong(app_name),
                output::strong(env),
                output::strong(release)
            ),
            false,
        )?;
        if !confirmed {
            return Err(output::operation_cancelled_error().into());
        }
    }

    output::section("Rollback");
    output::info(&format!(
        "{} ({}) -> {}",
        output::strong(app_name),
        output::strong(env),
        output::strong(release)
    ));

    let rollback_results = output::with_spinner_async_simple(
        &format!("Rolling back on {} server(s)", server_names.len()),
        rollback_targets(server_names, &remote_app_name, release, |name, command| {
            rollback_server_release(servers, name, command).instrument(output::scope(name))
        }),
    )
    .await?;
    let mut success_count = 0usize;
    let mut errors = Vec::new();
    for (server_name, result) in rollback_results {
        match result {
            Ok(()) => {
                output::bullet(&format!("{} rolled back", output::strong(server_name)));
                success_count += 1;
            }
            Err(error) => {
                output::error(&format!(
                    "{} rollback failed: {}",
                    output::strong(server_name),
                    error
                ));
                errors.push(format!("{}: {}", server_name, error));
            }
        }
    }

    if errors.is_empty() {
        output::success("Rollback");
        output::section("Summary");
        output::info(&format!(
            "Rolled back {} to {} on {} server(s)",
            output::strong(app_name),
            output::strong(release),
            success_count
        ));
        Ok(())
    } else {
        output::error("Rollback");
        output::section("Summary");
        output::warning(&format!(
            "Rollback partially failed: {}/{} servers succeeded",
            output::strong(&success_count.to_string()),
            server_names.len()
        ));
        for error in errors {
            output::error(&error);
        }
        Err("Rollback failed on one or more servers".into())
    }
}

fn should_confirm_production_rollback(env: &str, assume_yes: bool, interactive: bool) -> bool {
    env == "production" && !assume_yes && interactive
}

// Use the same identity as Raft. Never match a report by server name or
// accept an ambiguous prefix after a membership change.
fn server_prefix(servers: &ServerInventory, name: &str) -> Option<String> {
    let id = servers.get(name)?.native.as_ref()?.server_id.to_string();
    let prefix = id.get(..16)?;
    let ambiguous = servers
        .servers
        .values()
        .filter_map(|s| s.native.as_ref())
        .any(|peer| {
            let other = peer.server_id.to_string();
            other != id && other.starts_with(prefix)
        });
    (!ambiguous).then(|| prefix.to_owned())
}

#[derive(Default)]
struct Reports(BTreeMap<String, ReleaseReplica>);

impl Reports {
    fn observe(&mut self, replicas: &[ReleaseReplica]) {
        for report in replicas {
            // Empty reports are withdrawals. They must win over older copies.
            if self
                .0
                .get(&report.server)
                .is_none_or(|old| old.revision < report.revision)
            {
                self.0.insert(report.server.clone(), report.clone());
            }
        }
    }

    fn history(
        &self,
        id: Option<&str>,
        result: Result<ListReleasesResponse, ManagementError>,
    ) -> Result<(Vec<ReleaseInfo>, Option<u64>), ManagementError> {
        match result {
            Ok(response) => Ok((response.releases, None)),
            Err(error @ ManagementError::Unavailable(_)) => {
                let Some(report) = id.and_then(|id| self.0.get(id)) else {
                    return Err(error);
                };
                let releases = report.releases.iter().map(|r| r.release.clone()).collect();
                Ok((releases, Some(report.revision)))
            }
            Err(error) => Err(error),
        }
    }
}

async fn fetch_releases_for_server(
    server: &ServerEntry,
    app_name: &str,
) -> Result<ListReleasesResponse, ManagementError> {
    let _t = output::timed(&format!("Fetch releases for {app_name}"));
    let mut client = ManagementClient::for_server(server).await?;
    let response = client
        .send(&Command::ListReleases {
            app: app_name.to_string(),
        })
        .await?;
    let parsed: ListReleasesResponse =
        crate::management_http::parse_ok_data(response, "list_releases")?;
    if parsed.app != app_name {
        return Err(ManagementError::Message(
            "release history for a different deployment".into(),
        ));
    }
    Ok(parsed)
}

// Every target must prepare its own archive and installation before any
// target switches traffic. Keep the preparation token paired with its server.
async fn rollback_targets<'a, Fut>(
    names: &'a [String],
    app: &str,
    version: &str,
    send: impl Fn(&'a str, Command) -> Fut,
) -> Result<Vec<(&'a str, Result<(), String>)>, String>
where
    Fut: Future<Output = Result<Response, String>>,
{
    if names.is_empty() {
        return Err("No servers selected for rollback".into());
    }
    if let [name] = names {
        let result = send(
            name,
            Command::Rollback {
                app: app.into(),
                version: version.into(),
            },
        )
        .await
        .and_then(parse_ok_response);
        return Ok(vec![(name, result)]);
    }

    let stage = |phase| Command::StageRollback {
        app: app.into(),
        version: version.into(),
        phase,
    };
    let responses = join_all(
        names
            .iter()
            .map(|name| send(name, stage(RollbackPhase::Prepare))),
    )
    .await;
    let mut prepared = Vec::new();
    let mut errors = Vec::new();
    for (name, response) in names.iter().zip(responses) {
        match response.and_then(parse_rollback_prepare) {
            Ok(token) => prepared.push((name.as_str(), token)),
            Err(error) => errors.push(format!("{name} failed to prepare rollback ({error})")),
        }
    }

    let cancel = !errors.is_empty();
    let results = join_all(prepared.into_iter().map(|(name, token)| {
        let phase = if cancel {
            RollbackPhase::Cancel { token }
        } else {
            RollbackPhase::Activate { token }
        };
        let response = send(name, stage(phase));
        async move { (name, response.await.and_then(parse_ok_response)) }
    }))
    .await;
    if cancel {
        for (name, result) in results {
            if let Err(error) = result {
                errors.push(format!("{name} failed to cancel rollback ({error})"));
            }
        }
        return Err(format!(
            "No servers were rolled back. {}",
            errors.join(". ")
        ));
    }
    Ok(results)
}

fn parse_rollback_prepare(response: Response) -> Result<String, String> {
    match response {
        Response::Ok { data } => match data.get("token") {
            Some(serde_json::Value::String(key)) if !key.is_empty() => Ok(key.clone()),
            _ => Err("Invalid rollback preparation response".into()),
        },
        Response::Error { message, .. } => Err(message),
    }
}

async fn rollback_server_release(
    servers: &ServerInventory,
    name: &str,
    command: Command,
) -> Result<Response, String> {
    let _t = output::timed(&format!("Rollback on {name}"));
    let server = servers
        .get(name)
        .ok_or_else(|| format!("Unknown server '{name}'"))?;
    let mut client = ManagementClient::for_server(server)
        .await
        .map_err(|e| e.to_string())?;
    client.send(&command).await.map_err(|e| e.to_string())
}

fn parse_ok_response(response: Response) -> Result<(), String> {
    match response {
        Response::Ok { .. } => Ok(()),
        Response::Error { message, .. } => Err(message),
    }
}

fn merge_git_dirty(existing: Option<bool>, incoming: Option<bool>) -> Option<bool> {
    match (existing, incoming) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn max_unix_secs(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn output_release_lines(release: &ReleaseInfo) {
    let head = format_release_head(release);
    let deployed = format_release_deployed(release);
    let description = format_release_description_line(release);

    output::info(&format!(
        "{} {}",
        output::strong(&head),
        output::theme_muted(&deployed)
    ));
    output::muted(&description);
}

fn format_release_head(release: &ReleaseInfo) -> String {
    let mut head = release.version.clone();
    if release.current {
        head.push_str(" [current]");
    }
    head
}

fn format_release_deployed(release: &ReleaseInfo) -> String {
    match release.deployed_at_unix_secs {
        Some(unix) => {
            let mut line = format!(
                "deployed: {}",
                format_unix_timestamp_local(unix).unwrap_or_else(|| "-".to_string())
            );
            if let Some(relative) = format_relative_within_24h(unix) {
                line.push_str(&format!(" {{{}}}", relative));
            }
            line
        }
        None => "deployed: -".to_string(),
    }
}

fn format_release_description_line(release: &ReleaseInfo) -> String {
    let description = release
        .description
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("-");
    let cleanliness = match release.git_dirty {
        Some(true) => "dirty",
        Some(false) => "clean",
        None => "unknown",
    };
    format!("{} [{}]", description, cleanliness)
}

pub(crate) fn local_offset() -> UtcOffset {
    *LOCAL_OFFSET.get_or_init(|| UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
}

fn format_unix_timestamp_local(unix_secs: i64) -> Option<String> {
    format_unix_timestamp_with_date_command(unix_secs)
        .or_else(|| format_unix_timestamp_with_offset(unix_secs, local_offset()))
}

pub(crate) fn format_unix_timestamp_with_offset(
    unix_secs: i64,
    offset: UtcOffset,
) -> Option<String> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)
        .ok()?
        .to_offset(offset);
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    ))
}

fn format_unix_timestamp_with_date_command(unix_secs: i64) -> Option<String> {
    let unix = unix_secs.to_string();

    // macOS/BSD date
    let mut bsd = ProcessCommand::new("date");
    bsd.args(["-r", &unix, "+%c"]);
    if let Some(value) = run_local_date_command(bsd) {
        return Some(value);
    }

    // GNU date
    let mut gnu = ProcessCommand::new("date");
    gnu.args(["-d", &format!("@{}", unix_secs), "+%c"]);
    run_local_date_command(gnu)
}

fn run_local_date_command(mut cmd: ProcessCommand) -> Option<String> {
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

fn format_relative_within_24h(unix_secs: i64) -> Option<String> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let delta = now.checked_sub(unix_secs)?;
    if !(0..=86_400).contains(&delta) {
        return None;
    }
    if delta < 60 {
        Some("just now".to_string())
    } else if delta < 3_600 {
        Some(format!("{}m ago", delta / 60))
    } else {
        Some(format!("{}h ago", delta / 3_600))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_history_only_fills_transport_gaps_and_respects_withdrawals() {
        let server = "0000000000000001";
        let mut reports = Reports::default();
        let unavailable = || Err(ManagementError::Unavailable("unreachable".into()));
        let mut report = ReleaseReplica {
            server: server.into(),
            revision: 21,
            releases: vec![tako_core::SharedRelease {
                release: ReleaseInfo {
                    version: "v1".into(),
                    current: true,
                    deployed_at_unix_secs: None,
                    commit_message: None,
                    description: None,
                    git_dirty: None,
                    sdk: None,
                },
                manifest_sha256: "b".repeat(64),
                secrets_digest: None,
                git_commit: None,
                artifact: None,
            }],
        };
        reports.observe(&[report.clone()]);
        assert!(reports.history(None, unavailable()).is_err());
        assert!(reports.history(Some("other"), unavailable()).is_err());
        assert!(
            reports
                .history(Some(server), Err(ManagementError::Message("denied".into())))
                .is_err()
        );
        let (history, revision) = reports.history(Some(server), unavailable()).unwrap();
        assert_eq!(revision, Some(21));
        assert_eq!(history[0].version, "v1");
        let live = ListReleasesResponse {
            app: "shop/production".into(),
            releases: vec![],
            replicas: vec![],
        };
        assert_eq!(
            reports.history(Some(server), Ok(live)).unwrap(),
            (vec![], None)
        );
        let stale = report.clone();
        report.releases.clear();
        report.revision = 24;
        reports.observe(&[report, stale]);
        assert_eq!(
            reports.history(Some(server), unavailable()).unwrap(),
            (vec![], Some(24))
        );
    }

    #[test]
    fn merge_git_dirty_prefers_dirty_when_any_source_is_dirty() {
        assert_eq!(merge_git_dirty(Some(false), Some(true)), Some(true));
        assert_eq!(merge_git_dirty(Some(true), Some(false)), Some(true));
        assert_eq!(merge_git_dirty(Some(false), Some(false)), Some(false));
        assert_eq!(merge_git_dirty(None, Some(false)), Some(false));
        assert_eq!(merge_git_dirty(None, None), None);
    }

    #[test]
    fn max_unix_secs_returns_max_when_both_values_exist() {
        assert_eq!(max_unix_secs(Some(10), Some(20)), Some(20));
        assert_eq!(max_unix_secs(Some(20), Some(10)), Some(20));
        assert_eq!(max_unix_secs(Some(20), None), Some(20));
        assert_eq!(max_unix_secs(None, Some(10)), Some(10));
        assert_eq!(max_unix_secs(None, None), None);
    }

    #[tokio::test]
    async fn rollback_prepares_every_server_before_using_its_own_token() {
        let names = ["east".to_string(), "west".to_string()];
        let prepared = std::cell::Cell::new(0);
        let results = rollback_targets(&names, "app/production", "abc", |name, command| {
            let prepared = &prepared;
            async move {
                let Command::StageRollback { phase, .. } = command else {
                    panic!("expected a staged rollback")
                };
                let key = format!("{name}-token");
                match phase {
                    RollbackPhase::Prepare => {
                        if name == "east" {
                            tokio::task::yield_now().await;
                        }
                        prepared.set(prepared.get() + 1);
                        Ok(Response::ok(serde_json::json!({ "token": key })))
                    }
                    RollbackPhase::Activate { token } => {
                        assert_eq!(prepared.get(), 2);
                        assert_eq!(token, key);
                        Ok(Response::ok(()))
                    }
                    _ => panic!("unexpected cancellation"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(results, [("east", Ok(())), ("west", Ok(()))]);
    }

    #[tokio::test]
    async fn rollback_preparation_failure_cancels_only_successful_targets() {
        let names = ["east".to_string(), "west".to_string()];
        let cancelled = std::cell::Cell::new(false);
        let error = rollback_targets(&names, "app/production", "abc", |name, command| {
            let Command::StageRollback { phase, .. } = command else {
                panic!("expected a staged rollback")
            };
            let response = match (name, phase) {
                ("east", RollbackPhase::Prepare) => Response::error("install failed"),
                ("west", RollbackPhase::Prepare) => {
                    Response::ok(serde_json::json!({"token":"west-token"}))
                }
                ("west", RollbackPhase::Cancel { token }) => {
                    assert_eq!(token, "west-token");
                    cancelled.set(true);
                    Response::ok(())
                }
                _ => panic!("must not activate or cancel a failed target"),
            };
            std::future::ready(Ok(response))
        })
        .await
        .unwrap_err();
        assert!(error.contains("install failed"));
        assert!(cancelled.get());
        assert!(parse_rollback_prepare(Response::ok(serde_json::json!({}))).is_err());
    }

    #[tokio::test]
    async fn one_server_rolls_back_in_one_request() {
        let names = ["east".to_string()];
        let results = rollback_targets(&names, "app/production", "abc", |_, command| {
            assert!(matches!(command, Command::Rollback { .. }));
            std::future::ready(Ok(Response::ok(())))
        })
        .await
        .unwrap();
        assert_eq!(results, [("east", Ok(()))]);
    }

    #[test]
    fn production_rollback_confirmation_only_when_interactive_and_not_yes() {
        assert!(should_confirm_production_rollback(
            "production",
            false,
            true
        ));
        assert!(!should_confirm_production_rollback(
            "production",
            true,
            true
        ));
        assert!(!should_confirm_production_rollback("staging", false, true));
        assert!(!should_confirm_production_rollback(
            "production",
            false,
            false
        ));
    }

    #[test]
    fn relative_format_uses_hours_or_minutes_within_day() {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let hour = format_relative_within_24h(now - 3_600).unwrap();
        assert!(hour.ends_with("h ago"));

        let minute = format_relative_within_24h(now - 120).unwrap();
        assert!(minute.ends_with("m ago"));

        assert!(format_relative_within_24h(now - 86_500).is_none());
    }

    #[test]
    fn release_head_includes_current_marker_when_applicable() {
        let release = ReleaseInfo {
            version: "abc1234".to_string(),
            current: true,
            deployed_at_unix_secs: None,
            commit_message: None,
            description: None,
            git_dirty: None,
            sdk: None,
        };
        assert_eq!(format_release_head(&release), "abc1234 [current]");
    }

    #[test]
    fn release_deployed_line_uses_placeholder_without_timestamp() {
        let release = ReleaseInfo {
            version: "abc1234".to_string(),
            current: false,
            deployed_at_unix_secs: None,
            commit_message: None,
            description: None,
            git_dirty: None,
            sdk: None,
        };
        assert_eq!(format_release_deployed(&release), "deployed: -");
    }

    #[test]
    fn release_description_override_keeps_dirty_marker() {
        let release = ReleaseInfo {
            version: "abc1234".to_string(),
            current: false,
            deployed_at_unix_secs: None,
            commit_message: Some("feat: add rollback".to_string()),
            description: Some("Fix reconnect handling".to_string()),
            git_dirty: Some(true),
            sdk: None,
        };
        assert_eq!(
            format_release_description_line(&release),
            "Fix reconnect handling [dirty]"
        );
    }
}
