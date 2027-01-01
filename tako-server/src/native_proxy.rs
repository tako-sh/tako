#[cfg(target_os = "linux")]
mod streams;
#[cfg(target_os = "linux")]
pub(crate) use streams::HttpRelay;

use std::net::{IpAddr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use tako_network::node_config::protected::Directory;
use tako_network::{MemberKind, NodeConfig};

use crate::ServerState;
use crate::native_services::{
    LocalServices, MAX_SNAPSHOT_BYTES, PrivateRoute, ServiceDirectory, ServiceSnapshot,
};

pub(crate) struct NativeProxy {
    directory: RwLock<ServiceDirectory>,
    path: PathBuf,
    /// Only the agent publishes inventory. Proxy processes consume the projection.
    export_owner: Option<String>,
    export_replaced: AtomicBool,
    invocations: parking_lot::Mutex<crate::native_invocation::ReplayGuard>,
    /// Server addresses that database routes were last resolved against.
    database_peers: parking_lot::Mutex<Option<Vec<(String, IpAddr)>>>,
    pub(crate) address: Ipv6Addr,
    #[cfg(target_os = "linux")]
    service_port: u16,
}

impl NativeProxy {
    /// Restore can start Compose services before the HTTP proxy is ready.
    /// Bring up the isolated bridge policy and DNS channel first.
    #[cfg(target_os = "linux")]
    pub(crate) fn start_relay(
        runtime: &tokio::runtime::Runtime,
        config: &NodeConfig,
        data_dir: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = config.network_dir(data_dir);
        Directory::open(&path, true)?;
        runtime.spawn(async move {
            // These bridges are infrastructure for both draining and restoring
            // workloads. Only runtime shutdown should stop their supervisors.
            let mut relays = std::collections::BTreeSet::new();
            loop {
                for network in crate::compose_runtime::active_networks() {
                    if relays.insert(network.gateway()) {
                        let path = path.clone();
                        tokio::spawn(async move {
                            loop {
                                let result = network.run_relay(&path).await;
                                tracing::warn!(
                                    ?result,
                                    bridge = network.bridge(),
                                    "Private OCI runtime relay exited"
                                );
                                tokio::time::sleep(Duration::from_secs(3)).await;
                            }
                        });
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        Ok(())
    }

    fn new(
        config: &NodeConfig,
        data_dir: &std::path::Path,
        publisher: bool,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let member = config
            .bootstrap
            .members
            .iter()
            .find(|member| {
                member.device_id == config.server_id && matches!(member.kind, MemberKind::Server(_))
            })
            .ok_or("native service identity is absent")?;
        let service = Arc::new(Self {
            directory: RwLock::new(ServiceDirectory::new(
                config.network.id.clone(),
                config.server_id.clone(),
            )),
            path: config.network_dir(data_dir),
            export_owner: publisher.then(|| nanoid::nanoid!(32)),
            export_replaced: AtomicBool::new(false),
            invocations: Default::default(),
            database_peers: Default::default(),
            address: config.network.id.address(&member.request.wg_public_key),
            #[cfg(target_os = "linux")]
            service_port: streams::PORT,
        });
        Ok(service)
    }

    pub(crate) fn observe(
        runtime: &tokio::runtime::Runtime,
        config: &NodeConfig,
        data_dir: &std::path::Path,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let service = Self::new(config, data_dir, false)?;
        let directory = Directory::open(&service.path, true)?;
        let observer = service.clone();
        runtime.spawn(async move {
            loop {
                if let Err(error) = observer.import(&directory, now()) {
                    tracing::debug!(%error, "Native service projection unavailable");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        Ok(service)
    }

    pub(crate) fn start(
        runtime: &tokio::runtime::Runtime,
        state: Arc<ServerState>,
        config: &NodeConfig,
        draining: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let service = Self::new(config, &state.runtime_config().data_dir, true)?;
        let directory = Directory::open(&service.path, true)?;
        {
            let router = Arc::downgrade(&service);
            state
                .workflows
                .set_network_router(Arc::new(move |caller, target, invocation| {
                    let Some(router) = router.upgrade() else {
                        return tako_core::Response::coded_error(
                            tako_core::ErrorCode::Unavailable,
                            "network router unavailable",
                        );
                    };
                    let scope = match crate::native_channel_client::app_scope(target) {
                        Ok(scope) => scope,
                        Err(_) => {
                            return tako_core::Response::coded_error(
                                tako_core::ErrorCode::InvalidRequest,
                                "invalid destination app",
                            );
                        }
                    };
                    let caller = match crate::native_channel_client::app_scope(caller) {
                        Ok(scope) => scope,
                        Err(_) => return tako_core::Response::error("invalid caller app"),
                    };
                    let placement = router.directory.read().select_placement(&scope, now());
                    let Some(placement) = placement else {
                        return tako_core::Response::coded_error(
                            tako_core::ErrorCode::Unavailable,
                            "destination app unavailable on this network",
                        );
                    };
                    let (app, environment) =
                        target.split_once('/').unwrap_or((target, "production"));
                    tokio::runtime::Handle::current().block_on(async {
                        let signer =
                            crate::native_channels::Client::new(router.path.join("channels.sock"));
                        let invocation = match signer
                            .sign_invocation(placement.server_id, caller, scope, invocation)
                            .await
                        {
                            Ok(call) => call,
                            Err(_) => {
                                return tako_core::Response::coded_error(
                                    tako_core::ErrorCode::Unavailable,
                                    "network invocation signer unavailable",
                                );
                            }
                        };
                        tako_workflows::network::invoke_http(
                            &format!("http://[{}]/_tako/network", placement.address),
                            &format!(
                                "{app}.{environment}.{}",
                                tako_network::services::PRIVATE_DOMAIN
                            ),
                            None,
                            &invocation,
                        )
                        .await
                    })
                }));
        }
        if let Some(owner) = &service.export_owner {
            claim_export(&directory, owner)?;
            #[cfg(target_os = "linux")]
            runtime.spawn(streams::serve(
                service.clone(),
                state.clone(),
                crate::proxy::PrivateHttp::new(
                    &state,
                    Some(crate::native_channels::Client::new(
                        service.path.join("channels.sock"),
                    )),
                )?,
            ));
        }
        state
            .native_services
            .set(Arc::downgrade(&service))
            .map_err(|_| "native proxy already started")?;
        let background = service.clone();
        runtime.spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(2));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut failed = false;
            loop {
                timer.tick().await;
                let active = background.clone();
                let state = state.clone();
                let draining = draining.clone();
                let result = tokio::task::spawn_blocking(move || {
                    active.refresh(&state, draining.load(Ordering::Acquire))
                })
                .await;
                let error = match result {
                    Ok(Ok(())) => {
                        failed = false;
                        continue;
                    }
                    Ok(Err(error)) => error,
                    Err(error) => error.to_string(),
                };
                // Expiry also protects requests if this task cannot run again.
                background.clear();
                let _ = crate::supervision::notify("STATUS=");
                if !failed {
                    tracing::warn!(%error, "Native service projection unavailable");
                    failed = true;
                }
            }
        });
        Ok(service)
    }

    fn refresh(&self, state: &ServerState, draining: bool) -> Result<(), String> {
        let now = now();
        let directory = Directory::open(&self.path, true).map_err(|error| error.to_string())?;
        let published = match self.export(&directory, state, draining, now) {
            Ok(published) => published,
            Err(error) => {
                tracing::warn!(%error, "Local service export unavailable");
                false
            }
        };
        let observed = self.import(&directory, now)?;
        let peers = self.directory.read().server_addresses(now);
        if published {
            // Manual upgrades require a fresh observation, even when the peer
            // list is unchanged. Re-reading a snapshot must not renew its age.
            let status = match observed {
                Some(at) => format!("STATUS=servers={} observed={at}", peers.len()),
                None => "STATUS=".into(),
            };
            let _ = crate::supervision::notify(&status);
        }
        self.refresh_database_routes(state, peers);
        Ok(())
    }

    fn export(
        &self,
        directory: &Directory,
        state: &ServerState,
        draining: bool,
        now: u64,
    ) -> Result<bool, String> {
        let Some(owner) = &self.export_owner else {
            return Ok(false);
        };
        let mut export = local_services(state.project_manager().as_ref(), draining, now);
        if !draining {
            export.brokers = state.databases.brokers.dns_placements();
        }
        export.limit_apps();
        export.validate(now).map_err(str::to_string)?;
        let bytes = serde_json::to_vec(&export).map_err(|error| error.to_string())?;
        let published =
            publish_export(directory, owner, &bytes).map_err(|error| error.to_string())?;
        if !published && !self.export_replaced.swap(true, Ordering::AcqRel) {
            tracing::info!("Native service export now belongs to a replacement server");
        }
        Ok(published)
    }

    fn import(&self, directory: &Directory, now: u64) -> Result<Option<u64>, String> {
        let projection = directory
            .read("services.json", MAX_SNAPSHOT_BYTES)
            .map_err(|error| error.to_string())?;
        match serde_json::from_slice::<Option<ServiceSnapshot>>(&projection)
            .map_err(|error| error.to_string())?
        {
            Some(snapshot) => {
                self.directory.write().replace_snapshot(&snapshot, now)?;
                Ok(Some(snapshot.observed_at))
            }
            None => {
                self.clear();
                Ok(None)
            }
        }
    }

    /// Database bindings resolve other servers' addresses from this directory,
    /// which starts empty and fills after startup has applied them. Re-resolve
    /// them whenever the servers' addresses change, so a restarted server
    /// reaches databases on other servers without waiting for a deploy. A
    /// projection outage keeps the last resolved routes.
    fn refresh_database_routes(&self, state: &ServerState, peers: Vec<(String, IpAddr)>) {
        let mut seen = self.database_peers.lock();
        if seen.as_ref() != Some(&peers) {
            *seen = Some(peers);
            drop(seen);
            state.refresh_database_routes();
        }
    }

    pub(crate) fn hostname(&self, target: &tako_network::ServiceTarget) -> String {
        self.directory.read().hostname(target, now())
    }

    pub(crate) fn clear(&self) {
        self.directory.write().clear();
    }

    pub(crate) fn authorize_invocation(
        &self,
        call: &crate::native_invocation::SignedInvocation,
        target: &str,
        peer: Option<IpAddr>,
    ) -> bool {
        let (Ok(target), Some(peer)) = (crate::native_channel_client::app_scope(target), peer)
        else {
            return false;
        };
        let now = now();
        let key = self
            .directory
            .read()
            .invocation_key(call, &target, peer, now);
        key.is_some_and(|key| call.verify(&key, now).is_ok())
            && self.invocations.lock().accept(call)
    }

    pub(crate) fn broker_peers(&self) -> tako_broker::Membership {
        let mut membership = tako_broker::Membership::default();
        let directory = self.directory.read();
        let at = now();
        for device in directory.revoked_servers(at, Duration::ZERO) {
            if let Ok(id) = tako_broker::node_id(&device.to_string()) {
                membership.revoked.insert(id);
            }
        }
        for (device, ip) in directory.server_addresses(at) {
            let Ok(id) = tako_broker::node_id(&device) else {
                return Default::default();
            };
            if membership.revoked.contains(&id) || membership.peers.insert(id, ip).is_some() {
                return Default::default();
            }
        }
        membership
    }

    pub(crate) fn sql_gateways(&self, hosts: &[IpAddr; 3]) -> Result<Vec<String>, String> {
        let directory = self.directory.read();
        let servers = directory.server_addresses(now());
        let mut others = Vec::new();
        for host in hosts {
            if *host == IpAddr::V6(self.address) {
                continue;
            }
            let (id, _) = servers.iter().find(|(_, ip)| ip == host).ok_or_else(|| {
                format!("PostgreSQL gateway {host} is not a verified network member")
            })?;
            others.push(id.clone());
        }
        if others.len() != 2 || others[0] == others[1] {
            return Err("expected this server and two distinct PostgreSQL gateways".into());
        }
        Ok(others)
    }

    /// The private address of another server, for database forwarding.
    pub(crate) fn server_address(&self, server: &str) -> Option<IpAddr> {
        self.directory.read().server_address_by_id(server, now())
    }

    pub(crate) fn revoked_servers(&self, min_age: Duration) -> Vec<String> {
        self.directory
            .read()
            .revoked_servers(now(), min_age)
            .map(ToString::to_string)
            .collect()
    }

    /// Only an explicit revocation of the complete device ID authorizes
    /// recovery without a handoff from the original server.
    pub(crate) fn server_revoked(&self, server: &str) -> bool {
        self.directory
            .read()
            .revoked_servers(now(), Duration::ZERO)
            .any(|id| id.to_string() == server)
    }

    /// Whether a peer address belongs to an effective server.
    pub(crate) fn is_server_address(&self, peer: IpAddr) -> bool {
        self.directory.read().is_server_address(peer, now())
    }

    pub(crate) fn route(
        &self,
        host: &str,
        destination: Option<IpAddr>,
        peer: Option<IpAddr>,
    ) -> PrivateRoute {
        if !reserved_host(host) {
            return PrivateRoute::Public;
        }
        match (destination, peer) {
            (Some(destination), Some(peer)) => {
                self.directory.read().route(host, destination, peer, now())
            }
            _ => PrivateRoute::Forbidden,
        }
    }
}

fn claim_export(directory: &Directory, owner: &str) -> tako_network::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let _guard = loop {
        match directory.lock("local-services-export.lock") {
            Ok(guard) => break guard,
            Err(tako_network::Error::Invalid {
                field: "agent lock",
                ..
            }) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    };
    directory.write("local-services-owner.json", &serde_json::to_vec(owner)?)
}

fn publish_export(directory: &Directory, owner: &str, bytes: &[u8]) -> tako_network::Result<bool> {
    let _guard = directory.lock("local-services-export.lock")?;
    let current: String =
        serde_json::from_slice(&directory.read("local-services-owner.json", 128)?)?;
    if current != owner {
        return Ok(false);
    }
    directory.write("local-services.json", bytes)?;
    Ok(true)
}

fn local_services(
    manager: &crate::instances::ProjectManager,
    draining: bool,
    now: u64,
) -> LocalServices {
    let mut apps = std::collections::BTreeSet::new();
    if !draining {
        for name in manager.list_projects() {
            let Some(app) = manager.get_project(&name) else {
                continue;
            };
            let Ok(scope) = crate::native_channel_client::app_scope(&name) else {
                continue;
            };
            if matches!(
                app.state(),
                crate::socket::ProjectState::Running | crate::socket::ProjectState::Deploying
            ) {
                let compose = app.config.read().compose.clone();
                if let Some(group) = compose {
                    for (service, settings) in group.services {
                        if (settings.is_http() || settings.tcp_port.is_some())
                            && app
                                .healthy_service_backend_for_request(0, Some(&service))
                                .is_some()
                        {
                            match tako_network::ServiceTarget::named(
                                &scope,
                                &service,
                                settings.tcp_port,
                            ) {
                                Ok(target) => {
                                    apps.insert(target);
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        app = %name,
                                        %service,
                                        %error,
                                        "Skipping private service with an unsupported name"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let eligible = match app.state() {
                crate::socket::ProjectState::Running | crate::socket::ProjectState::Deploying => {
                    app.healthy_backend_for_request(0).is_some()
                }
                crate::socket::ProjectState::Idle => app.config.read().min_instances == 0,
                _ => false,
            };
            if eligible {
                match app.config.read().container_options.tcp_port {
                    Some(port) => {
                        if let Ok(target) = tako_network::ServiceTarget::tcp(&scope, port) {
                            apps.insert(target);
                        }
                    }
                    None => {
                        apps.insert(scope.into());
                    }
                }
            }
        }
    }
    LocalServices {
        observed_at: now,
        apps,
        brokers: Default::default(),
    }
}

pub(crate) fn reserved_host(authority: &str) -> bool {
    let host = authority
        .split(':')
        .next()
        .unwrap_or(authority)
        .trim()
        .trim_end_matches('.');
    !matches!(
        tako_network::services::classify_host(host),
        tako_network::services::ServiceHost::Public
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(super) fn proxy(path: &std::path::Path, export_owner: Option<&str>) -> NativeProxy {
        let keys = tako_network::LocalDeviceKeys::generate().unwrap();
        let network = tako_network::NetworkId::random().unwrap();
        let server = keys
            .device_id(&network, tako_network::DeviceKind::Server)
            .unwrap();
        NativeProxy {
            directory: RwLock::new(ServiceDirectory::new(network, server)),
            path: path.to_path_buf(),
            export_owner: export_owner.map(str::to_string),
            export_replaced: AtomicBool::new(false),
            invocations: Default::default(),
            database_peers: Default::default(),
            address: Ipv6Addr::LOCALHOST,
            #[cfg(target_os = "linux")]
            service_port: streams::PORT,
        }
    }

    pub(crate) fn with_revoked_peer(path: &std::path::Path) -> (Arc<NativeProxy>, String) {
        let (mut registry, keys, mut directory) = crate::native_services::tests::fixture();
        let admin = registry.network.initial_admin.clone();
        let old = crate::native_services::tests::add_server(
            &mut registry,
            "old",
            2,
            &keys,
            admin.clone(),
        );
        let id = old
            .device_id(&registry.network.id, tako_network::DeviceKind::Server)
            .unwrap();
        let revocation = registry
            .plan_revocation(
                tako_network::RevocationId::random().unwrap(),
                &admin,
                &id,
                now(),
                &keys,
                admin.clone(),
            )
            .unwrap();
        registry.revocations.push(revocation);
        directory.replace(&registry, &[], now()).unwrap();
        (
            Arc::new(NativeProxy {
                directory: RwLock::new(directory),
                ..proxy(path, None)
            }),
            id.to_string(),
        )
    }

    fn state(data: &crate::isolation::fixture::TestDataDir) -> ServerState {
        ServerState::new(
            data.path().into(),
            Arc::new(crate::tls::CertManager::new(
                crate::tls::CertManagerConfig {
                    cert_dir: data.path().join("certs"),
                    ..Default::default()
                },
            )),
            None,
            Arc::new(RwLock::new(std::collections::HashMap::new())),
        )
        .unwrap()
    }

    #[test]
    fn agent_reports_observed_membership_for_manual_upgrades() {
        const CHILD: &str = "TAKO_TEST_MEMBERSHIP_NOTIFY";
        let temp = crate::isolation::fixture::private_tempdir();
        if std::env::var_os(CHILD).is_none() {
            // Keep NOTIFY_SOCKET private to this test process.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native_proxy::tests::agent_reports_observed_membership_for_manual_upgrades",
                ])
                .env(CHILD, "1")
                .env("NOTIFY_SOCKET", temp.path().join("notify"))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let socket =
            std::os::unix::net::UnixDatagram::bind(std::env::var_os("NOTIFY_SOCKET").unwrap())
                .unwrap();
        socket.set_nonblocking(true).unwrap();
        let receive = || {
            let mut buf = [0; 128];
            let n = socket.recv(&mut buf).unwrap();
            String::from_utf8(buf[..n].to_vec()).unwrap()
        };
        let data = crate::isolation::fixture::TestDataDir::new().unwrap();
        let state = state(&data);
        let directory = Directory::open(temp.path(), true).unwrap();
        claim_export(&directory, "primary").unwrap();
        let (registry, _, members) = crate::native_services::tests::fixture();
        let agent = NativeProxy {
            directory: RwLock::new(members),
            ..proxy(temp.path(), Some("primary"))
        };
        // A projection can still be routable after the CLI's six-second
        // upgrade window. The next observation may have identical peers.
        let current = now();
        for observed_at in [current - 7, current] {
            let snapshot = ServiceSnapshot {
                observed_at,
                registry: registry.clone(),
                leases: vec![],
            };
            directory
                .write("services.json", &serde_json::to_vec(&snapshot).unwrap())
                .unwrap();
            agent.refresh(&state, false).unwrap();
            assert_eq!(
                receive(),
                format!("STATUS=servers=1 observed={observed_at}")
            );
        }
        directory.write("services.json", b"null").unwrap();
        agent.refresh(&state, false).unwrap();
        assert_eq!(receive(), "STATUS=");
    }

    #[test]
    fn proxy_consumes_the_projection_without_taking_the_export() {
        let temp = crate::isolation::fixture::private_tempdir();
        let data = crate::isolation::fixture::TestDataDir::new().unwrap();
        let state = state(&data);
        let directory = Directory::open(temp.path(), true).unwrap();
        claim_export(&directory, "primary").unwrap();
        assert!(publish_export(&directory, "primary", b"primary apps").unwrap());
        directory.write("services.json", b"null").unwrap();
        // The proxy only reads the projection.
        proxy(temp.path(), None).refresh(&state, false).unwrap();
        assert_eq!(
            directory
                .read("local-services.json", 128)
                .unwrap()
                .as_slice(),
            b"primary apps"
        );
        let owner: String =
            serde_json::from_slice(&directory.read("local-services-owner.json", 128).unwrap())
                .unwrap();
        assert_eq!(owner, "primary");
        // The primary keeps publishing its current inventory meanwhile.
        proxy(temp.path(), Some("primary"))
            .refresh(&state, false)
            .unwrap();
        let export: LocalServices =
            serde_json::from_slice(&directory.read("local-services.json", 4096).unwrap()).unwrap();
        assert!(export.apps.is_empty());
    }

    #[test]
    fn a_failed_local_export_does_not_block_broker_membership_import() {
        let temp = crate::isolation::fixture::private_tempdir();
        let files = Directory::open(temp.path(), true).unwrap();
        claim_export(&files, "primary").unwrap();
        let _busy = files.lock("local-services-export.lock").unwrap();
        let (registry, _, directory) = crate::native_services::tests::fixture();
        let id = tako_broker::node_id(&registry.members[0].device_id.to_string()).unwrap();
        let snapshot = ServiceSnapshot {
            observed_at: now(),
            registry,
            leases: vec![],
        };
        files
            .write("services.json", &serde_json::to_vec(&snapshot).unwrap())
            .unwrap();
        let agent = NativeProxy {
            directory: RwLock::new(directory),
            ..proxy(temp.path(), Some("primary"))
        };
        let data = crate::isolation::fixture::TestDataDir::new().unwrap();
        let state = state(&data);
        assert!(agent.broker_peers().peers.is_empty());
        agent.refresh(&state, false).unwrap();
        assert!(agent.broker_peers().peers.contains_key(&id));
        assert!(!files.exists("local-services.json").unwrap());
    }

    #[test]
    fn old_proxy_cannot_overwrite_a_replacement_export() {
        let temp = crate::isolation::fixture::private_tempdir();
        let directory = Directory::open(temp.path(), true).unwrap();
        claim_export(&directory, "old").unwrap();
        assert!(publish_export(&directory, "old", b"old apps").unwrap());
        claim_export(&directory, "new").unwrap();
        assert!(publish_export(&directory, "new", b"current apps").unwrap());
        assert!(!publish_export(&directory, "old", b"empty old shutdown").unwrap());
        assert_eq!(
            directory
                .read("local-services.json", 128)
                .unwrap()
                .as_slice(),
            b"current apps"
        );
    }

    #[test]
    fn reserved_namespace_cannot_fall_through_to_public_wildcards() {
        for host in [
            "tako",
            "tako.internal",
            "node-abc.net.tako.internal",
            "app.prod.tako",
            "APP.PROD.TAKO.:80",
            "edge-a.tako",
            "app.prod.tako:bad",
        ] {
            assert!(reserved_host(host), "{host}");
        }
        for host in [
            "example.com",
            "tako.internal.attacker.test",
            "not-tako.internal",
            "app.tako.test",
            "nottako",
        ] {
            assert!(!reserved_host(host));
        }
    }
}
