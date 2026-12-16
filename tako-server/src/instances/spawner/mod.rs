//! Instance spawner - spawns and monitors app processes

#[cfg(test)]
mod bootstrap;
mod compose;
mod detached;
mod health_probe;
mod readiness;
mod spawn_command;

use super::{App, AppConfig, AppLaunch, Instance, InstanceError, InstanceEvent, InstanceState};
use health_probe::probe_endpoint_tcp;
#[cfg(test)]
use readiness::wait_for_ready;
use readiness::{startup_exit_detail, startup_timeout_detail};
use spawn_command::{build_container_env, spawn_container_process};
#[cfg(test)]
use spawn_command::{build_instance_env, spawn_child_process};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

/// Spawns and monitors app instances
pub struct Spawner {
    /// Server data directory used to derive app cgroup paths.
    data_dir: PathBuf,
    pub(crate) readiness: tako_compose::ReadinessGate,
}

impl Spawner {
    pub fn new() -> Self {
        Self {
            data_dir: PathBuf::new(),
            readiness: tako_compose::ReadinessGate::default(),
        }
    }

    pub fn with_data_dir(mut self, path: PathBuf) -> Self {
        self.data_dir = path;
        self
    }
}

impl Spawner {
    /// Spawn a new instance
    pub async fn spawn(&self, app: &App, instance: Arc<Instance>) -> Result<(), InstanceError> {
        let config = app.config.read().clone();
        self.spawn_with_config(app, instance, &config).await
    }

    pub(super) async fn spawn_with_config(
        &self,
        app: &App,
        instance: Arc<Instance>,
        config: &AppConfig,
    ) -> Result<(), InstanceError> {
        instance.set_health_probe(
            config.health_check_host.clone(),
            config.health_check_path.clone(),
        );
        if config.compose.is_some() {
            return Err(InstanceError::HealthCheckFailed(
                "Compose instances must be started by stack reconciliation".into(),
            ));
        }
        if let AppLaunch::Container { image, port } = config.launch.clone() {
            if config.observe_http {
                return Err(InstanceError::HealthCheckFailed(
                    "Standby cannot launch HTTP replicas".into(),
                ));
            }
            return self
                .spawn_container(app, instance, config, image, port)
                .await;
        }

        #[cfg(test)]
        if !config.command.is_empty() {
            return self.spawn_test_process(app, instance, config).await;
        }
        Err(InstanceError::HealthCheckFailed(
            "Missing release image".into(),
        ))
    }

