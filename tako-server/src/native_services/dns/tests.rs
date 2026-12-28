use super::*;
use crate::native_services::tests::{fixture, lease};
use hickory_proto::op::Query;
use tako_network::MemberKind;

fn query(host: &str, kind: RecordType) -> Message {
    let mut query = Message::query();
    query.add_query(Query::query(Name::from_ascii(host).unwrap(), kind));
    query
}

#[test]
fn native_dns_only_answers_current_private_placements() {
    let (registry, keys, mut directory) = fixture();
    let lease = lease(&registry, &keys, &["api/prod"], 10);
    directory.replace(&registry, &[lease], 10).unwrap();
    let host = "api.prod.tako".to_string();
    let packet = query(&host, RecordType::AAAA).to_vec().unwrap();
    let request = Message::from_vec(&packet).unwrap();
    let reply = authoritative(&request, &directory, &DnsView::Native, 10).unwrap();
    let reply = Message::from_vec(&reply.to_vec().unwrap()).unwrap();
    assert!(reply.metadata.authoritative);
    assert!(!reply.metadata.recursion_available);
    assert_eq!(reply.answers.len(), 1);
    assert!(reply.answers[0].ttl <= 5);
    assert_eq!(
        reply.answers[0].data,
        RData::AAAA(AAAA(
            registry.network.id.address(&keys.wg_public_key().unwrap())
        ))
    );
    let a = authoritative(
        &query(&host, RecordType::A),
        &directory,
        &DnsView::Native,
        10,
    )
    .unwrap();
    assert!(a.answers.is_empty());
    assert_eq!(a.metadata.response_code, ResponseCode::NoError);
    let expired = authoritative(&request, &directory, &DnsView::Native, 40).unwrap();
    assert_eq!(expired.metadata.response_code, ResponseCode::NXDomain);
    assert!(expired.answers.is_empty());
    assert!(
        authoritative(
            &query("example.com", RecordType::A),
            &directory,
            &DnsView::Native,
            10
        )
        .is_none()
    );
    let identity = authoritative(
        &query("node-abc.other.tako.internal", RecordType::A),
        &directory,
        &DnsView::Native,
        10,
    )
    .unwrap();
    assert_eq!(identity.metadata.response_code, ResponseCode::Refused);
}

#[test]
fn native_dns_answers_uniquely_named_servers_only() {
    let (registry, keys, mut directory) = fixture();
    directory.replace(&registry, &[], 10).unwrap();
    let local = registry
        .members
        .iter()
        .find(|m| matches!(m.kind, MemberKind::Server(_)))
        .unwrap();
    let host = format!("{}.tako", local.request.name.as_str().to_ascii_lowercase());
    let reply = authoritative(
        &query(&host, RecordType::AAAA),
        &directory,
        &DnsView::Native,
        10,
    )
    .unwrap();
    assert_eq!(
        reply.answers[0].data,
        RData::AAAA(AAAA(
            registry.network.id.address(&keys.wg_public_key().unwrap())
        ))
    );
    let compose = DnsView::Compose {
        gateway: "10.70.80.1".parse().unwrap(),
        upstreams: vec![],
    };
    assert_eq!(
        authoritative(&query(&host, RecordType::AAAA), &directory, &compose, 10)
            .unwrap()
            .metadata
            .response_code,
        ResponseCode::NXDomain
    );
    assert_eq!(
        authoritative(
            &query("missing-server.tako", RecordType::AAAA),
            &directory,
            &DnsView::Native,
            10
        )
        .unwrap()
        .metadata
        .response_code,
        ResponseCode::NXDomain
    );
}

#[test]
fn compose_dns_returns_service_addresses_without_external_fallback() {
    let (registry, keys, mut directory) = fixture();
    directory
        .replace(&registry, &[lease(&registry, &keys, &["api/prod"], 10)], 10)
        .unwrap();
    allocate(&mut directory);
    let view = DnsView::Compose {
        gateway: "10.70.80.1".parse().unwrap(),
        upstreams: vec![],
    };
    let host = "api.internal".to_string();
    let response = authoritative(&query(&host, RecordType::A), &directory, &view, 10).unwrap();
    assert_eq!(
        response.answers[0].data,
        RData::A(A("10.70.80.128".parse().unwrap()))
    );
    let response = authoritative(&query(&host, RecordType::AAAA), &directory, &view, 10).unwrap();
    assert_eq!(response.metadata.response_code, ResponseCode::NoError);
    assert!(response.answers.is_empty());
    let missing = "missing.internal".to_string();
    assert_eq!(
        authoritative(&query(&missing, RecordType::A), &directory, &view, 10)
            .unwrap()
            .metadata
            .response_code,
        ResponseCode::NXDomain
    );
    assert!(authoritative(&query("example.com", RecordType::A), &directory, &view, 10).is_none());
}

