use crate::output;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

fn pad_to_display_width(value: &str, width: usize) -> String {
    format!("{value}{}", " ".repeat(width.saturating_sub(value.width())))
}

fn revocation_option_label(name: &str, entry: &crate::config::ServerEntry) -> String {
    match entry.description.as_deref().map(str::trim) {
        Some(description) if !description.is_empty() => {
            format!("{name} ({description})  {}:{}", entry.host, entry.port)
        }
        _ => format!("{name}  {}:{}", entry.host, entry.port),
    }
}

fn revocation_prompt(name: &str, entry: &crate::config::ServerEntry) -> String {
    if entry.native.is_some() {
        format!("Revoke network membership for {}?", output::strong(name))
    } else {
        format!("Remove {}?", output::strong(name))
    }
}

pub(super) async fn revoke_server(
    name: Option<&str>,
    network: Option<&str>,
    assume_yes: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(None).await?;

    if servers.is_empty() {
        output::error("No servers configured.");
        output::hint(&format!(
            "Run {} to add a server.",
            output::strong("tako network server add")
        ));
        return Ok(());
    }

    let networks = crate::config::LocalNetworks::load()?;
    if let Some(name) = name {
        let name =
            &crate::commands::helpers::resolve_server_selector(&networks, &servers, name, network)?;

        if output::is_dry_run() {
            output::dry_run_skip(&format!(
                "Revoke network membership for {}",
                output::strong(name)
            ));
            return Ok(());
        }

        refuse_last_server(name, servers.get(name).unwrap(), &servers, assume_yes)?;
        if !assume_yes
            && !output::confirm(&revocation_prompt(name, servers.get(name).unwrap()), false)?
        {
            output::operation_cancelled();
            return Ok(());
        }

        revoke_entry(name, servers.get(name).unwrap())?;

        output::success(&format!("Revoked {}", output::strong(name)));
        return Ok(());
    }

    if !output::is_interactive() {
        return Err(
            "No server name provided and selection requires an interactive terminal. Run 'tako network server revoke <name>'."
                .into(),
        );
    }

    let choices = crate::commands::helpers::server_choices(&networks, &servers, network)?;
    let mut step = 0;
    let mut selected_name = String::new();

    loop {
        match step {
            // Step 0: Select server
            0 => {
                let options: Vec<(String, String)> = choices
                    .iter()
                    .filter_map(|server_name| {
                        servers.get(server_name).map(|entry| {
                            (
                                revocation_option_label(server_name, entry),
                                server_name.clone(),
                            )
                        })
                    })
                    .collect();

                match output::select("Select server to revoke", None, options) {
                    Ok(name) => {
                        output::muted(&format!("Server: {name}"));
                        selected_name = name;
                        step = 1;
                    }
                    Err(e) if output::is_wizard_back(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
            // Step 1: Confirm
            1 => {
                refuse_last_server(
                    &selected_name,
                    servers.get(&selected_name).unwrap(),
                    &servers,
                    assume_yes,
                )?;
                let confirmed = if assume_yes {
                    Ok(true)
                } else {
                    output::confirm(
                        &revocation_prompt(&selected_name, servers.get(&selected_name).unwrap()),
                        false,
                    )
                };
                match confirmed {
                    Ok(true) => {
                        revoke_entry(&selected_name, servers.get(&selected_name).unwrap())?;
                        output::success(&format!("Revoked {}", output::strong(&selected_name)));
                        return Ok(());
                    }
                    Ok(false) => {
                        output::operation_cancelled();
                        return Ok(());
                    }
                    Err(e) if output::is_wizard_back(&e) => {
                        step = 0;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ => unreachable!(),
        }
    }
}

/// Revoking a network's last server leaves nothing to deploy to and no
/// server to admit or recover clients, so it needs `--yes`, as removal does.
fn refuse_last_server(
    name: &str,
    entry: &crate::config::ServerEntry,
    servers: &crate::config::ServerInventory,
    assume_yes: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(target) = &entry.native else {
        return Ok(());
    };
    // Unlike removal, which deletes data, membership that cannot be refreshed
    // does not block a revocation: an unreachable server is often why it is
    // revoked. The inventory or a successful refresh must show no other one.
    if !super::remove::is_last_server(servers, entry)
        && !matches!(super::remove::other_server_remains(target), Ok(false))
    {
        return Ok(());
    }
    let reason = format!("is the last server in network {}", target.network.alias);
    if !assume_yes {
        return Err(format!(
            "{name} {reason}. Revoking it leaves nothing to deploy to and no server to recover client access from. Pass --yes to revoke it anyway."
        )
        .into());
    }
    output::warning(&format!("{} {reason}", output::strong(name)));
    Ok(())
}

fn revoke_entry(
    name: &str,
    entry: &crate::config::ServerEntry,
) -> Result<(), Box<dyn std::error::Error>> {
    if output::is_dry_run() {
        output::dry_run_skip(&format!(
            "Revoke network membership for {}",
            output::strong(name)
        ));
        return Ok(());
    }
    if let Some(target) = &entry.native {
        tokio::task::block_in_place(|| {
            crate::network::revocation::run(&target.network, &target.server_id.to_string())?;
            if let Err(error) = crate::network::state::pull(&target.network, None) {
                output::hint(&format!(
                    "Membership changed; refresh network state with `tako network sync`: {error}"
                ));
            }
            Ok(())
        })
    } else {
        Err("Server is not enrolled in a network".into())
    }
}

pub(super) async fn list_servers() -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(None).await?;

    if servers.is_empty() {
        if output::is_json() {
            return output::json_result(serde_json::json!({
                "ok": true,
                "command": "network server list",
                "servers": [],
            }));
        }
        tracing::warn!("No servers configured");
        output::warning("No servers configured");
        output::hint(&format!(
            "Run {} to add a server.",
            output::strong("tako network server add")
        ));
        return Ok(());
    }

    let mut names = servers.names();
    names.sort_unstable();

    let rows: Vec<_> = names
        .iter()
        .filter_map(|name| {
            servers.get(name).map(|entry| {
                let host = if entry.port != 22 {
                    format!("{}:{}", entry.host, entry.port)
                } else {
                    entry.host.clone()
                };
                (name, entry, host)
            })
        })
        .collect();
    let name_width = rows
        .iter()
        .map(|(name, _, _)| name.width())
        .chain(std::iter::once("NAME".width()))
        .max()
        .unwrap_or_default();
    let host_width = rows
        .iter()
        .map(|(_, _, host)| host.width())
        .chain(std::iter::once("HOST".width()))
        .max()
        .unwrap_or_default();

    if output::is_json() {
        let listed = rows
            .iter()
            .map(|(name, entry, _host)| {
                serde_json::json!({
                    "name": name,
                    "host": entry.host,
                    "network": entry.native.as_ref().map(|target| &target.network.alias),
                    "port": entry.port,
                    "http_port": entry.http_port,
                    "https_port": entry.https_port,
                    "description": entry.description,
                    "key_path": entry.key_path.as_ref().map(|path| path.display().to_string()),
                })
            })
            .collect::<Vec<_>>();
        return output::json_result(serde_json::json!({
            "ok": true,
            "command": "network server list",
            "servers": listed,
        }));
    }

    output::heading("Servers");
    output::info(&format!(
        "{}  {}  DESCRIPTION",
        pad_to_display_width("NAME", name_width),
        pad_to_display_width("HOST", host_width)
    ));

    for (name, entry, host) in rows {
        let _scope = output::scope(name).entered();
        tracing::info!("Server listed ({}:{})", entry.host, entry.port);
        let description = entry
            .description
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or("");
        output::info(&format!(
            "{}  {}  {description}",
            output::strong(&pad_to_display_width(name, name_width)),
            pad_to_display_width(&host, host_width)
        ));

        if let Some(key_path) = &entry.key_path {
            output::bullet(&format!(
                "{} {}",
                output::theme_muted("SSH key"),
                key_path.display()
            ));
        }

        if entry.http_port != 80 || entry.https_port != 443 {
            output::bullet(&format!(
                "{} HTTP {}, HTTPS {}",
                output::theme_muted("Public ports"),
                entry.http_port,
                entry.https_port
            ));
        }
    }
    Ok(())
}

pub(super) async fn restart_server(
    name: &str,
    network: Option<&str>,
    force: bool,
    options: &super::MaintenanceSsh,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::ssh::{SshClient, SshConfig};

    let servers = crate::commands::helpers::load_management_servers(None).await?;

    let networks = crate::config::LocalNetworks::load()?;
    let name =
        &crate::commands::helpers::resolve_server_selector(&networks, &servers, name, network)?;
    let mut server = servers
        .get(name)
        .cloned()
        .ok_or_else(|| format!("Server '{}' not found.", name))?;

    let _scope = output::scope(name).entered();
    options.apply(&mut server);
    let ssh_config = SshConfig::from_entry(&server);
    let mut ssh = SshClient::new(ssh_config);
    let _t = output::timed("SSH connected");
    output::with_spinner_async(&format!("Connecting to {name}"), "Connected", ssh.connect())
        .await?;
    drop(_t);

    if force {
        let _t = output::timed("Force restart tako-server");
        match output::with_spinner_async(
            "Force restarting tako-server",
            "tako-server restarted",
            ssh.tako_restart(),
        )
        .await
        {
            Ok(()) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                match ssh.tako_status().await {
                    Ok(status) => {
                        if status == "active" {
                            output::success("tako-server is running");
                        } else {
                            output::warning(&format!("tako-server status: {}", status));
                        }
                    }
                    Err(e) => {
                        output::warning(&format!("Could not check status: {}", e));
                    }
                }
            }
            Err(e) => {
                drop(_t);
                output::error(&format!("Force restart failed: {}", e));
                ssh.disconnect().await?;
                return Err(format!("Failed to force restart tako-server: {}", e).into());
            }
        }
        drop(_t);
    } else {
        let old_pid = ssh
            .tako_server_info()
            .await
            .map_err(|e| format!("Failed to read runtime config: {e}"))?
            .pid;

        let _t = output::timed("Reload tako-server");
        match output::with_spinner_async(
            "Reloading tako-server",
            "tako-server reloaded",
            ssh.tako_reload(),
        )
        .await
        {
            Ok(()) => {
                if let Err(e) = super::upgrade::wait_for_primary_ready(
                    &mut ssh,
                    super::upgrade::UPGRADE_SOCKET_WAIT_TIMEOUT,
                    old_pid,
                    name,
                    false,
                )
                .await
                {
                    drop(_t);
                    output::error(&format!("Reload failed: {}", e));
                    ssh.disconnect().await?;
                    return Err(format!("Failed to reload tako-server: {}", e).into());
                }
                output::success("tako-server is running");
            }
            Err(e) => {
                drop(_t);
                output::error(&format!("Reload failed: {}", e));
                ssh.disconnect().await?;
                return Err(format!("Failed to reload tako-server: {}", e).into());
            }
        }
        drop(_t);
    }

    ssh.disconnect().await?;

    Ok(())
}
