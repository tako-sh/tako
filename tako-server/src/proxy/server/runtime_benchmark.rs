//! Loopback frontend for the standalone runtime benchmark. Run only this
//! ignored test in a dedicated process. Pingora owns the shutdown signals.
use super::*;
use crate::instances::{AppConfig, AppManager};
use crate::scaling::ColdStartConfig;
use crate::socket::{AppState, InstanceState};
use pingora_core::server::RunArgs;
use std::io::Write;

fn port(variable: &str) -> u16 {
    std::env::var(variable)
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .unwrap_or_else(|| panic!("{variable} must be a TCP port in 1..=65535"))
}

#[test]
#[ignore = "run in its own process with the runtime benchmark supervisor"]
fn serve() {
    let http_port = port("TAKO_BENCH_PROXY_PORT");
    let backend_port = port("TAKO_BENCH_BACKEND_PORT");
    assert_ne!(http_port, backend_port, "proxy must not route to itself");

    let data = tempfile::tempdir().unwrap();
    // Keep the app logger running independently of Pingora's HTTP workers.
    let background = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut proxy = {
        let _runtime = background.enter();
        let manager = Arc::new(AppManager::new(data.path().into()));
        let app = manager.register_app(AppConfig {
            name: "bench".into(),
            version: "benchmark".into(),
            path: data.path().into(),
            max_instances: 1,
            ..Default::default()
        });
        // Reserve one slot in the balancer. Activation runs inside upstream_peer
        // and Pingora connects directly to the app's Unix socket.
        let instance = app.allocate_instance();
        instance.set_port(backend_port);
        app.set_instance_state(&instance, InstanceState::Healthy);
        app.set_state(AppState::Running);
        let mut routes = RouteTable::default();
        routes.set_app_routes(app.name(), vec!["bench.localhost".into()]);
        let lb = Arc::new(LoadBalancer::new(manager));
        lb.register_app(app);
        TakoProxy::new(
            lb,
            Arc::new(RwLock::new(routes)),
            ProxyConfig {
                http_port,
                enable_https: false,
                redirect_http_to_https: false,
                metrics_port: None,
                response_cache: None,
                ..Default::default()
            },
            Arc::new(ColdStartManager::new(ColdStartConfig::default())),
            CloudflareIpRanges::default(),
        )
    };

    proxy.runtime_benchmark = true;
    let mut server = Server::new_with_opt_and_conf(None, proxy_server_conf().unwrap());
    server.bootstrap();
    let mut service = pingora_proxy::http_proxy_service(&server.configuration, proxy);
    service.app_logic_mut().unwrap().server_options = Some(public_http_server_options());
    service.add_tcp(&format!("127.0.0.1:{http_port}"));
    service.set_on_listening(|| {
        println!("\nTAKO_BENCH_PROXY_READY");
        std::io::stdout().flush().unwrap();
    });
    server.add_service(service);
    server.run(RunArgs::default());
}

impl TakoProxy {
    // The test service starts in the same private, per-generation directory
    // as the runtime. Only endpoint/ is mounted in the application's namespace.
    pub(in crate::proxy) async fn activate_fixture() -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut connection = tokio::net::UnixStream::connect("control").await?;
        let uid = std::fs::metadata(".")?.uid();
        if uid == 0 || connection.peer_cred()?.uid() != uid {
            return Err(std::io::Error::other("unrecognized runtime peer"));
        }
        connection.write_all(b"A").await?;
        if connection.read_u8().await? != b'+' {
            return Err(std::io::Error::other("runtime rejected activation"));
        }
        Ok(())
    }
}
