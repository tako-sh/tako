use std::path::{Path, PathBuf};

use crate::build::{
    BuildAdapter, BuildPreset, PresetReference, infer_adapter_from_preset_reference,
    parse_preset_reference, qualify_runtime_local_preset_ref, resolve_local_build_adapter,
};
use crate::config::TakoToml;
use crate::validation::validate_dev_route;

const TAKO_APP_DATA_DIR_ENV: &str = "TAKO_DATA_DIR";
const TAKO_DEV_ALLOWED_HOSTS_ENV: &str = "TAKO_DEV_ALLOWED_HOSTS";

pub(super) fn compute_display_routes(
    cfg: &TakoToml,
    default_host: &str,
    base_domain: Option<&str>,
    environment: &str,
) -> Vec<String> {
    if let Some(compose) = &cfg.compose {
        return compose
            .for_local_environment(environment, default_host, base_domain)
            .routes(environment);
    }
    let configured: Vec<String> = cfg
        .get_routes(environment)
        .unwrap_or_default()
        .into_iter()
        .map(|route| match base_domain {
            Some(bd) => route.replace(bd, default_host),
            None => route,
        })
        .collect();

    let has_managed_dev_route = configured.iter().any(|route| is_managed_dev_route(route));
    let mut out = if configured.is_empty() || !has_managed_dev_route {
        vec![default_host.to_string()]
    } else {
        Vec::new()
    };
    out.extend(configured);

    let mut seen = std::collections::HashSet::new();
    out.retain(|r| seen.insert(r.clone()));
    out
}

pub(super) fn sanitize_name_segment(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if (c == '-' || c == '_' || c == '.') && !out.ends_with('-') {
            out.push('-');
        }
    }

    out.trim_matches('-').to_string()
}

pub(super) fn short_path_hash(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    format!("{:04x}", hasher.finish() & 0xFFFF)
}

pub(super) fn bounded_dev_name(name: &str) -> String {
    if name.len() <= 63 && !name.ends_with('-') {
        return name.to_string();
    }
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(name.as_bytes()));
    let prefix = sanitize_name_segment(name);
    let prefix = prefix[..prefix.len().min(54)].trim_end_matches('-');
    format!("{prefix}-{}", &hash[..8])
}

pub(super) fn disambiguate_app_name(
    candidate: &str,
    config_path: &str,
    existing: &[(String, String)],
) -> String {
    let candidate = bounded_dev_name(candidate);
    let dominated = |name: &str| -> bool {
        existing
            .iter()
            .any(|(n, other_config)| n == name && other_config != config_path)
    };

    if !dominated(&candidate) {
        return candidate;
    }

    if let Some(leaf) = Path::new(config_path)
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|n| n.to_str())
    {
        let seg = sanitize_name_segment(leaf);
        if !seg.is_empty() {
            let with_dir = bounded_dev_name(&format!("{candidate}-{seg}"));
            if !dominated(&with_dir) {
                return with_dir;
            }
        }
    }

    bounded_dev_name(&format!("{candidate}-{}", short_path_hash(config_path)))
}

