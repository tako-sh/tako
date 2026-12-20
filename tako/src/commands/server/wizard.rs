use crate::context::Ui;
use crate::output;

mod connection;
pub(super) use connection::detect_server_target;
#[cfg(test)]
use connection::{parse_detected_arch, parse_detected_libc};

pub async fn prompt_to_add_server(
    ui: Ui,
    reason: &str,
    network: Option<&str>,
) -> Result<Option<()>, Box<dyn std::error::Error>> {
    if !ui.mode.interactive {
        return Ok(None);
    }
    output::warning(reason);
    if !output::confirm("Add a server now?", true)? {
        output::operation_cancelled();
        return Ok(None);
    }
    add(ui, network, None, false, false).await.map(Some)
}

pub(super) async fn add(
    ui: Ui,
    network: Option<&str>,
    name: Option<tako_network::DeviceName>,
    token_stdin: bool,
    resume: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let alias = crate::network::resolve_network(ui, network)?;
    if ui.mode.dry_run {
        let name = name.as_ref().map(|name| name.as_str()).unwrap_or("server");
        output::dry_run_skip(&format!("Pair {name} with network {}", alias.alias));
        if ui.mode.json {
            ui.json_result(
                serde_json::json!({"dry_run": true, "network": alias.alias, "server": name}),
            )?;
        }
        return Ok(());
    }
    super::native::add(ui, &alias, name, token_stdin, resume).await
}

#[cfg(test)]
mod tests;
