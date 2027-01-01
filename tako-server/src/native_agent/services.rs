//! Agent-owned discovery projection and signed local service leases.
use super::{AgentError, Result};
use crate::native_services::{
    LocalServices, MAX_SERVICE_PUBLISHERS, MAX_SNAPSHOT_BYTES, ServiceDirectory, ServiceSnapshot,
};
use parking_lot::{Mutex, RwLock};
use std::{collections::BTreeSet, path::Path, sync::Arc};
use tako_network::{
    LocalDeviceKeys, MemberKind, NodeConfig, RegistrySnapshot, ServiceTarget,
    node_config::protected::Directory,
    services::{MAX_LEASE_BYTES, RENEW_SECONDS, ServiceLease},
};

pub(super) const LOCAL_FILE: &str = "local-services.json";
pub(super) const SNAPSHOT_FILE: &str = "services.json";
const JOURNAL_FILE: &str = "service-publication.json";

fn read_local(files: &Directory, now: u64) -> Option<LocalServices> {
    let bytes = files.read(LOCAL_FILE, MAX_LEASE_BYTES).ok()?;
    let export: LocalServices = serde_json::from_slice(&bytes).ok()?;
    export.validate(now).ok()?;
    Some(export)
}

pub(super) struct Shared {
    pub directory: Arc<RwLock<ServiceDirectory>>,
    dns_socket: std::path::PathBuf,
    files: Directory,
    // Serialize disk publication/invalidation with the in-process projection.
    publication: Mutex<()>,
}
impl Shared {
    pub fn open(config: &NodeConfig, data_dir: &Path) -> Result<Arc<Self>> {
        let shared = Arc::new(Self {
            dns_socket: config.network_dir(data_dir).join("compose-dns.sock"),
            directory: Arc::new(RwLock::new(ServiceDirectory::new(
                config.network.id.clone(),
                config.server_id.clone(),
            ))),
            files: Directory::open(&config.network_dir(data_dir), true)?,
            publication: Mutex::new(()),
        });
        shared.clear()?;
        Ok(shared)
    }
    pub fn clear(&self) -> Result<()> {
        let _publication = self.publication.lock();
        self.directory.write().clear();
        // Proxy reads Option<ServiceSnapshot>; null is an explicit withdrawal.
        self.files.write(SNAPSHOT_FILE, b"null\n")?;
        Ok(())
    }
    /// Caller holds the enforced-membership read gate through this operation.
    pub fn publish(&self, snapshot: &ServiceSnapshot, now: u64) -> Result<()> {
        let _publication = self.publication.lock();
        let full = if snapshot.leases.len() <= MAX_SERVICE_PUBLISHERS {
            Some(serde_json::to_vec(snapshot)?)
        } else {
            None
        };
        let membership;
        let (snapshot, bytes) = match full {
            Some(bytes) if bytes.len() <= MAX_SNAPSHOT_BYTES => (snapshot, bytes),
            _ => {
                tracing::warn!(
                    "Publishing enforced membership without oversized application leases"
                );
                membership = ServiceSnapshot {
                    observed_at: snapshot.observed_at,
                    registry: snapshot.registry.clone(),
                    leases: Vec::new(),
                };
                (&membership, serde_json::to_vec(&membership)?)
            }
        };
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            self.directory.write().clear();
            self.files.write(SNAPSHOT_FILE, b"null\n")?;
            return Err(AgentError::Invalid("service snapshot exceeds bound"));
        }
        let local = read_local(&self.files, now);
        let mut view = self.directory.write();
        if view.replace_snapshot(snapshot, now).is_err() {
            self.files.write(SNAPSHOT_FILE, b"null\n")?;
            return Err(AgentError::Invalid("invalid service snapshot"));
        }
        if let Some(local) = local {
            view.install_broker_dns(&local, now);
        }
        if let Err(error) = view.allocate_services(&self.files) {
            tracing::warn!(%error, "Private service allocation failed");
        }
        if let Err(error) = self.files.write(SNAPSHOT_FILE, &bytes) {
            view.clear();
            return Err(error.into());
        }
        Ok(())
    }
}

