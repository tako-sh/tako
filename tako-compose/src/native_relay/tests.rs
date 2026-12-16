use super::*;
use tokio::net::UnixListener;

const ID: &str = "00112233445566778899aabbccddeeff";

#[tokio::test]
async fn refuses_to_change_the_host_namespace() {
    let host = std::fs::read_link("/proc/self/ns/net").unwrap();
    let err = run(&[ID.into(), "/tmp".into(), host.to_str().unwrap().into()])
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "expected rootless runtime network namespace"
    );
}

#[test]
fn only_its_own_bridge_can_reach_service_addresses() {
    let text = rules(&NativeNetwork::new(ID).unwrap());
    for rule in [
        r#"meta ibrname "tks001122334455" drop"#,
        r#"oifname "tks001122334455" drop"#,
        "ip daddr 10.70.119.1 drop",
    ] {
        assert!(text.contains(rule));
    }
    let grants = text
        .lines()
        .map(str::trim)
        .filter(|l| l.ends_with(" accept"))
        .collect::<Vec<_>>();
    assert_eq!(
        grants,
        [
            r#"iifname "lo" ip daddr 10.70.119.1 udp dport 53 accept"#,
            r#"iifname "lo" ip daddr 10.70.119.1 tcp dport 53 accept"#,
            r#"iifname "lo" ip saddr 10.70.119.1 ip daddr 10.70.119.1 udp sport 53 accept"#,
            r#"iifname "lo" ip saddr 10.70.119.1 ip daddr 10.70.119.1 tcp sport 53 accept"#,
            r#"iifname "tks001122334455" ip saddr 10.70.119.0/24 ip daddr 10.70.119.1 tcp dport 53 accept"#,
            r#"iifname "tks001122334455" ip saddr 10.70.119.0/24 ip daddr 10.70.119.128/25 meta l4proto tcp accept"#,
            r#"iifname "tks001122334455" ip saddr 10.70.119.0/24 ip daddr 10.70.119.1 udp dport 53 accept"#,
        ]
    );
}

#[tokio::test]
async fn relays_http_half_close_and_frames_udp_and_tcp_dns() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().to_owned();
    let http_backend = UnixListener::bind(dir.join("services.sock"))?;
    let dns_backend = UnixListener::bind(dir.join("compose-dns.sock"))?;
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let dns = TcpListener::bind("127.0.0.1:0").await?;
    let udp = UdpSocket::bind("127.0.0.1:0").await?;
    let port = http.local_addr()?.port();
    drop(http);
    let http_addr = SocketAddrV4::new(Ipv4Addr::new(127, 0, 1, 128), port);
    std::fs::write(
        dir.join("service-addresses-1.json"),
        format!(r#"[["app/production",{port}]]"#),
    )?;
    let tcp_addr = dns.local_addr()?;
    let udp_addr = udp.local_addr()?;
    let relay =
        tokio::spawn(async move { serve(&dir, Ipv4Addr::new(127, 0, 1, 1), dns, udp).await });
    let upstream = async {
        let (mut socket, _) = http_backend.accept().await?;
        let mut target = vec![0; socket.read_u16().await? as usize];
        socket.read_exact(&mut target).await?;
        assert_eq!(target, b"app/production");
        let mut request = Vec::new();
        socket.read_to_end(&mut request).await?;
        socket.write_all(&request).await?;
        socket.shutdown().await?;
        for transport in [1, 0] {
            let (mut socket, _) = dns_backend.accept().await?;
            assert_eq!(socket.read_u8().await?, 1);
            let mut frame = [0; 8];
            socket.read_exact(&mut frame).await?;
            assert_eq!(frame[0], transport);
            assert_eq!(&frame[1..], b"\0\x05query");
            socket.write_all(b"\0\x05reply").await?;
        }
        Ok::<_, io::Error>(())
    };
    let client = async {
        let mut socket = loop {
            if let Ok(s) = TcpStream::connect(http_addr).await {
                break s;
            }
            sleep(Duration::from_millis(10)).await;
        };
        let request = b"GET / HTTP/1.1\r\nHost: app.tako\r\n\r\n";
        socket.write_all(request).await?;
        socket.shutdown().await?;
        let mut reply = Vec::new();
        socket.read_to_end(&mut reply).await?;
        assert_eq!(reply, request);

        let udp = UdpSocket::bind("127.0.0.1:0").await?;
        udp.send_to(&[0; MAX_QUERY + 1], udp_addr).await?;
        udp.send_to(b"query", udp_addr).await?;
        let mut buf = [0; 7];
        let (n, _) = udp.recv_from(&mut buf).await?;
        assert_eq!(&buf[..n], b"reply");
        let mut tcp = TcpStream::connect(tcp_addr).await?;
        tcp.write_all(b"\0\x05query").await?;
        tcp.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"\0\x05reply");
        Ok::<_, io::Error>(())
    };
    timeout(DNS_TIMEOUT, async { tokio::try_join!(upstream, client) }).await??;
    relay.abort();
    Ok(())
}
