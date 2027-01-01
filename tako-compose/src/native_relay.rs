//! The private service relay lives in the runtime owner's user and network
//! namespaces. Only the managed bridge can reach the host's Unix sockets.
use crate::NativeNetwork;
use socket2::{Domain, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::{
        fd::AsFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    },
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream, UdpSocket, UnixStream, unix::pipe::Receiver},
    task::JoinSet,
    time::{sleep, timeout},
};

const DNS_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_QUERY: usize = 4096;
const MAX_DNS_JOBS: usize = 256;
/// Concurrent forwarded connections allowed per private service listener.
/// Each listener has its own budget and applies accept backpressure when full,
/// so one busy database cannot starve other services.
const MAX_SERVICE_CONNECTIONS: usize = 256;
const MAX_SERVICE_LISTENERS: usize = 127;

fn rules(network: &NativeNetwork) -> String {
    let bridge = network.bridge();
    let subnet = network.subnet();
    let gateway = network.gateway();
    let [a, b, slot, _] = gateway.octets();
    let services = format!("{a}.{b}.{slot}.128/25");
    format!(
        r#"
add table bridge {bridge}
flush table bridge {bridge}
table bridge {bridge} {{
 chain forward {{ type filter hook forward priority -100; policy accept;
   meta ibrname "{bridge}" drop
 }}
}}
add table inet {bridge}
flush table inet {bridge}
table inet {bridge} {{
 chain input {{ type filter hook input priority -100; policy accept;
   iifname "lo" ip daddr {gateway} udp dport 53 accept
   iifname "lo" ip daddr {gateway} tcp dport 53 accept
   # Aardvark reaches this local gateway via lo. Its ephemeral reply
   # socket has the gateway address too, so accept the reverse direction.
   iifname "lo" ip saddr {gateway} ip daddr {gateway} udp sport 53 accept
   iifname "lo" ip saddr {gateway} ip daddr {gateway} tcp sport 53 accept
   iifname "{bridge}" ip saddr {subnet} ip daddr {gateway} tcp dport 53 accept
   iifname "{bridge}" ip saddr {subnet} ip daddr {services} meta l4proto tcp accept
   ip daddr {services} drop
   iifname "{bridge}" ip saddr {subnet} ip daddr {gateway} udp dport 53 accept
   ip daddr {gateway} drop
   iifname "{bridge}" drop
 }}
 chain forward {{ type filter hook forward priority -100; policy accept;
   iifname "{bridge}" drop
   oifname "{bridge}" drop
 }}
}}
"#
    )
}

fn bind(gateway: Ipv4Addr, port: u16, kind: Type) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, kind, None)?;
    socket.set_nonblocking(true)?;
    socket.set_reuse_address(true)?;
    // Netavark assigns this address when the first service attaches.
    socket.set_freebind_v4(true)?;
    socket.bind(&SocketAddrV4::new(gateway, port).into())?;
    if kind == Type::STREAM {
        socket.listen(128)?;
    }
    Ok(socket)
}

async fn resolve(dir: &Path, slot: u8, query: &[u8], udp: bool) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(dir.join("compose-dns.sock")).await?;
    stream.write_u8(slot).await?;
    stream.write_u8(u8::from(udp)).await?;
    stream.write_u16(query.len() as u16).await?;
    stream.write_all(query).await?;
    let mut answer = vec![0; stream.read_u16().await? as usize];
    stream.read_exact(&mut answer).await?;
    Ok(answer)
}

async fn tcp_dns(dir: &Path, slot: u8, mut client: TcpStream) -> io::Result<()> {
    let len = client.read_u16().await? as usize;
    if len > MAX_QUERY {
        return Ok(());
    }
    let mut query = vec![0; len];
    client.read_exact(&mut query).await?;
    let answer = resolve(dir, slot, &query, false).await?;
    client.write_u16(answer.len() as u16).await?;
    client.write_all(&answer).await
}

// The trusted relay supplies the signed target before copying the client
// stream. HTTP Host headers and database payloads cannot change the target.
async fn forward(mut client: TcpStream, path: &Path, target: &str) -> io::Result<()> {
    let mut upstream = timeout(DNS_TIMEOUT, UnixStream::connect(path)).await??;
    upstream.write_u16(target.len() as u16).await?;
    upstream.write_all(target.as_bytes()).await?;
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

async fn listen(
    listener: TcpListener,
    path: std::path::PathBuf,
    target: String,
    limit: Arc<tokio::sync::Semaphore>,
) -> io::Result<()> {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {}
            accepted = listener.accept(), if limit.available_permits() > 0 => {
                let (client, _) = accepted?;
                // This task is the only consumer of this listener's semaphore.
                let permit = limit
                    .clone()
                    .try_acquire_owned()
                    .expect("checked available private service permit");
                let (target, path) = (target.clone(), path.clone());
                jobs.spawn(async move {
                    let _permit = permit;
                    forward(client, &path, &target).await
                });
            }
        }
    }
}

