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
        })
    }

    pub fn leases(&self) -> &BTreeMap<DeviceId, Lease> {
        &self.leases
    }

    pub fn tick(&mut self) -> Result<()> {
        let now = super::now()?;
        self.leases.retain(|_, lease| lease.valid(now));
        while let Ok((peer, result)) = self.results.try_recv() {
            self.pending.remove(&peer);
            self.retry
                .insert(peer.clone(), Instant::now() + Duration::from_secs(5));
            match result {
                Ok(lease) if lease.valid(now) => {
                    self.leases.insert(peer, lease);
                }
                Ok(_) => (),
                Err(error) => tracing::debug!(%peer, %error, "post-quantum tunnel renewal pending"),
            }
        }
        for (id, info) in &self.peers {
            if self.pending.contains(id)
                || self
                    .leases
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
