//! End-to-end measurements against the installed, rootless service. The
//! caller owns a disposable host, switches the service between blocks and
//! supplies only the repository's static Go SDK fixture.
#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpStream},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use tako_oci::{
    client, run_dir,
    service::{Limits, Network, PublishedPort, Secret, Service},
};

fn request(port: u16, token: Option<&str>) -> io::Result<String> {
    let mut tcp =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))?;
    tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(2)))?;
    tcp.set_nodelay(true)?;
    let msg = match token {
        Some(value) => format!(
            "GET /status HTTP/1.0\r\nHost: bench.tako\r\nx-tako-internal-token: {value}\r\n\r\n"
        ),
        None => "GET / HTTP/1.0\r\nHost: localhost\r\n\r\n".into(),
    };
    tcp.write_all(msg.as_bytes())?;
    let mut response = String::new();
    tcp.take(8192).read_to_string(&mut response)?;
    Ok(response)
}

fn healthy(port: u16, token: &str) {
    let start = Instant::now();
    loop {
        let response = match request(port, Some(token)) {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => String::new(),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                String::new()
            }
            Err(e) => panic!("health connection: {}", e.kind()),
        };
        if !response.is_empty() {
            let (head, body) = response
                .split_once("\r\n\r\n")
                .expect("complete HTTP response");
            assert!(head.lines().next().unwrap().contains(" 200 "));
            assert!(
                head.lines()
                    .any(|line| line.split_once(':').is_some_and(|(name, value)| name
                        .eq_ignore_ascii_case("x-tako-internal-token")
                        && value.trim() == token))
            );
            let value: Value = serde_json::from_str(body).unwrap();
            assert_eq!(value["status"], "healthy");
            assert_eq!(value["pid"], 1);
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "health timeout");
        std::thread::sleep(Duration::from_micros(100));
    }
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn start_ticks(pid: u64) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}

struct Fixture {
    token: String,
    service: Service,
}

