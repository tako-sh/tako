use super::schema::*;
use crate::build::{BuildAdapter, is_nextjs_preset};
use crate::config::error::{ConfigError, Result};
use std::path::{Component, Path};

impl TakoToml {
    /// Validate the configuration
    pub fn validate(&self) -> Result<()> {
        // Validate app name if specified
        if let Some(name) = &self.name {
            validate_app_name(name)?;
        }
        for source in &self.schemas {
            if source.trim().is_empty() || source != source.trim() {
                return Err(ConfigError::Validation("schemas entries must be nonempty paths or HTTP(S) URLs without surrounding whitespace".into()));
            }
            if source.contains(":") {
                let url = reqwest::Url::parse(source).map_err(|_| {
                    ConfigError::Validation("schemas entries must be paths or HTTP(S) URLs".into())
                })?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(ConfigError::Validation(
                        "schemas URLs must use HTTP(S), without credentials or fragments".into(),
                    ));
                }
            }
        }

        if let Some(main) = &self.main
            && main.trim().is_empty()
        {
            return Err(ConfigError::Validation("main cannot be empty".to_string()));
        }

        if let Some(preset) = &self.preset
            && preset.trim().is_empty()
        {
            return Err(ConfigError::Validation(
                "preset cannot be empty".to_string(),
            ));
        }
        if let Some(preset) = &self.preset {
            let trimmed = preset.trim();
            if is_nextjs_preset(trimmed)
                && (self.compile
                    || self
                        .runtime
                        .as_deref()
                        .is_some_and(|runtime| runtime != "node"))
            {
                return Err(ConfigError::Validation(
                    "The Next.js preset requires runtime = \"node\"".into(),
                ));
            }
            if trimmed.starts_with("github:") {
                return Err(ConfigError::Validation(
                    "github preset references are not supported; use official aliases only."
                        .to_string(),
                ));
            }
            if trimmed.contains(':') {
                return Err(ConfigError::Validation(
                    "preset must be an official alias (for example `tanstack-start`); ':' references are not supported."
                        .to_string(),
                ));
            }
            if !trimmed.is_empty() && trimmed.contains('/') {
                return Err(ConfigError::Validation(
                    "preset must not include runtime namespace; set top-level `runtime` and use a local preset name (for example `preset = \"tanstack-start\"`).".to_string(),
                ));
            }
            if let Some(runtime) = self
                .runtime
                .as_deref()
                .and_then(|runtime| BuildAdapter::from_id(runtime.trim()))
                && !runtime.supports_presets()
            {
                return Err(ConfigError::Validation(format!(
                    "Runtime '{}' does not support build presets. Remove `preset`.",
                    runtime.id()
                )));
            }
            let preset_name = trimmed
                .split_once('@')
                .map_or(trimmed, |(name, _)| name)
                .trim();
            if let Some(adapter) = BuildAdapter::from_id(preset_name)
                && !adapter.supports_presets()
            {
                return Err(ConfigError::Validation(format!(
                    "'{}' is a runtime, not a preset. Set top-level `runtime = \"{}\"` instead.",
                    adapter.id(),
                    adapter.id()
                )));
            }
        }
        if let Some(runtime) = &self.runtime {
            let trimmed = runtime.trim();
            if trimmed.is_empty() {
                return Err(ConfigError::Validation(
                    "runtime cannot be empty".to_string(),
                ));
            }
            if BuildAdapter::from_id(trimmed).is_none() {
                return Err(ConfigError::Validation(
                    "Set runtime to bun, node, go, or rust with an optional @version".into(),
                ));
            }
            if self.compile && trimmed != "bun" {
                return Err(ConfigError::Validation(
                    "compile = true requires the Bun runtime".into(),
                ));
            }
            if self.compile
                && let Some(pin) = &self.runtime_version_pin
            {
                // Numeric pins select the latest matching tag; bun@1 includes 1.5.
                let mut parts = pin.split('.').filter_map(|part| part.parse::<u64>().ok());
                if matches!(
                    (parts.next(), parts.next()),
                    (Some(0), _) | (Some(1), Some(0..=4))
                ) {
                    return Err(ConfigError::Validation(format!(
                        "compile = true requires Bun 1.5 or later. The configured runtime is bun@{pin}."
                    )));
                }
            }
        }
        if let Some(Install::Command(argv)) = &self.install
            && (argv.first().is_none_or(|arg| arg.trim().is_empty())
                || argv.iter().any(|arg| arg.contains('\0')))
        {
            return Err(ConfigError::Validation(
                "'install' must start with an executable and contain no null bytes".into(),
            ));
        }
        if let Some(compose) = &self.compose {
            compose.validate().map_err(ConfigError::Validation)?;
            if self.container.is_some()
                || self.image.is_some()
                || self.container_options != Default::default()
            {
                return Err(ConfigError::Validation(
                    "compose cannot be combined with container, image, or container_options".into(),
                ));
            }
            validate_container_release_config(self)?;
            if self.install.is_some() {
                return Err(ConfigError::Validation(
                    "Compose releases cannot set a standalone install command".into(),
                ));
            }
            if self.release.is_some() || self.envs.values().any(|env| env.release.is_some()) {
                return Err(ConfigError::Validation(
                    "Compose releases cannot set a standalone release hook".into(),
                ));
            }
            if self.workflows.base.run.is_some()
                || !self.workflows.groups.is_empty()
                || self
                    .servers
                    .per_server
                    .values()
                    .any(|s| s.workflows.is_some())
            {
                return Err(ConfigError::Validation(
                    "Compose workers belong in compose.yaml".into(),
                ));
            }
            for env in self.envs.values() {
                if env.route.is_some() || env.routes.is_some() {
                    return Err(ConfigError::Validation("Compose routes belong in services.<name>.x-tako.envs.<environment> in compose.yaml".into()));
                }
            }
        }
        if let Some(image) = &self.image {
            if self.container.is_some() {
                return Err(ConfigError::Validation(
                    "image cannot be combined with container".into(),
                ));
            }
            tako_core::container::validate_registry_image(image)
                .map_err(ConfigError::Validation)?;
            validate_container_release_config(self)?;
        }
        if self.container_options.tcp_port.is_some()
            && self.image.is_none()
            && self.container.is_none()
        {
            return Err(ConfigError::Validation(
                "container_options.tcp_port requires image or container".into(),
            ));
        }
        self.container_options
            .validate()
            .map_err(ConfigError::Validation)?;
        if let Some(container) = &self.container {
            validate_relative_file(container, "container")?;
            validate_container_release_config(self)?;
        }
        for asset_path in &self.assets {
            validate_asset_path(asset_path)?;
        }
        if let Some(app_root) = &self.app_root {
            validate_relative_dir(app_root, "app_root")?;
        }
        for worker_name in self.workflows.groups.keys() {
            validate_workflow_worker_name(worker_name)?;
        }
        for (server_name, server) in &self.servers.per_server {
            validate_server_name(server_name)?;
            if let Some(workflows) = &server.workflows {
                for worker_name in workflows.groups.keys() {
                    validate_workflow_worker_name(worker_name)?;
                }
            }
        }
        self.images.validate().map_err(|error| {
            ConfigError::Validation(format!("invalid [images] configuration: {error}"))
        })?;
        if let Some(cwd) = &self.build.cwd {
            validate_relative_dir(cwd, "build.cwd")?;
            // Native code generation still uses build.cwd in staged builds.
            if !self.build_stages.is_empty()
                && matches!(self.runtime.as_deref(), Some("bun" | "node"))
            {
                return Err(ConfigError::Validation(
                    "With [[build_stages]], set cwd on the relevant stage instead of [build]."
                        .into(),
                ));
            }
        }
        for (field, value) in [
            ("build.builder_image", &self.build.builder_image),
            ("build.runtime_image", &self.build.runtime_image),
        ] {
            if let Some(image) = value {
                validate_base_image(image, field)?;
            }
        }
        for (field, value) in [
            ("build.builder_setup", &self.build.builder_setup),
            ("build.runtime_setup", &self.build.runtime_setup),
        ] {
            if let Some(script) = value {
                validate_build_script(script, field)?;
            }
        }
        if let Some(Install::Command(script)) = &self.build.install {
            validate_build_script(script, "build.install")?;
        }
        for include in &self.build.include {
            validate_build_glob(include, "build.include")?;
        }
        for exclude in &self.build.exclude {
            validate_build_glob(exclude, "build.exclude")?;
        }
        // Build stages own commands and exclusions; [build].include also applies to staged output.
        let has_build_run = self
            .build
            .run
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty());
        if has_build_run && !self.build_stages.is_empty() {
            return Err(ConfigError::Validation(
                "Cannot use both [build] with 'run' and [[build_stages]]; they are mutually exclusive."
                    .to_string(),
            ));
        }
        if !self.build_stages.is_empty() && !self.build.exclude.is_empty() {
            return Err(ConfigError::Validation(
                "Cannot use [build].exclude with [[build_stages]]. Set exclude on the relevant stages."
                    .to_string(),
            ));
        }
        if !self.build_stages.is_empty() && self.build.install.is_some() {
            return Err(ConfigError::Validation(
                "With [[build_stages]], set install on the relevant stage instead of [build]."
                    .into(),
            ));
        }
        for (index, stage) in self.build_stages.iter().enumerate() {
            validate_build_stage(stage, index)?;
            for exclude in &stage.exclude {
                validate_build_glob(exclude, &format!("build_stages[{index}].exclude"))?;
            }
        }

        // Validate each environment
        for (env_name, env_config) in &self.envs {
            if let Some(network) = &env_config.network {
                crate::config::validate_network_id(network)?;
                if env_name == "development" {
                    return Err(ConfigError::Validation(
                        "[envs.development].network is not supported: development runs locally with `tako dev`".into(),
                    ));
                }
            }
            let is_development = env_name == "development";

            // Cannot have both route and routes
            if env_config.route.is_some() && env_config.routes.is_some() {
                return Err(ConfigError::Validation(format!(
                    "Environment '{}' cannot have both 'route' and 'routes'",
                    env_name
                )));
            }

            if self.container_options.tcp_port.is_some()
                && (env_config.route.is_some() || env_config.routes.is_some())
            {
                return Err(ConfigError::Validation(
                    "Private TCP services cannot have HTTP routes".into(),
                ));
            }
            if self.compose.is_none()
                && self.container_options.tcp_port.is_none()
                && !is_development
                && env_config.route.is_none()
                && env_config.routes.is_none()
            {
                return Err(ConfigError::Validation(format!(
                    "Environment '{}' must define either 'route' or 'routes'",
                    env_name
                )));
            }

            if let Some(routes) = &env_config.routes
                && routes.is_empty()
                && !is_development
            {
                return Err(ConfigError::Validation(format!(
                    "Environment '{}' has empty 'routes'; define at least one route",
                    env_name
                )));
            }

            // Validate route patterns
            if let Some(route) = &env_config.route {
                validate_route_pattern(route)?;
            }
            if let Some(routes) = &env_config.routes {
                for route in routes {
                    validate_route_pattern(route)?;
                }
            }
            if env_config.idle_timeout == 0 {
                return Err(ConfigError::Validation(format!(
                    "Environment '{}' has invalid idle_timeout 0",
                    env_name
                )));
            }
            for server_name in &env_config.servers {
                if server_name.parse::<tako_network::DeviceName>().is_err()
                    && server_name.parse::<tako_network::DeviceId>().is_err()
                {
                    return Err(ConfigError::Validation(format!(
                        "Invalid server selector '{server_name}' in [envs.{env_name}].servers. Use an enrolled server name or device ID."
                    )));
                }
            }
            for (binding_name, resource_name) in &env_config.storages {
                super::super::validate_storage_name(binding_name)?;
                super::super::validate_storage_name(resource_name)?;
                if !is_development
                    && resource_name != super::super::BUILTIN_LOCAL_STORAGE_RESOURCE_NAME
                    && !self.storages.contains_key(resource_name)
                {
                    return Err(ConfigError::Validation(format!(
                        "Environment '{}' storage '{}' references missing storage resource '{}'",
                        env_name, binding_name, resource_name
                    )));
                }
            }
            for (binding_name, database_name) in env_config.databases.iter().chain(&env_config.kv) {
                tako_core::validate_database_name(binding_name).map_err(ConfigError::Validation)?;
                tako_core::validate_database_name(database_name)
                    .map_err(ConfigError::Validation)?;
            }
            // Both kinds of binding reach apps through one set of names on
            // the server.
            let mut shared: Vec<&String> = env_config
                .kv
                .keys()
                .filter(|name| env_config.databases.contains_key(*name))
                .collect();
            shared.sort();
            if let Some(name) = shared.first() {
                return Err(ConfigError::Validation(format!(
                    "Environment '{env_name}' binds '{name}' in both db and kv; give the KV store binding another name"
                )));
            }
            if let Some(channels) = &env_config.channels {
                tako_core::validate_database_name(&channels.db).map_err(|error| {
                    ConfigError::Validation(format!("[envs.{env_name}.channels].db: {error}"))
                })?;
                if env_config.kv.values().any(|store| *store == channels.db) {
                    return Err(ConfigError::Validation(format!(
                        "[envs.{env_name}.channels].db names '{}', which this environment binds as a KV store; channel replay needs a SQL database",
                        channels.db
                    )));
                }
            }
            if let Some(workflows) = &env_config.workflows {
                tako_core::validate_database_name(&workflows.db).map_err(|error| {
                    ConfigError::Validation(format!("[envs.{env_name}.workflows].db: {error}"))
                })?;
                if env_config.kv.values().any(|store| *store == workflows.db) {
                    return Err(ConfigError::Validation(format!(
                        "[envs.{env_name}.workflows].db names '{}', which this environment binds as a KV store; workflow runs need a SQL database",
                        workflows.db
                    )));
                }
                // App SQL could change the runs, its migrations would run in
                // the store, and a reset would wipe them.
                if let Some((binding, _)) = env_config
                    .databases
                    .iter()
                    .find(|(_, name)| **name == workflows.db)
                {
                    return Err(ConfigError::Validation(format!(
                        "[envs.{env_name}.workflows].db names '{}', which this environment also binds as app SQL ('{binding}'); keep workflow runs in their own database",
                        workflows.db
                    )));
                }
            }
            if let Some(backup) = &env_config.backup {
                validate_backup_config(self, env_name, backup)?;
            }
        }

        for (resource_name, resource) in &self.storages {
            super::super::validate_storage_name(resource_name)?;
            validate_storage_resource(resource_name, resource)?;
        }

        for (name, database) in &self.databases {
            validate_database_resource(self, "db", name, database)?;
        }
        for (name, store) in &self.kv {
            validate_database_resource(self, "kv", name, store)?;
            if self.databases.contains_key(name) {
                return Err(ConfigError::Validation(format!(
                    "'{name}' has both [db.{name}] and [kv.{name}]; a name is one database or one KV store"
                )));
            }
        }

        Ok(())
    }
}

