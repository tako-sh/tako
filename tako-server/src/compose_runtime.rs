use crate::app_command::{ReleaseManifest, safe_subdir};
use crate::release::TAKO_APP_DATA_DIR_ENV;
#[cfg(test)]
use serde_json::json;
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
pub(crate) use tako_compose::ComposeRuntime;

use std::collections::BTreeMap as Slots;
use std::sync::OnceLock;
use tako_network::node_config::protected::Directory;

struct Network {
    id: String,
    path: std::path::PathBuf,
    scopes: parking_lot::Mutex<Slots<String, u8>>,
}
static NATIVE_NETWORK: OnceLock<Network> = OnceLock::new();
const SLOTS: &str = "environment-slots.json";

pub(crate) fn read_slots(files: &Directory) -> Result<Slots<String, u8>, String> {
    if !files.exists(SLOTS).map_err(|e| e.to_string())? {
        return Ok(Default::default());
    }
    let slots: Slots<String, u8> =
        serde_json::from_slice(&files.read(SLOTS, 64 * 1024).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let mut used = std::collections::BTreeSet::new();
    for (env, slot) in &slots {
        if format!("app/{env}")
            .parse::<tako_network::AppEnv>()
            .is_err()
            || !(1..=254).contains(slot)
            || (*slot == 1) != (env == "production")
            || !used.insert(*slot)
        {
            return Err("invalid environment subnet assignment".into());
        }
    }
    Ok(slots)
}

pub(crate) fn configure_native_network(
    config: &tako_network::NodeConfig,
    data: &Path,
) -> Result<(), String> {
    let path = config.network_dir(data);
    let files = Directory::open(&path, true).map_err(|e| e.to_string())?;
    let scopes = read_slots(&files)?.into();
    NATIVE_NETWORK
        .set(Network {
            id: config.network.id.to_string(),
            path,
            scopes,
        })
        .map_err(|_| "native network already configured".to_string())
}

fn allocate(slots: &Slots<String, u8>, env: &str) -> Result<u8, String> {
    if env == "production" {
        return Ok(1);
    }
    (2..=254)
        .find(|n| !slots.values().any(|v| v == n))
        .ok_or("environment subnets exhausted".into())
}

/// Stable, host-local bridge numbers. A replacement server can overlap with the
/// previous process, so reread the authoritative map under the file lock.
pub(crate) fn native_network(app: &str) -> Result<Option<tako_compose::NativeNetwork>, String> {
    let Some(network) = NATIVE_NETWORK.get() else {
        return Ok(None);
    };
    let scope: tako_network::AppEnv = app.parse().map_err(|_| "invalid deployment identity")?;
    let env = scope.as_str().split_once('/').unwrap().1;
    let mut scopes = network.scopes.lock();
    let slot = if let Some(&slot) = scopes.get(env) {
        slot
    } else {
        let files = Directory::open(&network.path, true).map_err(|e| e.to_string())?;
        let _guard = files
            .lock("environment-slots.lock")
            .map_err(|e| e.to_string())?;
        let mut slots = read_slots(&files)?;
        let slot = match slots.get(env) {
            Some(slot) => *slot,
            None => {
                let slot = allocate(&slots, env)?;
                slots.insert(env.into(), slot);
                files
                    .write(
                        SLOTS,
                        &serde_json::to_vec(&slots).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
                slot
            }
        };
        *scopes = slots;
        slot
    };
    tako_compose::NativeNetwork::for_slot(&network.id, slot).map(Some)
}

#[cfg(target_os = "linux")]
pub(crate) fn active_networks() -> Vec<tako_compose::NativeNetwork> {
    let Some(network) = NATIVE_NETWORK.get() else {
        return Vec::new();
    };
    network
        .scopes
        .lock()
        .values()
        .map(|slot| {
            tako_compose::NativeNetwork::for_slot(&network.id, *slot)
                .expect("validated runtime scope")
        })
        .collect()
}

#[test]
fn reserves_production_when_staging_deploys_first() {
    let mut slots = Slots::new();
    let staging = allocate(&slots, "staging").unwrap();
    assert_eq!(staging, 2);
    slots.insert("staging".into(), staging);
    assert_eq!(allocate(&slots, "production").unwrap(), 1);
    assert_eq!(allocate(&slots, "preview").unwrap(), 3);
}

#[cfg(test)]
use tako_compose::{render_override, validate_model};
#[cfg(test)]
use tako_core::compose::ComposeConfig;

/// `{data_dir}/runtime/compose`. Only Tako can traverse it, so host users
/// cannot reach the sockets below it.
pub(crate) fn socket_root(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("runtime").join("compose")
}

/// Create a group's socket directory. The root is 0700; the project
/// directory is 0711, so a container of any user reaches the socket
/// through its mount but cannot list the directory.
pub(crate) fn prepare_socket_dir(
    data_dir: &Path,
    project: &str,
) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let root = socket_root(data_dir);
    let directory = root.join(project);
    std::fs::create_dir_all(&directory)
        .map_err(|e| format!("create Compose socket directory: {e}"))?;
    for (path, mode) in [(&root, 0o700), (&directory, 0o711)] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("protect Compose socket directory: {e}"))?;
    }
    Ok(directory)
}

