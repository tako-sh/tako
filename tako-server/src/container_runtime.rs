use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use sha2::{Digest, Sha256};
use std::process::ExitStatus;

use crate::release::{TAKO_APP_DATA_DIR_ENV, TAKO_SHARED_DATA_DIR_ENV};
use tako_core::StorageBinding;
use tako_core::bootstrap::{TAKO_BOOTSTRAP_DATA_ENV, envelope_string};
use tako_core::container::{ContainerOptions, validate_registry_image};
use tokio::process::Command as TokioCommand;

use crate::app_command::ReleaseManifest;

pub(crate) const DEFAULT_CONTAINER_PORT: u16 = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerEngine {
    Podman,
}

impl ContainerEngine {
    pub(crate) fn binary(self) -> &'static str {
        match self {
            Self::Podman => "podman",
        }
    }
}

pub(crate) async fn remove_container(engine: ContainerEngine, name: &str) -> std::io::Result<()> {
    let mut command = TokioCommand::new(engine.binary());
    command
        .args(["rm", "--force", "--ignore", "--time", "10", name])
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(15), command.output())
        .await
        .map_err(|_| std::io::Error::other("timed out stopping container"))??;
    if !output.status.success() {
        return Err(std::io::Error::other(format_process_failure(
            "stop container",
            output.status,
            &output.stdout,
            &output.stderr,
        )));
    }
    Ok(())
}

pub(crate) fn detect_container_engine() -> Result<ContainerEngine, String> {
    let engine = ContainerEngine::Podman;
    if std::process::Command::new(engine.binary())
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return Ok(engine);
    }
    Err("Container deploys require Podman on the server.".to_string())
}

pub(crate) async fn release_image_exists(image: &str) -> bool {
    run_image_command(ContainerEngine::Podman, &["image", "exists", "--", image])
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
    if manifest.container_image_id.is_none() {
        return prepare_release_image(&archive_root, &manifest, false).await;
    }

    // The expanded release is app-owned. Use the server's immutable archive.
    let staged = tokio::task::spawn_blocking(move || {
        let archive = archive_root.join("release.tar.zst");
        let staged = tempfile::tempdir().map_err(|error| error.to_string())?;
        crate::extract_zstd_archive(&archive, staged.path())?;
        Ok::<_, String>(staged)
    })
    .await
    .map_err(|error| error.to_string())??;
    prepare_release_image(staged.path(), &manifest, false).await
}

pub(crate) async fn prepare_release_image(
    release_dir: &Path,
    manifest: &ReleaseManifest,
    allow_mutable_pull: bool,
) -> Result<(), String> {
    crate::process_output::check_cancellation().map_err(|error| error.to_string())?;
    let engine = detect_container_engine()?;
    manifest.container_options.validate()?;
    if let Some(id) = &manifest.container_image_id {
        return tako_compose::image_bundle::import_image(engine.binary(), release_dir, id)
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
    let output = run_image_command(engine, &["pull", "--quiet", "--", &source]).await?;
    let reported_id = output.lines().last().unwrap_or_default().trim();
    let id = if reported_id.starts_with("sha256:") {
        reported_id.to_owned()
    } else {
        format!("sha256:{reported_id}")
    };
    tako_compose::image_bundle::validate_image_id(&id)?;
    run_image_command(engine, &["tag", "--", &id, &tag]).await?;
    Ok(())
}

fn is_pinned_registry_reference(reference: &str) -> bool {
    reference
        .rsplit_once('@')
        .is_some_and(|(_, digest)| tako_compose::image_bundle::validate_image_id(digest).is_ok())
}

async fn run_image_command(engine: ContainerEngine, args: &[&str]) -> Result<String, String> {
    crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
    let child = TokioCommand::new(engine.binary())
        .process_group(0)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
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
    pub(crate) token: &'a str,
    pub(crate) secrets: &'a HashMap<String, String>,
    pub(crate) storages: &'a HashMap<String, StorageBinding>,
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
        token,
        secrets,
        storages,
        options,
    } = config;
    for key in &options.secret_env {
        if !secrets.contains_key(key) {
            return Err(format!("container secret '{key}' is not configured"));
        }
    }

    let mut args = vec![
        "run".to_string(),
        "--pull=never".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--publish".to_string(),
        format!("127.0.0.1:{host_port}:{container_port}"),
    ];
    append_data_mount(&mut args, env, options)?;
    args.extend(["--label".into(), "sh.tako.kind=http".into()]);
    if let Some(source) = env.get(TAKO_APP_DATA_DIR_ENV) {
        args.extend(["--label".into(), format!("sh.tako.data={source}")]);
    }
    for key in
        build_container_run_env(env, token, secrets, storages, container_port, options).keys()
    {
        args.push("--env".to_string());
        args.push(key.clone());
    }
    if let Some(entrypoint) = &options.entrypoint {
        args.extend(["--entrypoint".into(), entrypoint.clone()]);
    }
    args.push(image.to_string());
    args.extend(options.command.iter().cloned());
    Ok(args)
}

