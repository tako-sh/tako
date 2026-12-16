//! Shared, bounded image downloads. Keep DNS validation and the pinned
//! connection in the same operation, including when a hostname has many IPs.
use crate::{ImageError, TransformLimits, ip_is_private_or_local};
use reqwest::{Client, ClientBuilder, Url, redirect::Policy};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::OnceLock, time::Duration};
use tokio::{net::lookup_host, time::timeout};

pub struct ImageSourceBytes {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

pub async fn remote(url: &str, limits: &TransformLimits) -> Result<ImageSourceBytes, ImageError> {
    let parsed = crate::source::parse_remote_url(url)?;
    let client = if let Some(host) = parsed.domain() {
        let port = parsed
            .port_or_known_default()
            .ok_or(ImageError::InvalidSource)?;
        let addrs = resolve_remote_addrs(host, port).await?;
        image_http_client_builder()
            .resolve_to_addrs(host, &addrs)
            .build()
            .map_err(|_| ImageError::TransformFailed)?
    } else {
        // Literal IPs were already checked by parse_remote_url.
        image_http_client().clone()
    };
    fetch_image_source(client.get(parsed), limits).await
}

/// HTTP is confined to the selected app's loopback listener on this path.
/// Set the path and query separately so they cannot change the authority.
fn local_url(endpoint: SocketAddr, path: &str) -> Result<Url, ImageError> {
    if !endpoint.ip().is_loopback() || endpoint.port() == 0 || !path.starts_with('/') {
        return Err(ImageError::InvalidSource);
    }
    let mut url = Url::parse("http://127.0.0.1/").expect("valid loopback URL");
    url.set_ip_host(endpoint.ip())
        .map_err(|_| ImageError::InvalidSource)?;
    url.set_port(Some(endpoint.port()))
        .map_err(|_| ImageError::InvalidSource)?;
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    url.set_path(path);
    url.set_query(query);
    Ok(url)
}

pub async fn local(
    endpoint: SocketAddr,
    path: &str,
    host: &str,
    limits: &TransformLimits,
) -> Result<ImageSourceBytes, ImageError> {
    let request = image_http_client()
        .get(local_url(endpoint, path)?)
        .header("Host", host);
    fetch_image_source(request, limits).await
}

async fn fetch_image_source(
    request: reqwest::RequestBuilder,
    limits: &TransformLimits,
) -> Result<ImageSourceBytes, ImageError> {
    let mut response = request
        .send()
        .await
        .map_err(|_| ImageError::TransformFailed)?;
    if !response.status().is_success() {
        return Err(ImageError::InvalidSource);
    }
    if response
        .content_length()
        .is_some_and(|len| len > limits.max_source_bytes as u64)
    {
        return Err(ImageError::SourceTooLarge);
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = read_response_body_limited(&mut response, limits.max_source_bytes).await?;
    Ok(ImageSourceBytes {
        bytes,
        content_type,
    })
}

async fn resolve_remote_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, ImageError> {
    let addrs = timeout(Duration::from_secs(3), lookup_host((host, port)))
        .await
        .map_err(|_| ImageError::TransformFailed)?
        .map_err(|_| ImageError::InvalidSource)?
        .collect::<Vec<_>>();
    validate_remote_resolved_addrs(&addrs)?;
    Ok(addrs)
}

fn validate_remote_resolved_addrs(addrs: &[SocketAddr]) -> Result<(), ImageError> {
    if addrs.is_empty() || addrs.iter().any(|addr| ip_is_private_or_local(addr.ip())) {
        return Err(ImageError::InvalidSource);
    }
    Ok(())
}

async fn read_response_body_limited(
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ImageError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ImageError::TransformFailed)?
    {
        append_limited_body_chunk(&mut bytes, &chunk, max_bytes)?;
    }
    Ok(bytes)
}

fn append_limited_body_chunk(
    bytes: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> Result<(), ImageError> {
    let next_len = bytes
        .len()
        .checked_add(chunk.len())
        .ok_or(ImageError::SourceTooLarge)?;
    if next_len > max_bytes {
        return Err(ImageError::SourceTooLarge);
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

fn image_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        image_http_client_builder()
            .build()
            .expect("image HTTP client configuration is valid")
    })
}

fn image_http_client_builder() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
}

pub fn image_error_status(error: &ImageError) -> u16 {
    match error {
        ImageError::InvalidUrl
        | ImageError::InvalidSource
        | ImageError::InvalidWidth
        | ImageError::InvalidHeight
        | ImageError::InvalidResize
        | ImageError::InvalidQuality
        | ImageError::InvalidBrowserCacheMaxAge => 400,
        ImageError::InvalidSignature | ImageError::Expired => 403,
        ImageError::SourceTooLarge | ImageError::ImageTooLarge => 413,
        ImageError::UnsupportedFormat => 415,
        ImageError::TransformFailed => 502,
        ImageError::TransformQueueFull => 503,
    }
}