pub(super) struct Publisher {
    files: Directory,
    previous: Option<ServiceLease>,
}
impl Publisher {
    pub fn open(config: &NodeConfig, data_dir: &Path) -> Result<Self> {
        let files = Directory::open(&config.network_dir(data_dir), true)?;
        let previous = if files.exists(JOURNAL_FILE)? {
            let lease = ServiceLease::from_slice(&files.read(JOURNAL_FILE, MAX_LEASE_BYTES)?)?;
            let member = config
                .bootstrap
                .members
                .iter()
                .find(|m| m.device_id == config.server_id)
                .ok_or(AgentError::Invalid(
                    "service publisher missing from bootstrap",
                ))?;
            // Verify historical public envelope without treating it as live authority.
            lease.verify_member(&config.network.id, member, lease.issued_at)?;
            if lease.server_id != config.server_id {
                return Err(AgentError::Invalid("service journal publisher mismatch"));
            }
            Some(lease)
        } else {
            None
        };
        Ok(Self { files, previous })
    }
    fn local_apps(&self, now: u64) -> BTreeSet<ServiceTarget> {
        read_local(&self.files, now)
            .map(|value| value.apps)
            .unwrap_or_default()
    }
    /// Persist the signed envelope before offering it to other servers.
    fn renew(
        &mut self,
        config: &NodeConfig,
        keys: &LocalDeviceKeys,
        apps: &BTreeSet<ServiceTarget>,
        now: u64,
    ) -> Result<()> {
        let changed = self
            .previous
            .as_ref()
            .is_none_or(|old| old.apps.iter().cloned().collect::<BTreeSet<_>>() != *apps);
        if self
            .previous
            .as_ref()
            .is_some_and(|old| old.issued_at > now)
        {
            return Err(AgentError::Invalid(
                "service publication clock moved backwards",
            ));
        }
        // A changed export within the same second waits; it never republishes an
        // old positive lease on behalf of missing/stale local deployment state.
        if changed
            && self
                .previous
                .as_ref()
                .is_some_and(|old| old.issued_at == now)
        {
            return Ok(());
        }
        if changed
            || self
                .previous
                .as_ref()
                .is_none_or(|old| now.saturating_sub(old.issued_at) >= RENEW_SECONDS)
        {
            let lease = ServiceLease::sign(keys, config.network.id.clone(), apps.clone(), now)?;
            let bytes = serde_json::to_vec(&lease)?;
            if bytes.len() > MAX_LEASE_BYTES {
                return Err(AgentError::Invalid("service publication exceeds bound"));
            }
            self.files.write(JOURNAL_FILE, &bytes)?;
            self.previous = Some(lease);
        }
        Ok(())
    }
    pub fn refresh(
        &mut self,
        config: &NodeConfig,
        keys: &LocalDeviceKeys,
        registry: &RegistrySnapshot,
        now: u64,
    ) -> Result<Option<ServiceLease>> {
        let effective = registry.effective_members(now)?;
        if !effective
            .get(&config.server_id)
            .is_some_and(|m| matches!(m.kind, MemberKind::Server(_)) && m.permissions.is_full())
        {
            return Err(AgentError::Invalid(
                "local service publisher is not effective",
            ));
        }
        let apps = self.local_apps(now);
        self.renew(config, keys, &apps, now)?;
        Ok(self
            .previous
            .as_ref()
            .filter(|lease| {
                lease.expires_at > now
                    && lease.apps.iter().cloned().collect::<BTreeSet<_>>() == apps
            })
            .cloned())
    }
}

/// One DNS owner for the whole agent lifetime. Both listeners start only after
/// host enforcement, and both are drained before the controller releases its DB.
pub(super) async fn run(
    shared: Arc<Shared>,
    config: NodeConfig,
    mut membership: tokio::sync::watch::Receiver<Option<RegistrySnapshot>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    control: super::lifecycle::Control,
) -> std::io::Result<()> {
    use crate::native_services::{DnsView, host_nameservers, serve_compose_dns, serve_dns};
    use std::net::{IpAddr, SocketAddr};
    if !wait_enforced(&mut membership, shutdown.clone()).await {
        return Ok(());
    }
    let member = config
        .bootstrap
        .members
        .iter()
        .find(|member| member.device_id == config.server_id)
        .ok_or_else(|| std::io::Error::other("DNS server absent from prepared identity"))?;
    let address = config.network.id.address(&member.request.wg_public_key);
    let gateway = tako_compose::NativeNetwork::new(&config.network.id.to_string())
        .map_err(std::io::Error::other)?
        .gateway();
    let native = serve_dns(
        shared.directory.clone(),
        SocketAddr::new(address.into(), 53),
        DnsView::Native,
        shutdown.clone(),
    );
    let read_upstreams = || {
        // Do not feed a gateway/native peer back into the host forwarding path.
        let mut excluded = vec![IpAddr::V4(gateway), IpAddr::V6(address)];
        if let Some(snapshot) = membership.borrow().as_ref() {
            excluded.extend(
                snapshot
                    .members
                    .iter()
                    .map(|m| IpAddr::V6(config.network.id.address(&m.request.wg_public_key))),
            );
        }
        let mut upstreams = host_nameservers().unwrap_or_default();
        upstreams.retain(|ip| !excluded.contains(ip));
        upstreams
    };
    let compose = retry_compose(shutdown.clone(), || {
        serve_compose_dns(
            shared.directory.clone(),
            &shared.dns_socket,
            gateway,
            read_upstreams,
            shutdown.clone(),
        )
    });
    let (native, compose) = tokio::join!(
        supervise_dns(native, &control),
        supervise_dns(compose, &control)
    );
    native.and(compose)
}

async fn supervise_dns(
    future: impl std::future::Future<Output = std::io::Result<()>>,
    control: &super::lifecycle::Control,
) -> std::io::Result<()> {
    let result = future.await;
    let unexpected = !control.stop.load(std::sync::atomic::Ordering::Acquire);
    if result.is_err() || unexpected {
        control.shutdown();
    }
    if unexpected && result.is_ok() {
        return Err(std::io::Error::other("DNS listener exited unexpectedly"));
    }
    result
}

async fn stopping(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_enforced(
    membership: &mut tokio::sync::watch::Receiver<Option<RegistrySnapshot>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = stopping(shutdown) => false,
        result = membership.wait_for(Option::is_some) => result.is_ok(),
    }
}

async fn retry_compose<F, Fut>(
    shutdown: tokio::sync::watch::Receiver<bool>,
    mut attempt: F,
) -> std::io::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    let mut reported = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        // serve_dns owns draining its jobs; don't cancel a running listener.
        match attempt().await {
            Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => {
                if !reported {
                    tracing::warn!(%error, "Compose DNS dependency unavailable; retrying without stopping native DNS");
                    reported = true;
                }
            }
            result => return result,
        }
        tokio::select! {
            biased;
            _ = stopping(shutdown.clone()) => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => (),
        }
    }
}

#[cfg(test)]
#[path = "services/tests.rs"]
mod tests;
