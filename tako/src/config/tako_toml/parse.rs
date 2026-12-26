use super::schema::*;
use super::validation::validate_top_level_keys;
use crate::config::error::{ConfigError, Result};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

impl TakoToml {
    /// Load tako.toml from a directory
    pub fn load_from_dir<P: AsRef<Path>>(dir: P) -> Result<Self> {
        let path = dir.as_ref().join("tako.toml");
        if !path.exists() {
            return Err(ConfigError::Validation(format!(
                "Tako project file not found at {}",
                path.display()
            )));
        }

        Self::load_from_file(&path)
    }

    /// Load tako.toml from a specific file
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let content = fs::read_to_string(path.as_ref())
            .map_err(|e| ConfigError::FileRead(path.as_ref().to_path_buf(), e))?;
        let mut config = Self::parse(&content)?;
        if let Some(compose) = &mut config.compose {
            *compose = tako_compose::load_config(
                path.as_ref()
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
                &compose.file,
            )
            .map_err(ConfigError::Validation)?;
            for (service, settings) in &compose.services {
                for (environment, settings) in &settings.envs {
                    for route in settings.routes() {
                        if environment == "development" {
                            crate::validation::validate_dev_route(
                                &route,
                                config.name.as_deref().unwrap_or("app"),
                            )
                            .map_err(|e| {
                                ConfigError::Validation(format!("Compose service '{service}': {e}"))
                            })?;
                        } else {
                            crate::validation::validate_route(&route).map_err(|e| {
                                ConfigError::Validation(format!("Compose service '{service}': {e}"))
                            })?;
                        }
                    }
                }
            }
            if compose.has_sdk_services() {
                validate_compose_sdk_workflows(&config.workflows)?;
                for server in config.servers.per_server.values() {
                    if let Some(workflows) = &server.workflows {
                        validate_compose_sdk_workflows(workflows)?;
                    }
                }
            }
        }
        Ok(config)
    }

    /// Parse tako.toml content
    pub fn parse(content: &str) -> Result<Self> {
        if content.trim().is_empty() {
            return Ok(Self::default());
        }

        // First parse into a raw Value so the current schema can be validated.
        let raw: toml::Value = toml::from_str(content)?;
        validate_top_level_keys(&raw)?;

        // Parse top-level metadata
        let name = parse_optional_string(&raw, "name")?;
        let schemas = parse_string_array(&raw, "schemas")?.unwrap_or_default();
        let main = parse_optional_string(&raw, "main")?;
        let (runtime, runtime_version_pin) = parse_runtime_spec(&raw)?;
        let compile = match raw.get("compile") {
            Some(toml::Value::Boolean(value)) => *value,
            None => false,
            _ => {
                return Err(ConfigError::Validation(
                    "'compile' must be a boolean".into(),
                ));
            }
        };
        let container = parse_optional_string(&raw, "container")?;
        let image = parse_optional_string(&raw, "image")?;
        if raw
            .get("compose")
            .and_then(toml::Value::as_table)
            .is_some_and(|table| table.keys().any(|key| key != "file"))
        {
            return Err(ConfigError::Validation(
                "[compose] accepts only file; configure each service under x-tako in compose.yaml"
                    .into(),
            ));
        }
        let compose = raw
            .get("compose")
            .map(|value| value.clone().try_into())
            .transpose()?;
        let container_options = raw
            .get("container_options")
            .map(|value| value.clone().try_into())
            .transpose()?
            .unwrap_or_default();
        let preset = parse_optional_string(&raw, "preset")?;
        let dev = parse_string_array(&raw, "dev")?.unwrap_or_default();
        let install = parse_install(&raw, "install", "an array of command arguments")?;
        let start = raw
            .get("start")
            .map(|value| parse_command_args(value, "start"))
            .transpose()?
            .unwrap_or_default();
        let app_root = parse_optional_string(&raw, "app_root")?;
        let assets = parse_string_array(&raw, "assets")?.unwrap_or_default();
        let release = parse_optional_string(&raw, "release")?;
        let build = parse_build_config(&raw)?;
        let build_stages = parse_build_stages(&raw)?;
        let workflows = parse_workflows_config(&raw, "workflows", true)?.unwrap_or_default();
        let images = parse_images_config(&raw)?;
        let storages = parse_storage_resources(&raw)?;
        let databases = parse_database_resources(&raw, "db")?;
        let kv = parse_database_resources(&raw, "kv")?;
        let mut config = TakoToml {
            name,
            schemas,
            main,
            runtime,
            runtime_version_pin,
            compile,
            container,
            image,
            compose,
            container_options,
            preset,
            dev,
            install,
            start,
            app_root,
            assets,
            release,
            build,
            build_stages,
            workflows,
            images,
            storages,
            databases,
            kv,
            ..TakoToml::default()
        };

        // Parse [vars] section (global) and [vars.*] sections (per-environment)
        if let Some(table) = parse_optional_table(&raw, "vars")? {
            for (key, value) in table {
                if let Some(nested_table) = value.as_table() {
                    // Nested table - per-environment vars [vars.production], etc.
                    let mut env_vars = HashMap::new();
                    for (var_name, var_value) in nested_table {
                        env_vars.insert(
                            var_name.clone(),
                            parse_var_value(var_value, &format!("[vars.{key}].{var_name}"))?,
                        );
                    }
                    config.vars_per_env.insert(key.clone(), env_vars);
                } else {
                    // Direct scalar value - global var
                    config.vars.insert(
                        key.clone(),
                        parse_var_value(value, &format!("[vars].{key}"))?,
                    );
                }
            }
        }

        // Parse [envs.*] sections
        if let Some(table) = parse_optional_table(&raw, "envs")? {
            for (env_name, env_value) in table {
                let env_config: EnvConfig = toml::from_str(&toml::to_string(env_value)?)?;
                if env_value.get("servers").is_some() && env_config.servers.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "[envs.{env_name}].servers is empty. List at least one server or omit the field to target the whole network."
                    )));
                }
                config.envs.insert(env_name.clone(), env_config);
            }
        }

        // Parse [servers.*] sections.
        if let Some(table) = parse_optional_table(&raw, "servers")? {
            for (key, value) in table {
                let server_config = parse_server_config(key, value)?;
                config.servers.per_server.insert(key.clone(), server_config);
            }
        }

        config.validate()?;
        #[cfg(test)]
        super::json_schema::assert_accepts(content);
        Ok(config)
    }
}

