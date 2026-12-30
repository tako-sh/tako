//! PostgreSQL v3 on the private deployment socket. The binding token is the
//! driver's password. No cluster credentials or user-supplied startup options
//! cross the boundary. After login, the driver talks directly to PostgreSQL.
use super::Database;
use crate::{
    DatabaseHost, DatabaseId,
    host::{ActiveGuard, Resolved},
    http::Access,
};
use anyhow::{Context, Result, bail, ensure};
use bytes::BytesMut;
use postgres_protocol::{
    authentication::sasl::{ChannelBinding, ScramSha256},
    message::frontend,
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::OwnedSemaphorePermit,
    time::timeout,
};

enum Credentials {
    Binding(String),
    Peer(String, DatabaseId, String),
}
impl Credentials {
    fn resolve(&self, host: &DatabaseHost, access: &Access, ip: IpAddr) -> Option<Resolved> {
        match (self, access) {
            (Self::Binding(token), Access::Apps) => host.resolve_postgres(token, None),
            (Self::Binding(token), Access::App(app)) => host.resolve_postgres(token, Some(app)),
            (Self::Peer(scope, id, key), Access::Peers { allow })
                if allow(ip) && !crate::host::runtime_scope(scope) =>
            {
                host.resolve_remote(ip, scope, id, key)
            }
            _ => None,
        }
    }
}

async fn packet(socket: &mut (impl AsyncRead + Unpin), max: usize) -> Result<Vec<u8>> {
    let size = socket.read_u32().await? as usize;
    ensure!((5..=max).contains(&size), "invalid packet size");
    let mut data = vec![0; size - 4];
    socket.read_exact(&mut data).await?;
    Ok(data)
}

async fn login(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    access: &Access,
    ip: IpAddr,
) -> Result<Credentials> {
    if let Access::Peers { allow } = access {
        ensure!(allow(ip), "unknown peer");
        let (scope, id, key): (String, String, String) =
            serde_json::from_slice(&packet(socket, 4096).await?)?;
        return Ok(Credentials::Peer(
            scope,
            DatabaseId::parse(&id).map_err(anyhow::Error::msg)?,
            key,
        ));
    }
    for _ in 0..3 {
        let frame = packet(socket, 10_000).await?;
        let code = u32::from_be_bytes(frame.get(..4).context("startup")?.try_into()?);
        if matches!(code, 80877103 | 80877104) && frame.len() == 4 {
            // TLS and GSS negotiation on a local-only socket.
            socket.write_all(b"N").await?;
            continue;
        }
        ensure!(code >> 16 == 3, "expected PostgreSQL v3");
        socket.write_all(b"R\0\0\0\x08\0\0\0\x03").await?;
        ensure!(socket.read_u8().await? == b'p', "password required");
        let token = packet(socket, 256).await?;
        return Ok(Credentials::Binding(
            std::str::from_utf8(token.strip_suffix(&[0]).context("password")?)?.into(),
        ));
    }
    bail!("too many startup messages")
}

async fn challenge(socket: &mut TcpStream, code: u32) -> Result<Vec<u8>> {
    ensure!(
        socket.read_u8().await? == b'R',
        "writer authentication failed"
    );
    let frame = packet(socket, 65536).await?;
    ensure!(
        frame.starts_with(&code.to_be_bytes()),
        "unexpected writer authentication"
    );
    Ok(frame[4..].to_vec())
}

async fn writer(address: std::net::SocketAddr, identity: &super::Identity) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(address).await?;
    stream.set_nodelay(true)?;
    let name = identity.name();
    let mut buf = BytesMut::new();
    frontend::startup_message(
        [
            ("user", name.as_str()),
            ("database", name.as_str()),
            ("client_encoding", "UTF8"),
        ],
        &mut buf,
    )?;
    stream.write_all(&buf.split()).await?;
    let mechanisms = challenge(&mut stream, 10).await?;
    ensure!(
        mechanisms
            .split(|&ch| ch == 0)
            .any(|m| m == b"SCRAM-SHA-256"),
        "writer requires SCRAM"
    );
    let mut sasl = ScramSha256::new(identity.password.as_bytes(), ChannelBinding::unsupported());
    frontend::sasl_initial_response("SCRAM-SHA-256", sasl.message(), &mut buf)?;
    stream.write_all(&buf.split()).await?;
    sasl.update(&challenge(&mut stream, 11).await?)?;
    frontend::sasl_response(sasl.message(), &mut buf)?;
    stream.write_all(&buf).await?;
    sasl.finish(&challenge(&mut stream, 12).await?)?;
    // AuthenticationOk and the remaining startup messages go to the client.
    Ok(stream)
}

// Retry only before handing the driver a connection. A SQL packet is
// never sent twice, even if a gateway dies just after a COMMIT.
async fn forward(peers: impl Iterator<Item = SocketAddr>, frame: &[u8]) -> Result<TcpStream> {
    for peer in peers {
        let attempt = async {
            let mut remote =
                timeout(Duration::from_millis(900), TcpStream::connect(peer)).await??;
            remote.set_nodelay(true)?;
            remote.write_u32((frame.len() + 4) as u32).await?;
            remote.write_all(frame).await?;
            ensure!(remote.read_u8().await? == 1, "gateway denied the grant");
            Ok::<_, anyhow::Error>(remote)
        };
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(4), attempt).await {
            return Ok(stream);
        }
    }
    bail!("no SQL gateway available")
}