pub fn image_error_body(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

pub fn image_etag(bytes: &[u8], content_type: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tako-image-response-v0");
    hasher.update(b"\n");
    hasher.update(content_type.as_bytes());
    hasher.update(b"\n");
    hasher.update(bytes);
    format!("\"{}\"", hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn local_fetch_keeps_the_app_endpoint_and_forwards_the_host_and_query() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let path = "//other.example/a%20b.png?q=a%2Fb&v=1";
        let app = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("GET {path} HTTP/1.1")
            );
            let mut found_host = false;
            while let Some(header) = lines.next_line().await.unwrap() {
                if header.is_empty() {
                    break;
                }
                found_host |= header.eq_ignore_ascii_case("host: app.example");
            }
            assert!(found_host);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nimg")
                .await
                .unwrap();
        });
        let image = local(addr, path, "app.example", &TransformLimits::default())
            .await
            .unwrap();
        assert_eq!(image.bytes, b"img");
        app.await.unwrap();
    }

    #[test]
    fn local_fetch_rejects_non_loopback_endpoints_and_absolute_urls() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 47831));
        for (endpoint, path) in [
            (addr, "https://other.example/img"),
            ("192.0.2.1:80".parse().unwrap(), "/img"),
            ("127.0.0.1:0".parse().unwrap(), "/img"),
        ] {
            assert_eq!(local_url(endpoint, path), Err(ImageError::InvalidSource));
        }
    }

    #[test]
    fn image_errors_map_to_public_safe_status_codes() {
        assert_eq!(image_error_status(&ImageError::InvalidSignature), 403);
        assert_eq!(image_error_status(&ImageError::SourceTooLarge), 413);
        assert_eq!(image_error_status(&ImageError::UnsupportedFormat), 415);
        assert_eq!(image_error_status(&ImageError::TransformQueueFull), 503);
    }

    #[test]
    fn image_etag_changes_with_response_bytes() {
        let left = image_etag(b"one", "image/webp");
        let right = image_etag(b"two", "image/webp");

        assert_ne!(left, right);
    }

    #[test]
    fn image_etag_changes_with_content_type() {
        let left = image_etag(b"bytes", "image/avif");
        let right = image_etag(b"bytes", "image/webp");

        assert_ne!(left, right);
    }

    #[test]
    fn response_body_chunks_stop_at_source_limit() {
        let mut bytes = vec![0_u8; 4];

        let err = append_limited_body_chunk(&mut bytes, &[1, 2, 3], 6).unwrap_err();

        assert_eq!(err, ImageError::SourceTooLarge);
        assert_eq!(bytes.len(), 4);
    }

    #[test]
    fn private_resolved_remote_addrs_are_rejected() {
        let private_addr = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), 80));

        let err = validate_remote_resolved_addrs(&[private_addr]).unwrap_err();

        assert_eq!(err, ImageError::InvalidSource);
    }

    #[test]
    fn special_purpose_resolved_remote_addrs_are_rejected() {
        let public_addr = SocketAddr::from((Ipv4Addr::new(93, 184, 216, 34), 443));
        for ip in [
            "192.0.0.8",
            "198.18.0.1",
            "203.0.113.7",
            "240.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::1",
            "2001:db8::1",
            "100::1",
        ] {
            let addr = SocketAddr::new(ip.parse().unwrap(), 443);
            // One refused answer poisons the whole resolution.
            let err = validate_remote_resolved_addrs(&[public_addr, addr]).unwrap_err();
            assert_eq!(err, ImageError::InvalidSource, "{ip}");
        }
    }

    #[test]
    fn public_resolved_remote_addrs_are_allowed() {
        let public_addr = SocketAddr::from((Ipv4Addr::new(93, 184, 216, 34), 80));
        let public_v6: SocketAddr = "[2606:4700:4700::1111]:80".parse().unwrap();

        validate_remote_resolved_addrs(&[public_addr, public_v6]).expect("public address");
    }

    #[tokio::test]
    async fn invalid_remote_sources_are_rejected_before_connecting() {
        for url in [
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://user:pass@93.184.216.34/",
            "ftp://93.184.216.34/",
        ] {
            assert!(matches!(
                remote(url, &TransformLimits::default()).await,
                Err(ImageError::InvalidSource)
            ));
        }
    }
}
