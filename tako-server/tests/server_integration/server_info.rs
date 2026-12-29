use super::*;

#[test]
fn test_server_info_includes_pid() {
    if !require_localhost_bind() {
        return;
    }

    let server = TestServer::start();
    let response = server.send_command(&serde_json::json!({ "command": "server_info" }));
    assert_eq!(response.get("status").and_then(|s| s.as_str()), Some("ok"));

    let pid = response
        .get("data")
        .and_then(|d| d.get("pid"))
        .and_then(|p| p.as_u64())
        .expect("server_info response should include data.pid");

    // The PID should match the child process we spawned
    let child_pid = server.child.as_ref().unwrap().id();
    assert_eq!(pid, child_pid as u64);
}

#[test]
fn test_sigterm_exits_after_shutdown_drain() {
    if !require_localhost_bind() {
        return;
    }

    let mut server = TestServer::start();
    let pid = server
        .child
        .as_ref()
        .expect("server child should be tracked")
        .id();

    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }

    let child = server
        .child
        .as_mut()
        .expect("server child should still be tracked");
    let status = wait_for_child_exit(child, Duration::from_secs(15))
        .expect("server should exit promptly after SIGTERM shutdown drain");
    server.child = None;

    assert!(
        status.success(),
        "SIGTERM shutdown should exit cleanly, got {status}"
    );
}

#[test]
fn test_upgrade_mode_enter_exit() {
    if !require_localhost_bind() {
        return;
    }

    let server = TestServer::start();

    // Enter upgrading mode
    let resp = server.send_command(&serde_json::json!({
        "command": "enter_upgrading",
        "owner": "test-owner"
    }));
    assert_eq!(
        resp.get("status").and_then(|s| s.as_str()),
        Some("ok"),
        "enter_upgrading should succeed: {resp}"
    );

    // Verify server_info reflects upgrading mode
    let info = server.send_command(&serde_json::json!({ "command": "server_info" }));
    let mode = info
        .get("data")
        .and_then(|d| d.get("mode"))
        .and_then(|m| m.as_str())
        .expect("server_info should include mode");
    assert_eq!(mode, "upgrading", "mode should be upgrading: {info}");

    // Exit upgrading mode
    let resp = server.send_command(&serde_json::json!({
        "command": "exit_upgrading",
        "owner": "test-owner"
    }));
    assert_eq!(
        resp.get("status").and_then(|s| s.as_str()),
        Some("ok"),
        "exit_upgrading should succeed: {resp}"
    );

    // Verify server_info shows normal mode
    let info = server.send_command(&serde_json::json!({ "command": "server_info" }));
    let mode = info
        .get("data")
        .and_then(|d| d.get("mode"))
        .and_then(|m| m.as_str())
        .expect("server_info should include mode");
    assert_eq!(mode, "normal", "mode should be normal: {info}");
}

#[test]
fn test_upgrade_mode_rejects_concurrent_owners() {
    if !require_localhost_bind() {
        return;
    }

    let server = TestServer::start();

    // First owner enters upgrading
    let resp = server.send_command(&serde_json::json!({
        "command": "enter_upgrading",
        "owner": "owner-a"
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));

    // Second owner should be rejected
    let resp = server.send_command(&serde_json::json!({
        "command": "enter_upgrading",
        "owner": "owner-b"
    }));
    assert_eq!(
        resp.get("status").and_then(|s| s.as_str()),
        Some("error"),
        "concurrent enter_upgrading by different owner should fail: {resp}"
    );
    let msg = resp.get("message").and_then(|m| m.as_str()).unwrap_or("");
    assert!(
        msg.contains("already upgrading"),
        "error should mention already upgrading: {msg}"
    );

    // Clean up: first owner exits
    let resp = server.send_command(&serde_json::json!({
        "command": "exit_upgrading",
        "owner": "owner-a"
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));
}

#[test]
fn agent_crash_clears_stale_upgrade_lock_and_preserves_proxy() {
    if !require_localhost_bind() {
        return;
    }

    let mut server = TestServer::start();

    // Enter upgrading mode (sets mode + acquires lock).
    let resp = server.send_command(&serde_json::json!({
        "command": "enter_upgrading",
        "owner": "controller-a"
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));

    // Verify we're in upgrading mode.
    let info = server.send_command(&serde_json::json!({ "command": "server_info" }));
    let mode = info
        .get("data")
        .and_then(|d| d.get("mode"))
        .and_then(|m| m.as_str())
        .unwrap();
    assert_eq!(mode, "upgrading");

    let mut child = server.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let pid = server.proxy.0.id();
    assert!(server.http_get("/").unwrap().contains("HTTP/"));
    let mut next = spawn_test_server(
        &server.socket_path,
        server.data_dir.path(),
        server.http_port,
        server.tls_port,
    );
    wait_for_server_socket(&server.socket_path, &mut next).unwrap();
    server.child = Some(next);
    assert_eq!(pid, server.proxy.0.id());
    assert!(server.proxy.0.try_wait().unwrap().is_none());
    assert!(server.http_get("/").unwrap().contains("HTTP/"));

    // With no upgrade handoff marker, the new process treats the lock as stale.
    let info = server.send_command(&serde_json::json!({ "command": "server_info" }));
    let mode = info
        .get("data")
        .and_then(|d| d.get("mode"))
        .and_then(|m| m.as_str())
        .unwrap();
    assert_eq!(
        mode, "normal",
        "server should reset to normal mode after an ordinary reload"
    );

    // A new owner can acquire immediately (no stale-lock wait).
    let resp = server.send_command(&serde_json::json!({
        "command": "enter_upgrading",
        "owner": "new-cli"
    }));
    assert_eq!(
        resp.get("status").and_then(|s| s.as_str()),
        Some("ok"),
        "new owner should acquire the upgrade lock after reload: {resp}"
    );

    let resp = server.send_command(&serde_json::json!({
        "command": "exit_upgrading",
        "owner": "new-cli"
    }));
    assert_eq!(resp.get("status").and_then(|s| s.as_str()), Some("ok"));
}
