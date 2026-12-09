//! Databases (SQLite databases and KV stores) hosted on this server, the
//! database bindings of apps on this server, and grants for apps on other
//! servers.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::schema::{BINDINGS, BlobTable, DATABASES, GRANTS};
use redb::{ReadableDatabase, ReadableTable};
use serde::{Deserialize, Serialize};

use super::{StateStore, StateStoreError, encryption};

/// Secret settings of a hosted database.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DatabaseSecrets {
    pub backup_key_base64: String,
    #[serde(default)]
    pub backup: Option<tako_core::StorageBinding>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredDatabase {
    /// Unique within the network; identifies the database.
    pub name: String,
    pub engine: tako_core::DatabaseEngine,
    /// Tells this database apart from earlier ones with the same name.
    pub generation: String,
    pub created_at_unix_secs: u64,
    pub secrets: DatabaseSecrets,
}

/// A database binding of an app on this server, with the token its
/// processes present. The token stays the same across deploys while the
/// binding names the same database, so instances of the previous release keep
/// working during a rolling update.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AppDatabase {
    pub binding: tako_core::DatabaseBinding,
    pub token: String,
}

/// The token authorizes SQL as the app, so it is never printed.
impl std::fmt::Debug for AppDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppDatabase")
            .field("binding", &self.binding)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// What this server grants an app environment that runs on other servers:
/// its databases here, and the key those servers present when forwarding.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DatabaseGrant {
    pub databases: BTreeSet<String>,
    pub key: String,
}

fn engine_name(engine: tako_core::DatabaseEngine) -> &'static str {
    match engine {
        tako_core::DatabaseEngine::Sqlite => "sqlite",
        tako_core::DatabaseEngine::Kv => "kv",
    }
}

fn parse_engine(name: &str) -> Result<tako_core::DatabaseEngine, StateStoreError> {
    match name {
        "sqlite" => Ok(tako_core::DatabaseEngine::Sqlite),
        "kv" => Ok(tako_core::DatabaseEngine::Kv),
        other => Err(StateStoreError::InvalidData(format!(
            "unknown database engine {other}"
        ))),
    }
}

impl StateStore {
    pub(crate) fn create_database(&self, database: &StoredDatabase) -> Result<(), StateStoreError> {
        let encrypted = self.encrypt_json(&database.secrets)?;
        self.write(|tx| {
            let mut rows = tx.open_table(DATABASES)?;
            let previous = rows.insert(
                database.name.as_str(),
                (
                    database.generation.as_str(),
                    database.created_at_unix_secs,
                    engine_name(database.engine),
                    encrypted.as_slice(),
                ),
            )?;
            if previous.is_some() {
                return Err(StateStoreError::InvalidData(format!(
                    "database {} already exists",
                    database.name
                )));
            }
            Ok(())
        })
    }

    fn stored_database(
        &self,
        name: &str,
        (generation, created_at_unix_secs, engine, encrypted): (&str, u64, &str, &[u8]),
    ) -> Result<StoredDatabase, StateStoreError> {
        Ok(StoredDatabase {
            name: name.into(),
            generation: generation.into(),
            created_at_unix_secs,
            engine: parse_engine(engine)?,
            secrets: self.decrypt_json(encrypted)?,
        })
    }

    pub(crate) fn list_databases(&self) -> Result<Vec<StoredDatabase>, StateStoreError> {
        let tx = self.db.begin_read()?;
        tx.open_table(DATABASES)?
            .iter()?
            .map(|entry| {
                let (name, row) = entry?;
                self.stored_database(name.value(), row.value())
            })
            .collect()
    }

    pub(crate) fn get_database(
        &self,
        name: &str,
    ) -> Result<Option<StoredDatabase>, StateStoreError> {
        let tx = self.db.begin_read()?;
        tx.open_table(DATABASES)?
            .get(name)?
            .map(|row| self.stored_database(name, row.value()))
            .transpose()
    }

    pub(crate) fn set_database_secrets(
        &self,
        name: &str,
        secrets: &DatabaseSecrets,
    ) -> Result<(), StateStoreError> {
        let encrypted = self.encrypt_json(secrets)?;
        self.write(|tx| {
            let mut rows = tx.open_table(DATABASES)?;
            let old = rows.get(name)?.ok_or_else(|| {
                StateStoreError::InvalidData(format!(
                    "database {name} is not hosted on this server"
                ))
            })?;
            let (generation, created, engine, _) = old.value();
            let (generation, engine) = (generation.to_owned(), engine.to_owned());
            drop(old);
            rows.insert(
                name,
                (
                    generation.as_str(),
                    created,
                    engine.as_str(),
                    encrypted.as_slice(),
                ),
            )?;
            Ok(())
        })
    }

