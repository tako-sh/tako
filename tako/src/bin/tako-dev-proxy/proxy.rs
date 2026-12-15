use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::Mutex;

use crate::control::{CONTROL_SOCKET_PATH, ProxyCommand, ProxyResponse};

pub(super) const HTTPS_UPSTREAM: &str = "127.0.0.1:47831";
pub(super) const HTTP_UPSTREAM: &str = "127.0.0.1:47830";
const IDLE_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const IDLE_TICK: Duration = Duration::from_secs(60);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct ProxyState {
    active_connections: Arc<AtomicUsize>,
    last_activity: Arc<std::sync::Mutex<Instant>>,
}

impl ProxyState {
    fn new() -> Self {
        Self {
            active_connections: Arc::new(AtomicUsize::new(0)),
            last_activity: Arc::new(std::sync::Mutex::new(Instant::now())),
        }
    }

    fn connection_started(&self) -> ActiveConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        self.record_activity();
        ActiveConnectionGuard {
            state: self.clone(),
        }
    }

    fn record_activity(&self) {
        if let Ok(mut last_activity) = self.last_activity.lock() {
            *last_activity = Instant::now();
        }
    }

    fn should_exit_for_idle(&self) -> bool {
        let idle_for = self
            .last_activity
            .lock()
            .map(|instant| instant.elapsed())
            .unwrap_or_default();
        self.active_connections.load(Ordering::Relaxed) == 0 && idle_for >= IDLE_TIMEOUT
    }
}

struct ActiveConnectionGuard {
    state: ProxyState,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.state
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
        self.state.record_activity();
    }
}

struct LanListener {
    addr: String,
    task: tokio::task::JoinHandle<()>,
}

type LanState = Mutex<Option<LanListener>>;

pub(crate) async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let state = ProxyState::new();
    #[cfg(target_os = "macos")]
    let mut ingress = tokio::task::JoinSet::new();
    #[cfg(target_os = "macos")]
    for (listener, upstream) in super::macos::listeners()? {
        let state = state.clone();
        ingress.spawn(async move { run_listener(&listener, upstream, &state).await });
    }

    let mut idle_tick = tokio::time::interval(IDLE_TICK);
    let idle = async {
        loop {
            idle_tick.tick().await;
            if state.should_exit_for_idle() {
                return;
            }
        }
    };

    #[cfg(target_os = "linux")]
    tokio::select! {
        result = serve_control(state.clone()) => result?,
        _ = idle => { let _ = std::fs::remove_file(CONTROL_SOCKET_PATH); }
    }

    // On macOS local ingress is required, but LAN control is optional.
    #[cfg(target_os = "macos")]
    tokio::select! {
        Some(result) = ingress.join_next() => result??,
        Ok(()) = serve_control(state.clone()) => {},
        _ = idle => {}
    }
    Ok(())
}

async fn serve_control(state: ProxyState) -> std::io::Result<()> {
    let lan = Arc::new(LanState::default());
    let _ = std::fs::remove_file(CONTROL_SOCKET_PATH);
    let listener = UnixListener::bind(CONTROL_SOCKET_PATH)?;
    let _ = std::fs::set_permissions(
        CONTROL_SOCKET_PATH,
        std::os::unix::fs::PermissionsExt::from_mode(0o666),
    );
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        state.record_activity();
        let lan = lan.clone();
        let state = state.clone();
        tokio::spawn(async move {
            let _ = tako_socket::serve_jsonl_connection(
                stream,
                |cmd| handle_command(cmd, &lan, &state),
                |err| ProxyResponse::Error {
                    message: format!("invalid command: {err}"),
                },
            )
            .await;
        });
    }
}

