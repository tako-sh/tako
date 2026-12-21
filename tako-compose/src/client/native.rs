//! Build Compose service images with the native `tako-builder` instead of
//! Docker Compose + Buildx Bake. Only production build inputs are resolved;
//! runtime environment interpolation stays untouched for the server.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use tako_builder::BuildError;

use super::inputs;

/// Normalized build inputs for one Compose service. Equal specs share one image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct NativeBuildSpec {
    context: PathBuf,
    dockerfile: Option<PathBuf>,
    dockerfile_inline: Option<String>,
    args: BTreeMap<String, String>,
    target: Option<String>,
    labels: BTreeMap<String, String>,
    named_contexts: BTreeMap<String, PathBuf>,
    service_contexts: BTreeMap<String, String>,
    secrets: BTreeMap<String, PathBuf>,
    no_cache: bool,
    pull: bool,
}

struct NativePlan {
    groups: Vec<(NativeBuildSpec, Vec<String>)>,
    order: Vec<usize>,
    referenced_targets: BTreeSet<String>,
}

fn prepare_native_plan(
    project_dir: &Path,
    source_root: &Path,
    attempt: &tempfile::TempDir,
    build: &Value,
    platforms: &[String],
    vars: &BTreeMap<String, String>,
) -> tako_builder::Result<NativePlan> {
    let mut interpolation_vars = vars.clone();
    for key in [
        "PATH",
        "HOME",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if !interpolation_vars.contains_key(key)
            && let Ok(value) = std::env::var(key)
        {
            interpolation_vars.insert(key.to_string(), value);
        }
    }
    let snapshot_root = attempt.path().join("workspace");
    let project = inputs::stage(build, project_dir, source_root, &snapshot_root)?;
    let project = project
        .canonicalize()
        .map_err(|e| format!("Compose staged project: {e}"))?;
    let snapshot_root = snapshot_root
        .canonicalize()
        .map_err(|e| format!("Compose staged workspace: {e}"))?;

    let services = build["services"]
        .as_object()
        .ok_or("Compose build model has no services")?;
    let mut specs = BTreeMap::new();
    for (name, service) in services {
        for platform in platforms {
            validate_platform(name, service, platform)?;
        }
        let build_value = service
            .get("build")
            .ok_or_else(|| format!("Compose service '{name}' has no build configuration"))?;
        if build_value.get("shm_size").is_some() {
            return Err(BuildError::unsupported(format!(
                "Compose service '{name}' requires Docker for build.shm_size"
            )));
        }
        let spec = normalize_build(
            name,
            build_value,
            build,
            &project,
            &snapshot_root,
            &interpolation_vars,
        )?;
        specs.insert(name.clone(), spec);
    }

    let mut dependent = BTreeSet::new();
    let mut referenced_targets = BTreeSet::new();
    for (name, spec) in &specs {
        for target in spec.service_contexts.values() {
            if target == name {
                return Err(BuildError::new(format!(
                    "Compose service '{name}' cannot use itself as a build context"
                )));
            }
            if !specs.contains_key(target) {
                return Err(BuildError::new(format!(
                    "Compose service '{name}' references service '{target}' as a build context, but '{target}' has no build configuration"
                )));
            }
            dependent.insert(name.clone());
            dependent.insert(target.clone());
            referenced_targets.insert(target.clone());
        }
    }

    // Group identical builds while preserving deterministic service order.
    let mut groups: Vec<(NativeBuildSpec, Vec<String>)> = Vec::new();
    let mut keyed: BTreeMap<String, usize> = BTreeMap::new();
    for (name, spec) in specs {
        let key = if spec.no_cache || dependent.contains(&name) {
            format!("unique:{name}")
        } else {
            serde_json::to_string(&spec).map_err(|e| e.to_string())?
        };
        if let Some(index) = keyed.get(&key) {
            groups[*index].1.push(name);
        } else {
            keyed.insert(key, groups.len());
            groups.push((spec, vec![name]));
        }
    }
    let mut membership: BTreeMap<String, usize> = BTreeMap::new();
    for (index, (_, names)) in groups.iter().enumerate() {
        for name in names {
            membership.insert(name.clone(), index);
        }
    }
    let mut dependencies: Vec<Vec<usize>> = vec![Vec::new(); groups.len()];
    for (index, (spec, _)) in groups.iter().enumerate() {
        for target in spec.service_contexts.values() {
            let dep = *membership
                .get(target)
                .ok_or_else(|| format!("Unknown build context service '{target}'"))?;
            if dep == index {
                return Err("Compose build context dependency cycle".into());
            }
            if !dependencies[index].contains(&dep) {
                dependencies[index].push(dep);
            }
        }
    }
    let mut order = Vec::with_capacity(groups.len());
    let mut visit_state = vec![0u8; groups.len()];
    for index in 0..groups.len() {
        visit_group(index, &dependencies, &mut visit_state, &mut order)?;
    }
    Ok(NativePlan {
        groups,
        order,
        referenced_targets,
    })
}

