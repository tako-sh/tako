mod support;

use std::fs;
use std::time::Duration;

use support::{TestServer, bun_ok, can_bind_local_ports, wait_for, write_bun_app};

#[test]
fn on_demand_cold_start_and_idle_scale_to_zero() {
    if !bun_ok() {
        return;
    }
    if !can_bind_local_ports() {
        return;
    }

    let mut last_error = String::new();
    for attempt in 1..=3 {
        match run_on_demand_case() {
            Ok(()) => return,
            Err(err) => {
                last_error = err;
                if attempt < 3 {
                    eprintln!(
                        "on_demand_cold_start_and_idle_scale_to_zero retry {attempt}/3 failed: {}",
                        last_error
                    );
                }
            }
        }
    }

    panic!("on-demand flow did not stabilize after retries: {last_error}");
}

fn run_on_demand_case() -> Result<(), String> {
    let server = TestServer::start();
    let app_id = "test-app/production";
    let app_dir = server
        .data_dir()
        .join("apps")
        .join("test-app")
        .join("production")
        .join("releases")
        .join("v1");
    fs::create_dir_all(&app_dir).map_err(|e| e.to_string())?;
    write_bun_app(&app_dir, "hello");
    let manifest_path = app_dir.join("app.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    manifest["idle_timeout"] = 5.into();
    fs::write(manifest_path, manifest.to_string()).map_err(|e| e.to_string())?;

    let host = "test.localhost";

    let resp = server.send_command(&serde_json::json!({
        "command": "deploy",
        "app": app_id,
        "version": "v1",
        "path": app_dir.to_string_lossy(),
        "routes": [host],
    }));
    if resp.get("status").and_then(|s| s.as_str()) != Some("ok") {
        return Err(format!("deploy failed: {resp:?}"));
    }

    let resp = server.send_command(&serde_json::json!({
        "command": "scale",
        "app": app_id,
        "instances": 0,
    }));
    if resp.get("status").and_then(|s| s.as_str()) != Some("ok") {
        return Err(format!("scale-to-zero failed: {resp:?}"));
    }

    // First request should cold start the app and succeed.
    let mut first_last_status = String::new();
    let first_ok = wait_for(Duration::from_secs(30), || {
        match server.https_status(host, "/") {
            Ok(200) => true,
            Ok(code) => {
                first_last_status = format!("status {code}");
                false
            }
            Err(e) => {
                first_last_status = e;
                false
            }
        }
    });
    if !first_ok {
        return Err(format!(
            "first cold start request never returned HTTP 200; last response: {}",
            first_last_status
        ));
    }

    // Eventually idle monitor stops the instance and reports no instances.
    // idle_timeout=5s plus some slack for the monitor interval.
    let mut status_snapshot = serde_json::Value::Null;
    let idle_ok = wait_for(Duration::from_secs(30), || {
        let resp = server.send_command(&serde_json::json!({
            "command": "status",
            "app": app_id,
        }));
        status_snapshot = resp.clone();
        let Some(data) = resp.get("data") else {
            return false;
        };
        let Some(instances) = data.get("instances").and_then(|v| v.as_array()) else {
            return false;
        };
        instances.is_empty()
    });
    if !idle_ok {
        return Err(format!(
            "instance never scaled to zero after idle timeout; last status: {status_snapshot:?}"
        ));
    }

    // Request again should cold start again.
    let mut second_last_status = String::new();
    let second_ok = wait_for(Duration::from_secs(30), || {
        match server.https_status(host, "/") {
            Ok(200) => true,
            Ok(code) => {
                second_last_status = format!("status {code}");
                false
            }
            Err(e) => {
                second_last_status = e;
                false
            }
        }
    });
    if !second_ok {
        return Err(format!(
            "second cold start request never returned HTTP 200; last response: {}",
            second_last_status
        ));
    }

    Ok(())
}

#[test]
fn on_demand_startup_failure_does_not_hang() {
    if !bun_ok() {
        return;
    }
    if !can_bind_local_ports() {
        return;
    }

    let server = TestServer::start();
    let app_id = "failing-app/production";
    let app_v1_dir = server
        .data_dir()
        .join("apps")
        .join("failing-app")
        .join("production")
        .join("releases")
        .join("v1");
    fs::create_dir_all(&app_v1_dir).expect("create app v1 dir");
    write_bun_app(&app_v1_dir, "hello");

    let host = "failing.localhost";
    let resp = server.send_command(&serde_json::json!({
        "command": "deploy",
        "app": app_id,
        "version": "v1",
        "path": app_v1_dir.to_string_lossy(),
        "routes": [host],
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));

    let resp = server.send_command(&serde_json::json!({
        "command": "scale",
        "app": app_id,
        "instances": 0,
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));

    let app_dir = server
        .data_dir()
        .join("apps")
        .join("failing-app")
        .join("production")
        .join("releases")
        .join("v2");
    fs::create_dir_all(&app_dir).expect("create app dir");
    fs::create_dir_all(app_dir.join("src")).expect("create src dir");
    fs::write(
        app_dir.join("package.json"),
        r#"{"name":"test-app","scripts":{"dev":"bun src/index.ts"}}"#,
    )
    .expect("write package.json");
    fs::write(
        app_dir.join("src/index.ts"),
        r#"process.exit(1);
"#,
    )
    .expect("write failing app");
    support::package_bun_fixture(&app_dir, "src/index.ts", 300);

    let resp = server.send_command(&serde_json::json!({
        "command": "deploy",
        "app": app_id,
        "version": "v2",
        "path": app_dir.to_string_lossy(),
        "routes": [host],
    }));
    match resp.get("status").and_then(|s| s.as_str()) {
        Some("error") => {
            let message = resp.get("message").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                message.contains("Warm instance startup failed")
                    || message.contains("Invalid app release"),
                "unexpected deploy failure message: {resp:?}"
            );
        }
        Some("ok") => match server.https_status(host, "/") {
            Ok(502) => {}
            Ok(code) => panic!("expected 502 for failing on-demand startup, got HTTP {code}"),
            Err(err) => panic!("expected completed 502 response, got request error: {err}"),
        },
        other => panic!("unexpected deploy response status {other:?}: {resp:?}"),
    }
}
