use super::*;
use crate::platform::{Access, Claims, Trust};
use redb::TableDefinition;

// This is local operator policy, never accepted through replica state.
pub(super) const TRUST: TableDefinition<(), &str> = TableDefinition::new("platform_trust");

impl<S: RegistryStore> ServerRuntime<S> {
    pub(super) fn configure_platform(&self, trust: Option<Trust>) -> RuntimeResult<RpcResponse> {
        let tx = write(&self.db)?;
        if let Some(trust) = trust {
            trust.validate()?;
            tx.open_table(TRUST)?
                .insert((), serde_json::to_string(&trust)?.as_str())?;
        } else {
            tx.open_table(TRUST)?.remove(())?;
        }
        tx.commit()?;
        Ok(RpcResponse::PlatformConfigured)
    }

    pub(super) fn platform_claims(
        &self,
        signed: &SignedRequest,
        now: u64,
    ) -> RuntimeResult<Claims> {
        let grant = signed.platform.as_ref().ok_or(RuntimeError::Denied)?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(TRUST)?;
        let row = table.get(())?.ok_or(RuntimeError::Denied)?;
        let trust: Trust = serde_json::from_str(row.value())?;
        grant.verify(&trust, &self.config.network.id, &signed.signer, now)
    }

    pub(super) fn platform_access(
        &self,
        signed: &SignedRequest,
        permissions: &Permissions,
        now: u64,
    ) -> RuntimeResult<Option<Access>> {
        if let Permissions::Platform { workspace, member } = permissions {
            let claims = self.platform_claims(signed, now)?;
            if claims.workspace != *workspace || claims.member != *member {
                return Err(RuntimeError::Denied);
            }
            Ok(Some(claims.access))
        } else if signed.platform.is_some() {
            Err(RuntimeError::Denied)
        } else {
            Ok(None)
        }
    }

    /// Re-evaluate the same grant against current local trust at dispatch time.
    pub fn management_permissions(
        &self,
        signed: &SignedRequest,
        permissions: &Permissions,
        now: u64,
    ) -> RuntimeResult<Permissions> {
        Ok(self
            .platform_access(signed, permissions, now)?
            .map_or_else(|| permissions.clone(), |a| a.permissions()))
    }
}
