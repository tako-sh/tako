//! Direct Podman execution. No shell, Compose provider or daemon socket.
use crate::production::{array, identifier, keys, scalar, target, text};
use crate::service::{Lifecycle, Limits, Mount, Network, Program, PublishedPort, User};
use crate::service_env::ServiceEnv;
pub(crate) use crate::service_env::remove_secrets;
use crate::{ComposeRuntime, NativeNetwork, Service, digest, engine_command, engine_output};
use serde_json::Value;
use std::time::Duration;
pub(crate) const PROJECT: &str = "sh.tako.compose.project";
pub(crate) const GENERATION: &str = "sh.tako.compose.generation";
pub(crate) const SECRET_COUNT: &str = "sh.tako.compose.secret-count";
const RESOURCE: &str = "sh.tako.compose.resource";
const TIMEOUT: Duration = Duration::from_secs(30);

fn scoped(project: &str, name: &str) -> String {
    format!("{project}_{name}")
}

pub(crate) async fn podman(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = engine_command(false);
    cmd.args(args);
    engine_output(cmd, TIMEOUT).await
}

/// Check as the actual service account, including on restart after cache loss.
pub async fn check_runtime() -> Result<(), String> {
    let result = podman(&[
        "--runtime=crun",
        "info",
        "--format",
        "{{.Host.Security.Rootless}}",
    ])
    .await
    .map_err(|e| format!("Production requires rootless Podman with crun: {e}"))?;
    if result.trim_ascii() != b"true" {
        return Err("Production requires rootless Podman under the Tako service account".into());
    }
    Ok(())
}

pub(crate) async fn ensure_resources(project: &str, model: &Value) -> Result<(), String> {
    for (kind, plural) in [("network", "networks"), ("volume", "volumes")] {
        for (key, spec) in model[plural].as_object().into_iter().flatten() {
            if kind == "network" && NativeNetwork::is_resource(key) {
                continue;
            }
            identifier(key)?;
            let name = scoped(project, key);
            let mut create = engine_command(false);
            let hash = digest(&spec.to_string());
            create.args([
                kind,
                "create",
                "--ignore",
                "--label",
                &format!("{PROJECT}={project}"),
                "--label",
                &format!("{RESOURCE}={hash}"),
            ]);
            for (key, val) in spec["labels"].as_object().into_iter().flatten() {
                check_label(key)?;
                create.arg(format!("--label={key}={}", text(val)?));
            }
            if kind == "network" {
                // Netavark isolates traffic between bridges with this flag,
                // including the per-app bridges of standalone deployments.
                create.arg("--opt=isolate=true");
                if spec["internal"] == true {
                    create.arg("--internal");
                }
                if spec["enable_ipv6"] == true {
                    create.arg("--ipv6");
                }
                if spec["enable_ipv4"] == false || spec["attachable"] == true {
                    return Err("Compose requires IPv4 project networks without attachable".into());
                }
            }
            create.arg(&name);
            engine_output(create, TIMEOUT).await?;
            // --ignore alone would allow a project to adopt an unrelated object.
            let output = podman(&[kind, "inspect", &name]).await?;
            let details: Value =
                serde_json::from_slice(&output).map_err(|_| "Invalid Podman resource metadata")?;
            let labels = if kind == "network" {
                &details[0]["labels"]
            } else {
                &details[0]["Labels"]
            };
            if labels[PROJECT] != project || labels[RESOURCE] != hash {
                return Err(format!(
                    "Podman {kind} '{name}' already exists with a different owner or configuration"
                ));
            }
        }
    }
    Ok(())
}

