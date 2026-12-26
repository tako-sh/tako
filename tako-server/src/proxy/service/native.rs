use super::*;
use crate::native_services::PrivateRoute;

#[cfg(target_os = "linux")]
pub(crate) struct PrivateHttp(Arc<pingora_proxy::HttpProxy<TakoProxy>>);

/// The relay authenticates this binding before handing the stream to Pingora.
/// HTTP headers, including Host, cannot change the selected service.
#[cfg(target_os = "linux")]
pub(super) struct RelayRoute {
    pub(super) proxy: Arc<crate::native_proxy::NativeProxy>,
    pub(super) target: tako_network::ServiceTarget,
    pub(super) peer: Option<IpAddr>,
}

#[cfg(target_os = "linux")]
impl PrivateHttp {
    pub(crate) fn new(
        state: &crate::ServerState,
        native_channels: Option<crate::native_channels::Client>,
    ) -> Result<Arc<Self>> {
        // This listener has no public routes, control endpoint, or TLS redirects.
        let mut proxy = TakoProxy::new(
            state.load_balancer.clone(),
            Default::default(),
            crate::proxy::ProxyConfig {
                redirect_http_to_https: false,
                ..Default::default()
            },
            state.cold_start.clone(),
            Default::default(),
        );
        proxy.draining = state.drain_flag();
        proxy.spawn_gate = state.spawn_gate.clone();
        proxy.proxy_requests = state.proxy_requests.clone();
        let store = state.state_store.clone();
        let target: crate::channels::ChannelTargetResolver =
            Arc::new(move |app: &str| crate::channels::ChannelTarget::for_app(&store, app));
        if let Some(client) = native_channels {
            proxy.set_native_channel_client(client.with_target_resolver(target.clone()));
        }
        proxy.set_channel_target_resolver(target);
        proxy.direct_channel_stores = state.direct_channel_stores.clone();
        proxy.channel_credentials_generation = state.channel_credentials_generation.clone();
        proxy.channel_registry = state.channel_registry.clone();
        let conf = Arc::new(super::super::server::proxy_server_conf()?);
        let mut http = pingora_proxy::http_proxy(&conf, proxy);
        http.server_options = Some(super::super::server::public_http_server_options());
        Ok(Arc::new(Self(Arc::new(http))))
    }

    pub(crate) async fn serve(
        &self,
        mut stream: pingora_core::protocols::l4::stream::Stream,
        proxy: Arc<crate::native_proxy::NativeProxy>,
        target: tako_network::ServiceTarget,
        peer: Option<IpAddr>,
    ) -> Result<()> {
        use pingora_core::apps::ServerApp;
        use pingora_core::protocols::{
            GetProxyDigest, GetSocketDigest, SocketDigest, raw_connect::ProxyDigest,
        };
        use std::os::fd::AsRawFd;

        stream.set_socket_digest(SocketDigest::from_raw_fd(stream.as_raw_fd()));
        let route = RelayRoute {
            proxy,
            target,
            peer,
        };
        // The accepted relay frame is the connection handshake. Its metadata
        // stays attached across every HTTP/1 keep-alive request.
        stream.set_proxy_digest(ProxyDigest::new(
            Box::new(ResponseHeader::build(200, None)?),
            Some(Box::new(route)),
        ));
        let (_sender, shutdown) = tokio::sync::watch::channel(false);
        self.0
            .clone()
            .process_new(Box::new(stream), &shutdown)
            .await;
        Ok(())
    }
}

impl TakoProxy {
    pub(super) async fn handle_network_request(
        &self,
        session: &mut Session,
        app: &str,
    ) -> Result<bool> {
        if session.req_header().method != "POST" {
            return reject(session, 403).await;
        }
        let mut body = Vec::new();
        while let Some(chunk) = session.read_request_body().await? {
            if body.len() + chunk.len() > 1024 * 1024 {
                return reject(session, 403).await;
            }
            body.extend_from_slice(&chunk);
        }
        let call: crate::native_invocation::SignedInvocation = match serde_json::from_slice(&body) {
            Ok(call) => call,
            Err(_) => return reject(session, 403).await,
        };
        if !self.native_services.as_ref().is_some_and(|services| {
            services.authorize_invocation(&call, app, socket_addresses(session).1)
        }) {
            return reject(session, 403).await;
        }
        let BackendResolution::Ready { backend, .. } = self.resolve_backend(app).await else {
            return reject(session, 503).await;
        };
        let response = invoke_network_backend(backend, app, &call.invocation).await;
        let body = serde_json::to_string(&response).expect("protocol response");
        let mut header = ResponseHeader::build(200, None)?;
        insert_body_headers(&mut header, "application/json", &body)?;
        header.insert_header("Cache-Control", "no-store")?;
        session
            .write_response_header(Box::new(header), false)
            .await?;
        session.write_response_body(Some(body.into()), true).await?;
        Ok(true)
    }

