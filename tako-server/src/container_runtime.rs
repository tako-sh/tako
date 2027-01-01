pub(crate) mod install;

use std::collections::HashMap;
use std::path::Path;

use roka_oci::client;
use sha2::{Digest, Sha256};

use crate::release::{TAKO_APP_DATA_DIR_ENV, TAKO_SHARED_DATA_DIR_ENV};
pub(crate) use tako_compose::detached::{logs, wait};
use tako_compose::{Service, ServiceRole, detached};
use tako_core::bootstrap::{Bindings, TAKO_BOOTSTRAP_DATA_ENV, apply};
use tako_core::container::{ContainerOptions, validate_registry_image};

use crate::app_command::ReleaseManifest;

#[cfg(test)]
pub(crate) const TEST_IMAGE: &str =
    "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

pub(crate) async fn remove_container(id: &str) -> std::io::Result<()> {
    detached::remove(id, 10).await
}

pub(crate) async fn release_image_exists(image: &str) -> bool {
    client::inspect_image(image).await.is_ok()
}

/// Resolve the installation for a hook, worker or HTTP instance. Rebuild
/// missing derived state on a cold start, even if the image itself survived.
pub(crate) async fn ensure_release_image(
    data_dir: &Path,
    app: &str,
    version: &str,
    image: &str,
    committed: Option<&str>,
) -> Result<Option<String>, String> {
    #[cfg(test)]
    if image == TEST_IMAGE {
        return Ok(None);
    }
    let data = crate::release::app_runtime_data_paths(data_dir, app);
    let path = data.app.to_string_lossy();
    if let Some(network) = crate::compose_runtime::native_network(app)? {
        network.ensure_standalone(&path).await?;
    }
    let root = crate::release::app_release_root(data_dir, app, version);
    let manifest = crate::app_command::load_release_manifest(&root)?;
    if release_image(&manifest)? != image {
        return Err("Container image differs from the retained release".into());
    }
    let inspect = match client::inspect_image(image).await {
        Ok(info) => info,
        Err(_) => restore_image(data_dir, app, version, image).await?,
    };
    let marker = match committed {
        Some(key) => {
            if client::has_install(key, image, &roka_oci::install_scope(&path)).await? {
                return Ok(Some(key.to_owned()));
            }
            install::repair_marker(&root, key)?
        }
        None => root.join(install::MARKER),
    };
    install::ensure(&marker, &manifest, image, &inspect, &path, false).await
}

async fn restore_image(
    data_dir: &Path,
    app: &str,
    version: &str,
    image: &str,
) -> Result<serde_json::Value, String> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    use tokio::sync::Mutex;
    static IMPORTS: [Mutex<()>; 32] = [const { Mutex::const_new(()) }; 32];
    let mut hash = DefaultHasher::new();
    image.hash(&mut hash);
    let _import = IMPORTS[hash.finish() as usize % IMPORTS.len()].lock().await;
    if let Ok(info) = client::inspect_image(image).await {
        return Ok(info);
    }
    crate::release::validate_app_name(app)?;
    crate::release::validate_release_version(version)?;
    let archive_root = crate::release::app_root(data_dir, app)
        .join("archives")
        .join(version);
    let manifest = crate::app_command::load_release_manifest(&archive_root)?;
    if release_image(&manifest)? != image {
        return Err("Container image differs from the retained release".into());
    }
    prepare_release_image(&archive_root, &manifest, false).await?;
    client::inspect_image(image).await
}

pub(crate) async fn install_release(
    root: &Path,
    manifest: &ReleaseManifest,
    data_path: &str,
) -> Result<(), String> {
    let image = release_image(manifest)?;
    #[cfg(test)]
    if image == TEST_IMAGE {
        return Ok(());
    }
    let inspect = client::inspect_image(&image).await?;
    install::ensure(
        &root.join(install::MARKER),
        manifest,
        &image,
        &inspect,
        data_path,
        true,
    )
    .await?;
    Ok(())
}

