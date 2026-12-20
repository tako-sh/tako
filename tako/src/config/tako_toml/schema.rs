use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tako_images::ImagesConfig;

pub const DEFAULT_JS_APP_ROOT: &str = "src";

/// Published JSON Schema for `tako.toml`.
pub const TAKO_TOML_SCHEMA_URL: &str = "https://tako.sh/schemas/tako-toml.json";

/// First line of generated `tako.toml` files. Taplo-based editors such as
/// Even Better TOML read it to validate and complete the file.
pub const TAKO_TOML_SCHEMA_DIRECTIVE: &str = "#:schema https://tako.sh/schemas/tako-toml.json";

/// Root configuration from tako.toml
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TakoToml {
    /// Application name (required; stable identity for deploy paths and hostnames)
    pub name: Option<String>,

    /// Local paths or HTTP(S) URLs of application schemas consumed by code generation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,

    /// Build runtime override used for default preset selection when `preset` is omitted.
    pub runtime: Option<String>,

    /// Numeric suffix of the top-level runtime, e.g. 1.4.5 in bun@1.4.5.
    #[serde(skip)]
    pub runtime_version_pin: Option<String>,

    /// Compile a Bun app to a standalone executable instead of shipping source.
    #[serde(default)]
    pub compile: bool,

    /// Containerfile used for container releases. When set, production releases
    /// use this file instead of a generated Dockerfile.
    pub container: Option<String>,
    pub image: Option<String>,
    pub compose: Option<tako_core::compose::ComposeConfig>,

    #[serde(default)]
    pub container_options: tako_core::container::ContainerOptions,

    /// App preset reference (e.g. "tanstack-start"). Provides `main` and `assets` defaults.
    pub preset: Option<String>,

    /// Custom dev command override (e.g. `["vite", "dev"]`).
    #[serde(default)]
    pub dev: Vec<String>,

    /// Run once inside the image on each server before the release hook.
    pub install: Option<Install<Vec<String>>>,

    /// Production command to start the generated image.
    #[serde(default)]
    pub start: Vec<String>,

    /// JavaScript app root, relative to the config file.
    /// `channels/`, `presence/`, `stores/`, and `workflows/` live under this directory.
    pub app_root: Option<String>,

    /// Runtime entrypoint override relative to project root
    pub main: Option<String>,

    /// Asset directories to include in the production image (e.g. ["dist/client"]).
    #[serde(default)]
    pub assets: Vec<String>,

    /// Build settings for production image generation.
    #[serde(default)]
    pub build: BuildConfig,

    /// Multi-stage build (mutually exclusive with `build.run`).
    #[serde(default)]
    pub build_stages: Vec<BuildStage>,

    /// [vars] section - global environment variables
    #[serde(default)]
    pub vars: HashMap<String, String>,

    /// [vars.*] sections - per-environment variables
    #[serde(default)]
    pub vars_per_env: HashMap<String, HashMap<String, String>>,

    /// [envs.*] sections - environment configurations
    #[serde(default)]
    pub envs: HashMap<String, EnvConfig>,

    /// [storages.*] sections - reusable S3-compatible storage resource configurations.
    #[serde(default)]
    pub storages: HashMap<String, StorageResourceConfig>,

    /// [db.*] sections - per-database settings for the Tako-hosted SQL
    /// databases this project binds in `[envs.<env>].db`.
    #[serde(default, rename = "db")]
    pub databases: HashMap<String, DatabaseResourceConfig>,

    /// [kv.*] sections - per-store settings for the Tako-hosted KV stores
    /// this project binds in `[envs.<env>].kv`.
    #[serde(default)]
    pub kv: HashMap<String, DatabaseResourceConfig>,

    /// Release hook run on the deploy leader before activation.
    /// Generated JavaScript images also accept a module that exports a hook.
    /// Can be overridden per environment via `[envs.<name>].release`.
    pub release: Option<String>,

    /// [workflows] section - base workflow worker configuration and named
    /// worker-group overrides.
    #[serde(default)]
    pub workflows: WorkflowsConfig,

    /// [servers.*] sections - per-app-per-server configuration.
    #[serde(default)]
    pub servers: ServersConfig,

    /// [images] section - public image optimizer allowlists and variants.
    #[serde(default)]
    pub images: ImagesConfig,
}

/// Omit the field to use the runtime default. An explicit `false` disables it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(untagged, expecting = "expected false or an install command")]
pub enum Install<T> {
    #[serde(with = "disabled_install")]
    #[cfg_attr(test, schemars(schema_with = "disabled_install::schema"))]
    Disabled,
    Command(T),
}

