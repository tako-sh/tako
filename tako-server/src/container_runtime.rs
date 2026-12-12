use std::collections::HashMap;
use std::path::Path;

use sha2::{Digest, Sha256};
use std::process::ExitStatus;

use crate::release::{TAKO_APP_DATA_DIR_ENV, TAKO_SHARED_DATA_DIR_ENV};
pub(crate) use tako_compose::detached::{logs, wait};
use tako_compose::{Service, ServiceRole, detached, service_env};
use tako_core::bootstrap::{Bindings, TAKO_BOOTSTRAP_DATA_ENV, envelope_string};
use tako_core::container::{ContainerOptions, validate_registry_image};

use crate::app_command::ReleaseManifest;

#[cfg(test)]
pub(crate) const TEST_IMAGE: &str =
    "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

pub(crate) async fn remove_container(id: &str) -> std::io::Result<()> {
    detached::remove(id, 10).await
}

pub(crate) async fn release_image_exists(image: &str) -> bool {
    run_image_command(&["image", "exists", "--", image])
        .await
        .is_ok()
}

/// Ensure a committed standalone release can start after its local image was pruned.
pub(crate) async fn ensure_release_image(
    data_dir: &Path,
    app: &str,
    version: &str,
    image: &str,
) -> Result<(), String> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    use tokio::sync::Mutex;

    #[cfg(test)]
    if image == TEST_IMAGE {
        return Ok(());
    }
    if let Some(network) = crate::compose_runtime::NATIVE_NETWORK.get() {
        let data = crate::release::app_runtime_data_paths(data_dir, app);
        network
            .ensure_standalone(&data.app.to_string_lossy())
            .await?;
    }
    if release_image_exists(image).await {
        return Ok(());
    }
    // Several cold HTTP requests or a worker may need the image together.
    // Bound the lock table and keep unrelated warm images off the lock path.
    static IMPORTS: [Mutex<()>; 32] = [const { Mutex::const_new(()) }; 32];
    let mut hash = DefaultHasher::new();
    image.hash(&mut hash);
    let _import = IMPORTS[(hash.finish() % IMPORTS.len() as u64) as usize]
        .lock()
        .await;
    if release_image_exists(image).await {
        return Ok(());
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
    prepare_release_image(&archive_root, &manifest, false).await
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
        return tako_compose::image_bundle::import_image(release_dir, id)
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
    let source = format!("docker://{name}");
    let output = run_image_command(&["pull", "--quiet", "--", &source]).await?;
    let reported_id = output.lines().last().unwrap_or_default().trim();
    let id = if reported_id.starts_with("sha256:") {
        reported_id.to_owned()
    } else {
        format!("sha256:{reported_id}")
    };
    tako_compose::image_bundle::validate_image_id(&id)?;
    run_image_command(&["tag", "--", &id, &tag]).await?;
    Ok(())
}

pub(crate) fn is_pinned_registry_reference(reference: &str) -> bool {
    reference
        .rsplit_once('@')
        .is_some_and(|(_, digest)| tako_compose::image_bundle::validate_image_id(digest).is_ok())
}