async fn handle_command(
    cmd: ProxyCommand,
    lan_state: &LanState,
    proxy_state: &ProxyState,
) -> ProxyResponse {
    match cmd {
        ProxyCommand::EnableLan { bind_addr } => {
            let addr = bind_addr.unwrap_or_else(|| "0.0.0.0".to_string());
            match enable_lan(lan_state, proxy_state, &addr).await {
                Ok(()) => ProxyResponse::LanEnabled { addr },
                Err(e) => ProxyResponse::Error { message: e },
            }
        }
        ProxyCommand::DisableLan => {
            stop_lan(&mut *lan_state.lock().await).await;
            ProxyResponse::LanDisabled
        }
        ProxyCommand::Status => {
            let state = lan_state.lock().await;
            ProxyResponse::Status {
                lan_enabled: state.is_some(),
                lan_addr: state.as_ref().map(|lan| lan.addr.clone()),
            }
        }
    }
}

async fn enable_lan(
    lan_state: &LanState,
    proxy_state: &ProxyState,
    bind_addr: &str,
) -> Result<(), String> {
    let mut state = lan_state.lock().await;
    if state
        .as_ref()
        .is_some_and(|lan| lan.addr == bind_addr && !lan.task.is_finished())
    {
        return Ok(());
    }
    stop_lan(&mut state).await;

    let https = super::bind_lan_listener(&format!("{bind_addr}:443"), "HTTPS").await?;
    let http = super::bind_lan_listener(&format!("{bind_addr}:80"), "HTTP").await?;
    *state = Some(start_lan(bind_addr, https, http, proxy_state.clone()));
    Ok(())
}

fn start_lan(addr: &str, https: TcpListener, http: TcpListener, state: ProxyState) -> LanListener {
    // Both accept loops belong to one task. Aborting and joining it releases
    // both ports before a rebind, while established connections can finish.
    let task = tokio::spawn(async move {
        tokio::join!(
            accept_lan(https, HTTPS_UPSTREAM, &state),
            accept_lan(http, HTTP_UPSTREAM, &state),
        );
    });
    LanListener {
        addr: addr.to_owned(),
        task,
    }
}

async fn stop_lan(state: &mut Option<LanListener>) {
    if let Some(lan) = state.take() {
        lan.task.abort();
        let _ = lan.task.await;
    }
}

async fn accept_lan(listener: TcpListener, upstream: &'static str, state: &ProxyState) {
    // LAN listeners retry transient errors. A failed launchd listener instead
    // propagates the error so launchd can restart the helper.
    while run_listener(&listener, upstream, state).await.is_err() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_listener(
    listener: &TcpListener,
    upstream: &'static str,
    state: &ProxyState,
) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        state.record_activity();
        tokio::spawn(proxy_connection(stream, upstream, state.clone()));
    }
}

async fn proxy_connection(stream: TcpStream, upstream: &'static str, state: ProxyState) {
    let _guard = state.connection_started();
    let Ok(Ok(mut upstream_stream)) =
        tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(upstream)).await
    else {
        return;
    };
    let mut downstream = stream;
    let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream_stream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_exit_requires_zero_connections_and_elapsed_timeout() {
        let state = ProxyState::new();
        assert!(!state.should_exit_for_idle());
        *state.last_activity.lock().expect("lock") =
            Instant::now() - IDLE_TIMEOUT - Duration::from_secs(1);
        assert!(state.should_exit_for_idle());
        state.active_connections.store(1, Ordering::Relaxed);
        assert!(!state.should_exit_for_idle());
    }

    #[tokio::test]
    async fn stopping_lan_releases_both_ports_before_returning() {
        let https = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ports = [https.local_addr().unwrap(), http.local_addr().unwrap()];
        let lan = LanState::new(Some(start_lan("127.0.0.1", https, http, ProxyState::new())));
        tokio::task::yield_now().await;
        enable_lan(&lan, &ProxyState::new(), "127.0.0.1")
            .await
            .unwrap();
        for port in ports {
            assert!(TcpListener::bind(port).await.is_err());
        }
        stop_lan(&mut *lan.lock().await).await;
        for port in ports {
            TcpListener::bind(port).await.unwrap();
        }
    }

    #[test]
    fn retries_only_for_addr_in_use() {
        assert!(super::super::should_retry_lan_bind(&std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "busy"
        )));
        assert!(!super::super::should_retry_lan_bind(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "nope"
        )));
    }
}
