//! Loopback frontend for the standalone runtime benchmark. Run only this
//! ignored test in a dedicated process. Pingora owns the shutdown signals.
use super::*;
use crate::instances::{ProjectConfig, ProjectManager};
use crate::scaling::ColdStartConfig;
use crate::socket::{InstanceState, ProjectState};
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
        let manager = Arc::new(ProjectManager::new(data.path().into()));
        let app = manager.register_project(ProjectConfig {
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
        app.set_state(ProjectState::Running);
        let mut routes = RouteTable::default();
        routes.set_app_routes(app.name(), vec!["bench.localhost".into()]);
        let lb = Arc::new(LoadBalancer::new(manager));
        lb.register_project(app);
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

// Cold starts resolve the image and installation from the retained release.
// Create that release before timing the first request, as a deploy would.
fn installed_config(
    data: &std::path::Path,
    image: String,
    sdk: std::path::PathBuf,
) -> ProjectConfig {
    let mut config = ProjectConfig {
        name: "bench".into(),
        version: "benchmark".into(),
        http_generation: "proxybench".into(),
        min_instances: 0,
        max_instances: 1,
        sdk_socket_dir: Some(sdk),
        env_vars: [("GOMAXPROCS".to_string(), "1".to_string())].into(),
        ..Default::default()
    };
    config.path = crate::release::release_app_path(data, &config);
    std::fs::create_dir_all(&config.path).unwrap();
    let manifest = serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION,
        "release_kind": "container",
        "app_name": config.name,
        "version": config.version,
        "container_image_id": image,
        "idle_timeout": config.idle_timeout.as_secs(),
    });
    std::fs::write(config.path.join("app.json"), manifest.to_string()).unwrap();
    config.launch = crate::instances::ProjectLaunch::Container { image, port: 3000 };
    config
}

#[test]
fn installed_proxy_retains_the_imported_image_for_cold_starts() {
    let data = tempfile::tempdir().unwrap();
    let image = format!("sha256:{}", "a".repeat(64));
    let config = installed_config(data.path(), image.clone(), data.path().join("sdk"));
    let root =
        crate::release::app_release_root(data.path(), &config.deployment_id(), &config.version);
    let manifest = crate::app_command::load_release_manifest(&root).unwrap();
    assert_eq!(
        crate::container_runtime::release_image(&manifest).unwrap(),
        image
    );
}

