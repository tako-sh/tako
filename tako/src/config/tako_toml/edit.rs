use super::schema::StorageResourceConfig;
use super::schema::{TAKO_TOML_SCHEMA_DIRECTIVE, TakoToml};
use crate::config::error::{ConfigError, Result};
use std::fs;
use std::io::Write;
use std::path::Path;
use toml_edit::{DocumentMut, Item, TableLike};

/// Serialize edits from Tako commands and replace a validated config atomically.
pub(super) fn edit_document(
    path: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> Result<()>,
) -> Result<bool> {
    let directory = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let state = directory.join(".tako");
    fs::create_dir_all(&state).map_err(|error| ConfigError::FileWrite(state.clone(), error))?;
    let lock_path = state.join("config.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|error| ConfigError::FileWrite(lock_path.clone(), error))?;
    lock.lock()
        .map_err(|error| ConfigError::FileWrite(lock_path, error))?;

    let read_error = |error| ConfigError::FileRead(path.to_path_buf(), error);
    let original = fs::read_to_string(path).map_err(read_error)?;
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|error| ConfigError::Validation(format!("{}: {error}", path.display())))?;
    edit(&mut doc)?;
    let text = doc.to_string();
    if text == original {
        return Ok(false);
    }
    TakoToml::parse(&text)?;
    let permissions = fs::metadata(path).map_err(read_error)?.permissions();
    let write_error = |error| ConfigError::FileWrite(path.to_path_buf(), error);
    let mut temporary = tempfile::NamedTempFile::new_in(directory).map_err(write_error)?;
    temporary.write_all(text.as_bytes()).map_err(write_error)?;
    temporary
        .as_file()
        .set_permissions(permissions)
        .map_err(write_error)?;
    temporary
        .persist(path)
        .map_err(|error| write_error(error.error))?;
    Ok(true)
}

pub(super) fn environment_table<'a>(
    doc: &'a mut DocumentMut,
    path: &Path,
    env: &str,
) -> Result<&'a mut dyn TableLike> {
    doc.get_mut("envs")
        .and_then(Item::as_table_like_mut)
        .and_then(|envs| envs.get_mut(env))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| {
            ConfigError::Validation(format!(
                "Environment '{env}' is not configured in {}",
                path.display()
            ))
        })
}

impl TakoToml {
    /// Add a server to `[envs.<name>].servers` in `tako.toml` under the given directory.
    pub fn upsert_server_env_in_dir<P: AsRef<Path>>(
        dir: P,
        server_name: &str,
        env: &str,
    ) -> Result<()> {
        let path = dir.as_ref().join("tako.toml");
        Self::upsert_server_env_in_file(path, server_name, env)
    }

    pub fn upsert_server_env_in_file<P: AsRef<Path>>(
        path: P,
        server_name: &str,
        env: &str,
    ) -> Result<()> {
        let path = path.as_ref();
        let (mut doc, schema_directive) = load_or_create_toml_document(path)?;
        let root = doc
            .as_table_mut()
            .ok_or_else(|| ConfigError::Validation("tako.toml must be a TOML table".to_string()))?;

        let envs = root
            .entry("envs")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| {
                ConfigError::Validation(
                    "Invalid [envs] section: expected table structure".to_string(),
                )
            })?;

        for (env_name, env_value) in envs.iter_mut() {
            if env_name == "development" || env_name == env {
                continue;
            }
            let Some(env_table) = env_value.as_table_mut() else {
                return Err(ConfigError::Validation(format!(
                    "Cannot update env '{}': [envs.{}] is not a table",
                    env_name, env_name
                )));
            };
            if let Some(existing_servers) = env_table.get_mut("servers") {
                let Some(array) = existing_servers.as_array_mut() else {
                    return Err(ConfigError::Validation(format!(
                        "Cannot update env '{}': [envs.{}].servers must be an array",
                        env_name, env_name
                    )));
                };
                array.retain(|value| value.as_str() != Some(server_name));
            }
        }

