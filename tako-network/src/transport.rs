//! Short-lived WireGuard PSKs carried by the pinned post-quantum control channel.
//!
//! Each peer has an independent random key. HPKE additionally binds its delivery
//! to the recipient, network, server, generation and deadline. Keys live only in
//! memory; an absent or expired lease never means an all-zero WireGuard PSK.
use std::{
    fmt,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    DeviceId, EncryptionPublicKey, LocalDeviceKeys, NetworkId, RequestId, Result, error::invalid,
    sealed::SealedValue,
};

pub const LEASE_SECONDS: u64 = 180;
pub const REFRESH_SECONDS: u64 = 60;
pub const RECHECK_SECONDS: u64 = 10;

/// Resume after the last queued peer so failures cannot monopolize a bounded
/// renewal queue. A removed cursor still gives a stable place to resume.
pub fn renewal_order<'a, T>(
    peers: &'a std::collections::BTreeMap<DeviceId, T>,
    after: Option<&'a DeviceId>,
) -> impl Iterator<Item = (&'a DeviceId, &'a T)> {
    peers
        .iter()
        .filter(move |(id, _)| after.is_none_or(|last| *id > last))
        .chain(
            peers
                .iter()
                .filter(move |(id, _)| after.is_some_and(|last| *id <= last)),
        )
}

#[derive(Clone, PartialEq, Eq)]
pub struct PresharedKey(Zeroizing<[u8; 32]>);

impl PresharedKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| invalid("tunnel key", "expected 32 bytes"))?;
        if bytes == [0; 32] {
            return Err(invalid(
                "tunnel key",
                "zero disables post-quantum protection",
            ));
        }
        Ok(Self(Zeroizing::new(bytes)))
    }

    pub fn from_base64(value: &str) -> Result<Self> {
        if value.len() != 44 {
            return Err(invalid("tunnel key", "invalid encoding"));
        }
        let bytes = Zeroizing::new(
            STANDARD
                .decode(value)
                .map_err(|_| invalid("tunnel key", "invalid encoding"))?,
        );
        if STANDARD.encode(&*bytes) != value {
            return Err(invalid("tunnel key", "noncanonical encoding"));
        }
        Self::from_bytes(&bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
    pub fn to_base64(&self) -> Zeroizing<String> {
        Zeroizing::new(STANDARD.encode(self.0.as_slice()))
    }
}

impl fmt::Debug for PresharedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PresharedKey([redacted])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub generation: RequestId,
    pub expires_at: u64,
    pub key: PresharedKey,
    deadline: Instant,
}

impl Lease {
    pub fn issue(generation: RequestId, now: u64, member_expires_at: Option<u64>) -> Result<Self> {
        let expires_at = now
            .checked_add(LEASE_SECONDS)
            .ok_or_else(|| invalid("tunnel lease", "invalid clock"))?
            .min(member_expires_at.unwrap_or(u64::MAX));
        let random = crate::sealed::random_content_key()?;
        Self::new(
            generation,
            expires_at,
            PresharedKey::from_bytes(random.as_slice())?,
            now,
        )
    }

    fn new(generation: RequestId, expires_at: u64, key: PresharedKey, now: u64) -> Result<Self> {
        if expires_at <= now || expires_at.saturating_sub(now) > LEASE_SECONDS + 120 {
            return Err(invalid("tunnel lease", "invalid deadline"));
        }
        Ok(Self {
            generation,
            expires_at,
            key,
            deadline: Instant::now() + Duration::from_secs((expires_at - now).min(LEASE_SECONDS)),
        })
    }

    pub fn valid(&self, now: u64) -> bool {
        now < self.expires_at && Instant::now() < self.deadline
    }

    pub fn needs_refresh(&self, now: u64) -> bool {
        self.expires_at.saturating_sub(now) <= LEASE_SECONDS - REFRESH_SECONDS
            || self.deadline.saturating_duration_since(Instant::now())
                <= Duration::from_secs(LEASE_SECONDS - REFRESH_SECONDS)
    }

    /// Rechecking a live generation restores a responder that lost its keys
    /// on restart, without rotating a healthy session or extending its life.
    pub fn request_generation(current: Option<&Self>, now: u64) -> Result<RequestId> {
        match current.filter(|lease| lease.valid(now) && !lease.needs_refresh(now)) {
            Some(lease) => Ok(lease.generation.clone()),
            None => RequestId::random(),
        }
    }

    pub fn preserve_deadline(&mut self, previous: Option<&Self>) {
        if let Some(previous) = previous
            && self.generation == previous.generation
            && self.expires_at == previous.expires_at
            && self.key == previous.key
        {
            self.deadline = self.deadline.min(previous.deadline);
        }
    }

