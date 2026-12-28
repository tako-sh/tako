use super::super::validation::{validate_app_name, validate_route_pattern};
use super::super::*;

// ==================== Validation Tests ====================

#[test]
fn test_validate_app_name_valid() {
    assert!(validate_app_name("broker").is_err());
    assert!(validate_app_name("broker-api").is_ok());
    assert!(validate_app_name("my-app").is_ok());
    assert!(validate_app_name("api").is_ok());
    assert!(validate_app_name("my-app-123").is_ok());
    assert!(validate_app_name("a").is_ok());
}

#[test]
fn test_validate_app_name_empty() {
    assert!(validate_app_name("").is_err());
}

#[test]
fn test_validate_app_name_too_long() {
    let long_name = "a".repeat(64);
    assert!(validate_app_name(&long_name).is_err());
}

#[test]
fn test_validate_app_name_must_start_lowercase() {
    assert!(validate_app_name("My-app").is_err());
    assert!(validate_app_name("1app").is_err());
    assert!(validate_app_name("-app").is_err());
}

#[test]
fn test_validate_app_name_invalid_chars() {
    assert!(validate_app_name("my_app").is_err());
    assert!(validate_app_name("my.app").is_err());
    assert!(validate_app_name("my app").is_err());
    assert!(validate_app_name("MY-APP").is_err());
}

#[test]
fn test_validate_app_name_cannot_end_with_hyphen() {
    assert!(validate_app_name("my-app-").is_err());
}

#[test]
fn test_validate_route_pattern_valid() {
    assert!(validate_route_pattern("api.example.com").is_ok());
    assert!(validate_route_pattern("*.example.com").is_ok());
    assert!(validate_route_pattern("example.com/api/*").is_ok());
    assert!(validate_route_pattern("*.example.com/admin/*").is_ok());
}

#[test]
fn test_validate_route_pattern_empty() {
    assert!(validate_route_pattern("").is_err());
}

#[test]
fn test_validate_route_pattern_invalid_wildcard() {
    assert!(validate_route_pattern("api*.example.com").is_err());
    assert!(validate_route_pattern("*.foo*.example.com").is_err());
    assert!(validate_route_pattern("example.com/api/*/more").is_err());
    assert!(validate_route_pattern("example.com/api*").is_ok());
}

#[test]
fn test_validate_route_pattern_invalid_chars() {
    assert!(validate_route_pattern("api@example.com").is_err());
    assert!(validate_route_pattern("api example.com").is_err());
}

#[test]
fn test_cannot_have_both_route_and_routes() {
    let toml = r#"
[envs.production]
route = "api.example.com"
routes = ["staging.example.com"]
"#;
    assert!(TakoToml::parse(toml).is_err());
}

#[test]
fn test_validate_idle_timeout_cannot_be_zero() {
    let toml = r#"
[envs.production]
route = "api.example.com"
idle_timeout = 0
"#;
    assert!(TakoToml::parse(toml).is_err());
}

#[test]
fn test_parse_env_ssl_provider() {
    let toml = r#"
name = "app"

[envs.production]
route = "api.example.com"
ssl = "cloudflare"
"#;
    let config = TakoToml::parse(toml).unwrap();

    assert_eq!(
        config.get_ssl_provider("production"),
        tako_core::SslProvider::Cloudflare
    );
}

#[test]
fn test_parse_env_ssl_provider_rejects_unknown_value() {
    let toml = r#"
name = "app"

[envs.production]
route = "api.example.com"
ssl = "self-signed"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("unknown variant"));
}

#[test]
fn test_validate_assets_rejects_absolute_path() {
    let toml = r#"
assets = ["/tmp/assets"]
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("assets entry '/tmp/assets' must be relative to project root")
    );
}

#[test]
fn test_validate_assets_rejects_parent_directory_reference() {
    let toml = r#"
assets = ["../shared-assets"]
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(
        err.to_string()
            .contains("assets entry '../shared-assets' must not contain '..'")
    );
}

#[test]
fn test_validate_build_globs_reject_invalid_paths() {
    let absolute = r#"
[build]
include = ["/tmp/out/**"]
"#;
    let err = TakoToml::parse(absolute).unwrap_err();
    assert!(
        err.to_string()
            .contains("build.include entry '/tmp/out/**' must be relative to project root")
    );

    let parent = r#"
[build]
exclude = ["../secret/**"]
"#;
    let err = TakoToml::parse(parent).unwrap_err();
    assert!(
        err.to_string()
            .contains("build.exclude entry '../secret/**' must not contain '..'")
    );
}

