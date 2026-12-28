use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use super::internal_app_host;

/// Configuration for one project deployment
#[derive(Clone)]
pub struct ProjectConfig {
    /// Project name
    pub name: String,
    /// Deployment environment
    pub environment: String,
    /// Current version
    pub version: String,
    /// Opaque network record version digest, never derived from secret values.
    pub secrets_digest: Option<String>,
    /// Random identity committed with each standalone deployment, including
    /// same-version redeploys with different credentials.
    pub http_generation: String,
    /// The installation committed with this deployment. An in-flight
    /// redeploy of the same version can have a different prepared layer.
    pub install_key: Option<String>,
    /// Standby attachments can observe an existing replica but cannot replace it.
    pub observe_http: bool,
    /// Derived path to the active app directory
    pub path: PathBuf,
    /// Test fixture for the recovery and health state machines.
    #[cfg(test)]
    pub command: Vec<String>,
    /// How instances for this release are launched.
    pub launch: ProjectLaunch,
    pub container_options: tako_core::container::ContainerOptions,
    pub compose: Option<tako_core::compose::ComposeConfig>,
    /// Persistent CLI replica overrides, separate from release defaults.
    pub compose_replicas: BTreeMap<String, u32>,
    /// Explicit operator stop, distinct from on-demand scaling.
    pub stopped: bool,
    /// Individually stopped Compose services; replica overrides remain intact.
    pub compose_stopped: BTreeSet<String>,
    /// The Compose group's SDK token, loaded from encrypted server state.
    pub compose_token: Option<String>,
    /// Host directory of the deployment-scoped SDK sockets.
    pub sdk_socket_dir: Option<PathBuf>,
    /// Non-secret environment variables (read from app.json in release dir)
    pub env_vars: HashMap<String, String>,
    /// Secret environment variables (loaded from encrypted server state)
    pub secrets: HashMap<String, String>,
    /// Storage bindings loaded from encrypted server state.
    pub storages: HashMap<String, tako_core::StorageBinding>,
    /// App and server-owned database bindings, with their tokens.
    pub databases: HashMap<String, crate::state_store::AppDatabase>,
    /// Client source-IP mode for requests routed to this app.
    pub source_ip: tako_core::SourceIpMode,
    /// Public image optimizer configuration from app.json.
    pub images: tako_images::ImagesConfig,
    /// Minimum instances (0 = on-demand)
    pub min_instances: u32,
    /// Maximum instances
    pub max_instances: u32,
    /// Health check path
    pub health_check_path: String,
    /// Health check host header
    pub health_check_host: String,
    /// Startup timeout
    pub startup_timeout: Duration,
    /// Idle timeout (for on-demand scaling)
    pub idle_timeout: Duration,
}

impl std::fmt::Debug for ProjectConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectConfig")
            .field("name", &self.name)
            .field("environment", &self.environment)
            .field("version", &self.version)
            .field("launch", &self.launch)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectLaunch {
    #[cfg(test)]
    TestProcess,
    Compose,
    Container {
        image: String,
        port: u16,
    },
}

impl ProjectConfig {
    pub fn deployment_id(&self) -> String {
        if self.environment.is_empty() {
            return self.name.clone();
        }
        tako_core::project_deployment_id(&self.name, &self.environment)
    }

    fn internal_host(&self) -> String {
        internal_app_host(&self.name)
    }

    pub(crate) fn apply_internal_defaults(&mut self) {
        if self.health_check_host.is_empty() {
            self.health_check_host = self.internal_host();
        }
    }
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            environment: String::new(),
            version: String::new(),
            secrets_digest: None,
            http_generation: String::new(),
            install_key: None,
            observe_http: false,
            path: PathBuf::new(),
            #[cfg(test)]
            command: vec![],
            #[cfg(test)]
            launch: ProjectLaunch::TestProcess,
            #[cfg(not(test))]
            launch: ProjectLaunch::Container {
                image: String::new(),
                port: 3000,
            },
            container_options: Default::default(),
            compose: None,
            compose_replicas: BTreeMap::new(),
            stopped: false,
            compose_stopped: BTreeSet::new(),
            compose_token: None,
            sdk_socket_dir: None,
            env_vars: HashMap::new(),
            secrets: HashMap::new(),
            storages: HashMap::new(),
            databases: HashMap::new(),
            source_ip: tako_core::SourceIpMode::Auto,
            images: tako_images::ImagesConfig::default(),
            min_instances: 1,
            max_instances: 4,
            health_check_path: "/status".to_string(),
            health_check_host: String::new(),
            startup_timeout: Duration::from_secs(30),
            idle_timeout: crate::defaults::DEFAULT_IDLE_TIMEOUT,
        }
    }
}

pub(crate) fn validate_requested_instances(
    requested_instances: u32,
    max_instances: u32,
) -> Result<(), String> {
    let limit = effective_instance_limit(max_instances);
    if requested_instances > limit {
        return Err(format!(
            "Requested {requested_instances} instances, but this server allows at most {limit}. Use fewer instances or spread traffic across more servers."
        ));
    }
    Ok(())
}

pub(crate) fn default_max_instances_for_host() -> u32 {
    host_instance_limit_for_parallelism(host_parallelism())
}

pub(crate) fn effective_instance_limit(max_instances: u32) -> u32 {
    max_instances.min(default_max_instances_for_host())
}

pub(crate) fn clamp_instances_to_limit(config: &mut ProjectConfig) -> Option<(u32, u32)> {
    let limit = effective_instance_limit(config.max_instances);
    if config.min_instances <= limit {
        return None;
    }

    let requested = config.min_instances;
    config.min_instances = limit;
    Some((requested, limit))
}

fn host_parallelism() -> u32 {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .try_into()
        .unwrap_or(u32::MAX)
}

pub(crate) fn host_instance_limit_for_parallelism(parallelism: u32) -> u32 {
    parallelism.saturating_mul(2).max(1)
}