/// The Tako runtime of a group's `sdk: true` services: group identity and
/// token, all group secrets, S3 storages and application database bindings.
pub(crate) fn sdk_runtime(
    config: &crate::instances::AppConfig,
) -> Option<tako_compose::SdkRuntime> {
    if !config.compose.as_ref()?.has_sdk_services() {
        return None;
    }
    let token = config.compose_token.clone()?;
    let socket_dir = config.sdk_socket_dir.clone()?;
    let data_dir = config
        .env_vars
        .get(crate::release::TAKO_APP_DATA_DIR_ENV)?
        .into();
    let storages: HashMap<_, _> = config
        .storages
        .iter()
        .filter(|(_, binding)| binding.provider == tako_core::StorageProvider::S3)
        .map(|(name, binding)| (name.clone(), binding.clone()))
        .collect();
    let envelope = tako_core::bootstrap::envelope_string(
        &token,
        tako_core::bootstrap::Bindings {
            secrets: &config.secrets,
            storages: &storages,
            databases: &crate::databases::container_connections(&config.databases),
            kv: &crate::databases::kv_connections(&config.databases),
        },
    );
    Some(tako_compose::SdkRuntime {
        app_name: config.deployment_id(),
        token,
        envelope,
        build: config
            .env_vars
            .get("TAKO_BUILD")
            .cloned()
            .unwrap_or_else(|| config.version.clone()),
        environment: config.environment.clone(),
        socket_dir,
        data_dir,
        health_host: crate::instances::internal_app_host(&config.name),
    })
}

fn production_runtime(
    directory: std::path::PathBuf,
    config: tako_core::compose::ComposeConfig,
    env: HashMap<String, String>,
    version: &str,
) -> Result<ComposeRuntime, String> {
    crate::release::validate_release_version(version)?;
    let data = env
        .get(TAKO_APP_DATA_DIR_ENV)
        .ok_or("Compose requires an app data directory")?;
    let app = Path::new(data)
        .parent()
        .and_then(Path::parent)
        .ok_or("Invalid app data directory")?;
    let archive = app.join("archives").join(version);
    Ok(ComposeRuntime::new(directory, config, env)?.with_retained_archive(archive))
}

pub(crate) fn for_config(config: &crate::instances::AppConfig) -> Result<ComposeRuntime, String> {
    let mut env = config.env_vars.clone();
    env.extend(config.secrets.clone());
    if let Some(data) = config
        .env_vars
        .get(crate::release::TAKO_SHARED_DATA_DIR_ENV)
    {
        env.insert(
            crate::release::TAKO_SHARED_DATA_DIR_ENV.into(),
            data.clone(),
        );
    }
    env.insert("ENV".into(), config.environment.clone());
    if let Some(data) = config.env_vars.get(crate::release::TAKO_APP_DATA_DIR_ENV) {
        env.insert(crate::release::TAKO_APP_DATA_DIR_ENV.into(), data.clone());
    }
    let network = native_network(&config.deployment_id())?;
    production_runtime(
        config.path.clone(),
        config
            .compose
            .clone()
            .ok_or("App is not a Compose project")?,
        env,
        &config.version,
    )
    .map(|runtime| {
        let mut runtime = runtime
            .with_replicas(config.compose_replicas.clone())
            .with_stopped(config.stopped, config.compose_stopped.clone());
        if let Some(sdk) = sdk_runtime(config) {
            runtime = runtime.with_sdk(sdk);
        }
        match network {
            Some(network) => runtime.with_native_network(network),
            None => runtime,
        }
    })
}

