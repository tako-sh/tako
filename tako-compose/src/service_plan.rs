//! Translate a normalized Compose generation into the shared OCI service request.
use crate::production::{array, identifier, keys, scalar, target, text};
use crate::{ComposeRuntime, NativeNetwork, Service};
use roka_oci::service::{Limits, Mount, Network, Program, PublishedPort, Secret};
use serde_json::Value;
pub(crate) const PROJECT: &str = "sh.tako.compose.project";
pub(crate) const GENERATION: &str = "sh.tako.compose.generation";
fn scoped(project: &str, name: &str) -> String {
    format!("{project}_{name}")
}

// Volumes and networks are created by the runtime when the service starts.
// Validate every resource before the rollout can replace a live generation.
pub(crate) fn validate_resources(model: &Value) -> Result<(), String> {
    for kind in ["networks", "volumes"] {
        for (name, spec) in model[kind].as_object().into_iter().flatten() {
            if kind == "networks" && NativeNetwork::is_resource(name) {
                continue;
            }
            identifier(name)?;
            for (label, value) in spec["labels"].as_object().into_iter().flatten() {
                check_label(label)?;
                text(value)?;
            }
            if kind == "networks" && (spec["enable_ipv4"] == false || spec["attachable"] == true) {
                return Err("Compose requires IPv4 project networks without attachable".into());
            }
        }
    }
    Ok(())
}

fn check_label(key: &str) -> Result<(), String> {
    if key.starts_with("sh.tako.")
        || key.starts_with("sh.roka.")
        || key.starts_with("io.containers.")
        || key.starts_with("io.podman.")
        || key.starts_with("com.docker.compose.")
        || key.starts_with("org.systemd.")
    {
        return Err("Reserved Compose label".into());
    }
    Ok(())
}

