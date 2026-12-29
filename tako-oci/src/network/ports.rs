//! Ordinary ports are confined to IPv4 loopback. Only the two private broker
//! ports may bind a WireGuard ULA. The host helper never connects outbound.
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::{
    collections::HashMap,
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, TcpListener},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
    task::JoinSet,
};

pub(super) const SOCKET: &str = "listeners.sock";
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FORWARDS: usize = 1024;

type Reservations = HashMap<[u8; 32], HashMap<u16, TcpListener>>;

fn listener_ip(peer: Option<Ipv6Addr>, port: u16) -> io::Result<IpAddr> {
    match peer {
        None => Ok(Ipv4Addr::LOCALHOST.into()),
        Some(ip) if ip.is_unique_local() && (9852..=9857).contains(&port) => Ok(ip.into()),
        _ => Err(io::Error::other("Invalid private system listener")),
    }
}

fn send(
    stream: &impl AsFd,
    reserved: &mut HashMap<u16, TcpListener>,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
) -> io::Result<()> {
    let ip = listener_ip(peer, port)?;
    if (1..1024).contains(&port) {
        return Err(io::Error::other("privileged port"));
    }
    let socket = match reserved.entry(slot) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            let socket = TcpListener::bind((ip, port))?;
            // The proxy can release an entire cold-start queue at once.
            // Linux lets listen() resize a bound listener. The standard
            // 128-entry backlog otherwise forces TCP retransmission even
            // when the forwarder still has capacity. Keep admission bounded
            // separately by the existing per-task semaphore.
            rustix::net::listen(&socket, MAX_FORWARDS as i32)?;
            socket.set_nonblocking(true)?;
            entry.insert(socket)
        }
        std::collections::hash_map::Entry::Occupied(entry) => {
            let socket = entry.into_mut();
            if socket.local_addr()?.ip() != ip || (port != 0 && socket.local_addr()?.port() != port)
            {
                return Err(io::Error::other("Conflicting listener lease"));
            }
            socket
        }
    };
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut buffer = SendAncillaryBuffer::new(&mut space);
    let fds = [socket.as_fd()];
    if !buffer.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("listener descriptor buffer"));
    }
    sendmsg(
        stream,
        &[IoSlice::new(b"L")],
        &mut buffer,
        SendFlags::NOSIGNAL,
    )?;
    Ok(())
}

// v0, operation, task digest, slot and requested port, optional ULA.
const FRAME: usize = 54;

pub async fn check_owner(path: &Path) -> io::Result<()> {
    let mut stream = tokio::net::UnixStream::connect(path.join(SOCKET)).await?;
    let mut frame = [0; FRAME];
    frame[1] = b'?';
    stream.write_all(&frame).await?;
    if stream.read_u8().await? != b'!' {
        return Err(io::Error::other("invalid network owner response"));
    }
    Ok(())
}

pub(super) async fn broker(listener: tokio::net::UnixListener) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    // Retain the original file descriptions across a supervisor crash. The
    // kernel keeps pending connections queued until the new accept loop runs.
    let mut bank = Reservations::new();
    loop {
        let (mut request, _) = listener.accept().await?;
        let mut frame = [0; FRAME];
        if !request.peer_cred().is_ok_and(|cred| cred.uid() == uid)
            || !matches!(
                tokio::time::timeout(TIMEOUT, request.read_exact(&mut frame)).await,
                Ok(Ok(_))
            )
            || frame[0] != 0
        {
            continue;
        }
        let mut id = [0; 32];
        id.copy_from_slice(&frame[2..34]);
        match frame[1] {
            b'?' => {
                let _ = request.write_all(b"!").await;
            }
            b'B' | b'P' => {
                let peer = (frame[1] == b'P')
                    .then(|| Ipv6Addr::from(<[u8; 16]>::try_from(&frame[38..]).unwrap()));
                let port = u16::from_be_bytes([frame[36], frame[37]]);
                let slot = u16::from_be_bytes([frame[34], frame[35]]);
                if let Err(e) = send(&request, bank.entry(id).or_default(), slot, port, peer) {
                    tracing::warn!(port, error = %e, "Cannot reserve listener");
                }
            }
            b'R' => {
                bank.remove(&id);
                let _ = request.write_all(b"R").await;
            }
            _ => continue,
        }
    }
}

fn request(
    path: &Path,
    id: &str,
    op: u8,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
) -> io::Result<UnixStream> {
    let mut frame = [0; FRAME];
    frame[1] = op;
    hex::decode_to_slice(id, &mut frame[2..34]).map_err(io::Error::other)?;
    frame[34..36].copy_from_slice(&slot.to_be_bytes());
    frame[36..38].copy_from_slice(&port.to_be_bytes());
    if let Some(ip) = peer {
        frame[38..].copy_from_slice(&ip.octets());
    }
    let mut stream = UnixStream::connect(path.join(SOCKET))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.write_all(&frame)?;
    Ok(stream)
}

pub(super) fn release(path: &Path, id: &str) -> io::Result<()> {
    let mut stream = request(path, id, b'R', 0, 0, None)?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    if reply != *b"R" {
        return Err(io::Error::other("Listener release not acknowledged"));
    }
    Ok(())
}

#[cfg(test)]
fn reserve(path: &Path, id: &str, slot: u16, port: u16) -> io::Result<TcpListener> {
    reserve_at(path, id, slot, port, None)
}

