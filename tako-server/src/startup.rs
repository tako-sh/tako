use crate::boot::{read_server_config, should_signal_parent_on_ready};
use crate::identity::load_or_create_server_identity;
use crate::metrics;
use crate::proxy::{self, ProxyConfig};
use crate::socket::SocketServer;
use crate::tls::{CertManager, CertManagerConfig, ChallengeTokens};
use crate::{Args, ServerRuntimeConfig, ServerState};
#[cfg(unix)]
use pingora_core::server::RunArgs;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Runtime;

mod acme;
mod cloudflare;
mod data_dir;
#[cfg(target_os = "linux")]
mod native_promotion;
mod signals;
mod standby;
mod tasks;

use acme::{AcmeInitConfig, init_acme_client, spawn_certificate_renewals};
use cloudflare::spawn_cloudflare_ip_refresh;
pub(crate) use data_dir::prepare_data_dir;
use signals::{TakoShutdownSignalWatch, spawn_reload_signal_handlers};
use standby::{StandbyPromotionConfig, spawn_standby_monitor};
use tasks::{
    spawn_health_monitoring, spawn_idle_monitoring, spawn_instance_event_bridge,
    spawn_instance_reconcile, spawn_management_socket, spawn_workflow_retries,
};

pub(crate) fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let rt = Runtime::new()?;
    let exe = std::env::current_exe().ok();

    let socket = args.socket.clone().unwrap_or_else(|| {
        if cfg!(debug_assertions)
            && let Some(exe) = &exe
            && let Some(p) = crate::paths::debug_default_socket_from_exe(exe)
        {
            return p.to_string_lossy().to_string();
        }
        "/var/run/tako/tako.sock".to_string()
    });

    let data_dir_str = args.data_dir.clone().unwrap_or_else(|| {
        if cfg!(debug_assertions)
            && let Some(exe) = &exe
            && let Some(p) = crate::paths::debug_default_data_dir_from_exe(exe)
        {
            return p.to_string_lossy().to_string();
        }
        "/var/lib/tako".to_string()
    });

    let standby = args.standby;

    tracing::info!("Tako Server v{}", crate::server_version());
    if standby {
        tracing::info!("Mode: standby");
    }
    tracing::info!("Socket: {}", socket);
    tracing::info!("HTTP port: {}", args.http_port);
    tracing::info!("HTTPS port: {}", args.https_port);
    tracing::info!("Data directory: {}", data_dir_str);

    let data_dir = PathBuf::from(&data_dir_str);
    prepare_data_dir(&data_dir)?;
    #[cfg(target_os = "linux")]
    native_promotion::guard_promotion_startup(&data_dir)?;
    let server_identity = if standby {
        None
    } else {
        Some(
            load_or_create_server_identity(&data_dir)
                .map_err(|e| format!("Failed to load server identity: {e}"))?
                .fingerprint,
        )
    };

    if let Some(parent) = PathBuf::from(&socket).parent() {
        std::fs::create_dir_all(parent)?;
    }

    let cert_dir = data_dir.join("certs");
    let acme_dir = data_dir.join("acme");
    std::fs::create_dir_all(&cert_dir)?;
    std::fs::create_dir_all(&acme_dir)?;

    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: cert_dir.clone(),
        ..Default::default()
    }));
    if let Err(e) = cert_manager.init() {
        tracing::warn!("Failed to initialize certificate manager: {}", e);
    }
    let native_control =
        crate::native_control::NativeControl::load(&data_dir, &cert_manager)?.map(Arc::new);
    let native_channels = crate::server_state::native_channel_client(&data_dir)?;
    let native_config = native_control
        .as_ref()
        .map(|_| tako_network::NodeConfig::load(&data_dir))
        .transpose()?;
    if let Some(config) = &native_config {
        crate::compose_runtime::configure_native_network(config, &data_dir)?;
    }

    let (_socket_server, socket_listener) = if standby {
        (None, None)
    } else {
        let server = SocketServer::new(&socket);
        let listener = server
            .bind()
            .map_err(|e| format!("Failed to bind management socket: {e}"))?;
        (Some(server), Some(listener))
    };

    let server_config = read_server_config(&data_dir);
    let trusted_proxy_config = match server_config.trusted_proxy.as_ref() {
        Some(config) => proxy::TrustedProxyConfig::from_raw(
            config.proxy_protocol,
            &config.trusted_cidrs,
            &config.client_ip_headers,
        )?,
        None => proxy::TrustedProxyConfig::default(),
    };
    let challenge_tokens: ChallengeTokens = Arc::new(parking_lot::RwLock::new(HashMap::new()));

    let acme_client = init_acme_client(
        &rt,
        AcmeInitConfig {
            standby,
            acme_staging: args.acme_staging,
            acme_email: server_config.acme_email.clone(),
            no_acme: args.no_acme,
            account_dir: acme_dir,
            cert_manager: cert_manager.clone(),
            challenge_tokens: challenge_tokens.clone(),
        },
    );

    let runtime = ServerRuntimeConfig {
        pid: std::process::id(),
        process_started_at_unix_secs: Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or_default(),
        ),
        socket: socket.clone(),
        data_dir: data_dir.clone(),
        http_port: args.http_port,
        https_port: args.https_port,
        no_acme: args.no_acme,
        acme_staging: args.acme_staging,
        renewal_interval_hours: args.renewal_interval_hours,
        standby,
        metrics_port: if args.metrics_port == 0 {
            None
        } else {
            Some(args.metrics_port)
        },
        server_name: server_config.server_name.or_else(|| {
            hostname::get()
                .ok()
                .and_then(|h| h.into_string().ok())
                .filter(|h| !h.is_empty())
        }),
        network_member_name: native_config.as_ref().and_then(|config| {
            config
                .bootstrap
                .members
                .iter()
                .find(|member| member.device_id == config.server_id)
                .map(|member| member.request.name.to_string())
        }),
        server_identity,
    };

    #[cfg(target_os = "linux")]
    let native_handoff = if native_config.is_some() && !standby {
        Some(
            rt.block_on(crate::native_management_ownership::PrimaryHandoff::claim(
                &data_dir,
                Duration::from_secs(120),
            ))?,
        )
    } else {
        None
    };

    #[cfg(target_os = "linux")]
    native_promotion::guard_promotion_startup(&data_dir)?;
    let challenge_tokens_for_promote = challenge_tokens.clone();
    #[cfg(target_os = "linux")]
    let promotion_child = native_promotion::is_promotion_child();
    #[cfg(not(target_os = "linux"))]
    let promotion_child = false;
    let reload_owner = if promotion_child {
        None
    } else {
        take_upgrade_reload_owner(&data_dir)?
    };
    let reload_owner = if should_signal_parent_on_ready() {
        reload_owner.as_deref()
    } else {
        None
    };
    // Only a normal start while no other server process (such as a hot
    // standby) serves this data directory removes what interrupted release
    // uploads left. A standby, an upgrade reload and a promotion child never
    // do.
    let (recovery_mode, recovery_lease) = startup_recovery_mode(
        &data_dir,
        if standby {
            crate::operations::RecoveryMode::Standby
        } else if promotion_child || reload_owner.is_some() {
            crate::operations::RecoveryMode::Successor
        } else {
            crate::operations::RecoveryMode::Primary
        },
    );
    crate::operations::sweep_release_staging_dirs(&data_dir, recovery_mode);
    crate::operations::sweep_retired_archive_state(&data_dir, recovery_mode);
    // This process takes its own shared lease below.
    drop(recovery_lease);
    let state = Arc::new(if let Some(reload_owner) = reload_owner {
        ServerState::new_with_runtime_for_reload(
            data_dir.clone(),
            cert_manager.clone(),
            acme_client.clone(),
            challenge_tokens,
            runtime,
            reload_owner,
        )?
    } else {
        ServerState::new_with_runtime(
            data_dir.clone(),
            cert_manager.clone(),
            acme_client.clone(),
            challenge_tokens,
            runtime,
        )?
    });
    // Apps restored below reach their databases as soon as they start.
    if !standby {
        #[cfg(target_os = "linux")]
        if let Some(config) = &native_config {
            crate::native_proxy::NativeProxy::start_relay(&rt, config, &data_dir)?;
        }
        let server_id = native_config
            .as_ref()
            .map(|config| config.server_id.to_string());
        if let Err(error) = rt.block_on(state.open_databases(server_id)) {
            tracing::error!(%error, "Failed to open hosted databases");
        }
    }
    let native_services = native_config
        .as_ref()
        .map(|config| {
            crate::native_proxy::NativeProxy::start(&rt, state.clone(), config, state.drain_flag())
        })
        .transpose()?;
    if !standby && let (Some(config), Some(proxy)) = (&native_config, &native_services) {
        // An immutable admission order keeps later and partitioned joiners
        // from founding a second group when the first server is unreachable.
        let first = config
            .bootstrap
            .members
            .iter()
            .filter(|m| matches!(m.kind, tako_network::MemberKind::Server(_)))
            .min_by_key(|m| (m.sequence, &m.device_id))
            .ok_or("missing broker seed identity")?;
        let id = tako_broker::node_id(&config.server_id.to_string()).map_err(|e| e.to_string())?;
        let proxy = proxy.clone();
        let _entered = rt.enter();
        state
            .databases
            .brokers
            .start(
                config.network_dir(&data_dir).join("broker"),
                config.network.id.to_string(),
                id,
                proxy.address.into(),
                first.device_id == config.server_id,
                Arc::new(move || proxy.broker_peers()),
            )
            .map_err(|e| e.to_string())?;
        state.start_release_publication();
    }
    if let Err(e) = rt.block_on(async {
        let _guard = state.management_lock.lock().await;
        crate::drain_observer::spawn(&rt, state.clone());
        state.ensure_internal_socket_started()?;
        // One app that cannot start must not keep the server, and so every
        // other app and the management API, down: it stays in the error
        // state with its last error until a deploy or start fixes it.
        state.restore_at_startup(recovery_mode).await
    }) {
        tracing::error!("Failed to restore server state: {}", e);
        return Err(e.into());
    }

    let cloudflare_ips = proxy::CloudflareIpRanges::default();
    tracing::info!(
        cidrs = cloudflare_ips.count(),
        "Loaded static Cloudflare IP ranges"
    );
    let cloudflare_ip_cache_path = data_dir.join("cloudflare-ips.json");
    if cloudflare_ip_cache_path.exists() {
        match cloudflare_ips.load_cache_file(&cloudflare_ip_cache_path) {
            Ok(()) => {
                tracing::info!(
                    cidrs = cloudflare_ips.count(),
                    path = %cloudflare_ip_cache_path.display(),
                    "Loaded cached Cloudflare IP ranges"
                );
            }
            Err(error) => {
                tracing::warn!(
                    path = %cloudflare_ip_cache_path.display(),
                    "Cloudflare IP range cache ignored: {error}"
                );
            }
        }
    }
    spawn_instance_event_bridge(&rt, state.clone());
    spawn_health_monitoring(&rt, state.clone());
    spawn_instance_reconcile(&rt, state.clone());
    spawn_workflow_retries(&rt, state.clone());
    spawn_idle_monitoring(&rt, state.clone());
    spawn_certificate_renewals(&rt, state.clone(), args.renewal_interval_hours);
    spawn_management_socket(&rt, state.clone(), socket_listener);
    if !standby {
        let database_network = native_config
            .as_ref()
            .zip(native_services.as_ref())
            .map(|(config, proxy)| (config.server_id.to_string(), proxy.clone()));
        if let Err(error) = rt.block_on(state.start_databases(database_network)) {
            tracing::error!(%error, "Failed to start hosted databases");
        }
        #[cfg(target_os = "linux")]
        if let Some(handoff) = native_handoff {
            let management = rt.block_on(crate::native_management_listener::prepare(
                data_dir.clone(),
                state.clone(),
                handoff,
            ))?;
            rt.spawn(async move {
                if let Err(error) = management.run().await {
                    tracing::error!(%error, "Native management listener stopped");
                }
            });
        }
    }

    if standby {
        spawn_standby_monitor(
            &rt,
            StandbyPromotionConfig {
                socket_path: socket.clone(),
                state: state.clone(),
                cert_manager: cert_manager.clone(),
                acme_staging: args.acme_staging,
                acme_email: server_config.acme_email.clone(),
                no_acme: args.no_acme,
                renewal_interval_hours: args.renewal_interval_hours,
                data_dir: data_dir.clone(),
                challenge_tokens: challenge_tokens_for_promote.clone(),
            },
        );
    }

    let proxy_config = ProxyConfig {
        http_port: args.http_port,
        https_port: args.https_port,
        enable_https: true,
        cert_dir,
        redirect_http_to_https: true,
        response_cache: crate::proxy::ResponseCache::for_server(
            args.http_cache_mib,
            crate::host_stats::memory().map(|memory| memory.total_bytes),
        ),
        metrics_port: if args.metrics_port == 0 {
            None
        } else {
            Some(args.metrics_port)
        },
        trusted_proxy: trusted_proxy_config,
    };

    tracing::info!("Starting HTTP proxy on port {}", args.http_port);
    if proxy_config.enable_https {
        tracing::info!("HTTPS enabled on port {}", args.https_port);
    }

    spawn_reload_signal_handlers(&rt, exe);

    metrics::init(state.runtime_config().server_name.as_deref());
    if args.metrics_port != 0 {
        tako_workflows::monitoring::register(
            &state.workflows,
            metrics::server(),
            prometheus::default_registry(),
        )?;
    }
    spawn_cloudflare_ip_refresh(
        &rt,
        cloudflare_ips.clone(),
        cloudflare_ip_cache_path,
        state.routes(),
    );

    let server = proxy::build_server_with_acme(proxy::ServerBuildConfig {
        draining: state.drain_flag(),
        spawn_gate: state.spawn_gate.clone(),
        proxy_requests: state.proxy_requests.clone(),
        native_control,
        native_channels,
        native_services,
        lb: state.load_balancer(),
        routes: state.routes(),
        config: proxy_config,
        acme_tokens: Some(challenge_tokens_for_promote),
        cert_manager: Some(cert_manager),
        cold_start: state.cold_start(),
        cloudflare_ips,
        channel_target: {
            let store = state.state_store.clone();
            Arc::new(move |app: &str| crate::channels::ChannelTarget::for_app(&store, app))
        },
        direct_channel_stores: state.direct_channel_stores.clone(),
        channel_credentials_generation: state.channel_credentials_generation.clone(),
        channel_registry: state.channel_registry.clone(),
    })?;

    let apps = state.project_manager();
    server.run(RunArgs {
        shutdown_signal: Box::new(TakoShutdownSignalWatch::new(state)),
    });
    rt.block_on(apps.shutdown_all());

    Ok(())
}

