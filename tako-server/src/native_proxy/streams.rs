//! Each runtime relay passes its chosen deployment identity through a private
//! Unix socket. Only effective WireGuard servers can send a second hop.
use super::{NativeProxy, ServerState, now};
use crate::native_services::PrivateRoute;
use crate::proxy::{BackendResolution, PrivateHttp, resolve_service_backend};
use std::net::{Ipv6Addr, SocketAddrV6};
use std::{
    io,
    net::IpAddr,
    os::fd::AsFd,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tako_network::ServiceTarget;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpSocket, UnixListener},
    task::JoinSet,
    time::timeout,
};

pub(super) const PORT: u16 = 9849;
const LIMIT: usize = 512;
const HANDSHAKE: Duration = Duration::from_secs(4);
const RELAY_READ_TIMEOUT: Duration = Duration::from_secs(60);
const RELAY_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_FAILOVER_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) async fn serve(
    proxy: Arc<NativeProxy>,
    state: Arc<ServerState>,
    http: Arc<PrivateHttp>,
) {
    while !proxy.export_replaced.load(Ordering::Acquire) {
        if let Err(error) = listen(&proxy, &state, &http).await {
            tracing::warn!(%error, "Private service listener unavailable");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn listen(
    proxy: &Arc<NativeProxy>,
    state: &Arc<ServerState>,
    http: &Arc<PrivateHttp>,
) -> io::Result<()> {
    let mesh = TcpListener::bind((proxy.address, proxy.service_port)).await?;
    let path = proxy.path.join("services.sock");
    let uid = unsafe { libc::geteuid() };
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if !metadata.file_type().is_socket() || metadata.uid() != uid {
            return Err(io::Error::other("foreign service socket"));
        }
        std::fs::remove_file(&path)?;
    }
    let local = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let mut jobs = JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    while !proxy.export_replaced.load(Ordering::Acquire) {
        tokio::select! {
            _ = tick.tick() => {}
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {}
            client = local.accept(), if jobs.len() < LIMIT => {
                let (stream, _) = client?;
                if stream.peer_cred()?.uid() == uid {
                    jobs.spawn(handle(proxy.clone(), state.clone(), http.clone(), stream, None));
                }
            }
            client = mesh.accept(), if jobs.len() < LIMIT => {
                let (stream, peer) = client?;
                if proxy.is_server_address(peer.ip()) {
                    jobs.spawn(handle(proxy.clone(), state.clone(), http.clone(), stream, Some(peer.ip())));
                }
            }
        }
    }
    Ok(())
}

struct Active(crate::lb::Backend);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.long_lived_request_finished();
    }
}

async fn read_target(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<ServiceTarget> {
    let size = stream.read_u16().await? as usize;
    if !(1..=200).contains(&size) {
        return Err(io::Error::other("invalid service frame"));
    }
    let mut data = [0; 200];
    stream.read_exact(&mut data[..size]).await?;
    std::str::from_utf8(&data[..size])
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)
}

impl NativeProxy {
    /// Recheck placement on each request, including HTTP keep-alive reuse.
    /// The directory only permits remote forwarding for a local caller.
    pub(crate) fn http_route(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        apps: &crate::instances::ProjectManager,
    ) -> PrivateRoute {
        if self.export_replaced.load(Ordering::Acquire) || target.tcp_port().is_some() {
            return PrivateRoute::Unavailable;
        }
        let destinations = self.directory.read().destinations(target, peer, now());
        let Some(&address) = destinations.first() else {
            return PrivateRoute::Unavailable;
        };
        if address != self.address {
            return PrivateRoute::Remote(HttpRelay {
                source: self.address,
                destinations: destinations
                    .into_iter()
                    .map(|address| SocketAddrV6::new(address, self.service_port, 0, 0))
                    .collect(),
                target: target.clone().into(),
            });
        }
        if matches_release(apps, target) {
            PrivateRoute::Local(target.clone())
        } else {
            PrivateRoute::Unavailable
        }
    }
}

