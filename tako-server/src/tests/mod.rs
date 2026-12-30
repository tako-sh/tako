use super::boot::{install_rustls_crypto_provider, read_server_config};
use super::release::{
    should_use_self_signed_route_cert, validate_app_name, validate_deploy_routes,
};
use super::{Args, ServerRuntimeConfig, ServerState};
use crate::instances::ProjectConfig;
use crate::runtime_events::{handle_idle_event, handle_instance_event};
use crate::socket::{Command, InstanceState, ProjectState, Response};
use crate::tls::{CertManager, CertManagerConfig, ChallengeTokens};
use clap::Parser;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tako_core::UpgradeMode;
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt as _;

fn empty_challenge_tokens() -> ChallengeTokens {
    Arc::new(parking_lot::RwLock::new(HashMap::new()))
}

fn retain_test_release(release: &Path) {
    let root = release
        .parent()
        .unwrap()
        .with_file_name("archives")
        .join(release.file_name().unwrap());
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("image-release"), b"oci").unwrap();
    std::fs::copy(release.join("app.json"), root.join("app.json")).unwrap();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn write_release_manifest(
    release_dir: &Path,
    runtime: &str,
    main: &str,
    start: &[&str],
    install: Option<&str>,
    idle_timeout: u32,
) {
    write_release_manifest_with_app_dir(
        release_dir,
        runtime,
        main,
        start,
        install,
        idle_timeout,
        "",
    );
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn write_release_manifest_with_app_dir(
    release_dir: &Path,
    _runtime: &str,
    main: &str,
    start: &[&str],
    _install: Option<&str>,
    idle_timeout: u32,
    app_dir: &str,
) {
    let app = release_dir.join(app_dir);
    std::fs::create_dir_all(&app).unwrap();
    let mut args = Vec::new();
    let program = if let Some((program, configured_args)) = start.split_first() {
        args.extend(configured_args.iter().map(|arg| {
            if *arg == "{main}" {
                app.join(main).to_string_lossy().to_string()
            } else {
                arg.to_string()
            }
        }));
        program
    } else {
        "/bin/false"
    };
    args.insert(0, program.to_string());
    std::fs::write(
        release_dir.join("test-command.json"),
        serde_json::to_vec(&args).unwrap(),
    )
    .unwrap();
    let mut manifest = serde_json::json!({
        "protocol_version": tako_core::PROTOCOL_VERSION,
        "release_kind": "container",
        "container_image_id": format!("sha256:{}", "f".repeat(64)),
        "container_options": {"sdk": true},
        "idle_timeout": idle_timeout,
        "app_dir": app_dir,
    });
    let worker = app.join("fixture-worker");
    if worker.is_file() {
        manifest["workers"]["default"] = serde_json::json!({
            "command": ["./fixture-worker", "600"],
            "workers": 0, "concurrency": 10,
        });
    }
    std::fs::write(release_dir.join("app.json"), manifest.to_string()).unwrap();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn write_js_workflow_scaffold(release_dir: &Path) {
    write_js_workflow_scaffold_at(release_dir, "");
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn write_js_workflow_scaffold_at(release_dir: &Path, app_dir: &str) {
    let app_path = release_dir.join(app_dir);
    std::fs::create_dir_all(&app_path).unwrap();
    std::fs::copy("/bin/sleep", app_path.join("fixture-worker")).unwrap();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn mutate_release_manifest(release_dir: &Path, mutate: impl FnOnce(&mut Value)) {
    let manifest = release_dir.join("app.json");
    let mut value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    mutate(&mut value);
    std::fs::write(manifest, value.to_string()).unwrap();
}

fn socket_ready(path: &Path) -> bool {
    (0..50).any(|_| {
        let exists = path.exists();
        let is_symlink = std::fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if exists || is_symlink {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
        false
    })
}

#[test]
fn default_server_log_filter_includes_control_audit() {
    use tracing_subscriber::Layer as _;
    let output = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .event_format(super::ServerJsonLogFormat::new("test", 1))
            .with_writer(SharedLogWriter(output.clone()))
            .with_filter(tracing_subscriber::EnvFilter::new(
                super::DEFAULT_SERVER_LOG_FILTER,
            )),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!("ordinary diagnostics");
        tracing::info!(target: "tako::audit", audit = "broker", raft_index = 7, "Reconciled broker placement");
    });
    let entry: Value = serde_json::from_slice(&output.lock().unwrap()).unwrap();
    assert_eq!(entry["fields"]["audit"], "broker");
    assert_eq!(entry["fields"]["raft_index"], 7);
}

#[derive(Clone)]
struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogWriter {
    type Writer = SharedLogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogBuffer(self.0.clone())
    }
}

impl std::io::Write for SharedLogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn server_json_log_format_includes_release_identity_fields() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .event_format(super::ServerJsonLogFormat::new("0.0.0-test123", 4242))
            .with_writer(SharedLogWriter(output.clone())),
    );

    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(answer = 42, ready = true, "hello");
    });

    let bytes = output.lock().unwrap().clone();
    let line = String::from_utf8(bytes).unwrap();
    let value: Value = serde_json::from_str(line.trim()).unwrap();

    assert_eq!(value["level"], "WARN");
    assert_eq!(value["server_version"], "0.0.0-test123");
    assert_eq!(value["pid"], 4242);
    assert_eq!(value["fields"]["message"], "hello");
    assert_eq!(value["fields"]["answer"], 42);
    assert_eq!(value["fields"]["ready"], true);
    assert!(value.get("server_name").is_none());
}

