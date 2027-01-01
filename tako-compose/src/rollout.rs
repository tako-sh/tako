use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use crate::engine::inspect_container;
use crate::plan::Plan;
use crate::{ComposeRuntime, DependencyCondition, ServiceContainer, UpdateOrder};

/// Probe immediately, then back off between failed attempts. Engine inspections
/// are substantially heavier than loopback HTTP, so callers choose the ceiling.
pub struct ReadinessBackoff {
    delay: Duration,
    ceiling: Duration,
}

impl ReadinessBackoff {
    pub fn new(ceiling: Duration) -> Self {
        Self {
            delay: Duration::from_millis(1),
            ceiling: ceiling.max(Duration::from_millis(1)),
        }
    }

    pub fn next_delay(&mut self) -> Duration {
        let current = self.delay;
        self.delay = current.saturating_mul(2).min(self.ceiling);
        current
    }
}

/// Shared by one server's production launches. Cancellation interrupts only
/// readiness checks, leaving container creation, rollback and cleanup intact.
#[derive(Clone)]
pub struct ReadinessGate(tokio::sync::watch::Sender<bool>);

impl Default for ReadinessGate {
    fn default() -> Self {
        Self(tokio::sync::watch::Sender::new(false))
    }
}

impl ReadinessGate {
    pub fn suspend(&self) {
        self.0.send_replace(true);
    }

    pub fn resume(&self) {
        self.0.send_replace(false);
    }

    pub fn suspended(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let mut state = self.0.subscribe();
        let _ = state.wait_for(|suspended| *suspended).await;
    }

    async fn check<T>(&self, check: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err("Compose readiness cancelled during server drain".into()),
            result = check => result,
        }
    }
}

/// A pending production update. The caller owns commit/rollback; dropping this
/// value does not delete containers. Durable server state and labels make an
/// interrupted update recoverable without executing asynchronous work in Drop.
pub struct Rollout {
    runtime: ComposeRuntime,
    plan: Plan,
    before: Vec<ServiceContainer>,
    selected: Vec<ServiceContainer>,
    readiness: ReadinessGate,
}

/// A retirement plan limited to exact container IDs already observed.
pub struct RetiredContainers {
    runtime: std::sync::Arc<ComposeRuntime>,
    ids: Vec<String>,
}