fn validate_database_resource(
    config: &TakoToml,
    section: &str,
    name: &str,
    database: &DatabaseResourceConfig,
) -> Result<()> {
    tako_core::validate_database_name(name).map_err(ConfigError::Validation)?;
    if let Some(storage) = &database.backup {
        let Some(resource) = config.storages.get(storage) else {
            return Err(ConfigError::Validation(format!(
                "[{section}.{name}].backup references missing storage resource '{storage}'"
            )));
        };
        if resource.provider != tako_core::StorageProvider::S3 {
            return Err(ConfigError::Validation(format!(
                "[{section}.{name}].backup storage '{storage}' must use provider 's3'"
            )));
        }
        if resource.public_base_url.is_some() {
            return Err(ConfigError::Validation(format!(
                "[{section}.{name}].backup storage '{storage}' must be private; remove public_base_url or use a separate private storage resource"
            )));
        }
    }
    Ok(())
}

fn validate_backup_config(config: &TakoToml, env_name: &str, backup: &BackupConfig) -> Result<()> {
    let resource_name = backup.storage.as_str();
    if resource_name.is_empty() {
        return Err(ConfigError::Validation(format!(
            "Environment '{env_name}' backup.storage cannot be empty"
        )));
    }
    super::super::validate_storage_name(resource_name)?;
    if resource_name == super::super::BUILTIN_LOCAL_STORAGE_RESOURCE_NAME {
        return Err(ConfigError::Validation(format!(
            "Environment '{env_name}' backup uses local storage, but backups require S3-compatible storage"
        )));
    }

    let Some(resource) = config.storages.get(resource_name) else {
        return Err(ConfigError::Validation(format!(
            "Environment '{env_name}' backup references missing storage resource '{resource_name}'"
        )));
    };
    if resource.provider != tako_core::StorageProvider::S3 {
        return Err(ConfigError::Validation(format!(
            "Environment '{env_name}' backup storage resource '{resource_name}' must use provider 's3'"
        )));
    }
    if resource.public_base_url.is_some() {
        return Err(ConfigError::Validation(format!(
            "Environment '{env_name}' backup storage resource '{resource_name}' must be private; remove public_base_url or use a separate private storage resource"
        )));
    }
    Ok(())
}

