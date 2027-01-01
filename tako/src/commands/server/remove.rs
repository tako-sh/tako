use crate::config::{LocalNetworks, ServerEntry, ServerInventory};
use crate::context::Ui;
use crate::management_http::{ManagementClient, NativeTarget};
use crate::output;
use futures_util::{StreamExt, stream};
use std::collections::BTreeSet;
use tako_network::{DeviceId, Member, MemberKind, RegistrySnapshot};

const SERVICE_HELPER: &str = "/usr/local/bin/tako-server-service";

pub(super) async fn remove_server(
    ui: Ui,
    name: Option<&str>,
    network: Option<&str>,
    ssh_user: &str,
    force: bool,
    assume_yes: bool,
    options: &super::MaintenanceSsh,
) -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(ui, None).await?;
    let networks = LocalNetworks::load()?;
    if networks.networks.is_empty() {
        return Err("No servers configured. Run 'tako network server add' to add one.".into());
    }

    let (server_name, mut server, revoked) = match name {
        Some(name) => resolve_removal(&networks, name, network)?,
        None => {
            if !ui.mode.interactive {
                return Err(
                    "No server name provided and selection requires an interactive terminal. Run 'tako network server remove <name>'."
                        .into(),
                );
            }
            let options: Vec<(String, String)> =
                crate::commands::helpers::server_choices(&networks, &servers, network)?
                    .into_iter()
                    .map(|name| (name.clone(), name))
                    .collect();
            let name = output::select("Select server to remove", None, options)?;
            let server = servers
                .get(&name)
                .ok_or("The selected server is no longer available")?
                .clone();
            (name, server, false)
        }
    };
    if !force {
        options.apply(&mut server);
    }
    let target = enrolled_target(&server)?;
    let network = &target.network.alias;
    let device = &target.server_id;
    let identity = format!("{SERVICE_HELPER} check-identity {device}");
    let uninstall = format!("{SERVICE_HELPER} implode {device}");

    if is_last_server(&servers, target) {
        return Err(format!(
            "{server_name} is the last server in network {network}. Removing it leaves nothing to deploy to and no server to recover client access from. Add another server before removing it."
        )
        .into());
    }

    let apps = if force || revoked {
        None
    } else {
        Some(server_apps(&server).await)
    };
    let listed = match &apps {
        Some(Ok(apps)) if apps.is_empty() => "none".to_string(),
        Some(Ok(apps)) => apps.join(", "),
        Some(Err(error)) => format!("could not list ({error})"),
        None => "unknown".to_owned(),
    };
    let summary = serde_json::json!({
        "network": network,
        "server": server_name,
        "apps": apps.as_ref().and_then(|apps| apps.as_ref().ok()),
        "uninstalled": !force,
        "forced": force,
    });
    if force {
        output::warning(&format!(
            "Forced removal of {server_name} leaves the host and its data intact. Tako and its apps may keep running. Use this only for a permanently lost or isolated machine."
        ));
    }

    if ui.mode.dry_run {
        if !revoked {
            output::dry_run_skip(&format!("Revoke network membership for {server_name}"));
        }
        if !force {
            output::dry_run_skip(&format!("Delete every app and its data on {server_name}"));
            output::dry_run_skip(&format!("Uninstall Tako Server from {server_name}"));
        }
        if ui.mode.json {
            let mut summary = summary;
            summary["dry_run"] = true.into();
            ui.json_result(summary)?;
        }
        return Ok(());
    }

    if !force {
        output::warning(&format!(
            "This permanently deletes every app and its data on {} and uninstalls Tako Server",
            output::strong(&server_name),
        ));
        ui.blank_line();
        output::muted(&format!("  Apps:      {listed}"));
        output::muted(
            "  Data:      /opt/tako/ (releases, volumes, databases, backups, network identity)",
        );
        output::muted("  Uninstall: Tako Server, Roka, service files and host helpers");
    }
    output::muted(&format!("  Network:   revoke membership in {network}"));
    ui.blank_line();

    if !assume_yes {
        if !ui.mode.interactive {
            return Err(format!("Pass --yes to remove {server_name}.").into());
        }
        let question = if force {
            format!(
                "Remove {} from the network and leave its host and data intact?",
                output::strong(&server_name)
            )
        } else {
            format!(
                "Remove {}, delete its data and uninstall Tako Server?",
                output::strong(&server_name)
            )
        };
        if !output::confirm(&question, false)? {
            output::operation_cancelled();
            return Ok(());
        }
    }

    remove_remote_with(
        target,
        prepare_removal(force, revoked, async || {
            // Keep the enrolled host pin. The service account deliberately
            // cannot uninstall the machine that it runs on.
            let mut config = crate::ssh::SshConfig::from_entry(&server);
            config.user = ssh_user.to_owned();
            let mut ssh = crate::ssh::SshClient::new(config);
            ssh.connect().await?;
            ssh.exec_checked(&format!(
                r#"test -x {SERVICE_HELPER} && {{ [ "$(id -u)" = 0 ] || sudo -n -l {uninstall} >/dev/null; }} && {}"#,
                crate::ssh::SshClient::run_as_root(&identity),
            )).await.map_err(|error| format!(
                "Cannot verify uninstall access and the enrolled device as {ssh_user} on {server_name}. Check --ssh-user and the installed helper. {error}"
            ))?;
            Ok(ssh)
        }, async || Ok(ensure_quorum(&servers, target).await?)),
        |target| {
            output::with_spinner(
                "Revoking network membership",
                "Recorded network revocation",
                || {
                    tokio::task::block_in_place(|| {
                        crate::network::revocation::run(
                            &target.network,
                            &target.server_id.to_string(),
                        )?;
                        Ok(())
                    })
                },
            )
        },
        // Check again before deleting anything: a concurrent removal of another
        // server can leave this one the last after all.
        |target| if force { None } else { last_server_now(target) },
        async |ssh| {
            let Some(ssh) = ssh else { return Ok(()) };
            let loading = format!("Deleting data and uninstalling Tako Server on {server_name}");
            let done = format!("Removed Tako Server from {server_name}");
            output::with_spinner_async(&loading, &done, async {
                ssh.exec_checked(&crate::ssh::SshClient::run_as_root(&uninstall)).await
            })
            .await?;
            Ok(())
        },
    )
    .await?;

    tokio::task::block_in_place(|| {
        if let Err(error) = crate::network::state::pull(&target.network, None) {
            output::hint(&format!(
                "Membership changed; refresh network state with `tako network sync`: {error}"
            ));
        }
    });
    output::hint("Offline peers enforce the revocation when they reconnect.");
    if ui.mode.json {
        ui.json_result(summary)?;
    }
    Ok(())
}

