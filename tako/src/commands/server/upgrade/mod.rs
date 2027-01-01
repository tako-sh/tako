use crate::ssh::{SshClient, SshResult};
use std::time::Duration;
use tako_core::{Command, Response};

fn build_upgrade_owner(server_name: &str) -> Result<String, String> {
    // Different controllers can have the same PID and start in the same second.
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|e| format!("Failed to generate upgrade owner: {e}"))?;
    let name = server_name.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    Ok(format!("upgrade-{name}-{}", hex::encode(nonce)))
}

async fn enter_upgrade_mode<F: Future<Output = SshResult<Response>> + Send>(
    owner: &str,
    mut send: impl FnMut(Command) -> F,
) -> Result<(), String> {
    match send(Command::EnterUpgrading {
        owner: owner.into(),
    })
    .await
    {
        Ok(Response::Ok { .. }) => Ok(()),
        Ok(Response::Error { message, .. }) => Err(message),
        Err(error) => {
            // Never replay entry. Only this attempt's owner can undo a
            // committed upgrade whose reply was lost.
            release_after_failure(owner, send).await;
            Err(error.to_string())
        }
    }
}

async fn exit_upgrade_mode<F: Future<Output = SshResult<Response>> + Send>(
    owner: &str,
    mut send: impl FnMut(Command) -> F,
) -> Result<(), String> {
    match send(Command::ExitUpgrading {
        owner: owner.into(),
    })
    .await
    {
        Ok(Response::Ok { .. }) => Ok(()),
        Ok(Response::Error { message, .. }) => Err(message),
        Err(error) => Err(error.to_string()),
    }
}