fn validate_storage_resource(name: &str, resource: &StorageResourceConfig) -> Result<()> {
    if name == super::super::BUILTIN_LOCAL_STORAGE_RESOURCE_NAME {
        return Err(ConfigError::Validation(
            "Storage resource 'local' is built in and cannot be declared; use storages = { <binding> = \"local\" } to select local storage"
                .to_string(),
        ));
    }

    match resource.provider {
        tako_core::StorageProvider::Local => {
            return Err(ConfigError::Validation(format!(
                "Storage resource '{name}' cannot set provider 'local'; use storages = {{ <binding> = \"local\" }} to select built-in local storage"
            )));
        }
        tako_core::StorageProvider::S3 => {
            validate_required_storage_field(name, "bucket", resource.bucket.as_deref())?;
            validate_required_storage_field(name, "endpoint", resource.endpoint.as_deref())?;
            validate_required_storage_field(name, "region", resource.region.as_deref())?;
            validate_https_url(
                resource.endpoint.as_deref().unwrap_or_default(),
                &format!("storages.{name}.endpoint"),
            )?;
            if let Some(public_base_url) = &resource.public_base_url {
                validate_https_url(public_base_url, &format!("storages.{name}.public_base_url"))?;
            }
        }
    }
    Ok(())
}

fn validate_required_storage_field(name: &str, field: &str, value: Option<&str>) -> Result<()> {
    if value.is_none_or(|value| value.trim().is_empty()) {
        return Err(ConfigError::Validation(format!(
            "Storage resource '{name}' with provider 's3' must set '{field}'"
        )));
    }
    Ok(())
}