    pub(super) fn native_route(&self, session: &Session) -> PrivateRoute {
        #[cfg(target_os = "linux")]
        if let Some(route) = session
            .digest()
            .and_then(|digest| digest.proxy_digest.as_ref())
            .and_then(|digest| digest.user_data.as_ref())
            .and_then(|data| data.downcast_ref::<RelayRoute>())
        {
            return route
                .proxy
                .http_route(&route.target, route.peer, self.lb.project_manager());
        }
        let host = request_host(session.req_header());
        match &self.native_services {
            Some(services) => {
                let (destination, peer) = socket_addresses(session);
                services.route(host, destination, peer)
            }
            None if crate::native_proxy::reserved_host(host) => PrivateRoute::Forbidden,
            None => PrivateRoute::Public,
        }
    }
}

pub(super) fn socket_addresses(session: &Session) -> (Option<IpAddr>, Option<IpAddr>) {
    #[cfg(unix)]
    if let Some(socket) = session
        .digest()
        .and_then(|digest| digest.socket_digest.as_ref())
    {
        return (
            socket
                .kernel_local_addr()
                .and_then(|address| address.as_inet().map(|address| address.ip())),
            socket
                .kernel_peer_addr()
                .and_then(|address| address.as_inet().map(|address| address.ip())),
        );
    }
    (None, None)
}

pub(super) fn duplicate_socket(session: &Session) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    session
        .digest()
        .and_then(|digest| digest.socket_digest.as_ref())
        .map(|socket| socket.duplicate_socket())
        .transpose()
}

