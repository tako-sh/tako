use super::*;
use crate::build::resolve_local_build_adapter;

#[test]
fn rust_project_ignores_an_ancestor_bun_workspace() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("bun.lock"), "").unwrap();
    let app = temp.path().join("packages").join("users");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("Cargo.toml"), "[package]\nname = \"users\"\n").unwrap();

    let cfg = TakoToml::default();
    assert_eq!(
        resolve_local_build_adapter(&app, &cfg).unwrap(),
        BuildAdapter::Rust
    );
    assert_eq!(resolve_dev_preset_ref(&app, &cfg).unwrap(), "rust");
    let command = vec!["cargo".to_string(), "run".to_string()];
    assert!(!uses_explicit_command_without_runtime_preset(&app, &cfg, Some(&command)).unwrap());
    let resolved = resolve_dev_run_command(
        &cfg,
        &crate::build::BuildPreset::default(),
        "app",
        BuildAdapter::Rust,
        false,
        &app,
        Some(&command),
    )
    .unwrap();
    assert_eq!(resolved, command);
    let default = resolve_dev_run_command(
        &cfg,
        &crate::build::BuildPreset::default(),
        "",
        BuildAdapter::Rust,
        false,
        &app,
        None,
    )
    .unwrap();
    assert_eq!(default, vec!["cargo", "run"]);
}

#[test]
fn rust_dev_uses_the_selected_binary_even_when_cargo_defaults_to_another() {
    let temp = TempDir::new().unwrap();
    let app = temp.path();
    std::fs::create_dir_all(app.join("src/bin")).unwrap();
    std::fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"users\"\nversion = \"0.1.0\"\ndefault-run = \"worker\"\n",
    )
    .unwrap();
    for bin in ["worker", "server"] {
        std::fs::write(app.join(format!("src/bin/{bin}.rs")), "fn main() {}").unwrap();
    }
    let mut cfg = TakoToml::default();
    for (configured, expected) in [(None, "worker"), (Some("server"), "server")] {
        cfg.main = configured.map(str::to_owned);
        let main = crate::commands::deploy::resolve_deploy_main(
            app,
            BuildAdapter::Rust,
            &cfg,
            Some("app"),
        )
        .unwrap();
        let command = resolve_dev_run_command(
            &cfg,
            &crate::build::BuildPreset::default(),
            &main,
            BuildAdapter::Rust,
            false,
            app,
            None,
        )
        .unwrap();
        assert_eq!(command, ["cargo", "run", "--bin", expected]);
    }
}

#[test]
fn a_local_bun_manifest_wins_over_a_mixed_cargo_project() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n",
    )
    .unwrap();
    std::fs::write(temp.path().join("package.json"), r#"{"name":"users"}"#).unwrap();
    std::fs::write(temp.path().join("bun.lock"), "").unwrap();
    let cfg = TakoToml {
        container: Some("Dockerfile".to_string()),
        ..Default::default()
    };

    assert_eq!(
        resolve_local_build_adapter(temp.path(), &cfg).unwrap(),
        BuildAdapter::Bun
    );
}

#[test]
fn a_rust_exporter_keeps_rust_startup_for_a_mixed_project() {
    let temp = TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join("examples")).unwrap();
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n",
    )
    .unwrap();
    std::fs::write(temp.path().join("package.json"), r#"{"name":"users"}"#).unwrap();
    std::fs::write(
        temp.path().join("examples/tako_schema.rs"),
        "fn main() {}\n",
    )
    .unwrap();
    let cfg = TakoToml::default();
    let command = vec!["cargo".to_string(), "run".to_string()];

    assert_eq!(
        resolve_local_build_adapter(temp.path(), &cfg).unwrap(),
        BuildAdapter::Rust
    );
    assert_eq!(resolve_dev_preset_ref(temp.path(), &cfg).unwrap(), "rust");
    assert!(
        !uses_explicit_command_without_runtime_preset(temp.path(), &cfg, Some(&command)).unwrap()
    );
}

#[test]
fn explicit_dev_command_resolves_a_configured_entrypoint() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        main: Some("target/debug/users".to_string()),
        dev: vec!["{main}".to_string()],
        ..Default::default()
    };

    let main = resolve_explicit_dev_main(temp.path(), &cfg, None).unwrap();
    assert_eq!(main, "target/debug/users");
    let command = resolve_dev_run_command(
        &cfg,
        &crate::build::BuildPreset::default(),
        &main,
        BuildAdapter::Unknown,
        false,
        temp.path(),
        None,
    )
    .unwrap();
    assert_eq!(
        command,
        vec![
            temp.path()
                .join("target/debug/users")
                .to_string_lossy()
                .to_string()
        ]
    );
}