fn fixture(image: &str, name: &str) -> Fixture {
    let mut entropy = [0; 32];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut entropy)
        .unwrap();
    let token = hex::encode(entropy);
    let mut service = Service::new(image, Some(name));
    service.labels.push(("sh.tako.kind".into(), "http".into()));
    service
        .networks
        .push(Network::named("tako-app-bench".into()));
    service.ports.push(PublishedPort {
        host: None,
        target: 3000,
    });
    service.limits = Limits {
        memory: Some("128m".into()),
        cpus: Some("1".into()),
        pids: Some("64".into()),
        ..Default::default()
    };
    service.read_only = true;
    service.cap_drop.push("ALL".into());
    service.secrets.push(Secret {
        target: "/run/tako-bootstrap.json".into(),
        value: json!({"token":token}).to_string(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    service.env = [
        ("HOST", "0.0.0.0"),
        ("PORT", "3000"),
        ("GOMAXPROCS", "1"),
        ("TAKO_APP_NAME", "bench"),
        ("TAKO_BOOTSTRAP_DATA", "file:/run/tako-bootstrap.json"),
    ]
    .map(|(k, v)| (k.into(), v.into()))
    .into();
    Fixture { token, service }
}

async fn sample(image: &str, engine: &str, adopt: bool) -> Value {
    let Fixture { token, service } = fixture(image, "bench-sdk");
    let wake = Instant::now();
    let id = client::create(service).await.unwrap();
    let created = Instant::now();
    let info = client::inspect(&id).await.unwrap();
    let port = u16::try_from(info["ports"][0]["host"].as_u64().unwrap()).unwrap();
    let start = Instant::now();
    client::start(&id).await.unwrap();
    let launched = Instant::now();
    healthy(port, &token);
    let ready = Instant::now();
    let page = request(port, None).unwrap();
    assert!(
        page.lines().next().unwrap().contains(" 200 ") && page.contains("<h1>Tako Go app</h1>")
    );
    let first = Instant::now();
    // Read the service's existing boot-local journal after the timed
    // requests. These timestamps are coarse filesystem wall times, only
    // diagnostic. The startup percentiles above use a monotonic clock.
    let network = run_dir().join("networks").join(&id);
    let modified = |file| {
        fs::metadata(network.join(file))
            .unwrap()
            .modified()
            .unwrap()
    };
    let network_window = modified("ready")
        .duration_since(modified("lease.json"))
        .ok();
    let bundle = run_dir().join("tasks").join(&id);
    assert_eq!(bundle.join("run.json").exists(), engine == "tako-run");
    assert_eq!(bundle.join("config.json").exists(), engine == "crun");
    assert_eq!(info["runtime"], engine);
    assert!(
        request(port, Some("wrong"))
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .contains(" 401 ")
    );
    if adopt {
        // The new service must adopt the same process, published port,
        // start time and credential. A fresh launch cannot satisfy this test.
        let pid = client::inspect(&id).await.unwrap()["pid"].as_u64().unwrap();
        let ticks = start_ticks(pid);
        assert!(
            Command::new("systemctl")
                .args(["--user", "restart", "tako-runtime.service"])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(client::inspect(&id).await.unwrap()["pid"], pid);
        assert_eq!(start_ticks(pid), ticks);
        healthy(port, &token);
    }
    let stop = Instant::now();
    client::stop(&id, 5).await.unwrap();
    if !adopt {
        assert_eq!(client::wait(&id).await.unwrap(), 0);
    }
    client::remove(&id).await.unwrap();
    let end = Instant::now();
    assert!(!bundle.exists() && !network.exists());
    let mut sample = json!({"engine":engine, "create_ms":millis(created-wake), "prepare_ms":millis(start-wake),
        "launch_ms":millis(launched-start), "app_ready_ms":millis(ready-start),
        "first_http_ms":millis(first-start), "wake_ready_ms":millis(ready-wake),
        "wake_http_ms":millis(first-wake),"stop_ms":millis(end-stop)});
    if let Some(window) = network_window {
        sample["lease_to_ready_ms"] = millis(window).into();
    }
    sample
}

#[tokio::test]
#[ignore = "disposable installed services only, including deliberate supervisor restart"]
async fn installed_sdk() {
    let dir = env::var("TAKO_MEASURE_DIR").unwrap();
    let dir = Path::new(&dir);
    let engine = env::var("TAKO_MEASURE_ENGINE").unwrap();
    assert!(matches!(engine.as_str(), "crun" | "tako-run"));
    let offset = env::var("TAKO_MEASURE_OFFSET")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let count = env::var("TAKO_MEASURE_COUNT")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!(count > 0 && count <= 1000);
    let image = fs::read_to_string(dir.join("sdk-config-id")).unwrap();
    let image = client::import_archive(&dir.join("sdk-tako.tar"), image.trim())
        .await
        .unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.join("service.jsonl"))
        .unwrap();
    for i in 0..4 {
        sample(&image, &engine, i == 0).await;
    }
    for i in offset..offset + count {
        let mut row = sample(&image, &engine, false).await;
        row["sample"] = i.into();
        writeln!(file, "{row}").unwrap();
    }
}

struct Canary {
    id: String,
    port: u16,
    token: String,
    pid: u64,
    ticks: u64,
}

impl Canary {
    async fn launch(image: &str, name: &str, engine: &str) -> Self {
        let Fixture { token, service } = fixture(image, name);
        let id = client::create(service).await.unwrap();
        let bundle = run_dir().join("tasks").join(&id);
        assert_eq!(bundle.join("run.json").exists(), engine == "tako-run");
        assert_eq!(bundle.join("config.json").exists(), engine == "crun");
        client::start(&id).await.unwrap();
        let info = client::inspect(&id).await.unwrap();
        let port = u16::try_from(info["ports"][0]["host"].as_u64().unwrap()).unwrap();
        let pid = info["pid"].as_u64().unwrap();
        let item = Self {
            id,
            port,
            token,
            pid,
            ticks: start_ticks(pid),
        };
        item.verify().await;
        item
    }

    fn attachment(&self) -> Value {
        let request = run_dir()
            .join("networks")
            .join(&self.id)
            .join("request.json");
        let plan: Value = serde_json::from_reader(File::open(request).unwrap()).unwrap();
        let link = &plan["networks"]["tako-app-bench"];
        assert!(link["static_mac"].is_string());
        link.clone()
    }

    async fn verify(&self) {
        let info = client::inspect(&self.id).await.unwrap();
        assert_eq!(info["pid"], self.pid);
        assert_eq!(info["ports"][0]["host"], self.port);
        assert_eq!(start_ticks(self.pid), self.ticks);
        healthy(self.port, &self.token);
        assert!(
            request(self.port, Some("wrong"))
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .contains(" 401 ")
        );
    }

    async fn retire(self) {
        client::stop(&self.id, 5).await.unwrap();
        client::remove(&self.id).await.unwrap();
        for store in ["tasks", "networks"] {
            assert!(!run_dir().join(store).join(&self.id).exists());
        }
    }
}

fn systemctl(args: &[&str]) -> String {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "systemctl {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn select(engine: &str) {
    let path = run_dir()
        .parent()
        .unwrap()
        .join("systemd/user/tako-runtime.service.d/zz-tako-run-test.conf");
    // Only change the temporary override owned by installed.sh.
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    writeln!(file, "[Service]\nEnvironment=TAKO_OCI_RUNTIME={engine}").unwrap();
    drop(file);
    systemctl(&["daemon-reload"]);
    systemctl(&["restart", "tako-runtime.service"]);
    assert_eq!(client::runtime_backend().await.unwrap(), engine);
}

// Run exactly the same kernel-facing assertions on both backends.
async fn proc_policy(dir: &Path, engine: &str) {
    let digest = fs::read_to_string(dir.join("proc-config-id")).unwrap();
    let image = client::import_archive(&dir.join("proc-tako.tar"), digest.trim())
        .await
        .unwrap();
    let mut service = Service::new(&image, Some("bench-proc"));
    service.read_only = true;
    service.cap_drop.push("ALL".into());
    service.program.command.push("proc-policy".into());
    let id = client::create(service).await.unwrap();
    let bundle = run_dir().join("tasks").join(&id);
    assert_eq!(bundle.join("run.json").exists(), engine == "tako-run");
    assert_eq!(bundle.join("config.json").exists(), engine == "crun");
    client::start(&id).await.unwrap();
    let code = tokio::time::timeout(Duration::from_secs(10), client::wait(&id))
        .await
        .unwrap()
        .unwrap();
    client::remove(&id).await.unwrap();
    assert_eq!(code, 0, "{engine} procfs policy");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "disposable installed services only, intentionally kills the runtime supervisor"]
async fn installed_recovery() {
    assert_eq!(env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    let dir = env::var("TAKO_MEASURE_DIR").unwrap();
    let dir = Path::new(&dir);
    let image = fs::read_to_string(dir.join("sdk-config-id")).unwrap();
    let image = client::import_archive(&dir.join("sdk-tako.tar"), image.trim())
        .await
        .unwrap();
    select("tako-run").await;
    proc_policy(dir, "tako-run").await;
    let native = Canary::launch(&image, "bench-native", "tako-run").await;
    select("crun").await;
    native.verify().await;
    proc_policy(dir, "crun").await;
    let original = Canary::launch(&image, "bench-original", "crun").await;
    let supervisor = || systemctl(&["show", "tako-runtime.service", "-p", "MainPID", "--value"]);
    let previous = supervisor();
    assert_ne!(previous, "0");
    systemctl(&[
        "kill",
        "--kill-whom=main",
        "--signal=KILL",
        "tako-runtime.service",
    ]);
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let current = supervisor();
            if current != "0" && current != previous && client::check_runtime().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    for item in [&native, &original] {
        item.verify().await;
    }
    select("tako-run").await;
    // Keep one task live so the bridge and its neighbor cache survive.
    // Replace the other one across engines, then repeatedly reuse its IP.
    let slot = original.attachment();
    assert_ne!(slot["static_mac"], native.attachment()["static_mac"]);
    original.verify().await;
    original.retire().await;
    for _ in 0..8 {
        let replacement = Canary::launch(&image, "bench-original", "tako-run").await;
        assert_eq!(replacement.attachment(), slot);
        native.verify().await;
        replacement.retire().await;
    }
    native.retire().await;
    let anchor = systemctl(&[
        "show",
        "tako-runtime-anchor.service",
        "-p",
        "ControlGroup",
        "--value",
    ]);
    assert!(anchor.ends_with("/tako-runtime-anchor.service"));
    let parent = format!("/sys/fs/cgroup{anchor}");
    for count in [10, 100] {
        let mut launches = tokio::task::JoinSet::new();
        let started = Instant::now();
        for index in 0..count {
            let image = image.clone();
            launches.spawn(async move {
                Canary::launch(&image, &format!("bench-{index}"), "tako-run").await
            });
        }
        let mut tasks = Vec::with_capacity(count);
        let mut pids = std::collections::HashSet::new();
        while let Some(result) = launches.join_next().await {
            let task = result.unwrap();
            assert!(pids.insert(task.pid));
            tasks.push(task);
        }
        eprintln!(
            "{count} isolated SDK tasks ready in {:?}",
            started.elapsed()
        );
        for item in tasks {
            item.retire().await;
        }
        assert!(
            client::list(&["sh.tako.kind=http".into()])
                .await
                .unwrap()
                .is_empty()
        );
        for entry in fs::read_dir(&parent).unwrap() {
            let entry = entry.unwrap();
            assert!(!entry.file_type().unwrap().is_dir() || entry.file_name() == "driver");
        }
    }
}
