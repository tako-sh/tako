use crate::boot::read_server_config;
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
mod tasks;

use acme::{AcmeInitConfig, init_acme_client, spawn_certificate_renewals};
use cloudflare::spawn_cloudflare_ip_refresh;
pub(crate) use data_dir::prepare_data_dir;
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

    tracing::info!("Tako Server v{}", crate::server_version());
    tracing::info!("Socket: {}", socket);
    tracing::info!("HTTP port: {}", args.http_port);
    tracing::info!("HTTPS port: {}", args.https_port);
    tracing::info!("Data directory: {}", data_dir_str);

    let data_dir = PathBuf::from(&data_dir_str);
    prepare_data_dir(&data_dir)?;
    // Hold ownership before binding either Unix socket. A second agent
    // must fail before it can replace a live listener or reset upgrade state.
    let _ownership = claim_node(&data_dir)?;
    let server_identity = Some(
        load_or_create_server_identity(&data_dir)
            .map_err(|e| format!("Failed to load server identity: {e}"))?
            .fingerprint,
    );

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
    let native_config = native_control
        .as_ref()
        .map(|_| tako_network::NodeConfig::load(&data_dir))
        .transpose()?;
    if let Some(config) = &native_config {
        crate::compose_runtime::configure_native_network(config, &data_dir)?;
    }

    let server = SocketServer::new(&socket);
    let socket_listener = server
        .bind()
        .map_err(|e| format!("Failed to bind management socket: {e}"))?;

    let server_config = read_server_config(&data_dir);
    let challenge_tokens: ChallengeTokens = Arc::new(parking_lot::RwLock::new(HashMap::new()));

    let acme_client = init_acme_client(
        &rt,
        AcmeInitConfig {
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
    let native_handoff = if native_config.is_some() {
        Some(
            rt.block_on(crate::native_management_ownership::PrimaryHandoff::claim(
                &data_dir,
                Duration::from_secs(120),
            ))?,
        )
    } else {
        None
    };

    let (recovery_mode, recovery_lease) = startup_recovery_mode(&data_dir);
    crate::operations::sweep_release_staging_dirs(&data_dir, recovery_mode);
    crate::operations::sweep_retired_archive_state(&data_dir, recovery_mode);
    // This process takes its own shared lease below.
    drop(recovery_lease);
    let state = Arc::new(ServerState::new_with_runtime(
        data_dir.clone(),
        cert_manager,
        acme_client,
        challenge_tokens,
        runtime,
    )?);
    // Apps restored below reach their databases as soon as they start.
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
    let native_services = native_config
        .as_ref()
        .map(|config| {
            crate::native_proxy::NativeProxy::start(&rt, state.clone(), config, state.drain_flag())
        })
        .transpose()?;
    if let (Some(config), Some(proxy)) = (&native_config, &native_services) {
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
    let database_network = native_config
        .as_ref()
        .zip(native_services.as_ref())
        .map(|(config, proxy)| (config.server_id.to_string(), proxy.clone()));
    rt.block_on(state.start_databases(database_network))?;
    let prepared = rt.block_on(async {
        let _guard = state.management_lock.lock().await;
        crate::drain_observer::spawn(&rt, state.clone());
        state.ensure_internal_socket_started()?;
        let prepared = state.prepare_startup(recovery_mode).await?;
        // SDK sockets and SQL bindings must be usable by startup probes.
        // A surviving proxy keeps each HTTP route until its project has
        // been adopted, including replicas that scaled up from zero.
        state
            .recovering_routes
            .store(true, std::sync::atomic::Ordering::Release);
        crate::proxy_feed::listen(state.clone()).await?;
        #[cfg(target_os = "linux")]
        tako_socket::activation::ready();
        if prepared
            .iter()
            .any(|(app, _)| !app.config.read().databases.is_empty())
            && let Err(error) = state.proxy_progress.wait_for_bindings().await
        {
            tracing::warn!(%error, "Proxy has not confirmed restored SQL bindings");
        }
        let spawner = state.project_manager().spawner();
        spawner.begin_recovery(prepared.iter().map(|(app, _)| app.name()));
        state
            .recovering_routes
            .store(false, std::sync::atomic::Ordering::Release);
        Ok::<_, Box<dyn std::error::Error>>(prepared)
    })?;

    spawn_instance_event_bridge(&rt, state.clone());
    let restoring = state.clone();
    rt.spawn(async move {
        restoring.start_prepared_apps(prepared).await;
    });
    spawn_health_monitoring(&rt, state.clone());
    spawn_instance_reconcile(&rt, state.clone());
    spawn_workflow_retries(&rt, state.clone());
    spawn_idle_monitoring(&rt, state.clone());
    spawn_certificate_renewals(&rt, state.clone(), args.renewal_interval_hours);
    spawn_management_socket(&rt, state.clone(), socket_listener, native_config.as_ref());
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

    metrics::init(state.runtime_config().server_name.as_deref());
    rt.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        if native_config.is_some()
            && std::env::var_os("TAKO_SYSTEM_SERVICES").is_some()
            && let Err(error) = crate::rollout::start(state.clone())
        {
            tracing::warn!(%error,"Automatic updates unavailable");
        }
        let dir = state.runtime_config().data_dir.clone();
        let brokers = state.databases.brokers.clone();
        crate::supervision::watchdog(move || {
            let dir = dir.clone();
            let progressing = brokers.progressing();
            async move { progressing && crate::proxy_feed::probe(&dir).await.unwrap_or(false) }
        });
        crate::supervision::notify("READY=1")?;
        tokio::select! {
            _ = term.recv() => (),
            _ = interrupt.recv() => (),
        }
        let _ = crate::supervision::notify("STOPPING=1");
        // The OCI controller and proxy keep their own lifetimes.
        state.shutdown_runtime().await;
        Ok(())
    })
}

