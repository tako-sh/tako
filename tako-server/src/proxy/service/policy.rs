use super::*;
use crate::proxy::limits::{PrivateIdentity, RateLimitKey};

#[cfg(target_os = "linux")]
fn relay_route_info(session: &Session) -> Option<(tako_network::ServiceTarget, Option<IpAddr>)> {
    let route = session
        .digest()?
        .proxy_digest
        .as_ref()?
        .user_data
        .as_ref()?
        .downcast_ref::<super::native::RelayRoute>()?;
    Some((route.target.clone(), route.peer))
}

#[cfg(not(target_os = "linux"))]
fn relay_route_info(_session: &Session) -> Option<(tako_network::ServiceTarget, Option<IpAddr>)> {
    None
}

fn relay_identity(peer: Option<IpAddr>) -> PrivateIdentity {
    match peer {
        Some(peer) => PrivateIdentity::RelayServer(peer),
        None => PrivateIdentity::RelayLocal,
    }
}

fn private_rate_limit_key(
    identity: PrivateIdentity,
    target: &tako_network::ServiceTarget,
) -> RateLimitKey {
    RateLimitKey::Private {
        identity,
        app: target.project().as_str().to_owned(),
        service: target.service().map(str::to_owned),
        host: target.hostname(true),
        port: target.tcp_port().unwrap_or(80),
    }
}

async fn rate_limited(session: &mut Session) -> Result<bool> {
    let body = "Too Many Requests";
    let mut header = ResponseHeader::build(429, None)?;
    header.insert_header("Retry-After", "1")?;
    insert_body_headers(&mut header, "text/plain", body)?;
    session
        .write_response_header(Box::new(header), false)
        .await?;
    session.write_response_body(Some(body.into()), true).await?;
    Ok(true)
}

impl TakoProxy {
    pub(super) async fn filter_app_request(
        &self,
        session: &mut Session,
        ctx: &mut RequestCtx,
    ) -> Result<bool> {
        ctx.observation.initialize_request_id(session.req_header());

        if let Some(control) = &self.native_control
            && control.matches_host(request_host(session.req_header()))
        {
            ctx.observation.set_handler("network", "control");
            return control.handle(session).await;
        }
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return native::reject(session, 503).await;
        }