pub(crate) async fn prepare_release_image(
    release_dir: &Path,
    manifest: &ReleaseManifest,
    allow_mutable_pull: bool,
) -> Result<(), String> {
    crate::process_output::check_cancellation().map_err(|error| error.to_string())?;
    #[cfg(test)]
    if manifest.container_image_id.as_deref() == Some(TEST_IMAGE) {
        return Ok(());
    }
    tako_compose::check_runtime().await?;
    manifest.container_options.validate()?;
    if let Some(id) = &manifest.container_image_id {
        return tako_compose::image_bundle::import_image(
            release_dir,
            id,
            Some(crate::network_storage::archive_store),
        )
        .await
        .map(|_| ());
    }

    let reference = manifest
        .container_image
        .as_deref()
        .ok_or("Missing registry image")?;
    let name = validate_registry_image(reference)?;
    let tag = release_image(manifest)?;
    if release_image_exists(&tag).await {
        return Ok(());
    }
    if !allow_mutable_pull && !is_pinned_registry_reference(name) {
        return Err("The registry image for this release is no longer available locally. Restoring this release requires the original local image or a registry reference pinned by digest.".into());
    }
    // Entry points use the release-local alias, which is set by the pulled
    // config ID so another pull cannot change this release's image.
    let id = client::pull(name, None).await?;
    tako_compose::image_bundle::validate_image_id(&id)?;
    client::image_tag(&id, &tag).await
}

pub(crate) fn is_pinned_registry_reference(reference: &str) -> bool {
    reference
        .rsplit_once('@')
        .is_some_and(|(_, digest)| tako_compose::image_bundle::validate_image_id(digest).is_ok())
}

pub(crate) fn release_image(manifest: &ReleaseManifest) -> Result<String, String> {
    if let Some(id) = &manifest.container_image_id {
        tako_compose::image_bundle::validate_image_id(id)?;
        return Ok(id.clone());
    }
    let reference = manifest
        .container_image
        .as_deref()
        .ok_or("Missing container image")?;
    let identity = (
        manifest.app_name.as_str(),
        manifest.environment.as_str(),
        manifest.version.as_str(),
        reference,
    );
    let bytes = serde_json::to_vec(&identity).map_err(|error| error.to_string())?;
    Ok(format!(
        "localhost/tako-release:{}",
        hex::encode(Sha256::digest(bytes))
    ))
}

pub(crate) struct ContainerRunConfig<'a> {
    pub(crate) name: &'a str,
    pub(crate) image: &'a str,
    pub(crate) install: Option<&'a str>,
    pub(crate) host_port: u16,
    pub(crate) container_port: u16,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) secrets: &'a HashMap<String, String>,
    pub(crate) socket_dir: Option<&'a Path>,
    pub(crate) options: &'a ContainerOptions,
}

pub(crate) fn http_service(config: ContainerRunConfig<'_>) -> Result<Service, String> {
    let ContainerRunConfig {
        name,
        image,
        install,
        host_port,
        container_port,
        env,
        secrets,
        socket_dir,
        options,
    } = config;
    for key in &options.secret_env {
        if !secrets.contains_key(key) {
            return Err(format!("container secret '{key}' is not configured"));
        }
    }

    single_service(
        image,
        ServiceRole::Http {
            name,
            host_port,
            container_port,
        },
        options,
        env,
        socket_dir,
        install,
    )
}

/// Hooks and workflow workers use the release image with a literal command override.
pub(crate) fn role_service(
    image: &str,
    env: &HashMap<String, String>,
    run: &[String],
    socket_dir: Option<&Path>,
    options: &ContainerOptions,
    hook_name: Option<&str>,
    install: Option<&str>,
) -> Result<Service, String> {
    let role = match hook_name {
        Some(name) => ServiceRole::Hook { name, command: run },
        None => ServiceRole::Worker { command: run },
    };
    single_service(image, role, options, env, socket_dir, install)
}