mod disabled_install {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(false)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
        match bool::deserialize(deserializer)? {
            false => Ok(()),
            true => Err(serde::de::Error::custom("omit install to use the default")),
        }
    }

    #[cfg(test)]
    pub(super) fn schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "const": false })
    }
}

/// Build configuration from [build].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(deny_unknown_fields))]
pub struct BuildConfig {
    /// Build command (e.g. "vinxi build", "bun run build").
    pub run: Option<String>,

    /// Shell command that installs build dependencies. Set to false to skip installation.
    pub install: Option<Install<String>>,

    /// Base image for the generated build stage.
    pub builder_image: Option<String>,

    /// Base image for the generated production stage.
    pub runtime_image: Option<String>,

    /// Shell command to prepare the builder image before installing dependencies.
    pub builder_setup: Option<String>,

    /// Shell command to prepare the production image during the build.
    pub runtime_setup: Option<String>,

    /// Working directory for build commands, relative to the project root.
    pub cwd: Option<String>,

    /// Project-relative file globs to include in the image after the build.
    #[serde(default)]
    pub include: Vec<String>,

    /// File globs to exclude from the production image.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Custom build stage from [[build_stages]].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(deny_unknown_fields))]
pub struct BuildStage {
    /// Optional display label.
    #[serde(default)]
    pub name: Option<String>,

    /// Optional working directory relative to tako.toml location.
    /// Allows ".." for monorepo traversal (guarded against escaping workspace root).
    #[serde(default)]
    pub cwd: Option<String>,

    /// Shell command that installs dependencies before `run`. Set to false to skip it.
    #[serde(default)]
    pub install: Option<Install<String>>,

    /// Required stage command.
    pub run: String,

    /// File globs to exclude from the production image.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Environment configuration from [envs.*]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EnvConfig {
    /// Native network's stable 32-character hexadecimal ID. Local aliases
    /// belong to this machine and are never stored in project configuration.
    #[cfg_attr(test, schemars(regex(pattern = r"^[0-9a-f]{32}$")))]
    pub network: Option<String>,

    /// Route: an exact host, wildcard host, or either with a path, such as
    /// `app.example.com`, `*.example.com`, or `example.com/api/*`.
    /// Mutually exclusive with `routes`.
    pub route: Option<String>,

    /// Multiple routes. Mutually exclusive with `route`.
    pub routes: Option<Vec<String>>,

    /// Deployment targets: enrolled server names or device IDs in the
    /// environment's network. Omit to target every server in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<String>,

    /// Storage bindings assigned to this environment.
    ///
    /// Key = app binding name exposed as `tako.storages.<key>`.
    /// Value = backing storage resource name from `[storages.<value>]`, or
    /// the built-in `local` resource.
    #[serde(default)]
    pub storages: HashMap<String, String>,

    /// Database bindings assigned to this environment.
    ///
    /// Key = app binding name exposed as `tako.db.<key>`.
    /// Value = name of a database created with `tako db create`.
    #[serde(default, rename = "db")]
    pub databases: HashMap<String, String>,

    /// KV store bindings assigned to this environment.
    ///
    /// Key = app binding name exposed as `tako.kv.<key>`.
    /// Value = name of a KV store created with `tako kv create`. Binding
    /// names are shared with `db`: each is used once per environment.
    #[serde(default)]
    pub kv: HashMap<String, String>,
    /// Channel replay settings for this environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<ChannelsConfig>,

    /// Workflow storage settings for this environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<WorkflowsEnvConfig>,

    /// Default backup storage of the hosted databases and KV stores this
    /// environment binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupConfig>,

    /// Client source-IP mode for requests to this environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<tako_core::SourceIpMode>,

    /// Certificate provider for public route HTTPS.
    #[serde(default)]
    pub ssl: tako_core::SslProvider,

    /// Idle timeout in seconds (300 = 5 minutes).
    #[serde(default = "default_idle_timeout")]
    #[cfg_attr(test, schemars(range(min = 1)))]
    pub idle_timeout: u32,

