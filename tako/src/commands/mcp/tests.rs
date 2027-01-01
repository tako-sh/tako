use super::*;
use serde_json::json;

#[test]
fn schemas_and_argument_translation_follow_cli_definitions() {
    let catalog = catalog::catalog();
    let deploy = &catalog["tako_deploy"];
    assert_eq!(
        deploy.tool.input_schema["properties"]["yes"]["type"],
        "boolean"
    );
    assert_eq!(
        deploy
            .arguments(
                json!({"env":"preview", "yes":true, "dry_run":true})
                    .as_object()
                    .unwrap()
            )
            .unwrap(),
        ["deploy", "--env=preview", "--yes", "--dry-run"]
    );
    let delete = &catalog["tako_delete"];
    assert!(
        delete.tool.input_schema["properties"]
            .get("service")
            .is_none()
    );
    assert!(
        delete
            .arguments(json!({"service":"api", "yes":true}).as_object().unwrap())
            .is_err()
    );
    let scale = &catalog["tako_scale"];
    assert!(
        scale
            .arguments(json!({"instances":999}).as_object().unwrap())
            .is_err()
    );
    assert!(
        scale
            .arguments(json!({"instances":1,"unexpected":"x"}).as_object().unwrap())
            .is_err()
    );
    assert_eq!(
        scale.tool.input_schema["properties"]["instances"]["type"],
        "integer"
    );
    assert!(
        catalog["tako_logs"]
            .arguments(json!({"tail":true}).as_object().unwrap())
            .is_err()
    );
    assert_eq!(
        catalog["tako_logs"]
            .tool
            .annotations
            .as_ref()
            .unwrap()
            .read_only_hint,
        Some(true)
    );
    assert_eq!(
        deploy.tool.annotations.as_ref().unwrap().read_only_hint,
        Some(false)
    );
}

#[test]
fn tools_use_the_project_file_selected_at_mcp_startup() {
    let catalog = catalog::catalog();
    for tool in catalog.values() {
        assert!(
            tool.tool.input_schema["properties"]
                .get("project_file")
                .is_none()
        );
    }
    assert!(
        catalog["tako_deploy"]
            .arguments(json!({"project_file":"other.toml"}).as_object().unwrap())
            .is_err()
    );
}

#[test]
fn run_keeps_script_arguments_as_literal_values() {
    let catalog = catalog::catalog();
    let args = catalog["tako_run"]
        .arguments(
            json!({"command":["echo", "$(touch /tmp/never)", "--flag"]})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(args, ["run", "--", "echo", "$(touch /tmp/never)", "--flag"]);
}

#[test]
fn bundled_docs_and_skills_are_discoverable_and_searchable() {
    assert!(
        docs::content("docs/agents")
            .unwrap()
            .contains("tako agents")
    );
    assert!(docs::content("skills/tako-sdk-rust").is_some());
    for topic in [
        "secrets",
        "storage",
        "images",
        "cache",
        "servers",
        "routing",
        "operations",
        "backups",
    ] {
        assert!(docs::content(&format!("docs/{topic}")).is_some(), "{topic}");
    }
    let topics =
        serde_json::to_string(&docs::call("tako_docs", &Default::default()).unwrap()).unwrap();
    assert!(topics.contains("docs/secrets: # Secrets"));
    assert!(topics.contains("docs/index: # Documentation"));
    assert!(topics.contains("docs/tako-toml: # Tako project file (tako.toml)"));
    assert!(topics.contains("skills/tako: # Working with Tako"));
    assert!(topics.contains("schemas/tako-toml.json: Tako project file JSON Schema"));
    let schema: serde_json::Value =
        serde_json::from_str(docs::content("schemas/tako-toml.json").unwrap()).unwrap();
    assert_eq!(schema["title"], "Tako project file");
    assert_eq!(schema["$id"], "https://tako.sh/schemas/tako-toml.json");
    assert!(docs::resources().iter().any(|resource| {
        resource.uri == "tako://schemas/tako-toml.json"
            && resource.mime_type.as_deref() == Some("application/schema+json")
    }));
    for topic in [
        "nextjs",
        "tanstack-start",
        "go-http",
        "axum",
        "docker",
        "dockerfile",
        "docker-workflows",
    ] {
        assert!(docs::content(&format!("docs/{topic}")).is_some(), "{topic}");
    }
    for topic in ["secrets", "presence", "stores", "kv"] {
        let source = docs::content(&format!("docs/{topic}")).unwrap();
        for variant in ["```ts JavaScript", "```go Go", "```rust Rust"] {
            assert!(source.contains(variant), "{topic}: {variant}");
        }
    }
    assert!(
        docs::call(
            "tako_search_docs",
            json!({"query":"TLS"}).as_object().unwrap()
        )
        .unwrap()
        .len()
            == 1
    );
    assert!(
        docs::call(
            "tako_docs",
            json!({"topic":"../../etc/passwd"}).as_object().unwrap()
        )
        .is_err()
    );
}

#[tokio::test]
async fn subprocess_timeout_terminates_local_execution() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = dir.path().join("slow");
    std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = std::time::Instant::now();
    let result = process::execute(
        &script,
        dir.path(),
        &dir.path().join("tako.toml"),
        &[],
        None,
        Duration::from_millis(100),
    )
    .await;
    assert!(result.unwrap_err().contains("timed out"));
    assert!(before.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn local_log_snapshot_reads_backlog_with_cursor_and_closes_subscription() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let server = tokio::spawn(async move {
        let (reader, mut writer) = server.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["config_path"], "/project/preview.toml");
        assert_eq!(request["after"], 12);
        writer.write_all(b"{\"type\":\"LogsSubscribed\"}\n{\"type\":\"LogEntry\",\"id\":13,\"line\":\"request failed\"}\n{\"type\":\"LogEntry\",\"id\":14,\"line\":\"retry succeeded\"}\n").await.unwrap();
        line.clear();
        assert_eq!(reader.read_line(&mut line).await.unwrap(), 0);
    });
    let result = local_logs::snapshot(client, "/project/preview.toml", Some(12), 100)
        .await
        .unwrap();
    assert_eq!(result["logs"].as_array().unwrap().len(), 2);
    assert_eq!(result["next_after"], 14);
    assert_eq!(result["logs"][0]["record"], "request failed");
    server.await.unwrap();
}

