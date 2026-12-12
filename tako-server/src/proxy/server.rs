use crate::lb::LoadBalancer;
use crate::proxy::proxy_protocol_service::{ProxyProtocolService, ProxyProtocolTlsAcceptor};
use crate::proxy::{ChannelTargetResolver, CloudflareIpRanges, ProxyConfig, RouteTable, TakoProxy};
use crate::scaling::ColdStartManager;
use crate::tls::{CertManager, ChallengeTokens, SelfSignedGenerator, create_sni_callbacks};
use parking_lot::RwLock;
use pingora_core::listeners::TcpSocketOptions;
use pingora_core::listeners::tls::TlsSettings;
use pingora_core::prelude::*;
use pingora_core::server::configuration::ServerConf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
mod connection_tests;
#[cfg(all(test, target_os = "linux"))]
mod runtime_benchmark;

#[derive(Clone)]
pub(crate) struct PublicListenerEndpoint {
    pub(crate) addr: String,
    pub(crate) options: TcpSocketOptions,
}

pub(crate) struct ServerBuildConfig {
    pub(crate) draining: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) spawn_gate: Arc<tokio::sync::RwLock<()>>,
    pub(crate) proxy_requests: Arc<crate::request_drain::RequestDrain>,
    pub(crate) native_control: Option<Arc<crate::native_control::NativeControl>>,
    pub(crate) native_channels: Option<crate::native_channels::Client>,
    pub(crate) native_services: Option<Arc<crate::native_proxy::NativeProxy>>,
    pub(crate) lb: Arc<LoadBalancer>,
    pub(crate) routes: Arc<RwLock<RouteTable>>,
    pub(crate) config: ProxyConfig,
    pub(crate) acme_tokens: Option<ChallengeTokens>,
    pub(crate) cert_manager: Option<Arc<CertManager>>,
    pub(crate) cold_start: Arc<ColdStartManager>,
    pub(crate) cloudflare_ips: CloudflareIpRanges,
    pub(crate) channel_target: ChannelTargetResolver,
    pub(crate) direct_channel_stores: Arc<crate::channels::DirectChannelStores>,
    pub(crate) channel_credentials_generation: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) channel_registry: Arc<crate::channels::registry::ChannelRegistry>,
}