fn build_group_options(
    spec: &NativeBuildSpec,
    platform: &tako_builder::Platform,
    named_contexts: BTreeMap<String, PathBuf>,
) -> tako_builder::BuildOptions {
    let mut options = tako_builder::BuildOptions::new(&spec.context);
    options.platform = platform.clone();
    options.capture_output = true;
    options.target = spec.target.clone();
    options.build_args = spec.args.clone();
    options.no_cache = spec.no_cache;
    options.pull = spec.pull;
    options.labels = spec.labels.clone();
    options.named_contexts = named_contexts;
    options.secrets = spec.secrets.clone();
    options
}

fn write_inline_dockerfile(
    platform_dir: &Path,
    name: &str,
    spec: &NativeBuildSpec,
) -> Result<Option<PathBuf>, String> {
    match (&spec.dockerfile_inline, &spec.dockerfile) {
        (Some(inline), None) => {
            std::fs::create_dir_all(platform_dir).map_err(|e| e.to_string())?;
            let path = platform_dir.join(format!("dockerfile-inline-{name}"));
            std::fs::write(&path, inline).map_err(|e| format!("Write inline Dockerfile: {e}"))?;
            Ok(Some(path))
        }
        (None, Some(path)) => Ok(Some(path.clone())),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => {
            Err("Compose service build cannot set both dockerfile and dockerfile_inline".into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn package_native_compose(
    project_dir: &Path,
    source_root: &Path,
    attempt: &tempfile::TempDir,
    build: &Value,
    runtime: &mut Value,
    platform: &str,
    vars: &BTreeMap<String, String>,
    staging: &Path,
) -> tako_builder::Result<()> {
    let platforms = [platform.to_string()];
    let plan = prepare_native_plan(project_dir, source_root, attempt, build, &platforms, vars)?;
    let target_platform =
        tako_builder::Platform::parse(platform).map_err(|e| format!("Build platform: {e}"))?;
    let parallel = plan.order.len() > 1
        && plan
            .groups
            .iter()
            .all(|(spec, _)| spec.service_contexts.is_empty());
    if parallel {
        let mut tasks = tokio::task::JoinSet::new();
        for index in plan.order.clone() {
            let (spec, names) = &plan.groups[index];
            let representative = names.first().cloned().unwrap_or_default();
            let mut options =
                build_group_options(spec, &target_platform, spec.named_contexts.clone());
            options.dockerfile = write_inline_dockerfile(attempt.path(), &index.to_string(), spec)
                .map_err(|e| format!("Compose service '{representative}': {e}"))?;
            tasks.spawn(async move {
                let image = tako_builder::build(options)
                    .await
                    .map_err(|e| e.context(format!("Build Compose service '{representative}'")))?;
                Ok::<_, BuildError>((index, image))
            });
        }
        let mut built = Vec::new();
        let mut failure = None;
        while let Some(joined) = tasks.join_next().await {
            let error = match joined {
                Ok(Ok(result)) => {
                    built.push(result);
                    continue;
                }
                Ok(Err(error)) => error,
                Err(error) => BuildError::new(format!("Build Compose services: {error}")),
            };
            // An unsupported feature in one service must never mask a real failure in another.
            if failure.as_ref().is_none_or(BuildError::is_unsupported) {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        let mut by_index: BTreeMap<usize, tako_builder::BuiltImage> = built.into_iter().collect();
        for index in plan.order.clone() {
            let image = by_index
                .remove(&index)
                .ok_or_else(|| "Missing Compose service build output".to_string())?;
            let (_, names) = &plan.groups[index];
            let representative = names.first().cloned().unwrap_or_default();
            let hex = image
                .config_hex()
                .map_err(|e| e.context(format!("Build Compose service '{representative}'")))?
                .to_string();
            tako_builder::export_tako_bundle(&image, staging)
                .map_err(|e| format!("Package Compose service '{representative}': {e}"))?;
            let reference = format!("tako-bundle/{hex}:release");
            for service in names {
                runtime["services"][service]["image"] = Value::String(reference.clone());
                if runtime["services"][service].get("platform").is_some() {
                    runtime["services"][service]["platform"] = Value::String(platform.to_string());
                }
            }
        }
        return Ok(());
    }
    let mut service_roots: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut service_bases: BTreeMap<String, tako_builder::NamedBaseImage> = BTreeMap::new();
    // Named bases contain only descriptors. Keep their backing store leased
    // until all dependent services have finished reading those layers.
    let mut base_stores = Vec::new();
    for index in plan.order {
        let (spec, names) = &plan.groups[index];
        let representative = names.first().cloned().unwrap_or_default();
        let mut named_contexts = spec.named_contexts.clone();
        let mut named_bases = BTreeMap::new();
        for (context_name, target_service) in &spec.service_contexts {
            let root = service_roots.get(target_service).ok_or_else(|| {
                format!(
                    "Compose service '{representative}' context service '{target_service}' has not been built"
                )
            })?;
            named_contexts.insert(context_name.clone(), root.clone());
            if let Some(base) = service_bases.get(target_service) {
                named_bases.insert(context_name.clone(), base.clone());
            }
        }
        let mut options = build_group_options(spec, &target_platform, named_contexts);
        options.named_context_bases = named_bases;
        options.dockerfile = write_inline_dockerfile(attempt.path(), &index.to_string(), spec)
            .map_err(|e| format!("Compose service '{representative}': {e}"))?;
        let image = tako_builder::build(options)
            .await
            .map_err(|e| e.context(format!("Build Compose service '{representative}'")))?;
        let hex = image
            .config_hex()
            .map_err(|e| e.context(format!("Build Compose service '{representative}'")))?
            .to_string();
        tako_builder::export_tako_bundle(&image, staging)
            .map_err(|e| format!("Package Compose service '{representative}': {e}"))?;
        if names
            .iter()
            .any(|name| plan.referenced_targets.contains(name))
        {
            let dest = attempt.path().join(format!("service-context-{index}"));
            image.materialize_rootfs(&dest).map_err(|e| {
                format!("Materialize Compose service '{representative}' build context: {e}")
            })?;
            base_stores.push(image.store.clone());
            let base = tako_builder::NamedBaseImage {
                config: image.config.clone(),
                layers: image.layers.clone(),
            };
            for name in names {
                service_roots.insert(name.clone(), dest.clone());
                service_bases.insert(name.clone(), base.clone());
            }
        }
        let reference = format!("tako-bundle/{hex}:release");
        for service in names {
            runtime["services"][service]["image"] = Value::String(reference.clone());
            if runtime["services"][service].get("platform").is_some() {
                runtime["services"][service]["platform"] = Value::String(platform.to_string());
            }
        }
    }
    Ok(())
}

pub(super) async fn push_native_compose(
    project_dir: &Path,
    source_root: &Path,
    build: &Value,
    services: &BTreeMap<String, String>,
    vars: &BTreeMap<String, String>,
    platforms: &[String],
    repository: &str,
) -> tako_builder::Result<BTreeMap<String, String>> {
    let (base, tag) = repository
        .rsplit_once(':')
        .filter(|(name, tag)| !name.is_empty() && !tag.is_empty() && !tag.contains('/'))
        .ok_or("Specify a tagged repository for --push")?;
    for service in services.keys() {
        if service != &service.to_ascii_lowercase() {
            return Err(BuildError::new(format!(
                "Compose service '{service}' must be lowercase to publish an image"
            )));
        }
    }
    if platforms.is_empty() {
        return Err("Select at least one target platform".into());
    }
    let attempt = tempfile::tempdir().map_err(|e| e.to_string())?;
    let plan = prepare_native_plan(project_dir, source_root, &attempt, build, platforms, vars)?;
    let mut images_by_service: BTreeMap<String, Vec<tako_builder::BuiltImage>> = services
        .keys()
        .map(|name| (name.clone(), Vec::new()))
        .collect();
    for (platform_index, platform) in platforms.iter().enumerate() {
        let target_platform =
            tako_builder::Platform::parse(platform).map_err(|e| format!("Build platform: {e}"))?;
        let platform_dir = attempt.path().join(format!("platform-{platform_index}"));
        std::fs::create_dir_all(&platform_dir).map_err(|e| e.to_string())?;
        let mut service_roots: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut service_bases: BTreeMap<String, tako_builder::NamedBaseImage> = BTreeMap::new();
        for index in plan.order.clone() {
            let (spec, names) = &plan.groups[index];
            let representative = names.first().cloned().unwrap_or_default();
            let mut named_contexts = spec.named_contexts.clone();
            let mut named_bases = BTreeMap::new();
            for (context_name, target_service) in &spec.service_contexts {
                let root = service_roots.get(target_service).ok_or_else(|| {
                    format!(
                        "Compose service '{representative}' context service '{target_service}' has not been built"
                    )
                })?;
                named_contexts.insert(context_name.clone(), root.clone());
                if let Some(base) = service_bases.get(target_service) {
                    named_bases.insert(context_name.clone(), base.clone());
                }
            }
            let mut options = build_group_options(spec, &target_platform, named_contexts);
            options.named_context_bases = named_bases;
            options.dockerfile = write_inline_dockerfile(&platform_dir, &index.to_string(), spec)
                .map_err(|e| format!("Compose service '{representative}': {e}"))?;
            let image = tako_builder::build(options)
                .await
                .map_err(|e| e.context(format!("Build Compose service '{representative}'")))?;
            if names
                .iter()
                .any(|name| plan.referenced_targets.contains(name))
            {
                let dest = platform_dir.join(format!("service-context-{index}"));
                image.materialize_rootfs(&dest).map_err(|e| {
                    format!("Materialize Compose service '{representative}' build context: {e}")
                })?;
                let base = tako_builder::NamedBaseImage {
                    config: image.config.clone(),
                    layers: image.layers.clone(),
                };
                for name in names {
                    service_roots.insert(name.clone(), dest.clone());
                    service_bases.insert(name.clone(), base.clone());
                }
            }
            for name in names {
                images_by_service
                    .get_mut(name)
                    .ok_or_else(|| format!("Unexpected Compose build service '{name}'"))?
                    .push(image.clone());
            }
        }
    }
    // All native builds have finished. Publication failures are terminal, even
    // if a registry response describes an unsupported feature.
    let mut published = BTreeMap::<String, String>::new();
    for service in services.keys() {
        let images = images_by_service.remove(service).unwrap_or_default();
        if images.is_empty() {
            return Err(BuildError::new(format!(
                "No images were built for Compose service '{service}'"
            )));
        }
        let name = format!("{base}-{service}");
        let publish_failed = |error: BuildError| {
            let mut message = format!("Publish {name}:{tag}: {error}");
            for (service, reference) in &published {
                message.push_str(&format!("\nAlready published {service}: {reference}"));
            }
            BuildError::new(message)
        };
        let reference =
            tako_builder::ImageRef::parse(&format!("{name}:{tag}")).map_err(publish_failed)?;
        let digest = tako_builder::push_images(&images, &reference)
            .await
            .map_err(publish_failed)?;
        published.insert(service.clone(), format!("{name}@{digest}"));
    }
    Ok(published)
}
fn visit_group(
    index: usize,
    dependencies: &[Vec<usize>],
    state: &mut [u8],
    order: &mut Vec<usize>,
) -> Result<(), String> {
    match state[index] {
        2 => return Ok(()),
        1 => return Err("Compose build context dependency cycle".into()),
        _ => {}
    }
    state[index] = 1;
    for &dependency in &dependencies[index] {
        visit_group(dependency, dependencies, state, order)?;
    }
    state[index] = 2;
    order.push(index);
    Ok(())
}

fn validate_platform(service: &str, definition: &Value, target: &str) -> Result<(), String> {
    let compatible = |platform: &str| {
        platform == target
            || (target == "linux/arm64" && platform == "linux/arm64/v8")
            || (target == "linux/amd64" && platform == "linux/amd64/v1")
    };
    if let Some(declared) = definition.get("platform").and_then(Value::as_str)
        && !compatible(declared)
    {
        return Err(format!(
            "Compose service '{service}' declares platform '{declared}', but its deployment target is '{target}'"
        ));
    }
    if let Some(platforms) = definition
        .get("build")
        .and_then(|build| build.get("platforms"))
        .and_then(Value::as_array)
        && !platforms.is_empty()
        && !platforms.iter().filter_map(Value::as_str).any(compatible)
    {
        return Err(format!(
            "Compose service '{service}' build platforms do not include '{target}'"
        ));
    }
    Ok(())
}

fn normalize_build(
    service: &str,
    raw: &Value,
    build: &Value,
    project: &Path,
    root: &Path,
    vars: &BTreeMap<String, String>,
) -> Result<NativeBuildSpec, String> {
    let empty = serde_json::Map::new();
    let raw_map: &serde_json::Map<String, Value> = match raw {
        Value::String(_) => &empty,
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "Compose service '{service}' build must be a path or mapping"
            ));
        }
    };
    let context_raw = match raw {
        Value::String(context) => context.clone(),
        _ => raw_map
            .get("context")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_string(),
    };
    let context = resolve_local_path(&context_raw, project, root)
        .map_err(|e| format!("Compose service '{service}' build.context: {e}"))?;
    if !context.is_dir() {
        return Err(format!(
            "Compose service '{service}' build.context is not a directory"
        ));
    }
    for key in raw_map.keys() {
        if !matches!(
            key.as_str(),
            "context"
                | "dockerfile"
                | "dockerfile_inline"
                | "args"
                | "target"
                | "platforms"
                | "no_cache"
                | "pull"
                | "labels"
                | "additional_contexts"
                | "secrets"
                | "shm_size"
        ) {
            return Err(format!(
                "Compose service '{service}' build.{key} is not supported in production"
            ));
        }
    }
    let inline = raw_map.get("dockerfile_inline");
    let dockerfile_raw = raw_map.get("dockerfile");
    let (dockerfile_inline, dockerfile) = match (inline, dockerfile_raw) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "Compose service '{service}' cannot set both dockerfile and dockerfile_inline"
            ));
        }
        (Some(value), None) => {
            let text = value.as_str().ok_or_else(|| {
                format!("Compose service '{service}' build.dockerfile_inline must be a string")
            })?;
            (Some(interpolate(text, vars)?), None)
        }
        (None, _) => {
            let raw = dockerfile_raw
                .and_then(Value::as_str)
                .unwrap_or("Dockerfile");
            let path = resolve_local_path(raw, &context, root)
                .map_err(|e| format!("Compose service '{service}' build.dockerfile: {e}"))?;
            if !path.is_file() {
                return Err(format!(
                    "Compose service '{service}' Dockerfile is not a regular file: {}",
                    path.display()
                ));
            }
            (None, Some(path))
        }
    };
    let args = parse_key_values(raw_map.get("args"), vars)
        .map_err(|e| format!("Compose service '{service}' build.args: {e}"))?;
    let labels = parse_key_values(raw_map.get("labels"), vars)
        .map_err(|e| format!("Compose service '{service}' build.labels: {e}"))?;
    let target = match raw_map.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(interpolate(value, vars)?),
        Some(_) => {
            return Err(format!(
                "Compose service '{service}' build.target must be a string"
            ));
        }
    };
    let no_cache = optional_bool(raw_map, "no_cache", service)?;
    let pull = optional_bool(raw_map, "pull", service)?;
    let (named_contexts, service_contexts) =
        parse_additional_contexts(service, raw_map.get("additional_contexts"), project, root)?;
    let secrets = parse_build_secrets(service, raw_map.get("secrets"), build, project, root, vars)?;
    Ok(NativeBuildSpec {
        context,
        dockerfile,
        dockerfile_inline,
        args,
        target,
        labels,
        named_contexts,
        service_contexts,
        secrets,
        no_cache,
        pull,
    })
}