fn single_service(
    image: &str,
    role: ServiceRole<'_>,
    options: &ContainerOptions,
    env: &HashMap<String, String>,
    socket_dir: Option<&Path>,
    install: Option<&str>,
) -> Result<Service, String> {
    let mut service = tako_compose::single_service(
        image,
        role,
        options,
        env,
        socket_dir,
        crate::compose_runtime::native_network(
            env.get(tako_core::instance_env::TAKO_APP_NAME_ENV)
                .map(String::as_str)
                .unwrap_or_default(),
        )?
        .as_ref(),
        tako_spawn::APP_DATA_UMASK,
    )?;
    if let Some(key) = install {
        let data = env
            .get(TAKO_APP_DATA_DIR_ENV)
            .ok_or("Missing application data root for the prepared installation")?;
        service.installation = Some(roka_oci::service::Installation::Prepared {
            key: key.to_owned(),
            scope: roka_oci::install_scope(data),
        });
    }
    Ok(service)
}

pub(crate) fn build_container_run_env(
    env: &HashMap<String, String>,
    token: &str,
    bindings: Bindings<'_>,
    container_port: u16,
    options: &ContainerOptions,
) -> Result<HashMap<String, String>, String> {
    let mut merged = env.clone();
    if env.contains_key(TAKO_APP_DATA_DIR_ENV) {
        merged.insert(TAKO_APP_DATA_DIR_ENV.to_string(), options.data_dir.clone());
    }
    if env.contains_key(TAKO_SHARED_DATA_DIR_ENV) {
        merged.insert(
            TAKO_SHARED_DATA_DIR_ENV.to_string(),
            "/tako/shared-data".into(),
        );
    }
    merged.insert("HOST".to_string(), "0.0.0.0".to_string());
    merged.insert("PORT".to_string(), container_port.to_string());
    merged
        .entry("NODE_ENV".into())
        .or_insert_with(|| "production".into());
    if options.sdk {
        apply(&mut merged, token, bindings)?;
        merged.insert(
            "TAKO_INTERNAL_SOCKET".into(),
            "/run/tako/internal.sock".into(),
        );
    } else {
        for key in &options.secret_env {
            let value = bindings
                .secrets
                .get(key)
                .ok_or_else(|| format!("container secret '{key}' is not configured"))?;
            tako_core::bootstrap::validate_secret(key, value)?;
            merged.insert(key.clone(), value.clone());
        }
        merged.remove(TAKO_BOOTSTRAP_DATA_ENV);
        merged.remove("TAKO_INTERNAL_SOCKET");
    }
    Ok(merged)
}

const INSTANCE: &str = "sh.tako.http.instance";
const VERSION: &str = "sh.tako.http.version";
const FINGERPRINT: &str = "sh.tako.http.fingerprint";
const PORT: &str = "sh.tako.http.port";

pub(crate) struct DetachedContainer {
    pub(crate) id: String,
    pub(crate) instance_id: String,
    pub(crate) version: String,
    pub(crate) fingerprint: String,
    pub(crate) port: u16,
    pub(crate) pid: u32,
    pub(crate) uptime: std::time::Duration,
    pub(crate) running: bool,
    pub(crate) token: Option<String>,
}

impl From<detached::Container> for DetachedContainer {
    fn from(mut container: detached::Container) -> Self {
        let mut label = |key| container.labels.remove(key).unwrap_or_default();
        let started = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(container.started_at.max(0) as u64);
        Self {
            id: container.id,
            instance_id: label(INSTANCE),
            version: label(VERSION),
            fingerprint: label(FINGERPRINT),
            port: label(PORT).parse().unwrap_or_default(),
            pid: container.pid,
            uptime: started.elapsed().unwrap_or_default(),
            running: container.running,
            token: container.token,
        }
    }
}

pub(crate) async fn start_http(
    config: ContainerRunConfig<'_>,
    env: &HashMap<String, String>,
    instance_id: &str,
    version: &str,
    fingerprint: &str,
) -> Result<DetachedContainer, String> {
    let name = config.name;
    let labels = HashMap::from([
        (INSTANCE.into(), instance_id.to_owned()),
        (VERSION.into(), version.to_owned()),
        (FINGERPRINT.into(), fingerprint.to_owned()),
        (PORT.into(), config.host_port.to_string()),
    ]);
    let service = http_service(config)?;
    let id = detached::start(service, env, name, &labels).await?;
    match detached::inspect(&id).await {
        Ok(Some(item)) => Ok(item.into()),
        Ok(None) => Err("HTTP container disappeared after starting".into()),
        Err(error) => {
            detached::remove(&id, 0)
                .await
                .map_err(|e| format!("{error}. Cleanup failed: {e}"))?;
            Err(error)
        }
    }
}