pub(crate) fn build_container_workflow_run_args(
    image: &str,
    env: &HashMap<String, String>,
    token: &str,
    secrets: &HashMap<String, String>,
    storages: &HashMap<String, StorageBinding>,
    run: &[String],
    internal_socket: &Path,
    options: &ContainerOptions,
) -> Result<Vec<String>, String> {
    let Some((entrypoint, args_after_entrypoint)) = run.split_first() else {
        return Err("workflow run command cannot be empty".to_string());
    };
    let mut args = vec![
        "run".to_string(),
        "--pull=never".to_string(),
        "--mount".to_string(),
        format!(
            "type=bind,src={},dst={}",
            internal_socket.display(),
            internal_socket.display()
        ),
        "--entrypoint".to_string(),
        entrypoint.clone(),
    ];
    append_data_mount(&mut args, env, options)?;
    for key in build_container_run_env(
        env,
        token,
        secrets,
        storages,
        DEFAULT_CONTAINER_PORT,
        options,
    )
    .keys()
    {
        args.push("--env".to_string());
        args.push(key.clone());
    }
    args.push(image.to_string());
    args.extend(args_after_entrypoint.iter().cloned());
    Ok(args)
}

pub(crate) fn build_container_run_env(
    env: &HashMap<String, String>,
    token: &str,
    secrets: &HashMap<String, String>,
    storages: &HashMap<String, StorageBinding>,
    container_port: u16,
    options: &ContainerOptions,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for (key, value) in env {
        merged.insert(key.clone(), value.clone());
    }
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
    if options.sdk {
        merged.insert(
            TAKO_BOOTSTRAP_DATA_ENV.to_string(),
            // Containers have no loopback route to the database host; deploy
            // refuses database bindings for container releases.
            envelope_string(
                token,
                tako_core::bootstrap::Bindings {
                    secrets,
                    storages,
                    databases: &HashMap::new(),
                    kv: &HashMap::new(),
                },
            ),
        );
    } else {
        merged.remove(TAKO_BOOTSTRAP_DATA_ENV);
        merged.remove("TAKO_INTERNAL_SOCKET");
    }
    for key in &options.secret_env {
        if let Some(value) = secrets.get(key) {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

fn append_data_mount(
    args: &mut Vec<String>,
    env: &HashMap<String, String>,
    options: &ContainerOptions,
) -> Result<(), String> {
    options.validate()?;
    if let Some(source) = env.get(TAKO_APP_DATA_DIR_ENV) {
        if !Path::new(source).is_absolute() || source.chars().any(|c| c == ',' || c.is_control()) {
            return Err("container data source must be an absolute path without commas or control characters".into());
        }
        args.extend([
            "--mount".into(),
            format!("type=bind,src={source},dst={}", options.data_dir),
        ]);
    }
    if let Some(source) = env.get(TAKO_SHARED_DATA_DIR_ENV) {
        if !Path::new(source).is_absolute() || source.chars().any(|c| c == ',' || c.is_control()) {
            return Err("container shared data source must be an absolute path without commas or control characters".into());
        }
        let destination = Path::new("/tako/shared-data");
        if destination.starts_with(&options.data_dir)
            || Path::new(&options.data_dir).starts_with(destination)
        {
            return Err("container.data_dir must not overlap /tako/shared-data".into());
        }
        args.extend([
            "--mount".into(),
            format!("type=bind,src={source},dst=/tako/shared-data"),
            "--group-add".into(),
            "keep-groups".into(),
        ]);
    }
    if let Some(user) = &options.user {
        args.extend([
            "--userns".into(),
            format!("keep-id:uid={},gid={}", user.uid, user.gid),
            "--user".into(),
            format!("{}:{}", user.uid, user.gid),
        ]);
    }
    Ok(())
}

/// A server crash can leave the engine's containers running after the client
/// exits. Reconcile only this server's app data path before restoring instances.
pub(crate) async fn cleanup_app_containers(data_path: &str) -> Result<(), String> {
    let engine = detect_container_engine()?;
    let mut command = TokioCommand::new(engine.binary());
    command
        .args([
            "ps",
            "--all",
            "--quiet",
            "--filter",
            "label=sh.tako.kind=http",
            "--filter",
        ])
        .arg(format!("label=sh.tako.data={data_path}"))
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(15), command.output())
        .await
        .map_err(|_| "timed out listing app containers".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format_process_failure(
            "list app containers",
            output.status,
            &output.stdout,
            &output.stderr,
        ));
    }
    for id in String::from_utf8_lossy(&output.stdout).split_whitespace() {
        if !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("container engine returned an invalid container ID".into());
        }
        remove_container(engine, id)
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
            native: None,
            workflow_run: None,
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
    fn build_container_run_args_names_env_without_values() {
        let env = HashMap::from([("ENV".to_string(), "production".to_string())]);
        let secrets = HashMap::from([("API_KEY".to_string(), "secret".to_string())]);
        let storages = HashMap::new();
        let args = build_container_run_args(ContainerRunConfig {
            name: "tako-my-app-abc",
            image: "tako/my-app:v1",
            host_port: 49152,
            container_port: 3000,
            env: &env,
            token: "tok",
            secrets: &secrets,
            storages: &storages,
            options: &ContainerOptions::default(),
        })
        .unwrap();

        assert!(args.contains(&"--pull=never".to_string()));
        assert!(args.contains(&"127.0.0.1:49152:3000".to_string()));
        assert!(args.contains(&"ENV".to_string()));
        assert!(args.contains(&TAKO_BOOTSTRAP_DATA_ENV.to_string()));
        assert!(!args.contains(&"API_KEY".to_string()));
        assert!(args.contains(&"HOST".to_string()));
        assert!(args.contains(&"PORT".to_string()));
        assert!(!args.contains(&"ENV=production".to_string()));
        assert!(!args.contains(&"API_KEY=secret".to_string()));
        assert!(!args.iter().any(|arg| arg.contains("secret")));
        assert!(!args.contains(&"HOST=0.0.0.0".to_string()));
        assert!(!args.contains(&"PORT=3000".to_string()));
    }

    #[test]
    fn build_container_workflow_run_args_replaces_entrypoint() {
        let args = build_container_workflow_run_args(
            "tako/my-app:v1",
            &HashMap::from([("ENV".to_string(), "production".to_string())]),
            "tok",
            &HashMap::new(),
            &HashMap::new(),
            &["./worker".to_string(), "video".to_string()],
            Path::new("/opt/tako/internal.sock"),
            &ContainerOptions::default(),
        )
        .unwrap();

        assert_eq!(args[0], "run");
        assert_eq!(args[1], "--pull=never");
        assert!(args.windows(2).any(|w| {
            w[0] == "--mount"
                && w[1] == "type=bind,src=/opt/tako/internal.sock,dst=/opt/tako/internal.sock"
        }));
        assert!(args.windows(2).any(|w| w == ["--entrypoint", "./worker"]));
        assert_eq!(args.last().map(String::as_str), Some("video"));
        assert!(args.contains(&"tako/my-app:v1".to_string()));
        assert!(args.contains(&TAKO_BOOTSTRAP_DATA_ENV.to_string()));
    }

    #[test]
    fn build_container_run_env_passes_sdk_bootstrap_data() {
        let env = HashMap::from([("ENV".to_string(), "production".to_string())]);
        let secrets = HashMap::from([("API_KEY".to_string(), "secret".to_string())]);

        let merged = build_container_run_env(
            &env,
            "tok",
            &secrets,
            &HashMap::new(),
            DEFAULT_CONTAINER_PORT,
            &ContainerOptions::default(),
        );

        assert_eq!(merged.get("ENV").map(String::as_str), Some("production"));
        assert_eq!(merged.get("API_KEY"), None);
        assert_eq!(merged.get("HOST").map(String::as_str), Some("0.0.0.0"));
        assert_eq!(merged.get("PORT").map(String::as_str), Some("3000"));

        let bootstrap: serde_json::Value =
            serde_json::from_str(merged.get(TAKO_BOOTSTRAP_DATA_ENV).unwrap()).unwrap();
        assert_eq!(bootstrap["token"], "tok");
        assert_eq!(bootstrap["secrets"]["API_KEY"], "secret");
    }
    #[test]
    fn data_mount_preserves_host_identity_and_translates_container_path() {
        let env = HashMap::from([(
            TAKO_APP_DATA_DIR_ENV.into(),
            "/srv/tako/apps/demo/production/data/app".into(),
        )]);
        let options = ContainerOptions {
            data_dir: "/data".into(),
            user: Some(tako_core::container::ContainerUser {
                uid: 1000,
                gid: 1001,
            }),
            ..Default::default()
        };
        let args = build_container_run_args(ContainerRunConfig {
            name: "test",
            image: "test:v1",
            host_port: 40000,
            container_port: 3000,
            env: &env,
            token: "token",
            secrets: &HashMap::new(),
            storages: &HashMap::new(),
            options: &options,
        })
        .unwrap();
        assert!(
            args.contains(
                &"type=bind,src=/srv/tako/apps/demo/production/data/app,dst=/data".into()
            )
        );
        assert!(args.contains(&"keep-id:uid=1000,gid=1001".into()));
        assert!(!args.contains(&"--rm".into()));
        let runtime = build_container_run_env(
            &env,
            "token",
            &HashMap::new(),
            &HashMap::new(),
            3000,
            &options,
        );
        assert_eq!(runtime[TAKO_APP_DATA_DIR_ENV], "/data");
    }

    #[test]
    fn workflow_containers_receive_the_same_data_mount_and_translated_path() {
        let env = HashMap::from([(
            TAKO_APP_DATA_DIR_ENV.into(),
            "/srv/tako/apps/demo/production/data/app".into(),
        )]);
        let options = ContainerOptions::default();
        let args = build_container_workflow_run_args(
            "tako/demo:v1",
            &env,
            "token",
            &HashMap::new(),
            &HashMap::new(),
            &["./worker".to_string()],
            Path::new("/opt/tako/internal.sock"),
            &options,
        )
        .unwrap();
        assert!(args.windows(2).any(|w| {
            w[0] == "--mount"
                && w[1] == "type=bind,src=/srv/tako/apps/demo/production/data/app,dst=/tako/data"
        }));
        assert!(args.contains(&TAKO_APP_DATA_DIR_ENV.to_string()));
        let runtime = build_container_run_env(
            &env,
            "token",
            &HashMap::new(),
            &HashMap::new(),
            DEFAULT_CONTAINER_PORT,
            &options,
        );
        assert_eq!(runtime[TAKO_APP_DATA_DIR_ENV], "/tako/data");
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
            &secrets,
            &HashMap::new(),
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
            token: "internal-token",
            secrets: &secrets,
            storages: &HashMap::new(),
            options: &options,
        })
        .unwrap();
        assert!(args.contains(&"DATABASE_URL".into()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("private-db") || arg.contains("internal-token"))
        );
    }
}
