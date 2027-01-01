use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::path::Path;

use redb::{ReadableDatabase, ReadableTable, WriteTransaction};
use serde::{Deserialize, Serialize};
use tako_core::SourceIpMode;

use super::{PersistedApp, ReleaseRouting, StateStore, StateStoreError, schema::*};
use crate::instances::ProjectConfig;

// Only the durable parts of ProjectConfig belong here. In particular, credentials
// have their own encrypted records and must never enter this value.
#[derive(Serialize, Deserialize)]
struct AppRecord {
    version: String,
    secrets_digest: Option<String>,
    #[serde(default)]
    http_generation: String,
    #[serde(default)]
    install_key: Option<String>,
    min_instances: u32,
    max_instances: u32,
    source_ip: SourceIpMode,
    routes: Vec<String>,
    compose: bool,
    compose_replicas: BTreeMap<String, u32>,
    stopped: bool,
    compose_stopped: BTreeSet<String>,
}

#[cfg(test)]
pub(crate) fn load_persisted_releases_read_only(
    path: &Path,
) -> Result<Vec<super::PersistedRelease>, StateStoreError> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let tx = super::read_only(path)?.begin_read()?;
    validate(&tx)?;
    tx.open_table(APPS)?
        .iter()?
        .map(|entry| {
            let (key, value) = entry?;
            let (name, environment) = key.value();
            let record: AppRecord = serde_json::from_slice(value.value())?;
            Ok(super::PersistedRelease {
                app_id: tako_core::project_deployment_id(name, environment),
                version: record.version,
            })
        })
        .collect()
}

impl StateStore {
    pub(crate) fn committed_release_version(
        &self,
        app: &str,
    ) -> Result<Option<String>, StateStoreError> {
        let key = tako_core::split_project_deployment_id(app).unwrap_or((app, ""));
        let tx = self.db.begin_read()?;
        tx.open_table(APPS)?
            .get(key)?
            .map(|value| {
                serde_json::from_slice::<AppRecord>(value.value()).map(|record| record.version)
            })
            .transpose()
            .map_err(Into::into)
    }

    pub fn upsert_app(
        &self,
        config: &ProjectConfig,
        routes: &[String],
    ) -> Result<(), StateStoreError> {
        self.write_app(|tx| upsert_app_on(tx, config, routes))
    }

    pub fn delete_app(&self, name: &str, environment: &str) -> Result<(), StateStoreError> {
        let app = if environment.is_empty() {
            name.to_owned()
        } else {
            tako_core::project_deployment_id(name, environment)
        };
        self.write_app(|tx| {
            for table in [SECRETS, TOKENS, STORAGES, BINDINGS, SSL] {
                tx.open_table(table)?.remove(app.as_str())?;
            }
            tx.open_table(REVISIONS)?.remove(app.as_str())?;
            tx.open_table(PENDING)?.remove(app.as_str())?;
            tx.open_table(PENDING_HTTP)?.remove(app.as_str())?;
            // Tuple keys sort by app first. Appending NUL gives the next string
            // after this exact app ID, so the range includes all its versions.
            let next_app = format!("{app}\0");
            tx.open_table(ROUTING)?
                .retain_in((app.as_str(), "")..(next_app.as_str(), ""), |_, _| false)?;
            // A crash after this commit must neither resurrect the old
            // release nor let a new generation inherit its broker history.
            tx.open_table(APPS)?.remove((name, environment))?;
            tx.open_table(DELETING)?.insert(app.as_str(), ())?;
            Ok(())
        })
    }

    pub(crate) fn history_unowned(&self, app: &str) -> Result<bool, StateStoreError> {
        let key = tako_core::split_project_deployment_id(app).unwrap_or((app, "production"));
        let tx = self.db.begin_read()?;
        // A pending deletion owns the cleanup, including revoked replicas.
        Ok(
            tx.open_table(APPS)?.get(key)?.is_none()
                && tx.open_table(DELETING)?.get(app)?.is_none(),
        )
    }

    pub(crate) fn deleting(&self, app: &str) -> Result<bool, StateStoreError> {
        Ok(self
            .db
            .begin_read()?
            .open_table(DELETING)?
            .get(app)?
            .is_some())
    }

    pub(crate) fn finish_delete(&self, app: &str) -> Result<(), StateStoreError> {
        self.write(|tx| {
            tx.open_table(DELETING)?.remove(app)?;
            Ok(())
        })
    }

    pub fn load_apps(&self) -> Result<Vec<PersistedApp>, StateStoreError> {
        let tx = self.db.begin_read()?;
        tx.open_table(APPS)?
            .iter()?
            .map(|entry| {
                let (key, value) = entry?;
                let (name, environment) = key.value();
                decode_app(name, environment, value.value())
            })
            .collect()
    }

