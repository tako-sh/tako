//! PQ key renewal shared by the local interface and rootless SSH transport.
use super::{Profile, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use tako_network::{DeviceId, LocalDeviceKeys, RequestId, ServerInfo, transport::Lease};
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    profile: Profile,
    private_keys: Zeroizing<Vec<u8>>,
}

impl Credentials {
    pub fn new(profile: &Profile, keys: &LocalDeviceKeys) -> Result<Self> {
        profile.validate(keys)?;
        Ok(Self {
            profile: profile.clone(),
            private_keys: keys.to_private_bytes()?,
        })
    }

    pub fn validate(&self) -> Result<LocalDeviceKeys> {
        let keys = LocalDeviceKeys::from_private_bytes(&self.private_keys)?;
        self.profile.validate(&keys)?;
        let id = self
            .profile
            .request()
            .device_id_for(&self.profile.snapshot().network.id)?;
        if !self
            .profile
            .snapshot()
            .permissions(&id, super::now()?)?
            .is_full()
        {
            return Err("Deploy clients cannot open network tunnels".into());
        }
        Ok(keys)
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }
}

struct Job {
    peer: DeviceId,
    info: ServerInfo,
    generation: RequestId,
}

pub(super) struct Renewals {
    jobs: mpsc::SyncSender<Job>,
    results: mpsc::Receiver<(DeviceId, tako_network::api::RuntimeResult<Lease>)>,
    peers: BTreeMap<DeviceId, ServerInfo>,
    pending: BTreeSet<DeviceId>,
    retry: BTreeMap<DeviceId, Instant>,
    leases: BTreeMap<DeviceId, Lease>,
    cursor: Option<DeviceId>,
}

impl Renewals {
    pub fn new(credentials: Credentials, only: Option<&DeviceId>) -> Result<Self> {
        let keys = Arc::new(credentials.validate()?);
        let mut peers = super::client::trusted_servers(&credentials.profile)?;
        if let Some(only) = only {
            peers.retain(|id, _| id == only);
        }
        if peers.is_empty() || peers.len() > 256 {
            return Err("Invalid tunnel server roster".into());
        }
        let network = credentials.profile.snapshot().network.id.clone();
        let kind = credentials.profile.request().kind;
        let (jobs, incoming) = mpsc::sync_channel::<Job>(16);
        let incoming = Arc::new(Mutex::new(incoming));
        let (results, completed) = mpsc::sync_channel(16);
        for index in 0..peers.len().min(4) {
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
                        let result = tako_network::transport::exchange(
                            &keys,
                            &network,
                            kind,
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
            jobs,
            results: completed,
            peers,
            pending: BTreeSet::new(),
            retry: BTreeMap::new(),
            leases: BTreeMap::new(),
            cursor: None,
        })
    }

    pub fn leases(&self) -> &BTreeMap<DeviceId, Lease> {
        &self.leases
    }

    pub fn tick(&mut self) -> Result<()> {
        let now = super::now()?;
        while let Ok((peer, result)) = self.results.try_recv() {
            self.pending.remove(&peer);
            self.retry.insert(
                peer.clone(),
                Instant::now() + Duration::from_secs(tako_network::transport::RECHECK_SECONDS),
            );
            match result {
                Ok(mut lease) if lease.valid(now) => {
                    lease.preserve_deadline(self.leases.get(&peer));
                    self.leases.insert(peer, lease);
                }
                Ok(_) => (),
                Err(error) => tracing::debug!(%peer, %error, "post-quantum tunnel renewal pending"),
            }
        }
        self.leases.retain(|_, lease| lease.valid(now));
        let cursor = self.cursor.clone();
        for (id, info) in tako_network::transport::renewal_order(&self.peers, cursor.as_ref()) {
            if self.pending.contains(id)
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
                generation: Lease::request_generation(self.leases.get(id), now)?,
            };
            match self.jobs.try_send(job) {
                Ok(()) => {
                    self.pending.insert(id.clone());
                    self.cursor = Some(id.clone());
                }
                Err(mpsc::TrySendError::Full(_)) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("Tunnel key workers stopped".into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_lease_is_rechecked_without_rotating_until_refresh_is_due() {
        let fixture = super::super::tests::fixture();
        let peers = super::super::client::trusted_servers(&fixture.profile).unwrap();
        let id = peers.keys().next().unwrap().clone();
        let now = super::super::now().unwrap();
        let lease = Lease::issue(RequestId::random().unwrap(), now, None).unwrap();
        let (jobs, queued) = mpsc::sync_channel(16);
        let (completed, results) = mpsc::sync_channel(16);
        let mut renewals = Renewals {
            jobs,
            results,
            peers,
            pending: BTreeSet::new(),
            retry: BTreeMap::new(),
            leases: BTreeMap::from([(id.clone(), lease.clone())]),
            cursor: None,
        };
        renewals.tick().unwrap();
        let job = queued.try_recv().unwrap();
        assert_eq!(job.generation, lease.generation);
        completed.send((id.clone(), Ok(lease.clone()))).unwrap();
        renewals.tick().unwrap();
        assert!(
            queued.try_recv().is_err(),
            "successful checks must be rate limited"
        );
        renewals.retry.clear();
        renewals.tick().unwrap();
        let job = queued.try_recv().unwrap();
        assert_eq!(job.generation, lease.generation);
        // A restarted responder has no key to reuse, even for the same request
        // generation. The replacement must reach the data-plane owner.
        let recovered = Lease::issue(job.generation, now, None).unwrap();
        completed.send((id.clone(), Ok(recovered.clone()))).unwrap();
        renewals.tick().unwrap();
        assert_eq!(renewals.leases[&id].key, recovered.key);
        assert_ne!(renewals.leases[&id].key, lease.key);
    }

    #[test]
    fn failed_peers_cannot_starve_the_rest_of_a_full_renewal_queue() {
        let fixture = super::super::tests::fixture();
        let info = super::super::client::trusted_servers(&fixture.profile)
            .unwrap()
            .into_values()
            .next()
            .unwrap();
        let peers = (1..=48)
            .map(|id| (format!("{id:064x}").parse().unwrap(), info.clone()))
            .collect();
        let (jobs, queued) = mpsc::sync_channel(16);
        let (completed, results) = mpsc::sync_channel(16);
        let mut renewals = Renewals {
            jobs,
            results,
            peers,
            pending: BTreeSet::new(),
            retry: BTreeMap::new(),
            leases: BTreeMap::new(),
            cursor: None,
        };
        let mut visited = BTreeSet::new();
        for _ in 0..3 {
            renewals.tick().unwrap();
            assert_eq!(renewals.pending.len(), 16);
            for job in queued.try_iter() {
                assert!(
                    visited.insert(job.peer.clone()),
                    "a failed peer jumped the queue"
                );
                completed
                    .send((job.peer, Err(tako_network::api::RuntimeError::Transport)))
                    .unwrap();
            }
            // Make every failed peer immediately eligible again, simulating
            // slow workers whose requests outlast the retry interval.
            for (peer, _) in renewals.results.try_iter() {
                renewals.pending.remove(&peer);
            }
        }
        assert_eq!(visited.len(), 48);
        renewals.tick().unwrap();
        assert_eq!(
            queued.try_iter().count(),
            16,
            "renewals wrap to the first peer"
        );
    }
}
