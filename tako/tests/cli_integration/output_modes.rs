use crate::support::*;

#[test]
fn dry_run_rejects_unsupported_mutations_before_dispatch() {
    let temp = TempDir::new().unwrap();
    let project = temp.path();
    for command in [
        &["uninstall"][..],
        &["release", "rollback", "v1"],
        &["network", "server", "reload", "edge"],
        &["secret", "set", "TOKEN"],
        &["generate"],
    ] {
        let mut args = vec!["--json", "--dry-run"];
        args.extend_from_slice(command);
        let output = run_tako_with_env(&args, project, project, project);
        assert!(!output.status.success(), "{args:?}");
        let error: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .ends_with(" does not support --dry-run"),
            "{args:?}: {}",
            stderr_str(&output)
        );
    }
    assert_eq!(fs::read_dir(project).unwrap().count(), 0);
}

#[test]
fn ci_flag_disables_ansi_colors() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();

    // Create a minimal project that will produce some output
    let tako_dir = project_dir.join(".tako");
    fs::create_dir_all(&tako_dir).unwrap();
    fs::write(tako_dir.join("config.toml"), "").unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako"));
    cmd.env_remove("RUST_LOG");
    cmd.args(["--ci", "network", "server", "list"])
        .current_dir(project_dir)
        .env("HOME", project_dir)
        .env("TAKO_HOME", &tako_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_coverage_env(&mut cmd);
    let output = cmd.output().expect("Failed to run tako command");

    assert!(output.status.success());

    let combined = format!("{}{}", stdout_str(&output), stderr_str(&output));
    // CI mode should have no ANSI escape sequences
    assert!(
        !combined.contains("\x1b["),
        "CI mode should not contain ANSI escape codes: {combined}"
    );
}

#[test]
fn verbose_flag_produces_timestamped_output() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();

    let tako_dir = project_dir.join(".tako");
    fs::create_dir_all(&tako_dir).unwrap();
    fs::write(tako_dir.join("config.toml"), "").unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako"));
    cmd.env_remove("RUST_LOG");
    cmd.args(["--verbose", "network", "server", "list"])
        .current_dir(project_dir)
        .env("HOME", project_dir)
        .env("TAKO_HOME", &tako_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_coverage_env(&mut cmd);
    let output = cmd.output().expect("Failed to run tako command");

    assert!(output.status.success());

    let err = stderr_str(&output);
    // Verbose output should contain timestamp-prefixed lines (HH:MM:SS)
    let has_timestamp = err.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.len() >= 8 && trimmed.as_bytes()[2] == b':' && trimmed.as_bytes()[5] == b':'
    });
    assert!(
        has_timestamp,
        "Verbose mode should produce timestamped log lines on stderr: {err}"
    );
}

#[test]
fn ci_and_verbose_combined() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();

    let tako_dir = project_dir.join(".tako");
    fs::create_dir_all(&tako_dir).unwrap();
    fs::write(tako_dir.join("config.toml"), "").unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako"));
    cmd.env_remove("RUST_LOG");
    cmd.args(["--ci", "--verbose", "network", "server", "list"])
        .current_dir(project_dir)
        .env("HOME", project_dir)
        .env("TAKO_HOME", &tako_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_coverage_env(&mut cmd);
    let output = cmd.output().expect("Failed to run tako command");

    assert!(output.status.success());

    let err = stderr_str(&output);
    // CI mode skips timestamps (CI systems add their own) and ANSI codes
    let has_timestamp = err.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.len() >= 8 && trimmed.as_bytes()[2] == b':' && trimmed.as_bytes()[5] == b':'
    });
    assert!(
        !has_timestamp,
        "CI mode should not produce timestamps (CI systems add their own): {err}"
    );
    assert!(
        !err.contains("\x1b["),
        "CI+verbose should not contain ANSI codes: {err}"
    );
}