pub(crate) async fn prepare(
    release: &Path,
    manifest: &ReleaseManifest,
    env: &HashMap<String, String>,
) -> Result<(), String> {
    let config = manifest
        .compose
        .clone()
        .ok_or("Compose release is missing compose settings")?;
    let directory = safe_subdir(release, &manifest.app_dir)?;
    let mut env = env.clone();
    env.insert("ENV".into(), manifest.environment.clone());
    let version = release
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Invalid release directory")?;
    production_runtime(directory, config, env, version)?
        .prepare(release)
        .await
}

#[cfg(test)]
pub(crate) mod runtime_fixture {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The subprocess receives a private XDG_RUNTIME_DIR. Exercise the same
    /// framed IPC, peer checks, and deadlines used for actual task discovery.
    pub async fn delayed_inventory(delay: Duration) {
        let dir = tako_oci::run_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let listener = tokio::net::UnixListener::bind(dir.join("control.sock")).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let size = stream.read_u32().await.unwrap();
                    let mut bytes = vec![0; size as usize];
                    stream.read_exact(&mut bytes).await.unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert!(request["List"].is_array(), "unexpected request {request}");
                    tokio::time::sleep(delay).await;
                    let reply = br#"{"Ok":[]}"#;
                    if stream.write_u32(reply.len() as u32).await.is_ok() {
                        let _ = stream.write_all(reply).await;
                    }
                });
            }
        });
    }

    pub async fn exec(id: &str, args: &[&str]) -> (bool, String) {
        let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let output = tako_oci::client::exec(id, &args, Vec::new()).await.unwrap();
        (
            output["exit_code"] == 0,
            output["stdout"].as_str().unwrap().to_owned(),
        )
    }

    pub struct Cleanup(pub String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let project = self.0.clone();
            // Also clean up on assertion failure. Drop may run inside the
            // current-thread test executor, so drive IPC on a separate thread.
            let result = std::thread::spawn(move || -> Result<(), String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime.block_on(tako_compose::cleanup_pending_project(&project))?;
                for volume in ["state", "data", "worker-data"] {
                    let path = tako_oci::volume_root().join(format!("{project}_{volume}"));
                    if let Err(e) = std::fs::remove_dir_all(&path)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(format!("{}: {e}", path.display()));
                    }
                }
                Ok(())
            })
            .join()
            .unwrap_or_else(|_| Err("cleanup thread panicked".into()));
            if let Err(e) = result {
                if std::thread::panicking() {
                    eprintln!("Compose fixture cleanup failed: {e}");
                } else {
                    panic!("Compose fixture cleanup failed: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::runtime_fixture::{Cleanup, exec};
    use super::*;

    #[test]
    fn override_replaces_public_ports_and_pins_each_service() {
        let images = BTreeMap::from([
            ("web".into(), "local:web-v1".into()),
            ("db".into(), "local:db-v1".into()),
        ]);
        let output = render_override(&images, &BTreeMap::from([("web".into(), (45001, 8080))]));
        assert!(output.contains("ports: !override [\"127.0.0.1:45001:8080\"]"));
        assert!(output.contains("scale: 1\n    deploy:\n      replicas: 1"));
        assert!(output.contains("image: \"local:db-v1\"\n    ports: !override []"));
    }

    #[test]
    fn reject_release_bind_mounts_and_host_networking() {
        let dir = tempfile::tempdir().unwrap();
        let mut model = json!({"services":{"web":{"image":"nginx","network_mode":"host"}}});
        assert!(
            validate_model(&model, dir.path(), "web")
                .unwrap_err()
                .contains("network_mode")
        );
        for read_only in [true, false] {
            model["services"]["web"] = json!({"image":"nginx","volumes":[{
                "type":"bind","source":dir.path(),"target":"/www","read_only":read_only
            }]});
            assert!(
                validate_model(&model, dir.path(), "web")
                    .unwrap_err()
                    .contains("named volumes")
            );
        }
        model["volumes"] = json!({"data":{}});
        model["services"]["web"]["volumes"] = json!(["data:/www"]);
        validate_model(&model, dir.path(), "web").unwrap();
    }

    #[test]
    fn project_identity_survives_release_changes_and_separates_environments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("compose.yaml"), "services: {}\n").unwrap();
        let config = ComposeConfig {
            file: "compose.yaml".into(),
            services: Default::default(),
        };
        let production = HashMap::from([(
            TAKO_APP_DATA_DIR_ENV.into(),
            "/srv/app/production/data/app".into(),
        )]);
        let staging = HashMap::from([(
            TAKO_APP_DATA_DIR_ENV.into(),
            "/srv/app/staging/data/app".into(),
        )]);
        let a = ComposeRuntime::new(dir.path().into(), config.clone(), production.clone()).unwrap();
        let b = ComposeRuntime::new(dir.path().into(), config.clone(), production).unwrap();
        let c = ComposeRuntime::new(dir.path().into(), config, staging).unwrap();
        assert_eq!(a.project, b.project);
        assert_ne!(a.project, c.project);
    }

    #[tokio::test]
    #[ignore = "requires the rootless Tako runtime and registry access"]
    async fn first_compose_prepare_uses_incoming_secrets_without_committing_them() {
        let dir = crate::isolation::fixture::TestDataDir::for_runtime().unwrap();
        let app = "compose/production";
        let data = crate::release::ensure_app_runtime_data_dirs(dir.path(), app).unwrap();
        let release = crate::release::app_release_root(dir.path(), app, "v1");
        let app_dir = release.join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let config = ComposeConfig {
            file: "compose.yaml".into(),
            services: serde_json::from_value(
                json!({"web":{"envs":{"production":{"route":"fixture.localhost"}}}}),
            )
            .unwrap(),
        };
        std::fs::write(
            release.join("app.json"),
            json!({
                "protocol_version":tako_core::PROTOCOL_VERSION,
                "release_kind":"compose", "app_name":"compose", "environment":"production",
                "version":"v1", "idle_timeout":300, "compose":config, "app_dir":"app",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            app_dir.join("compose.yaml"),
            r#"services:
  web:
    image: docker.io/library/busybox:1.37
    expose: ["8080"]
    command: ["httpd", "-f", "-p", "8080"]
    environment:
      FIXTURE_TOKEN: ${FIXTURE_TOKEN:?Set FIXTURE_TOKEN}
    x-tako: {envs: {production: {route: fixture.localhost}}}
"#,
        )
        .unwrap();
        let state = crate::ServerState::new(
            dir.path().into(),
            std::sync::Arc::new(crate::tls::CertManager::new(
                crate::tls::CertManagerConfig {
                    cert_dir: dir.path().join("certs"),
                    ..Default::default()
                },
            )),
            None,
            std::sync::Arc::new(parking_lot::RwLock::new(HashMap::new())),
        )
        .unwrap();
        let prepared = state
            .handle_command(tako_core::Command::PrepareRelease {
                app: app.into(),
                path: release.display().to_string(),
                secrets_digest: Some(crate::secret_snapshot::test_file::pin(
                    dir.path(),
                    app,
                    crate::secret_snapshot::test_file::TestScope {
                        app: [("FIXTURE_TOKEN".into(), "fixture-only".into())].into(),
                        ..Default::default()
                    },
                )),
                force: false,
            })
            .await;
        assert!(
            matches!(prepared, tako_core::Response::Ok { .. }),
            "Compose preparation with incoming secrets failed: {prepared:?}"
        );
        assert!(state.state_store.get_secrets(app).unwrap().is_empty());
        let runtime = ComposeRuntime::new(
            app_dir,
            config,
            HashMap::from([
                (TAKO_APP_DATA_DIR_ENV.into(), data.app.display().to_string()),
                ("FIXTURE_TOKEN".into(), "fixture-only".into()),
            ]),
        )
        .unwrap();
        assert!(runtime.begin_rollout().await.is_ok());
        assert!(runtime.containers().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires the rootless Tako runtime and registry access"]
    async fn delete_then_redeploy_recreates_private_mounts_and_preserves_named_data() {
        use std::sync::Arc;
        use tako_core::{Command, Response};
        let dir = crate::isolation::fixture::TestDataDir::for_runtime().unwrap();
        let name = "delete-compose/production";
        let state = crate::ServerState::new(
            dir.path().into(),
            Arc::new(crate::tls::CertManager::new(
                crate::tls::CertManagerConfig {
                    cert_dir: dir.path().join("certs"),
                    ..Default::default()
                },
            )),
            None,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
        )
        .unwrap();
        let config = ComposeConfig {
            file: "compose.yaml".into(),
            services: serde_json::from_value(
                json!({"web":{"envs":{"production":{"route":"delete.localhost"}}}}),
            )
            .unwrap(),
        };
        let release = crate::release::app_release_root(dir.path(), name, "v1");
        let yaml = "services:\n  web:\n    expose: ['8080']\n    x-tako: {envs: {production: {route: delete.localhost}}}\n    image: docker.io/library/busybox:1.37\n    command: [httpd, -f, -p, '8080']\n    volumes: ['state:/state']\nvolumes:\n  state:\n";
        let mut cleanup = None;
        let mut old = None;
        for attempt in 0..2 {
            let data = crate::release::ensure_app_runtime_data_dirs(dir.path(), name).unwrap();
            std::fs::create_dir_all(&release).unwrap();
            std::fs::write(release.join("compose.yaml"), yaml).unwrap();
            std::fs::write(
                release.join("app.json"),
                json!({
                    "protocol_version":tako_core::PROTOCOL_VERSION, "release_kind":"compose",
                    "app_name":"delete-compose", "environment":"production", "version":"v1",
                    "idle_timeout":300, "compose":config,
                })
                .to_string(),
            )
            .unwrap();
            let runtime = ComposeRuntime::new(
                release.clone(),
                config.clone(),
                HashMap::from([(TAKO_APP_DATA_DIR_ENV.into(), data.app.display().to_string())]),
            )
            .unwrap();
            if cleanup.is_none() {
                cleanup = Some(Cleanup(runtime.project.clone()));
            }
            runtime.prepare(&release).await.unwrap();
            let deploy = serde_json::from_value(json!({"command":"deploy", "app":name,
                "version":"v1", "path":release, "routes":["delete.localhost"]}))
            .unwrap();
            let response = state.handle_command(deploy).await;
            assert!(
                matches!(response, Response::Ok { .. }),
                "deploy attempt {attempt} failed: {response:?}"
            );
            let containers = runtime.containers().await.unwrap();
            let id = &containers[0].id;
            if attempt == 0 {
                assert!(
                    exec(id, &["sh", "-c", "echo retained > /state/marker"])
                        .await
                        .0
                );
                old = Some(id.clone());
            } else {
                assert_ne!(Some(id), old.as_ref());
                let (ok, output) = exec(id, &["cat", "/state/marker"]).await;
                assert!(ok);
                assert_eq!(output, "retained\n");
            }
            let response = state
                .handle_command(Command::Delete { app: name.into() })
                .await;
            assert!(
                matches!(response, Response::Ok { .. }),
                "delete attempt {attempt} failed: {response:?}"
            );
            assert!(runtime.containers().await.unwrap().is_empty());
            assert!(!crate::release::app_root(dir.path(), name).exists());
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[tokio::test]
    #[ignore = "requires the rootless Tako runtime and registry access"]
    async fn leaving_compose_stops_background_services_and_failed_native_deploy_restores_them() {
        use std::sync::Arc;
        use tako_core::{Command, Response};

        for missing_http_instance in [false, true] {
            let dir = crate::isolation::fixture::TestDataDir::for_runtime().unwrap();
            let app_name = "transition/production";
            let data = crate::release::ensure_app_runtime_data_dirs(dir.path(), app_name).unwrap();
            let release = crate::release::app_release_root(dir.path(), app_name, "compose");
            std::fs::create_dir_all(&release).unwrap();
            let config = ComposeConfig {
                file: "compose.yaml".into(),
                services: serde_json::from_value(
                    json!({"web":{"envs":{"production":{"route":"transition.localhost"}}}}),
                )
                .unwrap(),
            };
            std::fs::write(
                release.join("app.json"),
                json!({
                    "protocol_version":tako_core::PROTOCOL_VERSION,
                    "release_kind":"compose", "app_name":"transition", "environment":"production",
                    "version":"compose", "idle_timeout":300, "compose":config,
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(release.join("compose.yaml"), r#"
services:
  web:
    expose: ["8080"]
    x-tako: {envs: {production: {route: transition.localhost}}}
    image: docker.io/library/busybox:1.37
    command: [sh, -c, 'mkdir -p /www; echo compose > /www/index.html; exec httpd -f -p 8080 -h /www']
  worker:
    image: docker.io/library/busybox:1.37
    command: [sleep, '3600']
    volumes: [worker-data:/data]
volumes:
  worker-data:
"#).unwrap();
            let runtime = ComposeRuntime::new(
                release.clone(),
                config,
                HashMap::from([(TAKO_APP_DATA_DIR_ENV.into(), data.app.display().to_string())]),
            )
            .unwrap();
            let _cleanup = Cleanup(runtime.project.clone());
            runtime.prepare(&release).await.unwrap();
            let state = crate::ServerState::new(
                dir.path().into(),
                Arc::new(crate::tls::CertManager::new(
                    crate::tls::CertManagerConfig {
                        cert_dir: dir.path().join("certs"),
                        ..Default::default()
                    },
                )),
                None,
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
            )
            .unwrap();
            let deploy = |version: &str| -> Command {
                serde_json::from_value(json!({
                    "command":"deploy", "app":app_name, "version":version,
                    "path":crate::release::app_release_root(dir.path(), app_name, version),
                    "routes":["transition.localhost"],
                }))
                .unwrap()
            };
            let response = state.handle_command(deploy("compose")).await;
            assert!(
                matches!(response, Response::Ok { .. }),
                "Compose deploy failed: {response:?}"
            );
            let app = state.app_manager.get_app(app_name).unwrap();
            let initial_worker = runtime
                .containers()
                .await
                .unwrap()
                .into_iter()
                .find(|container| container.service == "worker")
                .unwrap();

            // A native process that exits before readiness must restore the old
            // stack, including the worker that was stopped for the transition.
            for version in ["broken", "native"] {
                let native = crate::release::app_release_root(dir.path(), app_name, version);
                crate::tests::write_release_manifest(
                    &native,
                    "native",
                    "server.py",
                    &["python3", "{main}"],
                    None,
                    300,
                );
                std::fs::write(
                    native.join("server.py"),
                    if version == "broken" {
                        "raise SystemExit(1)\n"
                    } else {
                        r#"import http.server, json, os
with os.fdopen(3) as pipe:
    token = json.load(pipe)['token']
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header('x-tako-internal-token', token)
        self.end_headers()
        self.wfile.write(b'native')
    def log_message(self, *args):
        pass
server = http.server.HTTPServer(('127.0.0.1', 0), Handler)
with os.fdopen(4, 'w') as pipe:
    pipe.write(str(server.server_port) + '\n')
server.serve_forever()
"#
                    },
                )
                .unwrap();
            }
            let broken = state.handle_command(deploy("broken")).await;
            assert!(
                broken
                    .error_message()
                    .is_some_and(|error| error
                        .starts_with("Deploy failed; rolled back to previous release:")),
                "the failed startup must reach the rollback path: {broken:?}"
            );
            assert!(app.config.read().compose.is_some());
            assert_eq!(app.config.read().version, "compose");
            let restored = runtime.containers().await.unwrap();
            assert_eq!(restored.len(), 2);
            assert!(restored.iter().all(|container| container.running()));
            let restored_worker = restored
                .iter()
                .find(|container| container.service == "worker")
                .unwrap();
            // A rapid rollback can restart a worker within one timestamp tick.
            assert!(
                restored_worker.id != initial_worker.id
                    || restored_worker.restart_count > initial_worker.restart_count
                    || restored_worker.started_at != initial_worker.started_at
            );

            if missing_http_instance {
                for instance in app.get_instances() {
                    instance.kill().await.unwrap();
                    app.remove_instance(&instance.id);
                }
                assert!(app.get_instances().is_empty());
                assert!(
                    runtime
                        .containers()
                        .await
                        .unwrap()
                        .iter()
                        .any(|container| container.service == "worker" && container.running())
                );
            }
            let response = state.handle_command(deploy("native")).await;
            assert!(
                matches!(response, Response::Ok { .. }),
                "standalone deploy failed: {response:?}"
            );
            assert!(app.config.read().compose.is_none());
            assert_eq!(app.config.read().version, "native");
            let containers = runtime.containers().await.unwrap();
            assert_eq!(containers.len(), 2);
            assert!(containers.iter().all(|container| !container.running()));
            assert_eq!(app.get_instances().len(), 1);
            assert!(app.get_instances()[0].is_alive().await);
            let endpoint = app.get_instances()[0].endpoint().unwrap();
            let body = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap()
                .get(format!("http://{endpoint}/"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(body, "native");
            state.app_manager.stop_app(app_name).await.unwrap();
        }
    }
}