#[test]
fn explicit_dev_command_reports_a_missing_entrypoint_for_main_expansion() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        dev: vec!["{main}".to_string()],
        ..Default::default()
    };

    let err = resolve_explicit_dev_main(temp.path(), &cfg, None).unwrap_err();
    assert!(err.contains("Set `main`"), "{err}");
}

#[test]
fn explicit_dev_command_may_omit_main_when_unused() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        dev: vec!["cargo".to_string(), "run".to_string()],
        ..Default::default()
    };

    assert_eq!(
        resolve_explicit_dev_main(temp.path(), &cfg, None).unwrap(),
        ""
    );
}

#[test]
fn explicit_command_runs_without_a_preset_for_an_unknown_runtime() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml::default();
    let command = vec!["cargo".to_string(), "run".to_string()];

    assert!(
        uses_explicit_command_without_runtime_preset(temp.path(), &cfg, Some(&command)).unwrap()
    );
    assert!(
        !uses_explicit_command_without_runtime_preset(temp.path(), &cfg, None).unwrap(),
        "without an explicit command Tako still needs a preset"
    );
}

#[test]
fn configured_dev_command_runs_without_a_preset_for_an_unknown_runtime() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        dev: vec!["cargo".to_string(), "run".to_string()],
        ..Default::default()
    };

    assert!(uses_explicit_command_without_runtime_preset(temp.path(), &cfg, None).unwrap());
}

#[test]
fn explicit_command_still_uses_a_configured_runtime_or_preset() {
    let temp = TempDir::new().unwrap();
    let command = vec!["cargo".to_string(), "run".to_string()];
    for cfg in [
        TakoToml {
            runtime: Some("bun".to_string()),
            ..Default::default()
        },
        TakoToml {
            preset: Some("vite".to_string()),
            ..Default::default()
        },
    ] {
        assert!(
            !uses_explicit_command_without_runtime_preset(temp.path(), &cfg, Some(&command))
                .unwrap()
        );
    }
}

#[test]
fn resolve_dev_preset_ref_explains_how_to_run_an_unknown_runtime() {
    let temp = TempDir::new().unwrap();

    let err = resolve_dev_preset_ref(temp.path(), &TakoToml::default()).unwrap_err();
    assert!(err.contains("tako dev -- cargo run"), "{err}");
    assert!(err.contains("set `dev`"), "{err}");
}

#[test]
fn resolve_dev_preset_ref_uses_build_adapter_override_when_preset_is_missing() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();
    let cfg = TakoToml {
        runtime: Some("bun".to_string()),
        ..Default::default()
    };

    assert_eq!(resolve_dev_preset_ref(temp.path(), &cfg).unwrap(), "bun");
}

#[test]
fn resolve_dev_preset_ref_qualifies_runtime_local_alias() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        runtime: Some("bun".to_string()),
        preset: Some("tanstack-start".to_string()),
        ..Default::default()
    };

    assert_eq!(
        resolve_dev_preset_ref(temp.path(), &cfg).unwrap(),
        "javascript/tanstack-start"
    );
}

#[test]
fn resolve_dev_preset_ref_errors_when_runtime_is_unknown_for_local_alias() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        preset: Some("tanstack-start".to_string()),
        ..Default::default()
    };

    let err = resolve_dev_preset_ref(temp.path(), &cfg).unwrap_err();
    assert!(err.contains("Cannot resolve preset"));
}

#[test]
fn resolve_dev_preset_ref_rejects_unknown_build_adapter_override() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml {
        runtime: Some("python".to_string()),
        ..Default::default()
    };

    let err = resolve_dev_preset_ref(temp.path(), &cfg).unwrap_err();
    assert!(err.contains("Invalid runtime"));
}

#[test]
fn resolve_effective_dev_build_adapter_uses_preset_group_when_detection_is_unknown() {
    let temp = TempDir::new().unwrap();
    let cfg = TakoToml::default();

    let adapter = resolve_effective_dev_build_adapter(temp.path(), &cfg, "bun").unwrap();
    assert_eq!(adapter, BuildAdapter::Bun);
}

#[test]
fn resolve_dev_run_command_uses_sdk_entrypoint_for_bun() {
    let preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
"#,
        "bun",
    )
    .unwrap();

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &TakoToml::default(),
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        false,
        pd,
        None,
    )
    .expect("runtime default dev command");

    assert_eq!(cmd[0], "bun");
    assert!(cmd.iter().any(|a| a.contains("entrypoints/bun-server.mjs")));
    assert!(cmd.last().unwrap().ends_with("src/index.ts"));
}