#[test]
fn verbose_output_goes_to_stderr() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();

    let tako_dir = project_dir.join(".tako");
    fs::create_dir_all(&tako_dir).unwrap();
    fs::write(tako_dir.join("config.toml"), "").unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako"));
    cmd.env_remove("RUST_LOG");
    cmd.args(["--verbose", "network", "server", "list"])
        .current_dir(project_dir)
        .env("HOME", project_dir)
        .env("TAKO_HOME", &tako_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_coverage_env(&mut cmd);
    let output = cmd.output().expect("Failed to run tako command");

    assert!(output.status.success());

    let err = stderr_str(&output);
    // Verbose log lines should be on stderr, not stdout
    assert!(!err.is_empty(), "Verbose output should appear on stderr");
}

#[test]
fn json_version_outputs_structured_stdout() {
    let temp = TempDir::new().unwrap();
    let output = run_tako(&["--json", "version"], temp.path());

    assert!(output.status.success());
    assert!(
        stderr_str(&output).is_empty(),
        "version JSON should not write progress: {}",
        stderr_str(&output)
    );

    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "version");
    assert!(value["version"].as_str().is_some());
}

#[test]
fn json_status_without_servers_outputs_empty_server_list() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();
    let tako_home = project_dir.join(".tako-home");
    fs::create_dir_all(&tako_home).unwrap();
    fs::write(tako_home.join("config.toml"), "").unwrap();

    let output = run_tako_with_env(&["--json", "status"], project_dir, project_dir, &tako_home);

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "status");
    assert_eq!(value["servers"].as_array().unwrap().len(), 0);
}

#[test]
fn json_doctor_outputs_structured_stdout_without_human_report() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();
    let tako_home = project_dir.join(".tako-home");
    fs::create_dir_all(&tako_home).unwrap();

    let output = run_tako_with_env(&["--json", "doctor"], project_dir, project_dir, &tako_home);

    assert!(output.status.success(), "{}", stderr_str(&output));
    assert!(
        !stderr_str(&output).contains("Directory where Tako stores"),
        "doctor JSON should not print the human report: {}",
        stderr_str(&output)
    );

    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "doctor");
    assert!(value["paths"]["config"].as_str().is_some());
    assert!(value["ca"]["status"].as_str().is_some());
    assert!(value["dev_server"]["status"].as_str().is_some());
    assert!(value["apps"].as_array().is_some());
}

#[test]
fn json_servers_list_outputs_servers_array() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();
    let tako_home = project_dir.join(".tako-home");
    fs::create_dir_all(&tako_home).unwrap();
    fs::write(tako_home.join("config.toml"), "").unwrap();

    let output = run_tako_with_env(
        &["--json", "network", "server", "list"],
        project_dir,
        project_dir,
        &tako_home,
    );

    assert!(output.status.success(), "{}", stderr_str(&output));
    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "network server list");
    assert_eq!(value["servers"].as_array().unwrap().len(), 0);
}

#[test]
fn json_secrets_list_outputs_secrets_array() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();
    fs::write(
        project_dir.join("tako.toml"),
        r#"
name = "test-app"
runtime = "bun"
main = "index.ts"
"#,
    )
    .unwrap();

    let output = run_tako(&["--json", "secret", "list"], project_dir);

    assert!(output.status.success(), "{}", stderr_str(&output));
    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "secret");
    assert_eq!(value["secrets"].as_array().unwrap().len(), 0);
}

#[test]
fn json_credentials_list_outputs_credentials_array() {
    let temp = TempDir::new().unwrap();
    let project_dir = temp.path();
    fs::write(
        project_dir.join("tako.toml"),
        r#"
name = "test-app"
runtime = "bun"
main = "index.ts"
"#,
    )
    .unwrap();

    let output = run_tako(&["--json", "credential", "list"], project_dir);

    assert!(output.status.success(), "{}", stderr_str(&output));
    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "credential");
    assert!(value["credentials"].as_array().is_some());
}