fn parse_optional_table<'a>(
    raw: &'a toml::Value,
    key: &str,
) -> Result<Option<&'a toml::value::Table>> {
    let Some(value) = raw.get(key) else {
        return Ok(None);
    };
    value
        .as_table()
        .map(Some)
        .ok_or_else(|| ConfigError::Validation(format!("'{key}' must be a table")))
}

fn parse_var_value(value: &toml::Value, path: &str) -> Result<String> {
    match value {
        toml::Value::String(value) => Ok(value.clone()),
        toml::Value::Integer(value) => Ok(value.to_string()),
        toml::Value::Float(value) => Ok(value.to_string()),
        toml::Value::Boolean(value) => Ok(value.to_string()),
        toml::Value::Datetime(value) => Ok(value.to_string()),
        toml::Value::Array(_) | toml::Value::Table(_) => Err(ConfigError::Validation(format!(
            "{path} must be a string, number, boolean, or datetime"
        ))),
    }
}

fn parse_storage_resources(raw: &toml::Value) -> Result<HashMap<String, StorageResourceConfig>> {
    let mut resources = HashMap::new();
    let Some(storages) = raw.get("storages") else {
        return Ok(resources);
    };
    let table = storages
        .as_table()
        .ok_or_else(|| ConfigError::Validation("'storages' must be a table".to_string()))?;

    for (name, value) in table {
        let resource: StorageResourceConfig = toml::from_str(&toml::to_string(value)?)?;
        resources.insert(name.clone(), resource);
    }

    Ok(resources)
}