/// Build and start the Pingora server with ACME and SNI support
pub(crate) fn build_server_with_acme(build: ServerBuildConfig) -> Result<Server> {
    let ServerBuildConfig {
        draining,
        spawn_gate,
        proxy_requests,
        native_control,
        native_channels,
        native_services,
        lb,
        routes,
        config,
        acme_tokens,
        cert_manager,
        cold_start,
        cloudflare_ips,
        channel_target,
        direct_channel_stores,
        channel_credentials_generation,
        channel_registry,
    } = build;

    if native_control.is_some() && config.trusted_proxy.proxy_protocol {
        return Err(Error::explain(
            ErrorType::InternalError,
            "Native network management requires direct TLS; a server-wide mandatory PROXY protocol listener cannot serve native clients",
        ));
    }
    #[cfg(target_os = "linux")]
    let private_endpoint = native_services
        .as_ref()
        .filter(|_| config.http_port != 80)
        .map(|services| format!("[{}]:80", services.address));
    #[cfg(target_os = "linux")]
    let relay_socket = native_services
        .as_ref()
        .and_then(|services| services.relay_socket());

    let mut server = Server::new_with_opt_and_conf(None, proxy_server_conf()?);
    server.bootstrap();

    let mut proxy = if let Some(tokens) = acme_tokens {
        TakoProxy::with_acme(
            lb,
            routes.clone(),
            config.clone(),
            tokens,
            cold_start,
            cloudflare_ips,
        )
    } else {
        TakoProxy::new(
            lb,
            routes.clone(),
            config.clone(),
            cold_start,
            cloudflare_ips,
        )
    };
    proxy.native_control = native_control;
    proxy.native_services = native_services;
    proxy.draining = draining;
    proxy.spawn_gate = spawn_gate;
    proxy.proxy_requests = proxy_requests;
    if let Some(client) = native_channels {
        proxy.set_native_channel_client(client.with_target_resolver(channel_target.clone()));
    }
    proxy.set_channel_target_resolver(channel_target);
    proxy.direct_channel_stores = direct_channel_stores;
    proxy.channel_credentials_generation = channel_credentials_generation;
    proxy.channel_registry = channel_registry;

    if config.trusted_proxy.proxy_protocol {
        let mut proxy_service = ProxyProtocolService::new(
            "Tako PROXY Protocol HTTP Proxy Service",
            &server.configuration,
            proxy,
            config.trusted_proxy.clone(),
        );

        let http_endpoints = public_listener_endpoints(config.http_port);
        for endpoint in &http_endpoints {
            proxy_service.add_tcp_with_settings(&endpoint.addr, endpoint.options.clone());
        }

        if config.enable_https {
            if let Some(tls_acceptor) =
                create_proxy_protocol_tls_acceptor(&config, cert_manager.clone())?
            {
                let tls_acceptor = Arc::new(tls_acceptor);
                let https_endpoints = public_listener_endpoints(config.https_port);
                for endpoint in &https_endpoints {
                    proxy_service.add_tls_with_settings(
                        &endpoint.addr,
                        Some(endpoint.options.clone()),
                        tls_acceptor.clone(),
                    );
                }
                tracing::info!(
                    port = config.https_port,
                    "HTTPS listener enabled with PROXY protocol"
                );
            } else {
                tracing::warn!("HTTPS enabled but no certificates available");
            }
        }

        tracing::info!("PROXY protocol enabled on public listeners");
        server.add_service(proxy_service);
    } else {
        let mut proxy_service = pingora_proxy::http_proxy_service(&server.configuration, proxy);

        // Keep the old proxy accepting until the successor has bound its
        // own listeners. Starting the server runtime alone is too early.
        proxy_service.set_on_listening(crate::boot::sd_notify_ready);
        if let Some(app) = proxy_service.app_logic_mut() {
            app.server_options = Some(public_http_server_options());
        }

        let http_endpoints = public_listener_endpoints(config.http_port);
        for endpoint in &http_endpoints {
            proxy_service.add_tcp_with_settings(&endpoint.addr, endpoint.options.clone());
        }

        #[cfg(target_os = "linux")]
        if let Some(addr) = private_endpoint {
            proxy_service.add_tcp_with_settings(&addr, private_listener_socket_options(&addr));
        }
        #[cfg(target_os = "linux")]
        if let Some(path) = relay_socket {
            use std::os::unix::fs::PermissionsExt;
            let path = path.to_str().ok_or_else(|| {
                Error::explain(ErrorType::InternalError, "Invalid relay socket path")
            })?;
            proxy_service.add_uds(path, Some(std::fs::Permissions::from_mode(0o600)));
        }

        if config.enable_https {
            let https_endpoints = public_listener_endpoints(config.https_port);
            let mut added_https = false;
            for endpoint in &https_endpoints {
                if let Some(tls_settings) = create_tls_settings(&config, cert_manager.clone())? {
                    proxy_service.add_tls_with_settings(
                        &endpoint.addr,
                        Some(endpoint.options.clone()),
                        tls_settings,
                    );
                    added_https = true;
                }
            }
            if added_https {
                tracing::info!(port = config.https_port, "HTTPS listener enabled");
            } else {
                tracing::warn!("HTTPS enabled but no certificates available");
            }
        }

        server.add_service(proxy_service);
    }

    if let Some(metrics_port) = config.metrics_port {
        let mut metrics_service = pingora_prometheus::prometheus_http_service();
        metrics_service.add_tcp(&format!("127.0.0.1:{}", metrics_port));
        server.add_service(metrics_service);
        tracing::info!(port = metrics_port, "Prometheus metrics listener enabled");
    }

    Ok(server)
}

pub(super) fn public_http_server_options() -> pingora_core::apps::HttpServerOptions {
    let mut options = pingora_core::apps::HttpServerOptions::default();
    // Retire HTTP/1 connections periodically to free per-connection memory.
    options.keepalive_request_limit = Some(1000);
    // HTTP/2 has a separate idle limit; active streams (including SSE) are exempt.
    options.h2_idle_timeout = Some(Duration::from_secs(60));
    options
}