fn validate_https_url(value: &str, field: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(value)
        .map_err(|e| ConfigError::Validation(format!("'{field}' must be a valid URL: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(ConfigError::Validation(format!("'{field}' must use https")));
    }
    if parsed.host_str().is_none() {
        return Err(ConfigError::Validation(format!(
            "'{field}' must include a host"
        )));
    }
    Ok(())
}

/// Top-level keys accepted in `tako.toml`.
pub(super) const TOP_LEVEL_KEYS: &[&str] = &[
    "name",
    "schemas",
    "runtime",
    "compile",
    "container",
    "image",
    "compose",
    "container_options",
    "preset",
    "dev",
    "install",
    "start",
    "app_root",
    "main",
    "assets",
    "release",
    "build",
    "build_stages",
    "workflows",
    "images",
    "vars",
    "envs",
    "storages",
    "db",
    "kv",
    "servers",
];

pub(super) fn validate_top_level_keys(raw: &toml::Value) -> Result<()> {
    let Some(table) = raw.as_table() else {
        return Err(ConfigError::Validation(
            "tako.toml must be a TOML table".to_string(),
        ));
    };

    for key in table.keys() {
        if !TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(ConfigError::Validation(format!("Unknown key '{}'", key)));
        }
    }

    Ok(())
}

fn validate_relative_dir(value: &str, field: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!(
            "'{field}' cannot be empty"
        )));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ConfigError::Validation(format!(
            "'{field}' must be a relative path"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::Validation(format!(
            "'{field}' must not contain '..'"
        )));
    }
    Ok(())
}