#[test]
fn malformed_queries_and_oversized_udp_answers_are_bounded() {
    let (_, _, directory) = fixture();
    let mut request = query("example.com", RecordType::A);
    request.add_query(Query::query(
        Name::from_ascii("other.com").unwrap(),
        RecordType::AAAA,
    ));
    assert_eq!(
        authoritative(&request, &directory, &DnsView::Native, 10)
            .unwrap()
            .metadata
            .response_code,
        ResponseCode::FormErr
    );
    let mut response = response(
        &query("example.com", RecordType::AAAA),
        ResponseCode::NoError,
    );
    for n in 1..100u16 {
        response.add_answer(Record::from_rdata(
            Name::from_ascii("example.com").unwrap(),
            5,
            RData::AAAA(AAAA(std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, n))),
        ));
    }
    let bytes = encode(&response, true, 512).unwrap();
    assert!(bytes.len() <= 512);
    assert!(Message::from_vec(&bytes).unwrap().metadata.truncation);
    assert!(
        !Message::from_vec(&encode(&response, false, 512).unwrap())
            .unwrap()
            .metadata
            .truncation
    );
    assert!(valid_upstream("169.254.169.254".parse().unwrap()));
    for address in [
        "127.0.0.53",
        "::1",
        "::ffff:127.0.0.53",
        "0.0.0.0",
        "224.0.0.1",
    ] {
        assert!(!valid_upstream(address.parse().unwrap()));
    }
}

