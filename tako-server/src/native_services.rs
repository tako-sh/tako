#[cfg(any(target_os = "linux", test))]
mod dns;
mod export;

#[cfg(target_os = "linux")]
pub use dns::{DnsView, host_nameservers, serve_compose_dns, serve_dns};
pub use export::LocalServices;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv6Addr},
    time::{Duration, Instant},
};
use tako_network::services::{
    MAX_LEASE_BYTES, MAX_LEASE_SECONDS, ServiceHost, ServiceLease, classify_host,
};
use tako_network::{
    DeviceId, Member, MemberKind, NetworkId, ProjectEnv, RegistrySnapshot, ServiceTarget,
};

pub(crate) const MAX_SERVICE_PUBLISHERS: usize = 256;
pub(crate) const MAX_SNAPSHOT_BYTES: usize = tako_network::registry_store::MAX_REGISTRY_BYTES
    + MAX_SERVICE_PUBLISHERS * MAX_LEASE_BYTES
    + 1024;
const MAX_PRIVATE_SERVICES_PER_ENV: usize = 127;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub server_id: DeviceId,
    pub address: Ipv6Addr,
    pub expires_at: u64,
    deadline: Instant,
}

#[cfg(any(target_os = "linux", test))]
impl Placement {
    pub fn ttl(&self, now: u64) -> u32 {
        self.expires_at
            .saturating_sub(now)
            .min(
                self.deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs(),
            )
            .min(5) as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivateRoute {
    Public,
    Forbidden,
    Unavailable,
    Local(ServiceTarget),
    #[cfg(target_os = "linux")]
    Remote(crate::native_proxy::HttpRelay),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSnapshot {
    pub observed_at: u64,
    pub registry: RegistrySnapshot,
    pub leases: Vec<ServiceLease>,
}

struct View {
    address: Ipv6Addr,
    peers: BTreeSet<IpAddr>,
    revoked: BTreeMap<DeviceId, u64>,
    servers: BTreeMap<DeviceId, (IpAddr, tako_network::EnrollmentRequest)>,
    #[cfg(any(target_os = "linux", test))]
    server_names: BTreeMap<String, Ipv6Addr>,
    #[cfg(any(target_os = "linux", test))]
    broker_dns: BTreeMap<String, Vec<Placement>>,
    placements: BTreeMap<ServiceTarget, Vec<Placement>>,
    names: BTreeMap<(String, String), ServiceTarget>,
    slots: BTreeMap<u8, String>,
    hosts: BTreeMap<ServiceTarget, u8>,
    observed_at: u64,
    valid_until: u64,
    deadline: Instant,
}

pub struct ServiceDirectory {
    network: NetworkId,
    local_server: DeviceId,
    view: Option<View>,
    latest: BTreeMap<DeviceId, (ServiceLease, Instant)>,
    envelope: Option<(u64, Instant)>,
    clock_floor: u64,
    /// Per-service round-robin cursor across remote placements.
    selection: parking_lot::Mutex<BTreeMap<ServiceTarget, usize>>,
}

impl ServiceDirectory {
    pub fn new(network: NetworkId, local_server: DeviceId) -> Self {
        Self {
            network,
            local_server,
            view: None,
            latest: BTreeMap::new(),
            envelope: None,
            clock_floor: 0,
            selection: Default::default(),
        }
    }

    pub fn clear(&mut self) {
        self.view = None;
    }

    pub fn replace_snapshot(&mut self, snapshot: &ServiceSnapshot, now: u64) -> Result<(), String> {
        self.clear();
        let expires_at = snapshot.observed_at.saturating_add(15);
        if snapshot.observed_at > now || now >= expires_at {
            return Err("stale service snapshot".into());
        }
        let proposed = Instant::now() + Duration::from_secs(expires_at - now);
        let deadline = match self.envelope {
            Some((observed, _)) if observed > snapshot.observed_at => {
                return Err("service snapshot rolled back".into());
            }
            Some((observed, deadline)) if observed == snapshot.observed_at => {
                deadline.min(proposed)
            }
            _ => proposed,
        };
        if deadline <= Instant::now() {
            return Err("service snapshot expired".into());
        }
        self.replace(&snapshot.registry, &snapshot.leases, now)?;
        let view = self.view.as_mut().expect("replace installed view");
        view.valid_until = view.valid_until.min(expires_at);
        view.deadline = view.deadline.min(deadline);
        self.envelope = Some((snapshot.observed_at, deadline));
        Ok(())
    }

    /// Membership must have passed the agent's monotonic guard and host enforcement.
    pub fn replace(
        &mut self,
        registry: &RegistrySnapshot,
        leases: &[ServiceLease],
        now: u64,
    ) -> Result<(), String> {
        self.clear();
        if now < self.clock_floor {
            return Err("service clock moved backwards".into());
        }
        self.clock_floor = now;
        if registry.network.id != self.network {
            return Err("invalid service snapshot network".into());
        }
        let effective = registry.effective_members(now).map_err(|e| e.to_string())?;
        let local = effective
            .get(&self.local_server)
            .filter(|m| matches!(m.kind, MemberKind::Server(_)) && m.permissions.is_full())
            .ok_or("local server is not admitted")?;
        let address = self.network.address(&local.request.wg_public_key);
        let mut peers = BTreeSet::new();
        let mut servers = BTreeMap::new();
        #[cfg(any(target_os = "linux", test))]
        let mut server_names = BTreeMap::new();
        #[cfg(any(target_os = "linux", test))]
        let mut ambiguous = BTreeSet::new();
        let mut valid_until = now.saturating_add(MAX_LEASE_SECONDS);
        for member in effective.values() {
            if matches!(member.kind, MemberKind::Server(_))
                && member.permissions.is_full()
                && member.wg_verified
            {
                servers.insert(
                    member.device_id.clone(),
                    (
                        IpAddr::V6(self.network.address(&member.request.wg_public_key)),
                        member.request.clone(),
                    ),
                );
            }
            let member_address = self.network.address(&member.request.wg_public_key);
            peers.insert(IpAddr::V6(member_address));
            // Older registries may contain duplicate names; never guess between them.
            #[cfg(any(target_os = "linux", test))]
            if let (MemberKind::Server(_), Some(label)) = (
                &member.kind,
                tako_network::services::server_label(member.request.name.as_str()),
            ) && server_names.insert(label.clone(), member_address).is_some()
            {
                ambiguous.insert(label);
            }
            if let Some(expiry) = member.expires_at {
                valid_until = valid_until.min(expiry);
            }
        }
        #[cfg(any(target_os = "linux", test))]
        server_names.retain(|label, _| !ambiguous.contains(label));
        // Only signed denials of a server identity count. A member missing
        // from a snapshot or a server with no current leases is not retired.
        let mut revoked = BTreeMap::new();
        for denial in &registry.revocations {
            if denial.captured_servers.contains(&denial.target)
                && !effective.contains_key(&denial.target)
            {
                let since = revoked.entry(denial.target.clone()).or_insert(0);
                *since = (*since).max(denial.created_at);
            }
        }
        self.view = Some(View {
            names: BTreeMap::new(),
            slots: BTreeMap::new(),
            hosts: BTreeMap::new(),
            address,
            peers,
            revoked,
            servers,
            #[cfg(any(target_os = "linux", test))]
            server_names,
            #[cfg(any(target_os = "linux", test))]
            broker_dns: BTreeMap::new(),
            placements: BTreeMap::new(),
            observed_at: now,
            valid_until,
            deadline: Instant::now() + Duration::from_secs(valid_until.saturating_sub(now)),
        });
        if let Err(error) = self.install_leases(leases, &effective, now) {
            tracing::warn!(%error, "Application service leases unavailable");
        }
        Ok(())
    }

    fn install_leases(
        &mut self,
        leases: &[ServiceLease],
        effective: &BTreeMap<DeviceId, &Member>,
        now: u64,
    ) -> Result<(), String> {
        if leases.len() > MAX_SERVICE_PUBLISHERS {
            return Err("too many service publishers".into());
        }
        let view = self.view.as_mut().expect("replace installed membership");
        self.latest.retain(|_, (lease, _)| lease.expires_at > now);
        let mut placements: BTreeMap<ServiceTarget, Vec<Placement>> = BTreeMap::new();
        let mut next = BTreeMap::new();
        for lease in leases {
            let Some(member) = effective.get(&lease.server_id) else {
                continue;
            };
            let Ok(address) = lease.verify_member(&self.network, member, now) else {
                continue;
            };
            // A lease issued ahead of this clock (within the verifier's skew
            // tolerance) is honored for its signed lifetime, never that plus
            // the skew. Verification guarantees `expires_at > now`.
            let remaining = lease.expires_at - now.max(lease.issued_at);
            let mut deadline = Instant::now() + Duration::from_secs(remaining);
            if let Some((previous, previous_deadline)) = self.latest.get(&lease.server_id) {
                if lease.issued_at < previous.issued_at {
                    continue;
                }
                if lease.issued_at == previous.issued_at {
                    deadline = deadline.min(*previous_deadline);
                }
                if lease.issued_at == previous.issued_at && lease != previous {
                    return Err("conflicting service leases at the same timestamp".into());
                }
            }
            if next
                .insert(lease.server_id.clone(), (lease.clone(), deadline))
                .is_some()
            {
                return Err("duplicate service publisher".into());
            }
            for app in &lease.apps {
                placements.entry(app.clone()).or_default().push(Placement {
                    server_id: lease.server_id.clone(),
                    address,
                    expires_at: lease.expires_at.min(view.valid_until),
                    deadline,
                });
            }
        }
        if self
            .latest
            .keys()
            .chain(next.keys())
            .collect::<BTreeSet<_>>()
            .len()
            > MAX_SERVICE_PUBLISHERS
        {
            return Err("too many observed service publishers".into());
        }
        self.latest.extend(next);
        for placements in placements.values_mut() {
            placements.sort_by_key(|p| p.address);
        }
        // A service can move between servers without changing its address.
        // Reject conflicting ports during a mixed rollout. An app owns its
        // short name even if a Compose project also exports that label.
        let mut names = BTreeMap::new();
        let mut conflicts = BTreeSet::new();
        for target in placements.keys() {
            let key = (target.environment().to_owned(), target.hostname(true));
            if names.insert(key.clone(), target.clone()).is_some() {
                conflicts.insert(key);
            }
        }
        for key in &conflicts {
            names.remove(key);
        }
        let mut aliases = BTreeMap::new();
        for target in names.values().filter(|t| t.service().is_some()) {
            let key = (target.environment().to_owned(), target.hostname(false));
            if aliases.insert(key.clone(), target.clone()).is_some() {
                conflicts.insert(key);
            }
        }
        for (key, target) in aliases {
            if !conflicts.contains(&key) {
                names.entry(key).or_insert(target);
            }
        }
        view.names = names;
        view.placements = placements;
        Ok(())
    }

    fn current(&self, now: u64) -> Option<&View> {
        self.view
            .as_ref()
            .filter(|v| now >= v.observed_at && now < v.valid_until && Instant::now() < v.deadline)
    }

    fn placement_state(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        now: u64,
    ) -> Option<(Ipv6Addr, bool, Vec<Placement>)> {
        let view = self.current(now)?;
        if peer.is_some_and(|ip| !view.servers.values().any(|(address, _)| *address == ip))
            || view
                .names
                .get(&(target.environment().to_owned(), target.hostname(true)))
                != Some(target)
        {
            return None;
        }
        let placements = self.service_placements(target, now);
        if placements.is_empty() {
            return None;
        }
        let local = placements.iter().any(|p| p.server_id == self.local_server);
        if peer.is_some() && !local {
            return None;
        }
        Some((view.address, local, placements))
    }

    fn rotate_placements(&self, target: &ServiceTarget, placements: &mut [Placement]) {
        if placements.len() <= 1 {
            return;
        }
        let start = {
            let mut cursor = self.selection.lock();
            let next = cursor.entry(target.clone()).or_insert(0);
            let start = *next % placements.len();
            *next = next.wrapping_add(1);
            start
        };
        placements.rotate_left(start);
    }

    /// Whether this server can reach the target, without advancing selection.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn has_destination(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        now: u64,
    ) -> bool {
        self.placement_state(target, peer, now).is_some()
    }

    /// Remote placement candidates in round-robin order for this request.
    pub(crate) fn destinations(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        now: u64,
    ) -> Vec<Ipv6Addr> {
        let Some((local_address, local, mut placements)) = self.placement_state(target, peer, now)
        else {
            return Vec::new();
        };
        if local {
            return vec![local_address];
        }
        self.rotate_placements(target, &mut placements);
        placements.into_iter().map(|p| p.address).collect()
    }

    /// A request from a mesh peer can terminate only on this server.
    #[cfg(test)]
    pub(crate) fn destination(
        &self,
        target: &ServiceTarget,
        peer: Option<IpAddr>,
        now: u64,
    ) -> Option<Ipv6Addr> {
        self.destinations(target, peer, now).into_iter().next()
    }

    /// Pick a placement for a server-attested invocation, rotating per target.
    pub(crate) fn select_placement(&self, app: &ProjectEnv, now: u64) -> Option<Placement> {
        let target: ServiceTarget = app.clone().into();
        let mut placements = self.service_placements(&target, now);
        self.rotate_placements(&target, &mut placements);
        placements.into_iter().next()
    }

    pub(crate) fn hostname(&self, target: &ServiceTarget, now: u64) -> String {
        let key = (target.environment().to_owned(), target.hostname(false));
        if self
            .current(now)
            .is_some_and(|v| v.names.get(&key) == Some(target))
        {
            key.1
        } else {
            target.hostname(true)
        }
    }

    /// Only the agent writes these append-only lists. The relay and DNS use
    /// the same array index for each address. A cached IP must never be
    /// reassigned to another database, even after the lease disappears.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn allocate_services(
        &mut self,
        files: &tako_network::node_config::protected::Directory,
    ) -> Result<(), String> {
        let view = self.view.as_mut().ok_or("missing private service view")?;
        view.slots.clear();
        view.hosts.clear();
        for (env, slot) in crate::compose_runtime::read_slots(files)? {
            let targets = view
                .placements
                .keys()
                .filter(|target| target.environment() == env);
            match allocate_environment(files, &env, slot, targets) {
                Ok(hosts) => {
                    view.slots.insert(slot, env);
                    view.hosts.extend(hosts);
                }
                Err(error) => {
                    tracing::warn!(environment = %env, %error, "Private service allocation failed")
                }
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", test))]
    fn scoped_address(
        &self,
        gateway: std::net::Ipv4Addr,
        name: &str,
        now: u64,
    ) -> Option<(std::net::Ipv4Addr, Vec<Placement>)> {
        let view = self.current(now)?;
        let [a, b, slot, _] = gateway.octets();
        let env = view.slots.get(&slot)?;
        let target = view.names.get(&(env.clone(), name.into()))?;
        let host = *view.hosts.get(target)?;
        Some((
            std::net::Ipv4Addr::new(a, b, slot, host),
            self.service_placements(target, now),
        ))
    }

    pub fn placements(&self, app: &ProjectEnv, now: u64) -> Vec<Placement> {
        self.service_placements(&app.clone().into(), now)
    }

    /// The network agent receives placement IDs from this server's
    /// protected local export. Match only admitted server identities and
    /// expire every answer with the export or membership, whichever is first.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn install_broker_dns(&mut self, export: &LocalServices, now: u64) {
        let Some(view) = self.view.as_mut() else {
            return;
        };
        view.broker_dns.clear();
        if export.brokers.is_empty() || export.validate(now).is_err() {
            return;
        }
        let expires_at = export.observed_at.saturating_add(15).min(view.valid_until);
        let deadline = view
            .deadline
            .min(Instant::now() + Duration::from_secs(expires_at.saturating_sub(now)));
        let mut members = BTreeMap::new();
        for (server_id, (ip, _)) in &view.servers {
            let (Ok(id), IpAddr::V6(address)) = (tako_broker::node_id(&server_id.to_string()), ip)
            else {
                return;
            };
            if members.insert(id, (server_id, address)).is_some() {
                return;
            }
        }
        for (host, ids) in &export.brokers {
            let placements = ids
                .iter()
                .filter_map(|id| {
                    let &(server_id, address) = members.get(id)?;
                    Some(Placement {
                        server_id: server_id.clone(),
                        address: *address,
                        expires_at,
                        deadline,
                    })
                })
                .collect();
            view.broker_dns.insert(host.clone(), placements);
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn broker_placements(&self, host: &str, now: u64) -> Vec<Placement> {
        let Some(view) = self.current(now) else {
            return vec![];
        };
        Self::live_placements(view, view.broker_dns.get(host), now)
    }

    pub(crate) fn service_placements(&self, app: &ServiceTarget, now: u64) -> Vec<Placement> {
        let Some(view) = self.current(now) else {
            return Vec::new();
        };
        Self::live_placements(view, view.placements.get(app), now)
    }

    fn live_placements(view: &View, rows: Option<&Vec<Placement>>, now: u64) -> Vec<Placement> {
        rows.into_iter()
            .flatten()
            .filter(|p| p.expires_at > now && Instant::now() < p.deadline)
            .cloned()
            .map(|mut p| {
                p.expires_at = p.expires_at.min(view.valid_until);
                p.deadline = p.deadline.min(view.deadline);
                p
            })
            .collect()
    }

    pub(crate) fn invocation_key(
        &self,
        call: &crate::native_invocation::SignedInvocation,
        target: &ProjectEnv,
        peer: IpAddr,
        now: u64,
    ) -> Option<tako_network::EnrollmentRequest> {
        if call.network != self.network
            || call.destination != self.local_server
            || &call.target != target
        {
            return None;
        }
        let view = self.current(now)?;
        let (address, key) = view.servers.get(&call.server)?;
        // The signing server attests to socket-authenticated app identity. A
        // caller need not advertise an HTTP service (workers can call too).
        if *address != peer {
            return None;
        }
        Some(key.clone())
    }

    pub(crate) fn revoked_servers(
        &self,
        now: u64,
        min_age: Duration,
    ) -> impl Iterator<Item = &DeviceId> {
        self.current(now)
            .into_iter()
            .flat_map(|v| &v.revoked)
            .filter_map(move |(id, since)| {
                (now.saturating_sub(*since) >= min_age.as_secs()).then_some(id)
            })
    }

    /// Every effective server's private address, by device ID.
    pub(crate) fn server_addresses(&self, now: u64) -> Vec<(String, IpAddr)> {
        self.current(now).map_or_else(Vec::new, |view| {
            view.servers
                .iter()
                .map(|(id, (address, _))| (id.to_string(), *address))
                .collect()
        })
    }

    /// The private address of an effective server of the network, by device ID.
    pub(crate) fn server_address_by_id(&self, server: &str, now: u64) -> Option<IpAddr> {
        let view = self.current(now)?;
        view.servers
            .iter()
            .find(|(id, _)| id.to_string() == server)
            .map(|(_, (address, _))| *address)
    }

    /// Whether `peer` is the private address of an effective server.
    pub(crate) fn is_server_address(&self, peer: IpAddr, now: u64) -> bool {
        self.current(now)
            .is_some_and(|view| view.servers.values().any(|(address, _)| *address == peer))
    }

    /// Current WireGuard address of the uniquely named server.
    #[cfg(any(target_os = "linux", test))]
    pub fn server_address(&self, label: &str, now: u64) -> Option<Ipv6Addr> {
        self.current(now)?.server_names.get(label).copied()
    }

    pub fn admits(&self, destination: IpAddr, peer: IpAddr, now: u64) -> bool {
        let Some(view) = self.current(now) else {
            return false;
        };
        destination == IpAddr::V6(view.address) && view.peers.contains(&peer)
    }

    pub fn route(
        &self,
        authority: &str,
        destination: IpAddr,
        peer: IpAddr,
        now: u64,
    ) -> PrivateRoute {
        let destination = destination.to_canonical();
        let peer = peer.to_canonical();
        let app = match classify_host(authority) {
            ServiceHost::Public => return PrivateRoute::Public,
            ServiceHost::Reserved | ServiceHost::Server(_) => return PrivateRoute::Forbidden,
            ServiceHost::Project(app) => app,
        };
        if !self.admits(destination, peer, now) {
            return PrivateRoute::Forbidden;
        }
        let placements = self.placements(&app, now);
        if placements.iter().any(|p| p.server_id == self.local_server) {
            return PrivateRoute::Local(app.into());
        }
        PrivateRoute::Unavailable
    }
}

#[cfg(any(target_os = "linux", test))]
fn allocate_environment<'a>(
    files: &tako_network::node_config::protected::Directory,
    env: &str,
    slot: u8,
    targets: impl Iterator<Item = &'a ServiceTarget>,
) -> Result<BTreeMap<ServiceTarget, u8>, String> {
    let filename = format!("service-addresses-{slot}.json");
    let mut book: Vec<(String, u16)> = if files.exists(&filename).map_err(|e| e.to_string())? {
        serde_json::from_slice(&files.read(&filename, 65536).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    let old_count = book.len();
    let mut index = BTreeMap::new();
    for (i, (name, port)) in book.iter().enumerate() {
        let target = name
            .parse::<ServiceTarget>()
            .map_err(|_| "invalid service allocation")?;
        if i >= MAX_PRIVATE_SERVICES_PER_ENV
            || target.environment() != env
            || target.tcp_port().unwrap_or(80) != *port
            || index.insert(target, 128 + i as u8).is_some()
        {
            return Err("invalid private address book".into());
        }
    }

    let mut hosts = BTreeMap::new();
    let mut omitted = 0;
    for target in targets {
        let host = if let Some(host) = index.get(target) {
            *host
        } else if book.len() < MAX_PRIVATE_SERVICES_PER_ENV {
            let host = 128 + book.len() as u8;
            book.push((target.clone().into(), target.tcp_port().unwrap_or(80)));
            host
        } else {
            omitted += 1;
            continue;
        };
        hosts.insert(target.clone(), host);
    }
    if book.len() != old_count {
        let bytes = serde_json::to_vec(&book).map_err(|e| e.to_string())?;
        files.write(&filename, &bytes).map_err(|e| e.to_string())?;
    }
    if omitted != 0 {
        tracing::warn!(
            environment = env,
            omitted,
            "Private service address space is full"
        );
    }
    Ok(hosts)
}

#[cfg(test)]
pub(crate) mod tests;
