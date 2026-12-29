mod errors;
mod framing;
mod pool;
mod process;
mod protocol;

use pool::{acquire_worker_slot, run_worker_pool_request};
use protocol::{WorkerRequest, decode_worker_response};
use std::time::Duration;
use tako_images::{ImageError, TransformLimits, TransformOptions, TransformedImage};

const IMAGE_WORKER_EXECUTION_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const IMAGE_WORKER_FRAME_MAX_BYTES: usize = 64 * 1024 * 1024;
const IMAGE_WORKER_MIN_CONCURRENCY: usize = 1;
const IMAGE_WORKER_MAX_CONCURRENCY: usize = 2;
const IMAGE_WORKER_QUEUE_CAPACITY: usize = 32;
const IMAGE_LOG_SOURCE: &str = "images";

pub(crate) async fn transform_in_worker(
    app_name: &str,
    source: &[u8],
    source_content_type: Option<&str>,
    options: TransformOptions,
    limits: &TransformLimits,
) -> Result<TransformedImage, ImageError> {
    let _permit = acquire_worker_slot().await?;
    let request = WorkerRequest::new(source, source_content_type, options, limits);
    let input = serde_json::to_vec(&request).map_err(|_| ImageError::TransformFailed)?;
    let output = run_worker_pool_request(app_name, input).await?;
    decode_worker_response(&output, options.format)
}

/// Container entry point. The proxy is the only client, and owns the
/// lifetime of this connection. No app directory or URL enters the worker.
pub fn serve(path: &std::path::Path) -> Result<(), String> {
    use std::{io::Write, os::unix::net::UnixStream};
    let mut socket = UnixStream::connect(path).map_err(|e| e.to_string())?;
    // The pool normally closes the connection first. Also bound the
    // lifetime if the proxy hangs while holding an open socket.
    socket
        .set_read_timeout(Some(IMAGE_WORKER_IDLE_TIMEOUT + Duration::from_secs(60)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(IMAGE_WORKER_EXECUTION_TIMEOUT))
        .map_err(|e| e.to_string())?;
    socket.write_all(b"R").map_err(|e| e.to_string())?;
    while let Some(input) = framing::read_worker_frame_sync(&mut socket)? {
        let response = protocol::handle_request_bytes(&input);
        let output = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        framing::write_worker_frame_sync(&mut socket, &output)?;
    }
    Ok(())
}