    pub(crate) fn load_app(
        &self,
        deployment: &str,
    ) -> Result<Option<PersistedApp>, StateStoreError> {
        let (name, environment) =
            tako_core::split_project_deployment_id(deployment).unwrap_or((deployment, ""));
        let tx = self.db.begin_read()?;
        tx.open_table(APPS)?
            .get((name, environment))?
            .map(|entry| decode_app(name, environment, entry.value()))
            .transpose()
    }
}

fn decode_app(name: &str, environment: &str, data: &[u8]) -> Result<PersistedApp, StateStoreError> {
    let row: AppRecord = serde_json::from_slice(data)?;
    let config = ProjectConfig {
        name: name.into(),
        environment: environment.into(),
        version: row.version,
        secrets_digest: row.secrets_digest,
        http_generation: row.http_generation,
        install_key: row.install_key,
        min_instances: row.min_instances,
        max_instances: row.max_instances,
        source_ip: row.source_ip,
        compose_replicas: row.compose_replicas,
        stopped: row.stopped,
        compose_stopped: row.compose_stopped,
        ..Default::default()
    };
    Ok(PersistedApp {
        compose: row.compose,
        config,
        routes: row.routes,
    })
}

pub(super) fn upsert_app_on(
    tx: &WriteTransaction,
    config: &ProjectConfig,
    routes: &[String],
) -> Result<(), StateStoreError> {
    let app = config.deployment_id();
    if tx.open_table(DELETING)?.get(app.as_str())?.is_some() {
        return Err(StateStoreError::InvalidData(format!(
            "Retry deletion of {app} before redeploying"
        )));
    }
    let key = (config.name.as_str(), config.environment.as_str());
    let mut apps = tx.open_table(APPS)?;
    let mut routing = tx.open_table(ROUTING)?;
    // A stopped or recovering project may have no in-memory config. Keep
    // its applied pin alongside the credentials reused by a scoped deploy.
    let secrets_digest = match &config.secrets_digest {
        Some(digest) => Some(digest.clone()),
        None => apps
            .get(key)?
            .map(|v| serde_json::from_slice::<AppRecord>(v.value()))
            .transpose()?
            .and_then(|previous| previous.secrets_digest),
    };
    let mut current = ReleaseRouting::new(
        routes.to_vec(),
        config.source_ip,
        config.compose.as_ref(),
        &config.environment,
    );
    current.secrets_digest = secrets_digest.clone();
    routing.insert(
        (app.as_str(), config.version.as_str()),
        serde_json::to_string(&current)?.as_str(),
    )?;
    let mut routes = routes.to_vec();
    routes.sort();
    if routes.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(StateStoreError::InvalidData("duplicate app route".into()));
    }
    if config.compose_replicas.values().any(|&count| count > 128) {
        return Err(StateStoreError::InvalidData(
            "compose replicas exceed 128".into(),
        ));
    }
    let row = AppRecord {
        secrets_digest,
        version: config.version.clone(),
        http_generation: config.http_generation.clone(),
        install_key: config.install_key.clone(),
        min_instances: config.min_instances,
        max_instances: config.max_instances,
        source_ip: config.source_ip,
        routes,
        compose: config.compose.is_some(),
        compose_replicas: config.compose_replicas.clone(),
        stopped: config.stopped,
        compose_stopped: config.compose_stopped.clone(),
    };
    apps.insert(key, serde_json::to_vec(&row)?.as_slice())?;
    Ok(())
}

impl StateStore {
    /// Match retained archives against a single committed view. Staging an
    /// upload (including a failed deployment) never creates a routing row.
    pub(crate) fn committed_archives(
        &self,
        archives: impl Fn(&str) -> std::io::Result<BTreeMap<String, std::path::PathBuf>>,
    ) -> Result<Vec<CommittedArchive>, StateStoreError> {
        let tx = self.db.begin_read()?;
        let routing = tx.open_table(ROUTING)?;
        let mut entries = Vec::new();
        for entry in tx.open_table(APPS)?.iter()? {
            let (key, value) = entry?;
            let (name, environment) = key.value();
            if environment.is_empty() {
                continue;
            }
            let app = tako_core::project_deployment_id(name, environment);
            crate::release::validate_app_name(&app).map_err(StateStoreError::InvalidData)?;
            let active: AppRecord = serde_json::from_slice(value.value())?;
            for (version, path) in archives(&app)? {
                let Some(value) = routing.get((app.as_str(), version.as_str()))? else {
                    continue;
                };
                let historical: ReleaseRouting = serde_json::from_str(value.value())?;
                entries.push(CommittedArchive {
                    app: app.clone(),
                    current: active.version == version,
                    version,
                    path,
                    secrets_digest: historical.secrets_digest,
                });
            }
        }
        Ok(entries)
    }
}

pub(crate) struct CommittedArchive {
    pub app: String,
    pub version: String,
    pub path: std::path::PathBuf,
    pub current: bool,
    pub secrets_digest: Option<String>,
}
