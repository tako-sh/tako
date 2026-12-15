mod compatibility;
mod readiness;
mod task_tree;

use crate::output;
use crate::ssh::{SshClient, SshResult};
use std::time::Duration;
use tako_core::{Command, Response};
use tracing::Instrument;

#[cfg(test)]
use compatibility::remote_protocol_compatibility_command;
use compatibility::{
    check_remote_protocol_compatibility, remote_cleanup_upgrade_reload_command,
    remote_prepare_upgrade_reload_command,
};
pub(super) use readiness::wait_for_primary_ready;
use task_tree::{Step, UpgradeTaskTreeController, should_use_upgrade_task_tree};

pub(super) const UPGRADE_SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const UPGRADE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SERVER_BINARY_PATH: &str = "/usr/local/bin/tako-server";

const REPO_OWNER: &str = "tako-sh";
const REPO_NAME: &str = "tako";
const LATEST_TAG: &str = "latest";
const SERVER_CHECKSUM_MANIFEST_ASSET: &str = "tako-server-sha256s.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedReleaseAsset {
    download_url: String,
    expected_sha256: String,
}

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

fn first_non_empty_line(value: &str) -> Option<&str> {
    value.lines().map(str::trim).find(|line| !line.is_empty())
}

fn server_binary_archive_name(target: &crate::config::ServerTarget) -> String {
    format!("tako-server-linux-{}-{}.tar.zst", target.arch, target.libc)
}

fn default_download_base() -> String {
    format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/download/{LATEST_TAG}")
}

#[cfg(test)]
fn parse_sha256_manifest_value(manifest: &str, filename: &str) -> Result<String, String> {
    crate::release_trust::checksum(manifest.as_bytes(), filename)
}

async fn resolve_verified_server_release_asset(
    target: &crate::config::ServerTarget,
) -> Result<VerifiedReleaseAsset, String> {
    let custom_base = std::env::var("TAKO_DOWNLOAD_BASE_URL").ok();
    if custom_base
        .as_deref()
        .is_some_and(|base| !base.trim().is_empty())
    {
        return Err(
            "Server upgrades use official releases. Install custom builds as administrator."
                .to_string(),
        );
    }
    let base = default_download_base();
    let archive_name = server_binary_archive_name(target);
    let download_url = format!("{base}/{archive_name}");
    let manifest_url = format!("{base}/{SERVER_CHECKSUM_MANIFEST_ASSET}");
    let expected_sha256 =
        crate::release_trust::verified_checksum(&manifest_url, &archive_name).await?;
    Ok(VerifiedReleaseAsset {
        download_url,
        expected_sha256,
    })
}

fn remote_binary_replace_command(url: &str, expected_sha256: &str) -> String {
    let archive_name = crate::shell::shell_single_quote(url.rsplit('/').next().unwrap_or(""));
    let expected_sha256 = crate::shell::shell_single_quote(expected_sha256);
    SshClient::run_as_root(&format!(
        "/usr/local/bin/tako-server-install-refresh {archive_name} {expected_sha256}"
    ))
}

fn remote_restore_previous_binary_command() -> String {
    SshClient::run_as_root("/usr/local/bin/tako-server-service rollback")
}

fn remote_cleanup_previous_binary_command() -> String {
    SshClient::run_as_root("/usr/local/bin/tako-server-service cleanup-upgrade")
}

async fn refresh_upgrade_companions(ssh: &SshClient) -> Result<(), String> {
    let command = SshClient::run_as_root("/usr/local/bin/tako-server-service upgrade-companions");
    let output = ssh
        .exec(&command)
        .await
        .map_err(|error| error.to_string())?;
    if !output.success() {
        return Err(format!(
            "Failed to restart upgrade companions: {}",
            output.combined().trim()
        ));
    }
    Ok(())
}

