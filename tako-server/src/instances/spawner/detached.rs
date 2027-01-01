//! Reconnect a server process to the committed HTTP generation. Neither a
//! matching image nor a matching release version proves the bindings match.
use super::*;
use crate::container_runtime::{self, DetachedContainer};

fn adoptable(replica: &DetachedContainer, config: &ProjectConfig) -> bool {
    let valid_id = |value: &str, len| {
        value.len() == len
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    !config.stopped
        && replica.running
        && replica.port != 0
        && !config.http_generation.is_empty()
        && replica.fingerprint == config.http_generation
        && replica.version == config.version
        && valid_id(&replica.instance_id, 8)
        && (!config.container_options.sdk
            || replica
                .token
                .as_deref()
                .is_some_and(|token| valid_id(token, 32)))
}

pub(super) enum Predecessor {
    Http {
        instance: String,
        container: String,
    },
    Compose {
        revision: u64,
        containers: tako_compose::RetiredContainers,
    },
}

impl Spawner {
    pub(crate) fn begin_recovery(&self, apps: impl IntoIterator<Item = String>) {
        self.predecessors
            .lock()
            .extend(apps.into_iter().map(|app| (app, Vec::new())));
    }

    pub(crate) fn restoring(&self, name: &str) -> bool {
        self.predecessors.lock().contains_key(name)
    }

    pub(crate) fn cancel_recovery(&self, name: &str) {
        self.predecessors.lock().remove(name);
    }

    fn defer_removal(&self, app: &Project, replica: &DetachedContainer) -> bool {
        let mut guard = self.predecessors.lock();
        let Some(pending) = guard.get_mut(&app.name()) else {
            return false;
        };
        if !replica.running {
            return false;
        }
        pending.push(Predecessor::Http {
            instance: replica.instance_id.clone(),
            container: replica.id.clone(),
        });
        true
    }

    pub(super) fn defer_compose_removal(
        &self,
        app: &Project,
        rollout: &tako_compose::Rollout,
    ) -> bool {
        let mut guard = self.predecessors.lock();
        let Some(pending) = guard.get_mut(&app.name()) else {
            return false;
        };
        let containers = rollout.predecessors();
        if !containers.is_empty() {
            pending.push(Predecessor::Compose {
                revision: app.config_revision(),
                containers,
            });
        }
        true
    }

    /// Only reap exact IDs found while holding the exclusive startup lease.
    /// Never rescan by project after another deployment could have started.
    pub(crate) fn finish_project_recovery(
        &self,
        app: &Arc<Project>,
        lock: &Arc<tokio::sync::Mutex<()>>,
        progress: &crate::proxy_feed::Progress,
    ) {
        let name = app.name();
        let retired = self.predecessors.lock().remove(&name).unwrap_or_default();
        // Failed inventory or readiness leaves the previous generation
        // serving. The next attempt will take a fresh inventory.
        if app.startup_retry.lock().is_some() {
            return;
        }
        for old in retired {
            let name = name.clone();
            let app = app.clone();
            let lock = lock.clone();
            let progress = progress.clone();
            tokio::spawn(async move {
                match old {
                    Predecessor::Http {
                        instance,
                        container,
                    } => {
                        if progress
                            .detached_idle(&(name.clone(), instance))
                            .await
                            .is_ok()
                            && let Err(error) =
                                container_runtime::remove_container(&container).await
                        {
                            tracing::warn!(%error, project = %name, "Could not remove retired HTTP replica");
                        }
                    }
                    Predecessor::Compose {
                        revision,
                        containers,
                    } => {
                        if progress.detached_project_idle(&name, &app).await.is_err() {
                            return;
                        }
                        let _guard = lock.lock().await;
                        // A subsequent rollout could adopt one of these IDs. Its
                        // plan is now responsible for selecting and retiring them.
                        if app.config_revision() != revision {
                            return;
                        }
                        if let Err(error) = containers.remove().await {
                            tracing::warn!(%error, project = %name, "Could not finish Compose retirement");
                        }
                    }
                }
            });
        }
    }

    pub(super) async fn attach_http(
        app: &Project,
        instance: &Arc<Instance>,
        container: &DetachedContainer,
        owned: bool,
    ) {
        // Attach the wait guard before awaiting anything that could cancel
        // startup. The rollout can then remove this exact candidate.
        instance.attach_container(container, owned);
        app.set_instance_state(instance, InstanceState::Starting);
        match container_runtime::logs(&container.id).await {
            Ok(child) => instance.follow_container_logs(child),
            Err(error) => {
                tracing::warn!(%error, id = %container.id, "Could not follow container logs")
            }
        }
    }

    pub(in crate::instances) async fn adopt_http(
        &self,
        app: &Project,
        config: &ProjectConfig,
        cold_start: bool,
    ) -> Result<(), InstanceError> {
        let Some(data) = config.env_vars.get(crate::release::TAKO_APP_DATA_DIR_ENV) else {
            return Err(InstanceError::HealthCheckFailed(
                "Missing HTTP application data path".into(),
            ));
        };
        let replicas = container_runtime::http_containers(data)
            .await
            .map_err(InstanceError::HealthCheckFailed)?;
        self.adopt_replicas(app, config, cold_start, replicas).await
    }

    async fn adopt_replicas(
        &self,
        app: &Project,
        config: &ProjectConfig,
        cold_start: bool,
        replicas: Vec<DetachedContainer>,
    ) -> Result<(), InstanceError> {
        let mut accepted = app.get_instances().len();
        let limit = super::super::effective_instance_limit(config.max_instances) as usize;
        for replica in replicas {
            let attached = app.get_instance(&replica.instance_id);
            if attached
                .as_ref()
                .is_some_and(|instance| instance.observes_http_container(&replica.id))
            {
                continue;
            }
            // Only an exclusive recovery may discard abandoned candidates.
            if !adoptable(&replica, config) || accepted >= limit || attached.is_some() {
                if cold_start && !config.observe_http && !self.defer_removal(app, &replica) {
                    container_runtime::remove_container(&replica.id)
                        .await
                        .map_err(InstanceError::StopError)?;
                }
                continue;
            }
            let instance = app.adopt_http_instance(&replica.instance_id, replica.token.clone());
            instance.set_sdk_health(config.container_options.sdk);
            instance.set_health_probe(
                config.health_check_host.clone(),
                config.health_check_path.clone(),
            );
            // Keep ownership provisional until the original token authenticates
            // the HTTP listener. Failed takeover must leave the old server live.
            Self::attach_http(app, &instance, &replica, false).await;
            let health = timeout(
                config.startup_timeout,
                wait_for_container_health(app, instance.clone(), config),
            )
            .await;
            if matches!(health, Ok(Ok(()))) {
                instance.own_http_container(!config.observe_http);
                instance.finish_startup_output();
                crate::metrics::set_instance_health(&app.name(), &instance.id, true);
                accepted += 1;
            } else {
                tracing::warn!(id = %replica.id, "Could not confirm HTTP readiness during adoption");
                instance.own_http_container(
                    cold_start && !config.observe_http && !self.defer_removal(app, &replica),
                );
                instance.kill().await.map_err(InstanceError::StopError)?;
                app.remove_instance(&instance.id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn committed() -> (ProjectConfig, DetachedContainer) {
        let mut cfg = ProjectConfig {
            name: "demo".into(),
            version: "v1".into(),
            http_generation: "committed".into(),
            ..Default::default()
        };
        cfg.container_options.sdk = true;
        let replica = DetachedContainer {
            // Invalid engine ID prevents spawning an OCI runtime client in the test.
            id: String::new(),
            instance_id: "iD_-1234".into(),
            version: cfg.version.clone(),
            fingerprint: cfg.http_generation.clone(),
            port: 3500,
            pid: 42,
            uptime: Duration::from_secs(70),
            running: true,
            token: Some("a".repeat(32)),
        };
        (cfg, replica)
    }

    #[tokio::test]
    async fn recovery_keeps_the_previous_generation_until_proxy_cutover() {
        let (config, app, _, _listener) = awaiting_sdk().await;
        let (_, mut replica) = committed();
        replica.fingerprint = "previous".into();
        replica.id = "original".into();
        let spawner = Spawner::new();
        spawner.begin_recovery([app.name()]);
        spawner
            .adopt_replicas(&app, &config, true, vec![replica])
            .await
            .unwrap();
        let pending = spawner.predecessors.lock().remove(&app.name()).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(
            matches!(&pending[0], Predecessor::Http { container, .. } if container == "original")
        );
    }

    #[test]
    fn adopt_only_running_replicas_from_the_committed_generation() {
        let (mut config, mut replica) = committed();
        assert!(adoptable(&replica, &config));
        config.stopped = true;
        assert!(!adoptable(&replica, &config));
        config.stopped = false;
        replica.fingerprint = "uncommitted-same-version".into();
        assert!(!adoptable(&replica, &config));
        replica.fingerprint = config.http_generation.clone();
        replica.running = false;
        assert!(!adoptable(&replica, &config));
        replica.running = true;
        replica.port = 0;
        assert!(!adoptable(&replica, &config));
        replica.port = 3500;
        replica.token = None;
        assert!(!adoptable(&replica, &config));
        config.container_options.sdk = false;
        assert!(adoptable(&replica, &config));
        replica.instance_id.clear();
        assert!(!adoptable(&replica, &config));
    }

    async fn awaiting_sdk() -> (
        ProjectConfig,
        Project,
        Arc<Instance>,
        tokio::net::TcpListener,
    ) {
        let (mut config, mut replica) = committed();
        config.apply_internal_defaults();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        replica.port = listener.local_addr().unwrap().port();
        let (tx, _) = tokio::sync::mpsc::channel(2);
        let app = Project::new(
            config.clone(),
            tx,
            crate::instances::logger::noop_log_handle(),
        );
        let instance = app.adopt_http_instance(&replica.instance_id, replica.token.clone());
        instance.attach_container(&replica, false);
        (config, app, instance, listener)
    }

    #[tokio::test]
    async fn startup_interrupts_blocked_probe_on_exit_removal_or_drain() {
        use std::os::unix::process::ExitStatusExt;
        for event in ["exit", "removal", "drain"] {
            let (config, app, instance, listener) = awaiting_sdk().await;
            let spawner = Spawner::new();
            let wait = spawner.wait_for_new_container(&app, instance.clone(), &config);
            tokio::pin!(wait);
            let (_stalled, _) = tokio::select! {
                result = &mut wait => panic!("unexpected startup result: {result:?}"),
                accepted = listener.accept() => accepted.unwrap(),
            };
            match event {
                "exit" => instance.note_exit(std::process::ExitStatus::from_raw(17 << 8)),
                "removal" => {
                    app.remove_instance(&instance.id);
                }
                _ => spawner.readiness.suspend(),
            }
            // No pending read timeout or retry interval should be required.
            let std::task::Poll::Ready(Err(error)) = futures_util::poll!(&mut wait) else {
                panic!("startup failed to wake immediately on {event}");
            };
            assert!(error.to_string().contains(if event == "exit" {
                "exit code 17"
            } else {
                "cancelled"
            }));
            assert_eq!(app.healthy_instance_count(), 0);
        }
    }

    #[tokio::test]
    async fn sdk_startup_retries_stale_responses_and_measures_detection_delay() {
        measure_sdk_delay(false).await;
    }

    #[tokio::test]
    #[ignore = "serial timing comparison for benchmarks/runtime"]
    async fn compare_sdk_detection() {
        for sample in 0..50 {
            for fixed in [sample % 2 == 0, sample % 2 != 0] {
                let (lag, attempts) = measure_sdk_delay(fixed).await;
                let mode = if fixed { "fixed" } else { "adaptive" };
                println!("SDK {sample},{mode},{},{attempts}", lag.as_nanos());
            }
        }
    }

    async fn measure_sdk_delay(fixed: bool) -> (Duration, usize) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::time::Instant;

        let (config, app, instance, listener) = awaiting_sdk().await;
        let spawner = Spawner::new();
        let startup = async {
            if !fixed {
                return spawner
                    .wait_for_new_container(&app, instance.clone(), &config)
                    .await;
            }
            // Same authenticated probe and 100 ms retry used before ef0107dc.
            // This is a timing control with a live, stationary instance.
            loop {
                assert!(instance.is_alive().await);
                if probe_endpoint_tcp(
                    instance.endpoint().unwrap(),
                    &config.health_check_path,
                    &config.health_check_host,
                    instance.health_token(),
                    Duration::from_millis(500),
                )
                .await
                .unwrap_or(false)
                {
                    assert!(app.set_instance_health_state(&instance, InstanceState::Healthy));
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let server = async {
            let mut attempts = 0;
            let ready_at = Instant::now() + Duration::from_millis(8);
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = tokio::io::BufReader::new(&mut socket).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                }
                attempts += 1;
                let ready = attempts > 1 && Instant::now() >= ready_at;
                let token = if ready {
                    instance.internal_token()
                } else {
                    "stale"
                };
                socket
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nX-Tako-Internal-Token: {token}\r\n\r\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                if ready {
                    break (ready_at, attempts);
                }
            }
        };
        let (result, (ready_at, attempts)) = timeout(Duration::from_secs(3), async {
            tokio::join!(startup, server)
        })
        .await
        .unwrap();
        result.unwrap();
        let lag = ready_at.elapsed();
        assert!(attempts >= 2);
        assert_eq!(app.healthy_instance_count(), 1);
        (lag, attempts)
    }

    #[tokio::test]
    async fn handover_keeps_replica_identity_and_relinquishes_removal() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (mut config, mut replica) = committed();
        config.apply_internal_defaults();
        config.startup_timeout = Duration::from_secs(3);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        replica.port = port;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = tokio::io::BufReader::new(&mut socket).lines();
            let token = format!("X-Tako-Internal-Token: {}", "a".repeat(32));
            let mut authenticated = false;
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                authenticated |= line == token;
            }
            assert!(authenticated);
            socket
                .write_all(format!("HTTP/1.1 200 OK\r\n{token}\r\n\r\n").as_bytes())
                .await
                .unwrap();
        });
        let (tx, _) = tokio::sync::mpsc::channel(2);
        let app = Project::new(
            config.clone(),
            tx,
            crate::instances::logger::noop_log_handle(),
        );
        Spawner::new()
            .adopt_replicas(&app, &config, false, vec![replica])
            .await
            .unwrap();
        server.await.unwrap();
        let instance = app.get_instance("iD_-1234").unwrap();
        assert_eq!(app.healthy_instance_count(), 1);
        assert_eq!(instance.internal_token(), "a".repeat(32));
        assert_eq!(instance.pid(), Some(42));
        assert_eq!(instance.port(), Some(port));
        assert!(instance.uptime() >= Duration::from_secs(70));
        // Losing the wait or logs client isn't a container exit.
        tokio::task::yield_now().await;
        assert!(instance.is_alive().await);
        instance.detach_containers();
        instance.kill().await.unwrap();
        assert!(!instance.is_alive().await);
    }
}