impl RetiredContainers {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub async fn remove(self) -> Result<(), String> {
        let mut cleanup = tokio::task::JoinSet::new();
        for id in self.ids {
            let runtime = self.runtime.clone();
            cleanup.spawn(async move { runtime.remove_container(&id).await });
        }
        // Stop grace periods are independent across retired containers.
        let mut errors = Vec::new();
        while let Some(result) = cleanup.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => errors.push(error),
                Err(error) => errors.push(format!("Compose cleanup task failed: {error}")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// The OCI launcher falls back to the image CMD when no arguments or explicit
/// entrypoint are passed. Compose allows an empty command to clear CMD.
fn resolve_empty_command(service: &mut Value, image: &Value) -> Result<(), String> {
    let cleared = service["command"].as_array().is_some_and(Vec::is_empty);
    if cleared && service["entrypoint"].is_null() {
        service["entrypoint"] = image["Config"]["Entrypoint"].clone();
    }
    if (cleared || (service["command"].is_null() && !service["entrypoint"].is_null()))
        && service["entrypoint"][0].as_str().is_none_or(str::is_empty)
    {
        return Err("Clearing the image command leaves no executable entrypoint".into());
    }
    Ok(())
}

impl ComposeRuntime {
    pub async fn begin_rollout(&self) -> Result<Rollout, String> {
        if self.development {
            return Err("Production rollout requested for a development project".into());
        }
        if self.needs_migration()? {
            let archive = self
                .retained_archive
                .as_deref()
                .ok_or("Migrating Compose images requires the retained release archive")?;
            Box::pin(self.prepare(archive)).await?;
        }
        let (mut runtime, images) = self.prepared()?;
        crate::check_runtime().await?;
        if let Some(network) = &runtime.native_network {
            network.ensure_bridge().await?;
        }
        let mut model = runtime.model().await?;
        let services = model["services"]
            .as_object_mut()
            .ok_or("Compose has no services")?;
        if images.keys().ne(services.keys()) {
            return Err("Compose service definitions changed since release preparation".into());
        }
        let mut bundled = runtime.ensure_bundled_images(&images).await?;
        let mut creation_images = BTreeMap::new();
        for (name, service) in services {
            let image = match bundled.remove(name) {
                Some(metadata) => metadata,
                None => {
                    let alias = &images[name];
                    let platform = service["platform"].as_str();
                    let reference = service["image"].as_str().ok_or("Missing private image")?;
                    match crate::inspect_prepared_image(alias, platform).await {
                        Ok(image) => image,
                        Err(_) if crate::digest_pinned(reference) => {
                            let id = runtime.pull_registry_image(reference, platform).await?;
                            let restored = crate::inspect_prepared_image(&id, platform).await?;
                            if runtime.prepared_alias(name, &crate::image_fingerprint(&restored)?)
                                != *alias
                            {
                                return Err(format!(
                                    "Registry image for Compose service '{name}' differs from its prepared fingerprint"
                                ));
                            }
                            crate::tag_prepared_image(&id, alias).await?;
                            restored
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            if runtime.prepared_alias(name, &crate::image_fingerprint(&image)?) != images[name] {
                return Err(format!(
                    "Prepared image for Compose service '{name}' changed after preparation"
                ));
            }
            let id = image["Id"].as_str().ok_or("Prepared image has no ID")?;
            if runtime.is_ingress(name) {
                let port = crate::config::service_port(
                    &runtime.config.services[name],
                    name,
                    service,
                    &image["Config"]["ExposedPorts"],
                )?;
                runtime.ingress_ports.insert(name.clone(), port);
            }
            for target in image["Config"]["Volumes"]
                .as_object()
                .into_iter()
                .flat_map(|v| v.keys())
            {
                // Require exact image VOLUME coverage. A parent mount alone
                // does not express whether the child data should persist.
                let covered = service["volumes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| {
                        v["target"].as_str().is_some_and(|mount| {
                            std::path::Path::new(target) == std::path::Path::new(mount)
                        })
                    })
                    || service["tmpfs"].as_array().into_iter().flatten().any(|v| {
                        v.as_str().is_some_and(|mount| {
                            std::path::Path::new(target)
                                == std::path::Path::new(mount.split(':').next().unwrap_or(mount))
                        })
                    });
                if !covered {
                    return Err(format!(
                        "Compose service '{name}': image volume '{target}' needs an explicit named volume or tmpfs mount to avoid losing data on replacement"
                    ));
                }
            }
            resolve_empty_command(service, &image)
                .map_err(|error| format!("Compose service '{name}': {error}"))?;
            creation_images.insert(name.clone(), id.to_owned());
            service["image"] = Value::String(images[name].clone());
        }
        // Compare stable runtime-content identities, then freeze creation to
        // the exact inspected IDs. Attestation-only rebuilds do not replace
        // healthy services, and later tag updates cannot change a rollout.
        let mut plan = Plan::new(model, &runtime)?;
        for (service, id) in creation_images {
            plan.model["services"][service]["image"] = Value::String(id);
        }
        // Render every service before changing running containers.
        for service in &plan.services {
            let model = plan.container_model(service, 0, &runtime)?;
            let request =
                crate::service_plan::create_request(&runtime, &model, &service.generation(0))?;
            // Validate every service before a stop-first rollout touches live containers.
            #[cfg(target_os = "linux")]
            roka_oci::spec::Spec::try_from(request)?;
            #[cfg(not(target_os = "linux"))]
            drop(request);
        }
        crate::service_plan::validate_resources(&plan.model)?;
        let before = self.containers().await?;
        Ok(Rollout {
            runtime,
            plan,
            before,
            selected: Vec::new(),
            readiness: ReadinessGate::default(),
        })
    }
}

impl Rollout {
    pub fn set_readiness_gate(&mut self, gate: ReadinessGate) {
        self.readiness = gate;
    }

    pub fn containers(&self) -> &[ServiceContainer] {
        &self.selected
    }

    /// Exact predecessors observed while building the plan. A later rollout
    /// can add new containers, which this plan never owns.
    pub fn predecessors(&self) -> RetiredContainers {
        self.retired(&self.before)
    }

    fn retired(&self, inventory: &[ServiceContainer]) -> RetiredContainers {
        let selected: BTreeSet<_> = self.selected.iter().map(|c| c.id.as_str()).collect();
        RetiredContainers {
            runtime: std::sync::Arc::new(self.runtime.clone()),
            ids: inventory
                .iter()
                .filter(|container| !selected.contains(container.id.as_str()))
                .map(|container| container.id.clone())
                .collect(),
        }
    }

    pub fn replicas(&self) -> std::collections::BTreeMap<String, u32> {
        self.plan
            .services
            .iter()
            .map(|s| (s.name.clone(), s.replicas))
            .collect()
    }

    pub fn configured_replicas(&self) -> BTreeMap<String, u32> {
        self.plan
            .services
            .iter()
            .map(|s| (s.name.clone(), s.configured_replicas))
            .collect()
    }

    /// Recover only healthy ingresses belonging to the committed plan.
    /// Do not apply the rollout or start workers during broker election.
    pub fn running_ingresses(&self) -> impl Iterator<Item = &ServiceContainer> {
        self.plan
            .services
            .iter()
            .filter(|s| !s.stopped && self.runtime.is_ingress(&s.name))
            .flat_map(move |service| {
                (0..service.replicas).filter_map(move |slot| {
                    self.before.iter().find(|c| {
                        c.service == service.name
                            && c.slot == slot
                            && c.fingerprint == service.fingerprint
                            && c.healthy()
                    })
                })
            })
    }

    pub fn ingresses(&self) -> impl Iterator<Item = &ServiceContainer> {
        self.selected
            .iter()
            .filter(|c| self.runtime.is_ingress(&c.service))
    }

    pub fn ingress(&self) -> Result<&ServiceContainer, String> {
        let service = self.runtime.config.default_service()?;
        self.selected
            .iter()
            .find(|c| c.service == service)
            .ok_or_else(|| "Compose rollout has no HTTP ingress container".into())
    }

    pub async fn apply(&mut self) -> Result<(), String> {
        self.apply_inner(false).await
    }

    /// Only the first primary after a shutdown can repair the previous
    /// server's port helpers. An observer must leave live peers alone.
    pub async fn restore_after_shutdown(&mut self) -> Result<(), String> {
        self.apply_inner(true).await
    }

    async fn apply_inner(&mut self, cold_start: bool) -> Result<(), String> {
        if !self.selected.is_empty() {
            return Err("A Compose rollout can only be applied once".into());
        }
        for service in &self.plan.services {
            for slot in 0..service.replicas {
                if self.readiness.suspended() {
                    return Err("Compose readiness cancelled during server drain".into());
                }
                let existing = self.runtime.containers().await?;
                let matched = existing.iter().find(|c| {
                    c.service == service.name
                        && c.slot == slot
                        && c.fingerprint == service.fingerprint
                });
                // Explicit operator stops override startup dependencies. Never
                // resume a paused app implicitly or stop its consumers.
                if !matched.is_some_and(|c| c.healthy() || (service.completed && c.completed())) {
                    for (dependency, condition) in &service.dependencies {
                        if self
                            .plan
                            .services
                            .iter()
                            .any(|p| &p.name == dependency && p.stopped)
                        {
                            continue;
                        }
                        for container in self.selected.iter().filter(|c| &c.service == dependency) {
                            self.readiness
                                .check(wait_ready(container, Some(*condition), Duration::ZERO))
                                .await?;
                        }
                    }
                }
                let mut candidate = if let Some(container) = matched {
                    container.clone()
                } else {
                    let model = self.plan.container_model(service, slot, &self.runtime)?;
                    self.runtime
                        .create_container(model, &service.generation(slot))
                        .await?
                };
                // Create first, even for stop-first, so image/configuration errors
                // cannot unnecessarily stop the predecessor.
                if service.order == UpdateOrder::StopFirst
                    && !candidate.healthy()
                    && !(service.completed && candidate.completed())
                {
                    for old in &existing {
                        let same_slot = old.service == service.name && old.slot == slot;
                        let removed_service =
                            !self.plan.services.iter().any(|p| p.name == old.service);
                        let shares_removed_volume = removed_service
                            && !candidate
                                .writable_volumes
                                .is_disjoint(&old.writable_volumes);
                        if old.id != candidate.id && (same_slot || shares_removed_volume) {
                            self.runtime.stop_container(&old.id).await?;
                        }
                    }
                }
                // A helper can fail independently of the container. Only
                // repair a missing listener during cold recovery. A healthy
                // scope retains its ID, start time and published port.
                if cold_start
                    && matched.is_some()
                    && candidate.running()
                    && self.runtime.is_ingress(&candidate.service)
                    && let Some(port) = candidate.port
                    && listener_gone(port).await
                {
                    self.runtime.stop_container(&candidate.id).await?;
                    self.runtime.start_container(&candidate.id).await?;
                } else if !(candidate.running() || (service.completed && candidate.completed())) {
                    self.runtime.start_container(&candidate.id).await?;
                }
                candidate = inspect_container(&candidate.id, false)
                    .await?
                    .ok_or("Compose container disappeared after start")?;
                self.selected.push(candidate);
            }
        }
        // Start consumers according to their declared dependency condition;
        // only then require every service to be ready for the deployment. A
        // service_started dependency must not silently become service_healthy.
        let mut readiness = tokio::task::JoinSet::new();
        for (index, container) in self.selected.iter().enumerate() {
            let service = self
                .plan
                .services
                .iter()
                .find(|s| s.name == container.service)
                .unwrap();
            let condition = service.completed.then_some(DependencyCondition::Completed);
            let was_healthy = self.before.iter().any(|old| {
                old.id == container.id
                    && old.healthy()
                    && old.restart_count == container.restart_count
                    && old.started_at == container.started_at
            });
            let monitor = if was_healthy {
                Duration::ZERO
            } else {
                service.monitor
            };
            let container = container.clone();
            readiness
                .spawn(async move { (index, wait_ready(&container, condition, monitor).await) });
        }
        // Observe replicas concurrently so a service's monitor window does not
        // grow with its desired replica count. Dropping the set cancels probes
        // before the caller rolls back any failed attempt.
        self.readiness
            .check(async {
                while let Some(result) = readiness.join_next().await {
                    let (index, container) =
                        result.map_err(|e| format!("Compose readiness task failed: {e}"))?;
                    self.selected[index] = container?;
                }
                Ok(())
            })
            .await
    }

    /// Roll back only this attempt's changes. Unchanged containers are neither
    /// stopped nor recreated. A partial failure stays visible to the caller.
    pub async fn rollback(&self) -> Result<(), String> {
        let previous: BTreeSet<_> = self.before.iter().map(|c| c.id.as_str()).collect();
        let mut errors = Vec::new();
        for container in self.runtime.containers().await?.into_iter().rev() {
            if !previous.contains(container.id.as_str()) {
                if let Err(error) = self.runtime.remove_container(&container.id).await {
                    errors.push(error);
                }
            } else if self
                .before
                .iter()
                .any(|old| old.id == container.id && !old.running() && old.state != "restarting")
                && let Err(error) = self.runtime.stop_container(&container.id).await
            {
                errors.push(error);
            }
        }
        // Do not restart predecessors while a failed replacement may still be
        // writing their volumes.
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        // Use the predecessors' own dependency graph: the failed release may
        // have renamed or removed services. Restore dependencies before starting
        // a consumer that may exit immediately when its database is not ready.
        let mut remaining: Vec<_> = self
            .before
            .iter()
            .filter(|old| old.running() || old.state == "restarting")
            .collect();
        let mut restored = Vec::new();
        while !remaining.is_empty() {
            let Some(index) = remaining.iter().position(|old| {
                !remaining
                    .iter()
                    .any(|dependency| old.dependencies.contains_key(&dependency.service))
            }) else {
                errors.push("Previous Compose dependency graph contains a cycle".into());
                break;
            };
            let old = remaining.remove(index);
            match self.restore_predecessor(old).await {
                Ok(Some(current)) => restored.push(current),
                Ok(None) => (),
                Err(error) => errors.push(error),
            }
        }
        for container in restored {
            if let Err(error) = wait_ready(&container, None, Duration::from_secs(1)).await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn restore_predecessor(
        &self,
        old: &ServiceContainer,
    ) -> Result<Option<ServiceContainer>, String> {
        let current = inspect_container(&old.id, false).await?.ok_or_else(|| {
            format!(
                "Previous container for '{}' disappeared during rollback",
                old.service
            )
        })?;
        if current.running() {
            return Ok(None);
        }
        for (service, condition) in &old.dependencies {
            // A deliberate stop may have removed this dependency before the
            // attempt. Recovery must preserve that intent just as apply does.
            if self.runtime.stopped_services.contains(service) {
                continue;
            }
            let dependencies: Vec<_> = self
                .before
                .iter()
                .filter(|container| {
                    &container.service == service
                        && (container.running()
                            || container.state == "restarting"
                            || container.completed())
                })
                .collect();
            if dependencies.is_empty() {
                return Err(format!(
                    "Previous dependency '{service}' disappeared during rollback"
                ));
            }
            for dependency in dependencies {
                // Inspect after restoration to establish a fresh start timestamp
                // while preserving the declared started/healthy/completed condition.
                let current = inspect_container(&dependency.id, false)
                    .await?
                    .ok_or_else(|| {
                        format!("Previous dependency '{service}' disappeared during rollback")
                    })?;
                wait_ready(&current, Some(*condition), Duration::ZERO).await?;
            }
        }
        self.runtime.start_container(&old.id).await?;
        inspect_container(&old.id, false)
            .await?
            .ok_or_else(|| "Previous Compose container disappeared after restart".into())
            .map(Some)
    }

    /// Call only after the new release is durable and old HTTP requests drained.
    /// This also reconciles containers left by a terminated server process.
    pub async fn finish(&self) -> Result<(), String> {
        self.retired(&self.runtime.containers().await?)
            .remove()
            .await
    }

    pub fn changes(&self) -> Vec<(String, UpdateOrder)> {
        self.plan
            .services
            .iter()
            .filter(|service| {
                self.before
                    .iter()
                    .any(|c| c.service == service.name && c.slot >= service.replicas)
                    || (0..service.replicas).any(|slot| {
                        !self.before.iter().any(|c| {
                            c.service == service.name
                                && c.slot == slot
                                && c.fingerprint == service.fingerprint
                                && (c.healthy() || (service.completed && c.completed()))
                        })
                    })
            })
            .map(|s| (s.name.clone(), s.order))
            .collect()
    }
}

/// Only a cold primary may act on a missing forwarder. A live TCP listener
/// is independent of application readiness and must survive a handover.
pub async fn listener_gone(port: u16) -> bool {
    // Timeouts and HTTP errors do not establish that the forwarder exited.
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let probe = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port));
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), probe).await,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused
        ) {
            return false;
        }
    }
    true
}

async fn wait_ready(
    container: &ServiceContainer,
    condition: Option<DependencyCondition>,
    monitor: Duration,
) -> Result<ServiceContainer, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(120) + monitor;
    let mut ready_since = None;
    let inspection_interval = Duration::from_millis(200);
    let mut retry = ReadinessBackoff::new(inspection_interval);
    loop {
        let current = inspect_container(&container.id, false)
            .await?
            .ok_or_else(|| format!("Compose service '{}' disappeared", container.service))?;
        // A fast restart can happen entirely between polls. Lifecycle metadata
        // must also stay stable, even when both observations look healthy.
        if current.restart_count != container.restart_count
            || current.started_at != container.started_at
        {
            return Err(format!(
                "Compose service '{}' restarted while waiting for readiness",
                container.service
            ));
        }
        if condition == Some(DependencyCondition::Completed) {
            if current.completed() {
                return Ok(current);
            }
            if current.state == "exited" {
                return Err(format!(
                    "Compose job '{}' exited with status {}",
                    current.service, current.exit_code
                ));
            }
        } else {
            if current.running() && condition == Some(DependencyCondition::Started) {
                return Ok(current);
            }
            if condition == Some(DependencyCondition::Healthy)
                && current.running()
                && current.health.is_empty()
            {
                return Err(format!(
                    "Compose dependency '{}' requires a healthcheck",
                    current.service
                ));
            }
            if current.running()
                && (current.health == "healthy"
                    || (condition.is_none() && current.health.is_empty()))
            {
                if ready_since.get_or_insert_with(Instant::now).elapsed() >= monitor {
                    return Ok(current);
                }
            } else {
                ready_since = None;
            }
            if current.state == "exited" || current.state == "dead" {
                return Err(format!(
                    "Compose service '{}' exited with status {}",
                    current.service, current.exit_code
                ));
            }
            if started.elapsed() >= monitor && matches!(current.health.as_str(), "unhealthy") {
                return Err(format!(
                    "Compose service '{}' did not become healthy",
                    current.service
                ));
            }
            if started.elapsed() >= monitor && current.state == "restarting" {
                return Err(format!(
                    "Compose service '{}' keeps restarting",
                    current.service
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Compose service '{}' did not become stable before the readiness deadline",
                current.service
            ));
        }
        // Keep the monitor window intact. Once healthy, inspect at the normal
        // cadence and once more exactly at the end of the stability window.
        let next = match ready_since {
            Some(since) => (since + monitor).min(Instant::now() + inspection_interval),
            None => Instant::now() + retry.next_delay(),
        };
        tokio::time::sleep_until(next.min(deadline)).await;
    }
}

#[cfg(test)]
mod tests;