pub(super) async fn upgrade_servers(
    name: Option<&str>,
    network: Option<&str>,
    force: bool,
    options: &super::MaintenanceSsh,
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
    let names: Vec<String> = if let Some(name) = name {
        vec![crate::commands::helpers::resolve_server_selector(
            &networks, &servers, name, network,
        )?]
    } else {
        let (local, names) =
            crate::commands::helpers::network_servers(&networks, &servers, network)?;
        if names.is_empty() {
            output::error(&format!("No servers in network {}.", local.alias));
            return Ok(());
        }
        names
    };

    if names.len() > 1 && (options.ssh_host.is_some() || options.ssh_port.is_some()) {
        return Err("Choose one server when overriding its SSH host or port".into());
    }

    // Resolve the real latest version from GitHub. The CLI's own version is
    // only authoritative on release builds; dev builds report bare "0.0.0".
    let latest_version = crate::commands::upgrade::version::fetch_latest_version()
        .await
        .map_err(|e| format!("Failed to resolve latest version: {e}"))?;
    tracing::info!("Upgrading to {latest_version}");
    if output::is_pretty() {
        output::line(&format!("Latest version: {latest_version}"));
        eprintln!();
    }

    let task_tree = should_use_upgrade_task_tree().then(|| UpgradeTaskTreeController::new(&names));

    let mut handles = Vec::new();
    for server_name in &names {
        let mut server = servers
            .get(server_name)
            .ok_or_else(|| format!("Server '{}' not found.", server_name))?
            .clone();
        options.apply(&mut server);
        let name = server_name.clone();
        let latest = latest_version.clone();
        let tree = task_tree.clone();
        let span = output::scope(&name);
        handles.push(tokio::spawn(
            async move {
                let result =
                    upgrade_one_server(&name, &server, &latest, force, tree.as_ref()).await;
                (name, result)
            }
            .instrument(span),
        ));
    }

    let mut results: Vec<(String, Result<(), String>)> = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(pair) => results.push(pair),
            Err(e) => return Err(format!("Upgrade task panicked: {e}").into()),
        }
    }

    finish_upgrades(&results, task_tree.as_ref())
}

fn finish_upgrades(
    results: &[(String, Result<(), String>)],
    tree: Option<&UpgradeTaskTreeController>,
) -> Result<(), Box<dyn std::error::Error>> {
    let failures: Vec<_> = results
        .iter()
        .filter_map(|(name, result)| {
            result
                .as_ref()
                .err()
                .map(|error| format!("{name}: {error}"))
        })
        .collect();
    if !failures.is_empty() {
        let total = results.len();
        let succeeded = total - failures.len();
        let summary = format!("Upgraded {succeeded}/{total} servers");
        if let Some(tree) = tree {
            tree.set_error_summary(summary);
            tree.finalize();
            return Err(output::silent_exit_error().into());
        }
        return Err(format!("{summary}\n{}", failures.join("\n")).into());
    }

    if let Some(tree) = tree {
        tree.finalize();
    }
    Ok(())
}

