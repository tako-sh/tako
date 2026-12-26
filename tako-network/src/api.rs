//! Bounded, signed native RPC messages shared by clients and server transports.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    DeviceId, DeviceKind, EnrollmentRequest, LocalDeviceKeys, Member, MemberKind, NetworkId,
    NetworkPublicProfile, PendingApprovalProfile, Permissions, ProjectEnv, RegistrySnapshot,
    RequestId, Revocation, RevocationId, WgChallenge, WgProof, registry_store::ReplicaSnapshot,
    services::ServiceLease,
};

pub const RPC_NAMESPACE: &str = "tako-network-rpc-v0";
// A maximum-size admission record still needs the outer hybrid signature and
// RPC framing. Keep the record/storage limits independent of transport overhead.
pub const MAX_RPC_BYTES: usize = crate::registry_store::MAX_RECORD_BYTES + 16 * 1024;
pub const MAX_SIGNATURE_BYTES: usize = crate::signature::MAX_SIGNATURE_BYTES;
/// Largest body a native management listener relays to a client. Snapshot
/// readers must accept at least this much; the registry projection inside is
/// bounded by `registry_store::MAX_REGISTRY_BYTES`.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_REPLICA_RESPONSE_BYTES: usize = crate::registry_store::MAX_REGISTRY_BYTES
    + crate::shared::MAX_SHARED_BYTES
    + crate::services::MAX_LEASE_BYTES
    + 1024;