    #[cfg(test)]
    async fn spawn_test_process(
        &self,
        app: &App,
        instance: Arc<Instance>,
        config: &AppConfig,
    ) -> Result<(), InstanceError> {
        let app_name = config.deployment_id();
        let instance_id = instance.id.clone();

        tracing::info!(
            app = %app_name,
            instance = %instance_id,
            "Spawning instance"
        );

        let socket = tako_workflows::internal_socket_path(&self.data_dir);
        let env = build_instance_env(config, &instance, Some(&socket));

        #[cfg(unix)]
        let isolation = crate::isolation::app_process_isolation(&self.data_dir, &app_name)
            .map_err(|error| InstanceError::SpawnError(std::io::Error::other(error)))?;

        let (child, readiness_fd, bootstrap) = spawn_child_process(
            config,
            &env,
            #[cfg(unix)]
            isolation,
            instance.internal_token(),
            &config.secrets,
        )
        .map_err(InstanceError::SpawnError)?;

        instance.set_process(child);
        // Read output from the start: a pipe that fills before readiness would
        // block the app until its startup timeout.
        instance.drain_pipes_keeping_startup_output();
        app.set_instance_state(&instance, InstanceState::Starting);

        // Notify about start
        let _ = app
            .instance_tx
            .send(InstanceEvent::Started {
                app: app_name.clone(),
                instance_id: instance_id.clone(),
            })
            .await;

        // Bootstrap backpressure and fd-4 readiness share one startup deadline.
        // An app may read its bootstrap only when first needed (the Rust SDK
        // reads it on first use, often in a request handler), so readiness
        // does not wait for the whole payload; what is left is written once
        // the app reads it.
        let mut write = Box::pin(bootstrap.write());
        let mut written = false;
        let started = timeout(config.startup_timeout, async {
            let ready = wait_for_ready(instance.clone(), readiness_fd);
            tokio::pin!(ready);
            loop {
                tokio::select! {
                    result = &mut write, if !written => {
                        // A fast exit can close fd 3 before the readiness reader
                        // reports the exit and captures the startup output.
                        if let Err(error) = result
                            && error.kind() != std::io::ErrorKind::BrokenPipe
                        {
                            return Err(InstanceError::SpawnError(error));
                        }
                        written = true;
                    }
                    result = &mut ready => return result,
                }
            }
        })
        .await;
        if matches!(started, Ok(Ok(()))) && !written {
            let (app_name, instance_id) = (app_name.clone(), instance_id.clone());
            tokio::spawn(async move {
                if let Err(error) = write.await {
                    tracing::debug!(app = %app_name, instance = %instance_id, %error, "Instance stopped before reading its bootstrap");
                }
            });
        }
        match started {
            Ok(Ok(())) => {
                app.set_instance_state(&instance, InstanceState::Healthy);

                instance.finish_startup_output();

                tracing::info!(
                    app = %app_name,
                    instance = %instance_id,
                    "Instance is healthy"
                );

                let _ = app
                    .instance_tx
                    .send(InstanceEvent::Ready {
                        app: app_name,
                        instance_id,
                    })
                    .await;

                Ok(())
            }
            Ok(Err(e)) => {
                app.set_instance_state(&instance, InstanceState::Unhealthy);
                let _ = instance.kill().await;
                Err(e)
            }
            Err(_) => {
                app.set_instance_state(&instance, InstanceState::Unhealthy);
                let detail = startup_timeout_detail(instance.clone(), config.startup_timeout).await;
                let _ = instance.kill().await;
                Err(InstanceError::StartupTimeoutWithDetail(detail))
            }
        }
    }

    async fn spawn_container(
        &self,
        app: &App,
        instance: Arc<Instance>,
        config: &AppConfig,
        image: String,
        container_port: u16,
    ) -> Result<(), InstanceError> {
        if self.readiness.suspended() {
            return Err(readiness_cancelled());
        }
        let app_name = config.deployment_id();
        let install = crate::container_runtime::ensure_release_image(
            &self.data_dir,
            &app_name,
            &config.version,
            &image,
            config.install_key.as_deref(),
        )
        .await
        .map_err(|error| InstanceError::SpawnError(std::io::Error::other(error)))?;
        let instance_id = instance.id.clone();
        let host_port = allocate_loopback_port().map_err(InstanceError::SpawnError)?;
        let mut env = build_container_env(config, container_port);
        env.insert("TAKO_INSTANCE_ID".into(), instance.id.clone());
        env.insert(
            tako_core::container::TAKO_RELEASE_ROLE.into(),
            "http".into(),
        );
        instance.set_sdk_health(config.container_options.sdk);
        let container = spawn_container_process(
            config,
            &image,
            container_port,
            host_port,
            &env,
            &instance,
            install.as_deref(),
        )
        .await
        .map_err(|error| InstanceError::SpawnError(std::io::Error::other(error)))?;

        Self::attach_http(app, &instance, &container, true).await;

        let _ = app
            .instance_tx
            .send(InstanceEvent::Started {
                app: app_name.clone(),
                instance_id: instance_id.clone(),
            })
            .await;

        match timeout(
            config.startup_timeout,
            self.wait_for_new_container(app, instance.clone(), config),
        )
        .await
        {
            Ok(Ok(())) => {
                instance.finish_startup_output();
                let _ = app
                    .instance_tx
                    .send(InstanceEvent::Ready {
                        app: app_name,
                        instance_id,
                    })
                    .await;
                Ok(())
            }
            Ok(Err(error)) => {
                app.set_instance_state(&instance, InstanceState::Unhealthy);
                let _ = instance.kill().await;
                Err(error)
            }
            Err(_) => {
                app.set_instance_state(&instance, InstanceState::Unhealthy);
                let detail = startup_timeout_detail(instance.clone(), config.startup_timeout).await;
                let _ = instance.kill().await;
                Err(InstanceError::StartupTimeoutWithDetail(detail))
            }
        }
    }

