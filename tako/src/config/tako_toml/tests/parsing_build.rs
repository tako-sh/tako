use super::super::*;

#[test]
fn schemas_are_a_root_array_of_paths_or_http_urls() {
    let config=TakoToml::parse("schemas = [\"../mail/tako-schema.json\", \"https://example.com/users/v0/tako-schema.json\"]").unwrap();
    assert_eq!(config.schemas.len(), 2);
    for source in [
        "",
        " github:org/repo",
        "github:org/repo",
        "file:///etc/passwd",
        "https://user:password@example.com/schema",
        "https://example.com/schema#fragment",
    ] {
        assert!(
            TakoToml::parse(&format!(
                "schemas = [{}]",
                serde_json::to_string(source).unwrap()
            ))
            .is_err(),
            "{source}"
        );
    }
    assert!(TakoToml::parse("schemas = [1]").is_err());
    assert!(TakoToml::parse("schemas = \"a.json\"").is_err());
}

#[test]
fn test_parse_top_level_metadata_fields() {
    let toml = r#"
name = "my-app"
main = "server/index.mjs"
preset = "bun"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.name, Some("my-app".to_string()));
    assert_eq!(config.main, Some("server/index.mjs".to_string()));
    assert_eq!(config.preset, Some("bun".to_string()));
}

#[test]
fn test_parse_dev_command() {
    let toml = r#"
dev = ["vite", "dev"]
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.dev, vec!["vite".to_string(), "dev".to_string()]);
}

#[test]
fn test_parse_start_command() {
    let toml = r#"
start = ["./app", "--port-from-tako"]
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.start,
        vec!["./app".to_string(), "--port-from-tako".to_string()]
    );
}

#[test]
fn test_parse_start_command_rejects_empty_array() {
    let toml = r#"
start = []
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("'start' must be a non-empty array")
    );
}

#[test]
fn test_parse_container_release_file() {
    let toml = r#"
runtime = "go"
container = "Dockerfile"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.container, Some("Dockerfile".to_string()));
}

#[test]
fn test_parse_environment_source_ip_mode() {
    let toml = r#"
name = "app"

[envs.production]
route = "example.com"
servers = ["prod"]
source_ip = "cloudflare-proxy"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.envs["production"].source_ip,
        Some(tako_core::SourceIpMode::CloudflareProxy)
    );
    assert_eq!(
        config.get_source_ip_mode("production"),
        tako_core::SourceIpMode::CloudflareProxy
    );
}

#[test]
fn test_parse_environment_trusted_proxy_source_ip_mode() {
    let toml = r#"
name = "app"

[envs.production]
route = "example.com"
servers = ["prod"]
source_ip = "trusted-proxy"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.envs["production"].source_ip,
        Some(tako_core::SourceIpMode::TrustedProxy)
    );
    assert_eq!(
        config.get_source_ip_mode("production"),
        tako_core::SourceIpMode::TrustedProxy
    );
}

#[test]
fn omitted_environment_source_ip_defaults_to_auto() {
    let toml = r#"
name = "app"

[envs.production]
route = "example.com"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.get_source_ip_mode("production"),
        tako_core::SourceIpMode::Auto
    );
}

#[test]
fn parse_unknown_environment_source_ip_mode_errors() {
    let toml = r#"
name = "app"

[envs.production]
route = "example.com"
source_ip = "unknown"
"#;

    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("unknown"));
}

#[test]
fn test_parse_build_arrays() {
    let toml = r#"
assets = ["public-assets", "shared/images"]

[build]
include = [".output/**", "dist/**"]
exclude = ["**/*.map"]
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.build.include,
        vec![".output/**".to_string(), "dist/**".to_string()]
    );
    assert_eq!(config.build.exclude, vec!["**/*.map".to_string()]);
    assert_eq!(
        config.assets,
        vec!["public-assets".to_string(), "shared/images".to_string()]
    );
    assert!(config.build_stages.is_empty());
}

