#[cfg(target_os = "linux")]
pub(super) mod linux;
pub(super) mod local;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub(super) mod tls;

use crate::context::{Ctx, Ui};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

use super::*;

/// All resolved state needed to start a dev session.
pub(super) struct DevSession {
    pub config_key: String,
    pub config_path: PathBuf,
    pub project_dir: PathBuf,
    pub app_name: String,
    pub variant: Option<String>,
    pub environment: String,
    pub runtime_name: String,
    pub domain: String,
    pub base_domain: Option<String>,
    pub primary_host: String,
    pub public_port: u16,
    pub public_url_port: u16,
    pub cfg: crate::config::TakoToml,
    pub cmd: Vec<String>,
    pub readiness_failure_hint: Option<String>,
    /// Command to spawn the workflow worker subprocess on demand. `None`
    /// when the project ships no configured workflows directory or the
    /// runtime doesn't support workflows.
    pub worker_command: Option<Vec<String>>,
    pub dev_hosts: Vec<String>,
    pub display_hosts: Vec<String>,
    pub env: HashMap<String, String>,
    pub secrets: HashMap<String, String>,
    pub interactive: bool,
}

pub(super) enum PrepareOutcome {
    Ready(Box<DevSession>),
    AlreadyConnected,
}

pub(super) fn attach_dev_ui(mode: tako_ui::OutputMode, stdin_tty: bool, stdout_tty: bool) -> bool {
    mode.is_pretty() && stdin_tty && stdout_tty
}

