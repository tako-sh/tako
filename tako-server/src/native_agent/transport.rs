//! Bounded background renewals keep network I/O out of the authority worker.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use tako_network::{
    DeviceId, LocalDeviceKeys, MemberKind, NetworkId, RegistrySnapshot, RequestId, ServerInfo,
    api::RuntimeResult,
    corrosion::RegistryStore,
    runtime::ServerRuntime,
    transport::{Lease, exchange},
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
            self.retry
                .insert(peer.clone(), Instant::now() + Duration::from_secs(5));
            match result.and_then(|lease| runtime.install_tunnel_lease(peer.clone(), lease, now)) {
                Ok(()) => {
                    self.retry.remove(&peer);
                }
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
        for (id, member) in tako_network::transport::renewal_order(&effective, cursor.as_ref()) {
            let MemberKind::Server(info) = &member.kind else {
                continue;
            };
            if id <= &self.local
                || !member.permissions.is_full()
                || self.pending.contains(id)
                || leases
                    .get(id)
                    .is_some_and(|lease| !lease.needs_refresh(now))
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
                generation: RequestId::random()?,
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
