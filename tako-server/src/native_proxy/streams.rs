//! Each runtime relay passes its chosen deployment identity through a private
//! Unix socket. Only effective WireGuard servers can send a second hop.
use super::{NativeProxy, ServerState, now};
use crate::proxy::{BackendResolution, PrivateHttp, resolve_service_backend};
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

const PORT: u16 = 9849;
const LIMIT: usize = 512;
const HANDSHAKE: Duration = Duration::from_secs(4);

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
    let mesh = TcpListener::bind((proxy.address, PORT)).await?;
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
    pub(crate) fn admits_http(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        apps: &crate::instances::AppManager,
    ) -> bool {
        !self.export_replaced.load(Ordering::Acquire)
            && target.tcp_port().is_none()
            && self.directory.read().destination(target, peer, now()) == Some(self.address)
            && matches_release(apps, target)
    }
}

// A delayed withdrawal must never retarget a cached address after a
// protocol or port change.
fn matches_release(apps: &crate::instances::AppManager, target: &ServiceTarget) -> bool {
    let Some(group) = apps.get_app(target.app().as_str()) else {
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
    let Some(address) = proxy.directory.read().destination(&target, peer, now()) else {
        return Ok(());
    };
    if target.tcp_port().is_some() {
        guard.mark_long_lived();
    } else if address == proxy.address {
        // From here Pingora owns admission and drain accounting per request,
        // including upgrades, streaming responses and keep-alive reuse.
        drop(guard);
        return http
            .serve(stream.into(), proxy, target, peer)
            .await
            .map_err(io::Error::other);
    }
    let (mut upstream, _active) = if address == proxy.address {
        let app = target.app().as_str();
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
        if !matches_release(&state.app_manager, &target) {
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
        let socket = TcpSocket::new_v6()?;
        socket.bind((proxy.address, 0).into())?;
        let mut upstream = timeout(HANDSHAKE, socket.connect((address, PORT).into())).await??;
        let name = String::from(target);
        upstream.write_u16(name.len() as u16).await?;
        upstream.write_all(name.as_bytes()).await?;
        (upstream, None)
    };
    tokio::io::copy_bidirectional(&mut stream, &mut upstream).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::{AppConfig, InstanceState};
    use crate::socket::AppState;
    use tokio::net::UnixStream;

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
        let app = state.app_manager.register_app(AppConfig {
            name: "data".into(),
            environment: "production".into(),
            compose: Some(compose),
            ..Default::default()
        });
        let instance = app.allocate_instance();
        instance.set_compose(runtime, "test-id".into(), service.into());
        instance.set_port(upstream.local_addr().unwrap().port());
        app.set_instance_state(&instance, InstanceState::Healthy);
        app.set_state(AppState::Running);
        state.load_balancer.register_app(app);
        let now = now();
        let local = super::super::local_services(&state.app_manager, false, now);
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
        use tokio::io::{AsyncBufReadExt, BufReader};

        let target = "data/production/web";
        let f = fixture("web", target).await;
        let (mut client, relay) = UnixStream::pair().unwrap();
        let serve = handle(
            f.proxy.clone(),
            f.state.clone(),
            PrivateHttp::new(&f.state).unwrap(),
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
            let mut line = String::new();
            loop {
                line.clear();
                assert!(backend.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            assert_eq!(f.instance.short_in_flight(), 1);
            backend
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n")
                .await
                .unwrap();
            let mut client = BufReader::new(client);
            loop {
                line.clear();
                assert!(client.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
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
            line.clear();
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
                    PrivateHttp::new(&state).unwrap(),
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
}
