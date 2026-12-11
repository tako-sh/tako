//! Bounded background exchanges keep network I/O out of the authority worker.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use tako_network::{
    DeviceId, LocalDeviceKeys, MemberKind, NetworkId, RegistrySnapshot, RequestId, ServerInfo,
    api::{ReplicaReply, RuntimeResult},
    registry_store::{RedbStore, RegistryStore},
    runtime::ServerRuntime,
    services::ServiceLease,
    transport::{Lease, exchange, pull_replica, renewal_order},
};

struct Job {
    peer: DeviceId,
    info: ServerInfo,
    generation: RequestId,
}

pub(super) struct Renewals {
    local: DeviceId,
    jobs: mpsc::SyncSender<Job>,
    completed: mpsc::Receiver<(DeviceId, RuntimeResult<Lease>)>,
    pending: BTreeSet<DeviceId>,
    retry: BTreeMap<DeviceId, Instant>,
    cursor: Option<DeviceId>,
}

impl Renewals {
    pub fn new(
        keys: LocalDeviceKeys,
        network: NetworkId,
        local: DeviceId,
    ) -> std::io::Result<Self> {
        let keys = Arc::new(keys);
        let (jobs, incoming) = mpsc::sync_channel::<Job>(16);
        let incoming = Arc::new(Mutex::new(incoming));
        let (results, completed) = mpsc::sync_channel(16);
        for index in 0..4 {
            let incoming = incoming.clone();
            let results = results.clone();
            let keys = keys.clone();
            let network = network.clone();
            std::thread::Builder::new()
                .name(format!("tunnel-key-{index}"))
                .spawn(move || {
                    loop {
                        let job = incoming.lock().unwrap_or_else(|p| p.into_inner()).recv();
                        let Ok(job) = job else {
                            break;
                        };
                        let result = exchange(
                            &keys,
                            &network,
                            tako_network::DeviceKind::Server,
                            &job.peer,
                            &job.info,
                            job.generation,
                        );
                        if results.send((job.peer, result)).is_err() {
                            break;
                        }
                    }
                })?;
        }
        Ok(Self {
            local,
            jobs,
            completed,
            pending: BTreeSet::new(),
            retry: BTreeMap::new(),
            cursor: None,
        })
    }

    pub fn drain<S: RegistryStore>(&mut self, runtime: &mut ServerRuntime<S>, now: u64) {
        while let Ok((peer, result)) = self.completed.try_recv() {
            self.pending.remove(&peer);
            self.retry.insert(
                peer.clone(),
                Instant::now() + Duration::from_secs(tako_network::transport::RECHECK_SECONDS),
            );
            match result.and_then(|lease| runtime.install_tunnel_lease(peer.clone(), lease, now)) {
                Ok(()) => (),
                Err(error) => {
                    tracing::warn!(%peer, %error, "post-quantum tunnel key renewal pending")
                }
            }
        }
    }

    pub fn request(
        &mut self,
        snapshot: &RegistrySnapshot,
        leases: &BTreeMap<DeviceId, Lease>,
        now: u64,
    ) -> super::Result<()> {
        let effective = snapshot.effective_members(now)?;
        self.retry.retain(|id, _| effective.contains_key(id));
        if !effective
            .get(&self.local)
            .is_some_and(|member| member.permissions.is_full())
        {
            return Ok(());
        }
        let cursor = self.cursor.clone();
        for (id, member) in renewal_order(&effective, cursor.as_ref()) {
            let MemberKind::Server(info) = &member.kind else {
                continue;
            };
            if id <= &self.local
                || !member.permissions.is_full()
                || self.pending.contains(id)
                || self
                    .retry
                    .get(id)
                    .is_some_and(|retry| *retry > Instant::now())
            {
                continue;
            }
            let job = Job {
                peer: id.clone(),
                info: info.clone(),
                generation: Lease::request_generation(leases.get(id), now)?,
            };
            match self.jobs.try_send(job) {
                Ok(()) => {
                    self.pending.insert(id.clone());
                    self.cursor = Some(id.clone());
                }
                Err(mpsc::TrySendError::Full(_)) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(super::AgentError::Invalid("tunnel key workers unavailable"));
                }
            }
        }
        Ok(())
    }
}

const REPLICA_INTERVAL: Duration = Duration::from_secs(4);
const REPLICA_MAX_BACKOFF: Duration = Duration::from_secs(60);

struct Pull {
    peer: DeviceId,
    info: ServerInfo,
    known: Option<[u8; 32]>,
}

#[derive(Default)]
struct ReplicaPeer {
    digest: Option<[u8; 32]>,
    lease: Option<ServiceLease>,
    next: Option<Instant>,
    failures: u32,
}

pub(super) struct Replication {
    local: DeviceId,
    jobs: mpsc::SyncSender<Pull>,
    completed: mpsc::Receiver<(DeviceId, RuntimeResult<ReplicaReply>)>,
    peers: BTreeMap<DeviceId, ReplicaPeer>,
    pending: BTreeSet<DeviceId>,
    cursor: Option<DeviceId>,
}

