//! Local, disposable Compose previews use the same inputs as image releases.
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use tako_core::compose::ComposeConfig;

pub(super) async fn run(
    session: &super::PreviewSession<'_>,
    project: &Path,
    source: &Path,
    config: &ComposeConfig,
    vars: &BTreeMap<String, String>,
    options: &super::PreviewOptions,
) -> Result<(), String> {
    let name = session.name;
    let workspace = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (directory, mut model, normalized) = tako_compose::preview_model(
        project,
        source,
        config,
        &workspace.path().join("source"),
        vars,
        name,
    )
    .await?;
    let port = options.port;
    configure(
        &mut model,
        &normalized,
        config,
        port,
        options.service.as_deref(),
    )?;
    // Keep this outside every Dockerfile COPY context, and retain it through
    // teardown so the same project and resources are selected by both commands.
    let file = tempfile::Builder::new()
        .suffix(".json")
        .tempfile_in(workspace.path())
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(file.as_file(), &model).map_err(|e| e.to_string())?;
    let compose = |args: &[&str]| {
        let mut command = tako_compose::docker_command();
        command
            .current_dir(&directory)
            .envs(vars)
            .args([
                "compose",
                "--ansi",
                "never",
                "--project-name",
                name,
                "--project-directory",
            ])
            .arg(&directory)
            .args(["--env-file", "/dev/null", "--file"])
            .arg(file.path())
            .args(args);
        command
    };
    super::run_preview(
        session,
        compose(&["up", "--build"]),
        compose(&["down", "--volumes", "--remove-orphans", "--rmi", "local"]),
        port,
    )
    .await
}

fn configure(
    model: &mut Value,
    normalized: &Value,
    config: &ComposeConfig,
    port: u16,
    selected: Option<&str>,
) -> Result<(), String> {
    let mut http = config
        .services
        .iter()
        .filter(|(name, service)| service.is_http() && selected.is_none_or(|s| s == name.as_str()));
    let Some((name, service)) = http.next().filter(|_| http.next().is_none()) else {
        return Err(match selected {
            Some(service) => format!("'{service}' is not an HTTP service in this Compose group"),
            None => "Compose preview needs exactly one HTTP service. Declare x-tako.http: true or choose one with --service <name>.".into(),
        });
    };
    let definition = &normalized["services"][name];
    let target = tako_compose::http_port(name, definition, &Value::Null, service.sdk)?;
    for (key, service) in model["services"]
        .as_object_mut()
        .ok_or("Compose has no services")?
        .iter_mut()
    {
        // Remove every authored port publication, including sidecars. Docker
        // Compose override merging would otherwise preserve unrelated bindings.
        service
            .as_object_mut()
            .ok_or("Invalid Compose service")?
            .remove("ports");
        if config
            .services
            .get(key)
            .is_some_and(|s| s.sdk && s.is_http())
        {
            let target =
                tako_compose::http_port(key, &normalized["services"][key], &Value::Null, true)?;
            let env = &mut service["environment"];
            if let Some(entries) = env.as_array_mut() {
                entries.push(json!("HOST=0.0.0.0"));
                entries.push(json!(format!("PORT={target}")));
            } else {
                env["HOST"] = json!("0.0.0.0");
                env["PORT"] = json!(target.to_string());
            }
        }
    }
    let web = &mut model["services"][name];
    web["ports"] = json!([format!("127.0.0.1:{port}:{target}/tcp")]);
    // A fixed local port can only be owned by one replica.
    if web.get("scale").is_some() {
        web["scale"] = json!(1);
    }
    if web["deploy"].get("replicas").is_some() {
        web["deploy"]["replicas"] = json!(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_only_one_loopback_binding_without_reinterpolation() {
        let config: ComposeConfig = serde_json::from_value(json!({
            "file": "compose.yaml", "services": {"web": {"http": true, "sdk": true}}
        }))
        .unwrap();
        let mut model = json!({"services": {
            "web": {"ports": ["80:8080"], "environment":["VAR=${VAR}"], "deploy":{"replicas":4}},
            "db": {"ports": ["5432:5432"]}
        }});
        let normalized = json!({"services":{"web":{"ports":[{"target":8080}]}}});
        configure(&mut model, &normalized, &config, 9000, None).unwrap();
        assert_eq!(
            model["services"]["web"]["ports"],
            json!(["127.0.0.1:9000:8080/tcp"])
        );
        assert_eq!(
            model["services"]["web"]["environment"],
            json!(["VAR=${VAR}", "HOST=0.0.0.0", "PORT=8080"])
        );
        assert_eq!(model["services"]["web"]["deploy"]["replicas"], 1);
        assert!(model["services"]["db"].get("ports").is_none());
    }

    #[test]
    fn requires_service_selection_for_multiple_http_targets() {
        let config: ComposeConfig = serde_json::from_value(json!({
            "file":"compose.yaml", "services":{"a":{"http":true},"b":{"http":true}}
        }))
        .unwrap();
        let mut stack = json!({"services": {"a": {"ports": ["80:80"]}, "b": {"expose": ["8080"]}}});
        let normalized = stack.clone();
        configure(&mut stack, &normalized, &config, 8000, Some("b")).unwrap();
        assert_eq!(
            stack["services"]["b"]["ports"],
            json!(["127.0.0.1:8000:8080/tcp"])
        );
        assert!(stack["services"]["a"].get("ports").is_none());
        assert!(
            configure(&mut json!({}), &Value::Null, &config, 8000, None)
                .unwrap_err()
                .contains("exactly one HTTP service")
        );
    }
}