    /// Per-environment release command override. An empty string explicitly
    /// clears the top-level `release` command for this environment.
    pub release: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChannelsConfig {
    /// Hosted database name for channel replay, separate from app database bindings.
    #[cfg_attr(test, schemars(regex(pattern = super::json_schema::DATABASE_NAME_PATTERN)))]
    pub db: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkflowsEnvConfig {
    /// Hosted database name for workflow runs, separate from app database bindings.
    #[cfg_attr(test, schemars(regex(pattern = super::json_schema::DATABASE_NAME_PATTERN)))]
    pub db: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// Private S3-compatible storage resource that receives the backups of
    /// the hosted databases and KV stores this environment binds, unless
    /// `[db.<name>]` or `[kv.<name>]` names another.
    pub storage: String,
}

/// Settings for a Tako-hosted database, from `[db.<name>]`, or a KV
/// store, from `[kv.<name>]`. The database itself, its server and access,
/// live in the network's records; this table is needed only to override the
/// environment's backup storage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DatabaseResourceConfig {
    /// Private S3-compatible storage resource that receives backups.
    /// Defaults to the deploying environment's `backup.storage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
}

/// S3-compatible storage resource from [storages.*]. Credentials are stored
/// encrypted in the ignored local state and the network state, not here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StorageResourceConfig {
    /// Storage provider. Only `s3` can be declared; `local` is built in.
    #[serde(default = "default_storage_provider")]
    pub provider: tako_core::StorageProvider,
    /// Bucket name. Required for `s3`.
    #[serde(default)]
    pub bucket: Option<String>,
    /// HTTPS endpoint URL. Required for `s3`.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Region, such as `auto`. Required for `s3`.
    #[serde(default)]
    pub region: Option<String>,
    /// Use path-style bucket URLs instead of virtual-hosted bucket URLs.
    #[serde(default)]
    pub force_path_style: bool,
    /// Public HTTPS base URL for objects. Backup storage must not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
}

impl Default for StorageResourceConfig {
    fn default() -> Self {
        Self {
            provider: default_storage_provider(),
            bucket: None,
            endpoint: None,
            region: None,
            force_path_style: false,
            public_base_url: None,
        }
    }
}

impl StorageResourceConfig {
    pub fn local() -> Self {
        Self {
            provider: tako_core::StorageProvider::Local,
            bucket: None,
            endpoint: None,
            region: None,
            force_path_style: false,
            public_base_url: None,
        }
    }
}

fn default_storage_provider() -> tako_core::StorageProvider {
    tako_core::StorageProvider::S3
}

pub(super) fn default_idle_timeout() -> u32 {
    300
}

fn default_workers() -> u32 {
    0
}

fn default_concurrency() -> u32 {
    tako_workflows::DEFAULT_WORKER_CONCURRENCY
}

/// [servers] section — per-server overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ServersConfig {
    /// Per-server overrides. Keyed by server name. Populated from
    /// `[servers.<name>]`.
    #[serde(default, flatten)]
    pub per_server: HashMap<String, ServerConfig>,
}

/// Per-server configuration: `[servers.<name>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Per-server workflows override.
    #[serde(default)]
    pub workflows: Option<WorkflowsConfig>,
}

/// Concrete workflow worker settings after inheritance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EffectiveWorkflowsConfig {
    /// Number of always-on worker processes. `0` means scale-to-zero:
    /// spawn on enqueue/cron tick, exit after `worker_idle_timeout`.
    #[serde(default = "default_workers")]
    pub workers: u32,

    /// Max parallel task slots per worker. Default `10`.
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
}

impl Default for EffectiveWorkflowsConfig {
    fn default() -> Self {
        Self {
            workers: default_workers(),
            concurrency: default_concurrency(),
        }
    }
}

/// Partial workflow worker settings from `[workflows]`,
/// `[workflows.<worker>]`, `[servers.<name>.workflows]`, and
/// `[servers.<name>.workflows.<worker>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkflowWorkerConfig {
    /// Image entrypoint and literal arguments for this workflow worker group.
    #[serde(default)]
    #[cfg_attr(test, schemars(length(min = 1)))]
    pub run: Option<Vec<String>>,

    /// Number of always-on worker processes. `0` means scale-to-zero.
    pub workers: Option<u32>,

    /// Max parallel task slots per worker.
    pub concurrency: Option<u32>,
}

impl WorkflowWorkerConfig {
    pub fn apply_to(&self, target: &mut EffectiveWorkflowsConfig) {
        if let Some(workers) = self.workers {
            target.workers = workers;
        }
        if let Some(concurrency) = self.concurrency {
            target.concurrency = concurrency;
        }
    }
}

/// Workflow worker configuration with a base config and named worker-group
/// overrides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowsConfig {
    pub base: WorkflowWorkerConfig,

    #[serde(default)]
    pub groups: HashMap<String, WorkflowWorkerConfig>,

    /// Minimum age of terminal runs before best-effort cleanup. None keeps
    /// workflow history indefinitely.
    #[serde(default = "default_workflow_retention_ms")]
    pub retention_ms: Option<i64>,
}

fn default_workflow_retention_ms() -> Option<i64> {
    Some(tako_workflows::DEFAULT_RETENTION_MS)
}

impl Default for WorkflowsConfig {
    fn default() -> Self {
        Self {
            base: WorkflowWorkerConfig::default(),
            groups: HashMap::new(),
            retention_ms: default_workflow_retention_ms(),
        }
    }
}