pub(super) async fn try_list_registered_app_names() -> Vec<(String, String)> {
    match crate::dev_server_client::list_registered_apps().await {
        Ok(apps) => apps
            .into_iter()
            .map(|a| (a.app_name, a.config_path))
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub(super) fn compute_dev_hosts(
    app_name: &str,
    cfg: &TakoToml,
    default_host: &str,
    base_domain: Option<&str>,
    environment: &str,
) -> Result<Vec<String>, String> {
    validate_dev_route(default_host, app_name).map_err(|e| e.to_string())?;
    if let Some(compose) = &cfg.compose {
        let config = compose.for_local_environment(environment, default_host, base_domain);
        config.validate()?;
        let routes = config.routes(environment);
        for route in &routes {
            validate_dev_route(route, app_name).map_err(|e| e.to_string())?;
        }
        return Ok(routes);
    }
    let routes = match cfg.get_routes(environment) {
        Some(routes) if !routes.is_empty() => routes,
        _ => return Ok(vec![default_host.to_string()]),
    };

    let mut out: Vec<String> = Vec::new();
    for r in routes {
        validate_dev_route(&r, app_name).map_err(|e| e.to_string())?;
        let r = if let Some(bd) = base_domain {
            r.replace(bd, default_host)
        } else {
            r
        };
        if !r.is_empty() {
            out.push(r);
        }
    }

    if cfg.compose.is_none() && !out.iter().any(|route| is_managed_dev_route(route)) {
        out.insert(0, default_host.to_string());
    }

    let mut seen = std::collections::HashSet::new();
    out.retain(|r| seen.insert(r.clone()));
    Ok(out)
}

fn is_managed_dev_route(route: &str) -> bool {
    let host = route.split('/').next().unwrap_or(route);
    let host = host.strip_prefix("*.").unwrap_or(host);
    host.ends_with(&format!(".{}", crate::dev::SHORT_DEV_DOMAIN))
}

#[cfg(test)]
pub(super) fn route_hostname_matches(route_pattern: &str, request_host: &str) -> bool {
    let host = route_pattern.split('/').next().unwrap_or(route_pattern);
    if host == request_host {
        return true;
    }
    if let Some(suffix) = host.strip_prefix("*.") {
        if request_host == suffix {
            return false;
        }
        return request_host.len() > suffix.len()
            && request_host.as_bytes()[request_host.len() - suffix.len() - 1] == b'.'
            && request_host.ends_with(suffix);
    }
    false
}

pub(super) fn compute_dev_env(
    cfg: &TakoToml,
    environment: &str,
) -> std::collections::HashMap<String, String> {
    let mut env = cfg.get_merged_vars(environment);
    env.insert("ENV".to_string(), environment.to_string());
    env.insert("TAKO_BUILD".to_string(), "dev".to_string());
    env
}

pub(super) fn inject_dev_allowed_hosts(
    hosts: &[String],
    env: &mut std::collections::HashMap<String, String>,
) {
    let mut allowed = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for route in hosts {
        let Some(host) = allowed_host_from_route(route) else {
            continue;
        };
        if seen.insert(host.clone()) {
            allowed.push(host);
        }
    }

    if !allowed.is_empty() {
        env.insert(TAKO_DEV_ALLOWED_HOSTS_ENV.to_string(), allowed.join(","));
    }
}

fn allowed_host_from_route(route: &str) -> Option<String> {
    let host = route.split('/').next().unwrap_or(route).trim();
    if host.is_empty() {
        return None;
    }

    if let Some(suffix) = host.strip_prefix("*.") {
        if suffix.is_empty() {
            return None;
        }
        return Some(format!(".{suffix}"));
    }

    Some(host.to_string())
}

pub(super) fn dev_runtime_data_root(project_dir: &Path, environment: &str) -> PathBuf {
    crate::local_databases::data_root(project_dir, environment)
}

pub(super) fn ensure_dev_runtime_data_dirs(
    project_dir: &Path,
    environment: &str,
) -> Result<PathBuf, String> {
    let data_root = dev_runtime_data_root(project_dir, environment);
    let app_data_dir = data_root.join("app");
    let tako_data_dir = data_root.join("tako");
    std::fs::create_dir_all(&app_data_dir)
        .map_err(|e| format!("create app data dir {}: {e}", app_data_dir.display()))?;
    std::fs::create_dir_all(&tako_data_dir)
        .map_err(|e| format!("create tako data dir {}: {e}", tako_data_dir.display()))?;
    Ok(app_data_dir)
}

pub(super) fn inject_dev_data_dir(
    project_dir: &Path,
    env: &mut std::collections::HashMap<String, String>,
    environment: &str,
) -> Result<(), String> {
    let app_data_dir = ensure_dev_runtime_data_dirs(project_dir, environment)?;
    let shared = crate::paths::shared_data_dir().map_err(|e| e.to_string())?;
    env.insert("TAKO_SHARED_DATA_DIR".into(), shared.display().to_string());
    env.insert(
        TAKO_APP_DATA_DIR_ENV.to_string(),
        app_data_dir.display().to_string(),
    );
    Ok(())
}

/// Uses the session's selected config rather than `<project>/tako.toml`, so
/// `tako dev -c <file>` works for projects without a default config.
pub(super) fn load_dev_secrets(
    project_dir: &Path,
    config: &TakoToml,
    environment: &str,
) -> Result<std::collections::HashMap<String, String>, Box<dyn std::error::Error>> {
    let secrets =
        crate::config::SecretsStore::load_for_environment(project_dir, config, environment)?;

    let Some(values) = secrets.environments.get(environment) else {
        return Ok(Default::default());
    };
    let mut encrypted = values
        .app
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect::<Vec<_>>();
    if let Some(project) = config.name.as_deref() {
        for (name, value) in &values.workspace {
            if let Some(services) = values.bindings.get(name).and_then(|b| b.services(project)) {
                for service in services {
                    encrypted.push((format!("{service}/{name}"), value));
                }
            }
        }
    }
    if encrypted.is_empty() {
        return Ok(Default::default());
    }
    let key = crate::commands::secret::load_secret_key(environment, &secrets, Some(project_dir))?;
    let mut decrypted = std::collections::HashMap::new();
    for (name, encrypted_value) in encrypted {
        match crate::crypto::decrypt(&encrypted_value.value, &key) {
            Ok(value) => {
                decrypted.insert(name.clone(), value);
            }
            Err(e) => {
                return Err(format!("Failed to decrypt {environment} secret {name}: {e}").into());
            }
        }
    }

    Ok(decrypted)
}

pub(super) fn inject_dev_secrets(
    project_dir: &Path,
    config: &TakoToml,
    env: &mut std::collections::HashMap<String, String>,
    environment: &str,
) -> Result<std::collections::HashMap<String, String>, Box<dyn std::error::Error>> {
    let secrets = load_dev_secrets(project_dir, config, environment)?;
    tako_core::bootstrap::validate_snapshot(&secrets)?;
    env.extend(tako_core::bootstrap::project_secrets(&secrets));
    env.insert("ENV".into(), environment.into());
    Ok(secrets)
}

pub(super) fn resolve_effective_dev_build_adapter(
    project_dir: &Path,
    cfg: &TakoToml,
    preset_ref: &str,
) -> Result<BuildAdapter, String> {
    let configured_or_detected = resolve_local_build_adapter(project_dir, cfg)?;
    if configured_or_detected != BuildAdapter::Unknown {
        return Ok(configured_or_detected);
    }

    let inferred = infer_adapter_from_preset_reference(preset_ref);
    if inferred != BuildAdapter::Unknown {
        return Ok(inferred);
    }

    Ok(configured_or_detected)
}

pub(super) fn resolve_dev_preset_ref(project_dir: &Path, cfg: &TakoToml) -> Result<String, String> {
    let runtime = resolve_local_build_adapter(project_dir, cfg)?;
    if let Some(preset_ref) = cfg
        .preset
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return qualify_runtime_local_preset_ref(runtime, preset_ref);
    }
    if runtime == BuildAdapter::Unknown {
        if project_dir.join("package.json").is_file() {
            return Err("Set `dev` in tako.toml or pass an explicit command such as `tako dev -- node server.js`.".to_string());
        }
        return Err(unknown_runtime_dev_command_hint());
    }
    Ok(runtime.default_preset().to_string())
}

fn unknown_runtime_dev_command_hint() -> String {
    "Cannot determine a dev command because the runtime is unknown. Pass one after `tako dev --` (for example `tako dev -- cargo run`), or set `dev` in tako.toml."
        .to_string()
}

fn resolve_runtime_default_dev_command(
    runtime_adapter: BuildAdapter,
    project_dir: &Path,
    main: &str,
) -> Result<Vec<String>, String> {
    let Some(runtime_def) = tako_runtime::runtime_def_for(runtime_adapter.id(), Some(project_dir))
    else {
        return Err(unknown_runtime_dev_command_hint());
    };
    if runtime_def.preset.dev.is_empty() {
        return Err(format!(
            "Runtime '{}' does not define a default `dev` command.",
            runtime_adapter.id()
        ));
    }
    Ok(runtime_def
        .preset
        .dev
        .iter()
        .map(|arg| {
            if arg == "{main}" {
                main.to_string()
            } else {
                arg.clone()
            }
        })
        .collect())
}

/// Build the command that spawns the workflow worker subprocess in dev.
/// Returns `None` when the project has no configured worker entrypoint
/// for the selected runtime.
///
/// The worker entrypoint path mirrors production: it lives in the linked
/// SDK under `node_modules/tako.sh/dist/entrypoints/{runtime}-worker.mjs`.
/// The worker takes no CLI args — it reads `TAKO_APP_NAME` and
/// `TAKO_INTERNAL_SOCKET` from env.
pub(super) fn resolve_dev_worker_command(
    project_dir: &Path,
    app_root: &str,
    runtime_adapter: BuildAdapter,
) -> Option<Vec<String>> {
    if !crate::build::js::js_app_root_dir(project_dir, app_root)
        .join("workflows")
        .is_dir()
    {
        return match runtime_adapter {
            BuildAdapter::Go if project_dir.join("cmd/worker/main.go").is_file() => Some(vec![
                "go".to_string(),
                "run".to_string(),
                "./cmd/worker".to_string(),
            ]),
            _ => None,
        };
    }
    match runtime_adapter {
        BuildAdapter::Bun | BuildAdapter::Node => {
            let mut cmd = vec![runtime_adapter.id().to_string()];
            if runtime_adapter == BuildAdapter::Bun {
                cmd.push("run".into());
            }
            cmd.push(tako_runtime::js_sdk_entrypoint(
                Some(project_dir),
                runtime_adapter.id(),
                "worker",
            ));
            Some(cmd)
        }
        BuildAdapter::Go if project_dir.join("cmd/worker/main.go").is_file() => Some(vec![
            "go".to_string(),
            "run".to_string(),
            "./cmd/worker".to_string(),
        ]),
        BuildAdapter::Go => None,
        BuildAdapter::Rust | BuildAdapter::Unknown => None,
    }
}

pub(super) fn has_explicit_dev_preset(cfg: &TakoToml) -> bool {
    cfg.preset
        .as_deref()
        .map(str::trim)
        .is_some_and(|preset| !preset.is_empty())
}

/// An explicit dev command can run a runtime Tako cannot detect, such as a
/// Rust binary, without a build preset. The dev server still supplies the
/// runtime contract (`HOST`, `PORT`, app variables, SDK metadata and the readiness pipe).
pub(super) fn uses_explicit_command_without_runtime_preset(
    project_dir: &Path,
    cfg: &TakoToml,
    command_override: Option<&[String]>,
) -> Result<bool, String> {
    let explicit_command =
        command_override.is_some_and(|cmd| !cmd.is_empty()) || !cfg.dev.is_empty();
    if !explicit_command
        || has_explicit_dev_preset(cfg)
        || cfg
            .runtime
            .as_deref()
            .is_some_and(|runtime| !runtime.trim().is_empty())
    {
        return Ok(false);
    }
    // An explicit command owns local startup for a supplied production
    // image. An ancestor workspace lockfile must not inject a Bun preset.
    if cfg.container.is_some() || cfg.image.is_some() {
        return Ok(true);
    }
    Ok(resolve_local_build_adapter(project_dir, cfg)? == BuildAdapter::Unknown)
}

/// Resolve the entrypoint used by `{main}` in an explicit dev command. A
/// command that does not reference `{main}` may omit `main` entirely.
pub(super) fn resolve_explicit_dev_main(
    project_dir: &Path,
    cfg: &TakoToml,
    command_override: Option<&[String]>,
) -> Result<String, String> {
    let command = command_override
        .filter(|command| !command.is_empty())
        .or_else(|| (!cfg.dev.is_empty()).then_some(cfg.dev.as_slice()));
    let uses_main = command.is_some_and(|args| args.iter().any(|arg| arg == "{main}"));
    if cfg.main.is_some() || uses_main {
        return crate::commands::deploy::resolve_deploy_main(
            project_dir,
            BuildAdapter::Unknown,
            cfg,
            None,
        );
    }
    Ok(String::new())
}

// Next's own dev server doesn't speak the SDK readiness protocol. Give
// the SDK a fetch handler that manages it, just like the production adapter.
fn nextjs_dev_entry(project_dir: &Path) -> std::io::Result<String> {
    let path = project_dir.join(".tako/nextjs-dev.ts");
    crate::build::schemas::write_generated_in(project_dir, &path, include_str!("nextjs-dev.ts"))?;
    Ok(path.to_string_lossy().into_owned())
}

pub(super) fn resolve_dev_run_command(
    cfg: &TakoToml,
    preset: &BuildPreset,
    main: &str,
    runtime_adapter: BuildAdapter,
    _explicit_preset: bool,
    project_dir: &Path,
    command_override: Option<&[String]>,
) -> Result<Vec<String>, String> {
    let dev_main = if runtime_adapter == BuildAdapter::Rust || Path::new(main).is_absolute() {
        main.to_string()
    } else {
        project_dir.join(main).to_string_lossy().to_string()
    };

    let raw = if let Some(command_override) = command_override.filter(|cmd| !cmd.is_empty()) {
        command_override.to_vec()
    } else if !cfg.dev.is_empty() {
        cfg.dev.clone()
    } else if runtime_adapter == BuildAdapter::Node && crate::build::is_nextjs_preset(&preset.name)
    {
        let entry = nextjs_dev_entry(project_dir)
            .map_err(|error| format!("Failed to write the Next.js dev entrypoint: {error}"))?;
        return resolve_runtime_default_dev_command(runtime_adapter, project_dir, &entry);
    } else if let Some(runtime_dev) = preset
        .runtime_overrides
        .get(runtime_adapter.id())
        .map(|override_def| &override_def.dev)
        .filter(|dev| !dev.is_empty())
    {
        runtime_dev.clone()
    } else if !preset.dev.is_empty() {
        preset.dev.clone()
    } else {
        let mut command =
            resolve_runtime_default_dev_command(runtime_adapter, project_dir, &dev_main)?;
        if runtime_adapter == BuildAdapter::Rust && !dev_main.is_empty() {
            command.extend(["--bin".to_string(), dev_main]);
        }
        return Ok(command);
    };

    Ok(raw
        .iter()
        .map(|arg| {
            if arg == "{main}" {
                dev_main.clone()
            } else {
                arg.clone()
            }
        })
        .collect())
}

pub(super) fn readiness_failure_hint_for_dev_command(command: &[String]) -> Option<String> {
    if !command_invokes_vite_dev(command) {
        return None;
    }

    Some(
        "Vite started without Tako readiness. Add the `tako.sh/vite` plugin to vite.config.ts so Tako can configure allowed hosts and receive the bound port on fd 4."
            .to_string(),
    )
}

fn command_invokes_vite_dev(command: &[String]) -> bool {
    let has_vite = command.iter().any(|arg| {
        Path::new(arg)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name == "vite")
            .unwrap_or(arg == "vite")
    });
    let has_dev = command.len() == 1 || command.iter().any(|arg| arg == "dev" || arg == "--host");
    has_vite && has_dev
}