fn optional_bool(
    map: &serde_json::Map<String, Value>,
    key: &str,
    service: &str,
) -> Result<bool, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!(
            "Compose service '{service}' build.{key} must be a boolean"
        )),
    }
}

fn parse_key_values(
    raw: Option<&Value>,
    vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else {
        return Ok(out);
    };
    match raw {
        Value::Null => Ok(out),
        Value::Object(map) => {
            for (key, value) in map {
                if key.is_empty() {
                    return Err("empty key".into());
                }
                let value = match value {
                    Value::Null => {
                        if let Some(value) = vars.get(key) {
                            value.clone()
                        } else {
                            // Compose treats a null build arg as unset; skip it.
                            continue;
                        }
                    }
                    Value::String(value) => interpolate(value, vars)?,
                    Value::Bool(value) => value.to_string(),
                    Value::Number(value) => value.to_string(),
                    _ => return Err(format!("value for '{key}' must be a string")),
                };
                out.insert(key.clone(), value);
            }
            Ok(out)
        }
        Value::Array(items) => {
            for item in items {
                let text = item.as_str().ok_or("list entries must be strings")?;
                let text = interpolate(text, vars)?;
                if let Some((key, value)) = text.split_once('=') {
                    if key.is_empty() {
                        return Err("empty key".into());
                    }
                    out.insert(key.to_string(), value.to_string());
                } else if !text.is_empty() {
                    if let Some(value) = vars.get(&text) {
                        out.insert(text.clone(), value.clone());
                    }
                }
            }
            Ok(out)
        }
        _ => Err("expected a mapping or list".into()),
    }
}