// A separate process per block lets Pingora own its server threads and
// signals. Unlike serve(), use the regular TCP upstream and cold-start path.
#[test]
#[ignore = "dedicated disposable host with installed rootless services"]
fn installed_proxy() {
    use crate::instances::InstanceEvent;
    use std::{env, fs, path::PathBuf, sync::OnceLock, time::Instant};
    use tako_oci::client;

    let dir = PathBuf::from(env::var_os("TAKO_MEASURE_DIR").unwrap());
    let data = PathBuf::from(env::var_os("TAKO_TEST_RUNTIME_DATA").unwrap());
    let engine = env::var("TAKO_MEASURE_ENGINE").unwrap_or_else(|_| "tako-run".into());
    assert_eq!(engine, "tako-run");
    let offset: usize = env::var("TAKO_MEASURE_OFFSET").unwrap().parse().unwrap();
    let count: usize = env::var("TAKO_MEASURE_COUNT").unwrap().parse().unwrap();
    assert!((1..=1000).contains(&count));
    let sdk = data.join("runtime/compose/proxybench");
    fs::create_dir_all(&sdk).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let image = rt
        .block_on(client::import_archive(
            &dir.join("sdk-tako.tar"),
            fs::read_to_string(dir.join("sdk-config-id"))
                .unwrap()
                .trim(),
        ))
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = listener.local_addr().unwrap().port();
    let manager = Arc::new(ProjectManager::new(data.clone()));
    let cold = Arc::new(ColdStartManager::new(ColdStartConfig::default()));
    let mut events = manager.take_event_receiver().unwrap();
    let app = {
        let _runtime = rt.enter();
        manager.register_project(installed_config(&data, image, sdk))
    };
    let mut routes = RouteTable::default();
    routes.set_app_routes(app.name(), vec!["bench.localhost".into()]);
    let lb = Arc::new(LoadBalancer::new(manager.clone()));
    lb.register_project(app.clone());
    let proxy = TakoProxy::new(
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
        cold.clone(),
        CloudflareIpRanges::default(),
    );

    // Mirror the instance-ready event bridge. The real spawner must
    // authenticate the SDK response before the queued requests can proceed.
    let ready = cold.clone();
    let active = app.clone();
    rt.spawn(async move {
        while let Some(event) = events.recv().await {
            if let InstanceEvent::Ready { app, instance_id } = event
                && active
                    .get_instance(&instance_id)
                    .is_some_and(|i| i.state() == InstanceState::Healthy)
            {
                ready.mark_ready(&app);
            }
        }
    });
    static LISTENING: OnceLock<std::sync::mpsc::Sender<()>> = OnceLock::new();
    let (tx, rx) = std::sync::mpsc::channel();
    LISTENING.set(tx).unwrap();
    drop(listener);
    std::thread::spawn(move || {
        let mut server = Server::new_with_opt_and_conf(None, proxy_server_conf().unwrap());
        server.bootstrap();
        let mut service = pingora_proxy::http_proxy_service(&server.configuration, proxy);
        service.app_logic_mut().unwrap().server_options = Some(public_http_server_options());
        service.add_tcp(&format!("127.0.0.1:{http_port}"));
        service.set_on_listening(|| LISTENING.get().unwrap().send(()).unwrap());
        server.add_service(service);
        server.run(RunArgs::default());
    });
    rx.recv_timeout(Duration::from_secs(20)).unwrap();
    let mut output = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("proxy.jsonl"))
        .unwrap();
    rt.block_on(async {
        let http = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .timeout(Duration::from_secs(45))
            .pool_max_idle_per_host(0)
            .build()
            .unwrap();
        let labels = ["sh.tako.kind=http".to_string()];
        assert!(client::list(&labels).await.unwrap().is_empty());
        // One independent burst of each size in every ABBA block.
        let bursts = [10, 100, 1000];
        for (index, concurrency) in std::iter::repeat_n(1, count + 2).chain(bursts).enumerate() {
            assert!(app.get_instances().is_empty());
            cold.reset("bench");
            app.set_state(ProjectState::Running);
            let gate = Arc::new(tokio::sync::Barrier::new(concurrency + 1));
            let mut requests = tokio::task::JoinSet::new();
            for _ in 0..concurrency {
                let request = http
                    .get(format!("http://127.0.0.1:{http_port}/"))
                    .header("Host", "bench.localhost");
                let gate = gate.clone();
                requests.spawn(async move {
                    gate.wait().await;
                    let start = Instant::now();
                    let response = request.send().await.unwrap();
                    let status = response.status();
                    let body = response.text().await.unwrap();
                    (start.elapsed().as_secs_f64() * 1000., status, body)
                });
            }
            gate.wait().await;
            let mut latencies = Vec::with_capacity(concurrency);
            while let Some(result) = requests.join_next().await {
                let (elapsed, status, body) = result.unwrap();
                assert_eq!(
                    status,
                    200,
                    "proxy failed, launch error {:?}",
                    app.last_error()
                );
                assert!(body.contains("<h1>Tako Go app</h1>"));
                latencies.push(elapsed);
            }
            assert_eq!(app.get_instances().len(), 1);
            let tasks = client::list(&labels).await.unwrap();
            assert_eq!(tasks.len(), 1);
            let bundle = tako_oci::run_dir()
                .join("tasks")
                .join(tasks[0]["id"].as_str().unwrap());
            assert!(bundle.join("run.json").exists());
            assert!(!bundle.join("config.json").exists());
            manager.stop_project("bench").await.unwrap();
            assert!(client::list(&labels).await.unwrap().is_empty());
            if index >= 2 {
                let row = serde_json::json!({"engine":engine,"sample":offset + index - 2,
                    "concurrency":concurrency, "proxy_ms":latencies});
                writeln!(output, "{row}").unwrap();
            }
        }
    });
}