pub type RuntimeResult<T> = Result<T, RuntimeError>;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Domain(#[from] crate::Error),
    #[error("invalid native RPC: {0}")]
    Invalid(&'static str),
    #[error("native RPC authentication failed")]
    Authentication,
    #[error("native RPC permission denied")]
    Denied,
    #[error("native RPC nonce already consumed")]
    Replay,
    #[error("native runtime capacity exceeded: {0}")]
    Capacity(&'static str),
    #[error("conflicting immutable record: {0}")]
    Conflict(&'static str),
    #[error("{0}")]
    PairingRequestNotApplied(&'static str),
    #[error("pending enrollment unavailable or expired")]
    PendingUnavailable,
    #[error("WireGuard challenge unavailable or expired")]
    ChallengeUnavailable,
    #[error("native network transport failed")]
    Transport,
    #[error("local runtime journal error: {0}")]
    Journal(#[from] redb::Error),
    #[error("runtime I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid runtime JSON: {0}")]
    Json(#[from] serde_json::Error),
}

macro_rules! journal_errors {
    ($($error:ty),*) => {$(
        impl From<$error> for RuntimeError {
            fn from(error: $error) -> Self {
                Self::Journal(error.into())
            }
        }
    )*};
}
journal_errors!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError,
    redb::SetDurabilityError
);

impl RuntimeError {
    /// The journal failed to write to disk. redb then refuses every later
    /// write until the database is opened again.
    pub fn journal_needs_reopen(&self) -> bool {
        matches!(
            self,
            Self::Journal(redb::Error::Io(_) | redb::Error::PreviousIo)
        )
    }
}

/// The commitment binds an authenticated identity to one management operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManagementAction {
    Rpc {
        scope: Option<ProjectEnv>,
        sha256: String,
    },
    ReleaseImages {
        scope: Option<ProjectEnv>,
        sha256: String,
    },
    Logs {
        scope: Option<ProjectEnv>,
        sha256: String,
    },
}

impl ManagementAction {
    pub fn scope(&self) -> Option<&ProjectEnv> {
        match self {
            Self::Rpc { scope, .. }
            | Self::ReleaseImages { scope, .. }
            | Self::Logs { scope, .. } => scope.as_ref(),
        }
    }

    pub fn sha256(&self) -> &str {
        match self {
            Self::Rpc { sha256, .. }
            | Self::ReleaseImages { sha256, .. }
            | Self::Logs { sha256, .. } => sha256,
        }
    }

    pub fn validate(&self) -> RuntimeResult<()> {
        if self.sha256().len() != 64
            || !self
                .sha256()
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RuntimeError::Invalid("management commitment"));
        }
        if !matches!(self, Self::Rpc { .. }) && self.scope().is_none() {
            return Err(RuntimeError::Invalid("management scope"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveRequest {
    pub pending_id: RequestId,
    pub request: EnrollmentRequest,
    pub kind: MemberKind,
    pub permissions: Permissions,
    pub expires_at: u64,
    pub member_expires_at: Option<u64>,
    /// The client name a laptop is admitted under. Servers have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<crate::DeviceName>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RpcRequest {
    ConfigurePlatform {
        trust: Option<crate::platform::Trust>,
    },
    JoinPlatform(Box<EnrollmentRequest>),
    WireguardKey {
        generation: RequestId,
    },
    Authorize {
        action: ManagementAction,
    },
    Approve(Box<ApproveRequest>),
    CreateInvitation(Box<crate::invitation::CreateInvitation>),
    ClaimInvitation(Box<crate::invitation::ClaimInvitation>),
    Begin {
        pending_id: RequestId,
    },
    Complete {
        pending_id: RequestId,
        challenge_id: RequestId,
        proof: WgProof,
    },
    Snapshot,
    Replicate {
        known: Option<[u8; 32]>,
    },
    AttestPairing {
        device: DeviceId,
        binding: crate::KeyFingerprint,
    },
    PullRecords {
        scope: Option<ProjectEnv>,
    },
    PublishRecord(Box<crate::shared::RecordMutation>),
    Revoke {
        id: RevocationId,
        target: DeviceId,
    },
}

impl RpcRequest {
    pub fn path(&self) -> &'static str {
        match self {
            Self::ConfigurePlatform { .. } => "/v0/network/platform/configure",
            Self::JoinPlatform(_) => "/v0/network/platform/join",
            Self::WireguardKey { .. } => "/v0/network/wireguard-key",
            Self::Authorize { .. } => "/v0/network/authorize",
            Self::CreateInvitation(_) => "/v0/network/invitation/create",
            Self::ClaimInvitation(_) => "/v0/network/invitation/claim",
            Self::Approve(_) => "/v0/network/approve",
            Self::Begin { .. } => "/v0/network/begin",
            Self::Complete { .. } => "/v0/network/complete",
            Self::Snapshot => "/v0/network/snapshot",
            Self::Replicate { .. } => "/v0/network/replicate",
            Self::AttestPairing { .. } => "/v0/network/pairing/attest",
            Self::PullRecords { .. } => "/v0/network/records/pull",
            Self::PublishRecord(_) => "/v0/network/records/publish",
            Self::Revoke { .. } => "/v0/network/revoke",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedRequest {
    pub network_id: NetworkId,
    pub server_id: DeviceId,
    pub signer: DeviceId,
    pub timestamp: u64,
    pub nonce: RequestId,
    pub request: RpcRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<crate::platform::Grant>,
    pub signature: String,
}

impl SignedRequest {
    pub fn sign(
        keys: &LocalDeviceKeys,
        network_id: NetworkId,
        server_id: DeviceId,
        signer_kind: DeviceKind,
        timestamp: u64,
        request: RpcRequest,
    ) -> RuntimeResult<Self> {
        Self::sign_with_grant(
            keys,
            network_id,
            server_id,
            signer_kind,
            timestamp,
            request,
            None,
        )
    }

    pub fn sign_with_grant(
        keys: &LocalDeviceKeys,
        network_id: NetworkId,
        server_id: DeviceId,
        signer_kind: DeviceKind,
        timestamp: u64,
        request: RpcRequest,
        platform: Option<crate::platform::Grant>,
    ) -> RuntimeResult<Self> {
        let mut signed = Self {
            platform,
            signer: keys.device_id(&network_id, signer_kind)?,
            network_id,
            server_id,
            timestamp,
            nonce: RequestId::random()?,
            request,
            signature: String::new(),
        };
        signed.signature = keys.sign(RPC_NAMESPACE, &signed.transcript()?)?;
        signed.check_size()?;
        Ok(signed)
    }

    pub fn from_slice(bytes: &[u8]) -> RuntimeResult<Self> {
        if bytes.len() > MAX_RPC_BYTES {
            return Err(RuntimeError::Capacity("RPC bytes"));
        }
        let request: Self = serde_json::from_slice(bytes)?;
        request.check_size()?;
        Ok(request)
    }

    pub(crate) fn check_size(&self) -> RuntimeResult<()> {
        if self.signature.len() > MAX_SIGNATURE_BYTES
            || serde_json::to_vec(self)?.len() > MAX_RPC_BYTES
        {
            return Err(RuntimeError::Capacity("RPC bytes"));
        }
        Ok(())
    }

    fn transcript(&self) -> RuntimeResult<Vec<u8>> {
        let body = serde_json::to_vec(&self.request)?;
        if body.len() > MAX_RPC_BYTES {
            return Err(RuntimeError::Capacity("RPC body"));
        }
        let mut bytes = b"tako-network-native-rpc-v0\0".to_vec();
        bytes.extend_from_slice(self.network_id.as_bytes());
        bytes.extend_from_slice(self.server_id.as_bytes());
        bytes.extend_from_slice(self.signer.as_bytes());
        for field in ["POST", self.request.path()] {
            bytes.extend_from_slice(&(field.len() as u32).to_be_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        bytes.extend_from_slice(&self.timestamp.to_be_bytes());
        bytes.extend_from_slice(self.nonce.as_bytes());
        bytes.extend_from_slice(&Sha256::digest(&body));
        if let Some(grant) = &self.platform {
            bytes.extend_from_slice(&Sha256::digest(serde_json::to_vec(grant)?));
        }
        Ok(bytes)
    }

    pub(crate) fn verify(&self, key: &EnrollmentRequest) -> RuntimeResult<()> {
        self.check_size()?;
        key.verify_signature(RPC_NAMESPACE, &self.transcript()?, &self.signature)
            .map_err(|_| RuntimeError::Authentication)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RpcResponse {
    PlatformConfigured,
    WireguardKey(crate::transport::SealedLease),
    Authorized {
        signer: DeviceId,
        permissions: Permissions,
        action: ManagementAction,
    },
    InvitationCreated {
        id: RequestId,
    },
    Pending(PendingApprovalProfile),
    Challenge {
        challenge_id: RequestId,
        challenge: WgChallenge,
    },
    Active(NetworkPublicProfile),
    Snapshot(RegistrySnapshot),
    Replica(ReplicaReply),
    PairingAttested {
        snapshot: RegistrySnapshot,
        signature: crate::pairing::Attestation,
    },
    Records(crate::shared::SharedSnapshot),
    RecordPublished(crate::shared::RecordReceipt),
    Revoked(Revocation),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReplicaReply {
    State {
        digest: [u8; 32],
        state: Option<ReplicaSnapshot>,
        lease: Option<ServiceLease>,
    },
    Denied {
        revocations: Vec<Revocation>,
        members: Vec<Member>,
    },
}

impl ReplicaReply {
    pub(crate) fn digest(state: &ReplicaSnapshot) -> RuntimeResult<[u8; 32]> {
        Ok(Sha256::digest(serde_json::to_vec(state)?).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_bind_every_audience_and_body_field() {
        let keys = LocalDeviceKeys::generate().unwrap();
        let network = NetworkId::random().unwrap();
        let server = keys.device_id(&network, DeviceKind::Server).unwrap();
        let signed = SignedRequest::sign(
            &keys,
            network,
            server,
            DeviceKind::Laptop,
            123,
            RpcRequest::Snapshot,
        )
        .unwrap();
        let public = keys
            .enrollment_request(None, DeviceKind::Laptop, "test".parse().unwrap())
            .unwrap();
        signed.verify(&public).unwrap();
        let roundtrip = SignedRequest::from_slice(&serde_json::to_vec(&signed).unwrap()).unwrap();
        assert_eq!(signed, roundtrip);
        for change in 0..7 {
            let mut tampered = signed.clone();
            match change {
                0 => tampered.network_id = NetworkId::random().unwrap(),
                1 => {
                    tampered.server_id = LocalDeviceKeys::generate()
                        .unwrap()
                        .device_id(&signed.network_id, DeviceKind::Server)
                        .unwrap()
                }
                2 => tampered.signer = signed.server_id.clone(),
                3 => tampered.timestamp += 1,
                4 => tampered.nonce = RequestId::random().unwrap(),
                5 => {
                    tampered.request = RpcRequest::Begin {
                        pending_id: RequestId::random().unwrap(),
                    }
                }
                _ => tampered.signature.push('\n'),
            }
            assert!(tampered.verify(&public).is_err(), "field {change}");
        }
        assert!(
            signed
                .verify(
                    &LocalDeviceKeys::generate()
                        .unwrap()
                        .enrollment_request(None, DeviceKind::Laptop, "other".parse().unwrap())
                        .unwrap()
                )
                .is_err()
        );
    }

    #[test]
    fn rejects_oversized_and_unknown_wire_fields() {
        assert!(SignedRequest::from_slice(&vec![b' '; MAX_RPC_BYTES + 1]).is_err());
        assert!(
            serde_json::from_str::<RpcRequest>(r#"{"type":"snapshot","root_admin":true}"#).is_err()
        );
        assert!(serde_json::from_str::<RpcRequest>(r#"{"type":"independent_root"}"#).is_err());
    }
}