#[test]
fn test_parse_build_stages() {
    let toml = r#"
[[build_stages]]
run = "bun run build"

[[build_stages]]
name = "frontend-assets"
cwd = "frontend"
install = "bun install"
run = "bun run build"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.build_stages.len(), 2);
    assert_eq!(config.build_stages[0].name, None);
    assert_eq!(config.build_stages[0].cwd, None);
    assert_eq!(config.build_stages[0].install, None);
    assert_eq!(config.build_stages[0].run, "bun run build");
    assert!(config.build_stages[0].exclude.is_empty());
    assert_eq!(
        config.build_stages[1],
        BuildStage {
            name: Some("frontend-assets".to_string()),
            cwd: Some("frontend".to_string()),
            install: Some(Install::Command("bun install".to_string())),
            run: "bun run build".to_string(),
            exclude: Vec::new(),
        }
    );
}

#[test]
fn test_parse_build_stages_with_exclude() {
    let toml = r#"
[[build_stages]]
name = "rust-service"
cwd = "rust-service"
run = "cargo build --release"
exclude = ["target/debug/**"]

[[build_stages]]
name = "frontend"
cwd = "apps/web"
install = "bun install"
run = "bun run build"
exclude = ["**/*.map", "node_modules/**"]
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.build_stages.len(), 2);
    assert_eq!(
        config.build_stages[0].exclude,
        vec!["target/debug/**".to_string()]
    );
    assert_eq!(
        config.build_stages[1].exclude,
        vec!["**/*.map".to_string(), "node_modules/**".to_string()]
    );
}

#[test]
fn test_build_stages_exclude_rejects_absolute_paths() {
    let toml = r#"
[[build_stages]]
run = "cargo build"
exclude = ["/tmp/out/**"]
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("build_stages[0].exclude entry '/tmp/out/**' must be relative")
    );
}

#[test]
fn test_build_stages_exclude_rejects_parent_traversal() {
    let toml = r#"
[[build_stages]]
run = "cargo build"
exclude = ["../secret/**"]
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("build_stages[0].exclude entry '../secret/**' must not contain '..'")
    );
}

#[test]
fn test_build_include_applies_with_stages() {
    let toml = r#"
[build]
include = ["dist/**"]

[[build_stages]]
run = "bun run build"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.build.include, ["dist/**"]);
    assert_eq!(config.build_stages[0].run, "bun run build");
}

#[test]
fn test_parse_build_stages_requires_run() {
    let toml = r#"
[[build_stages]]
name = "frontend-assets"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("'build_stages[0].run' is required")
    );
}

#[test]
fn test_parse_build_stages_rejects_empty_run() {
    let toml = r#"
[[build_stages]]
run = "   "
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("'build_stages[0].run' cannot be empty")
    );
}

#[test]
fn test_parse_build_stages_rejects_non_table_entries() {
    let toml = r#"
build_stages = ["bun run build"]
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("'build_stages[0]' must be a table")
    );
}

#[test]
fn test_parse_build_stages_rejects_unknown_keys() {
    let toml = r#"
[[build_stages]]
command = "bun run build"
run = "bun run build"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("Unknown key 'build_stages[0].command'")
    );
}

#[test]
fn test_build_stages_mutually_exclusive_with_build_run() {
    let toml = r#"
[build]
run = "bun run build"

[[build_stages]]
run = "bun run other"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("mutually exclusive"));
}

#[test]
fn test_build_stages_require_per_stage_excludes() {
    let toml = r#"
[build]
exclude = ["private/**"]

[[build_stages]]
run = "bun run build"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("Cannot use [build].exclude"));
}

#[test]
fn test_parse_runtime() {
    let toml = r#"
runtime = "bun"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.runtime, Some("bun".to_string()));
}