fn validate_relative_file(value: &str, field: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!("{field} cannot be empty")));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ConfigError::Validation(format!(
            "{field} must be a relative path"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::Validation(format!(
            "{field} must not contain '..'"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::CurDir))
    {
        return Err(ConfigError::Validation(format!(
            "{field} must not contain '.' path segments"
        )));
    }
    Ok(())
}

fn validate_container_release_config(config: &TakoToml) -> Result<()> {
    if config.compile {
        return Err(ConfigError::Validation(
            "compile = true requires a generated Bun image".into(),
        ));
    }
    if !config.build.include.is_empty() {
        return Err(ConfigError::Validation(
            "build.include requires a generated image. Copy runtime files into your Dockerfile or supply bindings.".into(),
        ));
    }
    if config
        .main
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Err(ConfigError::Validation(
            "container releases cannot set main; the image command starts the app".to_string(),
        ));
    }
    if !config.assets.is_empty() {
        return Err(ConfigError::Validation(
            "container releases cannot set assets; use the Dockerfile and .dockerignore to control the image"
                .to_string(),
        ));
    }
    if !config.start.is_empty() {
        return Err(ConfigError::Validation(
            "container releases cannot set start; the image command starts the app".to_string(),
        ));
    }
    if config.build != BuildConfig::default() {
        return Err(ConfigError::Validation(
            "container releases cannot use [build]. Configure the Dockerfile instead.".to_string(),
        ));
    }
    if !config.build_stages.is_empty() {
        return Err(ConfigError::Validation(
            "container releases cannot use [[build_stages]]; the Dockerfile owns production build steps"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_base_image(image: &str, field: &str) -> Result<()> {
    // FROM takes an unquoted token. Block flags, build arguments, line
    // continuations and the generated builder stage as a runtime base.
    if tako_core::container::validate_registry_image(image).is_err()
        || image.contains("://")
        || ["build", "tako-bun-tools", "tako-node-tools"]
            .iter()
            .any(|stage| image.eq_ignore_ascii_case(stage))
        || !image
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@[]".contains(&b))
    {
        return Err(ConfigError::Validation(format!(
            "'{field}' must be a literal Docker image reference"
        )));
    }
    Ok(())
}

fn validate_build_script(script: &str, field: &str) -> Result<()> {
    if script.trim().is_empty() || script.contains('\0') {
        return Err(ConfigError::Validation(format!(
            "'{field}' must be a nonempty shell command without null bytes"
        )));
    }
    Ok(())
}

fn validate_build_glob(pattern: &str, field: &str) -> Result<()> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!(
            "{field} entries cannot be empty"
        )));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ConfigError::Validation(format!(
            "{field} entry '{}' must be relative to project root",
            pattern
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::Validation(format!(
            "{field} entry '{}' must not contain '..'",
            pattern
        )));
    }

    Ok(())
}

fn validate_asset_path(asset_path: &str) -> Result<()> {
    let trimmed = asset_path.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(
            "assets entry cannot be empty".to_string(),
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ConfigError::Validation(format!(
            "assets entry '{}' must be relative to project root",
            asset_path
        )));
    }

    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::Validation(format!(
            "assets entry '{}' must not contain '..'",
            asset_path
        )));
    }

    Ok(())
}