fn proxy_server_conf() -> Result<ServerConf> {
    let mut conf = ServerConf::new().ok_or_else(|| {
        Error::explain(
            ErrorType::ReadError,
            "Failed to create default Pingora server configuration",
        )
    })?;
    // Pingora defaults to one worker. Use the VM's available CPUs so the proxy
    // baseline is comparable to nginx/Caddy under sustained load.
    conf.threads = proxy_service_threads();
    conf.upstream_keepalive_pool_size = upstream_keepalive_pool_size_for_threads(conf.threads);
    conf.max_retries = 1;
    // Pingora broadcasts shutdown to the accept loops before this grace
    // period. Tokio cancels in-flight requests when runtime shutdown begins.
    conf.grace_period_seconds = Some(5);
    conf.graceful_shutdown_timeout_seconds = Some(5);
    Ok(conf)
}

fn proxy_service_threads() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

fn upstream_keepalive_pool_size_for_threads(threads: usize) -> usize {
    256 * threads.max(1)
}

pub(crate) fn public_listener_endpoints(port: u16) -> [PublicListenerEndpoint; 2] {
    [
        PublicListenerEndpoint {
            addr: format!("0.0.0.0:{port}"),
            options: listener_socket_options(None),
        },
        PublicListenerEndpoint {
            addr: format!("[::]:{port}"),
            options: listener_socket_options(Some(true)),
        },
    ]
}

#[cfg(target_os = "linux")]
fn private_listener_socket_options(address: &str) -> TcpSocketOptions {
    let mut options = listener_socket_options(address.starts_with('[').then_some(true));
    options.freebind = true;
    options
}

pub(crate) fn listener_socket_options(ipv6_only: Option<bool>) -> TcpSocketOptions {
    let mut options = TcpSocketOptions::default();
    options.ipv6_only = ipv6_only;
    options.so_reuseport = Some(true);
    options
}

pub(crate) fn create_proxy_protocol_tls_acceptor(
    config: &ProxyConfig,
    cert_manager: Option<Arc<CertManager>>,
) -> Result<Option<ProxyProtocolTlsAcceptor>> {
    std::fs::create_dir_all(&config.cert_dir).map_err(|e| {
        Error::explain(
            ErrorType::InternalError,
            format!("Failed to create cert directory: {}", e),
        )
    })?;

    if config.dev_mode {
        let generator = SelfSignedGenerator::new(&config.cert_dir);
        let cert = generator.get_or_create_localhost().map_err(|e| {
            Error::explain(
                ErrorType::InternalError,
                format!("Failed to generate self-signed cert: {}", e),
            )
        })?;

        let cert_path_str = cert.cert_path.to_string_lossy().to_string();
        let key_path_str = cert.key_path.to_string_lossy().to_string();

        let acceptor = ProxyProtocolTlsAcceptor::with_cert_files(&cert_path_str, &key_path_str)
            .map_err(|e| {
                Error::explain(
                    ErrorType::InternalError,
                    format!("Failed to create TLS acceptor: {}", e),
                )
            })?;

        tracing::info!(
            cert_path = %cert.cert_path.display(),
            "Loaded self-signed TLS certificate (dev mode)"
        );

        Ok(Some(acceptor))
    } else if let Some(cm) = cert_manager {
        let callbacks = create_sni_callbacks(cm);

        let acceptor = ProxyProtocolTlsAcceptor::with_callbacks(callbacks).map_err(|e| {
            Error::explain(
                ErrorType::InternalError,
                format!("Failed to create TLS acceptor with SNI callbacks: {}", e),
            )
        })?;

        tracing::info!("TLS enabled with SNI-based certificate selection");

        Ok(Some(acceptor))
    } else {
        let default_cert = config.cert_dir.join("default/fullchain.pem");
        let default_key = config.cert_dir.join("default/privkey.pem");

        if !default_cert.exists() || !default_key.exists() {
            tracing::warn!(
                "No certificate manager and no default certificate found. HTTPS disabled."
            );
            return Ok(None);
        }

        let cert_path_str = default_cert.to_string_lossy().to_string();
        let key_path_str = default_key.to_string_lossy().to_string();

        let acceptor = ProxyProtocolTlsAcceptor::with_cert_files(&cert_path_str, &key_path_str)
            .map_err(|e| {
                Error::explain(
                    ErrorType::InternalError,
                    format!("Failed to create TLS acceptor: {}", e),
                )
            })?;

        tracing::info!("Loaded default TLS certificate");

        Ok(Some(acceptor))
    }
}