pub(super) async fn prepare(
    variant: Option<String>,
    tunnel: bool,
    restart: bool,
    command_override: Option<Vec<String>>,
    ctx: &Ctx,
    background: bool,
    environment: &str,
) -> Result<PrepareOutcome, Box<dyn std::error::Error>> {
    let public_port = 47831;
    let ui = ctx.ui;
    let context = crate::commands::project_context::resolve_existing(ctx.config())?;
    let config_key = super::shared::dev_config_key(&context.config_path, environment);
    let project_dir = context.project_dir.clone();
    let config_path = context.config_path.clone();
    let cfg = load_dev_tako_toml(&config_path)?;
    super::shared::validate_dev_environment(&cfg, environment)?;
    for warning in cfg.ignored_reserved_var_warnings() {
        crate::output::warning(&format!("Validation: {}", warning));
    }
    let eff_app_dir = project_dir.clone();
    let (runtime_adapter, build_preset, main) = if cfg.compose.is_some() {
        if command_override.is_some() || !cfg.dev.is_empty() {
            return Err("Compose development uses service commands from the Compose file; remove the dev command override".into());
        }
        (
            crate::build::BuildAdapter::Unknown,
            crate::build::BuildPreset {
                name: "compose".into(),
                ..Default::default()
            },
            String::new(),
        )
    } else if uses_explicit_command_without_runtime_preset(
        &eff_app_dir,
        &cfg,
        command_override.as_deref(),
    )? {
        let main = resolve_explicit_dev_main(&eff_app_dir, &cfg, command_override.as_deref())?;
        (
            crate::build::BuildAdapter::Unknown,
            crate::build::BuildPreset {
                name: "command".into(),
                ..Default::default()
            },
            main,
        )
    } else {
        let preset_ref = resolve_dev_preset_ref(&eff_app_dir, &cfg)?;
        let runtime_adapter = resolve_effective_dev_build_adapter(&eff_app_dir, &cfg, &preset_ref)
            .map_err(|e| format!("Failed to resolve runtime adapter: {}", e))?;
        let (mut build_preset, _) = crate::build::load_dev_build_preset(&preset_ref)
            .await
            .map_err(|e| format!("Failed to resolve build preset '{}': {}", preset_ref, e))?;
        apply_adapter_base_runtime_defaults(&mut build_preset, runtime_adapter)
            .map_err(|e| format!("Failed to apply runtime defaults to preset: {}", e))?;
        let main = if runtime_adapter == crate::build::BuildAdapter::Rust && cfg.main.is_none() {
            // The image's fallback name ("app") is not a Cargo target. Let
            // Cargo handle discovery when we cannot infer a single binary.
            runtime_adapter
                .infer_main_entrypoint_for(&eff_app_dir, &cfg)
                .unwrap_or_default()
        } else {
            crate::commands::deploy::resolve_deploy_main(
                &eff_app_dir,
                runtime_adapter,
                &cfg,
                build_preset.main.as_deref(),
            )
            .map_err(|e| format!("Failed to resolve deploy entrypoint: {}", e))?
        };

        (runtime_adapter, build_preset, main)
    };

    if runtime_adapter.preset_group() == PresetGroup::Js {
        js::write_generated_files_with_schemas(
            &project_dir,
            runtime_adapter,
            &cfg,
            Some(environment),
            false,
        )
        .map_err(|error| error.to_string())?;
    }

    let runtime_name = build_preset.name.clone();

    let base_name = resolve_app_name_from_config_path(&config_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    let base_name = if environment == "development" {
        base_name
    } else {
        format!("{base_name}-{environment}")
    };
    let base_name = bounded_dev_name(&base_name);
    let app_name = if let Some(ref v) = variant {
        format!("{base_name}-{v}")
    } else {
        base_name.clone()
    };

    let existing_apps = try_list_registered_app_names().await;
    let app_name = disambiguate_app_name(&app_name, &config_key, &existing_apps);

    let existing_info = crate::dev_server_client::info().await.ok();
    // Preserve a running daemon's local routes when adding a tunnel to an app.
    let local_routes = !tunnel
        || existing_info
            .as_ref()
            .and_then(|info| info["info"]["local_dns_enabled"].as_bool())
            .unwrap_or_else(local_routing_configured);
    let (ca_changed, short_domain_active) = if tunnel {
        #[cfg(target_os = "macos")]
        let short = !local_routes || macos::short_dns_resolver_configured(LOCAL_DNS_PORT);
        #[cfg(not(target_os = "macos"))]
        let short = true;
        (false, short)
    } else {
        prepare_local_routes(ui).await?
    };

    let domain = if short_domain_active {
        LocalCA::app_short_domain(&app_name)
    } else {
        LocalCA::app_domain(&app_name)
    };
    let base_domain = if variant.is_some() {
        if short_domain_active {
            Some(LocalCA::app_short_domain(&base_name))
        } else {
            Some(LocalCA::app_domain(&base_name))
        }
    } else {
        None
    };

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let public_url_port = if local_routes { 443 } else { public_port };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let public_url_port = public_port;

    let daemon_dns_ip = local_routes.then_some(if public_url_port == 443 {
        DEV_LOOPBACK_ADDR
    } else {
        "127.0.0.1"
    });
    let listen_addr = format!("127.0.0.1:{}", public_port);

    // Check if a dev server is already running and needs a restart.
    let protocol_mismatch = existing_info
        .as_ref()
        .is_some_and(|info| !crate::dev_server_client::current_protocol(info));
    if protocol_mismatch && !restart {
        return Err(crate::dev_server_client::DAEMON_UPGRADE_HINT.into());
    }
    let existing_listen = existing_info.as_ref().and_then(|v| {
        v.get("info")
            .and_then(|i| i.get("listen"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
    });
    let existing_advertised_ip = existing_info.as_ref().and_then(|v| {
        v.get("info")
            .and_then(|i| i.get("advertised_ip"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
    });
    let restart_for_listen =
        restart_required_for_requested_listen(existing_listen.as_deref(), &listen_addr);
    let restart_for_dns = existing_advertised_ip
        .as_deref()
        .map(|ip| ip != daemon_dns_ip.unwrap_or("127.0.0.1"))
        .unwrap_or(false);
    let restart_for_ca = ca_changed && existing_info.is_some();

    if protocol_mismatch || restart_for_listen || restart_for_dns || restart_for_ca {
        warn_restart_stops_apps(&config_key).await;
        crate::dev_server_client::stop_server().await?;
        wait_for_dev_server_stopped(&listen_addr).await;
    }

    let dev_hosts = compute_dev_hosts(
        &app_name,
        &cfg,
        &domain,
        base_domain.as_deref(),
        environment,
    )
    .map_err(|e| format!("invalid development routes: {}", e))?;
    let primary_host = dev_hosts
        .iter()
        .map(|h| h.split('/').next().unwrap_or(h))
        .find(|h| !h.starts_with("*."))
        .map(|h| h.to_string())
        .unwrap_or_else(|| domain.clone());

    let mut env = compute_dev_env(&cfg, environment);
    if runtime_adapter.preset_group() == PresetGroup::Js {
        env.insert("TAKO_APP_ROOT".to_string(), cfg.js_app_root().to_string());
    }
    inject_dev_allowed_hosts(&dev_hosts, &mut env);
    inject_dev_data_dir(&project_dir, &mut env, environment).map_err(|e| e.to_string())?;
    let secrets =
        inject_dev_secrets(&project_dir, &cfg, &mut env, environment).map_err(|e| e.to_string())?;

    let (cmd, readiness_failure_hint, worker_command) = if cfg.compose.is_some() {
        (Vec::new(), None, None)
    } else {
        let cmd = resolve_dev_run_command(
            &cfg,
            &build_preset,
            &main,
            runtime_adapter,
            has_explicit_dev_preset(&cfg),
            &project_dir,
            command_override.as_deref(),
        )
        .map_err(|e| format!("Invalid dev start command: {}", e))?;
        let readiness_failure_hint = readiness_failure_hint_for_dev_command(&cmd);
        let worker_command =
            resolve_dev_worker_command(&project_dir, cfg.js_app_root(), runtime_adapter);

        (cmd, readiness_failure_hint, worker_command)
    };

    // Start (or connect to) the dev server daemon.
    if let Err(e) = crate::dev_server_client::ensure_running(&listen_addr, daemon_dns_ip).await {
        return Err(format!("dev server failed to start: {}", e).into());
    }

    // Probe the HTTPS endpoint; auto-repair the dev proxy on failure.
    if !tunnel && public_url_port == 443 {
        let Ok(loopback_ip) = DEV_LOOPBACK_ADDR.parse::<std::net::Ipv4Addr>() else {
            return Err(format!("Invalid loopback address: {DEV_LOOPBACK_ADDR}").into());
        };
        let probe_host = local_https_probe_host(&primary_host);
        let mut probe_result = wait_for_https_host_reachable_via_ip(
            probe_host,
            loopback_ip,
            443,
            LOCALHOST_443_HTTPS_PROBE_ATTEMPTS,
            LOCALHOST_443_HTTPS_PROBE_TIMEOUT_MS,
            LOCALHOST_443_HTTPS_PROBE_RETRY_DELAY_MS,
        )
        .await;

        if probe_result.is_err() {
            probe_result = repair_https_probe(
                ui,
                &listen_addr,
                DEV_LOOPBACK_ADDR,
                probe_host,
                loopback_ip,
                &config_key,
            )
            .await;
        }

        if let Err(ref loopback_error) = probe_result {
            crate::output::error(&format!(
                "Local HTTPS endpoint unreachable at https://{probe_host}/ ({loopback_error})"
            ));
        }
    }

    let display_hosts = if local_routes {
        compute_display_routes(&cfg, &domain, base_domain.as_deref(), environment)
    } else {
        Vec::new()
    };

    // If the app is already running under this config, connect as a client
    // unless --restart asked for a hard process restart.
    let interactive = !background
        && attach_dev_ui(
            ui.mode,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        );
    if !restart
        && let Ok(apps) = crate::dev_server_client::list_registered_apps().await
        && let Some(existing) = apps.iter().find(|a| a.config_path == config_key)
        && existing.status.as_str() == "running"
    {
        let (url, tunnel_url) = if tunnel {
            let url = crate::dev_server_client::enable_tunnel(&config_key).await?;
            (url.clone(), Some(url))
        } else {
            (
                dev_url(
                    existing.hosts.first().unwrap_or(&primary_host),
                    public_url_port,
                ),
                existing.tunnel_url.clone(),
            )
        };
        if background {
            super::runner::emit_background_ready(ui, &app_name, &url, &display_hosts);
            return Ok(PrepareOutcome::AlreadyConnected);
        }
        let session = ConnectedDevClient {
            config_key: config_key.clone(),
            config_path: config_path.clone(),
            project_dir: project_dir.clone(),
            url,
            pid: existing.pid,
            tunnel_url,
        };
        run_connected_dev_client(ui, &app_name, interactive, session, display_hosts).await?;
        return Ok(PrepareOutcome::AlreadyConnected);
    }

    Ok(PrepareOutcome::Ready(Box::new(DevSession {
        config_key,
        config_path,
        project_dir,
        app_name,
        variant,
        environment: environment.to_string(),
        runtime_name,
        domain,
        base_domain,
        primary_host,
        public_port,
        public_url_port,
        cfg,
        cmd,
        readiness_failure_hint,
        worker_command,
        dev_hosts,
        display_hosts,
        env,
        secrets,
        interactive,
    })))
}

/// Check for existing host routing without installing or repairing anything.
fn local_routing_configured() -> bool {
    #[cfg(target_os = "linux")]
    {
        let status = linux::status();
        status.loopback_alias && status.dns_configured
    }
    #[cfg(target_os = "macos")]
    {
        macos::local_dns_resolver_values().is_some() && macos::status().https_ready
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    false
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn confirm_sudo_setup(ui: Ui, items: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    crate::output::warning("sudo access required");
    ui.line("Tako needs this to set up your development environment:");
    for item in items {
        ui.line(&format!("- {item}"));
    }
    ui.blank_line();

    let status = std::process::Command::new("sudo")
        .arg("-v")
        .status()
        .map_err(|e| -> Box<dyn std::error::Error> { format!("failed to run sudo: {e}").into() })?;
    if !status.success() {
        return Err(crate::output::silent_exit_error().into());
    }

    Ok(())
}

async fn prepare_local_routes(ui: Ui) -> Result<(bool, bool), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    macos::explain_pending_sudo_setup(ui, LOCAL_DNS_PORT)?;
    #[cfg(target_os = "linux")]
    linux::explain_pending_sudo_setup(ui)?;
    let ca = setup_local_ca(ui).await?;
    let short = ensure_local_dns_resolver_configured(ui, LOCAL_DNS_PORT)?;
    #[cfg(target_os = "macos")]
    macos::ensure_installed(ui)?;
    #[cfg(target_os = "linux")]
    linux::ensure_installed(ui)?;
    Ok((record_dev_ca_fingerprint(&ca)?, short))
}

/// The daemon keeps app commands and env in memory only, so a restart stops
/// every other dev app until its project runs `tako dev` again.
async fn warn_restart_stops_apps(config_key: &str) {
    let Ok(apps) = crate::dev_server_client::list_registered_apps().await else {
        return;
    };
    if let Some(message) = restart_stops_apps_message(&apps, config_key) {
        crate::output::warning(&message);
    }
}

pub(super) fn restart_stops_apps_message(
    apps: &[crate::dev_server_client::RegisteredAppInfo],
    config_key: &str,
) -> Option<String> {
    let names: Vec<&str> = apps
        .iter()
        .filter(|app| app.config_path != config_key && app.status != "stopped")
        .map(|app| app.app_name.as_str())
        .collect();
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "Restarting the dev server stops {}; run `tako dev` in {} to start {} again",
        names.join(", "),
        if names.len() == 1 {
            "its project"
        } else {
            "their projects"
        },
        if names.len() == 1 { "it" } else { "them" },
    ))
}

pub(super) async fn wait_for_dev_server_stopped(listen_addr: &str) {
    let socket_path = crate::paths::tako_data_dir()
        .ok()
        .map(|dir| dir.join("dev-server.sock"));
    wait_for_dev_server_stopped_with_socket_path(listen_addr, socket_path.as_deref()).await;
}

pub(super) async fn wait_for_dev_server_stopped_with_socket_path(
    listen_addr: &str,
    socket_path: Option<&std::path::Path>,
) {
    for _ in 0..40 {
        let info_available = crate::dev_server_client::info().await.is_ok();
        let socket_still_exists = socket_path.is_some_and(|path| path.exists());
        if !info_available && !socket_still_exists {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if let Some(port_str) = listen_addr.rsplit(':').next()
        && let Ok(port) = port_str.parse::<u16>()
    {
        for _ in 0..20 {
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Diagnose why the HTTPS probe failed, fix what's broken, and retry.
///
/// Checklist:
///   1. Dev proxy installed & listening? → ensure_installed
///   2. Dev server responding?           → restart dev server
async fn repair_https_probe(
    ui: Ui,
    listen_addr: &str,
    dns_ip: &str,
    probe_host: &str,
    loopback_ip: std::net::Ipv4Addr,
    config_key: &str,
) -> Result<(), String> {
    // 1. Dev proxy
    #[cfg(target_os = "macos")]
    {
        let status = macos::status();
        if !status.https_ready || !status.http_ready || !status.installed {
            let _ = macos::ensure_installed(ui);
        }
    }
    #[cfg(target_os = "linux")]
    let _ = linux::ensure_installed(ui);

    // 2. Dev server — restart to pick up any config/cert changes
    warn_restart_stops_apps(config_key).await;
    let _ = crate::dev_server_client::stop_server().await;
    wait_for_dev_server_stopped(listen_addr).await;
    let _ = crate::dev_server_client::ensure_running(listen_addr, Some(dns_ip)).await;

    // Retry
    wait_for_https_host_reachable_via_ip(
        probe_host,
        loopback_ip,
        443,
        LOCALHOST_443_HTTPS_PROBE_ATTEMPTS,
        LOCALHOST_443_HTTPS_PROBE_TIMEOUT_MS,
        LOCALHOST_443_HTTPS_PROBE_RETRY_DELAY_MS,
    )
    .await
}