/// `[db.*]` or `[kv.*]`: per-database settings, keyed by name.
fn parse_database_resources(
    raw: &toml::Value,
    section: &str,
) -> Result<HashMap<String, DatabaseResourceConfig>> {
    let mut resources = HashMap::new();
    let Some(databases) = raw.get(section) else {
        return Ok(resources);
    };
    let table = databases
        .as_table()
        .ok_or_else(|| ConfigError::Validation(format!("'{section}' must be a table")))?;
    for (name, value) in table {
        if section == "db"
            && let Some(key) = ["id", "server", "access"]
                .into_iter()
                .find(|key| value.get(key).is_some())
        {
            return Err(ConfigError::Validation(format!(
                "[db.{name}].{key} is no longer set in tako.toml: the network state records where each database lives. Remove it; `tako db list` shows the network's databases."
            )));
        }
        let resource: DatabaseResourceConfig = toml::from_str(&toml::to_string(value)?)
            .map_err(|e| ConfigError::Validation(format!("[{section}.{name}]: {e}")))?;
        resources.insert(name.clone(), resource);
    }
    Ok(resources)
}

fn parse_images_config(raw: &toml::Value) -> Result<tako_images::ImagesConfig> {
    let Some(value) = raw.get("images") else {
        return Ok(tako_images::ImagesConfig::default());
    };
    toml::from_str(&toml::to_string(value)?).map_err(ConfigError::TomlParse)
}

fn parse_server_config(name: &str, value: &toml::Value) -> Result<ServerConfig> {
    let table = value
        .as_table()
        .ok_or_else(|| ConfigError::Validation(format!("[servers.{name}] must be a table")))?;
    for key in table.keys() {
        if key != "workflows" {
            return Err(ConfigError::Validation(format!(
                "Unknown key 'servers.{name}.{key}'"
            )));
        }
    }
    let workflows = parse_workflows_config(value, &format!("servers.{name}.workflows"), false)?;
    Ok(ServerConfig { workflows })
}

fn parse_workflows_config(
    raw: &toml::Value,
    path: &str,
    allow_retention: bool,
) -> Result<Option<WorkflowsConfig>> {
    let Some(value) = raw.get("workflows") else {
        return Ok(None);
    };
    let table = value
        .as_table()
        .ok_or_else(|| ConfigError::Validation(format!("'{path}' must be a table")))?;

    let mut config = WorkflowsConfig::default();
    for (field, field_value) in table {
        match field.as_str() {
            "run" => {
                config.base.run = Some(parse_command_args(field_value, &format!("{path}.run"))?);
            }
            "retention" if allow_retention => {
                config.retention_ms = parse_workflow_retention(field_value)?;
            }
            "retention" => {
                return Err(ConfigError::Validation(
                    "'retention' belongs in the app's [workflows] section".into(),
                ));
            }
            "workers" => {
                config.base.workers =
                    Some(parse_u32_field(field_value, &format!("{path}.workers"), 0)?)
            }
            "concurrency" => {
                config.base.concurrency = Some(parse_u32_field(
                    field_value,
                    &format!("{path}.concurrency"),
                    1,
                )?)
            }
            worker => {
                let group_table = field_value.as_table().ok_or_else(|| {
                    ConfigError::Validation(format!("'{path}.{worker}' must be a table"))
                })?;
                config.groups.insert(
                    worker.to_string(),
                    parse_workflow_worker_config(group_table, &format!("{path}.{worker}"))?,
                );
            }
        }
    }

    Ok(Some(config))
}

fn parse_workflow_retention(value: &toml::Value) -> Result<Option<i64>> {
    let raw = value.as_str().ok_or_else(|| {
        ConfigError::Validation("'workflows.retention' must be a duration or 'forever'".into())
    })?;
    if raw == "forever" {
        return Ok(None);
    }
    let (number, unit) = raw
        .chars()
        .last()
        .and_then(|unit| raw.strip_suffix(unit).map(|number| (number, unit)))
        .unwrap_or(("", '\0'));
    let multiplier: i64 = match unit {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => 0,
    };
    let millis = number
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            ConfigError::Validation(
                "'workflows.retention' must be a positive duration (s, m, h, d) or 'forever'"
                    .into(),
            )
        })?;
    Ok(Some(millis))
}

