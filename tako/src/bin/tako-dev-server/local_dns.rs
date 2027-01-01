//! The dev proxy owns its listeners. Minato handles the .test zone on its DNS socket.

use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;

pub async fn start(
    listen_addr: &str,
    loopback_ip: Ipv4Addr,
) -> Result<SocketAddr, Box<dyn std::error::Error>> {
    let socket = UdpSocket::bind(listen_addr).await?;
    let bound = socket.local_addr()?;
    if !bound.ip().is_loopback() || !loopback_ip.is_loopback() {
        return Err("local DNS requires loopback addresses".into());
    }
    tokio::spawn(async move {
        while let Err(error) = minato::serve_test_dns(&socket, loopback_ip).await {
            tracing::warn!(%error, "restarting local DNS listener");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    const DNS_CLASS_IN: u16 = 1;
    const DNS_TYPE_A: u16 = 1;
    const DNS_TYPE_AAAA: u16 = 28;

    fn build_query(host: &str, qtype: u16) -> Vec<u8> {
        let mut q = Vec::new();
        q.extend_from_slice(&0x1234u16.to_be_bytes()); // id
        q.extend_from_slice(&0x0100u16.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes()); // qd
        q.extend_from_slice(&0u16.to_be_bytes()); // an
        q.extend_from_slice(&0u16.to_be_bytes()); // ns
        q.extend_from_slice(&0u16.to_be_bytes()); // ar
        for label in host.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        q
    }

    fn rcode(resp: &[u8]) -> u8 {
        (u16::from_be_bytes([resp[2], resp[3]]) & 0x000F) as u8
    }

    fn ancount(resp: &[u8]) -> u16 {
        u16::from_be_bytes([resp[6], resp[7]])
    }

    #[tokio::test]
    async fn dev_domains_resolve_on_the_configured_loopback_only() {
        let ip = Ipv4Addr::new(127, 77, 0, 1);
        let addr = start("127.0.0.1:0", ip).await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        for (host, kind, answers, code) in [
            ("test", DNS_TYPE_A, 1, 0),
            ("app.test", DNS_TYPE_A, 1, 0),
            ("tako.test", DNS_TYPE_A, 1, 0),
            ("api.shop.tako.test", DNS_TYPE_A, 1, 0),
            ("api.shop.test", 255, 1, 0),
            ("app.test", DNS_TYPE_AAAA, 0, 0),
            ("api.shop.production.tako", DNS_TYPE_A, 0, 5),
            ("example.com", DNS_TYPE_A, 0, 5),
        ] {
            client.send(&build_query(host, kind)).await.unwrap();
            let mut buf = [0; 512];
            let len =
                tokio::time::timeout(std::time::Duration::from_secs(2), client.recv(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let reply = &buf[..len];
            assert_eq!(rcode(reply), code, "{host}");
            assert_eq!(ancount(reply), answers, "{host}");
            if answers == 1 {
                assert!(reply.ends_with(&ip.octets()), "{host}");
            }
        }
    }
}