async fn release_after_failure<F: Future<Output = SshResult<Response>> + Send>(
    owner: &str,
    mut send: impl FnMut(Command) -> F,
) {
    for attempt in 1..=5 {
        match exit_upgrade_mode(owner, &mut send).await {
            Ok(()) => return,
            Err(error) if attempt == 5 => {
                tracing::warn!("Could not confirm upgrade lock release for {owner}: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

pub(super) async fn upgrade_servers(
    ctx: &crate::context::Ctx,
    name: Option<&str>,
    network: Option<&str>,
    options: &super::MaintenanceSsh,
    allow_breaking: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let servers = crate::commands::helpers::load_management_servers(ctx.ui, None).await?;
    if servers.is_empty() {
        return Err("No servers configured. Run tako network server add to add a server.".into());
    }

    let networks = crate::config::LocalNetworks::load()?;
    let names: Vec<String> = if let Some(name) = name {
        vec![crate::commands::helpers::resolve_server_selector(
            &networks, &servers, name, network,
        )?]
    } else {
        let (local, names) =
            crate::commands::helpers::network_servers(&networks, &servers, network)?;
        if names.is_empty() {
            return Err(format!("No servers in network {}.", local.alias).into());
        }
        names
    };

    if names.len() > 1 && (options.ssh_host.is_some() || options.ssh_port.is_some()) {
        return Err("Choose one server when overriding its SSH host or port".into());
    }

    // Include unselected peers. A second operator may target another node.
    let network_id = &servers
        .get(&names[0])
        .and_then(|s| s.native.as_ref())
        .ok_or("Missing native network membership")?
        .network
        .id;
    let mut peers = Vec::new();
    for name in servers.names() {
        let Some(entry) = servers.get(name) else {
            continue;
        };
        if entry
            .native
            .as_ref()
            .is_some_and(|n| &n.network.id == network_id)
        {
            let mut entry = entry.clone();
            if names.iter().any(|s| s == name) {
                options.apply(&mut entry);
            }
            let ssh = SshClient::connect_to(&entry)
                .await
                .map_err(|e| format!("{name} is unreachable. Rollout stopped. {e}"))?;
            peers.push((name.to_owned(), ssh));
        }
    }
    peers.sort_by(|a, b| a.0.cmp(&b.0));

    // flock lives on a dedicated SSH channel, survives an agent restart and
    // is released by sshd even if this CLI dies halfway through a rollout.
    let mut locks = Vec::new();
    for (name, ssh) in &peers {
        locks.push(
            ssh.rollout_lock()
                .await
                .map_err(|e| format!("{name}: {e}"))?,
        );
    }
    let mut release = None;
    for name in names {
        check_peers(&peers).await?;
        let (_, ssh) = peers
            .iter_mut()
            .find(|(n, _)| n == &name)
            .ok_or("Server left the network")?;
        ctx.ui.line(&format!("Updating {name}"));
        let owner = build_upgrade_owner(&name)?;
        enter_upgrade_mode(&owner, |cmd| ssh.maintenance_rpc(cmd)).await?;
        let result = ssh.exec_checked(update_command(allow_breaking)).await;
        ssh.clear_tako_hello_cache();
        if let Err(e) = result {
            release_after_failure(&owner, |cmd| ssh.maintenance_rpc(cmd)).await;
            return Err(format!("{name} update failed. Rollout stopped. {e}").into());
        }
        let info = ssh.tako_server_info().await?;
        if info.mode == tako_core::UpgradeMode::Upgrading {
            exit_upgrade_mode(&owner, |cmd| ssh.maintenance_rpc(cmd)).await?;
        }
        let output = ssh
            .exec_checked("cat /var/lib/tako-updater/current/version.json")
            .await?;
        let version = serde_json::from_str::<serde_json::Value>(&output.stdout)?
            .get("version")
            .and_then(|v| v.as_str())
            .ok_or("Missing installed version")?
            .to_owned();
        if release.get_or_insert_with(|| version.clone()) != &version {
            return Err(format!(
                "{name} is at {version}. Versions differ, check pins before continuing."
            )
            .into());
        }
        wait_for_recovery(&peers).await?;
        ctx.ui.line(&format!("{name} is healthy on {version}"));
    }
    for lock in locks {
        let _ = lock.eof().await;
        let _ = lock.close().await;
    }
    Ok(())
}

fn update_command(allow_breaking: bool) -> &'static str {
    if allow_breaking {
        "systemctl --no-ask-password start tako-updater-approved.service"
    } else {
        "systemctl --no-ask-password start tako-updater.service"
    }
}

const HEALTH: &str = r#"set -eu
for unit in tako-agent tako-proxy tako-network-agent; do
    systemctl is-active --quiet "$unit.service" || { echo "$unit is unavailable" >&2; exit 1; }
done
for unit in tako-updater tako-updater-automatic tako-updater-approved; do
    case "$(systemctl show -p ActiveState --value "$unit.service")" in inactive|failed) ;; *) exit 1 ;; esac
done
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
/usr/local/bin/roka-runtime runtime-ctl check >/dev/null
systemctl show -p StatusText --value tako-agent.service
date +%s"#;

fn fresh_membership(status: &str, count: usize) -> bool {
    let Some((status, now)) = status.trim().split_once('\n') else {
        return false;
    };
    let Some((servers, time)) = status.split_once(" observed=") else {
        return false;
    };
    let (Ok(now), Ok(observed)) = (now.parse::<u64>(), time.parse::<u64>()) else {
        return false;
    };
    count > 0
        && servers == format!("servers={count}")
        && now.checked_sub(observed).is_some_and(|age| age <= 6)
}

async fn check_peers(peers: &[(String, SshClient)]) -> Result<(), String> {
    for (name, ssh) in peers {
        tokio::time::timeout(Duration::from_secs(10), async {
            ssh.tako_server_info()
                .await
                .map_err(|e| format!("{name}: {e}"))?;
            let out = ssh
                .exec_checked(HEALTH)
                .await
                .map_err(|e| format!("{name}: {e}"))?;
            if !fresh_membership(&out.stdout, peers.len()) {
                return Err(format!(
                    "{name} does not confirm current network membership"
                ));
            }
            Ok(())
        })
        .await
        .map_err(|_| format!("{name} failed to respond"))??;
    }
    Ok(())
}

async fn wait_for_recovery(peers: &[(String, SshClient)]) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    while let Err(error) = check_peers(peers).await {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("Rollout stopped during recovery. {error}"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
