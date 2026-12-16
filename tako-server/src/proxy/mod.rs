//! HTTP/HTTPS Proxy using Pingora
//!
//! Routes incoming HTTP requests to app instances based on Host header.
//! Supports TLS termination with automatic certificate management.
//! Handles ACME HTTP-01 challenges for Let's Encrypt certificate issuance.

mod cloudflare_ips;
mod compression;
mod config;
mod limits;
mod observe;
mod proxy_protocol;
mod proxy_protocol_service;
mod request;
mod server;
mod service;
#[cfg(target_os = "linux")]
pub(crate) use service::PrivateHttp;
pub(crate) use service::{
    BackendResolution, invoke_network_backend, resolve_app_backend, resolve_service_backend,
};
mod static_files;

pub(crate) use cloudflare_ips::CloudflareIpRanges;
pub use config::{ProxyConfig, TrustedClientIpHeader, TrustedProxyConfig};
pub(crate) use server::{ServerBuildConfig, build_server_with_acme};
#[allow(unused_imports)]
pub use static_files::*;

use crate::channels::registry::ChannelRegistry;
use crate::channels::{ChannelTarget, ChannelTargetResolver, DirectChannelStores};
use crate::lb::LoadBalancer;
use crate::native_channel_client::ProxyChannelStore;
use crate::routing::RouteTable;
use crate::scaling::ColdStartManager;
use crate::tls::{ChallengeHandler, ChallengeTokens};
use config::ResponseCacheRuntime;
use limits::IpRequestTracker;
use parking_lot::RwLock as SyncRwLock;
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(test)]
use pingora_http::{RequestHeader, ResponseHeader};
#[cfg(test)]
use pingora_proxy::ProxyHttp;
#[cfg(test)]
use request::{
    build_proxy_cache_key, insert_body_headers, path_looks_like_static_asset,
    production_error_body, request_is_proxy_cacheable, response_cacheability,
    should_assume_forwarded_private_request_https, should_redirect_http_request,
    static_lookup_paths,
};

pub(crate) use limits::MAX_REQUEST_BODY_BYTES;

/// Tako HTTP proxy service
pub struct TakoProxy {
    #[cfg(all(test, target_os = "linux"))]
    runtime_benchmark: bool,
    native_control: Option<Arc<crate::native_control::NativeControl>>,
    native_services: Option<Arc<crate::native_proxy::NativeProxy>>,
    draining: Arc<std::sync::atomic::AtomicBool>,
    spawn_gate: Arc<tokio::sync::RwLock<()>>,
    proxy_requests: Arc<crate::request_drain::RequestDrain>,
    /// Load balancer
    lb: Arc<LoadBalancer>,
    /// Route table (app_name -> route patterns)
    routes: Arc<SyncRwLock<RouteTable>>,
    /// Configuration
    config: ProxyConfig,
    /// ACME challenge handler (optional)
    challenge_handler: Option<ChallengeHandler>,

    /// Cold start coordinator for on-demand apps
    cold_start: Arc<ColdStartManager>,
    /// Shared upstream response cache runtime (optional)
    response_cache: Option<ResponseCacheRuntime>,
    /// Reused per-app static file server state for hot path requests
    static_servers: SyncRwLock<HashMap<String, Arc<AppStaticServer>>>,
    /// Reused per-app channel stores. Keyed by deployed app id; opened
    /// lazily the first time an app's channel route is hit and dropped
    /// when the app is unregistered.
    channel_stores: SyncRwLock<HashMap<String, Arc<tokio::sync::OnceCell<Arc<ProxyChannelStore>>>>>,
    native_channels: SyncRwLock<Option<crate::native_channels::Client>>,
    channel_target: SyncRwLock<Option<ChannelTargetResolver>>,
    direct_channel_stores: Arc<DirectChannelStores>,
    /// Resolved channel backend per app, tagged with the credential generation
    /// it was read at. Resolution reads and decrypts state, so it runs again
    /// only after a deployment changes runtime credentials.
    channel_credentials: SyncRwLock<HashMap<String, (u64, ChannelTarget)>>,
    channel_credentials_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Per-IP concurrent request limiter (DDoS mitigation)
    ip_tracker: IpRequestTracker,
    /// Cloudflare proxy CIDRs used for app-level source IP modes.
    cloudflare_ips: CloudflareIpRanges,
    /// Channel metadata cache hydrated from app internal endpoints.
    channel_registry: Arc<ChannelRegistry>,
}

impl TakoProxy {
    fn metrics_enabled(&self) -> bool {
        self.config.metrics_port.is_some()
    }

    pub fn new(
        lb: Arc<LoadBalancer>,
        routes: Arc<SyncRwLock<RouteTable>>,
        config: ProxyConfig,
        cold_start: Arc<ColdStartManager>,
        cloudflare_ips: CloudflareIpRanges,
    ) -> Self {
        let response_cache = config
            .response_cache
            .as_ref()
            .map(ResponseCacheRuntime::new);
        Self {
            #[cfg(all(test, target_os = "linux"))]
            runtime_benchmark: false,
            native_control: None,
            native_services: None,
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            spawn_gate: Arc::new(tokio::sync::RwLock::new(())),
            proxy_requests: crate::request_drain::RequestDrain::default(),
            lb,
            routes,
            config,
            challenge_handler: None,
            cold_start,
            response_cache,
            static_servers: SyncRwLock::new(HashMap::new()),
            channel_stores: SyncRwLock::new(HashMap::new()),
            native_channels: SyncRwLock::new(None),
            channel_target: SyncRwLock::new(None),
            direct_channel_stores: Arc::default(),
            channel_credentials: SyncRwLock::new(HashMap::new()),
            channel_credentials_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ip_tracker: IpRequestTracker::new(),
            cloudflare_ips,
            channel_registry: Arc::new(ChannelRegistry::new()),
        }
    }

    /// Create proxy with ACME challenge handling
    pub fn with_acme(
        lb: Arc<LoadBalancer>,
        routes: Arc<SyncRwLock<RouteTable>>,
        config: ProxyConfig,
        tokens: ChallengeTokens,
        cold_start: Arc<ColdStartManager>,
        cloudflare_ips: CloudflareIpRanges,
    ) -> Self {
        let response_cache = config
            .response_cache
            .as_ref()
            .map(ResponseCacheRuntime::new);
        Self {
            #[cfg(all(test, target_os = "linux"))]
            runtime_benchmark: false,
            native_control: None,
            native_services: None,
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            spawn_gate: Arc::new(tokio::sync::RwLock::new(())),
            proxy_requests: crate::request_drain::RequestDrain::default(),
            lb,
            routes,
            config,
            challenge_handler: Some(ChallengeHandler::new(tokens)),
            cold_start,
            response_cache,
            static_servers: SyncRwLock::new(HashMap::new()),
            channel_stores: SyncRwLock::new(HashMap::new()),
            native_channels: SyncRwLock::new(None),
            channel_target: SyncRwLock::new(None),
            direct_channel_stores: Arc::default(),
            channel_credentials: SyncRwLock::new(HashMap::new()),
            channel_credentials_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ip_tracker: IpRequestTracker::new(),
            cloudflare_ips,
            channel_registry: Arc::new(ChannelRegistry::new()),
        }
    }

    pub(crate) fn set_channel_target_resolver(&self, resolver: ChannelTargetResolver) {
        *self.channel_target.write() = Some(resolver);
    }

    pub(crate) fn set_native_channel_client(&self, client: crate::native_channels::Client) {
        *self.native_channels.write() = Some(client);
    }
}

#[cfg(test)]
mod tests;
