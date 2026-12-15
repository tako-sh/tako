mod control;

use std::time::Duration;

fn should_retry_lan_bind(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AddrInUse
}

async fn bind_lan_listener(addr: &str, label: &str) -> Result<tokio::net::TcpListener, String> {
    // Give the bind up to ~3s to succeed. Real-world LAN teardown + rebind can
    // race with the just-shut-down listener dropping its socket under load,
    // and the client already shows "Starting LAN mode…" during this window
    // so the delay is explained.
    const MAX_ATTEMPTS: usize = 30;
    const RETRY_DELAY: Duration = Duration::from_millis(100);

    for attempt in 1..=MAX_ATTEMPTS {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(error) if should_retry_lan_bind(&error) && attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(error) => return Err(format!("failed to bind LAN {label} on {addr}: {error}")),
        }
    }
    unreachable!()
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod proxy;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    if matches!(std::env::args().nth(1).as_deref(), Some("bootstrap")) {
        return macos::bootstrap();
    }
    proxy::run().await
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    Err("tako-dev-proxy is only supported on macOS and Linux".into())
}
