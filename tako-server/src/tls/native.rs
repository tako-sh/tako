//! Enforce the native control TLS policy before OpenSSL selects key exchange.
use foreign_types::ForeignTypeRef;
use openssl::{
    error::ErrorStack,
    ssl::{ClientHelloResponse, NameType, SslContextBuilder, SslRef, SslVersion},
};

fn extension(ssl: &SslRef, kind: u32) -> Option<&[u8]> {
    let mut data = std::ptr::null();
    let mut len = 0;
    // OpenSSL owns this buffer for the duration of the ClientHello callback.
    let found =
        unsafe { openssl_sys::SSL_client_hello_get0_ext(ssl.as_ptr(), kind, &mut data, &mut len) };
    if found != 1 || data.is_null() {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(data, len) })
}

fn hostname(data: &[u8]) -> Option<&str> {
    if data.len() < 5
        || usize::from(u16::from_be_bytes([data[0], data[1]])) != data.len() - 2
        || data[2] != 0
        || usize::from(u16::from_be_bytes([data[3], data[4]])) != data.len() - 5
    {
        return None;
    }
    std::str::from_utf8(&data[5..]).ok()
}

fn native(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("node-") && name.ends_with(".tako.internal")
}

pub(crate) fn configure(builder: &mut SslContextBuilder) {
    builder.set_client_hello_callback(|ssl, _alert| {
        if extension(ssl, 0).and_then(hostname).is_some_and(native) {
            // Refuse resumption and early data, including tickets obtained for a
            // public SNI on this shared listener.
            if extension(ssl, 41).is_some() || extension(ssl, 42).is_some() {
                return Err(ErrorStack::get());
            }
            ssl.set_min_proto_version(Some(SslVersion::TLS1_3))?;
            ssl.set_max_proto_version(Some(SslVersion::TLS1_3))?;
            ssl.set_ciphersuites("TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256")?;
            ssl.set_num_tickets(0)?;
            pingora_core::tls::ext::ssl_set_groups_list(ssl, "X25519MLKEM768")?;
        }
        Ok(ClientHelloResponse::SUCCESS)
    });
}

/// Set only by our TLS callback after the enforced handshake succeeds. HTTP
/// Host or forwarded headers cannot turn a public TLS session into a native one.
pub(crate) struct NativeTls(pub String);
pub(crate) fn authenticated(ssl: &SslRef) -> Option<NativeTls> {
    let name = ssl.servername(NameType::HOST_NAME)?;
    (native(name) && ssl.version2() == Some(SslVersion::TLS1_3) && !ssl.session_reused())
        .then(|| NativeTls(name.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_listener_rejects_classical_kex_while_public_tls_keeps_compatibility() {
        use openssl::ssl::{SslAcceptor, SslConnector, SslFiletype, SslMethod, SslVerifyMode};
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
            time::Duration,
        };
        let root = tempfile::tempdir().unwrap();
        let identity = tako_network::ServerIdentity::prepare(
            root.path().join("node"),
            tako_network::NetworkId::random().unwrap(),
            "node".parse().unwrap(),
            "192.0.2.10:51820".parse().unwrap(),
            tako_network::LocalDeviceKeys::generate()
                .unwrap()
                .ssh_public_key()
                .unwrap(),
            22,
            443,
        )
        .unwrap();
        for (host, group, expected) in [
            ("node-test.network.tako.internal", "X25519MLKEM768", true),
            ("node-test.network.tako.internal", "X25519", false),
            ("public.example", "X25519MLKEM768", true),
            ("public.example", "X25519", true),
        ] {
            let paths = identity.tls_paths();
            let mut server = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
            server.set_certificate_chain_file(&paths.fullchain).unwrap();
            server
                .set_private_key_file(&paths.private_key, SslFiletype::PEM)
                .unwrap();
            configure(&mut server);
            let server = server.build();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = std::thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                match server.accept(socket) {
                    Ok(mut tls) => {
                        tls.write_all(b"ok").unwrap();
                        true
                    }
                    Err(_) => false,
                }
            });
            let mut client = SslConnector::builder(SslMethod::tls()).unwrap();
            // This test isolates server negotiation from certificate policy;
            // pinned certificate/authentication policy is tested in tako-network.
            client.set_verify(SslVerifyMode::NONE);
            client.set_groups_list(group).unwrap();
            let socket = TcpStream::connect(address).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let result = client.build().connect(host, socket).and_then(|mut tls| {
                let mut bytes = [0; 2];
                tls.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"ok");
                Ok(())
            });
            assert_eq!(result.is_ok(), expected, "{host} {group}");
            assert_eq!(worker.join().unwrap(), expected);
        }
    }

    #[test]
    fn sni_parser_is_bounded_and_requires_one_exact_name() {
        let name = b"node-test.network.tako.internal";
        let mut bytes = Vec::from(((name.len() + 3) as u16).to_be_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        bytes.extend_from_slice(name);
        assert!(hostname(&bytes).is_some_and(native));
        for len in 0..bytes.len() {
            assert!(hostname(&bytes[..len]).is_none());
        }
        bytes.push(0);
        assert!(hostname(&bytes).is_none());
        assert!(!native("node-test.network.tako.internal.example.com"));
        assert!(!native("app.tako.internal"));
    }
}