        let env_entry = envs
            .entry(env.to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        let Some(env_table) = env_entry.as_table_mut() else {
            return Err(ConfigError::Validation(format!(
                "Cannot map server '{}': [envs.{}] is not a table",
                server_name, env
            )));
        };

        match env_table.get_mut("servers") {
            Some(existing_servers) => {
                let Some(array) = existing_servers.as_array_mut() else {
                    return Err(ConfigError::Validation(format!(
                        "Cannot map server '{}': [envs.{}].servers must be an array",
                        server_name, env
                    )));
                };
                if !array
                    .iter()
                    .any(|value| value.as_str() == Some(server_name))
                {
                    array.push(toml::Value::String(server_name.to_string()));
                }
            }
            None => {
                env_table.insert(
                    "servers".to_string(),
                    toml::Value::Array(vec![toml::Value::String(server_name.to_string())]),
                );
            }
        }

        write_toml_document(path, &doc, schema_directive.as_deref())
    }

    pub fn upsert_storage_binding_in_file<P: AsRef<Path>>(
        path: P,
        env: &str,
        binding_name: &str,
        resource_name: &str,
        resource: Option<&StorageResourceConfig>,
    ) -> Result<()> {
        let path = path.as_ref();
        let (mut doc, schema_directive) = load_or_create_toml_document(path)?;
        let root = doc
            .as_table_mut()
            .ok_or_else(|| ConfigError::Validation("tako.toml must be a TOML table".to_string()))?;

        if let Some(resource) = resource {
            let storages = root
                .entry("storages")
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    ConfigError::Validation(
                        "Invalid [storages] section: expected table structure".to_string(),
                    )
                })?;
            storages.insert(
                resource_name.to_string(),
                toml::Value::try_from(resource).map_err(|e| {
                    ConfigError::Validation(format!("Failed to encode storage resource: {e}"))
                })?,
            );
        }

        let envs = root
            .entry("envs")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| {
                ConfigError::Validation(
                    "Invalid [envs] section: expected table structure".to_string(),
                )
            })?;
        let env_entry = envs
            .entry(env.to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        let env_table = env_entry.as_table_mut().ok_or_else(|| {
            ConfigError::Validation(format!("Cannot map storage: [envs.{env}] is not a table"))
        })?;
        let storage_map = env_table
            .entry("storages")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| {
                ConfigError::Validation(format!(
                    "Cannot map storage: [envs.{env}].storages must be an inline table or table"
                ))
            })?;
        storage_map.insert(
            binding_name.to_string(),
            toml::Value::String(resource_name.to_string()),
        );

        write_toml_document(path, &doc, schema_directive.as_deref())
    }
}

/// Load `tako.toml` as a TOML value, with the `#:schema` directive to keep
/// when rewriting it. New files get the published schema directive.
fn load_or_create_toml_document(path: &Path) -> Result<(toml::Value, Option<String>)> {
    let empty = || toml::Value::Table(toml::map::Map::new());
    if !path.exists() {
        return Ok((empty(), Some(TAKO_TOML_SCHEMA_DIRECTIVE.to_string())));
    }

    let content =
        fs::read_to_string(path).map_err(|e| ConfigError::FileRead(path.to_path_buf(), e))?;
    let directive = schema_directive(&content).map(str::to_string);
    if content.trim().is_empty() {
        return Ok((empty(), directive));
    }

    let doc = toml::from_str::<toml::Value>(&content).map_err(ConfigError::TomlParse)?;
    Ok((doc, directive))
}

/// The `#:schema` directive among the comments that lead the file, if any.
fn schema_directive(content: &str) -> Option<&str> {
    content
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with('#'))
        .find(|line| line.starts_with("#:schema"))
}

fn write_toml_document(
    path: &Path,
    doc: &toml::Value,
    schema_directive: Option<&str>,
) -> Result<()> {
    let mut rendered = toml::to_string_pretty(doc)
        .map_err(|e| ConfigError::Validation(format!("Failed to render tako.toml: {}", e)))?;
    if let Some(directive) = schema_directive {
        rendered = format!("{directive}\n{rendered}");
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| ConfigError::FileWrite(parent.to_path_buf(), e))?;
    }
    fs::write(path, rendered).map_err(|e| ConfigError::FileWrite(path.to_path_buf(), e))?;
    Ok(())
}