fn parse_additional_contexts(
    service: &str,
    raw: Option<&Value>,
    project: &Path,
    root: &Path,
) -> Result<(BTreeMap<String, PathBuf>, BTreeMap<String, String>), String> {
    let mut out = BTreeMap::new();
    let mut services = BTreeMap::new();
    let Some(raw) = raw else {
        return Ok((out, services));
    };
    if raw.is_null() {
        return Ok((out, services));
    }
    let entries: Vec<(String, String)> = match raw {
        Value::Object(map) => {
            let mut entries = Vec::new();
            for (name, value) in map {
                let value = value.as_str().ok_or_else(|| {
                    format!(
                        "Compose service '{service}' additional context '{name}' must be a string"
                    )
                })?;
                entries.push((name.clone(), value.to_string()));
            }
            entries
        }
        Value::Array(items) => {
            let mut entries = Vec::new();
            for item in items {
                let text = item.as_str().ok_or_else(|| {
                    format!(
                        "Compose service '{service}' additional_contexts entries must be strings"
                    )
                })?;
                let (name, value) = text.split_once('=').ok_or_else(|| {
                    format!("Compose service '{service}' additional_contexts entry '{text}' must be name=value")
                })?;
                entries.push((name.to_string(), value.to_string()));
            }
            entries
        }
        _ => {
            return Err(format!(
                "Compose service '{service}' build.additional_contexts must be a mapping or list"
            ));
        }
    };
    for (name, value) in entries {
        if name.is_empty() || name.contains(['/', '\\', '=']) {
            return Err(format!(
                "Compose service '{service}' has invalid additional context name '{name}'"
            ));
        }
        if let Some(target) = value.strip_prefix("service:") {
            if target.is_empty() {
                return Err(format!(
                    "Compose service '{service}' additional context '{name}' has an empty service name"
                ));
            }
            services.insert(name, target.to_string());
            continue;
        }
        let path = resolve_local_path(&value, project, root)
            .map_err(|e| format!("Compose service '{service}' additional context '{name}': {e}"))?;
        if !path.is_dir() {
            return Err(format!(
                "Compose service '{service}' additional context '{name}' is not a directory"
            ));
        }
        out.insert(name, path);
    }
    Ok((out, services))
}

