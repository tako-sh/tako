//! Only the selected network's inventory may leave this device. Use the same
//! allowlist as offline export and add only reviewed service metadata and counters.
use crate::commands::network::{
    EnvironmentServices, Inventory, InventoryProject, network_inventory, require_full_client,
};
use crate::config::{LocalNetwork, LocalNetworks};
use crate::context::Ui;
use crate::management_http::{ManagementClient, NativeTarget};
use crate::network::{self, Result};
use crate::output;
use futures_util::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tako_core::{Command, Response, ServiceSample};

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
    let mut doc = network_inventory(alias, &profile)?;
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
        doc.projects = rt.block_on(projects(targets));
    }
    let databases = doc.resources.iter().filter(|r| r["kind"] == "db").count();
    ui.diagnostic(&format!(
        "{} servers · {} databases · {} KV stores · {} projects",
        doc.servers.len(),
        databases,
        doc.resources.len() - databases,
        doc.projects.len()
    ));
    Ok(doc)
}

type Samples = BTreeMap<String, Vec<ServiceSample>>;
type Totals = BTreeMap<String, BTreeMap<String, ServiceSample>>;

async fn list(target: NativeTarget) -> Option<(Vec<String>, Option<Samples>)> {
    let mut client = ManagementClient::for_target(&target).await.ok()?;
    if !client.can_manage_server() {
        return None;
    }
    let response = client.send(&Command::List).await.ok()?;
    let names = crate::commands::status::parse_list_projects_response(response).ok()?;
    let samples = if names.is_empty() {
        Some(Samples::new())
    } else {
        match tokio::time::timeout(
            Duration::from_secs(4),
            client.send(&Command::ServiceInventory),
        )
        .await
        {
            Ok(Ok(Response::Ok { data })) => serde_json::from_value(data).ok(),
            _ => None,
        }
    };
    Some((names, samples))
}

async fn projects(targets: impl Iterator<Item = NativeTarget>) -> Vec<InventoryProject> {
    let mut responses = stream::iter(targets)
        .map(|target| async move {
            tokio::time::timeout(Duration::from_secs(12), list(target))
                .await
                .ok()
                .flatten()
        })
        .buffer_unordered(8);
    let mut names = Vec::new();
    let mut totals = Totals::new();
    let mut missing = BTreeSet::new();
    let mut skipped = 0;
    while let Some(result) = responses.next().await {
        let Some((entries, mut samples)) = result else {
            skipped += 1;
            continue;
        };
        for id in &entries {
            match samples.as_mut().and_then(|map| map.remove(id)) {
                Some(items) if !items.is_empty() => {
                    let group = totals.entry(id.clone()).or_default();
                    if !merge(group, items) {
                        missing.insert(id.clone());
                    }
                }
                _ => {
                    missing.insert(id.clone());
                }
            }
        }
        names.extend(entries);
    }
    if skipped > 0 {
        output::warning(&format!(
            "Couldn’t list projects on {skipped} servers. Skipping service usage to avoid partial totals."
        ));
        totals.clear();
    } else if !missing.is_empty() {
        output::warning(
            "Some services could not be sampled. Their previous snapshots will be preserved.",
        );
        for id in missing {
            totals.remove(&id);
        }
    }
    group_projects(&names, &totals)
}

// An idle replica adds nothing. A missing counter on a running replica
// invalidates just that measurement for the whole service.
fn merge(group: &mut BTreeMap<String, ServiceSample>, items: Vec<ServiceSample>) -> bool {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item.name.clone()) {
            return false;
        }
        let Some(total) = group.get_mut(&item.name) else {
            group.insert(item.name.clone(), item);
            continue;
        };
        if total.kind != item.kind {
            return false;
        }
        if item.instances == 0 {
            continue;
        }
        if total.instances == 0 {
            *total = item;
            continue;
        }
        let Some(instances) = total.instances.checked_add(item.instances) else {
            return false;
        };
        total.instances = instances;
        total.cpu_millis = total
            .cpu_millis
            .zip(item.cpu_millis)
            .and_then(|(a, b)| a.checked_add(b));
        total.memory_bytes = total
            .memory_bytes
            .zip(item.memory_bytes)
            .and_then(|(a, b)| a.checked_add(b));
    }
    true
}

fn group_projects(names: &[String], totals: &Totals) -> Vec<InventoryProject> {
    let mut grouped: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for name in names {
        if let Some((project, env)) = tako_core::split_project_deployment_id(name) {
            grouped.entry(project).or_default().insert(env);
        }
    }
    grouped
        .into_iter()
        .map(|(name, environments)| {
            let services = environments
                .iter()
                .filter_map(|environment| {
                    let group = totals.get(&tako_core::project_deployment_id(name, environment))?;
                    Some(EnvironmentServices {
                        environment: (*environment).to_owned(),
                        items: group.values().cloned().collect(),
                    })
                })
                .collect();
            InventoryProject {
                name: name.to_owned(),
                environments: environments.into_iter().map(str::to_owned).collect(),
                services,
            }
        })
        .collect()
}

#[test]
fn project_discovery_deduplicates_replicas_and_omits_unscoped_names() {
    let names = [
        "web/staging",
        "web/production",
        "web/production",
        "other",
        "invalid/app/env",
    ]
    .map(String::from);
    assert_eq!(
        serde_json::to_value(group_projects(&names, &Totals::new())).unwrap(),
        serde_json::json!([{"name":"web","environments":["production","staging"]}])
    );
}

#[test]
fn combines_replica_usage_within_an_environment_and_omits_partial_memory() {
    let mut totals = Totals::new();
    let group = totals.entry("web/production".into()).or_default();
    let sample = ServiceSample {
        name: "api".into(),
        kind: tako_core::ServiceKind::Http,
        instances: 1,
        cpu_millis: Some(700),
        memory_bytes: Some(100),
    };
    assert!(merge(group, vec![sample.clone()]));
    assert!(merge(
        group,
        vec![ServiceSample {
            instances: 0,
            cpu_millis: None,
            memory_bytes: None,
            ..sample.clone()
        }]
    ));
    assert!(merge(
        group,
        vec![ServiceSample {
            memory_bytes: None,
            ..sample
        }]
    ));
    let docs = group_projects(&["web/production".into(), "web/dev".into()], &totals);
    assert_eq!(
        serde_json::to_value(&docs[0].services).unwrap(),
        serde_json::json!([{"environment":"production","items":[{"name":"api","kind":"http","instances":2,"cpuMillis":1400,"memoryBytes":null}]}])
    );
}
