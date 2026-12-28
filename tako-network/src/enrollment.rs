use crate::{
    DeviceId, DeviceKind, DeviceName, EncryptionPublicKey, NetworkId, RequestId, Result,
    SshPublicKey, WgPublicKey, error::invalid,
};
use serde::{Deserialize, Serialize};

pub const ENROLLMENT_VERSION: u32 = 0;
pub const ENROLLMENT_NAMESPACE: &str = "tako-network-enrollment-v0";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRequest {
    pub version: u32,
    pub network_id: Option<NetworkId>,
    pub kind: DeviceKind,
    pub request_id: RequestId,
    pub device_id: Option<DeviceId>,
    pub name: DeviceName,
    pub wg_public_key: WgPublicKey,
    pub ssh_public_key: SshPublicKey,
    pub encryption_public_key: EncryptionPublicKey,
    pub signing_public_key: crate::SigningPublicKey,
    pub expires_at: Option<u64>,
    pub proof: String,
}

impl EnrollmentRequest {
    pub fn verify(&self) -> Result<()> {
        if self.version != ENROLLMENT_VERSION {
            return Err(invalid("enrollment version", "unsupported version"));
        }
        if self.kind == DeviceKind::Server
            && crate::services::reserved_server_name(self.name.as_str())
        {
            return Err(invalid(
                "server name",
                "broker and broker-* are reserved by Tako",
            ));
        }
        match (&self.network_id, &self.device_id) {
            (Some(network), Some(id)) if *id == self.device_id_for(network)? => {}
            (None, None) => {}
            _ => {
                return Err(invalid(
                    "device ID",
                    "does not match target network, kind, and keys",
                ));
            }
        }
        self.verify_signature(ENROLLMENT_NAMESPACE, &self.canonical_bytes()?, &self.proof)?;
        Ok(())
    }

    pub fn verify_signature(&self, namespace: &str, message: &[u8], signature: &str) -> Result<()> {
        crate::signature::verify(
            &self.ssh_public_key,
            &self.signing_public_key,
            namespace,
            message,
            signature,
        )
    }

    pub fn device_id_for(&self, network: &NetworkId) -> Result<DeviceId> {
        if self
            .network_id
            .as_ref()
            .is_some_and(|target| target != network)
        {
            return Err(invalid("network ID", "request targets a different network"));
        }
        DeviceId::from_keys(
            network,
            self.kind,
            &self.ssh_public_key,
            &self.wg_public_key,
            &self.signing_public_key,
            &self.encryption_public_key,
        )
    }

    /// Fixed framing: domain, version, IDs, length-prefixed name, WG bytes,
    /// length-prefixed SSH wire, encryption, and PQ signing keys. Integers are big-endian.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = b"tako-network-enrollment\0".to_vec();
        bytes.extend_from_slice(&self.version.to_be_bytes());
        match &self.network_id {
            Some(network) => {
                bytes.push(1);
                bytes.extend_from_slice(network.as_bytes());
            }
            None => bytes.push(0),
        }
        bytes.push(self.kind.tag());
        bytes.extend_from_slice(self.request_id.as_bytes());
        match &self.device_id {
            Some(id) => {
                bytes.push(1);
                bytes.extend_from_slice(id.as_bytes());
            }
            None => bytes.push(0),
        }
        match self.expires_at {
            Some(expiry) => {
                bytes.push(1);
                bytes.extend_from_slice(&expiry.to_be_bytes());
            }
            None => bytes.push(0),
        }
        append_field(&mut bytes, self.name.as_str().as_bytes());
        bytes.extend_from_slice(self.wg_public_key.as_bytes());
        append_field(&mut bytes, &self.ssh_public_key.parsed()?.to_bytes()?);
        append_field(&mut bytes, self.encryption_public_key.as_bytes());
        append_field(&mut bytes, self.signing_public_key.as_bytes());
        Ok(bytes)
    }
}

fn append_field(bytes: &mut Vec<u8>, field: &[u8]) {
    bytes.extend_from_slice(&(field.len() as u32).to_be_bytes());
    bytes.extend_from_slice(field);
}
