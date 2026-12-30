//! Publish the Compose build graph without starting services or contacting a Tako server.
use super::*;

pub async fn push_compose_images(
    project_dir: &Path,
    source_root: &Path,
    config: &ComposeConfig,
    platforms: &[String],
    vars: &BTreeMap<String, String>,
    repository: &str,
    for_deploy: bool,
) -> Result<BTreeMap<String, String>, String> {
    config.validate()?;
    let platform = platforms
        .first()
        .ok_or("Select at least one target platform")?;
    let mut runtime = config::load_source(project_dir, &config.file)?;
    if config::service_configs(&runtime)? != config.services {
        return Err("Compose settings changed during the build".into());
    }
    if for_deploy {
        let (base, _) = repository
            .rsplit_once(':')
            .ok_or("Expected a tagged repository")?;
        validate_published_services(&runtime, Some(base))?;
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
    let builder = crate::BuilderChoice::select(platforms.iter().map(String::as_str))?;
    if builder.uses_native() {
        match native::push_native_compose(
            project_dir,
            source_root,
            &build,
            &tags,
            vars,
            platforms,
            repository,
        )
        .await
        {
            Ok(images) => return Ok(images),
            Err(error) if builder.can_fallback(&error) => {
                eprintln!(
                    "warning: native Compose builder does not support this stack; falling back to Buildx: {error}"
                );
            }
            Err(error) => return Err(error.to_string()),
        }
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
    use std::collections::HashMap;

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
    fn spawn_push_registry(
        reject_manifest: Option<&'static str>,
    ) -> (
        u16,
        std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stored: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let state = stored.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let state = state.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let n = match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some(value) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && buf.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { return };
                    let headers = String::from_utf8_lossy(&buf[..end - 4]).to_string();
                    let body = buf[end..end + content_length].to_vec();
                    let mut lines = headers.lines();
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default();
                    let target = parts.next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or(target);
                    let (status, extra_headers) = if method == "HEAD" && path.contains("/blobs/") {
                        let digest = path.rsplit('/').next().unwrap_or_default();
                        if state
                            .lock()
                            .unwrap()
                            .contains_key(&format!("blob:{digest}"))
                        {
                            ("200 OK", String::new())
                        } else {
                            ("404 Not Found", String::new())
                        }
                    } else if method == "POST" && path.ends_with("/blobs/uploads/") {
                        ("202 Accepted", format!("Location: {path}upload-1\r\n"))
                    } else if method == "PUT" && path.contains("/blobs/uploads/") {
                        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                        let digest = query
                            .split('&')
                            .find_map(|p| p.strip_prefix("digest="))
                            .unwrap_or("unknown")
                            .replace("%3A", ":")
                            .replace("%3a", ":");
                        state.lock().unwrap().insert(format!("blob:{digest}"), body);
                        ("201 Created", String::new())
                    } else if method == "PUT" && Some(path) == reject_manifest {
                        state
                            .lock()
                            .unwrap()
                            .entry("rejected".into())
                            .or_default()
                            .push(1);
                        ("403 Forbidden", String::new())
                    } else if method == "PUT" && path.contains("/manifests/") {
                        state
                            .lock()
                            .unwrap()
                            .insert(format!("manifest:{path}"), body);
                        ("201 Created", String::new())
                    } else {
                        ("404 Not Found", String::new())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n{extra_headers}\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (port, stored)
    }

    #[tokio::test]
    async fn failed_second_push_reports_first_digest_and_prevents_retry() {
        use sha2::{Digest, Sha256};
        let project = tempfile::tempdir().unwrap();
        let service = json!({"build": {"dockerfile_inline": "FROM scratch\n"}});
        let build = json!({"services": {"api": service, "web": service}});
        let services = BTreeMap::from([
            ("api".to_string(), String::new()),
            ("web".to_string(), String::new()),
        ]);
        let (port, stored) = spawn_push_registry(Some("/v2/org/app-web/manifests/ci"));
        let error = super::native::push_native_compose(
            project.path(),
            project.path(),
            &build,
            &services,
            &BTreeMap::new(),
            &["linux/amd64".into()],
            &format!("localhost:{port}/org/app:ci"),
        )
        .await
        .unwrap_err();
        assert!(
            !crate::BuilderChoice::AutoNative.can_fallback(&error),
            "{error}"
        );
        let stored = stored.lock().unwrap();
        assert_eq!(stored["rejected"].len(), 1);
        let digest = hex::encode(Sha256::digest(
            &stored["manifest:/v2/org/app-api/manifests/ci"],
        ));
        let message = error.to_string();
        assert!(message.contains("app-web:ci"), "{message}");
        assert!(
            message.contains(&format!("localhost:{port}/org/app-api@sha256:{digest}")),
            "{message}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a capable Linux native builder host"]
    async fn native_compose_push_publishes_each_service_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("marker"), b"payload").unwrap();
        let build = json!({"services": {
            "web": {"image": "unused", "build": {
                "context": ".",
                "dockerfile_inline": "FROM scratch\nCOPY marker /web-marker\n"
            }},
            "api": {"image": "unused", "build": {
                "context": ".",
                "dockerfile_inline": "FROM scratch\nCOPY marker /api-marker\n"
            }}
        }});
        let services = BTreeMap::from([
            ("web".to_string(), "unused".to_string()),
            ("api".to_string(), "unused".to_string()),
        ]);
        let vars = BTreeMap::new();
        let platform = if cfg!(target_arch = "aarch64") {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        let (port, stored) = spawn_push_registry(None);
        let repository = format!("localhost:{port}/org/app:ci");
        let published = super::native::push_native_compose(
            &root,
            &root,
            &build,
            &services,
            &vars,
            &[platform.to_string()],
            &repository,
        )
        .await
        .unwrap();
        assert_eq!(published.len(), 2);
        for (service, reference) in &published {
            assert!(reference.starts_with(&format!("localhost:{port}/org/app-{service}@sha256:")));
            assert!(reference.len() > format!("localhost:{port}/org/app-{service}@sha256:").len());
        }
        let stored = stored.lock().unwrap();
        assert!(stored.contains_key("manifest:/v2/org/app-web/manifests/ci"));
        assert!(stored.contains_key("manifest:/v2/org/app-api/manifests/ci"));
    }
}
