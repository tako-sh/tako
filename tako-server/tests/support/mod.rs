use std::fs;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.to_path_buf())
}

fn apply_coverage_env(cmd: &mut Command) {
    let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") else {
        return;
    };
    let profile = PathBuf::from(profile);
    if profile.is_absolute() {
        return;
    }
    let absolute = workspace_root().join(profile);
    if let Some(parent) = absolute.parent() {
        let _ = fs::create_dir_all(parent);
    }
    cmd.env("LLVM_PROFILE_FILE", absolute);
}

pub fn bun_ok() -> bool {
    if !roka_oci::run_dir().join("control.sock").exists() {
        return false;
    }
    Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn wait_for<F>(timeout: Duration, mut f: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

pub fn can_bind_local_ports() -> bool {
    TcpListener::bind("127.0.0.1:0").is_ok()
}

fn pick_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_server_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct ProcessTestLock {
    file: std::fs::File,
}

impl ProcessTestLock {
    fn acquire() -> Self {
        let path = std::env::temp_dir().join("tako-server-tests.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .expect("open test lock file");
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            panic!("failed to acquire global test lock: {err}");
        }
        Self { file }
    }
}

impl Drop for ProcessTestLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[allow(dead_code)]
pub struct TestServer {
    child: Option<Child>,
    proxy: proxy::Proxy,
    _process_lock: ProcessTestLock,
    _lock: MutexGuard<'static, ()>,
    pub socket_path: PathBuf,
    pub http_port: u16,
    pub tls_port: u16,
    data_dir: TempDir,
}

#[allow(dead_code)]
fn test_http_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create test http runtime")
    })
}

#[allow(dead_code)]
impl TestServer {
    pub fn start() -> Self {
        let process_lock = ProcessTestLock::acquire();
        let lock = test_server_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data_dir = TempDir::new().unwrap();
        let socket_path = data_dir.path().join("tako.sock");
        let http_port = pick_port();
        let tls_port = pick_port();

        let mut cmd = if let Some(wrapper) = std::env::var_os("TAKO_TEST_SERVER_WRAPPER") {
            let mut cmd = Command::new(wrapper);
            cmd.arg(env!("CARGO_BIN_EXE_tako-agent"));
            cmd
        } else {
            Command::new(env!("CARGO_BIN_EXE_tako-agent"))
        };
        cmd.args([
            "--socket",
            socket_path.to_string_lossy().as_ref(),
            "--data-dir",
            data_dir.path().to_string_lossy().as_ref(),
            "--http-port",
            &http_port.to_string(),
            "--https-port",
            &tls_port.to_string(),
            "--no-acme",
        ])
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
        apply_coverage_env(&mut cmd);
        let mut child = cmd.spawn().expect("failed to start tako-server");

        let proxy = proxy::Proxy::start(data_dir.path(), http_port, tls_port);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut startup_error: Option<String> = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                startup_error = Some(format!("tako-server exited early: {}", status));
                break;
            }

            if socket_path.exists()
                && UnixStream::connect(&socket_path).is_ok()
                && std::net::TcpStream::connect(("127.0.0.1", http_port)).is_ok()
            {
                return Self {
                    child: Some(child),
                    proxy,
                    _process_lock: process_lock,
                    _lock: lock,
                    socket_path,
                    http_port,
                    tls_port,
                    data_dir,
                };
            }

