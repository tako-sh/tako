//! One OCI service specification for each container in a deployment.
//! Compose resolves its model into these fields. A single-image deployment
//! supplies the same fields from the image settings and the launch role.

use std::collections::HashMap;
use std::path::Path;

use tako_core::container::ContainerOptions;

use crate::{
    NativeNetwork, SDK_SOCKET_MOUNT, SHARED_DATA_MOUNT, TAKO_APP_DATA_DIR_ENV,
    TAKO_SHARED_DATA_DIR_ENV,
};

/// A single-image deployment has one HTTP service. Hooks and workers run
/// the same service with a different program and no published HTTP port.
pub enum ServiceRole<'a> {
    Http {
        name: &'a str,
        host_port: u16,
        container_port: u16,
    },
    Hook {
        name: &'a str,
        command: &'a [String],
    },
    Worker {
        command: &'a [String],
    },
    Install {
        name: &'a str,
        command: &'a [String],
        cache: &'a str,
    },
}

pub(crate) enum Lifecycle {
    Create,
    Hook,
}

#[derive(Default)]
pub(crate) struct Program {
    pub entrypoint: Option<Vec<String>>,
    pub command: Vec<String>,
}

impl Program {
    fn override_command(command: &[String]) -> Result<Self, String> {
        let (entrypoint, args) = command
            .split_first()
            .ok_or("Container role command cannot be empty")?;
        if entrypoint.is_empty() || command.iter().any(|word| word.contains('\0')) {
            return Err("Invalid container role command".into());
        }
        Ok(Self {
            entrypoint: Some(vec![entrypoint.clone()]),
            command: args.to_vec(),
        })
    }
}

pub(crate) struct Network {
    pub name: String,
    pub aliases: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
}

impl Network {
    pub(crate) fn named(name: String) -> Self {
        Self {
            name,
            aliases: vec![],
            internal: false,
            ipv6: false,
        }
    }
}

pub(crate) struct PublishedPort {
    pub host: Option<u16>,
    pub target: u16,
}

pub(crate) enum Mount {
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
        target: String,
        read_only: bool,
        size: Option<String>,
        mode: Option<String>,
    },
}

fn ro(read_only: bool) -> &'static str {
    if read_only { ",ro" } else { "" }
}

/// Also used for a large bootstrap mounted at launch time.
pub(crate) fn bind_mount_arg(source: &str, target: &str, read_only: bool) -> String {
    format!(
        "--mount=type=bind,source={source},target={target}{}",
        ro(read_only)
    )
}

impl Mount {
    pub(crate) fn bind(source: &str, target: &str, read_only: bool) -> Result<Self, String> {
        if !Path::new(source).is_absolute() || source.chars().any(|c| c == ',' || c.is_control()) {
            return Err("Container mount source must be an absolute path without commas or control characters".into());
        }
        Ok(Self::Bind {
            source: source.into(),
            target: target.into(),
            read_only,
        })
    }