async fn connect_service(
    source: Ipv6Addr,
    destination: SocketAddrV6,
    target: &str,
) -> io::Result<tokio::net::TcpStream> {
    timeout(HANDSHAKE, async {
        let socket = TcpSocket::new_v6()?;
        socket.bind((source, 0).into())?;
        let mut upstream = socket.connect(destination.into()).await?;
        upstream.write_u16(target.len() as u16).await?;
        upstream.write_all(target.as_bytes()).await?;
        Ok(upstream)
    })
    .await?
}

/// Try healthy placements in order. This only fails over before the placement
/// handshake completes, before any request or application bytes are sent.
async fn connect_any(
    source: Ipv6Addr,
    destinations: &[SocketAddrV6],
    target: &str,
) -> io::Result<tokio::net::TcpStream> {
    let deadline = std::time::Instant::now() + CONNECT_FAILOVER_TIMEOUT;
    let mut last_error = None;
    for destination in destinations {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, connect_service(source, *destination, target)).await {
            Ok(Ok(upstream)) => return Ok(upstream),
            Ok(Err(error)) => {
                tracing::debug!(
                    %error,
                    %destination,
                    %target,
                    "Private service placement unavailable; trying another"
                );
                last_error = Some(error);
            }
            Err(_) => {
                last_error = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "private service placement connect timed out",
                ));
                break;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no private service placement")))
}

/// Pingora owns the HTTP request on the forwarding server as well as the
/// destination. The peer handshake is sent once, before the first request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpRelay {
    source: Ipv6Addr,
    destinations: Vec<SocketAddrV6>,
    target: String,
}

impl HttpRelay {
    pub(crate) fn peer(self) -> Box<pingora_core::upstreams::peer::HttpPeer> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let primary = self.destinations[0];
        let mut peer = pingora_core::upstreams::peer::HttpPeer::new(primary, false, String::new());
        // One mesh endpoint serves multiple apps and environments. Never
        // reuse a connection whose first frame selected another target.
        let mut key = DefaultHasher::new();
        self.target.hash(&mut key);
        peer.group_key = key.finish();
        peer.options.custom_l4 = Some(Arc::new(self));
        peer.options.connection_timeout = Some(HANDSHAKE);
        peer.options.read_timeout = Some(RELAY_READ_TIMEOUT);
        peer.options.write_timeout = Some(RELAY_WRITE_TIMEOUT);
        Box::new(peer)
    }
}

#[async_trait::async_trait]
impl pingora_core::connectors::l4::Connect for HttpRelay {
    async fn connect(
        &self,
        _addr: &pingora_core::protocols::l4::socket::SocketAddr,
    ) -> pingora_core::Result<pingora_core::protocols::l4::stream::Stream> {
        connect_any(self.source, &self.destinations, &self.target)
            .await
            .map(Into::into)
            .map_err(|error| {
                pingora_core::Error::because(
                    pingora_core::ErrorType::ConnectError,
                    "Connecting to private HTTP service",
                    error,
                )
            })
    }
}

// A delayed withdrawal must never retarget a cached address after a
// protocol or port change.
fn matches_release(apps: &crate::instances::ProjectManager, target: &ServiceTarget) -> bool {
    let Some(group) = apps.get_project(target.project().as_str()) else {
        return false;
    };
    let config = group.config.read();
    if let Some(name) = target.service() {
        config
            .compose
            .as_ref()
            .and_then(|c| c.services.get(name))
            .is_some_and(|settings| {
                settings.tcp_port == target.tcp_port()
                    && (settings.tcp_port.is_some() || settings.is_http())
            })
    } else {
        config.container_options.tcp_port == target.tcp_port()
    }
}

