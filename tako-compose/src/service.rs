//! One OCI service specification for each container in a deployment.
//! Compose resolves its model into these fields. A single-image deployment
//! supplies the same fields from the image settings and the launch role.

use std::collections::HashMap;
use std::path::Path;

use tako_core::container::{ContainerOptions, INSTALL_CACHE_MOUNT};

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

use roka_oci::service::{Limits, Mount, Network, Program, PublishedPort, Service};

fn override_command(command: &[String]) -> Result<Program, String> {
    let (entrypoint, args) = command
        .split_first()
        .ok_or("Container role command cannot be empty")?;
    if entrypoint.is_empty() || command.iter().any(|word| word.contains('\0')) {
        return Err("Invalid container role command".into());
    }
    Ok(Program {
        entrypoint: Some(vec![entrypoint.clone()]),
        command: args.to_vec(),
    })
}
pub fn single_service(
    image: &str,
    role: ServiceRole<'_>,
    options: &ContainerOptions,
    env: &HashMap<String, String>,
    socket_dir: Option<&Path>,
    network: Option<&NativeNetwork>,
    umask: u32,
) -> Result<Service, String> {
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
        ServiceRole::Hook { name, command } => {
            (Some(name), "hook", override_command(command)?, None)
        }
        ServiceRole::Install { name, command, .. } => {
            (Some(name), "install", override_command(command)?, None)
        }
        // The supervisor assigns a fresh name to each worker at spawn.
        ServiceRole::Worker { command } => (None, "worker", override_command(command)?, None),
    };
    let mut service = Service::new(image, name);
    if kind == "hook" || installer.is_some() {
        service.job = true;
        service.log_bytes = None;
    }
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
        nofile: Some(4096),
        ..Default::default()
    };
    service.labels.extend([
        ("sh.tako.managed".into(), "true".into()),
        ("sh.tako.kind".into(), kind.into()),
    ]);
    if let Some(cache) = installer {
        service.health.disabled = true;
        service.installation = Some(roka_oci::service::Installation::Install {
            cache: cache.to_owned(),
            target: INSTALL_CACHE_MOUNT.into(),
        });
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
        if mount.starts_with(&options.data_dir) || Path::new(&options.data_dir).starts_with(mount) {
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
        service.networks.push(network.attachment());
        service.dns.push(network.gateway().to_string());
    }
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_share_the_deployment_network_without_sharing_ports_or_commands() {
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let options = ContainerOptions {
            sdk: false,
            entrypoint: Some("/http".into()),
            ..Default::default()
        };
        let launch = |role, directory: &str| {
            single_service(
                "image",
                role,
                &options,
                &HashMap::from([(TAKO_APP_DATA_DIR_ENV.into(), directory.to_owned())]),
                None,
                Some(&network),
                0o007,
            )
            .unwrap()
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
        let private = network.app_network(dir);
        assert!(!private.contains("shop"));
        assert_ne!(
            http("/opt/tako/apps/shop/staging/data/app").networks[0].name,
            private
        );
        assert_eq!(http(dir).networks[0].name, private);
        assert_eq!(hook.name.as_deref(), Some("before"));
        assert!(worker.name.is_none());
        assert_eq!(worker.log_bytes, Some(10485760));
        assert!(hook.log_bytes.is_none());
        assert!(hook.job && !worker.job);
        for (service, kind) in [(worker, "worker"), (hook, "hook")] {
            assert!(
                service
                    .labels
                    .contains(&("sh.tako.kind".into(), kind.into()))
            );
            assert_eq!(service.networks[0].name, private);
            assert_eq!(service.networks[1].name, network.name());
            assert_eq!(service.dns, ["10.70.119.1"]);
            assert!(service.ports.is_empty());
            assert_eq!(service.program.entrypoint.unwrap(), ["task"]);
            assert_eq!(service.program.command, ["--option", "a b", ""]);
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
            single_service(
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