async fn prepare_removal<C>(
    force: bool,
    revoked: bool,
    connect: impl AsyncFnOnce() -> Result<C, Box<dyn std::error::Error>>,
    preflight: impl AsyncFnOnce() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<Option<C>, Box<dyn std::error::Error>> {
    let connection = if force { None } else { Some(connect().await?) };
    if !revoked {
        preflight().await?;
    }
    Ok(connection)
}

fn resolve_removal(
    networks: &LocalNetworks,
    selector: &str,
    network: Option<&str>,
) -> Result<(String, ServerEntry, bool), Box<dyn std::error::Error>> {
    let (alias, requested) = match selector.split_once('/') {
        Some((alias, requested)) => (networks.select(Some(alias))?, requested),
        None => (networks.select(network)?, selector),
    };
    if let Some(network) = network
        && networks.select(Some(network))?.id != alias.id
    {
        return Err(format!("'{selector}' and --network {network} name different networks").into());
    }
    let profile = crate::network::load_profile(alias)?;
    let (member, revoked) = select_removal_member(
        profile.snapshot(),
        &alias.alias,
        requested,
        crate::network::now()?,
    )?;
    let server = crate::commands::helpers::native_server_entry(alias, member)?;
    let name = format!("{}/{}", alias.alias, member.request.name);
    let label = if revoked || requested.contains('/') || requested.parse::<DeviceId>().is_ok() {
        format!("{name}/{}", member.device_id)
    } else {
        name
    };
    Ok((label, server, revoked))
}

fn select_removal_member<'a>(
    snapshot: &'a RegistrySnapshot,
    alias: &str,
    selector: &str,
    now: u64,
) -> Result<(&'a Member, bool), Box<dyn std::error::Error>> {
    let (name, id) = if let Some((name, id)) = selector.split_once('/') {
        (Some(name), Some(id.parse::<DeviceId>()?))
    } else if let Ok(id) = selector.parse::<DeviceId>() {
        (None, Some(id))
    } else {
        (Some(selector), None)
    };
    let effective = snapshot.effective_members(now)?;
    let mut matches = Vec::new();
    for member in &snapshot.members {
        if !member.wg_verified
            || !matches!(member.kind, MemberKind::Server(_))
            || name.is_some_and(|name| member.request.name.as_str() != name)
            || id.as_ref().is_some_and(|id| &member.device_id != id)
        {
            continue;
        }
        let revoked = crate::network::revocation::confirmed(snapshot, member)?.is_some();
        if revoked || effective.contains_key(&member.device_id) {
            matches.push((member, revoked));
        }
    }
    match matches.as_slice() {
        [target] => Ok(*target),
        [] => Err(format!("Server '{selector}' not found in network {alias}.").into()),
        matches => {
            let choices = matches
                .iter()
                .map(|(member, revoked)| {
                    let status = if *revoked { "revoked" } else { "active" };
                    format!(
                        "{alias}/{}/{} ({status})",
                        member.request.name, member.device_id
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("Several server identities in network {alias} match '{selector}'. Use one of: {choices}.").into())
        }
    }
}

fn enrolled_target(server: &ServerEntry) -> Result<&NativeTarget, &'static str> {
    server
        .native
        .as_ref()
        .ok_or("Server is not enrolled in a network")
}

fn is_last_server(servers: &ServerInventory, target: &NativeTarget) -> bool {
    !servers.servers.values().any(|entry| {
        entry.native.as_ref().is_some_and(|other| {
            other.network.id == target.network.id && other.server_id != target.server_id
        })
    })
}

#[derive(serde::Deserialize, PartialEq, Eq)]
struct ControlView {
    voters: BTreeSet<u64>,
    leader: Option<u64>,
    changing_voters: bool,
    hosts: BTreeSet<u64>,
    generation: u64,
    protected_source: Option<u64>,
}

fn check_survivors(target: u64, reports: &[(u64, ControlView)]) -> Result<(), &'static str> {
    let mut voters = BTreeSet::new();
    let mut view = None;
    for (id, report) in reports {
        if *id == target || !report.voters.contains(id) {
            continue;
        }
        if report.changing_voters
            || !report.leader.is_some_and(|id| report.voters.contains(&id))
            || view.is_some_and(|previous| previous != report)
        {
            return Err(
                "Control voters are changing or disagree. Wait for a stable leader and retry.",
            );
        }
        view = Some(report);
        voters.insert(*id);
    }
    let Some(view) = view.filter(|view| voters.len() > view.voters.len() / 2) else {
        return Err(
            "The remaining servers cannot confirm a control quorum. Restore offline voters or add servers until three voters are active.",
        );
    };
    if view.protected_source == Some(target)
        || (view.hosts.contains(&target)
            && view.hosts.intersection(&voters).count() <= view.hosts.len() / 2)
    {
        return Err(
            "The broker still needs this server. Wait for replication to finish and check `tako broker status`.",
        );
    }
    Ok(())
}

