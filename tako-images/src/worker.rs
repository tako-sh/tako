//! The same bounded image protocol and idle pool run in both proxies.
mod errors;
mod framing;
mod pool;
mod protocol;

pub use framing::{read_worker_frame_async, write_worker_frame_async};
pub use pool::{Pool, Worker};

use std::time::Duration;

const IMAGE_WORKER_EXECUTION_TIMEOUT: Duration = Duration::from_secs(30);
pub const IMAGE_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const IMAGE_WORKER_FRAME_MAX_BYTES: usize = 64 * 1024 * 1024;
const IMAGE_WORKER_MIN_CONCURRENCY: usize = 1;
const IMAGE_WORKER_MAX_CONCURRENCY: usize = 2;
const IMAGE_WORKER_QUEUE_CAPACITY: usize = 32;
const IMAGE_LOG_SOURCE: &str = "images";

pub const IMAGE: &str = include_str!("../worker.image").trim_ascii();

/// Only the worker process decodes untrusted image bytes.
pub fn serve(mut input: impl std::io::Read, mut output: impl std::io::Write) -> Result<(), String> {
    output
        .write_all(b"R")
        .and_then(|_| output.flush())
        .map_err(|e| e.to_string())?;
    while let Some(request) = framing::read_worker_frame_sync(&mut input)? {
        let response = protocol::handle_request_bytes(&request);
        let bytes = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        framing::write_worker_frame_sync(&mut output, &bytes)?;
    }
    Ok(())
}
