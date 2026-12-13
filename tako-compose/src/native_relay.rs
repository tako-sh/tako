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
const MAX_JOBS: usize = 256;

fn rules(network: &NativeNetwork) -> String {
    let bridge = network.bridge();
    let subnet = network.subnet();
    let gateway = network.gateway();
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
   iifname "{bridge}" ip saddr {subnet} ip daddr {gateway} tcp dport {{ 53, 80 }} accept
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

async fn resolve(dir: &Path, query: &[u8], udp: bool) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(dir.join("compose-dns.sock")).await?;
    stream.write_u8(u8::from(udp)).await?;
    stream.write_u16(query.len() as u16).await?;
    stream.write_all(query).await?;
    let mut answer = vec![0; stream.read_u16().await? as usize];
    stream.read_exact(&mut answer).await?;
    Ok(answer)
}

async fn tcp_dns(dir: &Path, mut client: TcpStream) -> io::Result<()> {
    let len = client.read_u16().await? as usize;
    if len > MAX_QUERY {
        return Ok(());
    }
    let mut query = vec![0; len];
    client.read_exact(&mut query).await?;
    let answer = resolve(dir, &query, false).await?;
    client.write_u16(answer.len() as u16).await?;
    client.write_all(&answer).await
}

async fn serve(dir: &Path, http: TcpListener, dns: TcpListener, udp: UdpSocket) -> io::Result<()> {
    let udp = Arc::new(udp);
    let mut jobs = JoinSet::new();
    let mut packet = [0; MAX_QUERY + 1];
    let directory = Arc::new(dir.to_owned());
    loop {
        tokio::select! {
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {}
            accepted = http.accept() => {
                let (mut client, _) = accepted?;
                if jobs.len() >= MAX_JOBS { continue; }
                let path = directory.join("compose-http.sock");
                jobs.spawn(async move {
                    let mut upstream = UnixStream::connect(path).await?;
                    copy_bidirectional(&mut client, &mut upstream).await?;
                    Ok::<_, io::Error>(())
                });
            }
            accepted = dns.accept() => {
                let (client, _) = accepted?;
                if jobs.len() >= MAX_JOBS { continue; }
                let dir = directory.clone();
                jobs.spawn(async move { timeout(DNS_TIMEOUT, tcp_dns(&dir, client)).await? });
            }
            received = udp.recv_from(&mut packet) => {
                let (n, peer) = received?;
                if n > MAX_QUERY || jobs.len() >= MAX_JOBS { continue; }
                let query = packet[..n].to_vec();
                let dir = directory.clone();
                let udp = udp.clone();
                jobs.spawn(async move {
                    let response = timeout(DNS_TIMEOUT, resolve(&dir, &query, true)).await??;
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
    let address = SocketAddr::from_abstract_name(format!("tako-private-{id}"))?;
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
    let http = TcpListener::from_std(bind(gateway, 80, Type::STREAM)?.into())?;
    // Bind readiness only once all listeners are live. Losing the parent's
    // pipe drops every listener and outstanding job, including on a crash.
    let _ready = UnixDatagram::bind_addr(&address)?;
    let mut byte = [0];
    tokio::select! {
        result = parent.read(&mut byte) => result.map(|_| ()),
        result = serve(Path::new(mode), http, dns, udp) => result,
    }
}

#[cfg(test)]
mod tests;