fn validate_build_stage(stage: &BuildStage, index: usize) -> Result<()> {
    if let Some(cwd) = &stage.cwd {
        validate_build_stage_cwd(cwd, index)?;
    }
    if let Some(Install::Command(script)) = &stage.install {
        validate_build_script(script, &format!("build_stages[{index}].install"))?;
    }
    if stage.run.trim().is_empty() {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].run' cannot be empty"
        )));
    }
    Ok(())
}

fn validate_build_stage_cwd(cwd: &str, index: usize) -> Result<()> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].cwd' cannot be empty"
        )));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(ConfigError::Validation(format!(
            "'build_stages[{index}].cwd' must be relative"
        )));
    }
    // Allow ".." for monorepo traversal. The workspace-root escape guard runs at deploy
    // time when the actual workspace root is known (see resolve_stage_working_dir_for_local_build).
    Ok(())
}

/// Validate app name format
pub(super) fn validate_app_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(ConfigError::Validation(
            "App name cannot be empty".to_string(),
        ));
    }

    if name.len() > 63 {
        return Err(ConfigError::Validation(
            "App name cannot exceed 63 characters".to_string(),
        ));
    }

    // Must start with lowercase letter
    if !name
        .chars()
        .next()
        .map(|c| c.is_ascii_lowercase())
        .unwrap_or(false)
    {
        return Err(ConfigError::Validation(
            "App name must start with a lowercase letter".to_string(),
        ));
    }

    // Only lowercase letters, numbers, and hyphens
    for c in name.chars() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '-' {
            return Err(ConfigError::Validation(format!(
                "App name can only contain lowercase letters, numbers, and hyphens. Found: '{}'",
                c
            )));
        }
    }

    // Cannot end with hyphen
    if name.ends_with('-') {
        return Err(ConfigError::Validation(
            "App name cannot end with a hyphen".to_string(),
        ));
    }

    Ok(())
}