pub(super) fn infer_preset_name_from_ref(preset_ref: &str) -> String {
    match parse_preset_reference(preset_ref) {
        Ok(PresetReference::OfficialAlias { name, .. }) => name,
        Err(_) => "preset".to_string(),
    }
}

pub(super) fn dev_startup_lines(
    verbose: bool,
    app_name: &str,
    runtime_name: &str,
    entry_point: &Path,
    url: &str,
) -> Vec<String> {
    let mut lines = Vec::new();

    if verbose {
        lines.push("Tako Dev Server".to_string());
        lines.push("───────────────────────────────────────".to_string());
        lines.push(format!("App:     {}", app_name));
        lines.push(format!("Runtime: {}", runtime_name));
        lines.push(format!("Entry:   {}", entry_point.display()));
        lines.push(format!("URL:     {}", url));
        lines.push("───────────────────────────────────────".to_string());
    } else {
        lines.push(url.to_string());
    }

    lines
}

pub(super) fn dev_url(domain: &str, public_port: u16) -> String {
    if public_port == 443 {
        format!("https://{}/", domain)
    } else {
        format!("https://{}:{}/", domain, public_port)
    }
}

pub(super) fn preferred_public_url(
    domain: &str,
    daemon_url: &str,
    listen_port: u16,
    display_port: u16,
) -> String {
    if display_port != listen_port || daemon_url.is_empty() {
        dev_url(domain, display_port)
    } else {
        daemon_url.to_string()
    }
}
