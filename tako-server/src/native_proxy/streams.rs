//! Each runtime relay passes its chosen deployment identity through a private
//! Unix socket. Only effective WireGuard servers can send a second hop.
use super::{NativeProxy, ServerState, now};
use crate::proxy::{BackendResolution, resolve_service_backend};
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

pub(super) async fn serve(proxy: Arc<NativeProxy>, state: Arc<ServerState>) {
    while !proxy.export_replaced.load(Ordering::Acquire) {
        if let Err(error) = listen(&proxy, &state).await {
            tracing::warn!(%error, "Private service listener unavailable");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn listen(proxy: &Arc<NativeProxy>, state: &Arc<ServerState>) -> io::Result<()> {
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
                    jobs.spawn(handle(proxy.clone(), state.clone(), stream, None));
                }
            }
            client = mesh.accept(), if jobs.len() < LIMIT => {
                let (stream, peer) = client?;
                if proxy.is_server_address(peer.ip()) {
                    jobs.spawn(handle(proxy.clone(), state.clone(), stream, Some(peer.ip())));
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

async fn handle(
    proxy: Arc<NativeProxy>,
    state: Arc<ServerState>,
    mut stream: impl AsyncRead + AsyncWrite + Unpin + AsFd,
    peer: Option<IpAddr>,
) -> io::Result<()> {
    let fd = stream.as_fd().try_clone_to_owned()?;
    let Some(guard) = state.proxy_requests.register(Some(fd)) else {
        return Ok(());
    };
    guard.mark_long_lived();
    let target = timeout(HANDSHAKE, read_target(&mut stream)).await??;
    if proxy.export_replaced.load(Ordering::Acquire) || state.is_draining() {
        return Ok(());
    }
    let Some(address) = proxy.directory.read().destination(&target, peer, now()) else {
        return Ok(());
    };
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
        // A delayed withdrawal must not route a cached TCP address to the
        // replacement service after a protocol or port change.
        if let Some(name) = target.service() {
            let Some(group) = state.app_manager.get_app(app) else {
                return Ok(());
            };
            let config = group.config.read();
            let Some(settings) = config.compose.as_ref().and_then(|c| c.services.get(name)) else {
                return Ok(());
            };
            if settings.tcp_port != target.tcp_port()
                || (settings.tcp_port.is_none() && !settings.is_http())
            {
                return Ok(());
            }
        } else if state
            .app_manager
            .get_app(app)
            .is_none_or(|app| app.config.read().container_options.tcp_port != target.tcp_port())
        {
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

    #[tokio::test]
    async fn named_service_round_trips_binary_data_and_preserves_half_close() {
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
        let compose: tako_core::compose::ComposeConfig = serde_json::from_value(serde_json::json!({
            "file":"compose.yaml","services":{"postgres":{"tcp_port":5432},"redis":{"tcp_port":6379}}
        })).unwrap();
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
        instance.set_compose(runtime, "pg-id".into(), "postgres".into());
        instance.set_port(upstream.local_addr().unwrap().port());
        app.set_instance_state(&instance, InstanceState::Healthy);
        app.set_state(AppState::Running);
        state.load_balancer.register_app(app);
        let now = now();
        let local = super::super::local_services(&state.app_manager, false, now);
        let target = "data/production/postgres:5432";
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
            tokio::join!(handle(Arc::new(proxy), state, relay, None), send, respond)
        })
        .await
        .unwrap();
        result.unwrap();
    }
}