fn parse_build_secrets(
    service: &str,
    raw: Option<&Value>,
    build: &Value,
    project: &Path,
    root: &Path,
    vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else {
        return Ok(out);
    };
    if raw.is_null() {
        return Ok(out);
    }
    let items = raw
        .as_array()
        .ok_or_else(|| format!("Compose service '{service}' build.secrets must be a list"))?;
    for item in items {
        let (raw_name, raw_target) = match item {
            Value::String(name) => (name.clone(), None),
            Value::Object(map) => (
                map.get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        format!("Compose service '{service}' build.secrets entries need a source")
                    })?,
                map.get("target").and_then(Value::as_str),
            ),
            _ => {
                return Err(format!(
                    "Compose service '{service}' build.secrets entries must be names or mappings"
                ));
            }
        };
        let name = interpolate(&raw_name, vars)?;
        let target = raw_target
            .map(|value| interpolate(value, vars))
            .transpose()?;
        let definition = build
            .get("secrets")
            .and_then(|secrets| secrets.get(&name))
            .ok_or_else(|| {
                format!("Compose service '{service}' references unknown build secret '{name}'")
            })?;
        let file = definition
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "Compose build secret '{name}' requires a file source for the native builder"
                )
            })?;
        let path = resolve_local_path(file, project, root)
            .map_err(|e| format!("Compose build secret '{name}': {e}"))?;
        if !path.is_file() {
            return Err(format!(
                "Compose build secret '{name}' is not a regular file: {}",
                path.display()
            ));
        }
        let id = target.unwrap_or_else(|| name.clone());
        if id.is_empty() || id.contains('/') || id.contains('\0') {
            return Err(format!(
                "Compose build secret '{name}' has an invalid target id"
            ));
        }
        out.insert(id, path);
    }
    Ok(out)
}

