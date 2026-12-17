use crate::build::BuildAdapter;
use crate::config::TakoToml;

use super::super::{init_adapter, non_interactive::run_non_interactive};

#[test]
fn init_uses_existing_config_runtime() {
    let project = tempfile::tempdir().unwrap();
    let existing = TakoToml {
        runtime: Some("go".to_string()),
        ..Default::default()
    };
    assert_eq!(
        init_adapter(project.path(), Some(&existing)).unwrap(),
        BuildAdapter::Go
    );
}

#[test]
fn init_detects_cargo_project_as_rust() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let adapter = init_adapter(root, None).unwrap();
    assert_eq!(adapter, BuildAdapter::Rust);
    let config_path = root.join("tako.toml");
    run_non_interactive(root, &config_path, adapter, None).unwrap();
    let config = TakoToml::load_from_file(&config_path).unwrap();
    assert_eq!(config.runtime.as_deref(), Some("rust"));
    assert_eq!(config.main.as_deref(), Some("users"));
}

#[test]
fn init_uses_the_canonical_rust_exporter_resolution_for_mixed_projects() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::create_dir_all(root.join("examples")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("package.json"), r#"{"name":"users"}"#).unwrap();
    std::fs::write(root.join("bun.lock"), "").unwrap();
    std::fs::write(root.join("examples/tako_schema.rs"), "fn main() {}\n").unwrap();
    assert_eq!(init_adapter(root, None).unwrap(), BuildAdapter::Rust);
}

#[test]
fn init_rejects_ambiguous_rust_targets_without_existing_main() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::create_dir_all(root.join("src/bin")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("src/bin/admin.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let adapter = init_adapter(root, None).unwrap();
    let error = run_non_interactive(root, &root.join("tako.toml"), adapter, None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Cannot infer a single Cargo binary target"),
        "{error}"
    );
    assert!(!root.join("tako.toml").exists());
}

#[test]
fn init_preserves_existing_rust_main_for_ambiguous_targets() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::create_dir_all(root.join("src/bin")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("src/bin/admin.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"users\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let existing = TakoToml {
        runtime: Some("rust".to_string()),
        main: Some("admin".to_string()),
        ..Default::default()
    };
    let config_path = root.join("tako.toml");
    run_non_interactive(root, &config_path, BuildAdapter::Rust, Some(&existing)).unwrap();
    let config = TakoToml::load_from_file(&config_path).unwrap();
    assert_eq!(config.main.as_deref(), Some("admin"));
}

#[test]
fn init_defaults_empty_project_to_bun() {
    let project = tempfile::tempdir().unwrap();
    assert_eq!(
        init_adapter(project.path(), None).unwrap(),
        BuildAdapter::Bun
    );
}

#[test]
fn init_selects_node_or_an_existing_dockerfile() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(root.join(".git"), "").unwrap();
    std::fs::write(root.join("package.json"), r#"{"name":"node-app"}"#).unwrap();
    let node = init_adapter(root, None).unwrap();
    assert_eq!(node, BuildAdapter::Node);
    let node_path = root.join("node.toml");
    run_non_interactive(root, &node_path, node, None).unwrap();
    let config = TakoToml::load_from_file(&node_path).unwrap();
    assert_eq!(config.runtime.as_deref(), Some("node"));
    assert!(config.main.is_none());
    std::fs::write(root.join("Dockerfile"), "FROM node:24\n").unwrap();
    let config_path = root.join("tako.toml");
    let adapter = init_adapter(root, None).unwrap();
    run_non_interactive(root, &config_path, adapter, None).unwrap();
    let config = TakoToml::load_from_file(&config_path).unwrap();
    assert_eq!(config.container.as_deref(), Some("Dockerfile"));
    assert!(config.runtime.is_none());
    assert!(config.preset.is_none());
    assert!(config.main.is_none());
}

#[test]
fn init_uses_the_nextjs_adapter_even_in_a_bun_workspace() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(root.join("bun.lock"), "").unwrap();
    std::fs::write(root.join("package.json"), r#"{"name":"next-app"}"#).unwrap();
    std::fs::write(root.join("next.config.ts"), "export default {};").unwrap();
    let config_path = root.join("tako.toml");
    let adapter = init_adapter(root, None).unwrap();
    run_non_interactive(root, &config_path, adapter, None).unwrap();
    let config = TakoToml::load_from_file(&config_path).unwrap();
    assert_eq!(config.runtime.as_deref(), Some("node"));
    assert_eq!(config.preset.as_deref(), Some("nextjs"));
    assert!(config.main.is_none());
}
