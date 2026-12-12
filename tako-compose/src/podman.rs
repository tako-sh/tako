//! Direct Podman execution. No shell, Compose provider or daemon socket.
use crate::production::{array, identifier, keys, scalar, target, text};
use crate::{ComposeRuntime, NativeNetwork, digest, engine_command, engine_output, process_output};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tako_core::bootstrap::{
    CONTAINER_BOOTSTRAP_INLINE_LIMIT, CONTAINER_BOOTSTRAP_MARKER, CONTAINER_BOOTSTRAP_PATH,
    TAKO_BOOTSTRAP_DATA_ENV,
};

pub(crate) const PROJECT: &str = "sh.tako.compose.project";
pub(crate) const GENERATION: &str = "sh.tako.compose.generation";
pub(crate) const SECRET_COUNT: &str = "sh.tako.compose.secret-count";
const RESOURCE: &str = "sh.tako.compose.resource";
const TIMEOUT: Duration = Duration::from_secs(30);

fn scoped(project: &str, name: &str) -> String {
    format!("{project}_{name}")
}

async fn podman(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = engine_command(false);
    cmd.args(args);
    engine_output(cmd, TIMEOUT).await
}

/// Check as the actual service account, including on restart after cache loss.
pub(crate) async fn check_runtime() -> Result<(), String> {
    let result = podman(&[
        "--runtime=crun",
        "info",
        "--format",
        "{{.Host.Security.Rootless}}",
    ])
    .await
    .map_err(|e| format!("Compose production requires rootless Podman with crun: {e}"))?;
    if result.trim_ascii() != b"true" {
        return Err(
            "Compose production requires rootless Podman under the Tako service account".into(),
        );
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
    environment: Vec<u8>,
    secrets: Vec<(String, String)>,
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
        let mut create = Self {
            args: vec![
                "--runtime=crun".into(),
                "container".into(),
                "create".into(),
                "--pull=never".into(),
                "--image-volume=ignore".into(),
                "--http-proxy=false".into(),
                "--security-opt=no-new-privileges".into(),
                format!("--name={name}"),
                format!("--label={PROJECT}={project}"),
                format!("--label={GENERATION}={generation}"),
            ],
            environment: vec![],
            secrets: vec![],
        };
        let args = &mut create.args;
        for (key, v) in s["labels"].as_object().into_iter().flatten() {
            if !key.starts_with("sh.tako.compose.") {
                check_label(key)?;
            }
            args.push(format!("--label={key}={}", text(v)?));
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
                args.push(format!("--network={}", network.name()));
                continue;
            }
            let mut option = format!("--network={}", scoped(project, key));
            for (index, alias) in array(&definition["aliases"])?.iter().enumerate() {
                identifier(text(alias)?)?;
                option.push(if index == 0 { ':' } else { ',' });
                option.push_str(&format!("alias={}", text(alias)?));
            }
            args.push(option);
        }
        for port in array(&s["ports"])? {
            let port = port["target"]
                .as_u64()
                .filter(|v| (1..=65535).contains(v))
                .ok_or("Expected a TCP port")?;
            args.push(format!("--publish=127.0.0.1::{port}/tcp"));
        }
        let mut keep_groups = false;
        for volume in array(&s["volumes"])? {
            let path = text(&volume["target"])?;
            target(path)?;
            let ro = if volume["read_only"] == true {
                ",ro"
            } else {
                ""
            };
            match text(&volume["type"])? {
                "bind" => {
                    // Production source validation rejects every user bind. Only
                    // the mounts injected by the runtime can reach this branch.
                    let source = text(&volume["source"])?;
                    if !matches!(
                        path,
                        crate::SDK_DATA_MOUNT | crate::SDK_SOCKET_MOUNT | crate::SHARED_DATA_MOUNT
                    ) || !source.starts_with('/')
                        || source.contains([',', '\n', '\r'])
                    {
                        return Err("Invalid managed Compose mount".into());
                    }
                    keep_groups = true;
                    args.push(format!(
                        "--mount=type=bind,source={source},target={path}{ro}"
                    ));
                }
                "volume" => {
                    if !volume["volume"].is_null() {
                        keys(&volume["volume"], &["nocopy"])?;
                    }
                    let nocopy = if volume["volume"]["nocopy"] == true {
                        ",volume-nocopy"
                    } else {
                        ""
                    };
                    let key = text(&volume["source"])?;
                    identifier(key)?;
                    args.push(format!(
                        "--mount=type=volume,source={},target={path}{ro}{nocopy}",
                        scoped(project, key)
                    ));
                }
                "tmpfs" => {
                    if !volume["tmpfs"].is_null() {
                        keys(&volume["tmpfs"], &["size", "mode"])?;
                    }
                    let mut flag = format!("--mount=type=tmpfs,target={path}{ro}");
                    for key in ["size", "mode"] {
                        if let Some(value) = volume["tmpfs"].get(key) {
                            let v = scalar(value)?;
                            if !v.bytes().all(|b| b.is_ascii_alphanumeric()) {
                                return Err("Invalid Compose tmpfs option".into());
                            }
                            flag.push_str(&format!(",tmpfs-{key}={v}"));
                        }
                    }
                    args.push(flag);
                }
                _ => return Err("Unsupported Compose mount".into()),
            }
        }
        if keep_groups {
            args.push("--group-add=keep-groups".into());
        }
        options(s, args)?;
        for (key, value) in s["environment"].as_object().into_iter().flatten() {
            if key.is_empty()
                || key.starts_with(|c: char| c.is_ascii_digit())
                || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err("Invalid Compose environment name".into());
            }
            let mut value = text(value)?;
            if value.contains('\0') {
                return Err("Invalid Compose environment value".into());
            }
            // A type=env secret would still exceed Linux's per-string limit
            // at exec. Keep the mount with the other generation-owned secrets.
            if key == TAKO_BOOTSTRAP_DATA_ENV
                && value.len() > CONTAINER_BOOTSTRAP_INLINE_LIMIT
                && s["environment"][crate::TAKO_COMPOSE_SERVICE_ENV]
                    .as_str()
                    .and_then(|service| runtime.config.services.get(service))
                    .is_some_and(|settings| settings.sdk)
            {
                create.secret(
                    project,
                    &name,
                    value,
                    &format!("type=mount,target={CONTAINER_BOOTSTRAP_PATH},mode=0444"),
                )?;
                value = CONTAINER_BOOTSTRAP_MARKER;
            }
            if value.contains(['\n', '\r']) || key.len() + value.len() > 60 * 1024 {
                create.secret(project, &name, value, &format!("type=env,target={key}"))?;
            } else {
                create
                    .environment
                    .extend_from_slice(format!("{key}={value}\n").as_bytes());
            }
        }
        if !create.environment.is_empty() {
            create.args.push("--env-file=/dev/stdin".into());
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
                create.secret(project, &name, content, &flags)?;
            }
        }
        if !s["entrypoint"].is_null() {
            let entrypoint = array(&s["entrypoint"])?;
            for word in entrypoint {
                text(word)?;
            }
            create
                .args
                .push(format!("--entrypoint={}", s["entrypoint"]));
        }
        create
            .args
            .push(format!("--label={SECRET_COUNT}={}", create.secrets.len()));
        create.args.push("--".into());
        create.args.push(image.to_owned());
        for word in array(&s["command"])? {
            create.args.push(text(word)?.to_owned());
        }
        Ok(create)
    }

    fn secret(
        &mut self,
        project: &str,
        name: &str,
        value: &str,
        flags: &str,
    ) -> Result<(), String> {
        // Podman's secrets manager uses a strict decimal byte limit.
        if !(1..512_000).contains(&value.len()) {
            return Err("Podman secrets must contain 1 to 511999 bytes".into());
        }
        let key = format!("{project}-{}-{}", digest(name), self.secrets.len());
        self.args.push(format!("--secret={key},{flags}"));
        self.secrets.push((key, value.to_owned()));
        Ok(())
    }

    pub(crate) async fn execute(self) -> Result<String, String> {
        let mut created = vec![];
        let result = async {
            for (key, value) in &self.secrets {
                confidential(
                    &["secret", "create", "--replace", key, "-"],
                    value.as_bytes(),
                )
                .await?;
                created.push(key.as_str());
            }
            let args = self.args.iter().map(String::as_str).collect::<Vec<_>>();
            let stdout = confidential(&args, &self.environment).await?;
            let id = String::from_utf8(stdout)
                .map_err(|_| "Invalid Podman create output")?
                .trim()
                .to_owned();
            if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("Invalid Podman container ID".to_string());
            }
            Ok(id)
        }
        .await;
        // Podman resolves env secrets each time a stopped container starts.
        // Retain generation-scoped secrets until the container is removed.
        if result.is_err() && !created.is_empty() {
            let mut args = vec!["secret", "rm", "--ignore"];
            args.extend(created);
            podman(&args).await?;
        }
        result
    }
}

