//! The private create request is shared by all clients. The Linux daemon
//! validates it independently before resolving images or touching the host.
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub entrypoint: Option<Vec<String>>,
    pub command: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub name: String,
    pub aliases: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
}

impl Network {
    pub fn named(name: String) -> Self {
        Self {
            name,
            aliases: vec![],
            internal: false,
            ipv6: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublishedPort {
    pub host: Option<u16>,
    pub target: u16,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum Mount {
    Bind {
        source: String,
        target: String,
        read_only: bool,
    },
    Volume {
        source: String,
        target: String,
        read_only: bool,
        nocopy: bool,
    },
    Tmpfs {
        noexec: bool,
        uid: Option<u32>,
        gid: Option<u32>,
        target: String,
        read_only: bool,
        size: Option<String>,
        mode: Option<u32>,
    },
}

impl Mount {
    pub fn bind(source: &str, target: &str, read_only: bool) -> Result<Self, String> {
        if !Path::new(source).is_absolute() || source.chars().any(|c| c == ',' || c.is_control()) {
            return Err("Container mount source must be an absolute path without commas or control characters".into());
        }
        Ok(Self::Bind {
            source: source.into(),
            target: target.into(),
            read_only,
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub cpus: Option<String>,
    pub memory: Option<String>,
    pub swap: Option<String>,
    pub pids: Option<String>,
    pub nofile: Option<u64>,
    pub cpuset: Option<String>,
    pub cpu_period: Option<String>,
    pub cpu_quota: Option<String>,
    pub cpu_shares: Option<String>,
    pub memory_reservation: Option<String>,
    pub shm_size: Option<String>,
    pub oom_score_adj: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Health {
    pub disabled: bool,
    pub command: Option<Vec<String>>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<String>,
    pub start_period: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub target: String,
    pub value: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// An installer creates a private layer. Other roles use the completed layer.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum Installation {
    Install { cache: String },
    Prepared { key: String },
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub image: String,
    pub name: Option<String>,
    pub program: Program,
    pub labels: Vec<(String, String)>,
    /// Isolate the task in an empty network namespace with no bridge or resolver.
    pub network_disabled: bool,
    pub networks: Vec<Network>,
    pub dns: Vec<String>,
    pub dns_options: Vec<String>,
    pub dns_search: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub hostname: Option<String>,
    pub ports: Vec<PublishedPort>,
    /// Only system replicas may request a listener on the WireGuard network.
    pub peer_address: Option<std::net::Ipv6Addr>,
    pub mounts: Vec<Mount>,
    pub user: Option<String>,
    pub limits: Limits,
    pub umask: Option<u32>,
    pub workdir: Option<String>,
    pub read_only: bool,
    pub cap_drop: Vec<String>,
    pub restart: Option<String>,
    pub stop_signal: Option<String>,
    pub stop_timeout: Option<u64>,
    pub health: Health,
    pub disable_logs: bool,
    pub log_bytes: Option<u64>,
    pub env: Vec<(String, String)>,
    pub secrets: Vec<Secret>,
    pub job: bool,
    pub installation: Option<Installation>,
}

// Never expose application credentials or command arguments to diagnostics.
impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Service {
    pub fn new(image: &str, name: Option<&str>) -> Self {
        Self {
            image: image.into(),
            name: name.map(str::to_owned),
            labels: vec![("sh.tako.managed".into(), "true".into())],
            log_bytes: Some(10 * 1024 * 1024),
            ..Self::default()
        }
    }
}