    pub fn seal(
        &self,
        network: &NetworkId,
        server: &DeviceId,
        peer: &DeviceId,
        recipient: &EncryptionPublicKey,
    ) -> Result<SealedLease> {
        Ok(SealedLease {
            generation: self.generation.clone(),
            expires_at: self.expires_at,
            key: SealedValue::seal(
                recipient,
                self.key.as_bytes(),
                &context(network, server, peer, &self.generation, self.expires_at),
            )?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedLease {
    pub generation: RequestId,
    pub expires_at: u64,
    pub key: SealedValue,
}

impl SealedLease {
    pub fn open(
        &self,
        keys: &LocalDeviceKeys,
        network: &NetworkId,
        server: &DeviceId,
        peer: &DeviceId,
        generation: &RequestId,
        now: u64,
    ) -> Result<Lease> {
        if generation != &self.generation {
            return Err(invalid("tunnel lease", "unexpected generation"));
        }
        let bytes = self.key.open(
            keys,
            &context(network, server, peer, generation, self.expires_at),
        )?;
        Lease::new(
            generation.clone(),
            self.expires_at,
            PresharedKey::from_bytes(&bytes)?,
            now,
        )
    }
}

fn context(
    network: &NetworkId,
    server: &DeviceId,
    peer: &DeviceId,
    generation: &RequestId,
    expires_at: u64,
) -> Vec<u8> {
    let mut bytes = b"tako-wireguard-psk-v0\0".to_vec();
    bytes.extend_from_slice(network.as_bytes());
    bytes.extend_from_slice(server.as_bytes());
    bytes.extend_from_slice(peer.as_bytes());
    bytes.extend_from_slice(generation.as_bytes());
    bytes.extend_from_slice(&expires_at.to_be_bytes());
    bytes
}

/// One fresh TLS 1.3 hybrid connection per renewal, with no session resumption.
/// No part of this exchange depends on the WireGuard connection being usable.
pub fn exchange(
    keys: &LocalDeviceKeys,
    network: &NetworkId,
    kind: crate::DeviceKind,
    server: &DeviceId,
    info: &crate::ServerInfo,
    generation: RequestId,
) -> crate::api::RuntimeResult<Lease> {
    use crate::api::{RpcRequest, RpcResponse, RuntimeError, SignedRequest};
    let signed = SignedRequest::sign(
        keys,
        network.clone(),
        server.clone(),
        kind,
        now()?,
        RpcRequest::WireguardKey {
            generation: generation.clone(),
        },
    )?;
    let RpcResponse::WireguardKey(sealed) = post(&signed, info, 8192)? else {
        return Err(RuntimeError::Invalid("unexpected tunnel key response"));
    };
    Ok(sealed.open(keys, network, server, &signed.signer, &generation, now()?)?)
}

pub fn pull_replica(
    keys: &LocalDeviceKeys,
    network: &NetworkId,
    server: &DeviceId,
    info: &crate::ServerInfo,
    known: Option<[u8; 32]>,
) -> crate::api::RuntimeResult<crate::api::ReplicaReply> {
    use crate::api::{
        MAX_REPLICA_RESPONSE_BYTES, ReplicaReply, RpcRequest, RpcResponse, RuntimeError,
        SignedRequest,
    };
    let signed = SignedRequest::sign(
        keys,
        network.clone(),
        server.clone(),
        crate::DeviceKind::Server,
        now()?,
        RpcRequest::Replicate { known },
    )?;
    let RpcResponse::Replica(reply) = post(&signed, info, MAX_REPLICA_RESPONSE_BYTES)? else {
        return Err(RuntimeError::Invalid("unexpected peer response"));
    };
    if let ReplicaReply::State { digest, state, .. } = &reply {
        let received = match state {
            Some(state) => Some(ReplicaReply::digest(state)?),
            None => known,
        };
        if received != Some(*digest) {
            return Err(RuntimeError::Invalid("peer state digest mismatch"));
        }
    }
    Ok(reply)
}

fn now() -> crate::api::RuntimeResult<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| crate::api::RuntimeError::Invalid("clock predates Unix epoch"))?
        .as_secs())
}

fn post(
    signed: &crate::api::SignedRequest,
    info: &crate::ServerInfo,
    max_bytes: usize,
) -> crate::api::RuntimeResult<crate::api::RpcResponse> {
    use crate::api::RuntimeError;
    use std::io::Read;

    info.validate()?;
    let host = format!(
        "node-{}.{}.tako.internal",
        &signed.server_id.to_string()[..32],
        signed.network_id
    );
    let tls = crate::tls::client_config(
        info.https_certificate_pem
            .as_ref()
            .ok_or(RuntimeError::Invalid("server lacks pinned certificate"))?
            .as_bytes(),
    )?;
    let client = reqwest::blocking::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(
            &host,
            std::net::SocketAddr::new(info.wireguard_endpoint.ip(), info.https_port),
        )
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| RuntimeError::Transport)?;
    let response = client
        .post(format!(
            "https://{host}:{}{}",
            info.https_port,
            signed.request.path()
        ))
        .json(signed)
        .send()
        .map_err(|_| RuntimeError::Transport)?;
    if !response.status().is_success() {
        return Err(RuntimeError::Denied);
    }
    let mut bytes = Vec::new();
    response
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RuntimeError::Transport)?;
    if bytes.len() > max_bytes {
        return Err(RuntimeError::Capacity("native peer response"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceKind;

    #[test]
    fn sealed_lease_binds_the_recipient_generation_deadline_and_both_peers() {
        let network = NetworkId::random().unwrap();
        let server_keys = LocalDeviceKeys::generate().unwrap();
        let keys = LocalDeviceKeys::generate().unwrap();
        let server = server_keys.device_id(&network, DeviceKind::Server).unwrap();
        let peer = keys.device_id(&network, DeviceKind::Laptop).unwrap();
        let generation = RequestId::random().unwrap();
        let lease = Lease::issue(generation.clone(), 100, None).unwrap();
        let sealed = lease
            .seal(
                &network,
                &server,
                &peer,
                &keys.encryption_public_key().unwrap(),
            )
            .unwrap();
        let opened = sealed
            .open(&keys, &network, &server, &peer, &generation, 100)
            .unwrap();
        assert_eq!(opened.key, lease.key);
        assert!(opened.valid(279));
        assert!(!opened.valid(280));
        assert!(!opened.needs_refresh(100));
        assert!(opened.needs_refresh(160));
        assert!(
            sealed
                .open(&keys, &network, &peer, &server, &generation, 100)
                .is_err()
        );
        assert!(
            sealed
                .open(
                    &keys,
                    &NetworkId::random().unwrap(),
                    &server,
                    &peer,
                    &generation,
                    100
                )
                .is_err()
        );
        assert!(
            sealed
                .open(&server_keys, &network, &server, &peer, &generation, 100)
                .is_err()
        );
        assert!(
            sealed
                .open(
                    &keys,
                    &network,
                    &server,
                    &peer,
                    &RequestId::random().unwrap(),
                    100
                )
                .is_err()
        );
        assert!(
            sealed
                .open(&keys, &network, &server, &peer, &generation, 280)
                .is_err()
        );
        let mut changed = sealed;
        changed.expires_at += 1;
        assert!(
            changed
                .open(&keys, &network, &server, &peer, &generation, 100)
                .is_err()
        );
    }

    #[test]
    fn rechecks_reuse_generation_and_cannot_extend_the_monotonic_deadline() {
        let mut original = Lease::issue(RequestId::random().unwrap(), 100, None).unwrap();
        original.deadline = Instant::now() + Duration::from_secs(150);
        assert_eq!(
            Lease::request_generation(Some(&original), 110).unwrap(),
            original.generation
        );
        assert_ne!(
            Lease::request_generation(Some(&original), 160).unwrap(),
            original.generation
        );
        let mut checked = Lease::new(
            original.generation.clone(),
            original.expires_at,
            original.key.clone(),
            90,
        )
        .unwrap();
        assert!(checked.deadline > original.deadline);
        checked.preserve_deadline(Some(&original));
        assert_eq!(checked.deadline, original.deadline);
        let mut recovered = Lease::issue(original.generation.clone(), 110, None).unwrap();
        recovered.preserve_deadline(Some(&original));
        assert_ne!(recovered.key, original.key);
        assert!(recovered.deadline > original.deadline);
    }

    #[test]
    fn keys_are_independent_nonzero_and_never_debugged() {
        let a = Lease::issue(RequestId::random().unwrap(), 1, Some(50)).unwrap();
        let b = Lease::issue(RequestId::random().unwrap(), 1, None).unwrap();
        assert_ne!(a.key, b.key);
        assert_eq!(a.expires_at, 50);
        assert_eq!(
            PresharedKey::from_base64(&a.key.to_base64()).unwrap(),
            a.key
        );
        assert_eq!(format!("{:?}", a.key), "PresharedKey([redacted])");
        assert!(PresharedKey::from_bytes(&[0; 32]).is_err());
        assert!(PresharedKey::from_bytes(&[1; 31]).is_err());
        assert!(PresharedKey::from_base64(&STANDARD.encode([0; 32])).is_err());
        assert!(Lease::issue(RequestId::random().unwrap(), 50, Some(50)).is_err());
        assert!(Lease::issue(RequestId::random().unwrap(), u64::MAX, None).is_err());
    }
}
