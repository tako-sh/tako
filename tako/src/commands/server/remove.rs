use crate::config::{ServerEntry, ServerInventory};
use crate::context::Ui;
use crate::management_http::{ManagementClient, NativeTarget};
use crate::output;
use futures_util::{StreamExt, stream};
use std::collections::BTreeSet;

/// What `tako network server remove` leaves on the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Removal {
    /// Delete every app, its data, and the server's network identity, keeping
    /// Tako installed so the machine can be added to a network again.
    Reset,
    /// Also remove Tako Server, its helpers, and its service files.
    Uninstall,
}

impl Removal {
    fn helper_action(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::Uninstall => "implode",
        }
    }
}

pub(super) async fn remove_server(
    ui: Ui,
    name: Option<&str>,
    network: Option<&str>,
    removal: Removal,
    assume_yes: bool,
    options: &super::MaintenanceSsh,
) -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(ui, None).await?;
    if servers.is_empty() {
        return Err("No servers configured. Run 'tako network server add' to add one.".into());
    }

    let networks = crate::config::LocalNetworks::load()?;
    let server_name = match name {
        Some(name) => {
            crate::commands::helpers::resolve_server_selector(&networks, &servers, name, network)?
        }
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
            output::select("Select server to remove", None, options)?
        }
    };
    let mut server = servers
        .get(&server_name)
        .ok_or_else(|| format!("Server '{server_name}' not found."))?
        .clone();
    options.apply(&mut server);
    let target = enrolled_target(&server)?;
    let network = &target.network.alias;

    if is_last_server(&servers, target) {
        return Err(format!(
            "{server_name} is the last server in network {network}. Removing it leaves nothing to deploy to and no server to recover client access from. Add another server before removing it."
        )
        .into());
    }

    let apps = server_apps(&server).await;
    let listed = match &apps {
        Ok(apps) if apps.is_empty() => "none".to_string(),
        Ok(apps) => apps.join(", "),
        Err(error) => format!("could not list ({error})"),
    };
    let summary = serde_json::json!({
        "network": network,
        "server": server_name,
        "apps": apps.as_ref().ok(),
        "uninstalled": removal == Removal::Uninstall,
    });

    if ui.mode.dry_run {
        output::dry_run_skip(&format!("Revoke network membership for {server_name}"));
        output::dry_run_skip(&format!("Delete every app and its data on {server_name}"));
        if removal == Removal::Uninstall {
            output::dry_run_skip(&format!("Remove Tako Server from {server_name}"));
        }
        if ui.mode.json {
            let mut summary = summary;
            summary["dry_run"] = true.into();
            ui.json_result(summary)?;
        }
        return Ok(());
    }

    output::warning(&format!(
        "This permanently deletes every app and its data on {}",
        output::strong(&server_name),
    ));
    ui.blank_line();
    output::muted(&format!("  Apps:      {listed}"));
    output::muted(
        "  Data:      /opt/tako/ (releases, volumes, databases, backups, network identity)",
    );
    output::muted(&format!("  Network:   revoke membership in {network}"));
    if removal == Removal::Uninstall {
        output::muted(
            "  Services:  tako-agent, tako-proxy, tako-runtime, network services and updater",
        );
        output::muted("  Binaries:  Tako Server releases and host helpers");
    }
    ui.blank_line();

    if !assume_yes {
        if !ui.mode.interactive {
            return Err(format!("Pass --yes to remove {server_name}.").into());
        }
        // Another removal may have run since the inventory was read.
        if let Some(reason) = last_server_now(target) {
            return Err(format!(
                "{server_name} {reason}. Removing it leaves nothing to deploy to and no server to recover client access from. Add another server before removing it."
            )
            .into());
        }
        let question = match removal {
            Removal::Reset => format!(
                "Remove {} and delete its apps?",
                output::strong(&server_name)
            ),
            Removal::Uninstall => format!(
                "Remove {}, delete its apps, and uninstall Tako?",
                output::strong(&server_name)
            ),
        };
        if !output::confirm(&question, false)? {
            output::operation_cancelled();
            return Ok(());
        }
    }

    remove_remote_with(
        target,
        removal,
        async {
            let ssh = crate::ssh::SshClient::connect_to(&server).await?;
            ensure_quorum(&servers, target).await?;
            Ok(ssh)
        },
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
        last_server_now,
        async |ssh| {
            let (loading, done) = match removal {
                Removal::Reset => (
                    format!("Deleting apps and data on {server_name}"),
                    format!("Deleted apps and data on {server_name}"),
                ),
                Removal::Uninstall => (
                    format!("Removing Tako Server from {server_name}"),
                    format!("Removed Tako Server from {server_name}"),
                ),
            };
            output::with_spinner_async(&loading, &done, async {
                ssh.exec_checked(&build_helper_command(removal)).await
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
    if removal == Removal::Reset {
        output::hint(&format!(
            "Tako stays installed. Run {} to add the machine to a network again.",
            output::strong("tako network server add")
        ));
    }
    if ui.mode.json {
        ui.json_result(summary)?;
    }
    Ok(())
}

pub(super) fn enrolled_target(server: &ServerEntry) -> Result<&NativeTarget, &'static str> {
    server
        .native
        .as_ref()
        .ok_or("Server is not enrolled in a network")
}

pub(super) fn is_last_server(servers: &ServerInventory, target: &NativeTarget) -> bool {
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
pub(super) async fn ensure_quorum(
    servers: &ServerInventory,
    target: &NativeTarget,
) -> Result<(), String> {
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
        .map_err(|reason| format!("Cannot revoke {}. {reason}", target.server_name))
}

/// Why `target` is, or may be, its network's last server according to freshly
/// refreshed membership, or `None` when another effective server remains.
pub(super) fn last_server_now(target: &NativeTarget) -> Option<String> {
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
pub(super) fn other_server_remains(
    target: &NativeTarget,
) -> Result<bool, Box<dyn std::error::Error>> {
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
    removal: Removal,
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
            "Removal stopped: {} is revoked, but its apps and data were kept because it {reason}. To delete them, run `sudo /usr/local/bin/tako-server-service {}` on the server over SSH.",
            target.server_name,
            removal.helper_action()
        )
        .into());
    }
    remove(connection).await.map_err(|error| {
        format!(
            "Removal incomplete: network membership is revoked, but cleanup on the server failed. Finish it over SSH with `sudo /usr/local/bin/tako-server-service {}`: {error}",
            removal.helper_action()
        ).into()
    })
}

fn build_helper_command(removal: Removal) -> String {
    crate::ssh::SshClient::run_as_root(&format!(
        "/usr/local/bin/tako-server-service {}",
        removal.helper_action()
    ))
}

#[cfg(test)]
#[path = "remove_tests.rs"]
mod tests;