            thread::sleep(Duration::from_millis(100));
        }

        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "{}",
            startup_error
                .unwrap_or_else(|| "tako-server socket never became available".to_string())
        );
    }

    pub fn send_command(&self, cmd: &serde_json::Value) -> serde_json::Value {
        // The installed-host wrapper runs the service as `tako`. Fixtures are
        // created by the root test runner, so reproduce the ownership of a real
        // SSH upload before asking the service to provision a new release.
        if std::env::var_os("TAKO_TEST_SERVER_WRAPPER").is_some()
            && cmd["command"] == "deploy"
            && let Some(path) = cmd["path"].as_str()
        {
            use std::os::unix::fs::MetadataExt;
            let path = Path::new(path).canonicalize().unwrap();
            let data_root = self.data_dir.path().canonicalize().unwrap();
            assert!(path.starts_with(&data_root));
            let owner = fs::metadata(self.data_dir.path()).unwrap();
            let identity = format!("{}:{}", owner.uid(), owner.gid());
            assert!(
                Command::new("chown")
                    .args(["-R", &identity])
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            for parent in path
                .ancestors()
                .skip(1)
                .take_while(|parent| *parent != data_root)
            {
                if fs::metadata(parent).unwrap().uid() == 0 {
                    assert!(
                        Command::new("chown")
                            .arg(&identity)
                            .arg(parent)
                            .status()
                            .unwrap()
                            .success()
                    );
                }
            }
        }
        let mut stream = UnixStream::connect(&self.socket_path).expect("connect unix socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        writeln!(stream, "{}", cmd).expect("write command");

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read response");
        serde_json::from_str(&line).unwrap()
    }

    pub fn http_get(&self, host: &str, path: &str) -> String {
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", self.http_port)).expect("connect http");
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();

        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            path, host
        );
        stream.write_all(request.as_bytes()).unwrap();

        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut buf).unwrap();
        String::from_utf8_lossy(&buf).to_string()
    }

    pub fn https_get(&self, host: &str, path: &str) -> String {
        let url = format!("https://{}:{}{}", host, self.tls_port, path);
        let resolve = SocketAddr::from(([127, 0, 0, 1], self.tls_port));

        test_http_runtime().block_on(async move {
            let client = match reqwest::Client::builder()
                .no_proxy()
                // CodeQL[rust/disabled-certificate-check]: test-only client resolves the fixture certificate host to loopback.
                .danger_accept_invalid_certs(true)
                .resolve(host, resolve)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(10))
                .build()
            {
                Ok(c) => c,
                Err(e) => return format!("https client error: {e}"),
            };

            let response = match client.get(url).send().await {
                Ok(r) => r,
                Err(e) => return format!("https request error: {e}"),
            };

            match response.text().await {
                Ok(text) => text,
                Err(e) => format!("https response body error: {e}"),
            }
        })
    }

    pub fn https_status(&self, host: &str, path: &str) -> Result<u16, String> {
        let url = format!("https://{}:{}{}", host, self.tls_port, path);
        let resolve = SocketAddr::from(([127, 0, 0, 1], self.tls_port));

        test_http_runtime().block_on(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                // CodeQL[rust/disabled-certificate-check]: test-only client resolves the fixture certificate host to loopback.
                .danger_accept_invalid_certs(true)
                .resolve(host, resolve)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| format!("https client error: {e}"))?;

            let response = client
                .get(url)
                .send()
                .await
                .map_err(|e| format!("https request error: {e}"))?;

            Ok(response.status().as_u16())
        })
    }

    pub fn data_dir(&self) -> &Path {
        self.data_dir.path()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn bun_app_source(body: &str) -> String {
    format!(
        r#"import {{ closeSync, fstatSync, readFileSync, writeSync }} from "node:fs";

const port = Number(process.env.PORT ?? "3000");
const host = process.env.HOST ?? "127.0.0.1";
const bootstrap = JSON.parse(process.env.TAKO_BOOTSTRAP_DATA);
const internalToken = bootstrap.token;
const internalAppName = (process.env.TAKO_APP_NAME ?? "app").split("/")[0] || "app";
const internalHost = `${{internalAppName}}.tako`;
if (!internalToken) {{
  throw new Error("bootstrap envelope did not provide a token");
}}


const server = Bun.serve({{
  hostname: host,
  port,
  fetch(req) {{
    const url = new URL(req.url);
    const requestHost = (req.headers.get("host") ?? url.host).split(":")[0]?.toLowerCase();
    if (requestHost === internalHost && url.pathname === "/status") {{
      if (req.headers.get("x-tako-internal-token") !== internalToken) {{
        return new Response(JSON.stringify({{ error: "forbidden" }}), {{
          status: 403,
          headers: {{ "content-type": "application/json" }},
        }});
      }}
      return new Response(JSON.stringify({{ status: "healthy" }}), {{
        headers: {{
          "content-type": "application/json",
          "X-Tako-Internal-Token": internalToken,
        }},
      }});
    }}
    if (url.pathname === "/") {{
      return new Response({body:?}, {{ headers: {{ "content-type": "text/plain" }} }});
    }}
    return new Response("not found", {{ status: 404 }});
  }},
}});

"#
    )
}

#[allow(dead_code)]
pub fn package_bun_fixture(app_dir: &Path, main: &str, idle_timeout: u32) {
    // Exercise the same verified image format as the deploy client. Use a
    // separate context so mutable files never enter the application image.
    let context = tempfile::tempdir().unwrap();
    fs::copy(app_dir.join(main), context.path().join("index.ts")).unwrap();
    fs::write(context.path().join("Dockerfile"),
        "FROM docker.io/oven/bun:1-alpine\nCOPY index.ts /index.ts\nENTRYPOINT [\"bun\",\"/index.ts\"]\n").unwrap();
    let result = Command::new("docker")
        .args(["build", "--quiet", "--iidfile", "id", "."])
        .current_dir(context.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = fs::read_to_string(context.path().join("id")).unwrap();
    let raw = context.path().join("image.tar");
    assert!(
        Command::new("docker")
            .args(["save", "--output"])
            .arg(&raw)
            .arg(image.trim())
            .status()
            .unwrap()
            .success()
    );
    let archive = app_dir
        .parent()
        .unwrap()
        .with_file_name("archives")
        .join(app_dir.file_name().unwrap());
    let platform = if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    };
    let id = tako_compose::image_bundle::stage_archive(&raw, platform, context.path()).unwrap();
    fs::create_dir_all(&archive).unwrap();
    // Seed the runtime as a completed deploy would, without a network control plane.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let bucket: tako_compose::image_bundle::retained::Store =
                            std::sync::Arc::new(object_store::memory::InMemory::new());
                        tako_compose::image_bundle::retained::publish(
                            context.path(),
                            &archive,
                            &bucket,
                            "local",
                        )
                        .await
                        .unwrap();
                        roka_oci::client::import_archive(&raw, &id).await.unwrap();
                    });
            })
            .join()
            .unwrap();
    });
    let body = serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION,
        "release_kind": "container",
        "container_image_id": id,
        "container_options": {"sdk":true},
        "idle_timeout": idle_timeout,
    })
    .to_string();
    fs::write(archive.join("app.json"), &body).unwrap();
    fs::write(archive.join("image-release"), b"oci").unwrap();
    fs::write(app_dir.join("app.json"), body).unwrap();
}