    // Cancellation of a fresh launch rolls back its candidate. Adoption of
    // an existing healthy generation remains independent of local retirement.
    async fn wait_for_new_container(
        &self,
        app: &App,
        instance: Arc<Instance>,
        config: &AppConfig,
    ) -> Result<(), InstanceError> {
        tokio::select! {
            biased;
            _ = self.readiness.cancelled() => Err(readiness_cancelled()),
            result = wait_for_container_health(app, instance, config) => result,
        }
    }

    #[cfg(test)]
    /// Run health check on an instance
    pub async fn health_check(&self, app: &App, instance: &Instance) -> bool {
        let (health_check_path, health_check_host) = {
            let config = app.config.read();
            (
                config.health_check_path.clone(),
                config.health_check_host.clone(),
            )
        };

        self.probe_health(
            instance,
            &health_check_path,
            &health_check_host,
            Duration::from_secs(5),
        )
        .await
    }

    #[cfg(test)]
    async fn probe_health(
        &self,
        instance: &Instance,
        health_check_path: &str,
        health_check_host: &str,
        probe_timeout: Duration,
    ) -> bool {
        if let Some(healthy) = instance.container_healthy(probe_timeout).await {
            return healthy;
        }
        let Some(endpoint) = instance.endpoint() else {
            return false;
        };
        matches!(
            probe_endpoint_tcp(
                endpoint,
                health_check_path,
                health_check_host,
                instance.health_token(),
                probe_timeout,
            )
            .await,
            Ok(true)
        )
    }
}

fn allocate_loopback_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn readiness_cancelled() -> InstanceError {
    InstanceError::HealthCheckFailed("Instance startup cancelled".into())
}

async fn wait_for_container_health(
    app: &App,
    instance: Arc<Instance>,
    config: &AppConfig,
) -> Result<(), InstanceError> {
    let mut retry = tako_compose::ReadinessBackoff::new(Duration::from_millis(64));
    loop {
        let changed = instance.lifecycle_changed();
        if instance.stopping() || instance.state() != InstanceState::Starting {
            return Err(readiness_cancelled());
        }
        if !instance.is_alive().await {
            return Err(InstanceError::HealthCheckFailed(
                startup_exit_detail(instance.clone()).await,
            ));
        }
        // A detached container can exit while HTTP is blocked, or the operator
        // can withdraw the replica during backoff. Interrupt both immediately.
        let check = async {
            let healthy = if let Some(healthy) =
                instance.container_healthy(Duration::from_millis(500)).await
            {
                healthy
            } else {
                probe_endpoint_tcp(
                    instance.endpoint().ok_or_else(|| {
                        InstanceError::HealthCheckFailed("missing endpoint".into())
                    })?,
                    &config.health_check_path,
                    &config.health_check_host,
                    instance.health_token(),
                    Duration::from_millis(500),
                )
                .await
                .unwrap_or(false)
            };
            if !healthy {
                tokio::time::sleep(retry.next_delay()).await;
            }
            Ok::<bool, InstanceError>(healthy)
        };
        tokio::select! {
            biased;
            _ = changed => continue,
            result = check => if !result? { continue; },
        }
        if !instance.is_alive().await {
            return Err(InstanceError::HealthCheckFailed(
                startup_exit_detail(instance).await,
            ));
        }
        if !app.set_instance_health_state(&instance, InstanceState::Healthy) {
            return Err(readiness_cancelled());
        }
        return Ok(());
    }
}

impl Default for Spawner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