pub(crate) async fn cleanup_project(project: &str) -> Result<(), String> {
    // An interrupted create can leave copied secrets without a container.
    let secrets = podman(&["secret", "ls", "--format", "{{.Name}}"]).await?;
    for name in String::from_utf8_lossy(&secrets).split_whitespace() {
        if name.starts_with(&format!("{project}-")) {
            podman(&["secret", "rm", "--ignore", name]).await?;
        }
    }
    let filter = format!("label={PROJECT}={project}");
    let names = podman(&[
        "network",
        "ls",
        "--filter",
        &filter,
        "--format",
        "{{.Name}}",
    ])
    .await?;
    for name in String::from_utf8_lossy(&names).split_whitespace() {
        if name.starts_with(&format!("{project}_")) {
            podman(&["network", "rm", name]).await?;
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
        return Err("Reserved Compose or Podman label".into());
    }
    Ok(())
}

// Never derive Debug. Only args are visible to the operating system. Values
// travel over anonymous pipes, including secrets backed by Tako variables.
pub(crate) struct Create {
    args: Vec<String>,
    env: ServiceEnv,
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
            return Err("Podman requires a pinned image ID".into());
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
                continue;
            }
            let mut network = Network::named(scoped(project, key));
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
                    if !volume["tmpfs"].is_null() {
                        keys(&volume["tmpfs"], &["size", "mode"])?;
                    }
                    let option = |key: &str| -> Result<Option<String>, String> {
                        let value = volume["tmpfs"].get(key).map(scalar).transpose()?;
                        if value
                            .as_ref()
                            .is_some_and(|v| !v.bytes().all(|b| b.is_ascii_alphanumeric()))
                        {
                            return Err("Invalid Compose tmpfs option".into());
                        }
                        Ok(value)
                    };
                    Mount::Tmpfs {
                        target: path.into(),
                        read_only,
                        size: option("size")?,
                        mode: option("mode")?,
                    }
                }
                _ => return Err("Unsupported Compose mount".into()),
            };
            service.mounts.push(mount);
        }
        service.user = s.get("user").map(scalar).transpose()?.map(User::Image);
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
            env.insert(&mut service.options, project, &name, key, text(value)?, sdk)?;
        }
        service.env_file = !env.environment.is_empty();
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
                for key in ["uid", "gid", "mode"] {
                    if let Some(v) = mount.get(key) {
                        let n = scalar(v)?
                            .parse::<u32>()
                            .map_err(|_| "Invalid secret mount permissions")?;
                        if key == "mode" {
                            let mode = if v.is_string() {
                                u32::from_str_radix(text(v)?, 8)
                                    .map_err(|_| "Expected octal mount permissions")?
                            } else {
                                n
                            };
                            if mode > 0o777 {
                                return Err("Invalid mount permissions".into());
                            }
                            flags.push_str(&format!(",mode={mode:04o}"));
                        } else {
                            flags.push_str(&format!(",{key}={n}"));
                        }
                    }
                }
                env.secret(&mut service.options, project, &name, content, &flags)?;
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
        service
            .labels
            .push((SECRET_COUNT.into(), env.secrets.len().to_string()));
        Ok(Self {
            args: service.podman_args(),
            env,
        })
    }

    pub(crate) async fn execute(self) -> Result<String, String> {
        self.env.execute(&self.args).await
    }
}

fn words(value: &Value) -> Result<Vec<String>, String> {
    array(value)?
        .iter()
        .map(|value| text(value).map(str::to_owned))
        .collect()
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
        ("mem_swappiness", "memory-swappiness"),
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
    for (key, flag) in [
        ("read_only", "read-only"),
        ("init", "init"),
        ("tty", "tty"),
        ("stdin_open", "interactive"),
    ] {
        if let Some(v) = s.get(key)
            && v.as_bool().ok_or("Expected a boolean Compose option")?
        {
            args.push(format!("--{flag}"));
        }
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
        // Podman accepts whole seconds and uses Go's signed nanosecond duration.
        let seconds = duration.as_nanos().div_ceil(1_000_000_000);
        if seconds > i64::MAX as u128 / 1_000_000_000 {
            return Err("Compose stop_grace_period exceeds Podman's duration range".into());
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
            "json-file" => "k8s-file",
            "none" => "none",
            _ => return Err("Unsupported production logging driver".into()),
        };
        args.push(format!("--log-driver={driver}"));
        if let Some(options) = log.get("options") {
            keys(options, &["max-size"])?;
            if let Some(size) = options.get("max-size") {
                args.push(format!("--log-opt=max-size={}", scalar(size)?));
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
        .podman_args();
        for shared in [
            "--runtime=crun".to_string(),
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
            "--env-file=/dev/stdin".into(),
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
        assert_eq!(&args[..3], ["--runtime=crun", "container", "create"]);
        assert_eq!(&standalone[..3], &args[..3]);
        assert!(standalone.contains(&"--publish=127.0.0.1:49200:8080/tcp".to_string()));
        for arg in [
            "--pull=never".into(),
            "--runtime=crun".into(),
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
            "--env-file=/dev/stdin".into(),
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
        let env = String::from_utf8(request.env.environment).unwrap();
        assert!(env.contains("TOKEN=sensitive$DO_NOT_EXPAND\n"));
        assert!(env.contains("MISSING=hello\n"));
        assert!(env.contains("TAKO_BOOTSTRAP_DATA=private-envelope\n"));
        assert!(env.contains("PORT=8080\n"));
        assert_eq!(request.env.secrets.len(), 3);
        assert!(
            request
                .env
                .secrets
                .iter()
                .any(|(_, s)| s == "user=sensitive$DO_NOT_EXPAND")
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
        let env = String::from_utf8(request.env.environment).unwrap();
        assert!(env.contains("TAKO_BOOTSTRAP_DATA=file:/run/tako-bootstrap.json\n"));
        assert!(!env.contains(&payload));
        assert!(
            request
                .env
                .secrets
                .iter()
                .any(|(_, value)| value == &payload)
        );
        assert!(request.args.contains(&format!("--label={SECRET_COUNT}=4")));
        large["services"][&generation]["environment"][TAKO_BOOTSTRAP_DATA_ENV] =
            json!("x".repeat(512_000));
        assert!(matches!(
            Create::new(&runtime, &large, &generation),
            Err(message) if message.contains("511999")
        ));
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