#[tokio::test]
async fn serves_real_udp_and_tcp_queries_and_stops_on_shutdown() {
    let (registry, keys, mut directory) = fixture();
    let timestamp = now();
    directory
        .replace(
            &registry,
            &[lease(&registry, &keys, &["api/prod"], timestamp)],
            timestamp,
        )
        .unwrap();
    let view = directory.view.as_mut().unwrap();
    view.address = std::net::Ipv6Addr::LOCALHOST;
    view.peers.insert(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
    let reservation = TcpListener::bind("[::1]:0").await.unwrap();
    let bind = reservation.local_addr().unwrap();
    drop(reservation);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let directory = Arc::new(RwLock::new(directory));
    let task = tokio::spawn(serve_dns(directory, bind, DnsView::Native, shutdown_rx));
    let mut tcp = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(stream) = TcpStream::connect(bind).await {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let host = "api.prod.tako".to_string();
    let request = query(&host, RecordType::AAAA).to_vec().unwrap();
    tcp.write_u16(request.len() as u16).await.unwrap();
    tcp.write_all(&request).await.unwrap();
    let length = tcp.read_u16().await.unwrap();
    let mut reply = vec![0; length as usize];
    tcp.read_exact(&mut reply).await.unwrap();
    assert_eq!(Message::from_vec(&reply).unwrap().answers.len(), 1);
    let udp = UdpSocket::bind("[::1]:0").await.unwrap();
    udp.connect(bind).await.unwrap();
    udp.send(&request).await.unwrap();
    let mut reply = [0; 4096];
    let length = tokio::time::timeout(Duration::from_secs(2), udp.recv(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        Message::from_vec(&reply[..length]).unwrap().answers.len(),
        1
    );
    let public = query("example.com", RecordType::A).to_vec().unwrap();
    udp.send(&public).await.unwrap();
    let length = tokio::time::timeout(Duration::from_secs(2), udp.recv(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        Message::from_vec(&reply[..length])
            .unwrap()
            .metadata
            .response_code,
        ResponseCode::Refused
    );
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn forwards_public_udp_and_tcp_and_rejects_mismatched_replies() {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let upstream = udp.local_addr().unwrap();
    // Forwarded queries arrive from the wire, where names are fully qualified;
    // the reply comparison in `forward` holds only for such a query.
    let query = Message::from_vec(&query("example.com", RecordType::A).to_vec().unwrap()).unwrap();
    let worker = tokio::spawn(async move {
        for tamper in [false, true] {
            let mut buffer = [0; 4096];
            let (size, peer) = udp.recv_from(&mut buffer).await.unwrap();
            let request = Message::from_vec(&buffer[..size]).unwrap();
            let mut reply = response(&request, ResponseCode::NoError);
            reply.metadata.recursion_available = true;
            if tamper {
                reply.metadata.id = reply.metadata.id.wrapping_add(1);
            }
            reply.add_answer(Record::from_rdata(
                request.queries[0].name().clone(),
                60,
                RData::A(A("192.0.2.42".parse().unwrap())),
            ));
            udp.send_to(&reply.to_vec().unwrap(), peer).await.unwrap();
        }
    });
    let reply = tokio::time::timeout(TIMEOUT, forward(&query, upstream, false))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reply.answers[0].data,
        RData::A(A("192.0.2.42".parse().unwrap()))
    );
    assert!(
        tokio::time::timeout(TIMEOUT, forward(&query, upstream, false))
            .await
            .unwrap()
            .is_err()
    );
    worker.await.unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = tcp.local_addr().unwrap();
    let worker = tokio::spawn(async move {
        let (mut stream, _) = tcp.accept().await.unwrap();
        let length = stream.read_u16().await.unwrap();
        let mut bytes = vec![0; length as usize];
        stream.read_exact(&mut bytes).await.unwrap();
        let request = Message::from_vec(&bytes).unwrap();
        let reply = response(&request, ResponseCode::NXDomain).to_vec().unwrap();
        stream.write_u16(reply.len() as u16).await.unwrap();
        stream.write_all(&reply).await.unwrap();
    });
    let reply = tokio::time::timeout(TIMEOUT, forward(&query, upstream, true))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.metadata.response_code, ResponseCode::NXDomain);
    worker.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn compose_relay_answers_both_transports_and_withdraws_stale_placements() {
    use std::os::unix::fs::PermissionsExt;
    let (registry, keys, mut directory) = fixture();
    let timestamp = now();
    directory
        .replace(
            &registry,
            &[lease(&registry, &keys, &["api/prod"], timestamp)],
            timestamp,
        )
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    allocate(&mut directory);
    let path = temp.path().join("relay.sock");
    let (shutdown, shutdown_rx) = watch::channel(false);
    let directory = Arc::new(RwLock::new(directory));
    let gateway = "10.70.80.1".parse().unwrap();
    let task = tokio::spawn({
        let path = path.clone();
        let directory = directory.clone();
        async move { serve_compose_dns(directory, &path, gateway, Vec::new, shutdown_rx).await }
    });
    for (transport, name, expected) in [
        (0, "api.internal", ResponseCode::NoError),
        (1, "api.internal", ResponseCode::NoError),
        (1, "example.org", ResponseCode::ServFail),
        (1, "api.internal", ResponseCode::NXDomain),
    ] {
        let request = query(name, RecordType::A).to_vec().unwrap();
        if expected == ResponseCode::NXDomain {
            directory.write().clear();
        }
        let mut stream = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(stream) = tokio::net::UnixStream::connect(&path).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        stream.write_u8(80).await.unwrap();
        stream.write_u8(transport).await.unwrap();
        stream.write_u16(request.len() as u16).await.unwrap();
        stream.write_all(&request).await.unwrap();
        let length = stream.read_u16().await.unwrap();
        let mut reply = vec![0; length as usize];
        stream.read_exact(&mut reply).await.unwrap();
        let response = Message::from_vec(&reply).unwrap();
        assert_eq!(response.metadata.response_code, expected);
        if expected == ResponseCode::NoError {
            assert_eq!(
                response.answers[0].data,
                RData::A(A("10.70.80.128".parse().unwrap()))
            );
        } else {
            assert!(response.answers.is_empty());
        }
    }
    shutdown.send(true).unwrap();
    task.await.unwrap().unwrap();
    assert!(!path.exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn compose_relay_retries_missing_upstreams_without_rebinding() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_, _, directory) = fixture();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("relay.sock");
    let (shutdown, shutdown_rx) = watch::channel(false);
    let reads = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn({
        let reads = reads.clone();
        let path = path.clone();
        async move {
            serve_compose_dns(
                Arc::new(RwLock::new(directory)),
                &path,
                "10.70.80.1".parse().unwrap(),
                || match reads.fetch_add(1, Ordering::Relaxed) {
                    0 => vec![],
                    _ => vec!["192.0.2.1".parse().unwrap()],
                },
                shutdown_rx,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let inode = std::fs::metadata(&path).unwrap().ino();
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
    }
    shutdown.send(true).unwrap();
    task.await.unwrap().unwrap();
}

fn allocate(directory: &mut ServiceDirectory) {
    let dir = crate::isolation::fixture::private_tempdir();
    let files = tako_network::node_config::protected::Directory::open(dir.path(), true).unwrap();
    files
        .write(
            "environment-slots.json",
            br#"{"prod":80,"production":1,"staging":2}"#,
        )
        .unwrap();
    directory.allocate_services(&files).unwrap();
}

#[test]
fn same_port_in_two_environments_and_withdrawals_are_isolated() {
    let (registry, keys, mut directory) = fixture();
    let dir = crate::isolation::fixture::private_tempdir();
    let files = tako_network::node_config::protected::Directory::open(dir.path(), true).unwrap();
    files
        .write("environment-slots.json", br#"{"production":1,"staging":2}"#)
        .unwrap();
    let prod = "10.70.1.1".parse().unwrap();
    let staging = "10.70.2.1".parse().unwrap();
    let db = "data/production/postgres:5432";
    let test_db = "data/staging/postgres:5432";
    let cache = "data/production/redis:6379";
    directory
        .replace(
            &registry,
            &[lease(
                &registry,
                &keys,
                &[db, test_db, cache, "web/production"],
                10,
            )],
            10,
        )
        .unwrap();
    directory.allocate_services(&files).unwrap();
    let addr = |d: &ServiceDirectory, gateway, name: &str, now| {
        d.scoped_address(gateway, name, now).map(|(ip, _)| ip)
    };
    let db_ip = addr(&directory, prod, "postgres.internal", 10).unwrap();
    let test_ip = addr(&directory, staging, "postgres.internal", 10).unwrap();
    assert_eq!(db_ip.octets()[2], 1);
    assert_eq!(test_ip.octets()[2], 2);
    assert_eq!(
        addr(&directory, prod, "postgres.data.internal", 10),
        Some(db_ip)
    );
    assert!(addr(&directory, prod, "web.internal", 10).is_some());
    assert!(addr(&directory, staging, "web.internal", 10).is_none());
    assert!(addr(&directory, staging, "redis.internal", 10).is_none());
    assert!(addr(&directory, prod, "redis.internal", 10).is_some());
    directory
        .replace(
            &registry,
            &[lease(
                &registry,
                &keys,
                &[db, cache, "other/staging/db:5432"],
                11,
            )],
            11,
        )
        .unwrap();
    directory.allocate_services(&files).unwrap();
    assert_eq!(addr(&directory, prod, "postgres.internal", 11), Some(db_ip));
    assert_eq!(addr(&directory, staging, "postgres.internal", 11), None);
    assert_ne!(
        addr(&directory, staging, "db.internal", 11).unwrap(),
        test_ip
    );
    assert!(
        directory
            .destination(&test_db.parse().unwrap(), None, 11)
            .is_none()
    );
}

#[test]
fn ambiguous_short_names_require_the_compose_app_name() {
    let (registry, keys, mut directory) = fixture();
    directory
        .replace(
            &registry,
            &[lease(
                &registry,
                &keys,
                &[
                    "data/production/postgres:5432",
                    "metrics/production/postgres:5432",
                ],
                10,
            )],
            10,
        )
        .unwrap();
    allocate(&mut directory);
    let gateway = "10.70.1.1".parse().unwrap();
    let lookup = |name| {
        directory
            .scoped_address(gateway, name, 10)
            .map(|(ip, _)| ip)
    };
    assert_eq!(lookup("postgres.internal"), None);
    assert_ne!(
        lookup("postgres.data.internal").unwrap(),
        lookup("postgres.metrics.internal").unwrap()
    );
    assert_eq!(
        directory.hostname(&"data/production/postgres:5432".parse().unwrap(), 10),
        "postgres.data.internal"
    );
}

#[test]
fn broker_dns_uses_only_live_native_placements_and_never_falls_through() {
    let (registry, keys, mut directory) = fixture();
    directory.replace(&registry, &[], 10).unwrap();
    let addr = registry.network.id.address(&keys.wg_public_key().unwrap());
    let id = tako_broker::node_id(&directory.local_server.to_string()).unwrap();
    let mut export = crate::native_services::LocalServices {
        observed_at: 10,
        apps: Default::default(),
        brokers: [
            ("broker.tako".into(), vec![id]),
            ("broker-foo.tako".into(), vec![id]),
        ]
        .into(),
    };
    let answer = |dir: &ServiceDirectory, host, time, view: &DnsView| {
        authoritative(&query(host, RecordType::AAAA), dir, view, time).unwrap()
    };
    let native = DnsView::Native;
    let compose = DnsView::Compose {
        gateway: "10.70.80.1".parse().unwrap(),
        upstreams: vec![],
    };
    assert_eq!(
        answer(&directory, "broker.tako", 10, &native)
            .metadata
            .response_code,
        ResponseCode::NXDomain
    );
    directory.install_broker_dns(&export, 10);
    for name in ["BROKER.TAKO.", "broker-foo.tako"] {
        let reply = answer(&directory, name, 10, &native);
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].data, RData::AAAA(AAAA(addr)));
        assert!(reply.answers[0].ttl <= 5);
        assert_eq!(
            answer(&directory, name, 10, &compose)
                .metadata
                .response_code,
            ResponseCode::NXDomain
        );
        assert_eq!(
            answer(&directory, name, 25, &native).metadata.response_code,
            ResponseCode::NXDomain
        );
    }
    export.brokers = [("broker.tako".into(), vec![id.wrapping_add(1)])].into();
    directory.install_broker_dns(&export, 10);
    assert!(
        answer(&directory, "broker.tako", 10, &native)
            .answers
            .is_empty()
    );
    export.brokers = [("api.prod.tako".into(), vec![id])].into();
    assert!(export.validate(10).is_err());
}