pub(crate) async fn http_containers(data_path: &str) -> Result<Vec<DetachedContainer>, String> {
    let labels = HashMap::from([
        ("sh.tako.kind".into(), "http".into()),
        ("sh.tako.data".into(), data_path.to_owned()),
    ]);
    Ok(detached::list(&labels)
        .await?
        .into_iter()
        .map(Into::into)
        .collect())
}

/// Only for explicit deletion or a failed first deployment. Normal server
/// startup adopts live instances instead of tearing them down.
pub(crate) async fn cleanup_app_containers(data_path: &str) -> Result<(), String> {
    let labels = HashMap::from([("sh.tako.data".into(), data_path.to_owned())]);
    for container in detached::list(&labels).await? {
        if !matches!(
            container.labels.get("sh.tako.kind").map(String::as_str),
            Some("http" | "worker" | "hook")
        ) {
            continue;
        }
        remove_container(&container.id)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container_manifest() -> ReleaseManifest {
        ReleaseManifest {
            protocol_version: tako_core::PROTOCOL_VERSION,
            release_kind: crate::app_command::ReleaseKind::Container,
            app_name: "my-app".to_string(),
            environment: "production".to_string(),
            version: "v1.2.3".to_string(),
            install: None,
            hook: None,
            workers: Default::default(),
            server_workers: Default::default(),
            public_dir: None,
            workflow_retention_ms: Some(tako_workflows::DEFAULT_RETENTION_MS),
            idle_timeout: 300,
            env_vars: HashMap::new(),
            images: tako_images::ImagesConfig::default(),
            app_dir: "apps/web".to_string(),
            container_image_id: Some(format!("sha256:{}", "a".repeat(64))),
            container_image: None,
            compose: None,
            container_options: Default::default(),
        }
    }

    #[test]
    fn release_image_runs_the_imported_config_id() {
        let manifest = container_manifest();
        assert_eq!(
            release_image(&manifest).unwrap(),
            format!("sha256:{}", "a".repeat(64))
        );
    }

    #[test]
    fn registry_images_get_distinct_release_local_tags() {
        let mut manifest = container_manifest();
        manifest.container_image_id = None;
        manifest.container_image = Some("docker.io/library/alpine:latest".into());
        let first = release_image(&manifest).unwrap();
        manifest.version.push('a');
        assert_ne!(first, release_image(&manifest).unwrap());
    }

    #[test]
    fn only_content_addressed_registry_references_allow_rollback_pull() {
        assert!(!is_pinned_registry_reference("registry.example/app:prod"));
        assert!(!is_pinned_registry_reference(
            "registry.example/app@sha256:invalid"
        ));
        assert!(is_pinned_registry_reference(&format!(
            "registry.example/app@sha256:{}",
            "a".repeat(64)
        )));
    }

    #[test]
    fn all_roles_share_the_data_and_private_socket_mounts() {
        let env = HashMap::from([
            (TAKO_APP_DATA_DIR_ENV.into(), "/srv/app".into()),
            ("LD_PRELOAD".into(), "/app/lib.so".into()),
        ]);
        let secrets = HashMap::from([("API_KEY".into(), "secret".into())]);
        let options = ContainerOptions {
            data_dir: "/data".into(),
            user: Some(tako_core::container::ContainerUser {
                uid: 1000,
                gid: 1001,
            }),
            ..Default::default()
        };
        let socket_dir = Some(Path::new("/srv/apps/demo/sdk"));
        let http = http_service(ContainerRunConfig {
            name: "tako-my-app-abc",
            image: "test:v1",
            install: Some("ready"),
            host_port: 49152,
            container_port: 3000,
            env: &env,
            secrets: &secrets,
            socket_dir,
            options: &options,
        })
        .unwrap();
        assert_eq!(http.ports[0].host, Some(49152));
        assert_eq!(http.ports[0].target, 3000);
        assert!(!http.job);
        let command = vec!["./task".into(), "$HOME; with spaces".into(), "".into()];
        let run = |name| {
            role_service(
                "test:v1",
                &env,
                &command,
                socket_dir,
                &options,
                name,
                Some("ready"),
            )
            .unwrap()
        };
        let worker = run(None);
        let hook = run(Some("tako-hook-test"));
        assert_eq!(hook.name.as_deref(), Some("tako-hook-test"));
        for service in [&worker, &hook] {
            assert_eq!(service.program.entrypoint.as_ref().unwrap(), &["./task"]);
            assert_eq!(service.program.command, ["$HOME; with spaces", ""]);
        }
        for service in [http, worker, hook] {
            use roka_oci::service::Mount;
            assert!(
                matches!(&service.installation, Some(roka_oci::service::Installation::Prepared { key, scope })
                    if key == "ready" && scope == &roka_oci::install_scope("/srv/app"))
            );
            assert_eq!(service.umask, Some(0o007));
            assert_eq!(service.limits.pids.as_deref(), Some("512"));
            assert!(
                service
                    .mounts
                    .contains(&Mount::bind("/srv/app", "/data", false).unwrap())
            );
            assert!(
                service
                    .mounts
                    .contains(&Mount::bind("/srv/apps/demo/sdk", "/run/tako", true).unwrap())
            );
            assert_eq!(service.user.as_deref(), Some("1000:1001"));
            assert!(service.env.is_empty() && service.secrets.is_empty());
        }
        let runtime = build_container_run_env(
            &env,
            "token",
            Bindings {
                secrets: &secrets,
                storages: &HashMap::new(),
                databases: &HashMap::new(),
                kv: &HashMap::new(),
            },
            3000,
            &options,
        )
        .unwrap();
        assert_eq!(runtime[TAKO_APP_DATA_DIR_ENV], "/data");
        assert_eq!(runtime["TAKO_INTERNAL_SOCKET"], "/run/tako/internal.sock");
        assert_eq!(runtime["HOST"], "0.0.0.0");
        assert_eq!(runtime["PORT"], "3000");
        assert_eq!(runtime["API_KEY"], "secret");
        let bootstrap: serde_json::Value =
            serde_json::from_str(&runtime[TAKO_BOOTSTRAP_DATA_ENV]).unwrap();
        assert_eq!(bootstrap["token"], "token");
        assert_eq!(bootstrap["secretNames"], serde_json::json!(["API_KEY"]));
        assert!(bootstrap.get("secrets").is_none());
    }

    #[test]
    fn plain_images_receive_only_selected_secrets_without_sdk_token() {
        let env = HashMap::new();
        let secrets = HashMap::from([
            ("DATABASE_URL".into(), "private-db".into()),
            ("OTHER_KEY".into(), "private-other".into()),
        ]);
        let options = ContainerOptions {
            sdk: false,
            port: 8080,
            health_path: "/health".into(),
            secret_env: vec!["DATABASE_URL".into()],
            ..Default::default()
        };
        let runtime = build_container_run_env(
            &env,
            "internal-token",
            Bindings {
                secrets: &secrets,
                storages: &HashMap::new(),
                databases: &HashMap::new(),
                kv: &HashMap::new(),
            },
            8080,
            &options,
        )
        .unwrap();
        assert_eq!(runtime["DATABASE_URL"], "private-db");
        assert!(!runtime.contains_key("OTHER_KEY"));
        assert!(!runtime.contains_key(TAKO_BOOTSTRAP_DATA_ENV));
        let service = http_service(ContainerRunConfig {
            name: "plain",
            image: "plain:v1",
            install: None,
            host_port: 40000,
            container_port: 8080,
            env: &env,
            secrets: &secrets,
            socket_dir: None,
            options: &options,
        })
        .unwrap();
        assert!(!service.mounts.iter().any(
            |m| matches!(m,roka_oci::service::Mount::Bind {target,..} if target == "/run/tako")
        ));
        assert!(service.env.is_empty() && service.secrets.is_empty());
    }
}