#[test]
fn test_parse_rejects_unknown_top_level_keys() {
    let top_level_adapter = r#"
adapter = "node"
"#;
    let err = TakoToml::parse(top_level_adapter).unwrap_err();
    assert!(err.to_string().contains("Unknown key 'adapter'"));

    let top_level_dist = r#"
dist = ".tako/dist"
"#;
    let err = TakoToml::parse(top_level_dist).unwrap_err();
    assert!(err.to_string().contains("Unknown key 'dist'"));

    // `servers` is now a valid top-level key (hosts `[servers.X.workflows]`).
    // Use a different unknown key to confirm rejection still happens.
    let top_level_broker = r#"
broker = "redis"
"#;
    let err = TakoToml::parse(top_level_broker).unwrap_err();
    assert!(err.to_string().contains("Unknown key 'broker'"));
}

#[test]
fn test_parse_accepts_top_level_assets() {
    let toml = r#"
assets = ["dist/client"]
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.assets, vec!["dist/client".to_string()]);
}

#[test]
fn test_parse_accepts_top_level_preset() {
    let toml = r#"
preset = "tanstack-start"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.preset, Some("tanstack-start".to_string()));
}

#[test]
fn test_parse_rejects_unknown_build_keys() {
    let build_adapter = r#"
[build]
adapter = "bun"
"#;
    let err = TakoToml::parse(build_adapter).unwrap_err();
    assert!(err.to_string().contains("Unknown key 'build.adapter'"));

    // preset is now top-level, not under [build]
    let build_preset = r#"
[build]
preset = "bun"
"#;
    let err = TakoToml::parse(build_preset).unwrap_err();
    assert!(err.to_string().contains("Unknown key 'build.preset'"));
}

#[test]
fn compiled_bun_requires_a_program_file_capable_version() {
    for pin in ["0", "0.9.0", "1.0", "1.4.5"] {
        let runtime = format!("runtime = 'bun@{pin}'");
        assert!(TakoToml::parse(&runtime).is_ok());
        let err = TakoToml::parse(&format!("{runtime}\ncompile = true")).unwrap_err();
        assert!(err.to_string().contains("requires Bun 1.5 or later"));
    }
    for pin in ["1", "1.5", "1.5.0", "1.10", "2"] {
        assert!(TakoToml::parse(&format!("runtime = 'bun@{pin}'\ncompile = true")).is_ok());
    }
}

#[test]
fn image_and_install_settings_distinguish_defaults_from_false() {
    let defaults = TakoToml::parse("runtime = 'bun'").unwrap();
    assert!(!defaults.compile);
    assert_eq!(defaults.install, None);
    assert_eq!(defaults.build.install, None);

    let compiled = TakoToml::parse("runtime = 'bun'\ncompile = true\ninstall = false").unwrap();
    assert!(compiled.compile);
    assert_eq!(compiled.install, Some(Install::Disabled));

    let app = TakoToml::parse(
        r#"
runtime = "node"
install = ["pnpm", "install", "--prod", "--frozen-lockfile"]
[build]
install = false
builder_image = "registry.example.org:5000/tools/node:24"
runtime_image = "node:24-slim"
builder_setup = "corepack enable"
runtime_setup = "npm i -g pnpm@10"
"#,
    )
    .unwrap();
    assert_eq!(
        app.install,
        Some(Install::Command(vec![
            "pnpm".into(),
            "install".into(),
            "--prod".into(),
            "--frozen-lockfile".into()
        ]))
    );
    assert_eq!(app.build.install, Some(Install::Disabled));
    assert_eq!(
        app.build.builder_image.as_deref(),
        Some("registry.example.org:5000/tools/node:24")
    );
    assert_eq!(app.build.runtime_image.as_deref(), Some("node:24-slim"));
    assert_eq!(app.build.builder_setup.as_deref(), Some("corepack enable"));
    assert_eq!(app.build.runtime_setup.as_deref(), Some("npm i -g pnpm@10"));
    let serialized = toml::to_string(&app.build).unwrap();
    assert!(serialized.contains("install = false"));
    assert_eq!(
        toml::from_str::<BuildConfig>(&serialized).unwrap(),
        app.build
    );

    let staged = TakoToml::parse(
        r#"
[build]
builder_image = "node:24"

[[build_stages]]
install = false
run = "npm run build"
"#,
    )
    .unwrap();
    assert_eq!(staged.build_stages[0].install, Some(Install::Disabled));
}