fn parse_workflow_worker_config(
    table: &toml::value::Table,
    path: &str,
) -> Result<WorkflowWorkerConfig> {
    let mut config = WorkflowWorkerConfig::default();
    for (field, value) in table {
        match field.as_str() {
            "workers" => {
                config.workers = Some(parse_u32_field(value, &format!("{path}.workers"), 0)?)
            }
            "concurrency" => {
                config.concurrency =
                    Some(parse_u32_field(value, &format!("{path}.concurrency"), 1)?)
            }
            "run" => config.run = Some(parse_command_args(value, &format!("{path}.run"))?),
            other => {
                return Err(ConfigError::Validation(format!(
                    "Unknown key '{path}.{other}'"
                )));
            }
        }
    }
    Ok(config)
}

fn parse_u32_field(value: &toml::Value, path: &str, min: u32) -> Result<u32> {
    let n = value
        .as_integer()
        .ok_or_else(|| ConfigError::Validation(format!("'{path}' must be an integer")))?;
    u32::try_from(n).ok().filter(|&v| v >= min).ok_or_else(|| {
        ConfigError::Validation(format!("'{path}' must be between {min} and {}", u32::MAX))
    })
}

fn parse_install<T: serde::de::DeserializeOwned>(
    raw: &toml::Value,
    field: &str,
    expected: &str,
) -> Result<Option<Install<T>>> {
    raw.get("install")
        .map(|value| {
            value.clone().try_into().map_err(|_| {
                ConfigError::Validation(format!("'{field}' must be false or {expected}"))
            })
        })
        .transpose()
}

fn parse_build_config(raw: &toml::Value) -> Result<BuildConfig> {
    let Some(value) = raw.get("build") else {
        return Ok(BuildConfig::default());
    };

    let table = value
        .as_table()
        .ok_or_else(|| ConfigError::Validation("'build' must be a table ([build])".to_string()))?;
    validate_build_keys(table)?;

    Ok(BuildConfig {
        run: parse_optional_string(value, "run")?,
        install: parse_install(value, "build.install", "a shell command")?,
        builder_image: parse_optional_string(value, "builder_image")?,
        runtime_image: parse_optional_string(value, "runtime_image")?,
        builder_setup: parse_optional_string(value, "builder_setup")?,
        runtime_setup: parse_optional_string(value, "runtime_setup")?,
        cwd: parse_optional_string(value, "cwd")?,
        include: parse_string_array(value, "include")?.unwrap_or_default(),
        exclude: parse_string_array(value, "exclude")?.unwrap_or_default(),
    })
}

fn validate_build_keys(table: &toml::value::Table) -> Result<()> {
    for key in table.keys() {
        if !matches!(
            key.as_str(),
            "run"
                | "install"
                | "cwd"
                | "include"
                | "exclude"
                | "builder_image"
                | "runtime_image"
                | "builder_setup"
                | "runtime_setup"
        ) {
            return Err(ConfigError::Validation(format!(
                "Unknown key 'build.{key}'"
            )));
        }
    }

    Ok(())
}

fn parse_runtime_spec(raw: &toml::Value) -> Result<(Option<String>, Option<String>)> {
    let Some(spec) = parse_optional_string(raw, "runtime")? else {
        return Ok((None, None));
    };
    let Some((id, version)) = spec.split_once('@') else {
        return Ok((Some(spec.trim().into()), None));
    };
    let version = version.trim();
    // The version becomes part of a literal Dockerfile image reference.
    if !valid_runtime_version(version) {
        return Err(ConfigError::Validation(
            "Use a numeric runtime version such as bun@1.4.5 or node@24".into(),
        ));
    }
    Ok((Some(id.trim().into()), Some(version.into())))
}