async fn serve(dir: &Path, gateway: Ipv4Addr, dns: TcpListener, udp: UdpSocket) -> io::Result<()> {
    let [a, b, slot, _] = gateway.octets();
    let book = dir.join(format!("service-addresses-{slot}.json"));
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    let mut listeners = JoinSet::new();
    let mut configured: Vec<(String, u16)> = Vec::new();
    let udp = Arc::new(udp);
    let mut jobs = JoinSet::new();
    let mut packet = [0; MAX_QUERY + 1];
    let directory = Arc::new(dir.to_owned());
    loop {
        tokio::select! {
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {}
            Some(result) = listeners.join_next(), if !listeners.is_empty() => {
                return result?;
            }
            _ = timer.tick() => {
                // Slots are append-only. A revoked service has no live placement
                // at the server even if a client retained the old address.
                let data = match tokio::fs::read(&book).await {
                    Ok(data) => data,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                let entries: Vec<(String, u16)> = serde_json::from_slice(&data)?;
                if entries.len() > MAX_SERVICE_LISTENERS {
                    return Err(io::Error::other("too many service listeners"))
                }
                if entries
                    .iter()
                    .any(|(target, port)| target.len() > 200 || *port == 0)
                {
                    return Err(io::Error::other("invalid private service"))
                }
                if entries.len() < configured.len()
                    || configured.iter().zip(&entries).any(|(old, new)| old != new)
                {
                    return Err(io::Error::other("private service address book changed"))
                }
                for (index, (target, port)) in
                    entries.iter().cloned().enumerate().skip(configured.len())
                {
                    let ip = Ipv4Addr::new(a, b, slot, 128 + index as u8);
                    let listener = TcpListener::from_std(bind(ip, port, Type::STREAM)?.into())?;
                    let limit = Arc::new(tokio::sync::Semaphore::new(MAX_SERVICE_CONNECTIONS));
                    listeners.spawn(listen(
                        listener,
                        dir.join("services.sock"),
                        target.clone(),
                        limit,
                    ));
                    configured.push((target, port));
                }
            }
            accepted = dns.accept(), if jobs.len() < MAX_DNS_JOBS => {
                let (client, _) = accepted?;
                let dir = directory.clone();
                jobs.spawn(async move { timeout(DNS_TIMEOUT, tcp_dns(&dir, slot, client)).await? });
            }
            received = udp.recv_from(&mut packet), if jobs.len() < MAX_DNS_JOBS => {
                let (n, peer) = received?;
                if n > MAX_QUERY { continue; }
                let query = packet[..n].to_vec();
                let dir = directory.clone();
                let udp = udp.clone();
                jobs.spawn(async move {
                    let response = timeout(DNS_TIMEOUT, resolve(&dir, slot, &query, true)).await??;
                    udp.send_to(&response, peer).await?;
                    Ok(())
                });
            }
        }
    }
}

pub async fn run(args: &[String]) -> io::Result<()> {
    let [id, mode, rest @ ..] = args else {
        return Err(io::Error::other("missing relay arguments"));
    };
    let network = NativeNetwork::new(id).map_err(io::Error::other)?;
    let socket_name = roka_oci::network::native_relay_name(id).map_err(io::Error::other)?;
    let address = SocketAddr::from_abstract_name(socket_name)?;
    if mode == "--check" && rest.is_empty() {
        let health = UnixDatagram::unbound()?;
        for attempt in 0..=80 {
            match health.connect_addr(&address) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && attempt < 80 => {
                    sleep(Duration::from_millis(100)).await
                }
                result => return result,
            }
        }
    }
    let [host_ns] = rest else {
        return Err(io::Error::other("missing host namespace"));
    };
    if std::fs::read_link("/proc/self/ns/net")? == Path::new(host_ns)
        || unsafe { libc::geteuid() } != 0
    {
        return Err(io::Error::other(
            "expected rootless runtime network namespace",
        ));
    }
    let mut parent = Receiver::from_owned_fd(io::stdin().as_fd().try_clone_to_owned()?)?;
    let mut nft = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .spawn()?;
    let written =
        std::io::Write::write_all(&mut nft.stdin.take().unwrap(), rules(&network).as_bytes());
    let status = nft.wait()?;
    written?;
    if !status.success() {
        return Err(io::Error::other("failed to isolate service bridge"));
    }
    let gateway = network.gateway();
    let udp = UdpSocket::from_std(bind(gateway, 53, Type::DGRAM)?.into())?;
    let dns = TcpListener::from_std(bind(gateway, 53, Type::STREAM)?.into())?;
    // Install only inside the verified runtime owner namespace. The local
    // route lets the bridge answer ARP for its reserved service addresses.
    let [a, b, slot, _] = gateway.octets();
    let status = Command::new("ip")
        .args([
            "-4",
            "route",
            "replace",
            "local",
            &format!("{a}.{b}.{slot}.128/25"),
            "dev",
            "lo",
            "table",
            "local",
        ])
        .status()?;
    if !status.success() {
        return Err(io::Error::other("failed to install private service route"));
    }
    // Bind readiness only once all listeners are live. Losing the parent's
    // pipe drops every listener and outstanding job, including on a crash.
    let _ready = UnixDatagram::bind_addr(&address)?;
    let mut byte = [0];
    tokio::select! {
        result = parent.read(&mut byte) => result.map(|_| ()),
        result = serve(Path::new(mode), gateway, dns, udp) => result,
    }
}

#[cfg(test)]
mod tests;
