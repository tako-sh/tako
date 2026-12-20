//! Local, disposable Compose previews use the same inputs as image releases.
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use tako_core::compose::ComposeConfig;

use crate::commands::selection::TargetSelection;

pub(super) async fn run(
    session: &super::PreviewSession<'_>,
    project: &Path,
    source: &Path,
    config: &ComposeConfig,
    vars: &BTreeMap<String, String>,
    options: &super::PreviewOptions,
) -> Result<(), String> {
    let service = select_http_service(
        config,
        options.service.as_deref(),
        session.ui.mode.interactive,
    )?;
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
    configure(&mut model, &normalized, config, port, service)?;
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

fn select_http_service<'a>(
    config: &'a ComposeConfig,
    selected: Option<&str>,
    interactive: bool,
) -> Result<&'a str, String> {
    let choices = config
        .services
        .iter()
        .filter(|(name, service)| service.is_http() && selected.is_none_or(|s| s == name.as_str()))
        .map(|(name, _)| (name.clone(), name.as_str()))
        .collect();
    TargetSelection {
        title: "Select HTTP service to preview",
        description: None,
        choices,
    }
    .select_one(
        interactive,
        || match selected {
            Some(service) => format!("'{service}' is not an HTTP service in this Compose group"),
            None => "This Compose group has no HTTP services to preview. Declare x-tako.http: true on the service to expose.".into(),
        },
        || "Multiple HTTP services can be previewed. Pass --service <name>.".into(),
    )
}

fn configure(
    model: &mut Value,
    normalized: &Value,
    config: &ComposeConfig,
    port: u16,
    name: &str,
) -> Result<(), String> {
    let definition = &normalized["services"][name];
    let target =
        tako_compose::http_port(name, definition, &Value::Null, config.services[name].sdk)?;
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
        let service = select_http_service(&config, None, false).unwrap();
        configure(&mut model, &normalized, &config, 9000, service).unwrap();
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
            "file":"compose.yaml", "services":{"a":{"http":true},"b":{"http":true},"worker":{"sdk":true}}
        }))
        .unwrap();
        let mut stack = json!({"services": {"a": {"ports": ["80:80"]}, "b": {"expose": ["8080"]}}});
        let normalized = stack.clone();
        let service = select_http_service(&config, Some("b"), false).unwrap();
        configure(&mut stack, &normalized, &config, 8000, service).unwrap();
        assert_eq!(
            stack["services"]["b"]["ports"],
            json!(["127.0.0.1:8000:8080/tcp"])
        );
        assert!(stack["services"]["a"].get("ports").is_none());
        assert_eq!(
            select_http_service(&config, None, false).unwrap_err(),
            "Multiple HTTP services can be previewed. Pass --service <name>. Choices: a, b."
        );
        for invalid in ["worker", "typo"] {
            assert!(
                select_http_service(&config, Some(invalid), true)
                    .unwrap_err()
                    .contains(invalid)
            );
        }
    }

    #[test]
    fn preview_without_http_services_explains_how_to_declare_one() {
        let error = select_http_service(&ComposeConfig::default(), None, true).unwrap_err();
        assert!(error.contains("Declare x-tako.http: true"));
    }
}