fn write_test_release_images(archive_path: &Path) {
    std::fs::create_dir_all(archive_path).unwrap();
    std::fs::write(
        archive_path.join("app.json"),
        serde_json::json!({
            "protocol_version": tako_core::PROTOCOL_VERSION,
            "release_kind": "container",
            "container_image": "docker.io/library/alpine:latest",
            "idle_timeout": 300,
        })
        .to_string(),
    )
    .unwrap();
}

// Install flow tests are covered by e2e tests (e2e/fixtures/javascript/*).

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const HTTP_FIXTURE_SOURCE: &str = r##"
use std::env;
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::io::FromRawFd;
use std::path::Path;
use std::thread;
use std::time::Duration;

fn json_string(input: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = input.find(&needle)? + needle.len();
    let rest = input[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(character) = chars.next() {
        match character {
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--exit-1") {
        std::process::exit(1);
    }
    let bootstrap = env::var("TAKO_BOOTSTRAP_DATA").unwrap_or_default();
    let token = json_string(&bootstrap, "token").unwrap_or_default();
    let mut body = if let Some(position) = args.iter().position(|arg| arg == "--body") {
        args.get(position + 1)
            .map(|value| value.as_bytes().to_vec())
            .unwrap_or_default()
    } else if Path::new("public/build.txt").is_file() {
        std::fs::read("public/build.txt").unwrap_or_default()
    } else {
        b"native".to_vec()
    };
    if args.iter().any(|arg| arg == "--report-secret-generation") {
        match env::var("SECRET").as_deref() {
            Ok("v1") => body.extend_from_slice(b":original"),
            Ok("v2") => body.extend_from_slice(b":rotated"),
            _ => panic!("unexpected secret generation"),
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    if Path::new("gate").exists() {
        let data = env::var("TAKO_DATA_DIR").unwrap_or_default();
        let gate = Path::new(&data).join("allow-ready");
        while !gate.exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    let port = listener.local_addr().unwrap().port();
    let mut ready = unsafe { File::from_raw_fd(4) };
    writeln!(ready, "{port}").unwrap();
    ready.flush().unwrap();
    drop(ready);
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nX-Tako-Internal-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();
    }
}
"##;

// Compile a tiny standalone HTTP fixture on demand. Keeping it in Rust means
// Linux tests do not depend on an external script runtime.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn test_http_fixture() -> &'static str {
    static FIXTURE: OnceLock<String> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let directory = std::env::temp_dir()
                .join(format!("tako-server-http-fixture-{}", std::process::id()));
            std::fs::create_dir_all(&directory).unwrap();
            let source = directory.join("fixture.rs");
            let binary = directory.join("fixture");
            std::fs::write(&source, HTTP_FIXTURE_SOURCE).unwrap();
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let output = StdCommand::new(rustc)
                .args(["--edition=2021", "-O", "-o"])
                .arg(&binary)
                .arg(&source)
                .output()
                .expect("compile HTTP fixture");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let _ = std::fs::remove_file(&source);
            binary.to_string_lossy().into_owned()
        })
        .as_str()
}

fn pick_free_port() -> Option<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|l| l.local_addr().ok().map(|a| a.port()))
}

mod archive_boot;
mod compose_scaling;
mod compose_sdk;
mod databases;
mod delete_upgrade;
mod deploy;
mod kv;
mod lifecycle;
mod release_command;
mod scale_limits;
mod secrets_restore;
mod workflows;