async fn handle(
    proxy: Arc<NativeProxy>,
    state: Arc<ServerState>,
    http: Arc<PrivateHttp>,
    mut stream: impl AsyncRead
    + AsyncWrite
    + Unpin
    + AsFd
    + Into<pingora_core::protocols::l4::stream::Stream>,
    peer: Option<IpAddr>,
) -> io::Result<()> {
    let fd = stream.as_fd().try_clone_to_owned()?;
    let Some(guard) = state.proxy_requests.register(Some(fd)) else {
        return Ok(());
    };
    let target = timeout(HANDSHAKE, read_target(&mut stream)).await??;
    if proxy.export_replaced.load(Ordering::Acquire) || state.is_draining() {
        return Ok(());
    }
    if target.tcp_port().is_none() {
        let available = proxy.directory.read().has_destination(&target, peer, now());
        if !available {
            return Ok(());
        }
        // From here Pingora owns admission and drain accounting per request,
        // including upgrades, streaming responses and keep-alive reuse.
        drop(guard);
        return http
            .serve(stream.into(), proxy, target, peer)
            .await
            .map_err(io::Error::other);
    }
    let destinations = proxy.directory.read().destinations(&target, peer, now());
    let Some(&address) = destinations.first() else {
        return Ok(());
    };
    guard.mark_long_lived();
    let (mut upstream, _active) = if address == proxy.address {
        let app = target.project().as_str();
        let BackendResolution::Ready { backend, .. } = resolve_service_backend(
            &state.load_balancer,
            &state.cold_start,
            &state.drain_flag(),
            &state.spawn_gate,
            app,
            target.service(),
        )
        .await
        else {
            return Ok(());
        };
        if !matches_release(&state.project_manager, &target) {
            return Ok(());
        }
        let Some(endpoint) = backend.endpoint() else {
            return Ok(());
        };
        backend.request_started();
        backend.request_became_long_lived();
        let active = Active(backend);
        (
            timeout(HANDSHAKE, tokio::net::TcpStream::connect(endpoint)).await??,
            Some(active),
        )
    } else {
        let destinations = destinations
            .into_iter()
            .map(|address| SocketAddrV6::new(address, proxy.service_port, 0, 0))
            .collect::<Vec<_>>();
        let target_frame = String::from(target);
        let upstream = connect_any(proxy.address, &destinations, &target_frame).await?;
        (upstream, None)
    };
    tokio::io::copy_bidirectional(&mut stream, &mut upstream).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::{InstanceState, ProjectConfig};
    use crate::socket::ProjectState;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixStream;

    async fn read_headers(reader: &mut (impl tokio::io::AsyncBufRead + Unpin)) {
        let mut line = String::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                return;
            }
        }
    }

    struct Fixture {
        _data: crate::isolation::fixture::TestDataDir,
        state: Arc<ServerState>,
        instance: Arc<crate::instances::Instance>,
        upstream: TcpListener,
        proxy: Arc<NativeProxy>,
    }

    async fn fixture(service: &str, target: &str) -> Fixture {
        let data = crate::isolation::fixture::TestDataDir::new().unwrap();
        let state = Arc::new(
            ServerState::new(
                data.path().into(),
                Arc::new(crate::tls::CertManager::new(
                    crate::tls::CertManagerConfig {
                        cert_dir: data.path().join("certs"),
                        ..Default::default()
                    },
                )),
                None,
                Default::default(),
            )
            .unwrap(),
        );
        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        std::fs::write(data.path().join("compose.yaml"), "services: {}\n").unwrap();
        let compose: tako_core::compose::ComposeConfig =
            serde_json::from_value(serde_json::json!({
                "file":"compose.yaml","services":{
                    "postgres":{"tcp_port":5432},"redis":{"tcp_port":6379},
                    "web":{"http":true},"sibling":{"http":true}
                }
            }))
            .unwrap();
        let runtime = tako_compose::ComposeRuntime::new(
            data.path().into(),
            compose.clone(),
            std::collections::HashMap::from([(
                "TAKO_DATA_DIR".into(),
                data.path().join("data").display().to_string(),
            )]),
        )
        .unwrap();
        let app = state.project_manager.register_project(ProjectConfig {
            name: "data".into(),
            environment: "production".into(),
            compose: Some(compose),
            ..Default::default()
        });
        let instance = app.allocate_instance();
        instance.set_compose(runtime, "test-id".into(), service.into());
        instance.set_port(upstream.local_addr().unwrap().port());
        app.set_instance_state(&instance, InstanceState::Healthy);
        app.set_state(ProjectState::Running);
        state.load_balancer.register_project(app);
        let now = now();
        let local = super::super::local_services(&state.project_manager, false, now);
        assert_eq!(local.apps, [target.parse().unwrap()].into());
        let (registry, keys, mut directory) = crate::native_services::tests::fixture();
        let lease = tako_network::services::ServiceLease::sign(
            &keys,
            registry.network.id.clone(),
            local.apps,
            now,
        )
        .unwrap();
        directory.replace(&registry, &[lease], now).unwrap();
        let mut proxy = super::super::tests::proxy(data.path(), None);
        proxy.address = registry.network.id.address(&keys.wg_public_key().unwrap());
        proxy.directory = parking_lot::RwLock::new(directory);
        Fixture {
            _data: data,
            state,
            instance,
            upstream,
            proxy: Arc::new(proxy),
        }
    }

    #[tokio::test]
    async fn private_http_holds_the_backend_until_the_response_and_rechecks_keepalive() {
        let target = "data/production/web";
        let f = fixture("web", target).await;
        let (mut client, relay) = UnixStream::pair().unwrap();
        let serve = handle(
            f.proxy.clone(),
            f.state.clone(),
            PrivateHttp::new(&f.state, None).unwrap(),
            relay,
            None,
        );
        let exercise = async {
            client.write_u16(target.len() as u16).await.unwrap();
            client.write_all(target.as_bytes()).await.unwrap();
            // Host cannot redirect the stream to another service.
            let request = b"GET /slow HTTP/1.1\r\nHost: sibling.internal\r\n\r\n";
            client.write_all(request).await.unwrap();
            let (socket, _) = f.upstream.accept().await.unwrap();
            let mut backend = BufReader::new(socket);
            read_headers(&mut backend).await;
            assert_eq!(f.instance.short_in_flight(), 1);
            backend
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n")
                .await
                .unwrap();
            let mut client = BufReader::new(client);
            read_headers(&mut client).await;
            assert_eq!(f.instance.short_in_flight(), 1);
            backend.get_mut().write_all(b"done").await.unwrap();
            let mut body = [0; 4];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"done");
            while f.instance.short_in_flight() != 0 {
                tokio::task::yield_now().await;
            }
            f.proxy.clear();
            client.get_mut().write_all(request).await.unwrap();
            let mut line = String::new();
            client.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("HTTP/1.1 503"), "{line}");
        };
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(serve, exercise)
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn private_http_serves_signed_storage_from_the_selected_app() {
        use tako_core::{StorageBinding, StorageProvider};
        let target = "data/production/web";
        let f = fixture("web", target).await;
        let binding = StorageBinding {
            provider: StorageProvider::Local,
            resource: None,
            bucket: None,
            endpoint: None,
            region: None,
            access_key_id: None,
            secret_access_key: None,
            force_path_style: false,
            public_base_url: None,
            path: Some("storage/uploads".into()),
            signing_key: Some("test-signing-key".into()),
        };
        let app = f
            .state
            .project_manager
            .get_project("data/production")
            .unwrap();
        app.config
            .write()
            .storages
            .insert("uploads".into(), binding);
        let paths = crate::release::app_runtime_data_paths(f._data.path(), "data/production");
        let root = paths.tako.join("storages/objects/storage/uploads/avatars");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a b.txt"), "hello").unwrap();

        let (mut client, relay) = UnixStream::pair().unwrap();
        client.write_u16(target.len() as u16).await.unwrap();
        client.write_all(target.as_bytes()).await.unwrap();
        client.write_all(b"GET /_tako/storages/uploads/avatars/a%20b.txt?expires=4102444800&token=970ee037d59e09374aca4ce2cea30fe57b397bed8e40ecd921dc49496cf05eb9 HTTP/1.1\r\nHost: sibling.internal\r\nConnection: close\r\n\r\n").await.unwrap();
        timeout(
            Duration::from_secs(5),
            handle(
                f.proxy,
                f.state.clone(),
                PrivateHttp::new(&f.state, None).unwrap(),
                relay,
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("hello"));
    }

    #[tokio::test]
    async fn remote_http_releases_idle_requests_and_drains_event_streams() {
        let target = "data/production/web";
        let mut f = fixture("web", target).await;
        let mesh = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let proxy = Arc::get_mut(&mut f.proxy).unwrap();
        proxy.address = Ipv6Addr::UNSPECIFIED;
        proxy.service_port = mesh.local_addr().unwrap().port();
        proxy
            .directory
            .write()
            .set_fixture_address(Ipv6Addr::LOCALHOST);
        let (mut client, relay) = UnixStream::pair().unwrap();
        let serve = handle(
            f.proxy.clone(),
            f.state.clone(),
            PrivateHttp::new(&f.state, None).unwrap(),
            relay,
            None,
        );
        let exercise = async {
            client.write_u16(target.len() as u16).await.unwrap();
            client.write_all(target.as_bytes()).await.unwrap();
            let request = b"GET / HTTP/1.1\r\nHost: web.internal\r\n\r\n";
            client.write_all(request).await.unwrap();
            let mut client = BufReader::new(client);
            let (mut socket, _) = mesh.accept().await.unwrap();
            assert_eq!(
                read_target(&mut socket).await.unwrap(),
                target.parse().unwrap()
            );
            let mut remote = BufReader::new(socket);
            read_headers(&mut remote).await;
            assert_eq!(f.state.proxy_requests.active_count(), 1);
            remote
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            drop(remote);
            read_headers(&mut client).await;
            let mut body = [0; 2];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"ok");
            while f.state.proxy_requests.active_count() != 0 {
                tokio::task::yield_now().await;
            }

            client.get_mut().write_all(request).await.unwrap();
            let (mut socket, _) = mesh.accept().await.unwrap();
            assert_eq!(
                read_target(&mut socket).await.unwrap(),
                target.parse().unwrap()
            );
            let mut remote = BufReader::new(socket);
            read_headers(&mut remote).await;
            remote.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n5\r\ndata\n\r\n").await.unwrap();
            read_headers(&mut client).await;
            assert_eq!(f.state.proxy_requests.active_count(), 1);
            f.state.proxy_requests.begin_drain();
            client.read_to_end(&mut Vec::new()).await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(serve, exercise)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(f.state.proxy_requests.active_count(), 0);
    }

    #[tokio::test]
    async fn named_service_round_trips_binary_data_and_preserves_half_close() {
        let target = "data/production/postgres:5432";
        let Fixture {
            _data,
            state,
            upstream,
            proxy,
            ..
        } = fixture("postgres", target).await;
        let (mut client, relay) = UnixStream::pair().unwrap();
        let bytes = b"\0\0\0\x08\x04\xd2\x16\x2f";
        let send = async {
            client.write_u16(target.len() as u16).await.unwrap();
            client.write_all(target.as_bytes()).await.unwrap();
            client.write_all(bytes).await.unwrap();
            client.shutdown().await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"N");
        };
        let respond = async {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut payload = Vec::new();
            socket.read_to_end(&mut payload).await.unwrap();
            assert_eq!(payload, bytes);
            socket.write_all(b"N").await.unwrap();
        };
        let (result, (), ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                handle(
                    proxy,
                    state.clone(),
                    PrivateHttp::new(&state, None).unwrap(),
                    relay,
                    None
                ),
                send,
                respond
            )
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn http_relay_peer_sets_bounded_upstream_timeouts() {
        let relay = HttpRelay {
            source: Ipv6Addr::LOCALHOST,
            destinations: vec![SocketAddrV6::new(Ipv6Addr::LOCALHOST, 9849, 0, 0)],
            target: "data/production/web".into(),
        };
        let peer = relay.peer();
        assert_eq!(peer.options.connection_timeout, Some(HANDSHAKE));
        assert_eq!(peer.options.read_timeout, Some(RELAY_READ_TIMEOUT));
        assert_eq!(peer.options.write_timeout, Some(RELAY_WRITE_TIMEOUT));
    }

    #[tokio::test]
    async fn private_relay_connect_fails_over_before_sending_request_data() {
        let dead = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let live = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let live_port = live.local_addr().unwrap().port();
        let target = "data/production/web";
        let accept = tokio::spawn(async move {
            let (mut socket, _) = live.accept().await.unwrap();
            assert_eq!(
                read_target(&mut socket).await.unwrap(),
                target.parse().unwrap()
            );
        });
        let destinations = [
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, dead_port, 0, 0),
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, live_port, 0, 0),
        ];
        let upstream = timeout(
            Duration::from_secs(5),
            connect_any(Ipv6Addr::LOCALHOST, &destinations, target),
        )
        .await
        .unwrap()
        .unwrap();
        drop(upstream);
        accept.await.unwrap();
    }
}
