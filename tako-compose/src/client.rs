//! Build target-specific service images on the deploy client. The template
//! retained by the server still owns its runtime variable and secret references.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tako_core::compose::ComposeConfig;

mod inputs;
mod native;
mod publish;
pub use publish::push_compose_images;

use crate::{config, digest, docker_command, image_bundle, process_output, validation};

/// Validate the release inputs, stage a filtered workspace and normalize only
/// for inspection. Keep the original template for `up` so Docker Compose never
/// interpolates an already-expanded value a second time.
pub async fn preview_model(
    project: &Path,
    source: &Path,
    config: &ComposeConfig,
    workspace: &Path,
    vars: &BTreeMap<String, String>,
    name: &str,
) -> Result<(std::path::PathBuf, Value, Value), String> {
    config.validate()?;
    if let Some(key) = vars.keys().find(|key| crate::reserved_client_variable(key)) {
        return Err(format!("'{key}' is reserved for the Compose client"));
    }
    let mut model = config::load_source(project, &config.file)?;
    if config::service_configs(&model)? != config.services {
        return Err("Compose settings changed during preview".into());
    }
    let (build, tags) = split_models(&mut model, "preview")?;
    validation::validate_source(&model, project, None)?;
    validation::validate_resources(&build, true, None)?;
    let directory = inputs::stage(&build, project, source, workspace)?;
    // Let Compose allocate project-scoped local tags. Neither the build nor
    // cleanup should touch the source project's (possibly published) tags.
    for service in tags.keys() {
        let target = model["services"][service].as_object_mut().unwrap();
        target.remove("image");
        target.remove("pull_policy");
        target.insert("build".into(), build["services"][service]["build"].clone());
    }
    if let Some(secrets) = build["secrets"].as_object() {
        if model["secrets"].is_null() {
            model["secrets"] = json!({});
        }
        model["secrets"]
            .as_object_mut()
            .ok_or("Invalid Compose secrets")?
            .extend(secrets.clone());
    }
    let client = BuildClient {
        project_dir: &directory,
        platform: "",
        vars,
    };
    let bytes = client
        .compose_with_project(&model, &["config", "--format", "json"], name)
        .await?;
    let normalized: Value =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid Compose preview model")?;
    validation::validate_tako_services(&normalized, config)?;
    validation::validate_resources(&normalized, false, None)?;
    for service in normalized["services"]
        .as_object()
        .ok_or("Compose has no services")?
        .values()
    {
        if service["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|mount| mount["type"] == "bind")
        {
            return Err(
                "Compose previews require named volumes or tmpfs instead of bind mounts".into(),
            );
        }
    }
    Ok((directory, model, normalized))
}

pub async fn package_compose_images(
    project_dir: &Path,
    source_root: &Path,
    config: &ComposeConfig,
    platform: &str,
    vars: &BTreeMap<String, String>,
    staging: &Path,
) -> Result<(), String> {
    package_compose_images_with_overrides(
        project_dir,
        source_root,
        config,
        platform,
        vars,
        staging,
        &BTreeMap::new(),
        false,
    )
    .await
}

fn apply_image_overrides(
    model: &mut Value,
    overrides: &BTreeMap<String, String>,
) -> Result<(), String> {
    for (name, reference) in overrides {
        let service = model["services"]
            .get_mut(name)
            .and_then(Value::as_object_mut)
            .ok_or_else(|| format!("Unknown Compose service '{name}'"))?;
        let image = tako_core::container::validate_registry_image(reference)?;
        if !image.rsplit_once("@sha256:").is_some_and(|(name, hash)| {
            !name.is_empty()
                && hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(format!(
                "Pin the image for service '{name}' by sha256 digest"
            ));
        }
        service.remove("build");
        service.insert("image".into(), json!(image));
    }
    Ok(())
}

// Check the complete launch model before publication and again after
// promotion. An existing service image must remain immutable across pulls.
fn validate_published_services(model: &Value, publishing_to: Option<&str>) -> Result<(), String> {
    let mut services = BTreeMap::new();
    for (name, service) in model["services"]
        .as_object()
        .ok_or("Compose has no services")?
    {
        let artifact = if service.get("build").is_some() {
            let repo = publishing_to.ok_or_else(|| format!(
                "No published image for Compose service '{name}'. Publish the current project before promoting it."
            ))?;
            // SHA-256 has a fixed width. Check names and the catalog budget
            // before starting any builds or publishing a partial group.
            let target = format!("{repo}-{name}");
            tako_builder::ImageRef::parse(&target)
                .map_err(|_| format!("Invalid registry repository for Compose service '{name}'"))?;
            tako_core::ReleaseArtifact::registry(&format!("{target}@sha256:{:064x}", 0))
                .ok_or_else(|| {
                    format!("Registry repository for Compose service '{name}' is too long")
                })?
        } else {
            service["image"].as_str().and_then(tako_core::ReleaseArtifact::registry)
                .ok_or_else(|| format!("Pin the image for Compose service '{name}' by sha256 digest before deploying through a registry"))?
        };
        services.insert(name.clone(), artifact);
    }
    if !(tako_core::ReleaseArtifact::Compose { services }).valid() {
        return Err(
            "The Compose service names or image references exceed release catalog limits".into(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn package_compose_images_with_overrides(
    project_dir: &Path,
    source_root: &Path,
    config: &ComposeConfig,
    platform: &str,
    vars: &BTreeMap<String, String>,
    staging: &Path,
    overrides: &BTreeMap<String, String>,
    require_published: bool,
) -> Result<(), String> {
    config.validate()?;
    let mut runtime = config::load_source(project_dir, &config.file)?;
    if config::service_configs(&runtime)? != config.services {
        return Err("Compose x-tako settings changed during deployment; deploy again".into());
    }
    apply_image_overrides(&mut runtime, overrides)?;
    if require_published {
        validate_published_services(&runtime, None)?;
    }
    // Concurrent deploys must never build to, export, or remove each other's tags.
    let attempt = tempfile::tempdir().map_err(|e| e.to_string())?;
    let tag_prefix = format!("tako-build-{}", digest(&attempt.path().to_string_lossy()));
    let (build, tags) = split_models(&mut runtime, &tag_prefix)?;
    let app = staging.join("app");
    std::fs::create_dir_all(&app).map_err(|e| e.to_string())?;
    validation::validate_source(&runtime, &app, None)?;

    if !tags.is_empty() {
        validation::validate_resources(&build, true, None)?;
        if let Some(key) = vars.keys().find(|key| crate::reserved_client_variable(key)) {
            return Err(format!("'{key}' is reserved for the Compose client"));
        }
        let builder = crate::BuilderChoice::select([platform])?;
        let mut native_error = None;
        if builder.uses_native() {
            match native::package_native_compose(
                project_dir,
                source_root,
                &attempt,
                &build,
                &mut runtime,
                platform,
                vars,
                staging,
            )
            .await
            {
                Ok(()) => {}
                Err(error) if builder.can_fallback(&error) => {
                    eprintln!(
                        "warning: native Compose builder does not support this stack; falling back to Docker: {error}"
                    );
                    let _ = std::fs::remove_dir_all(staging.join("images"));
                    let _ = std::fs::remove_dir_all(attempt.path().join("workspace"));
                    native_error = Some(error);
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        if !builder.uses_native() || native_error.is_some() {
            let docker_result: Result<(), String> = async {
                let project = inputs::stage(
                    &build,
                    project_dir,
                    source_root,
                    &attempt.path().join("workspace"),
                )?;
                let client = BuildClient {
                    project_dir: &project,
                    platform,
                    vars,
                };
                // Resolve only build inputs. A required variable in an app command or
                // environment belongs to the server, which may be its sole recipient.
                let normalized = client
                    .compose(&build, &["config", "--format", "json"])
                    .await?;
                let mut build: Value = serde_json::from_slice(&normalized)
                    .map_err(|_| "Docker Compose returned an invalid build model")?;
                select_platform(&mut build, &tags, platform)?;
                let groups = shared_builds(&mut build)?;
                image_bundle::check_export_support().await?;
                let result = async {
                    client.compose(&build, &["build"]).await?;
                    let mut exported = BTreeMap::new();
                    for (builder, services) in &groups {
                        let engine_id = image_bundle::local_image_id(&tags[builder]).await?;
                        let image = match exported.entry(engine_id) {
                            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::btree_map::Entry::Vacant(entry) => {
                                let id = image_bundle::export_image_by_id(
                                    entry.key(),
                                    platform,
                                    staging,
                                )
                                .await?;
                                let hash = image_bundle::validate_image_id(&id)?;
                                entry.insert(json!(format!("tako-bundle/{hash}:release")))
                            }
                        };
                        for service in services {
                            runtime["services"][service]["image"] = image.clone();
                            if runtime["services"][service].get("platform").is_some() {
                                runtime["services"][service]["platform"] = json!(platform);
                            }
                        }
                    }
                    Ok::<(), String>(())
                }
                .await;
                // A failed build can still have tagged services. Clean this attempt
                // on both success and failure without touching the user's image tags.
                let mut remove = docker_command();
                remove
                    .args(["image", "rm"])
                    .args(groups.keys().map(|name| &tags[name]));
                let _ = crate::engine_output(remove, Duration::from_secs(60)).await;
                result?;
                Ok(())
            }
            .await;
            if let Err(error) = docker_result {
                return Err(match native_error {
                    Some(native) => format!("{native}; Docker fallback failed: {error}"),
                    None => error,
                });
            }
        }
    }
    let path = app.join(&config.file);
    let parent = path.parent().ok_or("Invalid Compose file path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    if !parent
        .canonicalize()
        .map_err(|e| e.to_string())?
        .starts_with(app.canonicalize().map_err(|e| e.to_string())?)
    {
        return Err("Packaged Compose file must stay inside the app directory".into());
    }
    crate::write_private(
        &path,
        &serde_json::to_vec_pretty(&runtime).map_err(|e| e.to_string())?,
    )
}

// Keep only resources that services actually use. Anchors have already been
// expanded, so project-level x-* extension fields can be discarded as well.
fn resource_names(references: &Value) -> impl Iterator<Item = &str> {
    references.as_array().into_iter().flatten().filter_map(|r| {
        r.as_str()
            .or_else(|| r.get("source").and_then(Value::as_str))
    })
}

fn split_models(
    runtime: &mut Value,
    tag_prefix: &str,
) -> Result<(Value, BTreeMap<String, String>), String> {
    let mut build_services = Map::new();
    let mut tags = BTreeMap::new();
    let mut build_secrets = BTreeSet::new();
    let mut runtime_secrets = BTreeSet::new();
    let mut runtime_configs = BTreeSet::new();
    let services = runtime["services"]
        .as_object_mut()
        .ok_or("Compose has no services")?;
    for (name, definition) in services {
        let service = definition
            .as_object_mut()
            .ok_or("Compose service must be an object")?;
        service.retain(|key, _| !key.starts_with("x-") || key == "x-tako");
        if let Some(build) = service.remove("build") {
            let tag = format!("{tag_prefix}:{}", digest(name));
            build_secrets.extend(resource_names(&build["secrets"]).map(str::to_owned));
            let mut build_service = json!({"image": tag, "build": build});
            if let Some(platform) = service.get("platform") {
                build_service["platform"] = platform.clone();
            }
            build_services.insert(name.clone(), build_service);
            // The final image is set only after Docker successfully exports it.
            service.insert("image".into(), json!(tag));
            tags.insert(name.clone(), tag);
        } else if service
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(|image| image.starts_with("tako-bundle/"))
        {
            return Err(format!(
                "Compose service '{name}' uses a reserved Tako bundle image name"
            ));
        }
        if let Some(secrets) = service.get("secrets") {
            runtime_secrets.extend(resource_names(secrets).map(str::to_owned));
        }
        if let Some(configs) = service.get("configs") {
            runtime_configs.extend(resource_names(configs).map(str::to_owned));
        }
    }
    let mut build = json!({"services": build_services});
    if let Some(secrets) = runtime["secrets"].as_object() {
        let dynamic = build_secrets.iter().any(|name| name.contains('$'));
        let used: Map<_, _> = secrets
            .iter()
            .filter(|(k, _)| dynamic || build_secrets.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !used.is_empty() {
            build["secrets"] = Value::Object(used);
        }
    }
    for (key, names) in [("secrets", runtime_secrets), ("configs", runtime_configs)] {
        if let Some(resources) = runtime.get_mut(key).and_then(Value::as_object_mut) {
            // An interpolated resource name is selected on the server.
            if !names.iter().any(|name| name.contains('$')) {
                resources.retain(|name, _| names.contains(name));
            }
            if resources.is_empty() {
                runtime.as_object_mut().unwrap().remove(key);
            }
        }
    }
    runtime
        .as_object_mut()
        .unwrap()
        .retain(|key, _| !key.starts_with("x-"));
    Ok((build, tags))
}

fn select_platform(
    model: &mut Value,
    tags: &BTreeMap<String, String>,
    target: &str,
) -> Result<(), String> {
    for name in tags.keys() {
        let service = &mut model["services"][name];
        let compatible = |platform: &str| {
            platform == target
                || (target == "linux/arm64" && platform == "linux/arm64/v8")
                || (target == "linux/amd64" && platform == "linux/amd64/v1")
        };
        if let Some(declared) = service["platform"].as_str()
            && !compatible(declared)
        {
            return Err(format!(
                "Compose service '{name}' declares platform '{declared}', but its deployment target is '{target}'"
            ));
        }
        if let Some(platforms) = service["build"]["platforms"].as_array()
            && !platforms.is_empty()
            && !platforms.iter().filter_map(Value::as_str).any(compatible)
        {
            return Err(format!(
                "Compose service '{name}' build platforms do not include '{target}'"
            ));
        }
        service["platform"] = json!(target);
        service["build"]["platforms"] = json!([target]);
    }
    Ok(())
}

/// Compose labels every image with the name of the service that built it.
/// Use a single build for equal inputs, keeping the runtime services independent.
fn shared_builds(model: &mut Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    let services = model["services"]
        .as_object_mut()
        .ok_or("Compose has no services")?;
    // Named build contexts can use another service's image, including its
    // metadata. Preserve that graph exactly as Docker Compose normalized it.
    let mut dependent = BTreeSet::new();
    for (name, service) in services.iter() {
        let contexts = &service["build"]["additional_contexts"];
        let contexts = contexts
            .as_object()
            .into_iter()
            .flat_map(|map| map.values())
            .chain(contexts.as_array().into_iter().flatten());
        for context in contexts.filter_map(Value::as_str) {
            let source = context.split_once('=').map_or(context, |(_, value)| value);
            if let Some(other) = source.strip_prefix("service:") {
                dependent.insert(name.clone());
                dependent.insert(other.to_string());
            }
        }
    }
    let mut representatives = BTreeMap::new();
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    services.retain(|name, service| {
        let build = &service["build"];
        let representative = if dependent.contains(name) || build["no_cache"] == true {
            name
        } else {
            representatives
                .entry(build.to_string())
                .or_insert_with(|| name.clone())
        };
        groups
            .entry(representative.clone())
            .or_default()
            .push(name.clone());
        representative == name
    });
    Ok(groups)
}

struct BuildClient<'a> {
    project_dir: &'a Path,
    platform: &'a str,
    vars: &'a BTreeMap<String, String>,
}

impl BuildClient<'_> {
    async fn compose(&self, model: &Value, args: &[&str]) -> Result<Vec<u8>, String> {
        // Compose labels built images with the project name. An
        // attempt-specific name would change every image's identity.
        self.compose_with_project(model, args, "tako-build").await
    }

    async fn compose_with_project(
        &self,
        model: &Value,
        args: &[&str],
        project_name: &str,
    ) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(model).map_err(|e| e.to_string())?;
        let mut cmd = docker_command();
        if !self.platform.is_empty() {
            cmd.env("DOCKER_DEFAULT_PLATFORM", self.platform);
        }
        cmd.current_dir(self.project_dir)
            .envs(self.vars)
            .args([
                "compose",
                "--ansi",
                "never",
                "--project-name",
                project_name,
                "--project-directory",
            ])
            .arg(self.project_dir)
            .args(["--env-file", "/dev/null", "--file", "-"])
            .args(args)
            .kill_on_drop(true)
            .process_group(0)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped());
        let child = cmd.spawn().map_err(|e| {
            format!("Building Compose images requires Docker Compose on the deploy client: {e}")
        })?;
        let child = process_output::write_stdin(child, &bytes, Duration::from_secs(30))
            .await
            .map_err(|e| e.to_string())?;
        let mode = if args[0] == "config" || args.contains(&"--print") {
            process_output::StdoutMode::Complete
        } else {
            process_output::StdoutMode::Tail
        };
        let output = process_output::capture(child, Some(Duration::from_secs(1800)), mode)
            .await
            .map_err(|e| e.to_string())?;
        if !output.status.is_some_and(|s| s.success()) {
            let mut detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            for value in self.vars.values().filter(|v| !v.is_empty()) {
                detail = detail.replace(value, "[redacted]");
            }
            return Err(format!(
                "Docker Compose {} failed on the deploy client: {detail}",
                args[0]
            ));
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn registry_delivery_requires_every_service_pinned_and_fitting_catalog() {
        let repo = Some("ghcr.io/org/project");
        let image = format!("registry.example/deps/db@sha256:{}", "a".repeat(64));
        let mut model = json!({"services":{"web":{"build":"."},"db":{"image":"db:latest"}}});
        assert!(
            validate_published_services(&model, repo)
                .unwrap_err()
                .contains("db")
        );
        model["services"]["db"]["image"] = json!(image);
        validate_published_services(&model, repo).unwrap();
        assert!(
            validate_published_services(&model, None)
                .unwrap_err()
                .contains("web")
        );
        assert!(
            validate_published_services(&model, Some(&format!("ghcr.io/{}", "a".repeat(245))))
                .is_err()
        );
        apply_image_overrides(&mut model, &BTreeMap::from([("web".into(), image)])).unwrap();
        validate_published_services(&model, None).unwrap();
        for index in 0..64 {
            model["services"][format!("service-{index}")] = json!({"build":"."});
        }
        assert!(
            validate_published_services(&model, repo)
                .unwrap_err()
                .contains("catalog")
        );
    }

    #[test]
    fn overrides_remove_only_selected_builds_and_require_known_services_and_digests() {
        let mut model = json!({"services":{"api":{"build":".","environment":{"PORT":"80"}},"other":{"build":"other"}}});
        let image = format!("ghcr.io/example/api@sha256:{}", "a".repeat(64));
        let overrides = |service: &str, reference: &str| {
            BTreeMap::from([(service.to_owned(), reference.to_owned())])
        };
        assert!(apply_image_overrides(&mut model, &overrides("unknown", &image)).is_err());
        assert!(
            apply_image_overrides(&mut model, &overrides("api", "example/api:latest")).is_err()
        );
        apply_image_overrides(&mut model, &overrides("api", &image)).unwrap();
        let (_, tags) = split_models(&mut model, "example").unwrap();
        assert_eq!(tags.keys().collect::<Vec<_>>(), vec!["other"]);
        assert_eq!(
            model["services"]["api"],
            json!({"image":image,"environment":{"PORT":"80"}})
        );
    }

    #[tokio::test]
    async fn registry_services_reject_loose_files_and_keep_runtime_variables_unexpanded() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let file = "deploy/compose.yaml";
        fs::create_dir(project.path().join("deploy")).unwrap();
        fs::write(
            project.path().join(file),
            r#"
services:
  web:
    image: nginx
    x-tako: {http: true}
    environment: {TOKEN: "${TOKEN:?}"}
    volumes: ["./index.html:/usr/share/nginx/html/index.html:ro"]
    configs: [{source: settings, target: /etc/site}]
configs:
  settings: {file: ./site.conf}
  unused: {file: ./unrelated-local-file}
"#,
        )
        .unwrap();
        fs::write(project.path().join("unrelated"), "source").unwrap();
        let config = config::load_config(project.path(), file).unwrap();
        let vars = BTreeMap::new();
        let package = || {
            package_compose_images(
                project.path(),
                project.path(),
                &config,
                "linux/amd64",
                &vars,
                staging.path(),
            )
        };
        assert!(package().await.unwrap_err().contains("configs"));
        let app = staging.path().join("app");
        let project_file = project.path().join(file);
        let source = fs::read_to_string(&project_file).unwrap();
        let source = source.replace("file: ./site.conf", "content: safe");
        fs::write(&project_file, &source).unwrap();
        assert!(package().await.unwrap_err().contains("bind mount"));
        fs::write(&project_file, source.replace("./index.html:/", "assets:/")).unwrap();
        package().await.unwrap();
        let runtime = config::load_source(&app, file).unwrap();
        assert_eq!(
            runtime["services"]["web"]["environment"]["TOKEN"],
            "${TOKEN:?}"
        );
        assert_eq!(config::service_configs(&runtime).unwrap(), config.services);
        assert!(runtime["configs"].get("unused").is_none());
        assert!(!app.join("unrelated").exists());
        assert!(!staging.path().join("images").exists());
    }

    #[test]
    fn build_model_selects_build_inputs_and_sends_only_runtime_resources() {
        let mut runtime = json!({
            "x-build-defaults": {"args": {"PASSWORD": "build-only"}},
            "services": {
                "api": {
                    "image": "project/api:latest", "build": {"context": "../src", "secrets": [{"source":"docker-token"}]},
                    "command": ["serve", "${RUNTIME_TOKEN:?}"], "secrets": ["api-token"],
                    "x-tako": {"http": true}
                },
                "cache": {"image": "redis"}
            },
            "secrets":{
                "docker-token":{"file":"build-only.secret"},
                "api-token":{"environment":"SERVER_ONLY"}
            }
        });
        let (build, tags) = split_models(&mut runtime, "isolated-build").unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(build["services"]["api"]["image"], tags["api"]);
        assert_eq!(build["services"]["api"]["build"]["context"], "../src");
        assert!(build["services"]["api"].get("command").is_none());
        assert!(build["secrets"].get("docker-token").is_some());
        assert!(build["secrets"].get("api-token").is_none());
        assert!(runtime.get("x-build-defaults").is_none());
        assert!(runtime["services"]["api"].get("build").is_none());
        assert_eq!(
            runtime["services"]["api"]["command"][1],
            "${RUNTIME_TOKEN:?}"
        );
        assert_eq!(runtime["services"]["cache"]["image"], "redis");
        assert!(runtime["secrets"].get("docker-token").is_none());
        assert!(runtime["secrets"].get("api-token").is_some());
    }

    #[test]
    fn shared_builds_preserve_dependency_graphs_and_distinct_inputs() {
        let ordinary = json!({"context":"/src", "platforms":["linux/amd64"]});
        let mut model = json!({"services":{
            "base":{"build":ordinary}, "api":{"build":ordinary}, "worker":{"build":ordinary},
            "tools":{"build":{"context":"/src","additional_contexts":{"base":"service:base"}}},
            "debug":{"build":{"context":"/src","platforms":["linux/amd64"],"args":{"DEBUG":"1"}}}
        }});
        let groups = shared_builds(&mut model).unwrap();
        assert_eq!(groups["api"], ["api", "worker"]);
        for name in ["base", "debug", "tools"] {
            assert_eq!(groups[name], [name]);
        }
        assert_eq!(
            model["services"]["tools"]["build"]["additional_contexts"]["base"],
            "service:base"
        );
        assert!(model["services"].get("worker").is_none());
    }

    #[tokio::test]
    #[ignore = "requires local Docker Compose"]
    async fn builds_a_service_image_without_packing_source_or_resolving_runtime_secrets() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join("Dockerfile"),
            "FROM scratch\nCOPY marker /marker\nARG RAW\nLABEL test.escaped=$RAW\nCMD [\"/app\"]\n",
        )
        .unwrap();
        fs::write(project.path().join("marker"), "only inside the image").unwrap();
        fs::write(project.path().join("other"), "omitted").unwrap();
        fs::write(
            project.path().join("compose.yaml"),
            r#"
services:
  web:
    build: &shared_build
      context: .
      args: { RAW: "prefix-$$LITERAL" }
    command: ["${ONLY_ON_SERVER:?}"]
    x-tako: {http: true}
  worker:
    build: *shared_build
    command: ["/worker"]
  redis:
    image: redis:7-alpine
"#,
        )
        .unwrap();
        let config = config::load_config(project.path(), "compose.yaml").unwrap();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        package_compose_images(
            project.path(),
            project.path(),
            &config,
            platform,
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap();
        let app = staging.path().join("app");
        let model = config::load_source(&app, "compose.yaml").unwrap();
        let service = &model["services"]["web"];
        assert!(service.get("build").is_none());
        assert_eq!(service["command"][0], "${ONLY_ON_SERVER:?}");
        assert!(service.get("platform").is_none());
        let image = service["image"].as_str().unwrap();
        assert_eq!(model["services"]["worker"]["image"], image);
        assert_eq!(model["services"]["worker"]["command"], json!(["/worker"]));
        assert_eq!(
            fs::read_dir(staging.path().join("images")).unwrap().count(),
            1
        );
        let hash = image
            .strip_prefix("tako-bundle/")
            .unwrap()
            .strip_suffix(":release")
            .unwrap();
        assert!(
            staging
                .path()
                .join("images")
                .join(format!("{hash}.tar"))
                .is_file()
        );
        let archive =
            fs::File::open(staging.path().join("images").join(format!("{hash}.tar"))).unwrap();
        let mut tar = tar::Archive::new(archive);
        let config_entry = tar
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().unwrap().as_ref() == Path::new("config.json"))
            .unwrap();
        let image_config: Value = serde_json::from_reader(config_entry).unwrap();
        assert_eq!(
            image_config["config"]["Labels"]["test.escaped"],
            "prefix-$LITERAL"
        );
        assert_eq!(fs::read_dir(&app).unwrap().count(), 1);
        let second_release = tempfile::tempdir().unwrap();
        package_compose_images(
            project.path(),
            project.path(),
            &config,
            platform,
            &BTreeMap::new(),
            second_release.path(),
        )
        .await
        .unwrap();
        let rebuilt =
            config::load_source(&second_release.path().join("app"), "compose.yaml").unwrap();
        assert_eq!(rebuilt["services"]["web"]["image"], image);
    }
    #[tokio::test]
    #[ignore = "requires native builder on Linux with registry access"]
    async fn native_compose_builds_named_context_and_build_secret() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir_all(root.join("extra")).unwrap();
        std::fs::write(root.join("extra/marker"), "safe-context\n").unwrap();
        std::fs::write(root.join("build-token"), "safe-build-token\n").unwrap();
        std::fs::write(
            root.join("Dockerfile"),
            "FROM docker.io/library/busybox:1.37\n\
             COPY --from=extra marker /marker\n\
             COPY --from=busybox:1.37 /bin/busybox /copied-busybox\n\
             COPY <<EOF /heredoc-file\n\
             heredoc-content\n\
             EOF\n\
             RUN --mount=type=secret,id=build_token,required=true sh -ec 'test \"$(cat /run/secrets/build_token)\" = safe-build-token && cp /marker /built'\n\
             RUN <<EOF\n\
             grep -q heredoc-content /heredoc-file\n\
             EOF\n\
             CMD [\"true\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("compose.yaml"),
            r#"
services:
  web:
    build:
      context: .
      additional_contexts:
        extra: ./extra
      secrets: [build_token]
    x-tako: {http: true}
secrets:
  build_token:
    file: ./build-token
"#,
        )
        .unwrap();
        let config = config::load_config(root, "compose.yaml").unwrap();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        package_compose_images(
            root,
            root,
            &config,
            platform,
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap();
        let app = staging.path().join("app");
        let model = config::load_source(&app, "compose.yaml").unwrap();
        let image = model["services"]["web"]["image"].as_str().unwrap();
        assert!(image.starts_with("tako-bundle/"), "{image}");
        assert_eq!(
            std::fs::read_dir(staging.path().join("images"))
                .unwrap()
                .count(),
            1
        );
        assert!(!app.join("Dockerfile").exists());
        assert!(!app.join("extra").exists());
        assert!(!app.join("build-token").exists());
    }
    #[tokio::test]
    #[ignore = "requires the native builder"]
    async fn native_compose_builds_service_build_contexts() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir_all(root.join("base")).unwrap();
        std::fs::write(root.join("base/marker"), "from-service-context\n").unwrap();
        std::fs::write(
            root.join("base/Dockerfile"),
            "FROM scratch\nCOPY marker /marker\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::write(
            root.join("web/Dockerfile"),
            "FROM scratch\nCOPY --from=basefiles /marker /marker\nCMD [\"/marker\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("compose.yaml"),
            r#"
services:
  base:
    build: ./base
  web:
    build:
      context: ./web
      additional_contexts:
        basefiles: service:base
    x-tako: {http: true}
"#,
        )
        .unwrap();
        let config = config::load_config(root, "compose.yaml").unwrap();
        package_compose_images(
            root,
            root,
            &config,
            "linux/arm64",
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap();
        let app = staging.path().join("app");
        let model = config::load_source(&app, "compose.yaml").unwrap();
        assert!(
            model["services"]["base"]["image"]
                .as_str()
                .unwrap()
                .starts_with("tako-bundle/")
        );
        let web_image = model["services"]["web"]["image"].as_str().unwrap();
        assert_ne!(web_image, model["services"]["base"]["image"]);
        assert_eq!(
            std::fs::read_dir(staging.path().join("images"))
                .unwrap()
                .count(),
            2
        );
    }
    #[tokio::test]
    #[ignore = "requires the native builder"]
    async fn native_compose_builds_from_service_context_image() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir_all(root.join("base")).unwrap();
        std::fs::write(root.join("base/marker"), "base-content\n").unwrap();
        std::fs::write(
            root.join("base/Dockerfile"),
            "FROM scratch\nENV BASE=yes\nCOPY marker /marker\nCMD [\"/marker\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::write(root.join("web/web-marker"), "web-content\n").unwrap();
        std::fs::write(
            root.join("web/Dockerfile"),
            "FROM base\nCOPY web-marker /web-marker\n",
        )
        .unwrap();
        std::fs::write(
            root.join("compose.yaml"),
            r#"
services:
  base:
    build: ./base
  web:
    build:
      context: ./web
      additional_contexts:
        base: service:base
    x-tako: {http: true}
"#,
        )
        .unwrap();
        let config = config::load_config(root, "compose.yaml").unwrap();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        package_compose_images(
            root,
            root,
            &config,
            platform,
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap();
        let app = staging.path().join("app");
        let model = config::load_source(&app, "compose.yaml").unwrap();
        let web_image = model["services"]["web"]["image"].as_str().unwrap();
        let hash = web_image
            .strip_prefix("tako-bundle/")
            .unwrap()
            .strip_suffix(":release")
            .unwrap();
        let archive =
            fs::File::open(staging.path().join("images").join(format!("{hash}.tar"))).unwrap();
        let mut tar = tar::Archive::new(archive);
        let config_entry = tar
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().unwrap().as_ref() == Path::new("config.json"))
            .unwrap();
        let image_config: Value = serde_json::from_reader(config_entry).unwrap();
        assert_eq!(
            image_config["config"]["Cmd"],
            serde_json::json!(["/marker"])
        );
        let env = image_config["config"]["Env"].as_array().unwrap();
        assert!(env.iter().any(|value| value == "BASE=yes"));
    }
    #[tokio::test]
    #[ignore = "requires the native builder"]
    async fn native_compose_builds_independent_services_concurrently() {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(root.join("marker"), "independent").unwrap();
        std::fs::write(
            root.join("compose.yaml"),
            r#"
services:
  web:
    build:
      context: .
      dockerfile_inline: |
        FROM scratch
        COPY marker /web
    x-tako: {http: true}
  api:
    build:
      context: .
      dockerfile_inline: |
        FROM scratch
        COPY marker /api
    x-tako: {http: true}
"#,
        )
        .unwrap();
        let config = config::load_config(root, "compose.yaml").unwrap();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        package_compose_images(
            root,
            root,
            &config,
            platform,
            &BTreeMap::new(),
            staging.path(),
        )
        .await
        .unwrap();
        let app = staging.path().join("app");
        let model = config::load_source(&app, "compose.yaml").unwrap();
        assert!(
            model["services"]["web"]["image"]
                .as_str()
                .unwrap()
                .starts_with("tako-bundle/")
        );
        assert!(
            model["services"]["api"]["image"]
                .as_str()
                .unwrap()
                .starts_with("tako-bundle/")
        );
        assert_eq!(
            std::fs::read_dir(staging.path().join("images"))
                .unwrap()
                .count(),
            2
        );
    }
}
