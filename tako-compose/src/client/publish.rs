//! Publish the Compose build graph without starting services or contacting a Tako server.
use super::*;

pub async fn push_compose_images(
    project_dir: &Path,
    source_root: &Path,
    config: &ComposeConfig,
    platforms: &[String],
    vars: &BTreeMap<String, String>,
    repository: &str,
) -> Result<BTreeMap<String, String>, String> {
    config.validate()?;
    let platform = platforms
        .first()
        .ok_or("Select at least one target platform")?;
    let mut runtime = config::load_source(project_dir, &config.file)?;
    if config::service_configs(&runtime)? != config.services {
        return Err("Compose settings changed during the build".into());
    }
    let (build, tags) = split_models(&mut runtime, "tako-build")?;
    if tags.is_empty() {
        return Err("No Compose services have a build context".into());
    }
    validation::validate_source(&runtime, project_dir, None)?;
    validation::validate_resources(&build, true, None)?;
    if let Some(key) = vars.keys().find(|key| crate::reserved_client_variable(key)) {
        return Err(format!("'{key}' is reserved for the Compose client"));
    }
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let project = inputs::stage(
        &build,
        project_dir,
        source_root,
        &temp.path().join("workspace"),
    )?;
    let client = BuildClient {
        project_dir: &project,
        platform,
        vars,
    };
    let normalized = client
        .compose(&build, &["config", "--format", "json"])
        .await?;
    let mut model: Value =
        serde_json::from_slice(&normalized).map_err(|_| "Invalid Compose build model")?;
    for target in platforms {
        select_platform(&mut model.clone(), &tags, target)?;
    }
    for service in tags.keys() {
        model["services"][service]["build"]["platforms"] = json!(platforms);
    }

    // Compose converts service: dependencies to Bake target references. Keep
    // that graph intact and replace every output and tag before publishing.
    let plan = client.compose(&model, &["build", "--print"]).await?;
    let mut plan: Value = serde_json::from_slice(&plan).map_err(|_| "Invalid Compose Bake plan")?;
    let published = publication_targets(&mut plan, &tags, repository, platforms)?;
    let file = temp.path().join("bake.json");
    crate::write_private(
        &file,
        &serde_json::to_vec(&plan).map_err(|e| e.to_string())?,
    )?;
    let metadata = temp.path().join("metadata.json");
    let mut bake = docker_command();
    bake.current_dir(&project)
        .args(["buildx", "bake", "--file"])
        .arg(file)
        .arg("--metadata-file")
        .arg(&metadata)
        .kill_on_drop(true)
        .process_group(0);
    crate::engine_output(bake, Duration::from_secs(1800))
        .await
        .map_err(|e| format!("Publish Compose images: {e}"))?;
    let output: Value =
        serde_json::from_slice(&std::fs::read(metadata).map_err(|e| e.to_string())?)
            .map_err(|_| "Invalid Buildx metadata")?;
    published
        .into_iter()
        .map(|(service, (target, name))| {
            let digest = output[&target]["containerimage.digest"]
                .as_str()
                .ok_or_else(|| format!("Buildx did not report an image digest for '{service}'"))?;
            image_bundle::validate_image_id(digest)?;
            Ok((service, format!("{name}@{digest}")))
        })
        .collect()
}

fn publication_targets(
    plan: &mut Value,
    services: &BTreeMap<String, String>,
    repository: &str,
    platforms: &[String],
) -> Result<BTreeMap<String, (String, String)>, String> {
    let (base, tag) = repository
        .rsplit_once(':')
        .filter(|(name, tag)| !name.is_empty() && !tag.is_empty() && !tag.contains('/'))
        .ok_or("Specify a tagged repository for --push")?;
    let mut outputs = BTreeMap::new();
    let targets = plan["target"]
        .as_object_mut()
        .ok_or("Buildx plan has no targets")?;
    for (target, definition) in targets {
        // Compose normalizes target keys, e.g. api.v2 becomes api_v2.
        let service = definition["labels"]["com.docker.compose.service"]
            .as_str()
            .filter(|name| services.contains_key(*name))
            .ok_or("Unexpected Compose build target")?
            .to_string();
        if service != service.to_ascii_lowercase() {
            return Err(format!(
                "Compose service '{service}' must be lowercase to publish an image"
            ));
        }
        let name = format!("{base}-{service}");
        definition["tags"] = json!([format!("{name}:{tag}")]);
        definition["platforms"] = json!(platforms);
        definition["output"] = json!([crate::REGISTRY_OUTPUT]);
        if outputs.insert(service, (target.clone(), name)).is_some() {
            return Err("Duplicate Compose build target".into());
        }
    }
    if outputs.len() != services.len() {
        return Err("Compose could not produce a unique build target for each service".into());
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_replaces_all_outputs_preserves_dependencies_and_detects_collisions() {
        let mut plan = json!({"target":{
            "api_v2":{"labels":{"com.docker.compose.service":"api.v2"},"tags":["unrelated"],"output":["type=docker"]},
            "web":{"labels":{"com.docker.compose.service":"web"},"contexts":{"dep":"target:api_v2"}}
        }});
        let services = BTreeMap::from([
            ("web".into(), String::new()),
            ("api.v2".into(), String::new()),
        ]);
        let platforms = ["linux/amd64".into(), "linux/arm64".into()];
        let repo = "localhost:5000/org/app:v1";
        let outputs = publication_targets(&mut plan, &services, repo, &platforms).unwrap();
        assert_eq!(
            outputs["api.v2"],
            ("api_v2".into(), "localhost:5000/org/app-api.v2".into())
        );
        assert_eq!(plan["target"]["web"]["contexts"]["dep"], "target:api_v2");
        assert_eq!(
            plan["target"]["api_v2"]["tags"],
            json!(["localhost:5000/org/app-api.v2:v1"])
        );
        for target in ["web", "api_v2"] {
            assert_eq!(
                plan["target"][target]["output"],
                json!([
                    "type=registry,oci-mediatypes=true,compression=zstd,compression-level=3,force-compression=true"
                ])
            );
        }
        assert_eq!(plan["target"]["web"]["platforms"], json!(platforms));
        plan["target"].as_object_mut().unwrap().remove("web");
        assert!(publication_targets(&mut plan, &services, repo, &platforms).is_err());
    }
}
