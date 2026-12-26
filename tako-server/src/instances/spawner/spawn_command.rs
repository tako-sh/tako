use super::super::{Instance, ProjectConfig};
use crate::container_runtime::{
    ContainerRunConfig, DetachedContainer, build_container_run_env, start_http,
};
use std::collections::HashMap;
#[cfg(all(test, unix))]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(test)]
use std::path::Path;
#[cfg(all(test, unix))]
use tako_spawn::ProcessIsolation;
#[cfg(test)]
use tokio::process::Command;

#[cfg(test)]
pub(super) fn build_instance_env(
    config: &ProjectConfig,
    instance: &Instance,
    internal_socket: Option<&Path>,
) -> HashMap<String, String> {
    let mut env = config.env_vars.clone();

    let app_name = config.deployment_id();
    tako_core::instance_env::TakoRuntimeEnv {
        app_name: &app_name,
        internal_socket,
    }
    .apply(&mut env);

    env.remove("TAKO_BOOTSTRAP_DATA");
    env.insert("TAKO_INSTANCE_ID".to_string(), instance.id.clone());
    env.insert(
        tako_core::container::TAKO_RELEASE_ROLE.into(),
        "http".into(),
    );

    env.entry("NODE_ENV".to_string())
        .or_insert_with(|| "production".to_string());

    env
}

pub(super) fn build_container_env(
    config: &ProjectConfig,
    container_port: u16,
) -> HashMap<String, String> {
    let mut env = config.env_vars.clone();
    env.insert("TAKO_APP_NAME".to_string(), config.deployment_id());
    env.insert("HOST".to_string(), "0.0.0.0".to_string());
    env.insert("PORT".to_string(), container_port.to_string());
    env.entry("NODE_ENV".to_string())
        .or_insert_with(|| "production".to_string());
    env
}

#[cfg(unix)]
#[cfg(test)]
fn create_fd_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = std::io::pipe()?;
    Ok((read.into(), write.into()))
}

#[cfg(test)]
fn build_child_command(
    config: &ProjectConfig,
    env: &HashMap<String, String>,
    #[cfg(unix)] isolation: ProcessIsolation,
    readiness_fd: Option<RawFd>,
) -> std::io::Result<Command> {
    let mut child_cmd = Command::new(&config.command[0]);
    child_cmd.args(&config.command[1..]);

    child_cmd.current_dir(&config.path).env_clear();
    for key in ["PATH", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            child_cmd.env(key, value);
        }
    }
    child_cmd
        .envs(env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    // Pass internal runtime ABI pipes to the child.
    #[cfg(unix)]
    unsafe {
        child_cmd.pre_exec(move || {
            if let Some(fd) = readiness_fd {
                tako_spawn::inherit_fd(fd, 4)?;
            } else {
                libc::close(4);
            }
            tako_spawn::install_process_isolation(&isolation)?;
            Ok(())
        });
    }

    Ok(child_cmd)
}

#[cfg(test)]
pub(super) fn spawn_child_process(
    config: &ProjectConfig,
    env: &HashMap<String, String>,
    #[cfg(unix)] isolation: ProcessIsolation,
    token: &str,
    secrets: &HashMap<String, String>,
) -> std::io::Result<(tokio::process::Child, Option<OwnedFd>)> {
    let mut env = env.clone();
    tako_core::bootstrap::apply(
        &mut env,
        token,
        tako_core::bootstrap::Bindings {
            secrets,
            storages: &config.storages,
            databases: &crate::databases::connections(&config.databases),
            kv: &crate::databases::kv_connections(&config.databases),
        },
    )
    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let (read, write) = create_fd_pipe()?;
    let child = build_child_command(config, &env, isolation, Some(write.as_raw_fd()))?.spawn()?;
    Ok((child, Some(read)))
}

pub(super) async fn spawn_container_process(
    config: &ProjectConfig,
    image: &str,
    container_port: u16,
    host_port: u16,
    env: &HashMap<String, String>,
    instance: &Instance,
    install: Option<&str>,
) -> Result<DetachedContainer, String> {
    let secrets = &config.secrets;
    let name = format!(
        "tako-{}-{}",
        config.deployment_id().replace('/', "-"),
        instance.id
    );
    let run = ContainerRunConfig {
        name: &name,
        image,
        install,
        host_port,
        container_port,
        env,
        secrets,
        socket_dir: config.sdk_socket_dir.as_deref(),
        options: &config.container_options,
    };
    let vars = build_container_run_env(
        env,
        instance.internal_token(),
        tako_core::bootstrap::Bindings {
            secrets,
            storages: &config.storages,
            databases: &crate::databases::container_connections(&config.databases),
            kv: &crate::databases::kv_connections(&config.databases),
        },
        container_port,
        &config.container_options,
    )?;
    start_http(
        run,
        &vars,
        &instance.id,
        &config.version,
        &config.http_generation,
    )
    .await
}