    pub(crate) fn delete_database(&self, name: &str) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(DATABASES)?.remove(name)?;
            Ok(())
        })
    }

    pub(crate) fn get_app_databases(
        &self,
        app: &str,
    ) -> Result<HashMap<String, AppDatabase>, StateStoreError> {
        match self.get_encrypted_row(super::schema::BINDINGS, app)? {
            Some(json) => serde_json::from_slice(&json).map_err(|e| {
                StateStoreError::InvalidData(format!("deserialize database bindings: {e}"))
            }),
            None => Ok(HashMap::new()),
        }
    }

    /// The app environment's channel replay binding, which a deploy of a
    /// release that uses channels commits.
    pub(crate) fn channel_credentials(
        &self,
        app: &str,
    ) -> Result<Option<tako_core::DatabaseConnection>, StateStoreError> {
        Ok(self
            .get_app_databases(app)?
            .get(tako_core::CHANNEL_REPLAY_BINDING)
            .map(crate::databases::connection))
    }

    /// Replaces an app environment's grant and returns its key, which stays
    /// the same while the environment keeps a grant. An empty set revokes
    /// the grant.
    pub(crate) fn set_database_grants(
        &self,
        app: &str,
        databases: &BTreeSet<String>,
    ) -> Result<Option<String>, StateStoreError> {
        self.write(|tx| {
            let mut grants = tx.open_table(GRANTS)?;
            if databases.is_empty() {
                grants.remove(app)?;
                return Ok(None);
            }
            let key = match grants.get(app)? {
                Some(bytes) => self.decrypt_json::<DatabaseGrant>(bytes.value())?.key,
                None => tako_db::generate_token(),
            };
            let encrypted = self.encrypt_json(&DatabaseGrant {
                databases: databases.clone(),
                key: key.clone(),
            })?;
            grants.insert(app, encrypted.as_slice())?;
            Ok(Some(key))
        })
    }

    pub(crate) fn all_database_grants(
        &self,
    ) -> Result<BTreeMap<String, DatabaseGrant>, StateStoreError> {
        self.all_database_rows(GRANTS)
    }

    /// Includes committed releases that could not be started on this boot.
    pub(crate) fn all_app_databases(
        &self,
    ) -> Result<BTreeMap<String, HashMap<String, AppDatabase>>, StateStoreError> {
        self.all_database_rows(BINDINGS)
    }

    fn all_database_rows<T: serde::de::DeserializeOwned>(
        &self,
        table: BlobTable,
    ) -> Result<BTreeMap<String, T>, StateStoreError> {
        let tx = self.db.begin_read()?;
        tx.open_table(table)?
            .iter()?
            .map(|entry| {
                let (app, bytes) = entry?;
                Ok((app.value().to_owned(), self.decrypt_json(bytes.value())?))
            })
            .collect()
    }

    fn encrypt_json(&self, value: &impl Serialize) -> Result<Vec<u8>, StateStoreError> {
        let json =
            serde_json::to_vec(value).map_err(|e| StateStoreError::InvalidData(e.to_string()))?;
        encryption::encrypt_blob(&self.encryption_key, &json)
    }

    fn decrypt_json<T: for<'de> Deserialize<'de>>(
        &self,
        bytes: &[u8],
    ) -> Result<T, StateStoreError> {
        let json = encryption::decrypt_blob(&self.encryption_key, bytes)?;
        serde_json::from_slice(&json).map_err(|e| StateStoreError::InvalidData(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, StateStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(dir.path().join("state.db"), [3; 32]).unwrap();

        (dir, store)
    }

    #[test]
    fn databases_round_trip_with_encrypted_secrets() {
        let (_dir, store) = store();
        let database = StoredDatabase {
            name: "main".into(),
            engine: tako_core::DatabaseEngine::Sqlite,
            generation: "0123456789abcdef0123456789abcdef".into(),
            created_at_unix_secs: 7,
            secrets: DatabaseSecrets {
                backup_key_base64: "a2V5".into(),
                backup: None,
            },
        };
        store.create_database(&database).unwrap();
        assert!(
            store.create_database(&database).is_err(),
            "names are unique"
        );
        assert_eq!(
            store.get_database(&database.name).unwrap().unwrap(),
            database
        );
        let mut secrets = database.secrets.clone();
        secrets.backup = Some(tako_core::StorageBinding {
            provider: tako_core::StorageProvider::S3,
            resource: None,
            bucket: Some("b".into()),
            endpoint: Some("https://s3.example.test".into()),
            region: Some("auto".into()),
            access_key_id: Some("k".into()),
            secret_access_key: Some("s".into()),
            force_path_style: false,
            public_base_url: None,
            path: None,
            signing_key: None,
        });
        store
            .set_database_secrets(&database.name, &secrets)
            .unwrap();
        assert_eq!(store.list_databases().unwrap()[0].secrets, secrets);
        let raw = store
            .db
            .begin_read()
            .unwrap()
            .open_table(DATABASES)
            .unwrap()
            .get(database.name.as_str())
            .unwrap()
            .unwrap()
            .value()
            .3
            .to_vec();
        assert!(!String::from_utf8_lossy(&raw).contains("a2V5"));
        let kv = StoredDatabase {
            name: "sessions".into(),
            engine: tako_core::DatabaseEngine::Kv,
            ..database.clone()
        };
        store.create_database(&kv).unwrap();
        assert_eq!(
            store.get_database("sessions").unwrap().unwrap().engine,
            kv.engine
        );
        assert_eq!(store.list_databases().unwrap()[1], kv);
        store.delete_database(&database.name).unwrap();
        assert!(store.get_database(&database.name).unwrap().is_none());
        assert!(
            store
                .set_database_secrets(&database.name, &secrets)
                .is_err()
        );
    }

    #[test]
    fn grants_replace_and_clear_and_keep_their_key() {
        let (_dir, store) = store();
        let ids = BTreeSet::from(["main".to_owned()]);
        let key = store
            .set_database_grants("shop/production", &ids)
            .unwrap()
            .unwrap();
        let grants = store.all_database_grants().unwrap();
        assert_eq!(grants["shop/production"].databases, ids);
        assert_eq!(grants["shop/production"].key, key);

        let more = BTreeSet::from(["main".to_owned(), "orders".to_owned()]);
        let same = store.set_database_grants("shop/production", &more).unwrap();
        assert_eq!(same.as_deref(), Some(key.as_str()), "the key is stable");

        assert_eq!(
            store
                .set_database_grants("shop/production", &BTreeSet::new())
                .unwrap(),
            None
        );
        assert!(store.all_database_grants().unwrap().is_empty());
        let renewed = store
            .set_database_grants("shop/production", &ids)
            .unwrap()
            .unwrap();
        assert_ne!(renewed, key, "a revoked grant's key is not reused");
    }
}