pub(crate) async fn run_image_command(args: &[&str]) -> Result<String, String> {
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    let child = service_env::podman_command()
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let output =
        crate::process_output::capture(child, Some(crate::process_output::PREPARATION_TIMEOUT))
            .await
            .map_err(|e| e.to_string())?;
    let status = output
        .status
        .ok_or("Container preparation timed out after 600 seconds")?;
    if !status.success() {
        return Err(format_process_failure(
            "prepare container image",
            status,
            &output.stdout,
            &output.stderr,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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
    pub(crate) host_port: u16,
    pub(crate) container_port: u16,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) secrets: &'a HashMap<String, String>,
    pub(crate) socket_dir: Option<&'a Path>,
    pub(crate) options: &'a ContainerOptions,
}

pub(crate) fn build_container_run_args(
    config: ContainerRunConfig<'_>,
) -> Result<Vec<String>, String> {
    let ContainerRunConfig {
        name,
        image,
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
    )
}

/// Hooks and workflow workers use the release image with a literal command override.
pub(crate) fn build_container_role_args(
    image: &str,
    env: &HashMap<String, String>,
    run: &[String],
    socket_dir: Option<&Path>,
    options: &ContainerOptions,
    hook_name: Option<&str>,
) -> Result<Vec<String>, String> {
    let role = match hook_name {
        Some(name) => ServiceRole::Hook { name, command: run },
        None => ServiceRole::Worker { command: run },
    };
    single_service(image, role, options, env, socket_dir)
}

fn single_service(
    image: &str,
    role: ServiceRole<'_>,
    options: &ContainerOptions,
    env: &HashMap<String, String>,
    socket_dir: Option<&Path>,
) -> Result<Vec<String>, String> {
    Service::single(
        image,
        role,
        options,
        env,
        socket_dir,
        crate::compose_runtime::NATIVE_NETWORK.get(),
        tako_spawn::APP_DATA_UMASK,
    )
    .map(Service::podman_args)
}

pub(crate) fn build_container_run_env(
    env: &HashMap<String, String>,
    token: &str,
    bindings: Bindings<'_>,
    container_port: u16,
    options: &ContainerOptions,
) -> HashMap<String, String> {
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
    for key in &options.secret_env {
        if let Some(value) = bindings.secrets.get(key) {
            merged.insert(key.clone(), value.clone());
        }
    }
    if options.sdk {
        merged.insert(
            TAKO_BOOTSTRAP_DATA_ENV.into(),
            envelope_string(token, bindings),
        );
        merged.insert(
            "TAKO_INTERNAL_SOCKET".into(),
            "/run/tako/internal.sock".into(),
        );
    } else {
        merged.remove(TAKO_BOOTSTRAP_DATA_ENV);
        merged.remove("TAKO_INTERNAL_SOCKET");
    }
    merged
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
    let args = build_container_run_args(config)?;
    let id = detached::start(&args, env, name, &labels).await?;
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

fn format_process_failure(
    context: &str,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> String {
    let status_text = match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_string(),
    };
    let stderr_text = String::from_utf8_lossy(stderr).trim().to_string();
    let stdout_text = String::from_utf8_lossy(stdout).trim().to_string();
    let detail = if stderr_text.is_empty() {
        stdout_text
    } else {
        stderr_text
    };
    if detail.is_empty() {
        return format!("{context} ({status_text})");
    }
    let preview: String = detail
        .chars()
        .rev()
        .take(400)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if detail.chars().count() > 400 {
        format!("{context} ({status_text}): ...{preview}")
    } else {
        format!("{context} ({status_text}): {preview}")
    }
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
        let http = build_container_run_args(ContainerRunConfig {
            name: "tako-my-app-abc",
            image: "test:v1",
            host_port: 49152,
            container_port: 3000,
            env: &env,
            secrets: &secrets,
            socket_dir,
            options: &options,
        })
        .unwrap();
        assert!(http.contains(&"--publish=127.0.0.1:49152:3000/tcp".to_string()));
        assert!(!http.contains(&"--rm".into()));
        let command = vec!["./task".into(), "$HOME; with spaces".into(), "".into()];
        let run = |name| {
            build_container_role_args("test:v1", &env, &command, socket_dir, &options, name)
                .unwrap()
        };
        let worker = run(None);
        let hook = run(Some("tako-hook-test"));
        assert_eq!(&worker[..3], ["--runtime=crun", "container", "create"]);
        assert_eq!(&http[..3], &worker[..3]);
        assert!(!worker.contains(&"--rm".into()));
        assert_eq!(&hook[..3], ["--runtime=crun", "run", "--rm"]);
        for args in [&worker, &hook] {
            assert!(args.ends_with(&[
                r#"--entrypoint=["./task"]"#.into(),
                "--".into(),
                "test:v1".into(),
                "$HOME; with spaces".into(),
                "".into()
            ]));
        }
        for args in [http, worker, hook] {
            assert!(args.contains(&"--pull=never".into()));
            assert!(args.contains(&"--security-opt=no-new-privileges".into()));
            assert!(args.contains(&"--umask=0007".into()));
            assert!(args.contains(&"--pids-limit=512".into()));
            assert!(args.contains(&"--mount=type=bind,source=/srv/app,target=/data".into()));
            assert!(args.contains(
                &"--mount=type=bind,source=/srv/apps/demo/sdk,target=/run/tako,ro".into()
            ));
            assert!(args.contains(&"--userns=keep-id:uid=1000,gid=1001".into()));
            assert!(args.contains(&"--user=1000:1001".into()));
            assert!(args.contains(&"--group-add=keep-groups".into()));
            assert!(args.contains(&"--env-file=/dev/stdin".into()));
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.contains("secret") || arg.contains("LD_PRELOAD"))
            );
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
        );
        assert_eq!(runtime[TAKO_APP_DATA_DIR_ENV], "/data");
        assert_eq!(runtime["TAKO_INTERNAL_SOCKET"], "/run/tako/internal.sock");
        assert_eq!(runtime["HOST"], "0.0.0.0");
        assert_eq!(runtime["PORT"], "3000");
        assert!(!runtime.contains_key("API_KEY"));
        let bootstrap: serde_json::Value =
            serde_json::from_str(&runtime[TAKO_BOOTSTRAP_DATA_ENV]).unwrap();
        assert_eq!(bootstrap["token"], "token");
        assert_eq!(bootstrap["secrets"]["API_KEY"], "secret");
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
        );
        assert_eq!(runtime["DATABASE_URL"], "private-db");
        assert!(!runtime.contains_key("OTHER_KEY"));
        assert!(!runtime.contains_key(TAKO_BOOTSTRAP_DATA_ENV));
        let args = build_container_run_args(ContainerRunConfig {
            name: "plain",
            image: "plain:v1",
            host_port: 40000,
            container_port: 8080,
            env: &env,
            secrets: &secrets,
            socket_dir: None,
            options: &options,
        })
        .unwrap();
        assert!(!args.iter().any(|arg| arg.contains("/run/tako")));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("private-db") || arg.contains("internal-token"))
        );
    }
}