async fn upgrade_one_server(
    name: &str,
    server: &crate::config::ServerEntry,
    latest_version: &str,
    force: bool,
    task_tree: Option<&UpgradeTaskTreeController>,
) -> Result<(), String> {
    if let Some(tree) = task_tree {
        tree.mark_server_running(name);
        tree.mark_step_running(name, Step::VersionCheck);
    }

    let mut ssh = match SshClient::connect_to(server).await {
        Ok(ssh) => ssh,
        Err(e) => {
            let msg = e.to_string();
            if let Some(tree) = task_tree {
                tree.fail_step(name, Step::VersionCheck, &msg);
                tree.fail_server(name);
            }
            return Err(msg);
        }
    };

    let current_version = {
        let _t = output::timed(&format!("[{name}] Check current version"));
        ssh.tako_version().await.ok().flatten()
    };
    let current_label = current_version.clone().unwrap_or_else(|| "unknown".into());

    if let Some(tree) = task_tree {
        tree.rename_step(
            name,
            Step::VersionCheck,
            format!("Current version: {current_label}"),
        );
        tree.succeed_step(name, Step::VersionCheck, None);
    }

    if current_version.as_deref() == Some(latest_version) {
        tracing::debug!("[{name}] already on latest ({current_label})");
        if let Some(tree) = task_tree {
            tree.rename_step(name, Step::Upgrade, "Already on latest");
            tree.succeed_step(name, Step::Upgrade, None);
            tree.succeed_server(name, None);
        }
        let _ = ssh.disconnect().await;
        return Ok(());
    }

    if let Some(tree) = task_tree {
        tree.mark_step_running(name, Step::Upgrade);
    }

    let target = match super::wizard::detect_server_target(&ssh).await {
        Ok(t) => t,
        Err(e) => {
            let msg = format!("Could not detect server target: {e}");
            if let Some(tree) = task_tree {
                tree.fail_step(name, Step::Upgrade, &msg);
                tree.fail_server(name);
            }
            let _ = ssh.disconnect().await;
            return Err(msg);
        }
    };

    let result =
        run_server_upgrade(name, &mut ssh, current_version.as_deref(), &target, force).await;
    let _ = ssh.disconnect().await;

    match result {
        Ok(version_after) => {
            let new_version = version_after.as_deref().unwrap_or("unknown").to_string();
            let new_label = if new_version == current_label {
                "Already on latest"
            } else {
                "Upgraded"
            };
            if let Some(tree) = task_tree {
                tree.rename_step(name, Step::Upgrade, new_label);
                tree.succeed_step(name, Step::Upgrade, None);
                tree.succeed_server(name, None);
            }
            Ok(())
        }
        Err(e) => {
            let clean_err = if let Some(pos) = e.find(" (owner:") {
                e[..pos].to_string()
            } else {
                e
            };
            if let Some(tree) = task_tree {
                tree.fail_step(name, Step::Upgrade, &clean_err);
                tree.fail_server(name);
            }
            Err(clean_err)
        }
    }
}