pub(crate) fn create_tls_settings(
    config: &ProxyConfig,
    cert_manager: Option<Arc<CertManager>>,
) -> Result<Option<TlsSettings>> {
    std::fs::create_dir_all(&config.cert_dir).map_err(|e| {
        Error::explain(
            ErrorType::InternalError,
            format!("Failed to create cert directory: {}", e),
        )
    })?;

    if config.dev_mode {
        let generator = SelfSignedGenerator::new(&config.cert_dir);
        let cert = generator.get_or_create_localhost().map_err(|e| {
            Error::explain(
                ErrorType::InternalError,
                format!("Failed to generate self-signed cert: {}", e),
            )
        })?;

        let cert_path_str = cert.cert_path.to_string_lossy().to_string();
        let key_path_str = cert.key_path.to_string_lossy().to_string();

        let mut tls_settings =
            TlsSettings::intermediate(&cert_path_str, &key_path_str).map_err(|e| {
                Error::explain(
                    ErrorType::InternalError,
                    format!("Failed to create TLS settings: {}", e),
                )
            })?;

        crate::tls::native::configure(&mut tls_settings);
        tls_settings.enable_h2();

        tracing::info!(
            cert_path = %cert.cert_path.display(),
            "Loaded self-signed TLS certificate (dev mode)"
        );

        Ok(Some(tls_settings))
    } else if let Some(cm) = cert_manager {
        let callbacks = create_sni_callbacks(cm);

        let mut tls_settings = TlsSettings::with_callbacks(callbacks).map_err(|e| {
            Error::explain(
                ErrorType::InternalError,
                format!("Failed to create TLS settings with SNI callbacks: {}", e),
            )
        })?;

        crate::tls::native::configure(&mut tls_settings);
        tls_settings.enable_h2();

        tracing::info!("TLS enabled with SNI-based certificate selection");

        Ok(Some(tls_settings))
    } else {
        let default_cert = config.cert_dir.join("default/fullchain.pem");
        let default_key = config.cert_dir.join("default/privkey.pem");

        if !default_cert.exists() || !default_key.exists() {
            tracing::warn!(
                "No certificate manager and no default certificate found. HTTPS disabled."
            );
            return Ok(None);
        }

        let cert_path_str = default_cert.to_string_lossy().to_string();
        let key_path_str = default_key.to_string_lossy().to_string();

        let mut tls_settings =
            TlsSettings::intermediate(&cert_path_str, &key_path_str).map_err(|e| {
                Error::explain(
                    ErrorType::InternalError,
                    format!("Failed to create TLS settings: {}", e),
                )
            })?;

        crate::tls::native::configure(&mut tls_settings);
        tls_settings.enable_h2();

        tracing::info!(
            cert_path = %default_cert.display(),
            "Loaded default TLS certificate"
        );

        Ok(Some(tls_settings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn private_listeners_allow_overlapping_proxy_processes() {
        for (address, ipv6) in [("[fd00::1]:80", Some(true)), ("10.1.2.1:80", None)] {
            let options = private_listener_socket_options(address);
            assert_eq!(options.so_reuseport, Some(true));
            assert_eq!(options.ipv6_only, ipv6);
            assert!(options.freebind);
        }
    }

    #[test]
    fn proxy_server_conf_uses_available_parallelism() {
        let conf = proxy_server_conf().expect("proxy server config");

        assert_eq!(conf.threads, proxy_service_threads());
        assert!(conf.threads >= 1);
    }

    #[test]
    fn upstream_keepalive_pool_scales_with_proxy_threads() {
        assert_eq!(upstream_keepalive_pool_size_for_threads(1), 256);
        assert_eq!(upstream_keepalive_pool_size_for_threads(2), 512);
        assert_eq!(upstream_keepalive_pool_size_for_threads(8), 2048);
    }

    #[test]
    fn proxy_server_conf_scales_upstream_keepalive_pool_with_threads() {
        let conf = proxy_server_conf().expect("proxy server config");

        assert_eq!(
            conf.upstream_keepalive_pool_size,
            upstream_keepalive_pool_size_for_threads(conf.threads)
        );
    }

    #[test]
    fn proxy_server_conf_uses_single_upstream_attempt() {
        let conf = proxy_server_conf().expect("proxy server config");

        assert_eq!(conf.max_retries, 1);
    }
}
