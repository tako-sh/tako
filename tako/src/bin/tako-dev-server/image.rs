mod worker;
use std::sync::LazyLock;

use bytes::Bytes;
use pingora_core::Result;
use pingora_http::ResponseHeader;
use pingora_proxy::Session;
use tako_images::fetch::{
    self, ImageSourceBytes, image_error_body, image_error_status, image_etag,
};
use tako_images::{
    ImageError, ImageSource, PUBLIC_IMAGE_BASE_PATH, TransformLimits, TransformOptions,
    cache_control, verify_public_image_request,
};

use crate::proxy::RouteTarget;

const IMAGE_ERROR_CACHE_CONTROL: &str = "private, no-store";
static POOL: LazyLock<tako_images::worker::Pool<worker::Container>> =
    LazyLock::new(Default::default);

pub(crate) fn is_image_request_path(path: &str) -> bool {
    path == PUBLIC_IMAGE_BASE_PATH
}

pub(crate) async fn try_handle(
    session: &mut Session,
    target: &RouteTarget,
    path: &str,
    host: &str,
    method: &str,
) -> Result<bool> {
    if !is_image_request_path(path) {
        return Ok(false);
    }
    if method != "GET" && method != "HEAD" {
        return write_image_error(session, 405, "Method Not Allowed").await;
    }

    let accept = session
        .req_header()
        .headers
        .get("accept")
        .and_then(|value| value.to_str().ok());
    let verified =
        match verify_image_request(path, session.req_header().uri.query(), accept, target) {
            Ok(verified) => verified,
            Err(error) => {
                let status = image_error_status(&error);
                return write_image_error(session, status, image_error_body(status)).await;
            }
        };

    let limits = TransformLimits::default();
    let source =
        match load_image_source(&verified.source, target.upstream_port, host, &limits).await {
            Ok(source) => source,
            Err(error) => {
                let status = image_error_status(&error);
                return write_image_error(session, status, image_error_body(status)).await;
            }
        };

    let transformed = match POOL
        .transform(
            &target.app_id,
            &source.bytes,
            source.content_type.as_deref(),
            TransformOptions {
                format: verified.format,
                width: verified.width,
                height: verified.height,
                fit: verified.fit,
                crop: verified.crop,
                quality: verified.quality,
            },
            &limits,
        )
        .await
    {
        Ok(transformed) => transformed,
        Err(error) => {
            let status = image_error_status(&error);
            return write_image_error(session, status, image_error_body(status)).await;
        }
    };

    let mut header = ResponseHeader::build(200, None)?;
    header.insert_header("Content-Type", transformed.content_type)?;
    header.insert_header("Content-Length", transformed.bytes.len().to_string())?;
    let cache_control_header =
        cache_control(verified.visibility, verified.private_browser_cache_max_age);
    header.insert_header("Cache-Control", cache_control_header.as_ref())?;
    if verified.vary_accept {
        header.insert_header("Vary", "Accept")?;
    }
    header.insert_header(
        "ETag",
        image_etag(&transformed.bytes, transformed.content_type),
    )?;
    session
        .write_response_header(Box::new(header), false)
        .await?;

    if method == "HEAD" {
        session.write_response_body(None, true).await?;
    } else {
        session
            .write_response_body(Some(Bytes::from(transformed.bytes)), true)
            .await?;
    }

    Ok(true)
}

fn verify_image_request(
    path: &str,
    query: Option<&str>,
    accept: Option<&str>,
    target: &RouteTarget,
) -> Result<tako_images::VerifiedImageRequest, ImageError> {
    verify_public_image_request(path, query, accept, &target.images)
}

async fn load_image_source(
    source: &ImageSource,
    upstream_port: u16,
    host: &str,
    limits: &TransformLimits,
) -> Result<ImageSourceBytes, ImageError> {
    match source {
        ImageSource::LocalPath(path) => {
            fetch::local(([127, 0, 0, 1], upstream_port).into(), path, host, limits).await
        }
        ImageSource::RemoteUrl(url) => fetch::remote(url, limits).await,
    }
}

async fn write_image_error(session: &mut Session, status: u16, body: &str) -> Result<bool> {
    let mut header = ResponseHeader::build(status, None)?;
    header.insert_header("Cache-Control", IMAGE_ERROR_CACHE_CONTROL)?;
    header.insert_header("Content-Type", "text/plain")?;
    header.insert_header("Content-Length", body.len().to_string())?;
    session
        .write_response_header(Box::new(header), false)
        .await?;
    session
        .write_response_body(Some(Bytes::from(body.to_string())), true)
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::time::Instant;
    use tako_images::worker::IMAGE_WORKER_IDLE_TIMEOUT;

    #[tokio::test]
    #[ignore = "requires Docker or Podman, a Linux image worker and its pinned base image"]
    async fn isolated_local_worker_reuses_then_reaps_the_container() {
        let options = TransformOptions {
            format: tako_images::OutputFormat::Webp,
            width: 16,
            height: None,
            fit: None,
            crop: None,
            quality: 80,
        };
        let limits = TransformLimits::default();
        let invalid = POOL
            .transform("app", b"not an image", None, options, &limits)
            .await;
        assert_eq!(invalid.unwrap_err(), ImageError::UnsupportedFormat);
        let first = worker::active_containers().await;
        assert_eq!(first.len(), 1);
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=").unwrap();
        let result = POOL
            .transform("app", &png, Some("image/png"), options, &limits)
            .await
            .unwrap();
        assert_eq!(result.content_type, "image/webp");
        assert!(result.bytes.starts_with(b"RIFF"));
        assert_eq!(worker::active_containers().await, first);
        POOL.reap(Instant::now() + IMAGE_WORKER_IDLE_TIMEOUT).await;
        assert!(worker::active_containers().await.is_empty());
    }

    #[test]
    fn identifies_image_request_paths() {
        assert!(is_image_request_path("/_tako/image"));
        assert!(!is_image_request_path("/_tako/channels/sse/chat"));
    }
}
