//! Only the selected network's inventory may leave this device. Use the same
//! allowlist as offline export and add live app/environment names, never data.
use crate::commands::network::{Inventory, project_inventory, require_full_client};
use crate::config::{LocalNetwork, LocalNetworks};
use crate::context::Ui;
use crate::management_http::{ManagementClient, NativeTarget};
use crate::network::{self, Result};
use crate::output;
use futures_util::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub(super) fn candidate(ui: Ui) -> Result<Option<LocalNetwork>> {
    if !ui.mode.interactive {
        return Ok(None);
    }
    if network::network_flag().is_none() && LocalNetworks::load()?.networks.is_empty() {
        return Ok(None);
    }
    let alias = network::resolve_network(ui, None)?;
    let local = network::load_profile(&alias)?;
    if require_full_client(&local).is_err() || network::server_members(&local)?.is_empty() {
        output::hint(
            "A network preview needs a full client and at least one server. Continuing with sign-in only.",
        );
        return Ok(None);
    }
    Ok(Some(alias))
}

pub(super) fn preview(
    rt: &tokio::runtime::Runtime,
    ui: Ui,
    alias: &LocalNetwork,
    cached: bool,
) -> Result<Inventory> {
    let profile = if cached {
        network::load_profile(alias)?
    } else {
        output::info("Refreshing network membership and data placements…");
        let (profile, _) = network::state::pull(alias, None).map_err(
            |_| "Network sync failed. Use tako auth login --cached to review saved inventory.",
        )?;
        profile
    };
    require_full_client(&profile)?;
    let mut doc = project_inventory(alias, &profile)?;
    if doc.servers.is_empty() {
        return Err("The network has no active servers.".into());
    }
    if !cached {
        let targets = network::server_members(&profile)?
            .into_iter()
            .map(|(server_id, member)| NativeTarget {
                network: alias.clone(),
                server_id,
                server_name: member.request.name,
            });
        doc.apps = rt.block_on(apps(targets));
    }
    let databases = doc.resources.iter().filter(|r| r["kind"] == "db").count();
    ui.diagnostic(&format!(
        "{} servers · {} databases · {} KV stores · {} apps",
        doc.servers.len(),
        databases,
        doc.resources.len() - databases,
        doc.apps.len()
    ));
    Ok(doc)
}

async fn list(target: NativeTarget) -> Option<Vec<String>> {
    let mut client = ManagementClient::for_target(&target).await.ok()?;
    if !client.can_manage_server() {
        return None;
    }
    let response = client.send(&tako_core::Command::List).await.ok()?;
    crate::commands::status::parse_list_apps_response(response).ok()
}

async fn apps(targets: impl Iterator<Item = NativeTarget>) -> Vec<serde_json::Value> {
    let mut responses = stream::iter(targets)
        .map(|target| async move {
            tokio::time::timeout(Duration::from_secs(8), list(target))
                .await
                .ok()
                .flatten()
        })
        .buffer_unordered(8);
    let mut names = Vec::new();
    let mut skipped = 0;
    while let Some(result) = responses.next().await {
        match result {
            Some(entries) => names.extend(entries),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        output::warning(&format!(
            "Couldn’t list applications on {skipped} servers. Run login again when they are available."
        ));
    }
    group_apps(&names)
}

fn group_apps(names: &[String]) -> Vec<serde_json::Value> {
    let mut grouped: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for name in names {
        if let Some((app, env)) = tako_core::split_deployment_app_id(name) {
            grouped.entry(app).or_default().insert(env);
        }
    }
    grouped
        .into_iter()
        .map(|(name, environments)| serde_json::json!({"name":name,"environments":environments}))
        .collect()
}

#[test]
fn app_discovery_deduplicates_replicas_and_omits_unscoped_names() {
    let names = [
        "web/staging",
        "web/production",
        "web/production",
        "other",
        "invalid/app/env",
    ]
    .map(String::from);
    assert_eq!(
        group_apps(&names),
        [serde_json::json!({"name":"web","environments":["production","staging"]})]
    );
}