#[test]
fn test_validate_container_rejects_invalid_paths() {
    let empty = r#"
container = ""
"#;
    let err = TakoToml::parse(empty).unwrap_err();
    assert!(err.to_string().contains("container cannot be empty"));

    let absolute = r#"
container = "/tmp/Dockerfile"
"#;
    let err = TakoToml::parse(absolute).unwrap_err();
    assert!(
        err.to_string()
            .contains("container must be a relative path")
    );

    let parent = r#"
container = "../Dockerfile"
"#;
    let err = TakoToml::parse(parent).unwrap_err();
    assert!(err.to_string().contains("container must not contain '..'"));
}

#[test]
fn test_validate_explicit_image_rejects_recipe_fields() {
    let main = r#"
container = "Dockerfile"
main = "server/index.mjs"
"#;
    let err = TakoToml::parse(main).unwrap_err();
    assert!(err.to_string().contains("cannot set main"));

    let assets = r#"
container = "Dockerfile"
assets = ["dist/client"]
"#;
    let err = TakoToml::parse(assets).unwrap_err();
    assert!(err.to_string().contains("cannot set assets"));

    let build = r#"
container = "Dockerfile"

[build]
run = "bun run build"
"#;
    let err = TakoToml::parse(build).unwrap_err();
    assert!(err.to_string().contains("cannot use [build]"));

    let build_stages = r#"
container = "Dockerfile"

[[build_stages]]
run = "bun run build"
"#;
    let err = TakoToml::parse(build_stages).unwrap_err();
    assert!(err.to_string().contains("cannot use [[build_stages]]"));
}

#[test]
fn test_validate_build_stage_cwd_rejects_absolute_paths() {
    let absolute = r#"
[[build_stages]]
cwd = "/tmp"
run = "bun run build"
"#;
    let err = TakoToml::parse(absolute).unwrap_err();
    assert!(
        err.to_string()
            .contains("'build_stages[0].cwd' must be relative")
    );
}

#[test]
fn test_validate_build_stage_cwd_allows_parent_within_root() {
    // cwd = "packages/../packages/ui" stays within root
    let toml = r#"
[[build_stages]]
cwd = "packages/../packages/ui"
run = "bun run build"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.build_stages[0].cwd,
        Some("packages/../packages/ui".to_string())
    );
}

#[test]
fn test_validate_build_stage_cwd_allows_parent_traversal() {
    // Parse-time validation allows ".." — escape check happens at deploy time
    // when the workspace root is known.
    let toml = r#"
[[build_stages]]
cwd = "../../sdk/javascript"
run = "bun run build"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(
        config.build_stages[0].cwd,
        Some("../../sdk/javascript".to_string())
    );
}

#[test]
fn test_validate_runtime_rejects_empty_and_unknown_values() {
    let empty = r#"
runtime = ""
"#;
    let err = TakoToml::parse(empty).unwrap_err();
    assert!(err.to_string().contains("runtime cannot be empty"));

    let unknown = r#"
runtime = "python"
"#;
    let err = TakoToml::parse(unknown).unwrap_err();
    assert!(
        err.to_string()
            .contains("Set runtime to bun, node, go, or rust")
    );

    for runtime in [
        "bun@",
        "go@1..26",
        "node@24@25",
        "rust@1.2.3.4",
        "node@24\nFROM scratch",
        "bun@1-alpine",
    ] {
        let err = TakoToml::parse(&format!("runtime = {runtime:?}")).unwrap_err();
        assert!(err.to_string().contains("numeric runtime version"));
    }
}

#[test]
fn node_and_nextjs_support_generated_images() {
    TakoToml::parse("runtime = 'node'").unwrap();
    for preset in ["nextjs", "nextjs@0123456"] {
        TakoToml::parse(&format!("runtime = 'node'\npreset = '{preset}'")).unwrap();
        assert!(TakoToml::parse(&format!("runtime = 'bun'\npreset = '{preset}'")).is_err());
    }
}

