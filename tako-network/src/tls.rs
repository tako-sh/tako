//! Policy for pinned Tako management connections. Public ingress has a separate
//! compatibility policy; native management never falls back to classical KEX.
use crate::{Result, error::invalid};
use rustls::{
    ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, pem::PemObject},
};

pub fn client_config(certificate_pem: &[u8]) -> Result<ClientConfig> {
    let certificate = CertificateDer::from_pem_slice(certificate_pem)
        .map_err(|_| invalid("TLS certificate", "invalid PEM"))?;
    let mut roots = RootCertStore::empty();
    roots
        .add(certificate)
        .map_err(|_| invalid("TLS certificate", "invalid trust anchor"))?;
    let provider = provider()?;
    let mut config = ClientConfig::builder_with_provider(provider.into())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| invalid("TLS policy", "hybrid PQ TLS 1.3 unavailable"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // A resumed connection must not obscure whether a fresh PQ exchange occurred.
    config.resumption = rustls::client::Resumption::disabled();
    config.enable_early_data = false;
    Ok(config)
}

pub fn provider() -> Result<rustls::crypto::CryptoProvider> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    provider.cipher_suites = vec![
        aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
        aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    let mapping = provider.signature_verification_algorithms.mapping;
    let pq = mapping
        .iter()
        .position(|(scheme, _)| *scheme == rustls::SignatureScheme::ML_DSA_65)
        .ok_or_else(|| invalid("TLS policy", "ML-DSA-65 verification unavailable"))?;
    provider.signature_verification_algorithms.mapping = &mapping[pq..pq + 1];
    provider.signature_verification_algorithms.all = mapping[pq].1;
    Ok(provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalDeviceKeys, NetworkId, ServerIdentity};
    use rustls::{
        ClientConnection, NamedGroup, ServerConfig, ServerConnection,
        pki_types::{PrivateKeyDer, ServerName},
    };
    use std::{fs, io::Cursor, sync::Arc};

    fn handshake(
        identity: &ServerIdentity,
        trusted: &ServerIdentity,
        group: &'static dyn rustls::crypto::SupportedKxGroup,
        version: &'static rustls::SupportedProtocolVersion,
        hostname: &str,
    ) -> std::result::Result<NamedGroup, Box<dyn std::error::Error>> {
        let paths = identity.tls_paths();
        let certificates = CertificateDer::pem_slice_iter(&fs::read(&paths.fullchain)?)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_slice(&fs::read(&paths.private_key)?)?;
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let server = ServerConfig::builder_with_provider(provider.into())
            .with_protocol_versions(&[version])?
            .with_no_client_auth()
            .with_single_cert(certificates, key)?;
        let mut server = ServerConnection::new(Arc::new(server))?;
        let client = client_config(
            trusted
                .server_info()
                .https_certificate_pem
                .as_ref()
                .unwrap()
                .as_bytes(),
        )?;
        let mut client =
            ClientConnection::new(Arc::new(client), ServerName::try_from(hostname.to_owned())?)?;
        for _ in 0..10 {
            let mut bytes = Vec::new();
            client.write_tls(&mut bytes)?;
            let mut input = Cursor::new(bytes);
            while input.position() < input.get_ref().len() as u64 {
                server.read_tls(&mut input)?;
                server.process_new_packets()?;
            }
            let mut bytes = Vec::new();
            server.write_tls(&mut bytes)?;
            let mut input = Cursor::new(bytes);
            while input.position() < input.get_ref().len() as u64 {
                client.read_tls(&mut input)?;
                client.process_new_packets()?;
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                assert_eq!(
                    client.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                return Ok(client.negotiated_key_exchange_group().unwrap().name());
            }
        }
        Err("TLS handshake did not complete".into())
    }

    #[test]
    fn pinned_tls_requires_hybrid_exchange_tls13_and_the_correct_identity() {
        let temp = crate::private_tempdir();
        let network = NetworkId::random().unwrap();
        let prepare = |name: &str| {
            ServerIdentity::prepare(
                temp.path().join(name),
                network.clone(),
                name.parse().unwrap(),
                "192.0.2.10:51820".parse().unwrap(),
                LocalDeviceKeys::generate()
                    .unwrap()
                    .ssh_public_key()
                    .unwrap(),
                22,
                443,
            )
            .unwrap()
        };
        let identity = prepare("server");
        let other = prepare("other");
        let id = identity.request().device_id.as_ref().unwrap().to_string();
        let host = format!("node-{}.{}.tako.internal", &id[..32], network);
        let pq = aws_lc_rs::kx_group::X25519MLKEM768;
        let classical = aws_lc_rs::kx_group::X25519;
        assert_eq!(
            handshake(&identity, &identity, pq, &rustls::version::TLS13, &host).unwrap(),
            NamedGroup::X25519MLKEM768
        );
        assert!(
            handshake(
                &identity,
                &identity,
                classical,
                &rustls::version::TLS13,
                &host
            )
            .is_err()
        );
        assert!(
            handshake(
                &identity,
                &identity,
                classical,
                &rustls::version::TLS12,
                &host
            )
            .is_err()
        );
        assert!(handshake(&identity, &other, pq, &rustls::version::TLS13, &host).is_err());
        assert!(
            handshake(
                &identity,
                &identity,
                pq,
                &rustls::version::TLS13,
                "wrong.tako.internal"
            )
            .is_err()
        );
    }

    #[test]
    fn pinned_reqwest_interoperates_with_the_openssl_server_stack() {
        use openssl::{
            pkey::PKey,
            ssl::{SslAcceptor, SslMethod},
            x509::X509,
        };
        use std::{
            io::{Read, Write},
            net::TcpListener,
            time::Duration,
        };
        let temp = crate::private_tempdir();
        let network = NetworkId::random().unwrap();
        let identity = ServerIdentity::prepare(
            temp.path().join("identity"),
            network.clone(),
            "test".parse().unwrap(),
            "192.0.2.1:51820".parse().unwrap(),
            LocalDeviceKeys::generate()
                .unwrap()
                .ssh_public_key()
                .unwrap(),
            22,
            443,
        )
        .unwrap();
        let id = identity.request().device_id.as_ref().unwrap().to_string();
        let host = format!("node-{}.{}.tako.internal", &id[..32], network);
        let paths = identity.tls_paths();
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
        acceptor
            .set_certificate(&X509::from_pem(&fs::read(&paths.certificate).unwrap()).unwrap())
            .unwrap();
        acceptor
            .set_private_key(
                &PKey::private_key_from_pem(&fs::read(&paths.private_key).unwrap()).unwrap(),
            )
            .unwrap();
        acceptor.check_private_key().unwrap();
        let acceptor = acceptor.build();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = reqwest::blocking::Client::builder()
            .use_preconfigured_tls(
                client_config(
                    identity
                        .server_info()
                        .https_certificate_pem
                        .as_ref()
                        .unwrap()
                        .as_bytes(),
                )
                .unwrap(),
            )
            .no_proxy()
            .resolve(&host, address)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("TLS server accept failed: {e}"),
                }
            };
            // BSD sockets can inherit the listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut stream = acceptor.accept(stream).unwrap();
            assert_eq!(stream.ssl().version_str(), "TLSv1.3");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.extend_from_slice(&byte);
                assert!(request.len() < 4096);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let response = client
            .get(format!("https://{host}:{}/", address.port()))
            .send();
        server.join().unwrap();
        assert_eq!(
            response
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .unwrap(),
            "ok"
        );
    }
}