pub(crate) fn create_request(
    runtime: &ComposeRuntime,
    model: &Value,
    generation: &str,
) -> Result<Service, String> {
    let project = &runtime.project;
    let name = format!("{project}-{generation}");
    let s = &model["services"][generation];
    let image = text(&s["image"])?;
    if image.len() != 64 || !image.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("The runtime requires a pinned image ID".into());
    }
    let mut service = Service::new(image, Some(&name));
    service.labels.extend([
        ("sh.tako.managed".into(), "true".into()),
        ("sh.tako.kind".into(), "compose".into()),
        (PROJECT.into(), project.clone()),
        (GENERATION.into(), generation.into()),
    ]);
    for (key, v) in s["labels"].as_object().into_iter().flatten() {
        if !key.starts_with("sh.tako.compose.") {
            check_label(key)?;
        }
        service.labels.push((key.clone(), text(v)?.into()));
    }
    for (key, definition) in s["networks"]
        .as_object()
        .ok_or("Compose service requires a project network")?
    {
        let spec = &model["networks"][key];
        if NativeNetwork::is_resource(key) {
            let network = runtime
                .native_network
                .as_ref()
                .ok_or("Unknown managed network")?;
            if spec["name"] != network.name() || spec["external"] != true {
                return Err("Invalid managed network".into());
            }
            service.networks.push(network.attachment());
            continue;
        }
        let mut network = Network::named(scoped(project, key));
        network.internal = spec["internal"] == true;
        network.ipv6 = spec["enable_ipv6"] == true;
        for alias in array(&definition["aliases"])? {
            let alias = text(alias)?;
            identifier(alias)?;
            network.aliases.push(alias.into());
        }
        service.networks.push(network);
    }
    for port in array(&s["ports"])? {
        let target = port["target"]
            .as_u64()
            .filter(|v| (1..=65535).contains(v))
            .ok_or("Expected a TCP port")?;
        service.ports.push(PublishedPort {
            host: None,
            target: target as u16,
        });
    }
    for volume in array(&s["volumes"])? {
        let path = text(&volume["target"])?;
        target(path)?;
        let read_only = volume["read_only"] == true;
        let mount = match text(&volume["type"])? {
            "bind" => {
                // User binds are rejected during production normalization.
                if !matches!(
                    path,
                    crate::SDK_DATA_MOUNT | crate::SDK_SOCKET_MOUNT | crate::SHARED_DATA_MOUNT
                ) {
                    return Err("Invalid managed Compose mount".into());
                }
                Mount::bind(text(&volume["source"])?, path, read_only)?
            }
            "volume" => {
                if !volume["volume"].is_null() {
                    keys(&volume["volume"], &["nocopy"])?;
                }
                let key = text(&volume["source"])?;
                identifier(key)?;
                service.volume_project = Some(project.clone());
                Mount::Volume {
                    source: scoped(project, key),
                    target: path.into(),
                    read_only,
                    nocopy: volume["volume"]["nocopy"] == true,
                }
            }
            "tmpfs" => {
                let tmpfs = &volume["tmpfs"];
                if !tmpfs.is_null() {
                    keys(tmpfs, &["size", "mode"])?;
                }
                let size = tmpfs.get("size").map(scalar).transpose()?;
                if size
                    .as_ref()
                    .is_some_and(|v| !v.bytes().all(|b| b.is_ascii_alphanumeric()))
                {
                    return Err("Invalid Compose tmpfs option".into());
                }
                Mount::Tmpfs {
                    noexec: false,
                    uid: None,
                    gid: None,
                    target: path.into(),
                    read_only,
                    size,
                    mode: tmpfs
                        .get("mode")
                        .map(|v| mount_mode(v, 0o1777))
                        .transpose()?,
                }
            }
            _ => return Err("Unsupported Compose mount".into()),
        };
        service.mounts.push(mount);
    }
    service.user = s.get("user").map(scalar).transpose()?;
    let limit = |key: &str, resource: &str| {
        s.pointer(&format!("/deploy/resources/limits/{resource}"))
            .or_else(|| s.get(key))
            .map(scalar)
            .transpose()
    };
    service.limits = Limits {
        cpus: limit("cpus", "cpus")?,
        memory: limit("mem_limit", "memory")?,
        swap: s.get("memswap_limit").map(scalar).transpose()?,
        pids: limit("pids_limit", "pids")?,
        ..Default::default()
    };
    service.dns = if let Some(dns) = s["dns"].as_str() {
        vec![dns.to_owned()]
    } else {
        words(&s["dns"])?
    };
    options(s, &mut service)?;
    let sdk = s["environment"][crate::TAKO_COMPOSE_SERVICE_ENV]
        .as_str()
        .and_then(|service| runtime.config.services.get(service))
        .is_some_and(|settings| settings.sdk);
    for (key, value) in s["environment"].as_object().into_iter().flatten() {
        crate::service_env::insert(&mut service, key, text(value)?, sdk)?;
    }
    for kind in ["secrets", "configs"] {
        for mount in array(&s[kind])? {
            let source = &model[kind][text(&mount["source"])?];
            let content = if let Some(key) = source["environment"].as_str() {
                runtime
                    .env
                    .get(key)
                    .ok_or("Missing Compose resource environment")?
                    .as_str()
            } else {
                text(&source["content"])?
            };
            let path = text(&mount["target"])?;
            target(path)?;
            let owner = |key: &str| -> Result<u32, String> {
                mount
                    .get(key)
                    .map(scalar)
                    .transpose()?
                    .as_deref()
                    .unwrap_or("0")
                    .parse()
                    .map_err(|_| "Invalid secret mount permissions".into())
            };
            service.secrets.push(Secret {
                target: path.into(),
                value: content.into(),
                uid: owner("uid")?,
                gid: owner("gid")?,
                mode: mount
                    .get("mode")
                    .map(|m| mount_mode(m, 0o777))
                    .transpose()?
                    .unwrap_or(0o444),
            });
        }
    }
    service.program = Program {
        entrypoint: s
            .get("entrypoint")
            .filter(|v| !v.is_null())
            .map(words)
            .transpose()?,
        command: words(&s["command"])?,
    };
    service.job = s["labels"][crate::plan::JOB_LABEL] == "true";
    Ok(service)
}

// YAML has already decoded numeric modes. Quoted modes are still octal text.
fn mount_mode(value: &Value, max: u64) -> Result<u32, String> {
    let mode = match value {
        Value::String(s) => u64::from_str_radix(s, 8).ok(),
        _ => value.as_u64(),
    };
    let mode = mode
        .filter(|mode| *mode <= max)
        .ok_or("Invalid mount permissions")?;
    Ok(mode as u32)
}