// Even networks without JetStream have a control log. Ask the survivors
// directly so revocation still works when the departing server is offline.
async fn ensure_quorum(servers: &ServerInventory, target: &NativeTarget) -> Result<(), String> {
    let id = tako_broker::node_id(&target.server_id.to_string()).map_err(|e| e.to_string())?;
    let peers = servers
        .servers
        .values()
        .filter_map(|entry| entry.native.as_ref())
        .filter(|peer| peer.network.id == target.network.id && peer.server_id != target.server_id);
    let reports = stream::iter(peers)
        .map(|peer| async move {
            let id = tako_broker::node_id(&peer.server_id.to_string()).ok()?;
            let mut client = ManagementClient::for_target(peer).await.ok()?;
            let tako_core::Response::Ok { data } =
                client.send(&tako_core::Command::BrokerStatus).await.ok()?
            else {
                return None;
            };
            Some((id, serde_json::from_value(data).ok()?))
        })
        .buffer_unordered(8)
        // Collect one fresh view even if an unrelated learner stalls.
        // The ordinary broker command can otherwise wait for ten minutes.
        .take_until(tokio::time::sleep(std::time::Duration::from_secs(10)))
        .filter_map(std::future::ready)
        .collect::<Vec<_>>()
        .await;
    check_survivors(id, &reports)
        .map_err(|reason| format!("Cannot remove {}. {reason}", target.server_name))
}

