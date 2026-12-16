//! A Docker preview gets the same install as an OCI activation. Only the
//! package cache survives teardown. Docker excludes that mount from commit.
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tako_compose::{docker_command, engine_output};
use tako_core::container::{INSTALL_CACHE_ENV, image_install};
use tokio::process::Command;

use super::{BuildAdapter, TakoToml};

pub(super) struct Image {
    pub reference: String,
    pub command: Vec<String>,
    pub temporary: bool,
}

async fn inspect(image: &str, allow_pull: bool) -> Result<Value, String> {
    let inspect = || {
        let mut command = docker_command();
        command.args(["image", "inspect", "--format", "{{json .}}", image]);
        engine_output(command, Duration::from_secs(30))
    };
    let bytes = match inspect().await {
        Err(_) if allow_pull => {
            let mut pull = docker_command();
            pull.args(["pull", image]);
            engine_output(pull, Duration::from_secs(900)).await?;
            inspect().await?
        }
        result => result?,
    };
    serde_json::from_slice(&bytes).map_err(|_| "Invalid Docker image metadata".into())
}

pub(super) async fn prepare(
    project: &Path,
    config: &TakoToml,
    runtime: BuildAdapter,
    reference: &str,
    name: &str,
    up: &mut Command,
) -> Result<Image, String> {
    let metadata = inspect(reference, config.image.is_some()).await?;
    let id = metadata["Id"].as_str().ok_or("Missing Docker image ID")?;
    tako_compose::image_bundle::validate_image_id(id)?;
    let install = match super::super::install_override(config, runtime) {
        Some(argv) => argv,
        None => image_install(&metadata)?,
    };
    let options = &config.container_options;
    let Some((program, args)) = install.split_first() else {
        return Ok(Image {
            reference: id.into(),
            command: options.command.clone(),
            temporary: false,
        });
    };

    // Commit inherits the install command and cache variables. Reconstruct
    // the original launch argv literally, preserving any configured overrides.
    let config_list = |key: &str| -> Result<Vec<String>, String> {
        serde_json::from_value::<Option<Vec<String>>>(metadata["Config"][key].clone())
            .map(Option::unwrap_or_default)
            .map_err(|_| format!("Invalid Docker image {key}"))
    };
    let mut command = Vec::new();
    if options.entrypoint.is_none() {
        up.arg("--entrypoint=");
        command = config_list("Entrypoint")?;
        if options.command.is_empty() {
            command.extend(config_list("Cmd")?);
        }
        if command.is_empty() && options.command.is_empty() {
            return Err("The preview image has no startup command".into());
        }
    }
    command.extend_from_slice(&options.command);
    let original = config_list("Env")?;
    for (key, _) in INSTALL_CACHE_ENV {
        // Docker removes a bare key when it is absent from the client env.
        let value = original
            .iter()
            .find(|v| v.split_once('=').is_some_and(|(name, _)| name == key));
        up.env_remove(key)
            .arg("--env")
            .arg(value.map_or(key, String::as_str));
    }

    let user = options
        .user
        .as_ref()
        .map(|u| format!("{}:{}", u.uid, u.gid))
        .or_else(|| metadata["Config"]["User"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let cache = Sha256::new()
        .chain_update(project.as_os_str().as_encoded_bytes())
        .chain_update([0])
        .chain_update(&user)
        .finalize();
    let mount = format!(
        "type=volume,src=tako-preview-cache-{},dst=/tako/cache,volume-nocopy",
        hex::encode(cache)
    );
    if !matches!(user.as_str(), "" | "0" | "0:0" | "root" | "root:root") {
        // A new Docker volume belongs to root. Change only the mount root,
        // without following links or traversing any downloaded package data.
        let init_name = format!("{name}-cache");
        let mut init = docker_command();
        init.args([
            "run",
            "--name",
            &init_name,
            "--pull=never",
            "--network=none",
            "--no-healthcheck",
            "--read-only",
            "--cap-drop=ALL",
            "--cap-add=CHOWN",
            "--user=0:0",
            "--mount",
            &mount,
            "--entrypoint=chown",
            id,
            "--",
            &user,
            "/tako/cache",
        ]);
        let result = engine_output(init, Duration::from_secs(30))
            .await
            .map(|_| ());
        remove_container(&init_name, result).await?;
    }

    let installer = format!("{name}-install");
    let prepared = format!("{name}:prepared");
    let mut run = docker_command();
    run.args([
        "run",
        "--no-healthcheck",
        "--name",
        &installer,
        "--pull=never",
        "--mount",
        &mount,
        "--entrypoint",
        program,
    ]);
    if let Some(user) = &options.user {
        run.arg("--user").arg(format!("{}:{}", user.uid, user.gid));
    }
    for (key, value) in INSTALL_CACHE_ENV {
        run.arg("--env").arg(format!("{key}={value}"));
    }
    run.arg(id).args(args);
    let result = async {
        engine_output(run, Duration::from_secs(900))
            .await
            .map_err(|error| format!("Preview install failed: {error}"))?;
        let mut commit = docker_command();
        commit.args(["commit", &installer, &prepared]);
        engine_output(commit, Duration::from_secs(300)).await?;
        Ok(())
    }
    .await;

    if let Err(error) = remove_container(&installer, result).await {
        return Err(super::failed_build_error(&prepared, error).await);
    }
    Ok(Image {
        reference: prepared,
        command,
        temporary: true,
    })
}

async fn remove_container(name: &str, result: Result<(), String>) -> Result<(), String> {
    let mut remove = docker_command();
    remove.args(["rm", "--force", "--volumes", name]);
    super::cleanup(remove, name, result).await
}
