use super::ServiceDirectory;
use crate::unix::AcceptBackoff;
use hickory_proto::{
    op::{Message, MessageType, OpCode, ResponseCode},
    rr::{
        DNSClass, Name, RData, Record, RecordType,
        rdata::{A, AAAA, SOA},
    },
};
use parking_lot::RwLock;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tako_network::services::{PRIVATE_DOMAIN, ServiceHost, classify_host};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::watch,
    task::JoinSet,
};

const MAX_QUERY: usize = 4096;
const MAX_TCP_RESPONSE: usize = 65535;
const CONNECTIONS: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(3);
/// Membership changes are rare; keep server answers fresh without hammering peers.
const SERVER_TTL: u32 = 30;

#[derive(Clone, Debug)]
pub enum DnsView {
    Native,
    Compose {
        gateway: Ipv4Addr,
        upstreams: Vec<IpAddr>,
    },
}

#[cfg(target_os = "linux")]
pub fn host_nameservers() -> io::Result<Vec<IpAddr>> {
    for path in ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut addresses = Vec::new();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if words.next() != Some("nameserver") {
                continue;
            }
            if let Some(address) = words.next().and_then(|s| s.parse::<IpAddr>().ok()) {
                let address = address.to_canonical();
                if valid_upstream(address) && !addresses.contains(&address) {
                    addresses.push(address);
                }
            }
        }
        addresses.truncate(3);
        if !addresses.is_empty() {
            return Ok(addresses);
        }
    }
    Err(io::Error::other("no non-stub host DNS servers available"))
}

fn valid_upstream(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn response(query: &Message, code: ResponseCode) -> Message {
    let mut response = Message::response(query.metadata.id, query.metadata.op_code);
    response.metadata.response_code = code;
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.queries = query.queries.clone();
    if let Some(mut edns) = query.edns.clone() {
        edns.set_max_payload(1232);
        response.edns = Some(edns);
    }
    response
}

fn authoritative(
    query: &Message,
    directory: &ServiceDirectory,
    view: &DnsView,
    now: u64,
) -> Option<Message> {
    if query.metadata.message_type != MessageType::Query
        || query.metadata.op_code != OpCode::Query
        || query.queries.len() != 1
        || !query.answers.is_empty()
        || !query.authorities.is_empty()
    {
        return Some(response(query, ResponseCode::FormErr));
    }
    let question = &query.queries[0];
    let host = question.name().to_ascii();
    let scope = classify_host(&host);
    let hostname = host.trim_end_matches('.').to_ascii_lowercase();
    let internal = hostname == "internal" || hostname.ends_with(".internal");
    if !internal && scope == ServiceHost::Public {
        return None;
    }
    let zone = match view {
        DnsView::Native if !internal => format!("{PRIVATE_DOMAIN}."),
        DnsView::Compose { .. } if internal => "internal.".into(),
        DnsView::Compose { .. } => return Some(response(query, ResponseCode::NXDomain)),
        _ => return Some(response(query, ResponseCode::Refused)),
    };
    let scoped = match view {
        DnsView::Compose { gateway, .. } => directory.scoped_address(*gateway, &hostname, now),
        _ => None,
    };
    let mut answer = response(query, ResponseCode::NoError);
    answer.metadata.authoritative = true;
    if question.query_class() != DNSClass::IN {
        answer.metadata.response_code = ResponseCode::Refused;
        return Some(answer);
    }
    // Server names answer only on the native view; containers keep app-only names.
    let server = match (&scope, view) {
        (ServiceHost::Server(label), DnsView::Native) => directory.server_address(label, now),
        _ => None,
    };
    let (address, placements) = match (view, scope) {
        (DnsView::Native, ServiceHost::Reserved) => {
            (None, directory.broker_placements(&hostname, now))
        }
        (DnsView::Native, ServiceHost::Project(ref app)) => (None, directory.placements(app, now)),
        _ => scoped
            .map(|(ip, placements)| (Some(ip), placements))
            .unwrap_or_default(),
    };
    if placements.is_empty() && server.is_none() && hostname != zone.trim_end_matches('.') {
        answer.metadata.response_code = ResponseCode::NXDomain;
    }
    if let (Some(address), RecordType::AAAA) = (server, question.query_type()) {
        answer.add_answer(Record::from_rdata(
            question.name().clone(),
            SERVER_TTL,
            RData::AAAA(AAAA(address)),
        ));
    }
    match (view, question.query_type()) {
        (DnsView::Native, RecordType::AAAA) => {
            for placement in &placements {
                answer.add_answer(Record::from_rdata(
                    question.name().clone(),
                    placement.ttl(now),
                    RData::AAAA(AAAA(placement.address)),
                ));
            }
        }
        (DnsView::Compose { .. }, RecordType::A) if !placements.is_empty() => {
            let ttl = placements.iter().map(|p| p.ttl(now)).min().unwrap_or(0);
            answer.add_answer(Record::from_rdata(
                question.name().clone(),
                ttl,
                RData::A(A(address.expect("scoped placement"))),
            ));
        }
        _ => {}
    }
    if answer.answers.is_empty() {
        let zone_name = Name::from_ascii(&zone).expect("canonical network zone");
        let soa = SOA::new(
            zone_name.clone(),
            Name::from_ascii(format!("hostmaster.{zone}")).unwrap(),
            0,
            5,
            5,
            30,
            0,
        );
        answer.add_authority(Record::from_rdata(zone_name, 0, RData::SOA(soa)));
    }
    Some(answer)
}

fn encode(answer: &Message, udp: bool, limit: u16) -> io::Result<Vec<u8>> {
    let bytes = answer.to_vec().map_err(io::Error::other)?;
    if udp && bytes.len() > usize::from(limit.clamp(512, 1232)) {
        answer.truncate().to_vec().map_err(io::Error::other)
    } else {
        Ok(bytes)
    }
}

async fn forward(query: &Message, upstream: SocketAddr, tcp: bool) -> io::Result<Message> {
    let bytes = query.to_vec().map_err(io::Error::other)?;
    let reply = if tcp {
        let mut stream = TcpStream::connect(upstream).await?;
        stream.write_u16(bytes.len() as u16).await?;
        stream.write_all(&bytes).await?;
        let size = usize::from(stream.read_u16().await?);
        let mut reply = vec![0; size];
        stream.read_exact(&mut reply).await?;
        reply
    } else {
        let socket = UdpSocket::bind(if upstream.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })
        .await?;
        socket.connect(upstream).await?;
        socket.send(&bytes).await?;
        let mut reply = vec![0; MAX_TCP_RESPONSE];
        let size = socket.recv(&mut reply).await?;
        reply.truncate(size);
        reply
    };
    let reply = Message::from_vec(&reply).map_err(io::Error::other)?;
    if reply.metadata.id != query.metadata.id
        || reply.metadata.message_type != MessageType::Response
        || reply.metadata.op_code != query.metadata.op_code
        || reply.queries != query.queries
    {
        return Err(io::Error::other("upstream DNS response mismatch"));
    }
    Ok(reply)
}