#[tokio::test]
async fn subprocess_output_is_bounded_and_reports_truncation() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = dir.path().join("verbose");
    std::fs::write(
        &script,
        "#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\000' x\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = process::execute(
        &script,
        dir.path(),
        &dir.path().join("tako.toml"),
        &[],
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["truncated"], true);
    assert_eq!(
        result["stdout"].as_str().unwrap().len(),
        process::OUTPUT_LIMIT
    );
}

#[tokio::test]
async fn subprocess_receives_secret_stdin_without_command_interpolation() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = dir.path().join("input");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat > received\nprintf '{\"ok\":true}'\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let secret = "a multiline\nsecret $(echo unsafe)\n";
    let result = process::execute(
        &script,
        dir.path(),
        &dir.path().join("tako.toml"),
        &[],
        Some(secret),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("received")).unwrap(),
        secret
    );
    assert_eq!(result["ok"], true);
    assert!(!result.to_string().contains(secret));
}

#[test]
fn dev_tools_expose_environment_selection() {
    let catalog = catalog::catalog();
    for (tool, command) in [
        ("tako_dev", vec!["dev"]),
        ("tako_dev_stop", vec!["dev", "stop"]),
        ("tako_dev_list", vec!["dev", "list"]),
    ] {
        let arguments = serde_json::json!({"env": "test-e2e"})
            .as_object()
            .unwrap()
            .clone();
        let actual = catalog[tool].arguments(&arguments).unwrap();
        assert!(actual.starts_with(&command.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        assert!(
            actual.iter().any(|arg| arg == "--env=test-e2e"),
            "{actual:?}"
        );
    }
    assert!(
        local_logs::tool().input_schema["properties"]
            .get("env")
            .is_some()
    );
}

#[test]
fn dev_start_is_finite_and_dry_run_is_exposed_only_where_supported() {
    let catalog = catalog::catalog();
    assert!(!catalog.contains_key("tako_preview"));
    assert!(!catalog.contains_key("tako_network_server_revoke"));
    let remove = &catalog["tako_network_server_remove"].tool;
    assert_eq!(
        remove.annotations.as_ref().unwrap().destructive_hint,
        Some(true)
    );
    assert!(remove.input_schema["properties"].get("uninstall").is_none());
    assert!(remove.input_schema["properties"].get("force").is_some());
    assert_eq!(
        catalog["tako_dev"].arguments(&Default::default()).unwrap(),
        ["dev", "--background"]
    );
    for tool in [
        "tako_deploy",
        "tako_scale",
        "tako_secret_sync",
        "tako_secret_clear",
        "tako_network_server_remove",
        "tako_workflow_retry",
    ] {
        assert!(
            catalog[tool].tool.input_schema["properties"]
                .get("dry_run")
                .is_some(),
            "{tool}"
        );
    }
    for tool in [
        "tako_secret_set",
        "tako_network_server_upgrade",
        "tako_network_server_reload",
        "tako_release_rollback",
    ] {
        assert!(
            catalog[tool].tool.input_schema["properties"]
                .get("dry_run")
                .is_none(),
            "{tool}"
        );
    }
}

#[tokio::test]
async fn cancelling_subprocess_prevents_later_child_side_effects() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = dir.path().join("cancel");
    std::fs::write(
        &script,
        "#!/bin/sh\ntouch started\n(sleep 1; touch unexpected) &\nwait\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let project = dir.path().to_path_buf();
    let task = tokio::spawn(async move {
        process::execute(
            &script,
            &project,
            &project.join("tako.toml"),
            &[],
            None,
            Duration::from_secs(5),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!dir.path().join("unexpected").exists());
}

#[test]
fn workflow_tools_follow_cli_definitions_with_read_and_write_annotations() {
    let catalog = catalog::catalog();
    let annotations = |name: &str| catalog[name].tool.annotations.clone().unwrap();
    for name in ["tako_workflow_list", "tako_workflow_show"] {
        assert_eq!(annotations(name).read_only_hint, Some(true), "{name}");
        assert_eq!(annotations(name).destructive_hint, Some(false), "{name}");
    }
    assert_eq!(
        annotations("tako_workflow_retry").read_only_hint,
        Some(false)
    );
    assert_eq!(
        annotations("tako_workflow_retry").destructive_hint,
        Some(false)
    );
    assert_eq!(
        annotations("tako_workflow_cancel").read_only_hint,
        Some(false)
    );
    assert_eq!(
        annotations("tako_workflow_cancel").destructive_hint,
        Some(true)
    );
    assert_eq!(
        annotations("tako_network_rename").read_only_hint,
        Some(false)
    );
    assert_eq!(
        annotations("tako_network_rename").destructive_hint,
        Some(false)
    );
    // The global --network flag is a `network` input, except where a command
    // takes the network positionally.
    let deploy = &catalog["tako_deploy"];
    assert_eq!(
        deploy
            .arguments(
                &serde_json::json!({"network": "acme"})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .unwrap(),
        ["deploy", "--network=acme"]
    );
    let connect = &catalog["tako_connect"].tool.input_schema["properties"];
    assert!(connect.get("network").is_some() && connect.get("network_flag").is_none());
    let clear = &catalog["tako_secret_clear"];
    assert_eq!(
        annotations("tako_secret_clear").destructive_hint,
        Some(true)
    );
    assert_eq!(clear.tool.input_schema["required"], json!(["env"]));

    let list = &catalog["tako_workflow_list"];
    assert_eq!(
        list.tool.input_schema["properties"]["status"]["enum"],
        json!(["pending", "running", "succeeded", "cancelled", "dead"])
    );
    assert_eq!(
        list.tool.input_schema["properties"]["limit"]["type"],
        "integer"
    );
    assert_eq!(
        list.arguments(
            json!({"env":"staging","status":"dead","limit":10})
                .as_object()
                .unwrap()
        )
        .unwrap(),
        [
            "workflow",
            "list",
            "--env=staging",
            "--status=dead",
            "--limit=10"
        ]
    );
    assert!(
        list.arguments(json!({"limit":201}).as_object().unwrap())
            .is_err()
    );
    assert!(
        list.arguments(json!({"status":"failed"}).as_object().unwrap())
            .is_err()
    );
    assert_eq!(
        catalog["tako_workflow_cancel"]
            .arguments(json!({"run_id":"run_1","yes":true}).as_object().unwrap())
            .unwrap(),
        ["workflow", "cancel", "--yes", "--", "run_1"]
    );
    assert!(
        catalog["tako_workflow_retry"]
            .arguments(&Default::default())
            .is_err()
    );
}