pub(super) fn is_event_stream(response: &ResponseHeader) -> bool {
    response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

pub(super) fn strip_credentials(request: &mut RequestHeader) {
    for name in [
        "x-tako-network-authorization",
        "x-tako-internal-token",
        "x-tako-key-fingerprint",
        "x-tako-timestamp",
        "x-tako-nonce",
        "x-tako-signature",
    ] {
        request.remove_header(name);
    }
}

pub(super) async fn reject(session: &mut Session, status: u16) -> Result<bool> {
    let body = match status {
        403 => "Forbidden",
        429 => "Too Many Requests",
        _ => "Service Unavailable",
    };
    let mut header = ResponseHeader::build(status, None)?;
    insert_body_headers(&mut header, "text/plain", body)?;
    header.insert_header("Cache-Control", "no-store")?;
    session
        .write_response_header(Box::new(header), false)
        .await?;
    session.write_response_body(Some(body.into()), true).await?;
    Ok(true)
}

/// Keep the recipient active while its dispatcher performs the socket round trip.
pub(crate) async fn invoke_network_backend(
    backend: crate::lb::Backend,
    app: &str,
    invocation: &tako_core::network::NetworkInvocation,
) -> tako_core::Response {
    struct ActiveBackend(crate::lb::Backend);
    impl Drop for ActiveBackend {
        fn drop(&mut self) {
            self.0.request_finished();
        }
    }
    backend.request_started();
    let backend = ActiveBackend(backend);
    let instance = backend.0.instance();
    let Some(endpoint) = instance.endpoint() else {
        return tako_core::Response::error("destination app has no HTTP runtime");
    };
    tako_workflows::network::invoke_http(
        &format!(
            "http://{endpoint}{}",
            tako_core::network::NETWORK_INTERNAL_PATH
        ),
        &crate::instances::internal_app_host_for_app_id(app),
        Some(instance.internal_token()),
        invocation,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::{ProjectConfig, ProjectManager};
    use crate::lb::LoadBalancer;
    use crate::proxy::{CloudflareIpRanges, ProxyConfig};
    use crate::routing::RouteTable;
    use crate::scaling::{ColdStartConfig, ColdStartManager};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn proxy(data_dir: std::path::PathBuf) -> TakoProxy {
        let manager = Arc::new(ProjectManager::new(data_dir));
        let routes = Arc::new(parking_lot::RwLock::new(RouteTable::default()));
        routes
            .write()
            .set_app_routes("public".into(), vec!["*.prod.tako".into()]);
        TakoProxy::new(
            Arc::new(LoadBalancer::new(manager)),
            routes,
            ProxyConfig::default(),
            Arc::new(ColdStartManager::new(ColdStartConfig::default())),
            CloudflareIpRanges::default(),
        )
    }

    #[tokio::test]
    async fn upstream_forwarding_headers_replace_client_values() {
        let temp = tempfile::tempdir().unwrap();
        let proxy = proxy(temp.path().into());
        for client_ip in [Some("203.0.113.15".parse().unwrap()), None] {
            let (mut client, stream) = tokio::io::duplex(8192);
            client
                .write_all(
                    b"GET / HTTP/1.1\r\nHost: app.example.com\r\nX-Real-IP: 198.51.100.66\r\n\
                      X-Forwarded-Host: attacker.example\r\nX-Forwarded-For: 198.51.100.66\r\n\r\n",
                )
                .await
                .unwrap();
            let mut session = Session::new_h1(Box::new(stream));
            session.read_request().await.unwrap();
            let mut upstream = session.req_header().clone();
            let mut context = proxy.new_ctx();
            context.client_ip = client_ip;
            proxy
                .upstream_request_filter(&mut session, &mut upstream, &mut context)
                .await
                .unwrap();
            let header = |name: &str| {
                upstream
                    .headers
                    .get(name)
                    .map(|value| value.to_str().unwrap().to_string())
            };
            let expected_ip = client_ip.map(|ip: std::net::IpAddr| ip.to_string());
            assert_eq!(header("x-real-ip"), expected_ip);
            assert_eq!(header("x-forwarded-for"), expected_ip);
            assert_eq!(
                header("x-forwarded-host").as_deref(),
                Some("app.example.com")
            );
            context.finish_backend_request();
        }
    }

    #[tokio::test]
    async fn private_host_and_forwarded_headers_cannot_reach_public_route() {
        let temp = tempfile::tempdir().unwrap();
        let proxy = proxy(temp.path().into());
        assert!(
            proxy
                .routes
                .read()
                .select_with_route("api.prod.tako", "/")
                .is_some()
        );
        let (mut client, stream) = tokio::io::duplex(8192);
        client.write_all(b"GET / HTTP/1.1\r\nHost: api.prod.tako\r\nX-Forwarded-For: fd00::1\r\nX-Forwarded-Proto: https\r\n\r\n").await.unwrap();
        let mut session = Session::new_h1(Box::new(stream));
        session.read_request().await.unwrap();
        let mut context = proxy.new_ctx();
        assert!(
            proxy
                .request_filter(&mut session, &mut context)
                .await
                .unwrap()
        );
        assert!(context.backend.is_none());
        drop(session);
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 403"));
        assert!(!response.contains("Location:"));
    }

    #[tokio::test]
    async fn drain_between_backend_selection_and_admission_releases_the_counter() {
        let temp = tempfile::tempdir().unwrap();
        let proxy = proxy(temp.path().into());
        let app = proxy.lb.project_manager().register_project(ProjectConfig {
            name: "api".into(),
            ..Default::default()
        });
        proxy.lb.register_project(app.clone());
        let instance = app.allocate_instance();
        app.set_instance_state(&instance, crate::socket::InstanceState::Healthy);
        let mut context = proxy.new_ctx();
        context.backend = proxy.lb.get_backend("api");
        assert!(context.backend.is_some());
        proxy
            .draining
            .store(true, std::sync::atomic::Ordering::Release);
        let (_, stream) = tokio::io::duplex(8192);
        let mut session = Session::new_h1(Box::new(stream));
        let mut request = RequestHeader::build("GET", b"/", None).unwrap();
        let error = proxy
            .upstream_request_filter(&mut session, &mut request, &mut context)
            .await
            .unwrap_err();
        assert!(matches!(error.etype(), ErrorType::HTTPStatus(503)));
        assert_eq!(instance.in_flight(), 0);
        assert!(!context.backend_request_started);
    }

    #[test]
    fn management_credentials_never_reach_application_upstreams() {
        let mut request = RequestHeader::build("GET", b"/", None).unwrap();
        request
            .insert_header("x-tako-network-authorization", "signed")
            .unwrap();
        request
            .insert_header("x-tako-internal-token", "private")
            .unwrap();
        request
            .insert_header("authorization", "Bearer app-token")
            .unwrap();
        strip_credentials(&mut request);
        assert!(!request.headers.contains_key("x-tako-network-authorization"));
        assert!(!request.headers.contains_key("x-tako-internal-token"));
        assert_eq!(request.headers["authorization"], "Bearer app-token");
    }
}