fn words(value: &Value) -> Result<Vec<String>, String> {
    array(value)?
        .iter()
        .map(|value| text(value).map(str::to_owned))
        .collect()
}

// Compose accepts human-readable limits. The runtime wire value is bytes.
fn log_bytes(value: &str) -> Result<u64, String> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let scale = match value[digits..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "ki" | "kib" => 1 << 10,
        "m" | "mb" | "mi" | "mib" => 1 << 20,
        "g" | "gb" | "gi" | "gib" => 1 << 30,
        _ => return Err("Invalid Compose logging max-size unit".into()),
    };
    value[..digits]
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .filter(|v| *v > 0)
        .ok_or_else(|| "Invalid Compose logging max-size".into())
}

// Only Compose short syntax is textual. The daemon never interprets it.
fn tmpfs(value: &str) -> Result<Mount, String> {
    let (path, options) = value.split_once(':').unwrap_or((value, ""));
    target(path)?;
    let (mut read_only, mut noexec, mut uid, mut gid, mut size, mut mode) =
        (false, false, None, None, None, None);
    let mut seen = std::collections::HashSet::new();
    if !options.is_empty() {
        for option in options.split(',') {
            let (key, value) = option.split_once('=').unwrap_or((option, ""));
            if !seen.insert(key) {
                return Err("Duplicate tmpfs option".into());
            }
            match (key, value) {
                ("ro", "") => read_only = true,
                ("rw" | "nosuid" | "nodev", "") => (),
                ("noexec", "") => noexec = true,
                ("mode", _) => mode = Some(mount_mode(&Value::String(value.into()), 0o1777)?),
                ("size", _) => size = Some(value.to_owned()),
                ("uid", _) => uid = Some(value.parse().map_err(|_| "Invalid tmpfs uid")?),
                ("gid", _) => gid = Some(value.parse().map_err(|_| "Invalid tmpfs gid")?),
                _ => return Err("Unsupported tmpfs option".into()),
            }
        }
    }
    Ok(Mount::Tmpfs {
        target: path.into(),
        read_only,
        noexec,
        uid,
        gid,
        size,
        mode,
    })
}