async fn answer(
    bytes: &[u8],
    directory: &RwLock<ServiceDirectory>,
    view: &DnsView,
    udp: bool,
) -> io::Result<Vec<u8>> {
    let query = Message::from_vec(bytes).map_err(io::Error::other)?;
    let limit = query.max_payload();
    let local = authoritative(&query, &directory.read(), view, now());
    if let Some(answer) = local {
        return encode(&answer, udp, limit);
    }
    if let DnsView::Compose { upstreams, .. } = view {
        for &upstream in upstreams {
            if directory
                .read()
                .view
                .as_ref()
                .is_some_and(|v| v.peers.contains(&upstream))
            {
                continue;
            }
            let result = tokio::time::timeout(
                Duration::from_millis(800),
                forward(&query, SocketAddr::new(upstream, 53), !udp),
            )
            .await;
            if let Ok(Ok(reply)) = result {
                return encode(&reply, udp, limit);
            }
        }
        return encode(&response(&query, ResponseCode::ServFail), udp, limit);
    }
    encode(&response(&query, ResponseCode::Refused), udp, limit)
}

/// Only the OCI runtime namespace relay can reach this listener. Its one-query
/// envelope carries the trusted bridge slot and transport byte followed by ordinary DNS-over-TCP framing.
#[cfg(target_os = "linux")]
pub async fn serve_compose_dns(
    directory: Arc<RwLock<ServiceDirectory>>,
    path: &std::path::Path,
    gateway: Ipv4Addr,
    read_upstreams: impl Fn() -> Vec<IpAddr>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let read_view = || {
        let upstreams = read_upstreams();
        if upstreams.len() > 3
            || upstreams.iter().any(|ip| {
                !valid_upstream(*ip)
                    || ip.to_canonical() == IpAddr::V4(gateway)
                    || directory
                        .read()
                        .view
                        .as_ref()
                        .is_some_and(|v| v.peers.contains(ip))
            })
        {
            return Err(io::Error::other("invalid Compose DNS upstream"));
        }
        Ok(DnsView::Compose { gateway, upstreams })
    };
    // A host may have only a loopback stub. Keep authoritative .internal answers
    // available while public queries return SERVFAIL and we retry discovery.
    let mut view = read_view()?;
    let needs_upstreams =
        |view: &DnsView| matches!(view, DnsView::Compose { upstreams, .. } if upstreams.is_empty());
    if needs_upstreams(&view) {
        tracing::warn!(
            "Compose DNS is answering private names only until a host nameserver is available"
        );
    }
    let mut retry = tokio::time::interval(Duration::from_secs(2));
    retry.reset();
    let uid = unsafe { libc::geteuid() };
    // The agent holds its exclusive lock and has already verified the directory.
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() || metadata.uid() != uid {
            return Err(io::Error::other("foreign DNS relay socket"));
        }
        std::fs::remove_file(path)?;
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let mut jobs = JoinSet::new();
    let mut accept_backoff = AcceptBackoff::new();
    let result: io::Result<()> = loop {
        if *shutdown.borrow() {
            break Ok(());
        }
        tokio::select! {
            changed = shutdown.changed() => { if changed.is_err() { break Ok(()); } }
            _ = retry.tick(), if needs_upstreams(&view) => { view = read_view()?; }
            _ = jobs.join_next(), if !jobs.is_empty() => {}
            _ = tokio::time::sleep_until(accept_backoff.deadline()), if accept_backoff.waiting() => accept_backoff.expired(),
            result = listener.accept(), if !accept_backoff.waiting() && jobs.len() < CONNECTIONS => {
                let (mut stream, _) = match result {
                    Ok(accepted) => {
                        accept_backoff.reset();
                        accepted
                    }
                    Err(error) => {
                        if let Some(delay) = accept_backoff.record_error(&error) {
                            tracing::warn!(
                                %error,
                                failures = accept_backoff.failures(),
                                ?delay,
                                "Compose DNS listener accept failed; backing off"
                            );
                            continue;
                        }
                        tracing::error!(%error, "Compose DNS listener accept failed permanently");
                        break Err(error);
                    }
                };
                if !stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) { continue; }
                let (directory, mut view) = (directory.clone(), view.clone());
                jobs.spawn(async move {
                    let _ = tokio::time::timeout(TIMEOUT, async {
                        let slot = stream.read_u8().await?;
                        if !(1..=254).contains(&slot) {
                            return Err(io::Error::other("invalid DNS subnet"))
                        }
                        if let DnsView::Compose { gateway, .. } = &mut view {
                            let [a, b, _, _] = gateway.octets();
                            *gateway = Ipv4Addr::new(a, b, slot, 1);
                        }
                        let udp = match stream.read_u8().await? {
                            0 => false, 1 => true,
                            _ => return Err(io::Error::other("invalid DNS transport")),
                        };
                        let length = usize::from(stream.read_u16().await?);
                        if length > MAX_QUERY { return Err(io::Error::other("DNS query too large")); }
                        let mut query = vec![0; length];
                        stream.read_exact(&mut query).await?;
                        let reply = answer(&query, &directory, &view, udp).await?;
                        stream.write_u16(reply.len() as u16).await?;
                        stream.write_all(&reply).await
                    }).await;
                });
            }
        }
    };
    jobs.shutdown().await;
    let removed = std::fs::remove_file(path);
    result.and(removed)
}