pub(super) fn proxy(args: crate::ProxyArgs) -> Result<(), Box<dyn std::error::Error>> {
    let rt = Runtime::new()?;
    let data_dir = args.data_dir;
    let view = crate::proxy_feed::View::new(&data_dir);
    let cert_dir = data_dir.join("certs");
    let cert_manager = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: cert_dir.clone(),
        ..Default::default()
    }));
    cert_manager.init()?;
    let native_control =
        crate::native_control::NativeControl::load(&data_dir, &cert_manager)?.map(Arc::new);
    let native_channels = crate::server_state::native_channel_client(&data_dir)?;
    let native_services = if native_control.is_some() {
        Some(crate::native_proxy::NativeProxy::observe(
            &rt,
            &tako_network::NodeConfig::load(&data_dir)?,
            &data_dir,
        )?)
    } else {
        None
    };
    rt.block_on(async {
        view.subscribe().await?;
        view.sql.listen(native_services.clone())?;
        view.wait_for_routes().await;
        Ok::<(), std::io::Error>(())
    })?;
    let server_config = read_server_config(&data_dir);
    let trusted_proxy_config = match server_config.trusted_proxy.as_ref() {
        Some(config) => proxy::TrustedProxyConfig::from_raw(
            config.proxy_protocol,
            &config.trusted_cidrs,
            &config.client_ip_headers,
        )?,
        None => proxy::TrustedProxyConfig::default(),
    };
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

    metrics::init(server_config.server_name.as_deref());
    spawn_cloudflare_ip_refresh(
        &rt,
        cloudflare_ips.clone(),
        cloudflare_ip_cache_path,
        view.routes.clone(),
    );
    let certificates = cert_manager.clone();
    rt.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if let Err(error) = certificates.init() {
                tracing::warn!(%error, "Certificate refresh failed");
            }
        }
    });
    let replay = data_dir.join("replay.sock");
    let watchdog_routes = view.routes.clone();
    let direct = !proxy_config.trusted_proxy.proxy_protocol;
    let requests = view.requests.clone();
    let server = proxy::build_server_with_acme(proxy::ServerBuildConfig {
        draining: view.draining,
        spawn_gate: Default::default(),
        proxy_requests: requests.clone(),
        native_control,
        native_channels,
        native_services,
        lb: view.lb,
        routes: view.routes,
        config: proxy_config,
        acme_tokens: Some(view.challenges),
        cert_manager: Some(cert_manager),
        cold_start: Arc::new(crate::scaling::ColdStartManager::new(Default::default())),
        cloudflare_ips,
        channel_target: Arc::new(move |app| {
            crate::native_channel_client::app_scope(app)?;
            Ok(crate::channels::ChannelTarget::Broker {
                socket: replay.clone(),
            })
        }),
        direct_channel_stores: Default::default(),
        channel_credentials_generation: view.generation,
        channel_registry: Arc::new(crate::channels::registry::ChannelRegistry::new()),
    })?;
    rt.block_on(async {
        crate::supervision::watchdog(move || {
            let routes = watchdog_routes.clone();
            async move {
                if !crate::boot::listener_progress().await || routes.try_read().is_none() {
                    return false;
                }
                // A mandatory PROXY protocol listener may deliberately refuse
                // loopback. Probe its Pingora executor and route table above.
                !direct || probe_http(args.http_port).await.is_ok()
            }
        });
        crate::activation::reload_handler(view.sql.clone())
    })?;
    server.run_with_drain(RunArgs::default(), || {
        view.sql.drain() && requests.active_count() == 0
    });
    Ok(())
}

async fn probe_http(port: u16) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut conn = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    conn.write_all(b"OPTIONS * HTTP/1.1\r\nHost: watchdog.invalid\r\nConnection: close\r\n\r\n")
        .await?;
    let mut header = [0; 8];
    conn.read_exact(&mut header).await?;
    if &header != b"HTTP/1.1" {
        return Err(std::io::Error::other("invalid local HTTP response"));
    }
    Ok(())
}

fn claim_node(data: &std::path::Path) -> std::io::Result<std::fs::File> {
    let dir = std::fs::File::open(data)?;
    dir.try_lock().map_err(|error| {
        std::io::Error::other(format!(
            "Cannot take exclusive ownership of {}: {error}",
            data.display()
        ))
    })?;
    Ok(dir)
}

/// Hold the activity lease through cleanup of interrupted work.
fn startup_recovery_mode(
    data_dir: &std::path::Path,
) -> (
    crate::operations::RecoveryMode,
    Option<crate::state_store::DrainLease>,
) {
    use crate::operations::RecoveryMode;
    match crate::state_store::DrainLease::try_exclusive_in(data_dir) {
        Ok(Some(lease)) => (RecoveryMode::Primary, Some(lease)),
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

#[cfg(all(test, unix))]
mod tests;