fn options(s: &Value, service: &mut Service) -> Result<(), String> {
    for key in [
        "annotations",
        "cpu_count",
        "cpu_percent",
        "attach",
        "domainname",
        "oom_kill_disable",
        "ulimits",
    ] {
        if s.get(key).is_some() {
            return Err(format!(
                "Compose {key} is unsupported by the production runtime"
            ));
        }
    }
    let setting = |key: &str| s.get(key).map(scalar).transpose();
    service.hostname = setting("hostname")?;
    service.workdir = setting("working_dir")?;
    service.restart = setting("restart")?;
    service.stop_signal = setting("stop_signal")?;
    let limits = &mut service.limits;
    limits.cpuset = setting("cpuset")?;
    limits.cpu_period = setting("cpu_period")?;
    limits.cpu_quota = setting("cpu_quota")?;
    limits.cpu_shares = setting("cpu_shares")?;
    limits.memory_reservation = setting("mem_reservation")?;
    if let Some(value) = s.pointer("/deploy/resources/reservations/memory") {
        let value = scalar(value)?;
        if limits
            .memory_reservation
            .as_ref()
            .is_some_and(|other| *other != value)
        {
            return Err("Conflicting memory reservations".into());
        }
        limits.memory_reservation = Some(value);
    }
    limits.shm_size = setting("shm_size")?;
    limits.oom_score_adj = setting("oom_score_adj")?;
    if let Some(resources) = s.pointer("/deploy/resources") {
        keys(resources, &["limits", "reservations"])?;
        if let Some(reservations) = resources.get("reservations") {
            keys(reservations, &["memory"])?;
        }
    }
    for key in ["init", "tty", "stdin_open"] {
        if let Some(v) = s.get(key)
            && v.as_bool().ok_or("Expected a boolean Compose option")?
        {
            return Err(format!(
                "Compose {key} is unsupported for detached applications"
            ));
        }
    }
    if s.get("mem_swappiness").is_some() {
        return Err("Compose mem_swappiness requires cgroup v1".into());
    }
    if let Some(v) = s.get("read_only")
        && v.as_bool().ok_or("Expected a boolean Compose option")?
    {
        service.read_only = true;
    }
    let list = |key: &str| match s[key].as_str() {
        Some(v) => Ok(vec![v.to_owned()]),
        None => words(&s[key]),
    };
    service.dns_options = list("dns_opt")?;
    service.dns_search = list("dns_search")?;
    service.cap_drop = list("cap_drop")?;
    for value in list("tmpfs")? {
        service.mounts.push(tmpfs(&value)?);
    }
    if let Some(map) = s["extra_hosts"].as_object() {
        for (host, ip) in map {
            service.extra_hosts.push(format!("{host}:{}", text(ip)?));
        }
    } else {
        for value in array(&s["extra_hosts"])? {
            service.extra_hosts.push(text(value)?.replacen('=', ":", 1));
        }
    }
    if let Some(value) = s.get("stop_grace_period") {
        let duration = crate::plan::parse_duration(value, "stop_grace_period")?;
        // The runtime accepts whole seconds and uses Go's signed nanosecond duration.
        let seconds = duration.as_nanos().div_ceil(1_000_000_000);
        if seconds > i64::MAX as u128 / 1_000_000_000 {
            return Err("Compose stop_grace_period exceeds the runtime duration range".into());
        }
        service.stop_timeout = Some(seconds as u64);
    }
    if let Some(health) = s.get("healthcheck") {
        keys(
            health,
            &[
                "test",
                "disable",
                "interval",
                "timeout",
                "retries",
                "start_period",
            ],
        )?;
        let test = &health["test"];
        if health["disable"] == true || test[0] == "NONE" {
            service.health.disabled = true;
        } else {
            let shell = |cmd: &str| vec!["/bin/sh".into(), "-c".into(), cmd.into()];
            service.health.command = if let Some(cmd) = test.as_str() {
                Some(shell(cmd))
            } else if !test.is_null() {
                Some(match array(test)?.split_first() {
                    Some((kind, values)) if kind == "CMD" && !values.is_empty() => values
                        .iter()
                        .map(|v| text(v).map(str::to_owned))
                        .collect::<Result<_, _>>()?,
                    Some((kind, [cmd])) if kind == "CMD-SHELL" => shell(text(cmd)?),
                    _ => return Err("Invalid Compose health check".into()),
                })
            } else {
                None
            };
            let setting = |key: &str| health.get(key).map(scalar).transpose();
            service.health.interval = setting("interval")?;
            service.health.timeout = setting("timeout")?;
            service.health.retries = setting("retries")?;
            service.health.start_period = setting("start_period")?;
        }
    }
    if let Some(log) = s.get("logging") {
        keys(log, &["driver", "options"])?;
        service.disable_logs = match log["driver"].as_str().unwrap_or("json-file") {
            "json-file" | "local" => false,
            "none" => true,
            _ => return Err("Unsupported production logging driver".into()),
        };
        service.log_bytes = None;
        if let Some(options) = log.get("options") {
            keys(options, &["max-size"])?;
            if let Some(size) = options.get("max-size") {
                service.log_bytes = Some(log_bytes(&scalar(size)?)?);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plan::Plan, production::normalize};
    use serde_json::json;
    use std::collections::HashMap;
    use tako_core::bootstrap::TAKO_BOOTSTRAP_DATA_ENV;

    #[test]
    fn logging_limits_and_unsupported_detached_options_are_validated() {
        for (size, expected) in [("512", 512), ("64kb", 65536), ("10MiB", 10485760)] {
            let mut service = Service::default();
            options(
                &json!({"logging":{"driver":"local","options":{"max-size":size}}}),
                &mut service,
            )
            .unwrap();
            assert_eq!(service.log_bytes, Some(expected));
        }
        for bad in ["0", "4h", "-1", "18446744073709551615g"] {
            assert!(log_bytes(bad).is_err());
        }
        for key in ["tty", "init", "stdin_open", "mem_swappiness"] {
            assert!(options(&json!({(key):true}), &mut Service::default()).is_err());
        }
    }

    #[test]
    fn tmpfs_permissions_survive_yaml_and_runtime_translation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("compose.yaml"),
            r#"
services:
  web:
    image: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    x-tako: {http: true}
    volumes:
      - {type: tmpfs, target: /private, tmpfs: {size: 1m, mode: 0o700}}
      - {type: tmpfs, target: /shared, tmpfs: {mode: '1777'}}
      - {type: tmpfs, target: /group, tmpfs: {mode: 0o710}}
"#,
        )
        .unwrap();
        let model = crate::config::load_source(dir.path(), "compose.yaml").unwrap();
        let config = crate::load_config(dir.path(), "compose.yaml").unwrap();
        let env = HashMap::from([(
            crate::TAKO_APP_DATA_DIR_ENV.into(),
            dir.path().join("data/app").display().to_string(),
        )]);
        let runtime = ComposeRuntime::new(dir.path().into(), config, env).unwrap();
        let plan = Plan::new(normalize(model, &runtime.env).unwrap(), &runtime).unwrap();
        let web = &plan.services[0];
        let instance = plan.container_model(web, 0, &runtime).unwrap();
        let request = create_request(&runtime, &instance, &web.generation(0)).unwrap();
        for (path, expected, bytes) in [
            ("/private", 0o700, Some("1m")),
            ("/shared", 0o1777, None),
            ("/group", 0o710, None),
        ] {
            assert!(request.mounts.iter().any(|m| matches!(m, Mount::Tmpfs {target,size,mode,..} if target == path && *mode==Some(expected) && size.as_deref()==bytes)));
        }
        assert!(matches!(
            tmpfs("/scratch:ro,noexec,uid=10,gid=20,mode=700").unwrap(),
            Mount::Tmpfs {
                read_only: true,
                noexec: true,
                uid: Some(10),
                gid: Some(20),
                mode: Some(0o700),
                ..
            }
        ));
        for invalid in ["/tmp:bind", "/tmp:mode=700,mode=777", "/tmp:uid=bad"] {
            assert!(tmpfs(invalid).is_err());
        }
    }

    #[test]
    fn completed_dependencies_are_jobs_and_change_identity_when_promoted() {
        let dir = tempfile::tempdir().unwrap();
        let model = json!({"services":{
            "migrate":{"image":"a".repeat(64)},
            "web":{"image":"b".repeat(64),"x-tako":{"http":true},
                   "depends_on":{"migrate":{"condition":"service_completed_successfully"}}}
        }});
        std::fs::write(dir.path().join("compose.yaml"), model.to_string()).unwrap();
        let config = crate::load_config(dir.path(), "compose.yaml").unwrap();
        let runtime = ComposeRuntime::new(
            dir.path().into(),
            config,
            HashMap::from([(
                crate::TAKO_APP_DATA_DIR_ENV.into(),
                dir.path().join("data/app").display().to_string(),
            )]),
        )
        .unwrap();
        let mut model = normalize(model, &runtime.env).unwrap();
        let plan = Plan::new(model.clone(), &runtime).unwrap();
        let job = &plan.services[0];
        let request = create_request(
            &runtime,
            &plan.container_model(job, 0, &runtime).unwrap(),
            &job.generation(0),
        )
        .unwrap();
        assert!(request.job);
        assert!(
            request
                .labels
                .contains(&("sh.tako.compose.job".into(), "true".into()))
        );
        model["services"]["web"]["depends_on"]["migrate"]["condition"] = json!("service_started");
        let next = Plan::new(model, &runtime).unwrap();
        assert_ne!(job.fingerprint, next.services[0].fingerprint);
        assert!(!next.services[0].completed);
    }

    #[test]
    fn stop_grace_period_is_independent_of_the_rollout_monitor() {
        for (duration, seconds) in [("0s", 0), ("3m", 180), ("5m250ms", 301), ("1h", 3600)] {
            let mut service = Service::default();
            options(&json!({"stop_grace_period": duration}), &mut service).unwrap();
            assert_eq!(service.stop_timeout, Some(seconds));
        }
        for value in [
            json!(""),
            json!("oops"),
            json!("-1s"),
            json!("99999999999h"),
            json!(2),
        ] {
            let error =
                options(&json!({"stop_grace_period":value}), &mut Service::default()).unwrap_err();
            assert!(error.contains("stop_grace_period"), "{error}");
            assert!(!error.contains("monitor"));
        }
    }

    #[test]
    fn generation_uses_pinned_id_scoped_resources_and_private_runtime_values() {
        let dir = tempfile::tempdir().unwrap();
        let model = json!({
            "services":{
                "web":{
                    "image":"a".repeat(64),
                    "x-tako":{"sdk":true,"envs":{"production":{"route":"app.test"}}},
                    "command":"sh -c 'echo $$TOKEN'",
                    "entrypoint":["/app/server"],
                    "user":"1000:1001",
                    "cpus":"2",
                    "mem_limit":"2g",
                    "memswap_limit":"2g",
                    "pids_limit":512,
                    "environment":["TOKEN=$TOKEN","MISSING=${MISSING:-hello}","MULTILINE"],
                    "networks":{"default":{"aliases":["public"]}},
                    "volumes":["state:/state:ro"],
                    "secrets":["token"],
                    "configs":[{"source":"settings","target":"/etc/settings"}],
                    "depends_on":["db"],
                    "healthcheck":{"test":["CMD","wget","http://localhost:8080"],"interval":"3s"},
                    "ports":["0.0.0.0:8080:8080"]
                },
                "db":{"image":"b".repeat(64)}
            },
            "volumes":{"state":null},
            "secrets":{"token":{"environment":"TOKEN"}},
            "configs":{"settings":{"content":"user=${TOKEN}"}}
        });
        std::fs::write(dir.path().join("compose.yaml"), model.to_string()).unwrap();
        let config = crate::load_config(dir.path(), "compose.yaml").unwrap();
        let env = HashMap::from([
            (
                crate::TAKO_APP_DATA_DIR_ENV.to_owned(),
                dir.path().join("data/app").display().to_string(),
            ),
            ("TOKEN".into(), "sensitive$DO_NOT_EXPAND".into()),
            ("MULTILINE".into(), "private\nsecond".into()),
        ]);
        let network = NativeNetwork::new("00112233445566778899aabbccddeeff").unwrap();
        let mut runtime = ComposeRuntime::new(dir.path().into(), config, env)
            .unwrap()
            .with_native_network(network.clone())
            .with_sdk(crate::SdkRuntime {
                app_name: "demo/production".into(),
                token: "secret-auth".into(),
                secrets: Default::default(),
                envelope: "private-envelope".into(),
                build: "build".into(),
                environment: "production".into(),
                socket_dir: dir.path().join("socket"),
                data_dir: dir.path().join("data"),
                health_host: "demo.tako".into(),
            });
        runtime.ingress_ports.insert("web".into(), 8080);
        crate::validation::validate_source(&model, dir.path(), Some(&runtime.env)).unwrap();
        let model = normalize(model, &runtime.env).unwrap();
        let plan = Plan::new(model, &runtime).unwrap();
        assert_eq!(plan.services[0].name, "db");
        let service = &plan.services[1];
        let generation = service.generation(2);
        let instance = plan.container_model(service, 2, &runtime).unwrap();
        let request = create_request(&runtime, &instance, &generation).unwrap();
        #[cfg(target_os = "linux")]
        {
            let spec = roka_oci::spec::Spec::try_from(request.clone()).unwrap();
            assert_eq!(spec.network.ports[0].target, 8080);
            assert_eq!(spec.network.ports[0].host, 0);
            assert_eq!(spec.secrets.len(), 2);
            assert_eq!(spec.env["MULTILINE"], "private\nsecond");
        }
        // The same settings on a single-image app must have the same
        // runtime policy, even though it runs attached to the server.
        let standalone = crate::single_service(
            &"a".repeat(64),
            crate::ServiceRole::Http {
                name: "web",
                host_port: 49200,
                container_port: 8080,
            },
            &tako_core::container::ContainerOptions {
                entrypoint: Some("/app/server".into()),
                command: vec!["sh".into(), "-c".into(), "echo $TOKEN".into()],
                user: Some(tako_core::container::ContainerUser {
                    uid: 1000,
                    gid: 1001,
                }),
                ..Default::default()
            },
            &runtime.env,
            Some(&dir.path().join("socket")),
            Some(&network),
            0o007,
        )
        .unwrap();
        for app in [&request, &standalone] {
            assert_eq!(app.log_bytes, Some(10485760));
            assert_eq!(app.user.as_deref(), Some("1000:1001"));
            assert_eq!(app.limits.memory.as_deref(), Some("2g"));
            assert_eq!(app.limits.swap.as_deref(), Some("2g"));
            assert_eq!(app.limits.cpus.as_deref(), Some("2"));
            assert_eq!(app.limits.pids.as_deref(), Some("512"));
            assert_eq!(app.program.entrypoint.as_ref().unwrap(), &["/app/server"]);
            assert!(
                app.networks.iter().any(|attachment|
                    attachment.native_id.as_deref() == Some(network.network_id())
                )
            );
            assert!(
                app.mounts.contains(
                    &Mount::bind(
                        dir.path().join("socket").to_str().unwrap(),
                        "/run/tako",
                        true
                    )
                    .unwrap()
                )
            );
            assert!(app.networks.iter().any(|n| n.name == network.name()));
            assert_eq!(app.dns, [network.gateway().to_string()]);
            assert_eq!(app.ports[0].target, 8080);
        }
        assert_eq!(request.program.command, standalone.program.command);
        assert_eq!(standalone.ports[0].host, Some(49200));
        assert!(request.ports[0].host.is_none());
        assert!(
            request
                .networks
                .iter()
                .any(|n| n.name == format!("{}_default", runtime.project)
                    && n.aliases == ["public", "web"])
        );
        assert!(request.mounts.iter().any(|m|matches!(m,Mount::Volume{source,target,read_only:true,..} if *source==format!("{}_state",runtime.project) && target=="/state")));
        assert!(
            request
                .mounts
                .iter()
                .any(|m| matches!(m,Mount::Bind{target,..} if target=="/tako/data"))
        );
        assert_eq!(request.health.interval.as_deref(), Some("3s"));
        assert!(
            request
                .labels
                .contains(&(GENERATION.into(), generation.clone()))
        );
        assert!(!format!("{request:?}").contains("sensitive"));
        let env: HashMap<_, _> = request.env.into_iter().collect();
        assert_eq!(env["TOKEN"], "sensitive$DO_NOT_EXPAND");
        assert_eq!(env["MISSING"], "hello");
        assert_eq!(env["TAKO_BOOTSTRAP_DATA"], "private-envelope");
        assert_eq!(env["PORT"], "8080");
        assert!(
            request
                .secrets
                .iter()
                .any(|s| s.value == "user=sensitive$DO_NOT_EXPAND")
        );
        assert_eq!(request.image, "a".repeat(64));
        assert_eq!(request.program.command.last().unwrap(), "echo $TOKEN");

        let mut large = instance;
        let payload = "sensitive".repeat(20_000);
        large["services"][&generation]["environment"][TAKO_BOOTSTRAP_DATA_ENV] = json!(payload);
        let request = create_request(&runtime, &large, &generation).unwrap();
        assert!(
            request
                .secrets
                .iter()
                .any(|s| s.target == "/run/tako-bootstrap.json"
                    && s.mode == 0o444
                    && s.value == payload)
        );
        assert!(!format!("{request:?}").contains("sensitive"));
        let env: HashMap<_, _> = request.env.into_iter().collect();
        assert_eq!(env["TAKO_BOOTSTRAP_DATA"], "file:/run/tako-bootstrap.json");
    }

    #[test]
    fn fail_closed_on_host_paths_alias_injection_and_unsafe_interpolation() {
        let env = HashMap::from([("TOKEN".into(), "do-not-log".into())]);
        for field in [
            json!({"volumes":["/host:/mnt:ro"]}),
            json!({"volumes":[{"type":"bind","source":"./app","target":"/mnt"}]}),
            json!({"volumes":["data:/etc/../run"]}),
            json!({"networks":{"default":{"aliases":["db,ip=10.0.0.2"]}}}),
            json!({"networks":["host"]}),
            json!({"secrets":["missing"]}),
            json!({"command":["echo","${TOKEN}"]}),
            json!({"environment":{"FOO":"${MISSING:?do-not-log}"}}),
        ] {
            let mut service = field;
            service["image"] = json!("docker.io/library/busybox");
            let model = json!({"services":{"app":service},"volumes":{"data":{}}});
            let message = normalize(model, &env).unwrap_err();
            assert!(!message.contains("do-not-log"));
        }
    }
}