pub(crate) async fn remove_secrets(
    project: &str,
    container: &crate::ServiceContainer,
) -> Result<(), String> {
    if container.secret_count == 0 {
        return Ok(());
    }
    let hash = digest(&format!("{project}-{}", container.generation));
    let names = (0..container.secret_count)
        .map(|i| format!("{project}-{hash}-{i}"))
        .collect::<Vec<_>>();
    let mut args = vec!["secret", "rm", "--ignore"];
    args.extend(names.iter().map(String::as_str));
    podman(&args).await.map(|_| ())
}

async fn confidential(args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    process_output::check_cancellation().map_err(|e| e.to_string())?;
    let child = engine_command(false)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let child = process_output::write_stdin(child, input, TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    let result = process_output::capture(
        child,
        Some(Duration::from_secs(120)),
        process_output::StdoutMode::Complete,
    )
    .await
    .map_err(|e| e.to_string())?;
    if !result.status.is_some_and(|s| s.success()) {
        return Err(format!(
            "Podman {} failed or timed out while preparing a Compose container",
            args[0]
        ));
    }
    Ok(result.stdout)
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
        ("user", "user"),
        ("hostname", "hostname"),
        ("working_dir", "workdir"),
        ("restart", "restart"),
        ("stop_signal", "stop-signal"),
        ("cpus", "cpus"),
        ("cpuset", "cpuset-cpus"),
        ("cpu_period", "cpu-period"),
        ("cpu_quota", "cpu-quota"),
        ("cpu_shares", "cpu-shares"),
        ("mem_limit", "memory"),
        ("mem_reservation", "memory-reservation"),
        ("mem_swappiness", "memory-swappiness"),
        ("memswap_limit", "memory-swap"),
        ("pids_limit", "pids-limit"),
        ("shm_size", "shm-size"),
        ("oom_score_adj", "oom-score-adj"),
        ("/deploy/resources/limits/cpus", "cpus"),
        ("/deploy/resources/limits/memory", "memory"),
        ("/deploy/resources/limits/pids", "pids-limit"),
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
        ("dns", "dns"),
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
        let env = String::from_utf8(request.environment).unwrap();
        assert!(env.contains("TOKEN=sensitive$DO_NOT_EXPAND\n"));
        assert!(env.contains("MISSING=hello\n"));
        assert!(env.contains("TAKO_BOOTSTRAP_DATA=private-envelope\n"));
        assert!(env.contains("PORT=8080\n"));
        assert_eq!(request.secrets.len(), 3);
        assert!(
            request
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
        let env = String::from_utf8(request.environment).unwrap();
        assert!(env.contains("TAKO_BOOTSTRAP_DATA=file:/run/tako-bootstrap.json\n"));
        assert!(!env.contains(&payload));
        assert!(request.secrets.iter().any(|(_, value)| value == &payload));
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