/// What startup cleanup may do. A normal start removes what interrupted
/// work left only while no other server process serves this data directory:
/// each holds a shared drain activity lease, a hot standby included, whose
/// app instances use the same releases. The returned exclusive lease keeps
/// any from starting to serve until cleanup is done.
fn startup_recovery_mode(
    data_dir: &std::path::Path,
    mode: crate::operations::RecoveryMode,
) -> (
    crate::operations::RecoveryMode,
    Option<crate::state_store::DrainLease>,
) {
    use crate::operations::RecoveryMode;
    if mode != RecoveryMode::Primary {
        return (mode, None);
    }
    match crate::state_store::DrainLease::try_exclusive_in(data_dir) {
        Ok(Some(lease)) => (mode, Some(lease)),
        Ok(None) => {
            tracing::warn!(
                "Another server process serves this data directory; this start leaves interrupted release uploads in place"
            );
            (RecoveryMode::Successor, None)
        }
        Err(error) => {
            tracing::error!(
                "Cannot tell whether another server process serves this data directory ({error}); this start leaves interrupted release uploads in place"
            );
            (RecoveryMode::Successor, None)
        }
    }
}

fn take_upgrade_reload_owner(data_dir: &std::path::Path) -> std::io::Result<Option<String>> {
    let marker_path = data_dir.join(tako_core::UPGRADE_RELOAD_MARKER_FILE);
    let owner = match std::fs::read_to_string(&marker_path) {
        Ok(owner) => owner,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    std::fs::remove_file(marker_path)?;
    let owner = owner.trim();
    if owner.is_empty() {
        Ok(None)
    } else {
        Ok(Some(owner.to_string()))
    }
}

#[cfg(all(test, unix))]
mod tests;
