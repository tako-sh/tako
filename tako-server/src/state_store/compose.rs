use super::schema::{PENDING, PENDING_HTTP, REVISIONS, TOKENS};
use super::{StateStore, StateStoreError, app_registry::upsert_app_on, encryption};
use crate::instances::ProjectConfig;
use redb::{ReadableDatabase, ReadableTable};

impl StateStore {
    /// The schedule revision of the app's committed release, replaced when a
    /// failed deployment restores that release's runtime.
    pub(crate) fn set_workflow_schedule_revision(
        &self,
        app: &str,
        revision: i64,
    ) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(REVISIONS)?.insert(app, revision)?;
            Ok(())
        })
    }

    pub(crate) fn workflow_schedule_revision(
        &self,
        app: &str,
    ) -> Result<Option<i64>, StateStoreError> {
        let tx = self.db.begin_read()?;
        Ok(tx.open_table(REVISIONS)?.get(app)?.map(|v| v.value()))
    }

    pub(crate) fn begin_compose_deployment(
        &self,
        app: &str,
        project: &str,
    ) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(PENDING)?.insert(app, project)?;
            Ok(())
        })
    }

    pub(crate) fn pending_compose_deployments(
        &self,
    ) -> Result<Vec<(String, String)>, StateStoreError> {
        let tx = self.db.begin_read()?;
        tx.open_table(PENDING)?
            .iter()?
            .map(|entry| {
                let (app, project) = entry?;
                Ok((app.value().to_owned(), project.value().to_owned()))
            })
            .collect()
    }

    pub(crate) fn clear_compose_deployment(&self, app: &str) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(PENDING)?.remove(app)?;
            Ok(())
        })
    }

    /// Keep first-deploy candidates discoverable even if the server dies
    /// before the application has a committed registry row.
    pub(crate) fn begin_http_deployment(
        &self,
        app: &str,
        generation: &str,
    ) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(PENDING_HTTP)?.insert(app, generation)?;
            Ok(())
        })
    }

    pub(crate) fn pending_http_deployments(
        &self,
    ) -> Result<Vec<(String, String)>, StateStoreError> {
        let tx = self.db.begin_read()?;
        let table = match tx.open_table(PENDING_HTTP) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        table
            .iter()?
            .map(|entry| {
                let (app, generation) = entry?;
                Ok((app.value().to_owned(), generation.value().to_owned()))
            })
            .collect()
    }

    pub(crate) fn clear_http_deployment(
        &self,
        app: &str,
        generation: &str,
    ) -> Result<(), StateStoreError> {
        self.write(|tx| {
            let mut table = tx.open_table(PENDING_HTTP)?;
            if table
                .get(app)?
                .is_some_and(|entry| entry.value() == generation)
            {
                table.remove(app)?;
            }
            Ok(())
        })
    }

    /// The deployment's single durable commit point. Until this commits,
    /// recovery sees the previous release AND its previous credentials.
    pub(crate) fn commit_deployment(
        &self,
        config: &ProjectConfig,
        routes: &[String],
        ssl: Option<&tako_core::SslBinding>,
        schedule_revision: Option<i64>,
    ) -> Result<(), StateStoreError> {
        let encode = |value: serde_json::Value| -> Result<Vec<u8>, StateStoreError> {
            let bytes = serde_json::to_vec(&value)
                .map_err(|e| StateStoreError::InvalidData(e.to_string()))?;
            encryption::encrypt_blob(&self.encryption_key, &bytes)
        };
        let blobs = [
            (
                super::schema::SECRETS,
                Some(encode(serde_json::json!(config.secrets))?),
            ),
            (
                super::schema::STORAGES,
                Some(encode(serde_json::json!(config.storages))?),
            ),
            (
                super::schema::BINDINGS,
                Some(encode(serde_json::json!(config.databases))?),
            ),
            (
                super::schema::SSL,
                ssl.map(|value| encode(serde_json::json!(value)))
                    .transpose()?,
            ),
        ];
        // A group keeps its token across releases, including ones without SDK
        // services, so containers it started never stop matching.
        let compose_token = config
            .compose_token
            .as_ref()
            .map(|token| encryption::encrypt_blob(&self.encryption_key, token.as_bytes()))
            .transpose()?;
        let app = config.deployment_id();
        self.write_app(|tx| {
            upsert_app_on(tx, config, routes)?;
            let mut revisions = tx.open_table(REVISIONS)?;
            match schedule_revision {
                Some(revision) => {
                    revisions.insert(app.as_str(), revision)?;
                }
                None => {
                    revisions.remove(app.as_str())?;
                }
            }
            for (table, blob) in blobs {
                let mut table = tx.open_table(table)?;
                match blob {
                    Some(bytes) => {
                        table.insert(app.as_str(), bytes.as_slice())?;
                    }
                    None => {
                        table.remove(app.as_str())?;
                    }
                }
            }
            if let Some(bytes) = compose_token {
                tx.open_table(TOKENS)?
                    .insert(app.as_str(), bytes.as_slice())?;
            }
            tx.open_table(PENDING)?.remove(app.as_str())?;
            tx.open_table(PENDING_HTTP)?.remove(app.as_str())?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_token_commits_encrypted_survives_restarts_and_is_deleted_with_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = StateStore::open(path.clone(), [7; 32]).unwrap();

        let mut config = ProjectConfig {
            name: "app".into(),
            environment: "production".into(),
            version: "v1".into(),
            compose_token: Some("group-token-value".into()),
            ..Default::default()
        };
        let commit = |store: &StateStore, config: &ProjectConfig| {
            store.commit_deployment(config, &[], None, None).unwrap()
        };
        commit(&store, &config);
        let raw = store
            .db
            .begin_read()
            .unwrap()
            .open_table(TOKENS)
            .unwrap()
            .get("app/production")
            .unwrap()
            .unwrap()
            .value()
            .to_vec();
        assert!(!raw.windows(17).any(|w| w == b"group-token-value"));
        // A release without SDK services keeps the group's token.
        config.compose_token = None;
        config.version = "v2".into();
        commit(&store, &config);
        let reopened = StateStore::open(path, [7; 32]).unwrap();

        assert_eq!(
            reopened
                .get_compose_token("app/production")
                .unwrap()
                .as_deref(),
            Some("group-token-value")
        );
        reopened.delete_app("app", "production").unwrap();
        assert_eq!(reopened.get_compose_token("app/production").unwrap(), None);
    }

    #[test]
    fn release_routes_credentials_and_pending_marker_commit_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(dir.path().join("state.db"), [7; 32]).unwrap();

        let mut config = ProjectConfig {
            name: "app".into(),
            environment: "production".into(),
            version: "v1".into(),
            ..Default::default()
        };
        config.secrets.insert("TOKEN".into(), "previous".into());
        config.compose_replicas.insert("web".into(), 5);
        config.compose_replicas.insert("worker".into(), 0);
        config.compose_stopped.insert("web".into());
        store
            .commit_deployment(&config, &["old.example".into()], None, Some(1))
            .unwrap();
        store
            .begin_compose_deployment("app/production", "tako-test")
            .unwrap();
        config.version = "v2".into();
        config.compose_replicas.remove("web");
        config.compose_replicas.insert("worker".into(), 3);
        config.stopped = true;
        config.compose_stopped.clear();
        config.secrets.insert("TOKEN".into(), "next".into());
        // Abort after the app, routes, credentials and marker have all been written.
        store.fail_app_commits(true);
        assert!(
            store
                .commit_deployment(&config, &["new.example".into()], None, Some(2),)
                .is_err()
        );
        let persisted = store.load_apps().unwrap();
        assert!(!persisted[0].config.stopped);
        assert!(persisted[0].config.compose_stopped.contains("web"));
        assert_eq!(
            store.workflow_schedule_revision("app/production").unwrap(),
            Some(1)
        );
        assert_eq!(persisted[0].config.compose_replicas["web"], 5);
        assert_eq!(persisted[0].config.compose_replicas["worker"], 0);
        assert_eq!(persisted[0].config.version, "v1");
        assert_eq!(store.load_apps().unwrap()[0].routes, ["old.example"]);
        assert_eq!(
            store.get_secrets("app/production").unwrap()["TOKEN"],
            "previous"
        );
        assert_eq!(store.pending_compose_deployments().unwrap().len(), 1);
        store.fail_app_commits(false);
        store
            .commit_deployment(&config, &["new.example".into()], None, Some(2))
            .unwrap();
        assert_eq!(store.load_apps().unwrap()[0].config.version, "v2");
        assert_eq!(
            store.workflow_schedule_revision("app/production").unwrap(),
            Some(2)
        );
        assert_eq!(
            store.load_apps().unwrap()[0].config.compose_replicas,
            config.compose_replicas
        );
        assert_eq!(
            store.get_secrets("app/production").unwrap()["TOKEN"],
            "next"
        );
        assert!(store.pending_compose_deployments().unwrap().is_empty());
        store.delete_app("app", "production").unwrap();
        store.finish_delete("app/production").unwrap();
        assert_eq!(
            store.workflow_schedule_revision("app/production").unwrap(),
            None
        );
        config.compose_replicas.clear();
        store.upsert_app(&config, &[]).unwrap();
        assert!(
            store.load_apps().unwrap()[0]
                .config
                .compose_replicas
                .is_empty()
        );
    }

    #[test]
    fn reopen_preserves_apps_without_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = StateStore::open(path.clone(), [7; 32]).unwrap();

        let config = ProjectConfig {
            name: "app".into(),
            environment: "production".into(),
            version: "v1".into(),
            ..Default::default()
        };
        store.upsert_app(&config, &["old.example".into()]).unwrap();
        drop(store);
        let store = StateStore::open(path, [7; 32]).unwrap();

        let apps = store.load_apps().unwrap();
        assert_eq!(apps[0].config.version, "v1");
        assert_eq!(apps[0].routes, ["old.example"]);
        assert!(apps[0].config.compose_replicas.is_empty());
    }
}