pub async fn serve_dns(
    directory: Arc<RwLock<ServiceDirectory>>,
    bind: SocketAddr,
    view: DnsView,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    if bind.ip().is_unspecified() {
        return Err(io::Error::other("DNS requires an exact private address"));
    }
    if !matches!(view, DnsView::Native) {
        return Err(io::Error::other(
            "Compose DNS requires an authenticated relay",
        ));
    }
    let (tcp, udp) = if bind.port() == 53 {
        use std::os::fd::FromRawFd;
        crate::activation::verify_activation(2)?;
        // SAFETY: the service's sole activation socket declares TCP then UDP.
        let tcp = unsafe { std::net::TcpListener::from_raw_fd(3) };
        let udp = unsafe { std::net::UdpSocket::from_raw_fd(4) };
        if tcp.local_addr()? != bind || udp.local_addr()? != bind {
            return Err(io::Error::other(
                "DNS activation address differs from the WireGuard identity",
            ));
        }
        tcp.set_nonblocking(true)?;
        udp.set_nonblocking(true)?;
        (TcpListener::from_std(tcp)?, UdpSocket::from_std(udp)?)
    } else {
        let tcp = TcpListener::bind(bind).await?;
        let udp = UdpSocket::bind(tcp.local_addr()?).await?;
        (tcp, udp)
    };
    let bind = tcp.local_addr()?;
    let udp = Arc::new(udp);
    let mut jobs = JoinSet::new();
    let mut buffer = vec![0; MAX_QUERY + 1];
    let mut udp_backoff = AcceptBackoff::new();
    let mut tcp_backoff = AcceptBackoff::new();
    let result: io::Result<()> = loop {
        if *shutdown.borrow() {
            break Ok(());
        }
        tokio::select! {
            changed = shutdown.changed() => { if changed.is_err() { break Ok(()); } }
            _ = jobs.join_next(), if !jobs.is_empty() => {}
            _ = tokio::time::sleep_until(udp_backoff.deadline()), if udp_backoff.waiting() => udp_backoff.expired(),
            _ = tokio::time::sleep_until(tcp_backoff.deadline()), if tcp_backoff.waiting() => tcp_backoff.expired(),
            result = udp.recv_from(&mut buffer), if !udp_backoff.waiting() => {
                let (length, peer) = match result {
                    Ok(received) => {
                        udp_backoff.reset();
                        received
                    }
                    Err(error) => {
                        if let Some(delay) = udp_backoff.record_error(&error) {
                            tracing::warn!(
                                %error,
                                failures = udp_backoff.failures(),
                                ?delay,
                                "DNS UDP receive failed; backing off"
                            );
                            continue;
                        }
                        tracing::error!(%error, "DNS UDP receive failed permanently");
                        break Err(error);
                    }
                };
                if length > MAX_QUERY || jobs.len() >= CONNECTIONS
                    || !directory.read().admits(bind.ip(), peer.ip(), now()) { continue; }
                let query = buffer[..length].to_vec();
                let (directory, view, udp) = (directory.clone(), view.clone(), udp.clone());
                jobs.spawn(async move {
                    if let Ok(Ok(reply)) = tokio::time::timeout(TIMEOUT, answer(&query, &directory, &view, true)).await
                        && directory.read().admits(bind.ip(), peer.ip(), now()) { let _ = udp.send_to(&reply, peer).await; }
                });
            }
            result = tcp.accept(), if !tcp_backoff.waiting() && jobs.len() < CONNECTIONS => {
                let (mut stream, peer) = match result {
                    Ok(accepted) => {
                        tcp_backoff.reset();
                        accepted
                    }
                    Err(error) => {
                        if let Some(delay) = tcp_backoff.record_error(&error) {
                            tracing::warn!(
                                %error,
                                failures = tcp_backoff.failures(),
                                ?delay,
                                "DNS TCP listener accept failed; backing off"
                            );
                            continue;
                        }
                        tracing::error!(%error, "DNS TCP listener accept failed permanently");
                        break Err(error);
                    }
                };
                if !directory.read().admits(bind.ip(), peer.ip(), now()) { continue; }
                let (directory, view) = (directory.clone(), view.clone());
                jobs.spawn(async move {
                    let _ = tokio::time::timeout(TIMEOUT, async {
                        let length = usize::from(stream.read_u16().await?);
                        if length > MAX_QUERY { return Err(io::Error::other("DNS query too large")); }
                        let mut query = vec![0; length];
                        stream.read_exact(&mut query).await?;
                        let reply = answer(&query, &directory, &view, false).await?;
                        if !directory.read().admits(bind.ip(), peer.ip(), now()) { return Ok(()); }
                        stream.write_u16(reply.len() as u16).await?;
                        stream.write_all(&reply).await
                    }).await;
                });
            }
        }
    };
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    result
}

#[cfg(test)]
mod tests;
