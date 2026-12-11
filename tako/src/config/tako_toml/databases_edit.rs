//! Edits database bindings in `tako.toml` while preserving comments and formatting.

use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, value};

use super::edit::{edit_document, environment_table};
use super::schema::TakoToml;
use crate::config::error::{ConfigError, Result};

/// Removes the bindings under `key` (`databases` or `kv`) that name `name`
/// in the environments of `network`, dropping tables left empty. Returns
/// whether some environment is in another network, where they stay.
fn remove_env_bindings(doc: &mut DocumentMut, key: &str, name: &str, network: &str) -> bool {
    let Some(envs) = doc.get_mut("envs").and_then(Item::as_table_like_mut) else {
        return false;
    };
    let mut other_network = false;
    for (_, env) in envs.iter_mut() {
        let Some(env) = env.as_table_like_mut() else {
            continue;
        };
        if env
            .get("network")
            .and_then(Item::as_str)
            .is_some_and(|id| id != network)
        {
            other_network = true;
            continue;
        }
        let empty = match env.get_mut(key).and_then(Item::as_table_like_mut) {
            Some(bindings) => {
                let bound: Vec<String> = bindings
                    .iter()
                    .filter(|(_, target)| target.as_str() == Some(name))
                    .map(|(binding, _)| binding.to_owned())
                    .collect();
                for binding in bound {
                    bindings.remove(&binding);
                }
                bindings.is_empty()
            }
            None => false,
        };
        if empty {
            env.remove(key);
        }
    }
    other_network
}