pub(super) fn reserve_at(
    path: &Path,
    id: &str,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
) -> io::Result<TcpListener> {
    let ip = listener_ip(peer, port)?;
    let stream = request(
        path,
        id,
        if peer.is_some() { b'P' } else { b'B' },
        slot,
        port,
        peer,
    )?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut buffer = RecvAncillaryBuffer::new(&mut space);
    let mut reply = [0];
    recvmsg(
        &stream,
        &mut [IoSliceMut::new(&mut reply)],
        &mut buffer,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let fd = buffer
        .drain()
        .find_map(|msg| match msg {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        })
        .ok_or_else(|| io::Error::other(format!("listener {port} unavailable")))?;
    let socket = TcpListener::from(fd);
    let addr = socket.local_addr()?;
    if reply != *b"L" || addr.ip() != ip || (port != 0 && port != addr.port()) {
        return Err(io::Error::other("unexpected listener address"));
    }
    Ok(socket)
}

pub(super) type Route = (TcpListener, SocketAddrV4);

/// Dropping the task's JoinSet cancels the listener and all copies before an
/// address can be reused. Existing requests drain at the proxy before removal.
pub(super) fn forward(routes: Vec<Route>) -> io::Result<JoinSet<()>> {
    let mut listeners = JoinSet::new();
    let permits = Arc::new(Semaphore::new(MAX_FORWARDS));
    for (listener, target) in routes {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let permits = permits.clone();
        listeners.spawn(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = active.join_next(), if !active.is_empty() => {},
                    accepted = listener.accept() => {
                        let Ok((mut incoming, _)) = accepted else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        };
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            continue;
                        };
                        active.spawn(async move {
                            let _permit = permit;
                            let connect = tokio::net::TcpStream::connect(target);
                            let Ok(Ok(mut upstream)) = tokio::time::timeout(TIMEOUT, connect).await else {
                                return;
                            };
                            let _ = incoming.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = tokio::io::copy_bidirectional(&mut incoming, &mut upstream).await;
                        });
                    }
                }
            }
        });
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broker_hands_off_only_loopback_and_forwards_half_close() {
        use tokio::{
            io::AsyncWriteExt,
            net::{TcpStream, UnixListener},
        };
        let directory = tempfile::tempdir().unwrap();
        let socket = UnixListener::bind(directory.path().join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "a".repeat(64);
        let client = reserve(directory.path(), &task, 0, 0).unwrap();
        let port = client.local_addr().unwrap().port();
        assert!(reserve(directory.path(), &"b".repeat(64), 0, port).is_err());
        assert!(reserve(directory.path(), &task, 1, 80).is_err());
        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, peer.local_addr().unwrap().port());
        let mut listeners = forward(vec![(client, target)]).unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stream.write_all(b"hello").await.unwrap();
        stream.shutdown().await.unwrap();
        let (mut server, _) = peer.accept().await.unwrap();
        let mut data = Vec::new();
        server.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, b"hello");
        server.write_all(b"world").await.unwrap();
        let mut response = [0; 5];
        stream.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"world");
        listeners.shutdown().await;
        job.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn published_listener_queues_a_wake_burst_before_accept() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let socket = tokio::net::UnixListener::bind(root.join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "d".repeat(64);
        let listener = reserve(root, &task, 0, 0).unwrap();
        let address = listener.local_addr().unwrap();
        // Exceed the standard listener's default backlog while keeping
        // descriptor use modest on small runners. Linux caps listen() at
        // somaxconn, including in network namespaces with lower limits.
        let limit = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
            .unwrap()
            .trim()
            .parse::<usize>()
            .unwrap()
            .min(256);
        let mut pending = Vec::new();
        tokio::time::timeout(TIMEOUT, async {
            for _ in 0..limit {
                pending.push(tokio::net::TcpStream::connect(address).await.unwrap());
            }
        })
        .await
        .expect("published listener dropped queued connections");
        drop(pending);
        drop(listener);
        release(root, &task).unwrap();
        job.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reservation_survives_runtime_exit_with_queued_connection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let socket = tokio::net::UnixListener::bind(root.join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "c".repeat(64);
        let first = reserve(root, &task, 0, 0).unwrap();
        let address = first.local_addr().unwrap();
        drop(first);
        assert!(TcpListener::bind(address).is_err());
        let pending = tokio::net::TcpStream::connect(address).await.unwrap();
        let recovered = reserve(root, &task, 0, address.port()).unwrap();
        assert_eq!(recovered.local_addr().unwrap(), address);
        let (accepted, peer) = recovered.accept().unwrap();
        assert_eq!(peer, pending.local_addr().unwrap());
        drop((accepted, pending, recovered));
        release(root, &task).unwrap();
        release(root, &task).unwrap();
        assert!(reserve(root, &"d".repeat(64), 0, address.port()).is_ok());
        job.abort();
    }
}

#[test]
fn private_listeners_are_never_wildcard_or_public() {
    for ip in ["::", "::1", "::ffff:127.0.0.1", "2001:db8::1", "fe80::1"] {
        assert!(listener_ip(Some(ip.parse().unwrap()), 9852).is_err());
    }
    let private = Some("fd00::1".parse().unwrap());
    assert!(listener_ip(private, 9852).is_ok());
    for port in 9853..=9857 {
        assert!(listener_ip(private, port).is_ok());
    }
    assert!(listener_ip(private, 9858).is_err());
    assert!(listener_ip(private, 0).is_err());
    assert!(listener_ip(private, 5432).is_err());
}
