use std::collections::HashMap;

use super::{StateStore, StateStoreError};

impl StateStore {
    pub fn get_storages(
        &self,
        app: &str,
    ) -> Result<HashMap<String, tako_core::StorageBinding>, StateStoreError> {
        match self.get_encrypted_row(super::schema::STORAGES, app)? {
            Some(json) => serde_json::from_slice(&json)
                .map_err(|e| StateStoreError::InvalidData(format!("deserialize storages: {e}"))),
            None => Ok(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn set_ssl(&self, app: &str, ssl: &tako_core::SslBinding) -> Result<(), StateStoreError> {
        let json = serde_json::to_vec(ssl)
            .map_err(|e| StateStoreError::InvalidData(format!("serialize ssl: {e}")))?;
        self.set_encrypted_row(super::schema::SSL, app, &json)
    }

    pub fn get_ssl(&self, app: &str) -> Result<Option<tako_core::SslBinding>, StateStoreError> {
        match self.get_encrypted_row(super::schema::SSL, app)? {
            Some(json) => serde_json::from_slice(&json)
                .map(Some)
                .map_err(|e| StateStoreError::InvalidData(format!("deserialize ssl: {e}"))),
            None => Ok(None),
        }
    }
}
