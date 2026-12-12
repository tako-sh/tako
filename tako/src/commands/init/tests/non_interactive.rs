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
fn init_defaults_empty_project_to_bun() {
    let project = tempfile::tempdir().unwrap();
    assert_eq!(
        init_adapter(project.path(), None).unwrap(),
        BuildAdapter::Bun
    );
}

#[test]
fn init_uses_a_dockerfile_for_javascript_without_a_bun_runtime() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(root.join(".git"), "").unwrap();
    std::fs::write(root.join("package.json"), r#"{"name":"node-app"}"#).unwrap();
    let error = init_adapter(root, None).unwrap_err();
    assert!(error.contains("Dockerfile"), "{error}");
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