fn resolve_local_path(raw: &str, base: &Path, root: &Path) -> Result<PathBuf, String> {
    if raw.is_empty()
        || Path::new(raw).is_absolute()
        || raw.contains(['$', '\\'])
        || raw.starts_with('~')
        || raw.contains("://")
    {
        return Err(format!(
            "expected a literal workspace-relative path, got '{raw}'"
        ));
    }
    let base = base.canonicalize().map_err(|e| e.to_string())?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut resolved = base;
    for part in Path::new(raw).components() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if resolved == root {
                    return Err(format!("'{raw}' is outside the workspace"));
                }
                resolved.pop();
            }
            _ => return Err(format!("'{raw}' is outside the workspace")),
        }
    }
    let canonical = resolved
        .canonicalize()
        .map_err(|e| format!("'{raw}': {e}"))?;
    if canonical != resolved {
        return Err(format!("'{raw}' follows a symbolic link"));
    }
    if !canonical.starts_with(&root) {
        return Err(format!("'{raw}' is outside the workspace"));
    }
    Ok(canonical)
}

/// Compose interpolation with `$$` as the escape for a literal dollar.
fn interpolate(input: &str, vars: &BTreeMap<String, String>) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            i += 1;
            if i >= bytes.len() {
                out.push('$');
                break;
            }
            if bytes[i] == b'$' {
                out.push('$');
                i += 1;
                continue;
            }
            if bytes[i] == b'{' {
                i += 1;
                let start = i;
                let mut depth = 1usize;
                while i < bytes.len() {
                    match bytes[i] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err("unterminated variable expansion".into());
                }
                let body = &input[start..i];
                i += 1;
                expand_braced(body, vars, &mut out)?;
                continue;
            }
            if bytes[i] == b'_' || bytes[i].is_ascii_alphabetic() {
                let start = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                let name = &input[start..i];
                if let Some(value) = vars.get(name) {
                    out.push_str(value);
                }
                continue;
            }
            out.push('$');
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && (bytes[i] & 0b1100_0000) == 0b1000_0000 {
            i += 1;
        }
        out.push_str(&input[start..i.min(input.len())]);
    }
    Ok(out)
}