#[test]
fn invalid_image_and_install_settings_are_rejected() {
    for config in [
        "compile = 'true'",
        "runtime = 'node'\ncompile = true",
        "compile = true\ncontainer = 'Dockerfile'",
        "preset = 'nextjs'\ncompile = true",
        "install = true",
        "install = []",
        "install = [' ', 'install']",
        "install = ['pnpm', 123]",
        "install = 'npm ci'",
        "on_deploy = ['npm', 'ci']",
        "[deploy]\ninstall = 'npm ci'",
        "install = false\n[compose]\nfile = 'compose.yaml'",
        "[build]\ninstall = true",
        "[build]\ninstall = ''",
        "[build]\ninstall = false\n[[build_stages]]\nrun = 'npm run build'",
        "runtime = 'node'\n[build]\ncwd = 'frontend'\n[[build_stages]]\nrun = 'npm run build'",
        "[[build_stages]]\nrun = 'npm run build'\ninstall = true",
        "[[build_stages]]\nrun = 'npm run build'\ninstall = '  '",
        "[build]\nbuilder_image = '--platform=linux/amd64'",
        "[build]\nbuilder_image = 'node AS builder'",
        "[build]\nruntime_image = 'BUILD'",
        "[build]\nruntime_image = '$SNEAKY'",
        "[build]\nruntime_image = \"node\\nRUN exit 1\"",
        "[build]\nruntime_setup = ' '",
        "container = 'Dockerfile'\n[build]\nruntime_image = 'node:24'",
        "image = 'registry/app:prod'\n[build]\nbuilder_setup = 'npm i -g pnpm'",
    ] {
        assert!(TakoToml::parse(config).is_err(), "{config}");
    }
    TakoToml::parse("container = 'Dockerfile'\ninstall = ['npm', 'ci']").unwrap();
    TakoToml::parse("image = 'registry/app:prod'\ninstall = ['npm', 'ci']").unwrap();
    TakoToml::parse("runtime = 'go'\n[build]\ncwd = 'api'\n[[build_stages]]\nrun = 'go build'")
        .unwrap();
}

#[test]
fn test_validate_preset_rejects_namespaced_alias_in_tako_toml() {
    let raw = r#"
preset = "js/tanstack-start"
"#;
    let err = TakoToml::parse(raw).unwrap_err();
    assert!(
        err.to_string()
            .contains("preset must not include runtime namespace")
    );
}

#[test]
fn test_validate_preset_rejects_github_reference() {
    let raw = r#"
preset = "github:owner/repo/presets/custom.toml"
"#;
    let err = TakoToml::parse(raw).unwrap_err();
    assert!(
        err.to_string()
            .contains("github preset references are not supported")
    );
}

#[test]
fn test_validate_preset_rejects_go_and_rust_runtime_catalogs() {
    for config in [
        "runtime = \"go\"\npreset = \"vite\"",
        "runtime = \"rust\"\npreset = \"vite\"",
        "preset = \"go\"",
        "preset = \"rust\"",
        "preset = \"go@abc1234\"",
        "preset = \"rust@abc1234\"",
    ] {
        let err = TakoToml::parse(config).unwrap_err();
        assert!(
            err.to_string().contains("does not support build presets")
                || err.to_string().contains("is a runtime, not a preset"),
            "{config}: {err}"
        );
    }
}

#[test]
fn test_validate_preset_rejects_colon_references() {
    let raw = r#"
preset = "custom:tanstack-start"
"#;
    let err = TakoToml::parse(raw).unwrap_err();
    assert!(err.to_string().contains("':' references are not supported"));
}

#[test]
fn test_parse_rejects_non_table_build_property() {
    let toml = r#"
build = "bun run build"
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("'build' must be a table"));
}

#[test]
fn test_validate_main_rejects_empty_value() {
    let toml = r#"
main = "   "
"#;
    let err = TakoToml::parse(toml).unwrap_err();
    assert!(err.to_string().contains("main cannot be empty"));
}

#[test]
fn test_parse_app_root() {
    let toml = r#"
app_root = "app/server"
"#;
    let config = TakoToml::parse(toml).unwrap();
    assert_eq!(config.app_root.as_deref(), Some("app/server"));
    assert_eq!(config.js_app_root(), "app/server");
}

#[test]
fn test_js_app_root_defaults_to_src() {
    let config = TakoToml::default();
    assert_eq!(config.js_app_root(), "src");
}

#[test]
fn test_validate_app_root_rejects_empty_absolute_and_parent_paths() {
    let empty = r#"
app_root = ""
"#;
    let err = TakoToml::parse(empty).unwrap_err();
    assert!(err.to_string().contains("'app_root' cannot be empty"));

    let absolute = r#"
app_root = "/tmp/app"
"#;
    let err = TakoToml::parse(absolute).unwrap_err();
    assert!(
        err.to_string()
            .contains("'app_root' must be a relative path")
    );

    let parent = r#"
app_root = "../app"
"#;
    let err = TakoToml::parse(parent).unwrap_err();
    assert!(err.to_string().contains("'app_root' must not contain '..'"));
}

#[test]
fn generated_image_accepts_rust_and_validates_container_options() {
    let config = TakoToml::parse("runtime = 'rust'\n[container_options]\nport = 8080").unwrap();
    assert_eq!(config.container_options.port, 8080);
    assert!(TakoToml::parse("runtime = 'rust'\n[container_options]\nport = 0").is_err());
    assert!(TakoToml::parse("container = 'Dockerfile'\n[build]\ninclude = ['dist/**']").is_err());
}
