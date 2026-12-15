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
use tako_oci::{client, run_dir};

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

async fn sample(image: &str, engine: &str, adopt: bool) -> Value {
    let mut entropy = [0; 32];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut entropy)
        .unwrap();
    let token = hex::encode(entropy);
    let args = [
        "--name=bench-sdk",
        "--label=sh.tako.managed=true",
        "--label=sh.tako.kind=http",
        "--network=tako-app-bench",
        "--publish=127.0.0.1::3000/tcp",
        "--memory=128m",
        "--cpus=1",
        "--pids-limit=64",
        "--read-only",
        "--cap-drop=ALL",
        "--secret=probe,type=mount,target=/run/tako-bootstrap.json,mode=0400",
        "--",
        image,
    ]
    .map(str::to_owned);
    let env = [
        ("HOST", "0.0.0.0".to_string()),
        ("PORT", "3000".into()),
        ("GOMAXPROCS", "1".into()),
        ("TAKO_APP_NAME", "bench".into()),
        (
            "TAKO_BOOTSTRAP_DATA",
            "file:/run/tako-bootstrap.json".into(),
        ),
        (
            "__TAKO_OCI_SECRET_probe",
            json!({"token":token}).to_string(),
        ),
    ]
    .map(|(k, v)| (k.to_owned(), v));
    let wake = Instant::now();
    let id = client::create(&args, &env, false).await.unwrap();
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
