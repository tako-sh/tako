//! A Platform credential never replaces native proof of device possession.
//! Trust is installed independently by a full client on each target server.
use crate::{
    DeviceId, NetworkId, Permissions, ProjectEnv,
    api::{RuntimeError, RuntimeResult},
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_LIFETIME: u64 = 900;
pub const PREFIX: &str = "tako-platform-access-v0.";
fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    pub deploy: BTreeSet<ProjectEnv>,
    pub read: BTreeSet<ProjectEnv>,
    pub write: BTreeSet<ProjectEnv>,
}
impl Access {
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.deploy.is_empty() && self.read.is_empty()
            || !self.write.is_subset(&self.read)
            || self.deploy.len() + self.read.len() + self.write.len() > 128
        {
            return Err(RuntimeError::Denied);
        }
        Ok(())
    }
    pub fn permissions(&self) -> Permissions {
        Permissions::Deploy(self.deploy.clone())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    pub workspace: String,
    pub key: String,
    pub access: Access,
}
impl Trust {
    pub fn validate(&self) -> RuntimeResult<()> {
        self.access.validate()?;
        if !identifier(&self.workspace) {
            return Err(RuntimeError::Denied);
        }
        self.verifier().map(|_| ())
    }
    fn verifier(&self) -> RuntimeResult<VerifyingKey> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(&self.key, &mut bytes).map_err(|_| RuntimeError::Denied)?;
        let key = VerifyingKey::from_bytes(&bytes).map_err(|_| RuntimeError::Denied)?;
        if key.is_weak() {
            return Err(RuntimeError::Denied);
        }
        Ok(key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
    pub network: NetworkId,
    pub device: DeviceId,
    pub workspace: String,
    pub member: String,
    pub issued: u64,
    pub expires: u64,
    pub access: Access,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub payload: String,
    pub signature: String,
}

impl Grant {
    pub fn verify(
        &self,
        trust: &Trust,
        network: &NetworkId,
        device: &DeviceId,
        now: u64,
    ) -> RuntimeResult<Claims> {
        if self.payload.len() > 3500 {
            return Err(RuntimeError::Denied);
        }
        let mut bytes = [0; 64];
        hex::decode_to_slice(&self.signature, &mut bytes)
            .map_err(|_| RuntimeError::Authentication)?;
        trust
            .verifier()?
            .verify_strict(
                format!("{PREFIX}{}", self.payload).as_bytes(),
                &Signature::from_bytes(&bytes),
            )
            .map_err(|_| RuntimeError::Authentication)?;
        let c: Claims = serde_json::from_str(&self.payload).map_err(|_| RuntimeError::Denied)?;
        if &c.network != network
            || &c.device != device
            || c.workspace != trust.workspace
            || !identifier(&c.member)
            || c.issued > now.saturating_add(5)
            || c.expires <= now
            || c.expires <= c.issued
            || c.expires - c.issued > MAX_LIFETIME
            || !c.access.deploy.is_subset(&trust.access.deploy)
            || !c.access.read.is_subset(&trust.access.read)
            || !c.access.write.is_subset(&trust.access.write)
        {
            return Err(RuntimeError::Denied);
        }
        c.access.validate()?;
        Ok(c)
    }
}