#[test]
fn docker_node_apps_require_an_explicit_dev_command() {
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join(".git"), "").unwrap();
    std::fs::write(project.path().join("package.json"), "{}").unwrap();
    let cfg = TakoToml::parse(r#"container = "Dockerfile""#).unwrap();
    let hint = resolve_dev_preset_ref(project.path(), &cfg).unwrap_err();
    assert!(hint.contains("tako dev -- node server.js"), "{hint}");

    let explicit = vec!["node".to_string(), "server.js".to_string()];
    assert!(
        uses_explicit_command_without_runtime_preset(project.path(), &cfg, Some(&explicit))
            .unwrap()
    );
    let command = resolve_dev_run_command(
        &cfg,
        &crate::build::BuildPreset::default(),
        "",
        BuildAdapter::Unknown,
        false,
        project.path(),
        Some(&explicit),
    )
    .unwrap();
    assert_eq!(command, explicit);
}

#[test]
fn explicit_docker_dev_command_ignores_a_parent_bun_workspace() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("bun.lock"), "").unwrap();
    let project = workspace.path().join("app");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("package.json"), "{}").unwrap();
    let cfg = TakoToml::parse(
        r#"
container = "Dockerfile"
dev = ["node", "node_modules/tako.sh/dist/entrypoints/node-dev.mjs", "src/index.js"]
"#,
    )
    .unwrap();
    assert!(uses_explicit_command_without_runtime_preset(&project, &cfg, None).unwrap());
}

#[test]
fn resolve_dev_run_command_preset_dev_overrides_runtime_default() {
    let mut preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
"#,
        "vite",
    )
    .unwrap();
    preset.dev = vec!["vite".to_string(), "dev".to_string()];

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &TakoToml::default(),
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        true,
        pd,
        None,
    )
    .expect("preset dev command");

    assert_eq!(cmd, vec!["vite", "dev"]);
}

#[test]
fn tanstack_start_bun_dev_resolves_to_bunx_bun_vite_dev_end_to_end() {
    let _lock = crate::paths::test_tako_home_env_lock();
    let previous = std::env::var_os("TAKO_HOME");
    let home = TempDir::new().unwrap();
    unsafe {
        std::env::set_var("TAKO_HOME", home.path());
    }

    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("bun.lock"), "").unwrap();
    std::fs::write(project.path().join("package.json"), r#"{"name":"demo"}"#).unwrap();

    let cfg = TakoToml {
        runtime: Some("bun".to_string()),
        preset: Some("tanstack-start".to_string()),
        ..Default::default()
    };

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let preset_ref = resolve_dev_preset_ref(project.path(), &cfg).unwrap();
    let (preset, _src) = runtime
        .block_on(crate::build::load_dev_build_preset(&preset_ref))
        .unwrap();

    let adapter = resolve_effective_dev_build_adapter(project.path(), &cfg, &preset_ref).unwrap();

    let cmd = resolve_dev_run_command(
        &cfg,
        &preset,
        "src/index.ts",
        adapter,
        true,
        project.path(),
        None,
    )
    .unwrap();

    match previous {
        Some(value) => unsafe { std::env::set_var("TAKO_HOME", value) },
        None => unsafe { std::env::remove_var("TAKO_HOME") },
    }

    assert_eq!(adapter, BuildAdapter::Bun);
    assert_eq!(preset_ref, "javascript/tanstack-start");
    assert_eq!(cmd, vec!["bun", "--bun", "./node_modules/.bin/vite", "dev"]);
}

#[test]
fn resolve_dev_run_command_uses_preset_runtime_override_for_bun() {
    let preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
dev = ["vite", "dev"]

[bun]
dev = ["bunx", "--bun", "vite", "dev"]
"#,
        "tanstack-start",
    )
    .unwrap();

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &TakoToml::default(),
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        true,
        pd,
        None,
    )
    .expect("preset runtime override command");

    assert_eq!(cmd, vec!["bunx", "--bun", "vite", "dev"]);
}

#[test]
fn resolve_dev_run_command_falls_back_to_preset_dev_when_runtime_override_missing() {
    let preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
dev = ["vite", "dev"]

[bun]
dev = ["bunx", "--bun", "vite", "dev"]
"#,
        "tanstack-start",
    )
    .unwrap();

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &TakoToml::default(),
        &preset,
        "src/index.ts",
        BuildAdapter::Unknown,
        true,
        pd,
        None,
    )
    .expect("preset default dev command without a runtime override");

    assert_eq!(cmd, vec!["vite", "dev"]);
}