pub(crate) fn valid_runtime_version(version: &str) -> bool {
    version.split('.').count() <= 3
        && version
            .split('.')
            .all(|part| (1..=10).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_optional_string(raw: &toml::Value, key: &str) -> Result<Option<String>> {
    let Some(value) = raw.get(key) else {
        return Ok(None);
    };
    value
        .as_str()
        .map(|s| Some(s.to_string()))
        .ok_or_else(|| ConfigError::Validation(format!("'{}' must be a string", key)))
}

fn parse_build_stages(raw: &toml::Value) -> Result<Vec<BuildStage>> {
    let Some(value) = raw.get("build_stages") else {
        return Ok(Vec::new());
    };
    let Some(stages) = value.as_array() else {
        return Err(ConfigError::Validation(
            "'build_stages' must be an array of tables ([[build_stages]])".to_string(),
        ));
    };

    let mut parsed = Vec::with_capacity(stages.len());
    for (index, stage_value) in stages.iter().enumerate() {
        let Some(stage_table) = stage_value.as_table() else {
            return Err(ConfigError::Validation(format!(
                "'build_stages[{index}]' must be a table"
            )));
        };

        for key in stage_table.keys() {
            if !matches!(key.as_str(), "name" | "cwd" | "install" | "run" | "exclude") {
                return Err(ConfigError::Validation(format!(
                    "Unknown key 'build_stages[{index}].{key}'"
                )));
            }
        }

        let name = parse_build_stage_optional_string(stage_table, index, "name")?;
        let cwd = parse_build_stage_optional_string(stage_table, index, "cwd")?;
        let install = parse_install(
            stage_value,
            &format!("build_stages[{index}].install"),
            "a shell command",
        )?;
        let run = parse_build_stage_required_string(stage_table, index, "run")?;
        let exclude =
            parse_build_stage_string_array(stage_table, index, "exclude")?.unwrap_or_default();

        parsed.push(BuildStage {
            name,
            cwd,
            install,
            run,
            exclude,
        });
    }

    Ok(parsed)
}

fn parse_build_stage_optional_string(
    stage_table: &toml::value::Table,
    index: usize,
    key: &str,
) -> Result<Option<String>> {
    let Some(value) = stage_table.get(key) else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' must be a string"
        )));
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' cannot be empty"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_build_stage_required_string(
    stage_table: &toml::value::Table,
    index: usize,
    key: &str,
) -> Result<String> {
    let Some(value) = stage_table.get(key) else {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' is required"
        )));
    };
    let Some(value) = value.as_str() else {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' must be a string"
        )));
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' cannot be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_build_stage_string_array(
    stage_table: &toml::value::Table,
    index: usize,
    key: &str,
) -> Result<Option<Vec<String>>> {
    let Some(value) = stage_table.get(key) else {
        return Ok(None);
    };
    let Some(arr) = value.as_array() else {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].{key}' must be an array of strings"
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(ConfigError::Validation(format!(
                "'build_stages[{index}].{key}' must be an array of strings"
            )));
        };
        out.push(s.to_string());
    }
    Ok(Some(out))
}

fn parse_command_args(value: &toml::Value, field: &str) -> Result<Vec<String>> {
    let error = || {
        ConfigError::Validation(format!(
            "'{field}' must be a non-empty array of strings starting with an executable"
        ))
    };
    let args = value.as_array().ok_or_else(error)?;
    if args
        .first()
        .and_then(toml::Value::as_str)
        .is_none_or(|program| program.trim().is_empty())
    {
        return Err(error());
    }
    args.iter()
        .map(|arg| arg.as_str().map(str::to_owned).ok_or_else(error))
        .collect()
}

fn parse_string_array(raw: &toml::Value, key: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = raw.get(key) else {
        return Ok(None);
    };
    let arr = value
        .as_array()
        .ok_or_else(|| ConfigError::Validation(format!("'{}' must be an array of strings", key)))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(ConfigError::Validation(format!(
                "'{}' must be an array of strings",
                key
            )));
        };
        out.push(s.to_string());
    }
    Ok(Some(out))
}

/// Compose SDK workflow workers are always-on Compose services. Tako never
/// spawns them, so worker commands, counts and concurrency do not apply.
fn validate_compose_sdk_workflows(workflows: &WorkflowsConfig) -> Result<()> {
    let configures_workers = |worker: &WorkflowWorkerConfig| {
        worker.run.is_some() || worker.workers.is_some() || worker.concurrency.is_some()
    };
    if configures_workers(&workflows.base)
        || !workflows.groups.is_empty()
        || workflows.groups.values().any(configures_workers)
    {
        return Err(ConfigError::Validation(
            "Compose groups with sdk: true services run workflow workers as Compose services; remove [workflows] run, workers, concurrency and worker groups (set TAKO_WORKFLOW_WORKER and TAKO_WORKER_CONCURRENCY in the worker's Compose environment)".into(),
        ));
    }
    Ok(())
}