    fn arg(self) -> String {
        match self {
            Self::Bind {
                source,
                target,
                read_only,
            } => bind_mount_arg(&source, &target, read_only),
            Self::Volume {
                source,
                target,
                read_only,
                nocopy,
            } => {
                let copy = if nocopy { ",volume-nocopy" } else { "" };
                format!(
                    "--mount=type=volume,source={source},target={target}{}{copy}",
                    ro(read_only)
                )
            }
            Self::Tmpfs {
                target,
                read_only,
                size,
                mode,
            } => {
                let mut flag = format!("--mount=type=tmpfs,target={target}{}", ro(read_only));
                for (key, value) in [("size", size), ("mode", mode)] {
                    if let Some(value) = value {
                        flag.push_str(&format!(",tmpfs-{key}={value}"));
                    }
                }
                flag
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Limits {
    pub cpus: Option<String>,
    pub memory: Option<String>,
    pub swap: Option<String>,
    pub pids: Option<String>,
    pub nofile: Option<String>,
}

/// A single service instance. Secret values stay in the separate environment
/// transport. The command and mount definitions never pass through a shell.
pub struct Service {
    lifecycle: Lifecycle,
    image: String,
    name: Option<String>,
    pub(crate) program: Program,
    pub(crate) labels: Vec<(String, String)>,
    pub(crate) networks: Vec<Network>,
    pub(crate) dns: Vec<String>,
    pub(crate) ports: Vec<PublishedPort>,
    pub(crate) mounts: Vec<Mount>,
    pub(crate) user: Option<String>,
    pub(crate) limits: Limits,
    umask: Option<u32>,
    // Compose-only options (healthcheck, logging, stop policy and secret
    // references) are validated by the Compose translator.
    pub(crate) options: Vec<String>,
}

impl Service {
    pub(crate) fn new(lifecycle: Lifecycle, image: &str, name: Option<&str>) -> Self {
        Self {
            lifecycle,
            image: image.into(),
            name: name.map(str::to_owned),
            program: Program::default(),
            labels: vec![],
            networks: vec![],
            dns: vec![],
            ports: vec![],
            mounts: vec![],
            user: None,
            limits: Limits::default(),
            umask: None,
            options: vec![],
        }
    }

    pub fn single(
        image: &str,
        role: ServiceRole<'_>,
        options: &ContainerOptions,
        env: &HashMap<String, String>,
        socket_dir: Option<&Path>,
        network: Option<&NativeNetwork>,
        umask: u32,
    ) -> Result<Self, String> {
        options.validate()?;
        let installer = match &role {
            ServiceRole::Install { cache, .. } => Some(*cache),
            _ => None,
        };
        let (name, kind, program, port) = match role {
            ServiceRole::Http {
                name,
                host_port,
                container_port,
            } => (
                Some(name),
                "http",
                Program {
                    entrypoint: options.entrypoint.clone().map(|value| vec![value]),
                    command: options.command.clone(),
                },
                Some(PublishedPort {
                    host: Some(host_port),
                    target: container_port,
                }),
            ),
            ServiceRole::Hook { name, command } => (
                Some(name),
                "hook",
                Program::override_command(command)?,
                None,
            ),
            ServiceRole::Install { name, command, .. } => (
                Some(name),
                "install",
                Program::override_command(command)?,
                None,
            ),
            // The supervisor assigns a fresh name to each worker at spawn.
            ServiceRole::Worker { command } => {
                (None, "worker", Program::override_command(command)?, None)
            }
        };
        let lifecycle = if kind == "hook" || installer.is_some() {
            Lifecycle::Hook
        } else {
            Lifecycle::Create
        };
        let mut service = Self::new(lifecycle, image, name);
        service.program = program;
        service.ports.extend(port);
        service.umask = Some(umask);
        service.user = options
            .user
            .as_ref()
            .map(|user| format!("{}:{}", user.uid, user.gid));
        service.limits = Limits {
            cpus: Some("2".into()),
            memory: Some("2g".into()),
            swap: Some("2g".into()),
            pids: Some("512".into()),
            nofile: Some("4096:4096".into()),
        };
        service.labels.push(("sh.tako.kind".into(), kind.into()));
        // Installation has outbound access on its own network. Never pass
        // data mounts, SDK sockets or the private service network to it.
        if let Some(cache) = installer {
            service.options.push("--no-healthcheck".into());
            service
                .options
                .push(format!("--tako-install-cache={cache}"));
            return Ok(service);
        }
        let data = env.get(TAKO_APP_DATA_DIR_ENV);
        if let Some(path) = data {
            service
                .mounts
                .push(Mount::bind(path, &options.data_dir, false)?);
            service.labels.push(("sh.tako.data".into(), path.clone()));
        }
        let check_overlap = |reserved: &str| {
            let mount = Path::new(reserved);
            if mount.starts_with(&options.data_dir)
                || Path::new(&options.data_dir).starts_with(mount)
            {
                return Err(format!("container.data_dir must not overlap {reserved}"));
            }
            Ok(())
        };
        if let Some(path) = env.get(TAKO_SHARED_DATA_DIR_ENV) {
            check_overlap(SHARED_DATA_MOUNT)?;
            service
                .mounts
                .push(Mount::bind(path, SHARED_DATA_MOUNT, false)?);
        }
        if options.sdk {
            check_overlap(SDK_SOCKET_MOUNT)?;
            check_overlap(tako_core::bootstrap::CONTAINER_BOOTSTRAP_PATH)?;
            let path = socket_dir
                .ok_or("SDK image requires an app socket directory")?
                .to_str()
                .ok_or("Invalid SDK socket directory")?;
            service
                .mounts
                .push(Mount::bind(path, SDK_SOCKET_MOUNT, true)?);
        }
        if let Some(network) = network {
            let path = data.ok_or("Missing application data root for the service network")?;
            service
                .networks
                .push(Network::named(network.app_network(path)));
            service.networks.push(Network::named(network.name().into()));
            service.dns.push(network.gateway().to_string());
            service
                .labels
                .push(("sh.tako.network".into(), network.network_id().to_owned()));
        }
        Ok(service)
    }

    pub fn with_install(mut self, key: Option<&str>) -> Self {
        if let Some(key) = key {
            self.options.push(format!("--tako-prepared={key}"));
        }
        self
    }

    /// The common OCI request renderer for application containers.
    pub fn runtime_args(self) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        args.extend([
            "--label=sh.tako.managed=true".into(),
            "--pull=never".into(),
            "--image-volume=ignore".into(),
            "--http-proxy=false".into(),
            "--security-opt=no-new-privileges".into(),
        ]);
        if let Some(name) = self.name {
            args.push(format!("--name={name}"));
        }
        for (key, value) in self.labels {
            args.push(format!("--label={key}={value}"));
        }
        for network in self.networks {
            let mut flag = format!("--network={}", network.name);
            let mut options = network
                .aliases
                .into_iter()
                .map(|alias| format!("alias={alias}"))
                .collect::<Vec<_>>();
            if network.internal {
                options.push("internal=true".into());
            }
            if network.ipv6 {
                options.push("ipv6=true".into());
            }
            for (index, option) in options.into_iter().enumerate() {
                flag.push(if index == 0 { ':' } else { ',' });
                flag.push_str(&option);
            }
            args.push(flag);
        }
        args.extend(self.dns.into_iter().map(|dns| format!("--dns={dns}")));
        for port in self.ports {
            let host = port.host.map(|port| port.to_string()).unwrap_or_default();
            args.push(format!("--publish=127.0.0.1:{host}:{}/tcp", port.target));
        }
        let keep_groups = self
            .mounts
            .iter()
            .any(|mount| matches!(mount, Mount::Bind { .. }));
        args.extend(self.mounts.into_iter().map(Mount::arg));
        if keep_groups {
            args.push("--group-add=keep-groups".into());
        }
        if let Some(user) = self.user {
            args.push(format!("--user={user}"));
        }
        if let Some(umask) = self.umask {
            args.push(format!("--umask={umask:04o}"));
        }
        for (flag, value) in [
            ("cpus", self.limits.cpus),
            ("memory", self.limits.memory),
            ("memory-swap", self.limits.swap),
            ("pids-limit", self.limits.pids),
        ] {
            if let Some(value) = value {
                args.push(format!("--{flag}={value}"));
            }
        }
        if let Some(value) = self.limits.nofile {
            args.push(format!("--ulimit=nofile={value}"));
        }
        // A rootless service account cannot always read the host journal.
        // Keep a bounded log for the follower, including output emitted
        // between container start and attachment. Respect Compose overrides.
        if matches!(self.lifecycle, Lifecycle::Create)
            && !self
                .options
                .iter()
                .any(|arg| arg.starts_with("--log-driver="))
        {
            args.push("--log-driver=k8s-file".into());
            args.push("--log-opt=max-size=10485760".into());
        }
        args.extend(self.options);
        if let Some(entrypoint) = self.program.entrypoint {
            args.push(format!("--entrypoint={}", serde_json::json!(entrypoint)));
        }
        args.push("--".into());
        args.push(self.image);
        args.extend(self.program.command);
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_logging_overrides_are_not_duplicated() {
        for driver in ["none", "k8s-file"] {
            let mut service = Service::new(Lifecycle::Create, "image", Some("web"));
            let flag = format!("--log-driver={driver}");
            service.options.push(flag.clone());
            let args = service.runtime_args();
            let logging: Vec<_> = args.iter().filter(|a| a.starts_with("--log-")).collect();
            assert_eq!(logging, [&flag]);
        }
    }

    #[test]
    fn roles_share_the_deployment_network_without_sharing_ports_or_commands() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let options = ContainerOptions {
            sdk: false,
            entrypoint: Some("/http".into()),
            ..Default::default()
        };
        let launch = |role, directory: &str| {
            Service::single(
                "image",
                role,
                &options,
                &HashMap::from([(TAKO_APP_DATA_DIR_ENV.into(), directory.to_owned())]),
                None,
                Some(&network),
                0o007,
            )
            .unwrap()
            .runtime_args()
        };
        let dir = "/opt/tako/apps/shop/prod/data/app";
        let http = |dir| {
            launch(
                ServiceRole::Http {
                    name: "web",
                    host_port: 40000,
                    container_port: 3000,
                },
                dir,
            )
        };
        let command = [
            "task".to_string(),
            "--option".into(),
            "a b".into(),
            "".into(),
        ];
        let hook = launch(
            ServiceRole::Hook {
                name: "before",
                command: &command,
            },
            dir,
        );
        let worker = launch(ServiceRole::Worker { command: &command }, dir);
        let private = format!("--network={}", network.app_network(dir));
        assert!(!private.contains("shop"));
        assert!(!http("/opt/tako/apps/shop/staging/data/app").contains(&private));
        assert!(http(dir).contains(&private));
        assert!(hook.contains(&"--name=before".into()));
        assert!(!worker.iter().any(|arg| arg.starts_with("--name=")));
        assert!(worker.contains(&"--label=sh.tako.kind=worker".into()));
        assert!(!worker.contains(&"--rm".into()));
        assert!(worker.contains(&"--log-driver=k8s-file".into()));
        assert!(worker.contains(&"--log-opt=max-size=10485760".into()));
        assert!(!hook.iter().any(|arg| arg.starts_with("--log-")));
        assert!(hook.contains(&"--label=sh.tako.kind=hook".into()));
        for args in [worker, hook] {
            assert!(args.contains(&private));
            assert!(args.contains(&format!("--network={}", network.name())));
            assert!(args.contains(&"--dns=10.70.119.1".into()));
            assert!(!args.iter().any(|arg| arg.starts_with("--publish=")));
            assert_eq!(
                &args[args.len() - 6..],
                [
                    r#"--entrypoint=["task"]"#,
                    "--",
                    "image",
                    "--option",
                    "a b",
                    ""
                ]
            );
        }
    }

    #[test]
    fn single_service_rejects_mount_injection_and_runtime_collisions() {
        let command = ["job".to_owned()];
        let render = |source: &str, target: &str| {
            let options = ContainerOptions {
                data_dir: target.into(),
                ..Default::default()
            };
            let env = HashMap::from([
                (TAKO_APP_DATA_DIR_ENV.into(), source.into()),
                (TAKO_SHARED_DATA_DIR_ENV.into(), "/shared".into()),
            ]);
            Service::single(
                "image",
                ServiceRole::Worker { command: &command },
                &options,
                &env,
                Some(Path::new("/socket")),
                None,
                0o007,
            )
        };
        for source in ["relative", "/data,rw", "/data\nsecond"] {
            assert!(render(source, crate::SDK_DATA_MOUNT).is_err());
        }
        for target in [
            "/run",
            "/run/tako/db.sock",
            "/run/tako-bootstrap.json",
            "/tako/shared-data",
        ] {
            assert!(render("/data", target).is_err());
        }
    }
}