#[test]
fn resolve_dev_run_command_config_dev_beats_runtime_override() {
    let preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
dev = ["vite", "dev"]

[bun]
dev = ["bunx", "--bun", "vite", "dev"]
"#,
        "tanstack-start",
    )
    .unwrap();

    let cfg = TakoToml {
        dev: vec!["custom".to_string(), "cmd".to_string()],
        ..Default::default()
    };

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &cfg,
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        true,
        pd,
        None,
    )
    .expect("config dev command");

    assert_eq!(cmd, vec!["custom", "cmd"]);
}

#[test]
fn resolve_dev_run_command_config_dev_overrides_preset() {
    let mut preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
"#,
        "vite",
    )
    .unwrap();
    preset.dev = vec!["vite".to_string(), "dev".to_string()];

    let cfg = TakoToml {
        dev: vec!["custom".to_string(), "cmd".to_string()],
        ..Default::default()
    };

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &cfg,
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        true,
        pd,
        None,
    )
    .expect("config dev command");

    assert_eq!(cmd, vec!["custom", "cmd"]);
}

#[test]
fn resolve_dev_run_command_cli_command_beats_config_and_preset() {
    let preset = parse_and_validate_preset(
        r#"
main = "src/index.ts"
dev = ["vite", "dev"]

[bun]
dev = ["bunx", "--bun", "vite", "dev"]
"#,
        "tanstack-start",
    )
    .unwrap();

    let cfg = TakoToml {
        dev: vec!["custom".to_string(), "cmd".to_string()],
        ..Default::default()
    };
    let override_cmd = vec![
        "npm".to_string(),
        "run".to_string(),
        "dev".to_string(),
        "--".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
    ];

    let pd = Path::new("/project");
    let cmd = resolve_dev_run_command(
        &cfg,
        &preset,
        "src/index.ts",
        BuildAdapter::Bun,
        true,
        pd,
        Some(&override_cmd),
    )
    .expect("cli dev command");

    assert_eq!(cmd, vec!["npm", "run", "dev", "--", "--host", "127.0.0.1"]);
}

#[test]
fn node_dev_starts_the_sdk_http_server() {
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("package.json"), "{}").unwrap();
    let cfg = TakoToml::default();
    assert_eq!(
        resolve_dev_preset_ref(project.path(), &cfg).unwrap(),
        "node"
    );
    let cmd = resolve_dev_run_command(
        &cfg,
        &crate::build::BuildPreset::default(),
        "index.js",
        BuildAdapter::Node,
        false,
        project.path(),
        None,
    )
    .unwrap();
    assert_eq!(cmd[0], "node");
    assert!(cmd[1].ends_with("entrypoints/node-server.mjs"));
    assert_eq!(Path::new(&cmd[2]), project.path().join("index.js"));
}

#[tokio::test]
async fn nextjs_dev_runs_the_sdk_with_a_managed_next_server() {
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("bun.lock"), "").unwrap();
    let mut cfg = TakoToml {
        preset: Some("nextjs".into()),
        ..Default::default()
    };
    let preset_ref = resolve_dev_preset_ref(project.path(), &cfg).unwrap();
    assert_eq!(preset_ref, "javascript/nextjs");
    let adapter = resolve_effective_dev_build_adapter(project.path(), &cfg, &preset_ref).unwrap();
    assert_eq!(adapter, BuildAdapter::Node);
    let (preset, _) = crate::build::load_dev_build_preset(&preset_ref)
        .await
        .unwrap();
    let resolve = |cfg: &TakoToml| {
        resolve_dev_run_command(
            cfg,
            &preset,
            preset.main.as_deref().unwrap(),
            adapter,
            true,
            project.path(),
            None,
        )
        .unwrap()
    };
    let cmd = resolve(&cfg);
    assert_eq!(cmd[0], "node");
    assert!(cmd[1].ends_with("entrypoints/node-server.mjs"));
    let module = std::fs::read_to_string(&cmd[2]).unwrap();
    assert!(module.contains("createNextjsFetchHandler"));
    assert!(module.contains("next/dist/bin/next"));
    assert!(!project.path().join(".next").exists());
    cfg.dev = vec!["custom".into()];
    assert_eq!(resolve(&cfg), ["custom"]);
}