/// Validate server name format (same rules as app name)
pub(super) fn validate_server_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(ConfigError::Validation(
            "Server name cannot be empty".to_string(),
        ));
    }

    if name.len() > 63 {
        return Err(ConfigError::Validation(
            "Server name cannot exceed 63 characters".to_string(),
        ));
    }

    // Must start with lowercase letter
    if !name
        .chars()
        .next()
        .map(|c| c.is_ascii_lowercase())
        .unwrap_or(false)
    {
        return Err(ConfigError::Validation(
            "Server name must start with a lowercase letter".to_string(),
        ));
    }

    // Only lowercase letters, numbers, and hyphens
    for c in name.chars() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '-' {
            return Err(ConfigError::Validation(format!(
                "Server name can only contain lowercase letters, numbers, and hyphens. Found: '{}'",
                c
            )));
        }
    }

    // Cannot end with hyphen
    if name.ends_with('-') {
        return Err(ConfigError::Validation(
            "Server name cannot end with a hyphen".to_string(),
        ));
    }

    Ok(())
}

fn validate_workflow_worker_name(name: &str) -> Result<()> {
    validate_server_name(name).map_err(|_| {
        ConfigError::Validation(format!(
            "Workflow worker group '{}' must start with a lowercase letter and contain only lowercase letters, numbers, and hyphens",
            name
        ))
    })
}

/// Validate route pattern format using the canonical parser shared with the
/// server and routing tables.
pub(super) fn validate_route_pattern(pattern: &str) -> Result<()> {
    tako_core::routes::validate_route(pattern)
        .map_err(|error| ConfigError::InvalidRoutePattern(error.to_string()))
}