        let socket = match native::duplicate_socket(session) {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!(%error, "Could not retain application transport for drain");
                return native::reject(session, 503).await;
            }
        };
        let Some(guard) = self.proxy_requests.register(socket) else {
            return native::reject(session, 503).await;
        };
        if session.req_header().headers.contains_key("upgrade") {
            guard.mark_long_lived();
        }
        ctx.request_guard = Some(guard);
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return native::reject(session, 503).await;
        }

        if let Some(cl) = session
            .req_header()
            .headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            && cl > super::super::MAX_REQUEST_BODY_BYTES
        {
            let body = "Payload Too Large";
            let mut header = ResponseHeader::build(413, None)?;
            insert_body_headers(&mut header, "text/plain", body)?;
            session
                .write_response_header(Box::new(header), false)
                .await?;
            session.write_response_body(Some(body.into()), true).await?;
            return Ok(true);
        }

        let relay_route = relay_route_info(session);
        let private_app = match self.native_route(session) {
            crate::native_services::PrivateRoute::Public => None,
            crate::native_services::PrivateRoute::Forbidden => {
                return native::reject(session, 403).await;
            }
            crate::native_services::PrivateRoute::Unavailable => {
                return native::reject(session, 503).await;
            }
            #[cfg(target_os = "linux")]
            crate::native_services::PrivateRoute::Remote(remote) => {
                // Proxy-owned handlers run on the server hosting the service.
                ctx.private_request = true;
                native::strip_credentials(session.req_header_mut());
                if let Some((target, peer)) = relay_route.as_ref() {
                    let key = private_rate_limit_key(relay_identity(*peer), target);
                    if !self.ip_tracker.try_acquire_key(key.clone()) {
                        ctx.observation.set_handler("proxy", "rate_limited");
                        return rate_limited(session).await;
                    }
                    ctx.rate_limit_key = Some(key);
                }
                ctx.relay_peer = Some(remote.peer());
                ctx.observation.set_handler("network", "remote_service");
                return Ok(false);
            }
            crate::native_services::PrivateRoute::Local(target) => {
                ctx.private_request = true;
                native::strip_credentials(session.req_header_mut());
                Some(target)
            }
        };
        let path = session.req_header().uri.path();
        if path == tako_core::network::NETWORK_HTTP_PATH && !ctx.private_request {
            return native::reject(session, 403).await;
        }
        let host = request_host(session.req_header());
        let hostname = host.split(':').next().unwrap_or(host);

        let route_lookup_started_at = Instant::now();
        let route_match = private_app
            .as_ref()
            .map(|target| crate::routing::SelectedRoute {
                app: target.project().as_str().into(),
                service: target.service().map(Arc::from),
                path: None,
                source_ip: tako_core::SourceIpMode::Direct,
            })
            .or_else(|| self.routes.read().select_with_route(hostname, path));
        ctx.observation
            .set_route_lookup_elapsed(route_lookup_started_at.elapsed());

        if let Some(route_match) = route_match.as_ref() {
            ctx.observation
                .set_app_route(&route_match.app, route_match.path.as_deref());
            let session_peer_ip = client_ip_from_session(session);
            let (budget, forwarded_ip) = if let Some(target) = private_app.as_ref() {
                let identity = match relay_route.as_ref() {
                    Some((_, peer)) => Some(relay_identity(*peer)),
                    None => session_peer_ip.map(PrivateIdentity::Direct),
                };
                (
                    identity.map(|identity| private_rate_limit_key(identity, target)),
                    // The socket peer is the authenticated origin server for
                    // mesh relays and the admitted native peer otherwise.
                    session_peer_ip,
                )
            } else {
                let resolution = match session_peer_ip {
                    Some(peer_ip) => Some(client_ip_for_source_ip_mode(
                        session.req_header(),
                        peer_ip,
                        route_match.source_ip,
                        &self.cloudflare_ips,
                        &self.config.trusted_proxy,
                    )),
                    None => match route_match.source_ip {
                        tako_core::SourceIpMode::CloudflareProxy => {
                            Some(ClientIpResolution::RejectCloudflareProxy)
                        }
                        tako_core::SourceIpMode::TrustedProxy => {
                            Some(ClientIpResolution::RejectTrustedProxy)
                        }
                        _ => None,
                    },
                };
                match resolution {
                    Some(ClientIpResolution::Accepted(ip)) => {
                        (Some(RateLimitKey::Ip(ip)), Some(ip))
                    }
                    Some(
                        ClientIpResolution::RejectCloudflareProxy
                        | ClientIpResolution::RejectTrustedProxy,
                    ) => {
                        ctx.observation.set_handler("proxy", "forbidden");
                        let body = "Forbidden";
                        let mut header = ResponseHeader::build(403, None)?;
                        insert_body_headers(&mut header, "text/plain", body)?;
                        session
                            .write_response_header(Box::new(header), false)
                            .await?;
                        session.write_response_body(Some(body.into()), true).await?;
                        return Ok(true);
                    }
                    None => (None, None),
                }
            };
            if let Some(key) = budget {
                if !self.ip_tracker.try_acquire_key(key.clone()) {
                    ctx.observation.set_handler("proxy", "rate_limited");
                    return rate_limited(session).await;
                }
                ctx.rate_limit_key = Some(key);
                if let Some(ip) = forwarded_ip {
                    ctx.client_ip = Some(ip);
                }
            }
        }

        if !ctx.private_request
            && let Some(ref handler) = self.challenge_handler
            && handler.is_challenge_request(path)
        {
            if let Some(response) = handler.handle_challenge(path) {
                ctx.observation.set_handler("acme", "served");
                tracing::info!(path = %path, "Serving ACME challenge response");
                let mut header = ResponseHeader::build(200, None)?;
                insert_body_headers(&mut header, "text/plain", &response)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session
                    .write_response_body(Some(response.into()), true)
                    .await?;
                return Ok(true);
            } else {
                ctx.observation.set_handler("acme", "not_found");
                tracing::warn!(path = %path, "ACME challenge token not found");
                let body = "Token not found";
                let mut header = ResponseHeader::build(404, None)?;
                insert_body_headers(&mut header, "text/plain", body)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session.write_response_body(Some(body.into()), true).await?;
                return Ok(true);
            }
        }

        if !ctx.private_request && !path.starts_with("/.well-known/acme-challenge/") {
            let transport_https = session
                .digest()
                .map(|d| d.ssl_digest.is_some())
                .unwrap_or(false);
            let is_effective_https = if transport_https {
                true
            } else {
                let request_headers = &session.req_header().headers;
                let x_forwarded_for = request_headers
                    .get("x-forwarded-for")
                    .and_then(|h| h.to_str().ok());
                let x_forwarded_proto = request_headers
                    .get("x-forwarded-proto")
                    .and_then(|h| h.to_str().ok());
                let forwarded = request_headers
                    .get("forwarded")
                    .and_then(|h| h.to_str().ok());
                let peer_ip = client_ip_from_session(session);
                is_effective_request_https(
                    false,
                    hostname,
                    x_forwarded_for,
                    x_forwarded_proto,
                    forwarded,
                    ForwardedHeaderTrust {
                        peer_ip,
                        cloudflare_ips: &self.cloudflare_ips,
                        trusted_proxy: &self.config.trusted_proxy,
                    },
                )
            };
            ctx.is_https = is_effective_https;

            if should_redirect_http_request(is_effective_https, self.config.redirect_http_to_https)
            {
                ctx.observation.set_handler("redirect", "https");
                let path_and_query = session
                    .req_header()
                    .uri
                    .path_and_query()
                    .map(|pq| pq.as_str())
                    .unwrap_or(path);
                let redirect_host = https_redirect_host(host, self.config.https_port);
                let redirect_url = format!("https://{}{}", redirect_host, path_and_query);
                let body = "Redirecting to HTTPS";

                let mut header = ResponseHeader::build(307, None)?;
                header.insert_header("Location", &redirect_url)?;
                header.insert_header("Cache-Control", "no-store")?;
                insert_body_headers(&mut header, "text/plain", body)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session.write_response_body(Some(body.into()), true).await?;
                return Ok(true);
            }
        }

        let route_match = match route_match {
            Some(route_match) => route_match,
            None => {
                ctx.observation.set_handler("proxy", "not_found");
                let body = "Not Found";
                let mut header = ResponseHeader::build(404, None)?;
                insert_body_headers(&mut header, "text/plain", body)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session.write_response_body(Some(body.into()), true).await?;
                return Ok(true);
            }
        };
        let app_name = route_match.app;
        ctx.matched_route_path = route_match.path;
        ctx.compose_service = route_match.service.clone();
        ctx.observation
            .set_app_route(&app_name, ctx.matched_route_path.as_deref());

        if path == tako_core::network::NETWORK_HTTP_PATH {
            return self.handle_network_request(session, &app_name).await;
        }

        if path.starts_with(tako_storage::local_http::PREFIX) {
            let Some(app) = self.lb.project_manager().get_project(&app_name) else {
                return native::reject(session, 404).await;
            };
            let bindings = app.config.read().storages.clone();
            let paths = crate::release::app_runtime_data_paths(
                self.lb.project_manager().data_dir(),
                &app_name,
            );
            ctx.observation.set_handler("storage", "local");
            ctx.start_request_metrics(&app_name, self.metrics_enabled());
            return tako_storage::local_http::serve(
                session,
                &bindings,
                &paths.tako.join("storages/objects"),
            )
            .await;
        }

        if path_uses_tako_handler(path) {
            let path = path.to_string();
            let host = host.to_string();
            let matched_route_path = ctx.matched_route_path.clone();
            if self
                .try_handle_image_request(
                    session,
                    ctx,
                    &app_name,
                    &path,
                    &host,
                    matched_route_path.as_deref(),
                )
                .await?
            {
                return Ok(true);
            }

            if self
                .try_handle_channel_request(session, ctx, &app_name, &path, &host)
                .await?
            {
                return Ok(true);
            }

            if path_looks_like_static_asset(&path) {
                let matched_route_path = ctx.matched_route_path.clone();
                if self
                    .try_serve_static_asset(
                        session,
                        ctx,
                        &app_name,
                        &path,
                        matched_route_path.as_deref(),
                    )
                    .await?
                {
                    return Ok(true);
                }
            }
        }

        let backend = match self
            .resolve_service_backend(&app_name, ctx.compose_service.as_deref())
            .await
        {
            BackendResolution::Ready {
                backend,
                cold_start_wait,
            } => {
                if let Some(cold_start_wait) = cold_start_wait {
                    ctx.observation.set_cold_start_wait(cold_start_wait);
                }
                ctx.record_backend(&backend);
                ctx.observation.set_handler("proxy", "upstream");
                backend
            }
            BackendResolution::StartupTimeout => {
                if let Some(elapsed) = self.cold_start.elapsed(&app_name) {
                    ctx.observation.set_cold_start_wait(elapsed);
                }
                ctx.observation.set_handler("proxy", "startup_timeout");
                tracing::warn!(app = %app_name, "App startup timed out");
                return create_production_error_response(session, 504).await;
            }
            BackendResolution::StartupFailed => {
                if let Some(elapsed) = self.cold_start.elapsed(&app_name) {
                    ctx.observation.set_cold_start_wait(elapsed);
                }
                ctx.observation.set_handler("proxy", "startup_failed");
                tracing::warn!(app = %app_name, "App failed to start");
                return create_production_error_response(session, 502).await;
            }
            BackendResolution::QueueFull => {
                if let Some(elapsed) = self.cold_start.elapsed(&app_name) {
                    ctx.observation.set_cold_start_wait(elapsed);
                }
                ctx.observation.set_handler("proxy", "queue_full");
                tracing::warn!(app = %app_name, "App startup queue is full");
                return create_production_error_response(session, 503).await;
            }
            BackendResolution::Unavailable => {
                ctx.observation.set_handler("proxy", "unavailable");
                tracing::warn!(app = %app_name, "No healthy backend");
                return create_production_error_response(session, 503).await;
            }
            BackendResolution::AppMissing => {
                ctx.observation.set_handler("proxy", "app_missing");
                self.load_balancer_cleanup(&app_name).await;
                let body = "Not Found";
                let mut header = ResponseHeader::build(404, None)?;
                insert_body_headers(&mut header, "text/plain", body)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session.write_response_body(Some(body.into()), true).await?;
                return Ok(true);
            }
        };

        ctx.start_request_metrics(&app_name, self.metrics_enabled());
        // Resolve the live release first so hits respect deployment cutovers,
        // app stops and the same routing and admission checks as misses.
        if let Some(cache) = &self.config.response_cache
            && !ctx.private_request
            && session.is_body_empty()
            && let Some(mut key) = CacheKey::for_request(
                session.req_header(),
                &backend.app_name,
                backend.instance().build_version(),
                ctx.compose_service.as_deref(),
                ctx.is_https,
            )
        {
            let head = session.req_header().method == http::Method::HEAD;
            if let Some((mut header, bytes)) = cache.lookup(&mut key) {
                ctx.observation.set_cache_result("hit");
                ctx.observation.set_handler("proxy", "cache");
                header.insert_header("X-Request-ID", ctx.observation.request_id())?;
                ctx.compression.prepare(session.req_header(), &mut header)?;
                let mut body = (!head).then_some(bytes);
                ctx.compression.filter_body(&mut body, true)?;
                session
                    .write_response_header(Box::new(header), false)
                    .await?;
                session.write_response_body(body, true).await?;
                return Ok(true);
            }
            ctx.observation.set_cache_result("miss");
            if !head {
                ctx.cache_key = Some(key);
            }
        }
        ctx.backend = Some(backend);

        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::limits::IpRequestTracker;

    #[test]
    fn private_rate_limit_keys_separate_services_and_origins() {
        let database: tako_network::ServiceTarget =
            "data/production/postgres:5432".parse().unwrap();
        let cache: tako_network::ServiceTarget = "data/production/redis:6379".parse().unwrap();
        let origin: IpAddr = "fd00::2".parse().unwrap();
        let server = private_rate_limit_key(PrivateIdentity::RelayServer(origin), &database);
        let other_service = private_rate_limit_key(PrivateIdentity::RelayServer(origin), &cache);
        let local = private_rate_limit_key(PrivateIdentity::RelayLocal, &database);
        let direct = private_rate_limit_key(PrivateIdentity::Direct(origin), &database);
        assert_ne!(server, other_service);
        assert_ne!(server, local);
        assert_ne!(server, direct);
        assert_ne!(server, RateLimitKey::Ip(origin));

        let tracker = IpRequestTracker::with_limit(1);
        assert!(tracker.try_acquire_key(server.clone()));
        assert!(!tracker.try_acquire_key(server.clone()));
        // Another service, local relay, or direct member does not share the
        // origin server's database budget.
        assert!(tracker.try_acquire_key(other_service));
        assert!(tracker.try_acquire_key(local));
        assert!(tracker.try_acquire_key(direct));
        assert!(tracker.try_acquire_key(RateLimitKey::Ip(origin)));
        tracker.release_key(server.clone());
        assert!(tracker.try_acquire_key(server));
    }

    #[test]
    fn private_rate_limit_key_uses_the_authenticated_target_host_and_port() {
        let target: tako_network::ServiceTarget = "data/production/postgres:5432".parse().unwrap();
        assert_eq!(
            private_rate_limit_key(PrivateIdentity::RelayLocal, &target),
            RateLimitKey::Private {
                identity: PrivateIdentity::RelayLocal,
                app: "data/production".into(),
                service: Some("postgres".into()),
                host: "postgres.data.internal".into(),
                port: 5432,
            }
        );
    }
}
