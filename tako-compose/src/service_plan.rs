//! Translate a normalized Compose generation into the shared OCI service request.
use crate::production::{array, identifier, keys, scalar, target, text};
use crate::service::{Lifecycle, Limits, Mount, Network, Program, PublishedPort};
use crate::service_env::ServiceEnv;
use crate::{ComposeRuntime, NativeNetwork, Service};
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
        || key.starts_with("io.containers.")
        || key.starts_with("io.podman.")
        || key.starts_with("com.docker.compose.")
        || key.starts_with("org.systemd.")
    {
        return Err("Reserved Compose label".into());
    }
    Ok(())
}

// Never derive Debug. Values include application credentials.
pub(crate) struct Create {
    args: Vec<String>,
    env: ServiceEnv,
    job: bool,
}

impl Create {
    pub(crate) fn new(
        runtime: &ComposeRuntime,
        model: &Value,
        generation: &str,
    ) -> Result<Self, String> {
        let project = &runtime.project;
        let name = format!("{project}-{generation}");
        let s = &model["services"][generation];
        let image = text(&s["image"])?;
        if image.len() != 64 || !image.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("The runtime requires a pinned image ID".into());
        }
        let mut service = Service::new(Lifecycle::Create, image, Some(&name));
        service.labels.extend([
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
                service.networks.push(Network::named(network.name().into()));
                service
                    .labels
                    .push(("sh.tako.network".into(), network.network_id().to_owned()));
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
            nofile: None,
        };
        service.dns = if let Some(dns) = s["dns"].as_str() {
            vec![dns.to_owned()]
        } else {
            words(&s["dns"])?
        };
        options(s, &mut service.options)?;
        let mut env = ServiceEnv::default();
        let sdk = s["environment"][crate::TAKO_COMPOSE_SERVICE_ENV]
            .as_str()
            .and_then(|service| runtime.config.services.get(service))
            .is_some_and(|settings| settings.sdk);
        for (key, value) in s["environment"].as_object().into_iter().flatten() {
            env.insert(&mut service.options, key, text(value)?, sdk)?;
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
                let mut flags = format!("type=mount,target={path}");
                for key in ["uid", "gid"] {
                    if let Some(v) = mount.get(key) {
                        let n = scalar(v)?
                            .parse::<u32>()
                            .map_err(|_| "Invalid secret mount permissions")?;
                        flags.push_str(&format!(",{key}={n}"));
                    }
                }
                if let Some(mode) = mount.get("mode") {
                    flags.push_str(&format!(",mode={}", mount_mode(mode, 0o777)?));
                }
                env.secret(&mut service.options, content, &flags);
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
        let args = service.runtime_args();
        // Reject incompatible mount targets, aliases or options for every
        // service before a stop-first rollout touches running containers.
        #[cfg(target_os = "linux")]
        tako_oci::spec::parse(&args, &env.values)?;
        Ok(Self {
            args,
            job: s["labels"][crate::plan::JOB_LABEL] == "true",
            env,
        })
    }

    pub(crate) async fn execute(self) -> Result<String, String> {
        crate::process_output::check_cancellation().map_err(|e| e.to_string())?;
        tako_oci::client::create(&self.args, &self.env.values, self.job).await
    }
}

// YAML has already decoded numeric modes. Quoted modes are still octal text.
fn mount_mode(value: &Value, max: u64) -> Result<String, String> {
    let mode = match value {
        Value::String(s) => u64::from_str_radix(s, 8).ok(),
        _ => value.as_u64(),
    };
    let mode = mode
        .filter(|mode| *mode <= max)
        .ok_or("Invalid mount permissions")?;
    Ok(format!("{mode:04o}"))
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

fn options(s: &Value, args: &mut Vec<String>) -> Result<(), String> {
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
    for (key, flag) in [
        ("hostname", "hostname"),
        ("working_dir", "workdir"),
        ("restart", "restart"),
        ("stop_signal", "stop-signal"),
        ("cpuset", "cpuset-cpus"),
        ("cpu_period", "cpu-period"),
        ("cpu_quota", "cpu-quota"),
        ("cpu_shares", "cpu-shares"),
        ("mem_reservation", "memory-reservation"),
        ("shm_size", "shm-size"),
        ("oom_score_adj", "oom-score-adj"),
        (
            "/deploy/resources/reservations/memory",
            "memory-reservation",
        ),
    ] {
        if let Some(v) = if key.starts_with('/') {
            s.pointer(key)
        } else {
            s.get(key)
        } {
            args.push(format!("--{flag}={}", scalar(v)?));
        }
    }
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
        args.push("--read-only".into());
    }
    for (key, flag) in [
        ("dns_opt", "dns-option"),
        ("dns_search", "dns-search"),
        ("cap_drop", "cap-drop"),
        ("tmpfs", "tmpfs"),
    ] {
        if let Some(v) = s[key].as_str() {
            args.push(format!("--{flag}={v}"));
        } else {
            for v in array(&s[key])? {
                args.push(format!("--{flag}={}", text(v)?));
            }
        }
    }
    if let Some(map) = s["extra_hosts"].as_object() {
        for (host, ip) in map {
            args.push(format!("--add-host={host}:{}", text(ip)?));
        }
    } else {
        for value in array(&s["extra_hosts"])? {
            args.push(format!("--add-host={}", text(value)?.replacen('=', ":", 1)));
        }
    }
    if let Some(value) = s.get("stop_grace_period") {
        let duration = crate::plan::parse_duration(value, "stop_grace_period")?;
        // The runtime accepts whole seconds and uses Go's signed nanosecond duration.
        let seconds = duration.as_nanos().div_ceil(1_000_000_000);
        if seconds > i64::MAX as u128 / 1_000_000_000 {
            return Err("Compose stop_grace_period exceeds the runtime duration range".into());
        }
        args.push(format!("--stop-timeout={seconds}"));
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
            args.push("--no-healthcheck".into());
        } else {
            if let Some(cmd) = test.as_str() {
                args.push(format!("--health-cmd={cmd}"));
            } else if !test.is_null() {
                let command = array(test)?;
                match command.split_first() {
                    Some((kind, values)) if kind == "CMD" && !values.is_empty() => {
                        for value in values {
                            text(value)?;
                        }
                        args.push(format!(
                            "--health-cmd={}",
                            serde_json::to_string(values).map_err(|e| e.to_string())?
                        ));
                    }
                    Some((kind, [cmd])) if kind == "CMD-SHELL" => {
                        args.push(format!("--health-cmd={}", text(cmd)?))
                    }
                    _ => return Err("Invalid Compose health check".into()),
                }
            }
            for (key, flag) in [
                ("interval", "interval"),
                ("timeout", "timeout"),
                ("retries", "retries"),
                ("start_period", "start-period"),
            ] {
                if let Some(v) = health.get(key) {
                    args.push(format!("--health-{flag}={}", scalar(v)?));
                }
            }
        }
    }
    if let Some(log) = s.get("logging") {
        keys(log, &["driver", "options"])?;
        let driver = match log["driver"].as_str().unwrap_or("json-file") {
            "json-file" | "local" => "k8s-file",
            "none" => "none",
            _ => return Err("Unsupported production logging driver".into()),
        };
        args.push(format!("--log-driver={driver}"));
        if let Some(options) = log.get("options") {
            keys(options, &["max-size"])?;
            if let Some(size) = options.get("max-size") {
                args.push(format!("--log-opt=max-size={}", log_bytes(&scalar(size)?)?));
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
            let mut args = Vec::new();
            options(
                &json!({"logging":{"driver":"local","options":{"max-size":size}}}),
                &mut args,
            )
            .unwrap();
            assert!(args.contains(&format!("--log-opt=max-size={expected}")));
        }
        for bad in ["0", "4h", "-1", "18446744073709551615g"] {
            assert!(log_bytes(bad).is_err());
        }
        for key in ["tty", "init", "stdin_open", "mem_swappiness"] {
            assert!(options(&json!({(key):true}), &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn tmpfs_permissions_survive_yaml_and_runtime_argument_rendering() {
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
        let request = Create::new(&runtime, &instance, &web.generation(0)).unwrap();
        for mount in [
            "target=/private,tmpfs-size=1m,tmpfs-mode=0700",
            "target=/shared,tmpfs-mode=1777",
            "target=/group,tmpfs-mode=0710",
        ] {
            assert!(
                request
                    .args
                    .contains(&format!("--mount=type=tmpfs,{mount}")),
                "{mount}"
            );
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
        let request = Create::new(
            &runtime,
            &plan.container_model(job, 0, &runtime).unwrap(),
            &job.generation(0),
        )
        .unwrap();
        assert!(request.job);
        assert!(
            request
                .args
                .contains(&"--label=sh.tako.compose.job=true".into())
        );
        model["services"]["web"]["depends_on"]["migrate"]["condition"] = json!("service_started");
        let next = Plan::new(model, &runtime).unwrap();
        assert_ne!(job.fingerprint, next.services[0].fingerprint);
        assert!(!next.services[0].completed);
    }

    #[test]
    fn stop_grace_period_is_independent_of_the_rollout_monitor() {
        for (duration, seconds) in [("0s", 0), ("3m", 180), ("5m250ms", 301), ("1h", 3600)] {
            let mut args = Vec::new();
            options(&json!({"stop_grace_period": duration}), &mut args).unwrap();
            assert!(args.contains(&format!("--stop-timeout={seconds}")));
        }
        for value in [
            json!(""),
            json!("oops"),
            json!("-1s"),
            json!("99999999999h"),
            json!(2),
        ] {
            let error = options(&json!({"stop_grace_period":value}), &mut Vec::new()).unwrap_err();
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
        let request = Create::new(&runtime, &instance, &generation).unwrap();
        #[cfg(target_os = "linux")]
        {
            let spec = tako_oci::spec::parse(&request.args, &request.env.values).unwrap();
            assert_eq!(spec.network.ports[0].target, 8080);
            assert_eq!(spec.network.ports[0].host, 0);
            assert_eq!(spec.secrets.len(), 2);
            assert_eq!(spec.env["MULTILINE"], "private\nsecond");
            assert!(
                spec.env
                    .keys()
                    .all(|k| !k.starts_with("__TAKO_OCI_SECRET_"))
            );
        }
        let args = request.args;
        // The same settings on a single-image app must have the same
        // runtime policy, even though it runs attached to the server.
        let standalone = Service::single(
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
        .unwrap()
        .runtime_args();
        for shared in [
            "--pull=never".into(),
            "--image-volume=ignore".into(),
            "--log-driver=k8s-file".into(),
            "--log-opt=max-size=10485760".into(),
            "--http-proxy=false".into(),
            "--security-opt=no-new-privileges".into(),
            "--group-add=keep-groups".into(),
            "--user=1000:1001".into(),
            "--memory=2g".into(),
            "--memory-swap=2g".into(),
            "--cpus=2".into(),
            "--pids-limit=512".into(),
            format!("--label=sh.tako.network={}", network.network_id()),
            r#"--entrypoint=["/app/server"]"#.into(),
            format!(
                "--mount=type=bind,source={},target=/run/tako,ro",
                dir.path().join("socket").display()
            ),
            format!("--network={}", network.name()),
            format!("--dns={}", network.gateway()),
        ] {
            for command in [&args, &standalone] {
                assert_eq!(
                    command.iter().filter(|arg| **arg == shared).count(),
                    1,
                    "{shared}"
                );
            }
        }
        assert_eq!(&args[args.len() - 5..], &standalone[standalone.len() - 5..]);
        assert!(standalone.contains(&"--publish=127.0.0.1:49200:8080/tcp".to_string()));
        for arg in [
            "--pull=never".into(),
            "--publish=127.0.0.1::8080/tcp".into(),
            format!(
                "--network={}_default:alias=public,alias=web",
                runtime.project
            ),
            format!("--network={}", network.name()),
            format!("--dns={}", network.gateway()),
            format!(
                "--mount=type=volume,source={}_state,target=/state,ro",
                runtime.project
            ),
            "--group-add=keep-groups".into(),
            "--health-interval=3s".into(),
            format!("--label=sh.tako.network={}", network.network_id()),
            format!("--label={GENERATION}={generation}"),
        ] {
            assert!(args.contains(&arg), "{arg}");
        }
        assert!(args.iter().any(|a| a.ends_with("target=/run/tako,ro")));
        assert!(args.iter().any(|a| a.ends_with("target=/tako/data")));
        assert!(
            args.iter().all(|a| !a.contains("sensitive")
                && !a.contains("private")
                && !a.contains("0.0.0.0"))
        );
        let env: std::collections::HashMap<_, _> = request.env.values.into_iter().collect();
        assert_eq!(env["TOKEN"], "sensitive$DO_NOT_EXPAND");
        assert_eq!(env["MISSING"], "hello");
        assert_eq!(env["TAKO_BOOTSTRAP_DATA"], "private-envelope");
        assert_eq!(env["PORT"], "8080");
        assert!(
            env.iter()
                .any(|(key, s)| key.starts_with("__TAKO_OCI_SECRET_")
                    && s == "user=sensitive$DO_NOT_EXPAND")
        );
        assert_eq!(args[args.len() - 4], "a".repeat(64));
        assert_eq!(args.last().unwrap(), "echo $TOKEN");

        let mut large = instance;
        let payload = "sensitive".repeat(20_000);
        large["services"][&generation]["environment"][TAKO_BOOTSTRAP_DATA_ENV] = json!(payload);
        let request = Create::new(&runtime, &large, &generation).unwrap();
        assert!(request.args.iter().any(|arg| {
            arg.starts_with("--secret=")
                && arg.ends_with(",type=mount,target=/run/tako-bootstrap.json,mode=0444")
        }));
        assert!(request.args.iter().all(|arg| !arg.contains("sensitive")));
        let env: std::collections::HashMap<_, _> = request.env.values.into_iter().collect();
        assert_eq!(env["TAKO_BOOTSTRAP_DATA"], "file:/run/tako-bootstrap.json");
        assert!(
            env.iter()
                .any(|(key, s)| key.starts_with("__TAKO_OCI_SECRET_") && s == &payload)
        );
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
