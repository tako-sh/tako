mod process;
#[cfg(target_os = "linux")]
mod sandbox;
use std::{sync::LazyLock, time::Duration};
use tako_images::{
    ImageError, TransformLimits, TransformOptions, TransformedImage,
    worker::{IMAGE_WORKER_IDLE_TIMEOUT as IDLE_TIMEOUT, Pool},
};

static POOL: LazyLock<Pool<process::ImageWorkerProcess>> = LazyLock::new(Pool::default);

pub(crate) async fn transform_in_worker(
    app_name: &str,
    source: &[u8],
    source_content_type: Option<&str>,
    options: TransformOptions,
    limits: &TransformLimits,
) -> Result<TransformedImage, ImageError> {
    POOL.transform(app_name, source, source_content_type, options, limits)
        .await
}

pub fn serve(path: &std::path::Path) -> Result<(), String> {
    let socket = std::os::unix::net::UnixStream::connect(path).map_err(|e| e.to_string())?;
    socket
        .set_read_timeout(Some(IDLE_TIMEOUT + Duration::from_secs(60)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    sandbox::deny_new_sockets().map_err(|e| format!("Install image worker socket filter: {e}"))?;
    tako_images::worker::serve(&socket, &socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    #[tokio::test]
    #[ignore = "restarts a disposable installed rootless runtime with a live image worker"]
    async fn installed_image_worker_reuses_then_reaps_the_task() {
        // The HTTP error intentionally omits private runtime details. Keep
        // the underlying OCI diagnostic in the test runner's captured log.
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let tasks = || async {
            roka_oci::client::list(&[
                "sh.tako.kind=system".into(),
                "sh.tako.service=images".into(),
            ])
            .await
            .unwrap()
        };
        assert!(tasks().await.is_empty());
        let options = TransformOptions {
            format: tako_images::OutputFormat::Webp,
            width: 16,
            height: None,
            fit: None,
            crop: None,
            quality: 75,
        };
        let limits = TransformLimits::default();
        assert!(matches!(
            transform_in_worker("example", b"invalid", None, options, &limits).await,
            Err(ImageError::UnsupportedFormat)
        ));
        let first = tasks().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["running"], true);
        // The supervisor must adopt the existing worker and its private bridge.
        // Keep the original socket open and use it again after takeover.
        assert!(
            std::process::Command::new("systemctl")
                .args(["--user", "restart", "roka-runtime.service"])
                .status()
                .unwrap()
                .success()
        );
        let restored = tasks().await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0]["running"], true);
        assert_eq!(restored[0]["id"], first[0]["id"]);
        assert_eq!(restored[0]["pid"], first[0]["pid"]);
        use base64::{Engine, engine::general_purpose::STANDARD};
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=").unwrap();
        let result = transform_in_worker("example", &png, Some("image/png"), options, &limits)
            .await
            .unwrap();
        assert_eq!(result.content_type, "image/webp");
        assert_eq!(tasks().await[0]["id"], first[0]["id"]);
        POOL.reap(Instant::now() + IDLE_TIMEOUT).await;
        assert!(tasks().await.is_empty());
    }
}