async fn run_server_upgrade(
    name: &str,
    ssh: &mut SshClient,
    running_version: Option<&str>,
    target: &crate::config::ServerTarget,
    force: bool,
) -> Result<Option<String>, String> {
    let owner = build_upgrade_owner(name)?;
    let mut upgrade_mode_entered = false;
    let mut binary_replaced = false;
    let mut reload_handoff_data_dir = None;
    let mut rollback_from_pid = None;

    let result: Result<Option<String>, String> = async {
        let status = ssh
            .tako_status()
            .await
            .map_err(|e| format!("Failed to query status: {e}"))?;
        if status != "active" {
            return Err(format!("tako-server not active (status: {status})"));
        }

        let verified_release = resolve_verified_server_release_asset(target)
            .await
            .map_err(|e| format!("Failed to verify release metadata: {e}"))?;

        let _t = output::timed("Enter upgrade mode");
        enter_upgrade_mode(&owner, |cmd| ssh.maintenance_rpc(cmd, force)).await?;
        drop(_t);
        upgrade_mode_entered = true;

        let old_info = ssh
            .tako_server_info_allow_incompatible(force)
            .await
            .map_err(|e| format!("Failed to read runtime config: {e}"))?;
        let old_pid = old_info.pid;
        rollback_from_pid = Some(old_pid);

        let _t = output::timed("Download latest tako-server binary");
        let install_output = ssh
            .exec(&remote_binary_replace_command(
                &verified_release.download_url,
                &verified_release.expected_sha256,
            ))
            .await
            .map_err(|e| format!("Binary download failed: {e}"))?;
        drop(_t);
        if !install_output.success() {
            tracing::debug!("Binary replace failed: {}", install_output.stderr.trim());
            let combined = install_output.combined();
            let message =
                first_non_empty_line(combined.trim()).unwrap_or("binary download/install failed");
            return Err(message.to_string());
        }
        binary_replaced = true;

        let version_after_install = ssh.tako_version().await.ok().flatten();
        if version_after_install.as_deref() == running_version {
            tracing::debug!("Binary unchanged, skipping reload");
            // An earlier upgrade may have left these on an older binary.
            refresh_upgrade_companions(ssh).await?;
            exit_upgrade_mode(&owner, |cmd| ssh.maintenance_rpc(cmd, force))
                .await
                .map_err(|error| format!("Failed to exit upgrading mode: {error}"))?;
            upgrade_mode_entered = false;
            if let Err(error) = ssh.exec(&remote_cleanup_previous_binary_command()).await {
                tracing::warn!("Failed to remove previous tako-server binary: {error}");
            }
            return Ok(version_after_install);
        }

        check_remote_protocol_compatibility(ssh, &old_info.data_dir, force).await?;

        let handoff = ssh
            .exec(&remote_prepare_upgrade_reload_command(
                &old_info.data_dir,
                &owner,
            ))
            .await
            .map_err(|error| format!("Failed to prepare upgrade reload: {error}"))?;
        if !handoff.success() {
            return Err(format!(
                "Failed to prepare upgrade reload: {}",
                handoff.combined().trim()
            ));
        }
        reload_handoff_data_dir = Some(old_info.data_dir.clone());

        let _t = output::timed(&format!(
            "Reload server (pid: {old_pid}) + wait for new process"
        ));
        ssh.tako_reload()
            .await
            .map_err(|e| format!("Reload failed: {e}"))?;
        let info =
            wait_for_primary_ready(ssh, UPGRADE_SOCKET_WAIT_TIMEOUT, old_pid, name, force).await?;
        rollback_from_pid = Some(info.pid);
        tracing::debug!("New server process ready (pid: {})", info.pid);

        check_remote_protocol_compatibility(ssh, &info.data_dir, force).await?;

        refresh_upgrade_companions(ssh).await?;

        exit_upgrade_mode(&owner, |cmd| ssh.maintenance_rpc(cmd, force))
            .await
            .map_err(|error| format!("Failed to exit upgrading mode: {error}"))?;
        upgrade_mode_entered = false;

        let version = ssh.tako_version().await.ok().flatten();
        tracing::debug!("Upgraded (version: {version:?})");

        if let Err(e) = ssh.exec(&remote_cleanup_previous_binary_command()).await {
            tracing::warn!("Failed to remove previous tako-server binary: {e}");
        }
        Ok(version)
    }
    .await;

    let mut rollback_error = None;
    if result.is_err() && binary_replaced {
        match ssh.exec(&remote_restore_previous_binary_command()).await {
            Ok(output) if output.success() => {
                tracing::warn!("Restored previous tako-server binary after failed upgrade");
                let reload_result = async {
                    ssh.tako_restart()
                        .await
                        .map_err(|error| format!("restart previous binary: {error}"))?;
                    refresh_upgrade_companions(ssh).await?;
                    if let Some(pid) = rollback_from_pid {
                        wait_for_primary_ready(ssh, UPGRADE_SOCKET_WAIT_TIMEOUT, pid, name, force)
                            .await
                            .map(|_| ())
                            .map_err(|error| format!("wait for previous binary: {error}"))?;
                    }
                    Ok::<(), String>(())
                }
                .await;
                match reload_result {
                    Ok(()) => upgrade_mode_entered = false,
                    Err(error) => {
                        tracing::warn!("Failed to restart previous tako-server binary: {error}");
                        rollback_error = Some(error);
                    }
                }
            }
            Ok(output) => {
                let error = format!("restore previous binary: {}", output.combined().trim());
                tracing::warn!("Failed to restore previous tako-server binary: {error}");
                rollback_error = Some(error);
            }
            Err(e) => {
                tracing::warn!("Failed to restore previous tako-server binary: {e}");
                rollback_error = Some(format!("restore previous binary: {e}"));
            }
        }
    }

    if result.is_err() && upgrade_mode_entered {
        release_after_failure(&owner, |cmd| ssh.maintenance_rpc(cmd, force)).await;
    }

    if let Some(data_dir) = reload_handoff_data_dir {
        match ssh
            .exec(&remote_cleanup_upgrade_reload_command(&data_dir))
            .await
        {
            Ok(output) if output.success() => {}
            Ok(output) => tracing::warn!(
                "Failed to remove upgrade reload marker: {}",
                output.combined().trim()
            ),
            Err(error) => tracing::warn!("Failed to remove upgrade reload marker: {error}"),
        }
    }

    match (result, rollback_error) {
        (Err(error), Some(rollback_error)) => {
            Err(format!("{error}; rollback failed: {rollback_error}"))
        }
        (result, _) => result,
    }
}

#[cfg(test)]
mod tests;