pub fn write_bun_app(app_dir: &Path, body: &str) {
    fs::create_dir_all(app_dir).unwrap();
    fs::write(app_dir.join("index.ts"), bun_app_source(body)).unwrap();
    package_bun_fixture(app_dir, "index.ts", 300);
}

#[allow(dead_code)]
pub fn write_second_instance_flapping_bun_app(app_dir: &Path, body: &str, marker_name: &str) {
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("src/index.ts"),
        format!(
            r#"import {{ closeSync, existsSync, fstatSync, readFileSync, writeFileSync, writeSync }} from "node:fs";
import {{ join }} from "node:path";

const port = Number(process.env.PORT ?? "3000");
const host = process.env.HOST ?? "127.0.0.1";
const bootstrap = JSON.parse(process.env.TAKO_BOOTSTRAP_DATA);
const internalToken = bootstrap.token;
const internalAppName = (process.env.TAKO_APP_NAME ?? "app").split("/")[0] || "app";
const internalHost = `${{internalAppName}}.tako`;
const markerPath = join(process.env.TAKO_DATA_DIR ?? ".", {marker_name:?});
const shouldFlap = existsSync(markerPath);
if (!shouldFlap) writeFileSync(markerPath, "started");
const startedAt = Date.now();


const server = Bun.serve({{
  hostname: host,
  port,
  fetch(req) {{
    const url = new URL(req.url);
    const requestHost = (req.headers.get("host") ?? url.host).split(":")[0]?.toLowerCase();
    if (requestHost === internalHost && url.pathname === "/status") {{
      if (req.headers.get("x-tako-internal-token") !== internalToken) {{
        return new Response(JSON.stringify({{ error: "forbidden" }}), {{
          status: 403,
          headers: {{ "content-type": "application/json" }},
        }});
      }}
      if (shouldFlap && Date.now() - startedAt > 250) {{
        return new Response(JSON.stringify({{ status: "unhealthy" }}), {{
          status: 500,
          headers: {{
            "content-type": "application/json",
            "X-Tako-Internal-Token": internalToken,
          }},
        }});
      }}
      return new Response(JSON.stringify({{ status: "healthy" }}), {{
        headers: {{
          "content-type": "application/json",
          "X-Tako-Internal-Token": internalToken,
        }},
      }});
    }}
    if (url.pathname === "/") {{
      return new Response({body:?}, {{ headers: {{ "content-type": "text/plain" }} }});
    }}
    return new Response("not found", {{ status: 404 }});
  }},
}});

"#,
        ),
    )
    .unwrap();
    package_bun_fixture(app_dir, "src/index.ts", 300);
}

mod proxy;
