use crate::context::Ui;
use crate::output;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

fn pad_to_display_width(value: &str, width: usize) -> String {
    format!("{value}{}", " ".repeat(width.saturating_sub(value.width())))
}

pub(super) async fn list_servers(ui: Ui) -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(ui, None).await?;

    if servers.is_empty() {
        if ui.mode.json {
            return ui.json_result(serde_json::json!({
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

    if ui.mode.json {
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
        return ui.json_result(serde_json::json!({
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
    ui: Ui,
    name: &str,
    network: Option<&str>,
    force: bool,
    options: &super::MaintenanceSsh,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::ssh::{SshClient, SshConfig};

    let servers = crate::commands::helpers::load_management_servers(ui, None).await?;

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
        output::with_spinner_async(
            "Reloading the HTTP proxy",
            "The new proxy is serving traffic",
            ssh.tako_reload(),
        )
        .await?;
    }

    ssh.disconnect().await?;

    Ok(())
}