enum Route {
    Bound(Resolved),
    Replicated(super::Identity),
}

struct Session {
    credentials: Credentials,
    route: Route,
    stream: TcpStream,
    _guard: Option<(ActiveGuard, OwnedSemaphorePermit)>,
}

impl Session {
    async fn valid(
        route: &Route,
        peer: SocketAddr,
        credentials: &Credentials,
        host: &DatabaseHost,
        access: &Access,
        ip: IpAddr,
    ) -> bool {
        let Route::Bound(route) = route else {
            let (
                Route::Replicated(login),
                Credentials::Peer(scope, name, key),
                Access::Peers { allow },
            ) = (route, credentials, access)
            else {
                return false;
            };
            if !allow(ip) {
                return false;
            }
            let Some(reader) = host.inner.gateway.read().clone() else {
                return false;
            };
            return reader
                .lookup(scope, name, key, false)
                .await
                .is_ok_and(|(writer, identity)| writer == peer && &identity == login);
        };
        match (route, credentials.resolve(host, access, ip)) {
            (
                Resolved::Serve { database, .. },
                Some(Resolved::Serve {
                    database: other, ..
                }),
            ) => Arc::ptr_eq(database, &other) && database.serving(),
            (
                Resolved::Forward {
                    database,
                    scope,
                    key,
                    ..
                },
                Some(Resolved::Forward {
                    alternates,
                    database: d,
                    upstream: u,
                    scope: s,
                    key: k,
                }),
            ) => {
                database == &d
                    && (peer == u || alternates.contains(&peer))
                    && scope == &s
                    && key == &k
            }
            _ => false,
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Route::Bound(Resolved::Serve { database, .. }) = &self.route {
            database.mark_changed();
        }
    }
}

async fn open(
    host: &DatabaseHost,
    access: &Access,
    ip: IpAddr,
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> Result<Session> {
    let credentials = login(socket, access, ip).await?;
    let gateway = host.inner.gateway.read().clone();
    if let (Credentials::Peer(scope, name, key), Some(gateway)) = (&credentials, gateway) {
        ensure!(!crate::host::runtime_scope(scope), "invalid SQL scope");
        let (addr, identity) = gateway.lookup(scope, name, key, false).await?;
        let stream = writer(addr, &identity).await?;
        // A cached grant can predate a replacement. Recheck after connecting
        // so a late login cannot escape the owner's session drain.
        let (_, current) = gateway.lookup(scope, name, key, true).await?;
        ensure!(current == identity, "SQL grant changed while connecting");
        return Ok(Session {
            credentials,
            route: Route::Replicated(identity),
            stream,
            _guard: None,
        });
    }
    let route = credentials
        .resolve(host, access, ip)
        .context("invalid grant")?;
    let (stream, guard) = match &route {
        Resolved::Forward {
            database,
            upstream,
            alternates,
            scope,
            key,
        } => {
            let frame = serde_json::to_vec(&(scope, database.as_str(), key))?;
            let peers = std::iter::once(*upstream).chain(alternates.iter().copied());
            (forward(peers, &frame).await?, None)
        }
        Resolved::Serve { database, .. } => {
            ensure!(super::is_postgres(&database.path), "invalid database");
            let guard = host.admit(database).await?;
            let path = database.path.clone();
            let external = *host.inner.writer.read();
            let (addr, login) = tokio::task::spawn_blocking(move || -> Result<_> {
                if let Some(addr) = external {
                    return Ok((addr, super::Identity::read(&path)?));
                }
                let db = Database::open(&path)?;
                Ok((db.cluster.address, db.identity))
            })
            .await??;
            let remote = writer(addr, &login).await?;
            database.mark_changed();
            (remote, Some(guard))
        }
        _ => bail!("database unavailable"),
    };
    Ok(Session {
        credentials,
        route: Route::Bound(route),
        stream,
        _guard: guard,
    })
}

pub(crate) async fn serve(
    host: &DatabaseHost,
    access: &Access,
    ip: IpAddr,
    mut socket: impl AsyncRead + AsyncWrite + Unpin,
) {
    let mut closed = host.inner.closings.subscribe();
    let Ok(Ok(mut session)) =
        timeout(Duration::from_secs(15), open(host, access, ip, &mut socket)).await
    else {
        let error = b"SFATAL\0C08004\0MDatabase unavailable or binding denied\0\0";
        let _ = socket.write_u8(b'E').await;
        let _ = socket.write_u32((error.len() + 4) as u32).await;
        let _ = socket.write_all(error).await;
        return;
    };
    let Ok(peer) = session.stream.peer_addr() else {
        return;
    };
    if matches!(access, Access::Peers { .. }) && socket.write_u8(1).await.is_err() {
        return;
    }
    let mut check = tokio::time::interval(Duration::from_millis(500));
    // Keep one copy future alive so a grant check never loses buffered data.
    let Session {
        stream,
        credentials,
        route,
        ..
    } = &mut session;
    let relay = tokio::io::copy_bidirectional(&mut socket, stream);
    tokio::pin!(relay);
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            _ = check.tick() => {
                if !matches!(timeout(Duration::from_secs(3), Session::valid(route,peer,credentials,host,access,ip)).await, Ok(true)) {
                    break;
                }
            },
            _ = &mut relay => break,
        }
    }
}