impl TakoToml {
    /// Records generated runtime bindings after their databases have been provisioned.
    pub(crate) fn record_runtime_databases<'a>(
        &self,
        path: &Path,
        env: &str,
        network: &str,
        bindings: impl Iterator<Item = (&'static str, &'a str)>,
    ) -> Result<bool> {
        let mut bindings = bindings.peekable();
        if bindings.peek().is_none() {
            return Ok(false);
        }
        edit_document(path, |doc| {
            if doc.get("name").and_then(Item::as_str) != self.name.as_deref() {
                return Err(ConfigError::Validation(format!(
                    "The app name in {} changed during deploy. Retry the deploy.",
                    path.display()
                )));
            }
            let table = environment_table(doc, path, env)?;
            if table.get("network").and_then(Item::as_str) != Some(network) {
                return Err(ConfigError::Validation(format!(
                    "The network for '{env}' in {} changed during deploy. Retry the deploy.",
                    path.display()
                )));
            }
            for (kind, name) in bindings {
                if let Some(section) = table.get(kind) {
                    if section.get("db").and_then(Item::as_str) == Some(name) {
                        continue;
                    }
                    return Err(ConfigError::Validation(format!(
                        "[envs.{env}.{kind}].db in {} changed during deploy. Retry the deploy.",
                        path.display()
                    )));
                }
                let mut section = Table::new();
                section.insert("db", value(name));
                table.insert(kind, Item::Table(section));
            }
            Ok(())
        })
    }

    /// Remove bindings in the selected network. A backup override is shared by
    /// every network and can still apply to an implicit channel database there.
    pub fn remove_database_from_file(path: &Path, name: &str, network: &str) -> Result<()> {
        edit_document(path, |doc| {
            let other_network = remove_env_bindings(doc, "db", name, network);
            if !other_network
                && let Some(databases) = doc.get_mut("db").and_then(Item::as_table_like_mut)
            {
                databases.remove(name);
                if databases.is_empty() {
                    doc.remove("db");
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Removes the bindings to KV store `name` in the environments of
    /// `network`, and its `[kv.<name>]` settings unless environments of
    /// another network still bind it.
    pub fn remove_kv_from_file(path: &Path, name: &str, network: &str) -> Result<()> {
        edit_document(path, |doc| {
            let other_network = remove_env_bindings(doc, "kv", name, network);
            if !other_network
                && let Some(stores) = doc.get_mut("kv").and_then(Item::as_table_like_mut)
            {
                stores.remove(name);
                if stores.is_empty() {
                    doc.remove("kv");
                }
            }
            Ok(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &tempfile::TempDir, text: &str) -> std::path::PathBuf {
        let path = dir.path().join("tako.toml");
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn records_generated_runtime_databases_in_the_selected_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.toml");
        let network = "a".repeat(32);
        let neighboring_config = write(&dir, "name = 'other'\n");
        for environment in [
            format!(
                "[envs.production]\nroute = 'shop.example.com'\nnetwork = '{network}' # fleet\n"
            ),
            format!(
                "envs = {{ production = {{ route = 'shop.example.com', network = '{network}' }} }} # fleet\n"
            ),
        ] {
            fs::write(&path, format!("# app\nname = 'shop'\n{environment}")).unwrap();
            let config = TakoToml::load_from_file(&path).unwrap();
            let bindings = [("channels", "shop-replay"), ("workflows", "shop-runs")];
            let record = || {
                config.record_runtime_databases(&path, "production", &network, bindings.into_iter())
            };
            assert!(record().unwrap());
            let saved = fs::read_to_string(&path).unwrap();
            assert!(saved.starts_with("# app\nname = 'shop'\n"), "{saved}");
            assert!(saved.contains("# fleet"), "{saved}");
            let reloaded = TakoToml::parse(&saved).unwrap();
            let env = &reloaded.envs["production"];
            assert_eq!(env.channels.as_ref().unwrap().db, "shop-replay");
            assert_eq!(env.workflows.as_ref().unwrap().db, "shop-runs");
            assert!(!record().unwrap());
            assert_eq!(fs::read_to_string(&path).unwrap(), saved);
        }
        assert_eq!(
            fs::read_to_string(neighboring_config).unwrap(),
            "name = 'other'\n"
        );
    }

    #[test]
    fn recording_generated_databases_preserves_a_binding_added_during_deploy() {
        let dir = tempfile::tempdir().unwrap();
        let network = "a".repeat(32);
        let original = format!(
            "name = 'shop'\n[envs.production]\nroute = 'shop.example.com'\nnetwork = '{network}'\n"
        );
        let path = write(&dir, &original);
        let config = TakoToml::parse(&original).unwrap();
        let edited = format!("{original}\n[envs.production.workflows]\ndb = 'other-runs'\n");
        fs::write(&path, &edited).unwrap();
        let error = config
            .record_runtime_databases(
                &path,
                "production",
                &network,
                [("channels", "shop-replay"), ("workflows", "shop-runs")].into_iter(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("[envs.production.workflows].db"));
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn remove_drops_the_resource_and_its_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            "name = \"shop\"\n\n[envs.production]\nroute = \"shop.example.com\"\ndb = { db = \"main\", other = \"orders\" }\n\n[envs.staging]\nroute = \"staging.example.com\"\ndb = { db = \"main\" }\n\n[db.main]\nbackup = \"private_backups\"\n\n[db.orders]\nbackup = \"private_backups\"\n\n[storages.private_backups]\nprovider = \"s3\"\nbucket = \"b\"\nendpoint = \"https://s3.example.test\"\nregion = \"auto\"\n",
        );
        TakoToml::remove_database_from_file(&path, "main", "0123456789abcdef0123456789abcdef")
            .unwrap();
        let config = TakoToml::load_from_file(&path).unwrap();
        assert!(!config.databases.contains_key("main"));
        assert!(config.databases.contains_key("orders"));
        assert_eq!(config.envs["production"].databases.len(), 1);
        assert!(config.envs["staging"].databases.is_empty());
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("[envs.staging]\nroute = \"staging.example.com\"\ndatabases")
        );
    }

    #[test]
    fn removing_a_kv_store_drops_only_its_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            "name = \"shop\"\n\n[envs.production]\nroute = \"shop.example.com\"\ndb = { main = \"main\" }\n# Sessions and challenges\nkv = { auth = \"sessions\", cache = \"other\" }\n\n[envs.staging]\nroute = \"staging.example.com\"\nkv = { auth = \"sessions\" }\n\n[kv.sessions]\nbackup = \"backups\"\n\n[kv.other]\nbackup = \"backups\"\n\n[storages.backups]\nbucket = \"b\"\nendpoint = \"https://s3.example.test\"\nregion = \"auto\"\n",
        );
        TakoToml::remove_kv_from_file(&path, "sessions", "0123456789abcdef0123456789abcdef")
            .unwrap();
        let config = TakoToml::load_from_file(&path).unwrap();
        assert!(!config.kv.contains_key("sessions"));
        assert!(config.kv.contains_key("other"));
        assert_eq!(config.envs["production"].kv.len(), 1);
        assert_eq!(config.envs["production"].databases.len(), 1);
        assert!(config.envs["staging"].kv.is_empty());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Sessions and challenges"));
        assert!(!text.contains("[envs.staging]\nroute = \"staging.example.com\"\nkv"));
    }

    #[test]
    fn deleting_in_another_network_preserves_channel_replay_backup_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            &dir,
            r#"
name = "shop"
[envs.production]
route = "shop.example.com"
network = "0123456789abcdef0123456789abcdef"
channels.db = "main"
[envs.staging]
route = "staging.example.com"
network = "fedcba9876543210fedcba9876543210"
db = { db = "main" }
[db.main]
backup = "backups"
[storages.backups]
bucket = "b"
endpoint = "https://s3.example.test"
region = "auto"
"#,
        );
        TakoToml::remove_database_from_file(&path, "main", "fedcba9876543210fedcba9876543210")
            .unwrap();
        let config = TakoToml::load_from_file(&path).unwrap();
        assert_eq!(
            config.envs["production"].channels.as_ref().unwrap().db,
            "main"
        );
        assert_eq!(config.databases["main"].backup.as_deref(), Some("backups"));
        assert!(config.envs["staging"].databases.is_empty());
    }
}