#[test]
fn json_dev_list_outputs_apps_array_without_logo() {
    let temp = TempDir::new().unwrap();
    let output = run_tako(&["--json", "dev", "list"], temp.path());

    assert!(output.status.success());
    let stdout = stdout_str(&output);
    assert!(
        !stdout.contains('▀'),
        "JSON stdout must not include the logo: {stdout}"
    );
    assert!(
        !stdout.contains("NAME"),
        "JSON stdout must not include the table header: {stdout}"
    );
    assert!(
        !stderr_str(&output).contains("TRACE"),
        "JSON mode should not print TRACE progress: {}",
        stderr_str(&output)
    );

    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "dev");
    assert_eq!(value["apps"].as_array().unwrap().len(), 0);
}

#[test]
fn json_failures_output_structured_error_stdout() {
    let temp = TempDir::new().unwrap();
    let output = run_tako(&["--json", "deploy"], temp.path());

    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_str(stdout_str(&output).trim()).unwrap();
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tako.toml")
    );
    assert!(
        stderr_str(&output).contains("ERROR"),
        "human-readable error should still go to stderr: {}",
        stderr_str(&output)
    );
}

#[test]
fn json_status_in_a_project_keeps_the_human_summary_off_stderr() {
    let temp = TempDir::new().unwrap();
    let project = temp.path();
    setup_minimal_bun_project(project);
    fs::write(
        project.join("tako.toml"),
        "name = \"example\"\nruntime = \"bun\"\nmain = \"index.ts\"\n",
    )
    .unwrap();
    let output = run_tako_with_env(
        &["status", "--json"],
        project,
        project,
        &project.join(".tako-home"),
    );
    assert!(output.status.success(), "{}", stderr_str(&output));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "status");
    assert!(value["project"].is_object(), "{value}");
    assert!(output.stderr.is_empty(), "{}", stderr_str(&output));
}

#[test]
fn json_missing_targets_and_unconfirmed_removals_never_report_success() {
    let temp = TempDir::new().unwrap();
    let cwd = temp.path();
    for args in [
        &["--json", "network", "server", "revoke", "absent", "--yes"][..],
        &["--json", "network", "server", "upgrade"],
        &["--json", "uninstall"],
    ] {
        let output = run_tako_with_env(args, cwd, cwd, &cwd.join(".tako-home"));
        assert!(!output.status.success(), "{args:?}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], false);
        let error = value["error"]["message"].as_str().unwrap();
        assert!(stderr_str(&output).contains(error), "{args:?}: {error}");
    }
}

#[test]
fn json_generic_success_uses_canonical_command_for_an_alias() {
    let temp = TempDir::new().unwrap();
    let cwd = temp.path();
    setup_minimal_bun_project(cwd);
    fs::write(
        cwd.join("tako.toml"),
        "name = \"example\"\nruntime = \"bun\"\nmain = \"index.ts\"\n",
    )
    .unwrap();
    let output = run_tako_with_env(&["--json", "g"], cwd, cwd, &cwd.join(".tako-home"));
    assert!(output.status.success(), "{}", stderr_str(&output));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result, serde_json::json!({"ok":true, "command":"generate"}));
}

#[test]
fn mcp_dry_run_error_keeps_protocol_stdout_empty() {
    let temp = TempDir::new().unwrap();
    let output = run_tako(&["mcp", "--json", "--dry-run"], temp.path());
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(stderr_str(&output).contains("MCP is a stdio service"));
}

#[test]
fn database_previews_report_the_plan_without_touching_the_project() {
    let temp = TempDir::new().unwrap();
    let cwd = temp.path();
    fs::write(
        cwd.join("tako.toml"),
        r#"name = "shop"
[envs.development]
db = { main = "orders" }
"#,
    )
    .unwrap();
    for command in [
        &["migration", "new", "add orders"][..],
        &["migration", "apply", "--local"],
        &["reset", "orders", "--local"],
    ] {
        let mut args = vec!["--json", "--dry-run", "db"];
        args.extend_from_slice(command);
        let output = run_tako_with_env(&args, cwd, cwd, &cwd.join(".home"));
        assert!(output.status.success(), "{args:?} {}", stderr_str(&output));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["dry_run"], true, "{args:?} {value}");
        assert_eq!(fs::read_dir(cwd).unwrap().count(), 1, "{args:?}");
    }
}