fn expand_braced(
    body: &str,
    vars: &BTreeMap<String, String>,
    out: &mut String,
) -> Result<(), String> {
    let bytes = body.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() && (bytes[end] == b'_' || bytes[end].is_ascii_alphanumeric()) {
        end += 1;
    }
    let name = &body[..end];
    if name.is_empty() {
        return Err(format!("invalid variable expansion ${{{body}}}"));
    }
    let value = vars.get(name).map(String::as_str);
    if end == body.len() {
        if let Some(value) = value {
            out.push_str(value);
        }
        return Ok(());
    }
    let rest = &body[end..];
    let (op, word) = if let Some(word) = rest.strip_prefix(":-") {
        (":-", word)
    } else if let Some(word) = rest.strip_prefix(":?") {
        (":?", word)
    } else if let Some(word) = rest.strip_prefix(":+") {
        (":+", word)
    } else if let Some(word) = rest.strip_prefix('-') {
        ("-", word)
    } else if let Some(word) = rest.strip_prefix('?') {
        ("?", word)
    } else if let Some(word) = rest.strip_prefix('+') {
        ("+", word)
    } else {
        return Err(format!("unsupported variable expansion ${{{body}}}"));
    };
    let set = value.is_some_and(|value| !value.is_empty());
    let defined = value.is_some();
    match op {
        ":-" | "-" => {
            if if op == ":-" { !set } else { !defined } {
                out.push_str(&interpolate(word, vars)?);
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":?" | "?" => {
            if if op == ":?" { !set } else { !defined } {
                let message = interpolate(word, vars)?;
                return Err(format!(
                    "required variable {name} is missing a value{}",
                    if message.is_empty() {
                        String::new()
                    } else {
                        format!(": {message}")
                    }
                ));
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":+" | "+" => {
            if if op == ":+" { set } else { defined } {
                out.push_str(&interpolate(word, vars)?);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parallel_service_failure_takes_priority_over_an_unsupported_feature() {
        let project = tempfile::tempdir().unwrap();
        let attempt = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let build = serde_json::json!({"services": {
            "web": {"build": {"dockerfile_inline": "FROM scratch\nCOPY --link marker /marker\n"}},
            "api": {"build": {"dockerfile_inline": "FROM scratch\nONBUILD FROM scratch\n"}},
        }});
        let error = package_native_compose(
            project.path(),
            project.path(),
            &attempt,
            &build,
            &mut Value::Null,
            "linux/amd64",
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap_err();
        assert!(!error.is_unsupported(), "{error}");
        assert!(error.to_string().contains("service 'api'"), "{error}");
    }

    #[tokio::test]
    async fn publish_preserves_unsupported_features_before_any_push() {
        let project = tempfile::tempdir().unwrap();
        for spec in [
            serde_json::json!({"dockerfile_inline": "FROM scratch\nCOPY --link marker /marker\n"}),
            serde_json::json!({"dockerfile_inline": "FROM scratch\n", "shm_size": "1gb"}),
        ] {
            let build = serde_json::json!({"services": {"web": {"build": spec}}});
            let error = push_native_compose(
                project.path(),
                project.path(),
                &build,
                &BTreeMap::from([("web".to_string(), "unused".to_string())]),
                &BTreeMap::new(),
                &["linux/amd64".to_string()],
                "localhost:1/org/app:ci",
            )
            .await
            .unwrap_err();
            assert!(error.is_unsupported(), "{error}");
            assert!(error.to_string().contains("service 'web'"), "{error}");
        }
    }

    #[test]
    fn compose_interpolation_matches_defaults_errors_and_escapes() {
        let vars = BTreeMap::from([
            ("SET".to_string(), "value".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]);
        assert_eq!(
            interpolate(
                "${SET} $SET ${MISSING:-fallback} ${EMPTY:-empty} ${SET:+alt} $$literal",
                &vars
            )
            .unwrap(),
            "value value fallback empty alt $literal"
        );
        assert_eq!(interpolate("$$VAR", &vars).unwrap(), "$VAR");
        assert!(interpolate("${MISSING:?needed}", &vars).is_err());
        assert_eq!(
            interpolate("${EMPTY:?needed}", &vars)
                .unwrap_err()
                .contains("EMPTY"),
            true
        );
        assert_eq!(interpolate("${SET-default}", &vars).unwrap(), "value");
        assert_eq!(interpolate("${EMPTY-default}", &vars).unwrap(), "");
        assert_eq!(
            interpolate("${MISSING?needed}", &vars)
                .unwrap_err()
                .contains("MISSING"),
            true
        );
    }

    #[test]
    fn resolves_literal_workspace_paths_without_escape_or_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let project = root.join("app");
        std::fs::create_dir_all(project.join("extra")).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        assert_eq!(
            resolve_local_path("./extra", &project, &root).unwrap(),
            project.canonicalize().unwrap().join("extra")
        );
        assert_eq!(
            resolve_local_path("../shared", &project, &root).unwrap(),
            root.canonicalize().unwrap().join("shared")
        );
        assert!(resolve_local_path("../../escape", &project, &root).is_err());
        assert!(resolve_local_path("/absolute", &project, &root).is_err());
        assert!(resolve_local_path("$CTX", &project, &root).is_err());
        std::os::unix::fs::symlink(root.join("shared"), project.join("link")).unwrap();
        assert!(resolve_local_path("link", &project, &root).is_err());
    }

    #[test]
    fn parses_build_arg_and_label_forms_with_interpolation() {
        let vars = BTreeMap::from([("PROXY".to_string(), "http://proxy".to_string())]);
        let args = parse_key_values(
            Some(&serde_json::json!({
                "HTTP_PROXY": "${PROXY}",
                "EMPTY": "",
                "COUNT": 2,
                "FLAG": true,
                "UNSET": null
            })),
            &vars,
        )
        .unwrap();
        assert_eq!(args["HTTP_PROXY"], "http://proxy");
        assert_eq!(args["EMPTY"], "");
        assert_eq!(args["COUNT"], "2");
        assert_eq!(args["FLAG"], "true");
        assert!(!args.contains_key("UNSET"));
        let list = parse_key_values(
            Some(&serde_json::json!(["A=$$literal", "PROXY", "B=${PROXY}"])),
            &vars,
        )
        .unwrap();
        assert_eq!(list["A"], "$literal");
        assert_eq!(list["PROXY"], "http://proxy");
        assert_eq!(list["B"], "http://proxy");
    }
    #[test]
    fn validates_platform_for_string_builds_and_rejects_mismatches() {
        assert!(
            validate_platform("web", &serde_json::json!({"build": "."}), "linux/arm64").is_ok()
        );
        assert!(
            validate_platform(
                "web",
                &serde_json::json!({"build": {"platforms": ["linux/arm64"]}}),
                "linux/arm64"
            )
            .is_ok()
        );
        assert!(
            validate_platform(
                "web",
                &serde_json::json!({"build": {"platforms": ["linux/amd64"]}}),
                "linux/arm64"
            )
            .is_err()
        );
        assert!(
            validate_platform(
                "web",
                &serde_json::json!({"platform": "linux/amd64", "build": "."}),
                "linux/arm64"
            )
            .is_err()
        );
    }

    #[test]
    fn normalizes_string_build_and_relative_paths_from_staged_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project");
        std::fs::create_dir_all(project.join("extra")).unwrap();
        std::fs::write(project.join("Dockerfile"), "FROM scratch\n").unwrap();
        let vars = BTreeMap::new();
        let spec = normalize_build(
            "web",
            &serde_json::json!("."),
            &serde_json::json!({}),
            &project,
            root,
            &vars,
        )
        .unwrap();
        assert_eq!(spec.context, project.canonicalize().unwrap());
        assert_eq!(
            spec.dockerfile,
            Some(project.canonicalize().unwrap().join("Dockerfile"))
        );
        let spec = normalize_build(
            "web",
            &serde_json::json!({
                "context": ".",
                "dockerfile": "Dockerfile",
                "args": {"RAW": "prefix-$$LITERAL"},
                "labels": {"test": "$$value"},
                "additional_contexts": {"extra": "./extra", "base": "service:base"}
            }),
            &serde_json::json!({}),
            &project,
            root,
            &vars,
        )
        .unwrap();
        assert_eq!(spec.args["RAW"], "prefix-$LITERAL");
        assert_eq!(spec.labels["test"], "$value");
        assert_eq!(
            spec.named_contexts["extra"],
            project.canonicalize().unwrap().join("extra")
        );
        assert_eq!(spec.service_contexts["base"], "base");
    }
    #[test]
    fn normalizes_inline_dockerfile_with_interpolation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let vars = BTreeMap::from([("BASE".to_string(), "scratch".to_string())]);
        let spec = normalize_build(
            "web",
            &serde_json::json!({
                "context": ".",
                "dockerfile_inline": "FROM $BASE\nARG RAW=prefix-$$LITERAL\n"
            }),
            &serde_json::json!({}),
            &project,
            root,
            &vars,
        )
        .unwrap();
        assert!(spec.dockerfile.is_none());
        assert_eq!(
            spec.dockerfile_inline.as_deref(),
            Some("FROM scratch\nARG RAW=prefix-$LITERAL\n")
        );
    }
}