impl Replication {
    pub fn new(
        keys: LocalDeviceKeys,
        network: NetworkId,
        local: DeviceId,
    ) -> std::io::Result<Self> {
        let keys = Arc::new(keys);
        let (jobs, incoming) = mpsc::sync_channel::<Pull>(4);
        let incoming = Arc::new(Mutex::new(incoming));
        let (results, completed) = mpsc::sync_channel(2);
        for index in 0..2 {
            let incoming = incoming.clone();
            let results = results.clone();
            let keys = keys.clone();
            let network = network.clone();
            std::thread::Builder::new()
                .name(format!("network-sync-{index}"))
                .spawn(move || {
                    loop {
                        let job = incoming.lock().unwrap_or_else(|p| p.into_inner()).recv();
                        let Ok(job) = job else { break };
                        let result = pull_replica(&keys, &network, &job.peer, &job.info, job.known);
                        if results.send((job.peer, result)).is_err() {
                            break;
                        }
                    }
                })?;
        }
        Ok(Self {
            local,
            jobs,
            completed,
            peers: BTreeMap::new(),
            pending: BTreeSet::new(),
            cursor: None,
        })
    }

    pub fn drain(&mut self, runtime: &mut ServerRuntime<RedbStore>, now: u64) -> super::Result<()> {
        while let Ok((peer, result)) = self.completed.try_recv() {
            self.pending.remove(&peer);
            // A preceding merge can change membership. Check the peer against
            // current authority before accepting each fetched snapshot.
            let snapshot = runtime.desired_host_state(now)?.snapshot;
            let members = snapshot.effective_members(now)?;
            if !members.contains_key(&self.local) {
                continue;
            }
            let Some(member) = members.get(&peer).filter(|member| {
                matches!(member.kind, MemberKind::Server(_)) && member.permissions.is_full()
            }) else {
                self.peers.remove(&peer);
                continue;
            };
            let cache = self.peers.entry(peer.clone()).or_default();
            cache.next = Some(Instant::now() + REPLICA_INTERVAL);
            match result {
                Ok(ReplicaReply::State {
                    digest,
                    state,
                    lease,
                }) => {
                    if let Some(state) = state {
                        match runtime.merge_replica(state) {
                            Ok(()) => (),
                            Err(error) if error.journal_needs_reopen() => return Err(error.into()),
                            Err(error) => {
                                tracing::warn!(%peer, %error, "network snapshot rejected");
                                continue;
                            }
                        }
                    }
                    cache.digest = Some(digest);
                    cache.failures = 0;
                    cache.lease = lease.filter(|lease| {
                        lease
                            .verify_member(&snapshot.network.id, member, now)
                            .is_ok()
                    });
                }
                Ok(ReplicaReply::Denied { revocations }) => {
                    cache.lease = None;
                    if let Err(error) = runtime.merge_replica_denials(revocations) {
                        if error.journal_needs_reopen() {
                            return Err(error.into());
                        }
                        tracing::warn!(%peer, %error, "network denial rejected");
                    }
                }
                Err(error) => {
                    cache.failures = (cache.failures + 1).min(4);
                    let delay = (REPLICA_INTERVAL * (1 << cache.failures)).min(REPLICA_MAX_BACKOFF);
                    cache.next = Some(Instant::now() + delay);
                    tracing::debug!(%peer, %error, "network sync pending");
                }
            }
        }
        Ok(())
    }

    pub fn request(&mut self, snapshot: &RegistrySnapshot, now: u64) -> super::Result<()> {
        let effective = snapshot.effective_members(now)?;
        self.peers.retain(|id, _| effective.contains_key(id));
        let cursor = self.cursor.clone();
        let current = Instant::now();
        for (peer, member) in renewal_order(&effective, cursor.as_ref()) {
            let MemberKind::Server(info) = &member.kind else {
                continue;
            };
            if peer == &self.local || !member.permissions.is_full() || self.pending.contains(peer) {
                continue;
            }
            let cache = self.peers.entry(peer.clone()).or_default();
            if cache.next.is_some_and(|next| next > current) {
                continue;
            }
            match self.jobs.try_send(Pull {
                peer: peer.clone(),
                info: info.clone(),
                known: cache.digest,
            }) {
                Ok(()) => {
                    self.pending.insert(peer.clone());
                    self.cursor = Some(peer.clone());
                }
                Err(mpsc::TrySendError::Full(_)) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(super::AgentError::Invalid(
                        "network sync workers unavailable",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn leases(
        &self,
        registry: &RegistrySnapshot,
        now: u64,
    ) -> super::Result<Vec<ServiceLease>> {
        let effective = registry.effective_members(now)?;
        Ok(self
            .peers
            .iter()
            .filter_map(|(peer, cache)| {
                let lease = cache.lease.as_ref()?;
                lease
                    .verify_member(&registry.network.id, effective.get(peer)?, now)
                    .ok()?;
                Some(lease.clone())
            })
            .collect())
    }
}