/// Why `target` is, or may be, its network's last server according to freshly
/// refreshed membership, or `None` when another effective server remains.
fn last_server_now(target: &NativeTarget) -> Option<String> {
    match other_server_remains(target) {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "is the last server in network {}",
            target.network.alias
        )),
        Err(error) => Some(format!(
            "may be the last server in network {}: membership could not be refreshed ({error})",
            target.network.alias
        )),
    }
}

/// Whether freshly refreshed membership has an effective server besides `target`.
fn other_server_remains(target: &NativeTarget) -> Result<bool, Box<dyn std::error::Error>> {
    tokio::task::block_in_place(|| {
        let profile = crate::network::client::refresh(&target.network)?;
        let now = crate::network::now()?;
        Ok(profile
            .snapshot()
            .effective_members(now)?
            .values()
            .any(|member| {
                matches!(member.kind, tako_network::MemberKind::Server(_))
                    && member.device_id != target.server_id
            }))
    })
}

/// The app environments deployed on `server`, sorted.
async fn server_apps(server: &ServerEntry) -> Result<Vec<String>, String> {
    let mut client = ManagementClient::for_server(server)
        .await
        .map_err(|error| error.to_string())?;
    let response = client
        .send(&tako_core::Command::List)
        .await
        .map_err(|error| error.to_string())?;
    crate::commands::delete::parse_list_apps_response(response)
}

/// Keep SSH available until revocation is durably recorded, then clean up the
/// server, unless `keep_data` gives a reason to stop before deleting anything.
async fn remove_remote_with<C>(
    target: &NativeTarget,
    connect: impl std::future::Future<Output = Result<C, Box<dyn std::error::Error>>>,
    revoke: impl FnOnce(&NativeTarget) -> Result<(), Box<dyn std::error::Error>>,
    keep_data: impl FnOnce(&NativeTarget) -> Option<String>,
    remove: impl AsyncFnOnce(C) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let connection = connect.await?;
    revoke(target).map_err(|error| {
        format!("Removal incomplete: could not confirm network revocation. Nothing on the server was deleted. {error}")
    })?;
    if let Some(reason) = keep_data(target) {
        return Err(format!(
            "Removal stopped: {} is revoked, but its apps and data were kept because it {reason}. To finish, run `sudo {SERVICE_HELPER} implode {}` on the server over SSH.",
            target.server_name, target.server_id
        )
        .into());
    }
    remove(connection).await.map_err(|error| {
        format!(
            "Removal incomplete: network membership is revoked, but cleanup on the server failed. Finish it over SSH with `sudo {SERVICE_HELPER} implode {}`. {error}",
            target.server_id
        ).into()
    })
}

#[cfg(test)]
#[path = "remove_tests.rs"]
mod tests;
